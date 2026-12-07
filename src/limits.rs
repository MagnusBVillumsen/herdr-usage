use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

/// Numbers younger than this are not fetched again.
const MAX_AGE: i64 = 300;
/// Wait after a failed request without a `Retry-After`.
const BACKOFF: i64 = 120;
/// Wait after HTTP 429 without a `Retry-After`.
const RATE_LIMITED: i64 = 300;
/// Another process fetching for longer than this has died.
const LOCK_AGE: i64 = 30;

/// One rate-limit window of a plan, such as the 5-hour or weekly limit.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub label: String,
    /// Percent of the window used, 0–100.
    pub used: f64,
    /// When the window resets, as a Unix timestamp.
    pub resets: Option<i64>,
    /// Length of the window in seconds.
    pub period: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Fine,
    Warn,
    Critical,
}

impl Window {
    pub fn is_reset(&self, now: i64) -> bool {
        self.resets.is_some_and(|ts| ts <= now)
    }

    pub fn used_at(&self, now: i64) -> f64 {
        if self.is_reset(now) { 0.0 } else { self.used }
    }

    /// Share of the window behind us, 0–1.
    pub fn passed(&self, now: i64) -> Option<f64> {
        let (resets, period) = (self.resets?, self.period?);
        if period <= 0 || self.is_reset(now) {
            return None;
        }
        Some((1.0 - (resets - now) as f64 / period as f64).clamp(0.0, 1.0))
    }

    /// Percent used by the reset if use goes on at this rate. Not given in
    /// the first 5% of a window, where it says little.
    pub fn pace(&self, now: i64) -> Option<f64> {
        let passed = self.passed(now)?;
        (passed >= 0.05).then(|| self.used / passed)
    }

    pub fn level(&self, now: i64) -> Level {
        let used = self.used_at(now);
        let pace = self.pace(now).unwrap_or(0.0);
        if used >= 90.0 || pace >= 100.0 {
            Level::Critical
        } else if used >= 70.0 || pace >= 85.0 {
            Level::Warn
        } else {
            Level::Fine
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "label": self.label,
            "used": self.used,
            "resets": self.resets,
            "period": self.period,
        })
    }

    fn from_json(v: &Value) -> Option<Self> {
        Some(Window {
            label: v["label"].as_str()?.into(),
            used: v["used"].as_f64()?,
            resets: v["resets"].as_i64(),
            period: v["period"].as_i64(),
        })
    }
}

/// What is known about one plan: the last numbers read and the last error.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub windows: Option<Vec<Window>>,
    /// When `windows` were read.
    pub read: Option<i64>,
    pub error: Option<String>,
    /// No request before this time.
    pub retry: i64,
}

impl Plan {
    fn to_json(&self) -> Value {
        json!({
            "windows": self.windows.as_ref().map(|ws| ws.iter().map(Window::to_json).collect::<Vec<_>>()),
            "read": self.read,
            "error": self.error,
            "retry": self.retry,
        })
    }

    fn from_json(v: &Value) -> Self {
        Plan {
            windows: v["windows"]
                .as_array()
                .map(|ws| ws.iter().filter_map(Window::from_json).collect()),
            read: v["read"].as_i64(),
            error: v["error"].as_str().map(Into::into),
            retry: v["retry"].as_i64().unwrap_or(0),
        }
    }

    fn due(&self, now: i64, force: bool) -> bool {
        now >= self.retry && (force || self.read.is_none_or(|t| now - t >= MAX_AGE))
    }

    fn apply(&mut self, now: i64, result: Result<Vec<Window>, Failure>) {
        match result {
            Ok(ws) => {
                self.windows = Some(ws);
                self.read = Some(now);
                self.error = None;
                self.retry = 0;
            }
            Err(f) => {
                self.error = Some(f.message);
                self.retry = now + f.wait;
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Plans {
    pub claude: Plan,
    pub codex: Plan,
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

fn dir(var: &str, default: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(default))
}

pub fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".cache"))
        .join("herdr-usage")
}

fn read_cache(path: &PathBuf) -> Plans {
    let Ok(v) = fs::read(path)
        .map_err(|_| ())
        .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|_| ()))
    else {
        return Plans::default();
    };
    Plans {
        claude: Plan::from_json(&v["claude"]),
        codex: Plan::from_json(&v["codex"]),
    }
}

fn write_cache(path: &PathBuf, plans: &Plans) -> Result<()> {
    let v = json!({ "claude": plans.claude.to_json(), "codex": plans.codex.to_json() });
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&tmp, serde_json::to_vec(&v)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Held while this process fetches, so the status bar and a popup do not ask
/// at the same time.
struct Lock(PathBuf);

impl Lock {
    fn take(path: PathBuf) -> Option<Self> {
        let stale = fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age.as_secs() as i64 > LOCK_AGE);
        if stale {
            let _ = fs::remove_file(&path);
        }
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .ok()
            .map(|_| Lock(path))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// The plan limits, from the shared cache, fetched first when the cache is
/// older than five minutes. `force` fetches anyway, but never during a
/// backoff.
pub fn load(force: bool) -> Plans {
    let dir = cache_dir();
    let path = dir.join("limits.json");
    let mut plans = read_cache(&path);
    let now = now();
    let (claude, codex) = (plans.claude.due(now, force), plans.codex.due(now, force));
    if !claude && !codex {
        return plans;
    }
    if fs::create_dir_all(&dir).is_err() {
        return plans;
    }
    let Some(_lock) = Lock::take(dir.join("limits.lock")) else {
        return plans;
    };
    let (c, x) = std::thread::scope(|s| {
        let c = claude.then(|| s.spawn(fetch_claude));
        let x = codex.then(|| s.spawn(fetch_codex));
        let join = |h: std::thread::ScopedJoinHandle<'_, Result<Vec<Window>, Failure>>| {
            h.join()
                .unwrap_or_else(|_| Err(Failure::new("crashed", BACKOFF)))
        };
        (c.map(join), x.map(join))
    });
    // Another process may have written while we fetched.
    let mut fresh = read_cache(&path);
    if let Some(r) = c {
        fresh.claude.apply(now, r);
    }
    if let Some(r) = x {
        fresh.codex.apply(now, r);
    }
    if write_cache(&path, &fresh).is_ok() {
        plans = fresh;
    }
    plans
}

#[derive(Debug)]
struct Failure {
    message: String,
    /// Seconds before asking again.
    wait: i64,
}

impl Failure {
    fn new(message: impl Into<String>, wait: i64) -> Self {
        Failure {
            message: message.into(),
            wait,
        }
    }
}

impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        Failure::new(e.to_string(), BACKOFF)
    }
}

fn get(url: &str, headers: &[(&str, &str)], cli: &str) -> Result<Value, Failure> {
    let mut req = ureq::get(url)
        .timeout(Duration::from_secs(10))
        .set("User-Agent", "herdr-usage");
    for (k, v) in headers {
        req = req.set(k, v);
    }
    match req.call() {
        Ok(resp) => Ok(resp.into_json().context("parsing usage")?),
        Err(ureq::Error::Status(401 | 403, _)) => Err(Failure::new(
            format!("login expired: start {cli} once to refresh it"),
            BACKOFF,
        )),
        Err(ureq::Error::Status(code, resp)) => {
            let wait = resp
                .header("retry-after")
                .and_then(|s| s.trim().parse::<i64>().ok())
                .unwrap_or(if code == 429 { RATE_LIMITED } else { BACKOFF });
            Err(Failure::new(
                format!("usage request failed (HTTP {code})"),
                wait.clamp(30, 3600),
            ))
        }
        Err(e) => Err(Failure::new(format!("usage request failed: {e}"), BACKOFF)),
    }
}

/// Claude Code's OAuth login, from its credentials file or the macOS keychain.
fn claude_credentials() -> Result<Value> {
    let file = dir("CLAUDE_CONFIG_DIR", ".claude").join(".credentials.json");
    let raw = match fs::read_to_string(&file) {
        Ok(raw) => raw,
        Err(_) if cfg!(target_os = "macos") => {
            let out = Command::new("security")
                .args([
                    "find-generic-password",
                    "-s",
                    "Claude Code-credentials",
                    "-w",
                ])
                .output()
                .context("reading the keychain")?;
            if !out.status.success() {
                bail!("Claude Code is not logged in");
            }
            String::from_utf8(out.stdout)?
        }
        Err(_) => bail!("Claude Code is not logged in"),
    };
    let v: Value = serde_json::from_str(&raw).context("parsing Claude credentials")?;
    Ok(v["claudeAiOauth"].clone())
}

const DAY: i64 = 86400;

fn fetch_claude() -> Result<Vec<Window>, Failure> {
    let creds = claude_credentials()?;
    if creds["expiresAt"]
        .as_i64()
        .is_some_and(|ms| ms / 1000 < now() + 60)
    {
        return Err(Failure::new(
            "login expired: start claude once to refresh it",
            BACKOFF,
        ));
    }
    let token = creds["accessToken"]
        .as_str()
        .filter(|t| t.starts_with("sk-ant-oat"))
        .ok_or_else(|| anyhow!("Claude Code is not logged in with a subscription"))?;
    let auth = format!("Bearer {token}");
    let v = get(
        "https://api.anthropic.com/api/oauth/usage",
        &[
            ("Authorization", &auth),
            ("anthropic-beta", "oauth-2025-04-20"),
        ],
        "claude",
    )?;
    Ok(claude_windows(&v))
}

fn claude_windows(v: &Value) -> Vec<Window> {
    let windows = [
        ("5h", "five_hour", 5 * 3600),
        ("week", "seven_day", 7 * DAY),
        ("opus", "seven_day_opus", 7 * DAY),
        ("sonnet", "seven_day_sonnet", 7 * DAY),
    ];
    windows
        .iter()
        .filter_map(|(label, key, period)| {
            let w = &v[key];
            Some(Window {
                label: (*label).into(),
                used: w["utilization"].as_f64()?,
                resets: w["resets_at"]
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|t| t.timestamp())
                    .or_else(|| w["resets_at"].as_i64()),
                period: Some(*period),
            })
        })
        .collect()
}

fn span(secs: i64) -> String {
    match secs {
        s if s >= 6 * DAY => "week".into(),
        s if s >= DAY => format!("{}d", s / DAY),
        s => format!("{}h", (s + 1800) / 3600),
    }
}

fn fetch_codex() -> Result<Vec<Window>, Failure> {
    let file = dir("CODEX_HOME", ".codex").join("auth.json");
    let raw = fs::read_to_string(&file).context("Codex is not logged in")?;
    let v: Value = serde_json::from_str(&raw).context("parsing Codex auth")?;
    let tokens = &v["tokens"];
    let token = tokens["access_token"]
        .as_str()
        .ok_or_else(|| anyhow!("Codex is not logged in with ChatGPT"))?;
    let auth = format!("Bearer {token}");
    let mut headers = vec![("Authorization", auth.as_str())];
    if let Some(id) = tokens["account_id"].as_str() {
        headers.push(("chatgpt-account-id", id));
    }
    let u = get(
        "https://chatgpt.com/backend-api/wham/usage",
        &headers,
        "codex",
    )?;
    Ok(codex_windows(&u))
}

fn codex_windows(u: &Value) -> Vec<Window> {
    ["primary_window", "secondary_window"]
        .iter()
        .filter_map(|key| {
            let w = &u["rate_limit"][key];
            let period = w["limit_window_seconds"].as_i64()?;
            Some(Window {
                label: span(period),
                used: w["used_percent"].as_f64()?,
                resets: w["reset_at"].as_i64(),
                period: Some(period),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(used: f64, left: i64, period: i64) -> Window {
        Window {
            label: "5h".into(),
            used,
            resets: Some(1_000_000 + left),
            period: Some(period),
        }
    }

    #[test]
    fn spans_name_common_windows() {
        assert_eq!(span(18000), "5h");
        assert_eq!(span(604800), "week");
        assert_eq!(span(2 * 86400), "2d");
    }

    #[test]
    fn pace_projects_use_to_the_reset() {
        let now = 1_000_000;
        let w = window(40.0, 2500, 10000);
        assert_eq!(w.passed(now), Some(0.75));
        assert!((w.pace(now).unwrap() - 53.33).abs() < 0.01);
        assert_eq!(w.level(now), Level::Fine);
        assert_eq!(window(40.0, 9800, 10000).pace(now), None);
    }

    #[test]
    fn levels_follow_use_and_pace() {
        let now = 1_000_000;
        assert_eq!(window(72.0, 1000, 10000).level(now), Level::Warn);
        assert_eq!(window(55.0, 5000, 10000).level(now), Level::Critical);
        assert_eq!(window(91.0, 100, 10000).level(now), Level::Critical);
        assert_eq!(window(91.0, -1, 10000).level(now), Level::Fine);
        assert_eq!(window(91.0, -1, 10000).used_at(now), 0.0);
    }

    #[test]
    fn reads_both_apis() {
        let c = claude_windows(&json!({
            "five_hour": { "utilization": 38.0, "resets_at": "2026-12-07T13:09:00+00:00" },
            "seven_day": { "utilization": 41.0, "resets_at": null },
            "seven_day_opus": null
        }));
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].period, Some(18000));
        assert!(c[0].resets.is_some() && c[1].resets.is_none());
        let x = codex_windows(&json!({ "rate_limit": {
            "primary_window": { "used_percent": 12, "limit_window_seconds": 18000, "reset_at": 5 },
            "secondary_window": { "used_percent": 54, "limit_window_seconds": 604800, "reset_at": 9 }
        }}));
        assert_eq!(x[1].label, "week");
        assert_eq!(x[0].used, 12.0);
    }

    #[test]
    fn plans_round_trip_and_back_off() {
        let mut p = Plan::default();
        assert!(p.due(100, false));
        p.apply(100, Ok(vec![window(10.0, 50, 100)]));
        assert!(!p.due(200, false) && p.due(200, true) && p.due(400, false));
        p.apply(400, Err(Failure::new("HTTP 429", 300)));
        assert!(!p.due(500, true) && p.due(700, false));
        assert_eq!(p.windows.as_ref().unwrap().len(), 1);
        let back = Plan::from_json(&p.to_json());
        assert_eq!(back.windows, p.windows);
        assert_eq!((back.read, back.retry), (Some(100), 700));
        assert_eq!(back.error.as_deref(), Some("HTTP 429"));
    }
}
