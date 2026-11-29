//! `agent.model = "auto"`: the model of a task from how complex it is and how much usage is left.
//! Everything here is pure; [`crate::engine::Engine::auto_choice`] gathers what it decides from.

use crate::accounts::{Usage, Window};
use crate::config::{AgentConfig, TierConfig};
use crate::store::{ModelStats, Task};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The value of a model setting that asks ForgeTrain to choose.
pub const AUTO: &str = "auto";

/// Start of the reason a task is held back for lack of quota.
pub const WAIT_PREFIX: &str = "waits for quota";

/// Labels that make a task simple without asking an agent.
const SIMPLE_LABELS: [&str; 3] = ["mechanical", "docs", "documentation"];

/// A title and description shorter than this together (characters) describe a simple task.
const SHORT_TASK_CHARS: usize = 60;

/// Runs of a model needed before its success rate says something.
const SUGGEST_RUNS: i64 = 5;

/// How complex a task is, and the class of model that runs it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Simple,
    #[default]
    Standard,
    Hard,
}

impl Tier {
    pub const ALL: [Tier; 3] = [Tier::Simple, Tier::Standard, Tier::Hard];

    pub fn name(self) -> &'static str {
        match self {
            Tier::Simple => "simple",
            Tier::Standard => "standard",
            Tier::Hard => "hard",
        }
    }

    pub fn parse(s: &str) -> Option<Tier> {
        Tier::ALL.into_iter().find(|t| s.trim().eq_ignore_ascii_case(t.name()))
    }

    /// `steps` tiers up, at most hard.
    pub fn up(self, steps: u32) -> Tier {
        Tier::ALL[(self as usize + steps as usize).min(2)]
    }

    /// One tier down, never below simple.
    pub fn down(self) -> Tier {
        Tier::ALL[(self as usize).saturating_sub(1)]
    }
}

/// The model of `tier` for a provider without `[agent.tiers]` settings. Empty: the CLI's default
/// (OpenCode then gets one of its free models, which change too often to name here).
pub fn default_model(provider: &str, tier: Tier) -> &'static str {
    let [simple, standard, hard] = match provider {
        "claude" => ["haiku", "sonnet", "opus"],
        "codex" => ["gpt-6-luna", "gpt-6.2-sol", "gpt-6.2-astra"],
        "gemini" => ["gemini-3.1-flash-lite", "gemini-3.5-flash", "gemini-3.1-pro-preview"],
        "grok" => ["grok-4.5", "grok-4.6", "grok-4.6"],
        "antigravity" => ["gemini-4-hydrogen-low", "", ""],
        // Copilot picks the model itself.
        "copilot" => ["auto", "auto", "auto"],
        _ => ["", "", ""],
    };
    [simple, standard, hard][tier as usize]
}

/// The model of `tier`: the `[agent.tiers.<provider>]` one, else the default.
pub fn tier_model(cfg: &AgentConfig, tier: Tier) -> Option<String> {
    let set = cfg.tiers.get(&cfg.provider).map(|t: &TierConfig| t.get(tier).trim()).filter(|m| !m.is_empty());
    Some(set.unwrap_or_else(|| default_model(&cfg.provider, tier)).to_string()).filter(|m| !m.is_empty())
}

/// The complexity of a task that needs no agent to be told: from its labels or its length.
pub fn heuristic(task: &Task) -> Option<(Tier, String)> {
    if let Some(label) = task.labels.iter().find(|l| SIMPLE_LABELS.iter().any(|s| l.eq_ignore_ascii_case(s))) {
        return Some((Tier::Simple, format!("label '{label}'")));
    }
    let size = task.title.trim().chars().count() + task.description.trim().chars().count();
    (size < SHORT_TASK_CHARS).then(|| (Tier::Simple, "very short description".to_string()))
}

/// What is left of one usage limit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Left {
    /// Percent still available.
    pub pct: f64,
    /// Percent of the window still to go before it resets, when the reset time is known.
    pub time_pct: Option<f64>,
}

impl Left {
    fn of(w: &Window, minutes: i64, now: DateTime<Utc>) -> Option<Left> {
        let reset = w.resets_at.as_deref().and_then(|t| DateTime::parse_from_rfc3339(t).ok());
        let seconds = reset.map(|t| (t.with_timezone(&Utc) - now).num_seconds());
        // The figures of a window that has reset since say nothing.
        if seconds.is_some_and(|s| s <= 0) {
            return None;
        }
        let length = w.minutes.filter(|m| *m > 0).unwrap_or(minutes) as f64 * 60.0;
        Some(Left {
            pct: (100.0 - w.used_pct).clamp(0.0, 100.0),
            time_pct: seconds.map(|s| (s as f64 * 100.0 / length).clamp(0.0, 100.0)),
        })
    }

    /// Less than `low` percent is left, and less than the share of the window still to go.
    fn is_low(&self, low: f64) -> bool {
        self.pct < low && self.pct < self.time_pct.unwrap_or(100.0)
    }
}

/// The usage a choice depends on: the best account's limits and the daily budget.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Quota {
    pub weekly: Option<Left>,
    pub five_hour: Option<Left>,
    /// Percent of `agent.daily_budget_usd` not spent yet.
    pub daily_pct: Option<f64>,
}

impl Quota {
    pub fn new(usage: Option<&Usage>, daily_pct: Option<f64>, now: DateTime<Utc>) -> Quota {
        Quota {
            weekly: usage.and_then(|u| u.weekly.as_ref()).and_then(|w| Left::of(w, 7 * 24 * 60, now)),
            five_hour: usage.and_then(|u| u.five_hour.as_ref()).and_then(|w| Left::of(w, 5 * 60, now)),
            daily_pct,
        }
    }

    fn windows(&self) -> impl Iterator<Item = (&'static str, Left)> {
        [("weekly", self.weekly), ("5h", self.five_hour)].into_iter().filter_map(|(n, l)| Some((n, l?)))
    }

    /// The first limit that is running low.
    fn low(&self, pct: f64) -> Option<String> {
        self.windows()
            .find(|(_, l)| l.is_low(pct))
            .map(|(name, l)| format!("{name} {:.0}% left", l.pct))
            .or_else(|| self.daily_pct.filter(|d| *d < pct).map(|d| format!("daily budget {d:.0}% left")))
    }
}

/// The model chosen for a task, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub complexity: Tier,
    pub tier: Tier,
    /// None: the CLI's default model.
    pub model: Option<String>,
    pub note: String,
    /// Why the task should not start now (a hard task with almost no quota left).
    pub wait: Option<String>,
}

impl Choice {
    /// As the dashboard shows it: "auto: sonnet (standard; weekly 62% left)".
    pub fn label(&self) -> String {
        format!("auto: {} ({})", self.model.as_deref().unwrap_or("agent default"), self.note)
    }
}

/// The model for a task of `complexity` (None: not known, treated as standard), `escalation` tiers
/// up after failed attempts unless a review `recommended` one, adjusted to the `quota` left.
pub fn choose(
    cfg: &AgentConfig,
    complexity: Option<Tier>,
    escalation: u32,
    recommended: Option<Tier>,
    quota: &Quota,
) -> Choice {
    let base = complexity.unwrap_or_default();
    let mut tier = recommended.unwrap_or_else(|| base.up(escalation));
    let mut why = vec![];
    if recommended.is_some_and(|r| r != base) {
        why.push("recommended by the review".to_string());
    } else if tier > base {
        why.push("escalated after a failed attempt".to_string());
    }
    let mut wait = None;
    if tier == Tier::Hard {
        let floor = cfg.auto_floor_pct as f64;
        wait = quota.windows().find(|(_, l)| l.pct < floor).map(|(name, l)| {
            format!(
                "{WAIT_PREFIX}: {name} {:.0}% left is below agent.auto_floor_pct ({floor:.0}%) for a hard task",
                l.pct
            )
        });
    } else if let Some(low) = quota.low(cfg.auto_low_quota_pct as f64) {
        if tier > Tier::Simple {
            tier = tier.down();
            why.push(format!("one tier down: {low}"));
        }
    } else if tier == Tier::Standard
        && base == Tier::Standard
        && let Some(w) = quota.weekly
        && let Some(time) = w.time_pct
        && cfg.auto_surplus_pct > 0
        && w.pct - time >= cfg.auto_surplus_pct as f64
    {
        tier = Tier::Hard;
        why.push(format!("one tier up: quota would be lost, the week resets with {time:.0}% to go"));
    }
    let mut note = base.name().to_string();
    if complexity.is_none() {
        note.push_str(" (not estimated yet)");
    }
    if tier != base {
        note.push_str(&format!(" -> {}", tier.name()));
    }
    for w in why {
        note.push_str(&format!(", {w}"));
    }
    if let Some(w) = quota.weekly {
        note.push_str(&format!("; weekly {:.0}% left", w.pct));
    }
    Choice { complexity: base, tier, model: tier_model(cfg, tier), note, wait }
}

/// Advice about tiers whose model keeps failing for the complexity it is meant for.
pub fn suggestions(cfg: &AgentConfig, stats: &[ModelStats]) -> Vec<String> {
    Tier::ALL
        .into_iter()
        .filter_map(|tier| {
            let model = tier_model(cfg, tier)?;
            let s = stats.iter().find(|s| s.complexity == tier.name() && s.model == model)?;
            if s.runs < SUGGEST_RUNS || s.successes * 2 >= s.runs {
                return None;
            }
            let better =
                Tier::ALL.into_iter().filter(|t| *t > tier).find_map(|t| tier_model(cfg, t).filter(|m| *m != model));
            let advice = match better {
                Some(m) => format!("set [agent.tiers.{}] {} = \"{m}\"", cfg.provider, tier.name()),
                None => format!("a stronger model for [agent.tiers.{}] {}", cfg.provider, tier.name()),
            };
            Some(format!(
                "{} tasks succeed only {}% of the time on {model} ({} runs); consider {advice}",
                tier.name(),
                s.successes * 100 / s.runs,
                s.runs
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quota(pct: f64, time_pct: f64) -> Quota {
        Quota { weekly: Some(Left { pct, time_pct: Some(time_pct) }), ..Default::default() }
    }

    #[test]
    fn quota_moves_the_tier() {
        let cfg = AgentConfig::default();
        let pick = |c: Tier, q: &Quota| choose(&cfg, Some(c), 0, None, q);
        let plenty = quota(62.0, 60.0);
        assert_eq!(pick(Tier::Standard, &plenty).label(), "auto: sonnet (standard; weekly 62% left)");
        // Low for the time to go: down, never below simple; hard keeps its tier.
        let low = quota(15.0, 70.0);
        assert_eq!(pick(Tier::Standard, &low).tier, Tier::Simple);
        assert_eq!(pick(Tier::Simple, &low).tier, Tier::Simple);
        assert_eq!((pick(Tier::Hard, &low).tier, pick(Tier::Hard, &low).wait), (Tier::Hard, None));
        // Little left but about to reset is not low.
        assert_eq!(pick(Tier::Standard, &quota(15.0, 5.0)).tier, Tier::Standard);
        // Below the floor, hard tasks wait.
        assert!(pick(Tier::Hard, &quota(2.0, 70.0)).wait.unwrap().starts_with(WAIT_PREFIX));
        // Quota that would be lost.
        let surplus = quota(80.0, 10.0);
        assert_eq!(pick(Tier::Standard, &surplus).tier, Tier::Hard);
        assert_eq!(pick(Tier::Simple, &surplus).tier, Tier::Simple);
        // The daily budget counts too.
        let spent = Quota { daily_pct: Some(10.0), ..Default::default() };
        assert_eq!(pick(Tier::Standard, &spent).tier, Tier::Simple);
    }

    #[test]
    fn escalation_and_tier_settings() {
        let mut cfg = AgentConfig::default();
        let q = Quota::default();
        assert_eq!(choose(&cfg, Some(Tier::Simple), 1, None, &q).model.as_deref(), Some("sonnet"));
        assert_eq!(choose(&cfg, Some(Tier::Simple), 5, None, &q).tier, Tier::Hard);
        assert_eq!(choose(&cfg, Some(Tier::Simple), 1, Some(Tier::Hard), &q).tier, Tier::Hard);
        cfg.tiers.insert("claude".into(), TierConfig { hard: "best".into(), ..Default::default() });
        assert_eq!(tier_model(&cfg, Tier::Hard).as_deref(), Some("best"));
        assert_eq!(tier_model(&cfg, Tier::Simple).as_deref(), Some("haiku"));
        cfg.provider = "custom".into();
        assert_eq!(tier_model(&cfg, Tier::Hard), None);
    }

    #[test]
    fn suggests_a_better_model_for_a_failing_tier() {
        let cfg = AgentConfig::default();
        let stats = |successes| {
            vec![ModelStats { complexity: "simple".into(), model: "haiku".into(), runs: 6, successes, avg_cost: 0.1 }]
        };
        assert!(suggestions(&cfg, &stats(3)).is_empty());
        let s = suggestions(&cfg, &stats(1));
        assert!(s[0].contains("16%") && s[0].contains("simple = \"sonnet\""), "{s:?}");
    }
}
