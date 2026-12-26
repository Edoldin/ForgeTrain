//! Remote access: where the server listens, its API token and the addresses that reach it, managed
//! from the dashboard's ForgeTrain settings. Like agent accounts they belong to the user, not to a
//! repository, so they are kept in the per-user ForgeTrain directory (`server::hub_dir()`).

use crate::server::hub_dir;
use anyhow::{Context, Result, bail};
use qrcodegen::{QrCode, QrCodeEcc};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- API token

/// The token of the running server (or of the next one, when none was generated since).
fn token_file() -> PathBuf {
    hub_dir().join("api-token")
}

/// A token generated while a server runs. It replaces the stored one when a server next starts, so
/// until then the CLI keeps using the token the running server expects.
fn next_token_file() -> PathBuf {
    hub_dir().join("api-token.next")
}

fn read_token(path: &Path) -> Option<String> {
    let t = std::fs::read_to_string(path).ok()?.trim().to_string();
    (!t.is_empty()).then_some(t)
}

/// A token set outside the dashboard, and by what: FORGETRAIN_TOKEN ("env"), else `configured`,
/// the server.token of a ForgeTrain.toml ("config").
pub fn external_token(configured: &str) -> Option<(String, &'static str)> {
    std::env::var("FORGETRAIN_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
        .map(|t| (t, "env"))
        .or_else(|| (!configured.is_empty()).then(|| (configured.to_string(), "config")))
}

/// The token to talk to the server with: an external one, else the stored one ("stored").
pub fn token(configured: &str) -> Option<(String, &'static str)> {
    external_token(configured).or_else(|| read_token(&token_file()).map(|t| (t, "stored")))
}

/// The token a server starting now uses: like [`token`], but a newly generated one takes effect.
pub fn startup_token(configured: &str) -> Option<(String, &'static str)> {
    external_token(configured)
        .or_else(|| read_token(&next_token_file()).map(|t| (t, "stored")))
        .or_else(|| token(configured))
}

/// A generated token waits for a server restart.
pub fn token_pending() -> bool {
    read_token(&next_token_file()).is_some()
}

/// Generate a new token; it takes effect when a server next starts.
pub fn generate_token() -> Result<String> {
    let token = uuid::Uuid::new_v4().simple().to_string();
    write_private(&next_token_file(), &token)?;
    Ok(token)
}

/// Make a newly generated token the stored one. Called once a server is listening.
pub fn activate_token() -> Result<()> {
    match std::fs::rename(next_token_file(), token_file()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).context("storing the new API token"),
    }
}

/// Atomically write a file only this user can read: mode 0600, or a user-only ACL on Windows.
pub(crate) fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(hub_dir())?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!("{name}.tmp{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let write = || -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        // Restrict the still empty file; the permissions move with it.
        #[cfg(windows)]
        restrict_to_user(&tmp)?;
        file.write_all(text.as_bytes())?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        Ok(())
    };
    write()
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
        .with_context(|| format!("writing {}", path.display()))
}

/// Replace the inherited permissions of a file with full access for the current user alone.
#[cfg(windows)]
fn restrict_to_user(path: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let user = std::env::var("USERNAME").context("USERNAME not set")?;
    let who = match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => format!("{domain}\\{user}"),
        _ => user,
    };
    let out = Command::new("icacls")
        .arg(path)
        .args(["/inheritance:r", "/grant:r", &format!("{who}:F")])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("running icacls")?;
    if !out.status.success() {
        bail!("icacls could not restrict the file to {who}: {}", String::from_utf8_lossy(&out.stdout).trim());
    }
    Ok(())
}

// ---------------------------------------------------------------- listen address

fn bind_file() -> PathBuf {
    hub_dir().join("remote.json")
}

/// The listen address chosen in the dashboard; it takes precedence over server.bind.
pub fn saved_bind() -> Option<String> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(bind_file()).ok()?).ok()?;
    v["bind"].as_str().filter(|b| !b.is_empty()).map(str::to_string)
}

pub fn save_bind(bind: &str) -> Result<()> {
    write_private(&bind_file(), &json!({ "bind": bind }).to_string())
}

pub fn resolve(bind: &str) -> Result<SocketAddr> {
    bind.to_socket_addrs()
        .with_context(|| format!("invalid bind address '{bind}'"))?
        .next()
        .with_context(|| format!("cannot resolve '{bind}'"))
}

/// The listen address of a choice made in the dashboard: "local", "all", "tailscale" or "custom"
/// (`address`: a host or IP, with or without a port). `port` is used when none is given.
pub fn bind_for(mode: &str, address: &str, port: u16, tailscale: Option<Ipv4Addr>) -> Result<String> {
    let at = |ip: IpAddr| SocketAddr::new(ip, port).to_string();
    Ok(match mode {
        "local" => at(Ipv4Addr::LOCALHOST.into()),
        "all" => at(Ipv4Addr::UNSPECIFIED.into()),
        "tailscale" => at(tailscale.context("no Tailscale address detected ('tailscale ip -4' reports none)")?.into()),
        "custom" => {
            let a = address.trim();
            if a.is_empty() {
                bail!("enter the address to listen on, e.g. 192.168.1.10:{port}");
            }
            if a.parse::<SocketAddr>().is_ok() {
                a.to_string()
            } else if let Ok(ip) = a.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>() {
                at(ip)
            } else if a.contains(':') {
                a.to_string()
            } else {
                format!("{a}:{port}")
            }
        }
        other => bail!("unknown mode '{other}' (expected local, all, tailscale or custom)"),
    })
}

/// Fail early for an address a restarted server could not listen on. `current` is in use by the
/// running server, so its port is not tried again.
pub fn check_bind(bind: &str, current: SocketAddr) -> Result<SocketAddr> {
    let addr = resolve(bind)?;
    TcpListener::bind((addr.ip(), 0))
        .with_context(|| format!("cannot listen on {}: is it an address of this computer?", addr.ip()))?;
    if addr.port() != 0 && addr.port() != current.port() {
        TcpListener::bind(addr).with_context(|| format!("cannot listen on {addr}: is the port in use?"))?;
    }
    Ok(addr)
}

pub fn mode(addr: SocketAddr, tailscale: Option<Ipv4Addr>) -> &'static str {
    match addr.ip() {
        ip if ip.is_loopback() => "local",
        ip if ip.is_unspecified() => "all",
        ip if tailscale.is_some_and(|t| ip == IpAddr::V4(t)) => "tailscale",
        _ => "custom",
    }
}

/// This computer's Tailscale IPv4 address, if the `tailscale` CLI (or FORGETRAIN_TAILSCALE) reports one.
pub fn tailscale_ip() -> Option<Ipv4Addr> {
    let program = std::env::var_os("FORGETRAIN_TAILSCALE")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| which::which("tailscale").ok())?;
    let mut cmd = Command::new(program);
    cmd.args(["ip", "-4"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if start.elapsed() < Duration::from_secs(3) => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
    String::from_utf8_lossy(&out.stdout).lines().find_map(|l| l.trim().parse().ok())
}

/// The address of the default network interface. Connecting a UDP socket sends nothing.
fn lan_ip() -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    Some(s.local_addr().ok()?.ip()).filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
}

// ---------------------------------------------------------------- addresses and QR codes

/// An address of the dashboard.
pub struct Address {
    pub url: String,
    pub label: &'static str,
    /// Other devices can open it.
    pub remote: bool,
}

/// The dashboard addresses of a server listening on `addr`.
pub fn addresses(addr: SocketAddr, tailscale: Option<Ipv4Addr>) -> Vec<Address> {
    let ts = tailscale.map(IpAddr::V4);
    let ips: Vec<(IpAddr, &str)> = if addr.ip().is_unspecified() {
        let lan = lan_ip().filter(|ip| Some(*ip) != ts);
        [
            Some((Ipv4Addr::LOCALHOST.into(), "this computer")),
            lan.map(|ip| (ip, "local network")),
            ts.map(|ip| (ip, "Tailscale")),
        ]
        .into_iter()
        .flatten()
        .collect()
    } else if addr.ip().is_loopback() {
        vec![(addr.ip(), "this computer only")]
    } else {
        vec![(addr.ip(), if Some(addr.ip()) == ts { "Tailscale" } else { "network" })]
    };
    ips.into_iter()
        .map(|(ip, label)| Address {
            url: format!("http://{}/", SocketAddr::new(ip, addr.port())),
            label,
            remote: !ip.is_loopback(),
        })
        .collect()
}

/// The address that also logs the dashboard in: the token is in the URL fragment, never sent.
pub fn login_url(url: &str, token: &str) -> String {
    format!("{url}#token={}", percent_encode(token))
}

/// [`addresses`] as the dashboard shows them: those other devices can open come with a QR code; with
/// `token`, the code also logs the dashboard in.
pub fn urls(addr: SocketAddr, tailscale: Option<Ipv4Addr>, token: Option<&str>) -> Vec<Value> {
    addresses(addr, tailscale)
        .into_iter()
        .map(|a| {
            let qr = a.remote.then(|| match token {
                Some(t) => qr_svg(&login_url(&a.url, t)),
                None => qr_svg(&a.url),
            });
            json!({ "url": a.url, "label": a.label, "qr": qr.flatten() })
        })
        .collect()
}

pub(crate) fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// `text` as a QR code for a terminal, two rows of modules per line of block characters. With
/// `color`, ANSI colors draw it dark on white; without, the light modules are drawn, which reads
/// right on a dark terminal.
pub fn qr_terminal(text: &str, color: bool) -> Option<String> {
    const BORDER: i32 = 4;
    let qr = QrCode::encode_text(text, QrCodeEcc::Low).ok()?;
    // Modules outside the code (the quiet zone) are light.
    let inked = |x: i32, y: i32| qr.get_module(x, y) == color;
    let mut out = String::new();
    for y in (-BORDER..qr.size() + BORDER).step_by(2) {
        if color {
            out.push_str("\x1b[30;107m");
        }
        for x in -BORDER..qr.size() + BORDER {
            out.push(match (inked(x, y), inked(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        if color {
            out.push_str("\x1b[0m");
        }
        out.push('\n');
    }
    Some(out)
}

/// `text` as a QR code in a standalone SVG (black on white with the required quiet zone).
pub(crate) fn qr_svg(text: &str) -> Option<String> {
    const BORDER: i32 = 4;
    let qr = QrCode::encode_text(text, QrCodeEcc::Medium).ok()?;
    let dim = qr.size() + 2 * BORDER;
    let path: String = (0..qr.size())
        .flat_map(|y| (0..qr.size()).map(move |x| (x, y)))
        .filter(|&(x, y)| qr.get_module(x, y))
        .map(|(x, y)| format!("M{},{}h1v1h-1z", x + BORDER, y + BORDER))
        .collect();
    Some(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {dim} {dim}\" shape-rendering=\"crispEdges\" role=\"img\" aria-label=\"QR code of the address\"><rect width=\"{dim}\" height=\"{dim}\" fill=\"#fff\"/><path d=\"{path}\" fill=\"#000\"/></svg>"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_choices() {
        let ts = Some(Ipv4Addr::new(100, 64, 0, 7));
        let bind = |mode: &str, address: &str| bind_for(mode, address, 7878, ts).unwrap();
        assert_eq!(bind("local", ""), "127.0.0.1:7878");
        assert_eq!(bind("all", ""), "0.0.0.0:7878");
        assert_eq!(bind("tailscale", ""), "100.64.0.7:7878");
        assert_eq!(bind("custom", " 192.168.1.5 "), "192.168.1.5:7878");
        assert_eq!(bind("custom", "192.168.1.5:80"), "192.168.1.5:80");
        assert_eq!(bind("custom", "fd00::1"), "[fd00::1]:7878");
        assert_eq!(bind("custom", "[fd00::1]:80"), "[fd00::1]:80");
        assert_eq!(bind("custom", "box.lan"), "box.lan:7878");
        assert_eq!(bind("custom", "box.lan:80"), "box.lan:80");
        assert!(bind_for("custom", "  ", 7878, ts).is_err());
        assert!(bind_for("tailscale", "", 7878, None).is_err());
        assert!(bind_for("public", "", 7878, ts).is_err());
        for (addr, want) in [("127.0.0.1:1", "local"), ("0.0.0.0:1", "all"), ("100.64.0.7:1", "tailscale")] {
            assert_eq!(mode(addr.parse().unwrap(), ts), want);
        }
        assert_eq!(mode("10.0.0.1:1".parse().unwrap(), ts), "custom");
    }

    #[test]
    fn addresses_and_qr_codes() {
        let local = urls("127.0.0.1:7878".parse().unwrap(), None, None);
        assert_eq!(local[0]["url"], "http://127.0.0.1:7878/");
        assert!(local[0]["qr"].is_null(), "a phone cannot open a loopback address");
        let ts = Some(Ipv4Addr::new(100, 64, 0, 7));
        let remote = urls("100.64.0.7:7878".parse().unwrap(), ts, None);
        assert_eq!(
            (remote[0]["url"].as_str(), remote[0]["label"].as_str()),
            (Some("http://100.64.0.7:7878/"), Some("Tailscale"))
        );
        let plain = remote[0]["qr"].as_str().unwrap();
        assert!(plain.starts_with("<svg") && plain.contains("M4,4h1v1h-1z"), "{plain}");
        let with_token = urls("100.64.0.7:7878".parse().unwrap(), ts, Some("secret"));
        let code = with_token[0]["qr"].as_str().unwrap();
        assert!(code != plain && !code.contains("secret"));
        let all = urls("0.0.0.0:7878".parse().unwrap(), ts, None);
        assert!(all.iter().any(|u| u["label"] == "Tailscale") && all[0]["url"] == "http://127.0.0.1:7878/");
        assert_eq!(percent_encode("a b#%"), "a%20b%23%25");
        assert_eq!(login_url("http://h:1/", "a b"), "http://h:1/#token=a%20b");
        let plain = qr_terminal("http://h:1/", false).unwrap();
        assert!(plain.lines().next().unwrap().chars().all(|c| c == '█'), "quiet zone: {plain}");
        let color = qr_terminal("http://h:1/", true).unwrap();
        assert!(color.starts_with("\x1b[30;107m ") && color.contains('█'), "{color}");
    }
}
