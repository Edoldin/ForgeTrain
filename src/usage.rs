//! Live usage of an agent account, read without spending any model tokens: no prompt is ever sent.
//! Only local files, the CLIs' own status interfaces and the providers' usage endpoints are used.
//!
//! - Claude Code: the OAuth usage endpoint behind its `/usage` command.
//! - Codex: the `account/rateLimits/read` method of `codex app-server` (what `/status` shows),
//!   falling back to the rate limits recorded in its session files.
//! - Grok: `grok usage --json`.
//! - GitHub Copilot CLI: the account endpoint of api.github.com the CLI itself reads its quota from.
//! - Gemini CLI and Antigravity CLI expose nothing outside their interactive screens.
//!
//! The result is JSON, cached by `accounts`:
//! `{source: "live"|"session", five_hour, weekly, models: [{model, used_pct, ...}], plan, data_at}`,
//! `null` when there is nothing to ask.

use crate::accounts::{self, Account, config_dir, env_for};
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long a CLI or endpoint may take to answer.
const TIMEOUT: Duration = Duration::from_secs(20);

/// Windows at least this long are shown as the weekly one, shorter ones as the 5-hour one.
const LONG_WINDOW_MINS: i64 = 24 * 60;

pub fn supports_live(provider: &str) -> bool {
    matches!(provider, "claude" | "codex" | "grok" | "copilot")
}

/// The CLI of a provider, when installed. `FORGETRAIN_CODEX` overrides the Codex one.
pub fn cli_path(provider: &str) -> Option<PathBuf> {
    if provider == "codex"
        && let Some(p) = std::env::var_os("FORGETRAIN_CODEX").filter(|p| !p.is_empty())
    {
        return Some(PathBuf::from(p)).filter(|p| p.is_file());
    }
    which::which(if provider == "antigravity" { "agy" } else { provider }).ok()
}

pub fn fetch(a: &Account) -> Result<Value> {
    // A Copilot "API key" is a GitHub token: the same subscription as a login.
    if a.provider == "copilot" {
        return copilot(a);
    }
    // API keys are pay-as-you-go: no subscription windows.
    if a.has_api_key {
        return Ok(Value::Null);
    }
    match a.provider.as_str() {
        "claude" => claude(a),
        "codex" => codex(a),
        "grok" => grok(a),
        _ => Ok(Value::Null),
    }
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn from_epoch(secs: i64) -> Option<String> {
    DateTime::from_timestamp(secs, 0).map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

fn window(used: f64, resets_at: Option<String>, minutes: Option<i64>) -> Value {
    json!({ "used_pct": used, "resets_at": resets_at, "minutes": minutes })
}

fn model_window(model: &str, mut w: Value) -> Value {
    w["model"] = model.into();
    w
}

// ---------------------------------------------------------------- Claude

/// Claude subscription usage from the OAuth usage endpoint Claude Code's /usage command uses. Reads
/// the account's own login; nothing is sent anywhere else.
fn claude(a: &Account) -> Result<Value> {
    let file = config_dir(a).join(".credentials.json");
    let creds: Value = serde_json::from_str(
        &std::fs::read_to_string(&file).with_context(|| format!("no Claude login in {}", file.display()))?,
    )?;
    let oauth = &creds["claudeAiOauth"];
    let token = oauth["accessToken"].as_str().context("no access token in the Claude login")?;
    if let Some(exp) = oauth["expiresAt"].as_i64()
        && exp < Utc::now().timestamp_millis()
    {
        bail!("login token expired; Claude Code renews it on its next run");
    }
    let mut resp = ureq::get("https://api.anthropic.com/api/oauth/usage")
        .header("Authorization", &format!("Bearer {token}"))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("User-Agent", concat!("forgetrain/", env!("CARGO_PKG_VERSION")))
        .config()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .build()
        .call()
        .context("contacting the Claude usage endpoint")?;
    let status = resp.status().as_u16();
    let body: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
    if status != 200 {
        bail!("Claude usage endpoint answered HTTP {status}");
    }
    Ok(parse_claude(&body, &oauth["subscriptionType"]))
}

fn parse_claude(body: &Value, plan: &Value) -> Value {
    let w = |v: &Value, minutes: i64| {
        v.get("utilization")
            .and_then(Value::as_f64)
            .map(|u| window(u, v["resets_at"].as_str().map(str::to_string), Some(minutes)))
    };
    // Weekly windows of single models: `weekly_scoped` rows of `limits`, as /usage shows them, and the
    // older `seven_day_opus`, `seven_day_sonnet`... fields.
    let mut models: Vec<Value> = body
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| {
            let model = k.strip_prefix("seven_day_").filter(|m| !["oauth_apps", "cowork"].contains(m))?;
            let mut name = model.replace('_', " ");
            name.get_mut(..1)?.make_ascii_uppercase();
            Some(model_window(&name, w(v, 7 * 24 * 60)?))
        })
        .collect();
    for limit in body["limits"].as_array().into_iter().flatten().filter(|l| l["kind"] == "weekly_scoped") {
        let (Some(name), Some(used)) = (limit["scope"]["model"]["display_name"].as_str(), limit["percent"].as_f64())
        else {
            continue;
        };
        let resets = &limit["resets_at"];
        let resets = resets.as_str().map(str::to_string).or_else(|| resets.as_i64().and_then(from_epoch));
        models.retain(|m| !m["model"].as_str().is_some_and(|m| m.eq_ignore_ascii_case(name)));
        models.push(model_window(name, window(used, resets, Some(7 * 24 * 60))));
    }
    json!({
        "source": "live",
        "five_hour": w(&body["five_hour"], 300),
        "weekly": w(&body["seven_day"], 7 * 24 * 60),
        "models": models,
        "plan": plan,
        "data_at": now(),
    })
}

// ---------------------------------------------------------------- GitHub Copilot

/// The token whose quota a run on this account uses. None when only the CLI can read it (a login kept
/// in the system keychain).
fn copilot_token(a: &Account) -> Option<String> {
    if a.has_api_key {
        return a.api_key.clone();
    }
    let current = a.home.is_none();
    let set = |k: &str| std::env::var(k).ok().filter(|v| current && !v.is_empty());
    if let Some(t) = set("COPILOT_GITHUB_TOKEN") {
        return Some(t);
    }
    let dir = config_dir(a);
    if let Some((host, user)) = accounts::copilot_login(&dir) {
        // Never send a token of another GitHub instance to github.com.
        if host.trim_end_matches('/') != "https://github.com" {
            return None;
        }
        let from_env = crate::github::stored_token().is_none().then(|| set("GH_TOKEN").or_else(|| set("GITHUB_TOKEN")));
        return from_env.flatten().or_else(|| accounts::copilot_file_token(&dir, &host, &user));
    }
    if !current {
        return None;
    }
    accounts::copilot_fallback_token().or_else(|| {
        let gh = crate::github::program()?;
        let args: Vec<OsString> = ["auth", "token", "--hostname", "github.com"].map(OsString::from).to_vec();
        let out = crate::procs::capture(&gh, &args, &std::env::temp_dir(), &[], "", TIMEOUT).ok()?;
        Some(out.stdout.trim().to_string()).filter(|t| out.code == Some(0) && !t.is_empty())
    })
}

/// Monthly Copilot quota (premium requests or AI credits). No model is called.
/// `FORGETRAIN_COPILOT_API` overrides the API address.
fn copilot(a: &Account) -> Result<Value> {
    let Some(token) = copilot_token(a) else { return Ok(Value::Null) };
    let api = std::env::var("FORGETRAIN_COPILOT_API").unwrap_or_else(|_| "https://api.github.com".into());
    let mut resp = ureq::get(format!("{api}/copilot_internal/user"))
        .header("Authorization", &format!("Bearer {token}"))
        .header("Accept", "application/json")
        .header("User-Agent", concat!("forgetrain/", env!("CARGO_PKG_VERSION")))
        .config()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .build()
        .call()
        .context("contacting the Copilot usage endpoint")?;
    let status = resp.status().as_u16();
    if status != 200 {
        bail!("Copilot usage endpoint answered HTTP {status}");
    }
    let body: Value = resp.body_mut().read_json().context("reading the Copilot usage")?;
    Ok(parse_copilot(&body))
}

/// The answer of `copilot_internal/user`: `quota_snapshots` by quota (`premium_interactions`, `chat`)
/// and, on the Free plan, `limited_user_quotas` (left) of `monthly_quotas` (total).
fn parse_copilot(body: &Value) -> Value {
    const MONTH_MINS: i64 = 30 * 24 * 60;
    let resets = ["quota_reset_date_utc", "quota_reset_date", "limited_user_reset_date"]
        .into_iter()
        .find_map(|k| body[k].as_str())
        .map(|d| if d.len() == 10 { format!("{d}T00:00:00Z") } else { d.to_string() });
    let quota = |name: &str| {
        let q = &body["quota_snapshots"][name];
        if q.is_object() {
            // Unlimited quotas, and ones the plan does not have, are no limit to show.
            if q["unlimited"].as_bool() == Some(true) || q["entitlement"].as_f64() == Some(0.0) {
                return None;
            }
            let mut used = (100.0 - q["percent_remaining"].as_f64()?).clamp(0.0, 100.0);
            // With paid extra usage allowed the account keeps working: never "exhausted".
            if q["overage_permitted"].as_bool() == Some(true) {
                used = used.min(99.0);
            }
            return Some(window(used, resets.clone(), Some(MONTH_MINS)));
        }
        let total = body["monthly_quotas"][name].as_f64().filter(|t| *t > 0.0)?;
        let left = body["limited_user_quotas"][name].as_f64()?;
        let used = (100.0 - left * 100.0 / total).clamp(0.0, 100.0);
        Some(window(used, resets.clone(), Some(MONTH_MINS)))
    };
    let premium = quota("premium_interactions");
    let chat = quota("chat");
    // Premium requests (or credits) are what agent runs take; without such a quota, chat is the limit.
    let (monthly, models) = match premium {
        Some(p) => (Some(p), chat.map(|c| model_window("chat", c)).into_iter().collect::<Vec<_>>()),
        None => (chat, vec![]),
    };
    json!({
        "source": "live",
        "five_hour": Value::Null,
        "weekly": monthly,
        "models": models,
        "plan": body["copilot_plan"],
        "data_at": now(),
    })
}

// ---------------------------------------------------------------- Codex

/// Live rate limits from the CLI's app server; when that fails, the last ones a session recorded.
fn codex(a: &Account) -> Result<Value> {
    let error = match codex_app_server(a).and_then(|r| parse_codex(&r)) {
        Ok(v) => return Ok(v),
        Err(e) => format!("live check failed: {e:#}"),
    };
    match codex_session(&config_dir(a).join("sessions")) {
        Some(mut v) => {
            v["error"] = error.into();
            Ok(v)
        }
        None => Err(anyhow!(error)),
    }
}

/// Ask `codex app-server` (JSON-RPC over stdio) for `account/rateLimits/read`, which is what the
/// TUI's /status shows. No thread or turn is started, so no model is called.
fn codex_app_server(a: &Account) -> Result<Value> {
    let exe = cli_path("codex").context("the codex CLI is not installed")?;
    let dir = config_dir(a);
    let mut cmd = Command::new(&exe);
    cmd.arg("app-server")
        .current_dir(&dir)
        .envs(env_for(a))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::procs::platform::prepare(&mut cmd, None);
    let mut child = cmd.spawn().with_context(|| format!("starting {} app-server", exe.display()))?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    let stdout = child.stdout.take().context("no stdout")?;
    let (tx, rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).split(b'\n').map_while(Result::ok) {
            if let Ok(v) = serde_json::from_slice(&line)
                && tx.send(v).is_err()
            {
                break;
            }
        }
    });
    let deadline = Instant::now() + TIMEOUT;
    let mut call = |messages: &[Value], id: u64| -> Result<Value> {
        for m in messages {
            writeln!(stdin, "{m}").and_then(|_| stdin.flush()).context("codex app-server closed its input")?;
        }
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let v = rx.recv_timeout(left).map_err(|e| match e {
                mpsc::RecvTimeoutError::Timeout => anyhow!("codex app-server did not answer in time"),
                mpsc::RecvTimeoutError::Disconnected => anyhow!("codex app-server exited without answering"),
            })?;
            if v["id"].as_u64() != Some(id) || v.get("method").is_some() {
                continue; // a notification or a request of the server
            }
            if let Some(e) = v.get("error") {
                bail!("codex app-server: {}", e["message"].as_str().unwrap_or("request failed"));
            }
            return Ok(v["result"].clone());
        }
    };
    let client = json!({ "name": "forgetrain", "title": "ForgeTrain", "version": env!("CARGO_PKG_VERSION") });
    let result =
        call(&[json!({ "id": 1, "method": "initialize", "params": { "clientInfo": client } })], 1).and_then(|_| {
            call(&[json!({ "method": "initialized" }), json!({ "id": 2, "method": "account/rateLimits/read" })], 2)
        });
    crate::procs::platform::kill_tree(&mut child);
    result
}

/// The windows of one limit snapshot, each with whether it is a long (weekly or longer) one.
fn codex_windows(limits: &Value) -> Vec<(bool, Value)> {
    [("primary", false), ("secondary", true)]
        .into_iter()
        .filter_map(|(key, secondary)| {
            let w = &limits[key];
            let used = w["usedPercent"].as_f64()?;
            let minutes = w["windowDurationMins"].as_i64();
            let long = minutes.map_or(secondary, |m| m >= LONG_WINDOW_MINS);
            Some((long, window(used, w["resetsAt"].as_i64().and_then(from_epoch), minutes)))
        })
        .collect()
}

/// `GetAccountRateLimitsResponse` of the app server.
fn parse_codex(result: &Value) -> Result<Value> {
    let main = result["rateLimitsByLimitId"].get("codex").unwrap_or(&result["rateLimits"]);
    let (mut five_hour, mut weekly) = (Value::Null, Value::Null);
    for (long, w) in codex_windows(main) {
        *(if long { &mut weekly } else { &mut five_hour }) = w;
    }
    if five_hour.is_null() && weekly.is_null() {
        bail!("codex app-server reported no rate limits");
    }
    // Further metered limits belong to particular models.
    let mut models = vec![];
    for (id, limits) in result["rateLimitsByLimitId"].as_object().into_iter().flatten() {
        if id == "codex" || limits["limitId"] == main["limitId"] {
            continue;
        }
        let name = ["limitName", "normalModelSlug"].into_iter().find_map(|k| limits[k].as_str()).unwrap_or(id.as_str());
        models.extend(codex_windows(limits).into_iter().map(|(_, w)| model_window(name, w)));
    }
    Ok(json!({
        "source": "live",
        "five_hour": five_hour,
        "weekly": weekly,
        "models": models,
        "plan": main["planType"],
        "data_at": now(),
    }))
}

/// Rate limits from the newest session file that has those of the plan, not of one metered model.
fn codex_session(sessions: &Path) -> Option<Value> {
    // Short or failed sessions may carry no rate limits: look back through the recent ones.
    let (line, limits, modified) = newest_jsonl(sessions, 30).into_iter().find_map(|(modified, file)| {
        crate::procs::tail(&file, 512 * 1024).lines().rev().filter(|l| l.contains("rate_limits")).find_map(|l| {
            let v: Value = serde_json::from_str(l).ok()?;
            let limits = find_key(&v, "rate_limits").filter(Value::is_object)?;
            // Sessions on other meters (e.g. "premium") also write here; older CLIs name none.
            let plan = limits["limit_id"].as_str().is_none_or(|id| id == "codex");
            let known = ["primary", "secondary"].iter().any(|k| limits[k]["used_percent"].is_number());
            (plan && known).then_some((v, limits, modified))
        })
    })?;
    let recorded = line["timestamp"]
        .as_str()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map_or_else(|| DateTime::<Utc>::from(modified), |t| t.with_timezone(&Utc));
    let (mut five_hour, mut weekly) = (Value::Null, Value::Null);
    for (key, secondary) in [("primary", false), ("secondary", true)] {
        let v = &limits[key];
        let Some(used) = v["used_percent"].as_f64() else { continue };
        let resets = v["resets_at"]
            .as_i64()
            .or_else(|| v["resets_in_seconds"].as_i64().map(|s| recorded.timestamp().saturating_add(s)))
            .and_then(|t| DateTime::from_timestamp(t, 0));
        // An expired window has been reset since the session was recorded.
        let used = if resets.is_some_and(|t| t < Utc::now()) { 0.0 } else { used };
        let minutes = v["window_minutes"].as_i64();
        // Some plans have a single window, and it may be a long one.
        let long = minutes.map_or(secondary, |m| m >= LONG_WINDOW_MINS);
        *(if long { &mut weekly } else { &mut five_hour }) = window(used, resets.map(|t| t.to_rfc3339()), minutes);
    }
    Some(json!({
        "source": "session",
        "five_hour": five_hour,
        "weekly": weekly,
        "models": [],
        "plan": limits["plan_type"],
        "data_at": recorded.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    }))
}

fn find_key(v: &Value, key: &str) -> Option<Value> {
    match v {
        Value::Object(m) => m.get(key).cloned().or_else(|| m.values().find_map(|x| find_key(x, key))),
        Value::Array(a) => a.iter().find_map(|x| find_key(x, key)),
        _ => None,
    }
}

/// The `n` most recently modified .jsonl files under `dir`, newest first.
fn newest_jsonl(dir: &Path, n: usize) -> Vec<(std::time::SystemTime, PathBuf)> {
    let mut files = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "jsonl")
                && let Ok(t) = e.metadata().and_then(|m| m.modified())
            {
                files.push((t, p));
            }
        }
    }
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    files.truncate(n);
    files
}

// ---------------------------------------------------------------- Grok

/// The plan's usage limit as printed by `grok usage --json`.
fn grok(a: &Account) -> Result<Value> {
    let Some(exe) = cli_path("grok") else { return Ok(Value::Null) };
    let args: Vec<OsString> = vec!["usage".into(), "--json".into()];
    let out = crate::procs::capture(&exe, &args, &config_dir(a), &env_for(a), "", TIMEOUT)?;
    serde_json::from_str::<Value>(out.stdout.trim()).ok().and_then(|v| parse_grok(&v)).ok_or_else(|| {
        let said = [&out.stderr, &out.stdout].into_iter().find_map(|s| s.lines().find(|l| !l.trim().is_empty()));
        anyhow!("grok usage reported no plan limit: {}", said.unwrap_or("no output").trim())
    })
}

/// The first object holding a usage percentage, with the period it belongs to.
fn parse_grok(v: &Value) -> Option<Value> {
    let m = match v {
        Value::Object(m) => m,
        Value::Array(a) => return a.iter().find_map(parse_grok),
        _ => return None,
    };
    let used = ["creditUsagePercent", "credit_usage_percent", "usedPercent", "used_percent", "usage_percent"]
        .into_iter()
        .find_map(|k| m.get(k).and_then(Value::as_f64));
    let Some(used) = used else { return m.values().find_map(parse_grok) };
    let period = &v["currentPeriod"];
    let kind = period["type"].as_str().unwrap_or("").to_ascii_uppercase();
    let minutes = if kind.contains("MONTH") { 30 * 24 * 60 } else { 7 * 24 * 60 };
    let resets = [&period["end"], &v["billingPeriodEnd"], &v["resetsAt"], &v["resets_at"]]
        .into_iter()
        .find_map(|t| t.as_str().map(str::to_string).or_else(|| t.as_i64().and_then(from_epoch)));
    Some(json!({
        "source": "live",
        "five_hour": null,
        "weekly": window(used, resets, Some(minutes)),
        "models": [],
        "plan": null,
        "data_at": now(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copilot_quotas() {
        let paid = json!({
            "copilot_plan": "individual",
            "quota_reset_date": "2099-01-01",
            "quota_snapshots": {
                "chat": { "unlimited": true, "percent_remaining": 100.0, "entitlement": 0 },
                "premium_interactions": { "entitlement": 300, "percent_remaining": 40.0, "unlimited": false },
            },
        });
        let u = parse_copilot(&paid);
        assert_eq!((u["weekly"]["used_pct"].as_f64(), u["plan"].as_str()), (Some(60.0), Some("individual")));
        assert_eq!(u["weekly"]["resets_at"], "2099-01-01T00:00:00Z");
        assert_eq!((u["weekly"]["minutes"].as_i64(), u["models"].as_array().unwrap().len()), (Some(43200), 0));

        let mut overage = paid.clone();
        overage["quota_snapshots"]["premium_interactions"] =
            json!({ "entitlement": 300, "percent_remaining": 0.0, "overage_permitted": true });
        assert_eq!(parse_copilot(&overage)["weekly"]["used_pct"].as_f64(), Some(99.0));

        let free = json!({
            "monthly_quotas": { "chat": 50, "completions": 2000 },
            "limited_user_quotas": { "chat": 10, "completions": 2000 },
            "limited_user_reset_date": "2099-02-01",
        });
        let u = parse_copilot(&free);
        assert_eq!(u["weekly"]["used_pct"].as_f64(), Some(80.0));
        assert_eq!(u["weekly"]["resets_at"], "2099-02-01T00:00:00Z");
    }

    #[test]
    fn claude_reports_windows_per_model() {
        let body = json!({
            "five_hour": { "utilization": 12.0, "resets_at": "2099-01-01T00:00:00Z" },
            "seven_day": { "utilization": 68.0, "resets_at": "2099-01-02T00:00:00Z" },
            "seven_day_opus": { "utilization": 91.0, "resets_at": null },
            "seven_day_sonnet": { "utilization": 3.0, "resets_at": null },
            "seven_day_oauth_apps": { "utilization": 1.0 },
            "seven_day_haiku": null,
            "limits": [
                { "kind": "weekly_all", "percent": 68, "scope": null },
                { "kind": "weekly_scoped", "percent": 44, "resets_at": "2099-01-02T00:00:00Z",
                  "scope": { "model": { "display_name": "Fable" } } },
                { "kind": "weekly_scoped", "percent": 92, "scope": { "model": { "display_name": "Opus" } } },
            ],
        });
        let u = parse_claude(&body, &json!("max"));
        assert_eq!(u["five_hour"]["used_pct"], 12.0);
        assert_eq!(u["weekly"]["used_pct"], 68.0);
        assert_eq!(u["plan"], "max");
        let models: Vec<(&str, f64)> = u["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["model"].as_str().unwrap(), m["used_pct"].as_f64().unwrap()))
            .collect();
        assert_eq!(models, [("Sonnet", 3.0), ("Fable", 44.0), ("Opus", 92.0)]);
    }

    #[test]
    fn codex_reports_plan_and_model_limits() {
        let w = |used: i64, mins: i64| json!({ "usedPercent": used, "windowDurationMins": mins, "resetsAt": 4_000_000_000i64 });
        let main = json!({ "limitId": "codex", "primary": w(4, 300), "secondary": w(17, 10080), "planType": "plus" });
        let spark = json!({ "limitId": "codex_x", "limitName": "Spark", "primary": w(50, 300) });
        let u = parse_codex(&json!({ "rateLimits": main, "rateLimitsByLimitId": { "codex": main, "codex_x": spark } }))
            .unwrap();
        assert_eq!((u["five_hour"]["used_pct"].as_f64(), u["weekly"]["used_pct"].as_f64()), (Some(4.0), Some(17.0)));
        assert_eq!(u["models"].as_array().unwrap().len(), 1);
        assert_eq!(u["models"][0]["model"], "Spark");
        // A plan with only a weekly limit reports it as primary.
        let u = parse_codex(&json!({ "rateLimits": { "primary": w(9, 10080) } })).unwrap();
        assert!(u["five_hour"].is_null());
        assert_eq!(u["weekly"]["used_pct"], 9.0);
        assert!(parse_codex(&json!({ "rateLimits": {} })).is_err());
    }

    #[test]
    fn grok_reports_the_plan_period() {
        let v = json!({ "config": { "creditUsagePercent": 25.5,
            "currentPeriod": { "type": "USAGE_PERIOD_TYPE_WEEKLY", "end": "2099-01-01T00:00:00Z" } } });
        let u = parse_grok(&v).unwrap();
        assert_eq!(u["weekly"]["used_pct"], 25.5);
        assert_eq!(u["weekly"]["resets_at"], "2099-01-01T00:00:00Z");
        assert!(parse_grok(&json!({ "error": "no" })).is_none());
    }

    #[test]
    fn stale_sessions_say_when_they_were_recorded() {
        let d = tempfile::tempdir().unwrap();
        let day = d.path().join("2026/01/01");
        std::fs::create_dir_all(&day).unwrap();
        let line = json!({ "timestamp": "2026-01-01T10:00:00Z", "payload": { "rate_limits": {
            "primary": { "used_percent": 80.0, "window_minutes": 300, "resets_in_seconds": 60 },
            "secondary": { "used_percent": 40.0, "window_minutes": 10080, "resets_at": 4_000_000_000i64 },
            "plan_type": "plus" } } });
        std::fs::write(day.join("s.jsonl"), format!("{line}\n")).unwrap();
        let u = codex_session(d.path()).unwrap();
        assert_eq!(u["source"], "session");
        assert_eq!(u["data_at"], "2026-01-01T10:00:00Z");
        assert_eq!(u["five_hour"]["used_pct"], 0.0, "that window has reset since");
        assert_eq!(u["weekly"]["used_pct"], 40.0);
        assert!(codex_session(&d.path().join("none")).is_none());
    }

    #[test]
    fn session_windows_are_told_apart_by_their_length() {
        let d = tempfile::tempdir().unwrap();
        let line = |limits: Value| json!({ "timestamp": "2026-01-01T10:00:00Z", "payload": { "rate_limits": limits } });
        // A plan with a single 30-day window, then a later reading of another meter.
        let plan = line(json!({ "limit_id": "codex", "secondary": null, "plan_type": "go",
            "primary": { "used_percent": 12.0, "window_minutes": 43200, "resets_at": 4_000_000_000i64 } }));
        let other = line(json!({ "limit_id": "premium", "primary": { "used_percent": 100.0, "window_minutes": 300,
            "resets_at": 4_000_000_000i64 } }));
        std::fs::write(d.path().join("s.jsonl"), format!("{plan}\n{other}\n")).unwrap();
        let u = codex_session(d.path()).unwrap();
        assert!(u["five_hour"].is_null());
        assert_eq!(u["weekly"]["used_pct"], 12.0);
        assert_eq!(u["weekly"]["minutes"], 43200);
        assert_eq!(u["plan"], "go");
    }
}
