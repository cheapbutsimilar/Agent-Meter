//! The guard: one reading of "how close is this agent to its limit".
//!
//! The `agentmeter` CLI has three ways out (a status line, a Claude Code PreToolUse hook and
//! an MCP server), and all of them have to say the same numbers as the widget. So nothing is
//! worked out again here: everything starts from a [`Snapshot`], whose windows already carry
//! the used %, the reset time, the burn rate and the forecast the widget shows.
//!
//! * [`status`] – the per-agent reading (used %, reset, ETA, level) every exit prints.
//! * [`forecast`] – one window's forecast, with what it was worked out from.
//! * [`would_fit`] – whether a piece of work of so many tokens / minutes still fits.
//! * [`judge`] – what the hook does about one tool call: allow, warn or block.
//! * [`GuardState`] – the local record of today's warnings and blocks.

use crate::settings::GuardSettings;
use crate::time::{day_key, DAY, HOUR, MIN};
use crate::usage::{ProviderSnapshot, RateBasis, Snapshot, UsageWindow};
use chrono::{Local, TimeZone, Timelike};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// A forecast warns once the limit would be reached within this time (as the widget's
/// "running out" notification does).
const FORECAST_LEAD_MS: i64 = HOUR;
/// Tokens-to-percent only when the window has this much to go by.
const MIN_WINDOW_TOKENS: i64 = 20_000;
const MIN_WINDOW_PERCENT: f64 = 1.0;
/// A write or edit this large counts as heavy (characters).
const BIG_WRITE_CHARS: usize = 20_000;
const MANY_EDITS: usize = 10;
/// A Bash call allowed to run this long counts as heavy (ms).
const LONG_TIMEOUT_MS: f64 = 300_000.0;
/// The same warning is not repeated to a session within this time.
pub const WARN_COOLDOWN_MS: i64 = 5 * MIN;

// ------------------------------------------------------------------ language & formatting
/// Language of the one-line messages (as the app's native texts: Korean or English).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Ko,
    En,
}

impl Lang {
    /// From `settings.language` ("ko", "en", or "auto" = the system language, where
    /// anything that isn't Korean gets English).
    pub fn from_setting(language: &str, system_locale: Option<&str>) -> Self {
        match language {
            "ko" => Lang::Ko,
            "en" => Lang::En,
            _ if system_locale.is_some_and(|l| l.to_ascii_lowercase().starts_with("ko")) => {
                Lang::Ko
            }
            _ => Lang::En,
        }
    }
}

/// "2시간 13분" / "2h 13m" (rounded up to the minute, like the app's notifications).
pub fn fmt_left(ms: i64, lang: Lang) -> String {
    let m = (ms.max(0) + 59_999) / 60_000;
    let (d, h, mm) = (m / 1440, (m % 1440) / 60, m % 60);
    match (lang, d > 0, h > 0) {
        (Lang::Ko, true, _) => format!("{d}일 {h}시간"),
        (Lang::Ko, false, true) => format!("{h}시간 {mm}분"),
        (Lang::Ko, false, false) => format!("{mm}분"),
        (Lang::En, true, _) => format!("{d}d {h}h"),
        (Lang::En, false, true) => format!("{h}h {mm}m"),
        (Lang::En, false, false) => format!("{mm}m"),
    }
}

/// Local wall-clock time "15:40".
pub fn fmt_clock(ts: i64) -> String {
    match Local.timestamp_millis_opt(ts).earliest() {
        Some(d) => format!("{:02}:{:02}", d.hour(), d.minute()),
        None => "--:--".into(),
    }
}

fn pct(v: f64) -> String {
    format!("{}%", v.round() as i64)
}

fn minutes_until(ts: Option<i64>, now: i64) -> Option<i64> {
    ts.map(|t| ((t - now).max(0) + 59_999) / 60_000)
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

// ------------------------------------------------------------------ readings
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Warn,
    Critical,
}

/// One window, as every exit of the CLI reports it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowReading {
    pub id: String,
    pub label: String,
    pub used_percent: f64,
    pub remaining_percent: f64,
    pub resets_at: Option<i64>,
    pub resets_in_minutes: Option<i64>,
    /// Burn rate, percentage points per hour.
    pub rate_per_hour: Option<f64>,
    /// When the window reaches 100% at that rate.
    pub eta: Option<i64>,
    pub eta_in_minutes: Option<i64>,
    pub exhaust_before_reset: bool,
    pub level: Level,
    /// api | log | estimate | command
    pub source: String,
    /// A model-specific window (Opus weekly, …): reported, but never judged by the guard.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub minor: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_minutes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_tokens: Option<i64>,
    #[serde(skip)]
    pub rate_basis: Option<RateBasis>,
}

/// One agent, as every exit of the CLI reports it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderReading {
    pub id: String,
    pub name: String,
    pub plan: Option<String>,
    /// The worst level among the windows the guard judges.
    pub level: Level,
    pub windows: Vec<WindowReading>,
    /// Estimated cost today at API list prices (USD), as in the widget.
    pub cost_today: f64,
    /// Weighted tokens today.
    pub tokens_today: i64,
    /// When the limits were last read from the service.
    pub limits_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub at: i64,
    pub providers: Vec<ProviderReading>,
}

/// How serious one window is for a heavy step about to start.
pub fn window_level(w: &UsageWindow, g: &GuardSettings, now: i64) -> Level {
    if w.stale {
        return Level::Ok;
    }
    let runs_out_within =
        |ms: i64| w.exhaust_before_reset && w.eta.is_some_and(|eta| eta - now <= ms) && ms > 0;
    if w.used_percent >= g.max_percent || runs_out_within((g.min_minutes * MIN as f64) as i64) {
        Level::Critical
    } else if w.used_percent >= g.warn_percent || runs_out_within(FORECAST_LEAD_MS) {
        Level::Warn
    } else {
        Level::Ok
    }
}

fn read_window(w: &UsageWindow, g: &GuardSettings, now: i64) -> WindowReading {
    WindowReading {
        id: w.id.clone(),
        label: w.label.clone(),
        used_percent: round1(w.used_percent),
        remaining_percent: round1((100.0 - w.used_percent).max(0.0)),
        resets_at: w.resets_at,
        resets_in_minutes: minutes_until(w.resets_at, now),
        rate_per_hour: w.rate_per_hour,
        eta: w.eta,
        eta_in_minutes: minutes_until(w.eta, now),
        exhaust_before_reset: w.exhaust_before_reset,
        level: window_level(w, g, now),
        source: w.source.clone(),
        minor: w.minor,
        window_minutes: w.window_minutes,
        window_tokens: w.window_tokens,
        rate_basis: w.rate_basis.clone(),
    }
}

fn read_provider(p: &ProviderSnapshot, g: &GuardSettings, now: i64) -> ProviderReading {
    let windows: Vec<WindowReading> = p.windows.iter().map(|w| read_window(w, g, now)).collect();
    ProviderReading {
        id: p.id.clone(),
        name: p.name.clone(),
        plan: p.plan.clone(),
        level: windows
            .iter()
            .filter(|w| !w.minor)
            .map(|w| w.level)
            .max()
            .unwrap_or(Level::Ok),
        windows,
        cost_today: (p.tokens.cost_today * 100.0).round() / 100.0,
        tokens_today: p.tokens.today,
        limits_at: p.limits_at,
        api_error: p.api_error.clone(),
    }
}

/// The reading of every agent that is switched on and present on this computer.
pub fn status(snap: &Snapshot, g: &GuardSettings) -> Status {
    Status {
        at: snap.at,
        providers: snap
            .providers
            .iter()
            .filter(|p| p.enabled && p.detected)
            .map(|p| read_provider(p, g, snap.at))
            .collect(),
    }
}

/// One agent's reading (None: switched off, or nothing of it on this computer).
pub fn provider_status(snap: &Snapshot, g: &GuardSettings, id: &str) -> Option<ProviderReading> {
    let id = id.trim().to_ascii_lowercase();
    snap.providers
        .iter()
        .find(|p| p.id == id && p.enabled && p.detected)
        .map(|p| read_provider(p, g, snap.at))
}

/// Find a window by id or label, or by what people call it ("5h", "7d", "weekly", "day").
pub fn find_window<'a>(p: &'a ProviderReading, query: &str) -> Option<&'a WindowReading> {
    let q = query.trim().to_ascii_lowercase();
    let minutes = match q.as_str() {
        "5h" | "5hr" | "five_hour" | "session" => Some(300),
        "7d" | "wk" | "week" | "weekly" | "seven_day" => Some(10080),
        "day" | "1d" | "daily" | "24h" => Some(1440),
        _ => None,
    };
    p.windows
        .iter()
        .find(|w| w.id.to_ascii_lowercase() == q)
        .or_else(|| {
            p.windows
                .iter()
                .find(|w| !w.minor && minutes.is_some() && w.window_minutes == minutes)
        })
        .or_else(|| p.windows.iter().find(|w| w.label.to_ascii_lowercase() == q))
}

// ------------------------------------------------------------------ forecast
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForecastBasis {
    /// "samples" (recent readings of the window), "pace" (average since it began) or "none".
    pub method: String,
    pub samples: u32,
    pub span_minutes: i64,
    /// "high", "medium", "low" or "none".
    pub confidence: String,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Forecast {
    pub provider: String,
    #[serde(flatten)]
    pub window: WindowReading,
    pub basis: ForecastBasis,
}

fn basis_of(w: &WindowReading) -> ForecastBasis {
    match &w.rate_basis {
        Some(b) if b.method == "samples" => {
            let solid = b.samples >= 4 && b.span_minutes >= 30;
            ForecastBasis {
                method: b.method.clone(),
                samples: b.samples,
                span_minutes: b.span_minutes,
                confidence: if solid { "high" } else { "medium" }.into(),
                note: format!(
                    "Rate from {} readings of this window over the last {} min.",
                    b.samples, b.span_minutes
                ),
            }
        }
        Some(b) => ForecastBasis {
            method: b.method.clone(),
            samples: b.samples,
            span_minutes: b.span_minutes,
            confidence: "low".into(),
            note: format!(
                "Too few recent readings: average pace over the {} min since the window began.",
                b.span_minutes
            ),
        },
        None => ForecastBasis {
            method: "none".into(),
            samples: 0,
            span_minutes: 0,
            confidence: "none".into(),
            note: "No burn rate: the window just began, is full, has reset, or is only \
                   estimated from a token budget."
                .into(),
        },
    }
}

/// One window's forecast, with the evidence behind it.
pub fn forecast(
    snap: &Snapshot,
    g: &GuardSettings,
    provider: &str,
    window: &str,
) -> Result<Forecast, String> {
    let p = provider_status(snap, g, provider).ok_or_else(|| no_provider(snap, provider))?;
    let w = find_window(&p, window).ok_or_else(|| no_window(&p, window))?;
    Ok(Forecast {
        provider: p.id.clone(),
        basis: basis_of(w),
        window: w.clone(),
    })
}

fn no_provider(snap: &Snapshot, provider: &str) -> String {
    let known: Vec<&str> = snap
        .providers
        .iter()
        .filter(|p| p.enabled && p.detected)
        .map(|p| p.id.as_str())
        .collect();
    format!(
        "No usage data for provider \"{provider}\". Providers with data: {}.",
        if known.is_empty() {
            "none".to_string()
        } else {
            known.join(", ")
        }
    )
}

fn no_window(p: &ProviderReading, window: &str) -> String {
    let ids: Vec<&str> = p.windows.iter().map(|w| w.id.as_str()).collect();
    format!(
        "{} has no window \"{window}\". Windows: {}.",
        p.name,
        if ids.is_empty() {
            "none (no limit reading yet)".to_string()
        } else {
            ids.join(", ")
        }
    )
}

// ------------------------------------------------------------------ would it fit
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowFit {
    pub id: String,
    pub label: String,
    pub used_percent: f64,
    pub remaining_percent: f64,
    pub resets_in_minutes: Option<i64>,
    /// tokens × (used % ÷ tokens counted in this window).
    pub cost_by_tokens: Option<f64>,
    /// minutes × the current burn rate (only the minutes before the window resets).
    pub cost_by_time: Option<f64>,
    /// The larger of the two: what the work is expected to take from this window, in points.
    pub estimated_cost_percent: Option<f64>,
    pub projected_percent: Option<f64>,
    /// None: nothing to estimate from.
    pub fits: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Fit {
    pub provider: String,
    /// None: no window gave an estimate.
    pub fits: Option<bool>,
    /// What is left in the tightest window.
    pub remaining_percent: Option<f64>,
    /// The window that decides (the one that overflows, or the tightest).
    pub limiting_window: Option<String>,
    pub windows: Vec<WindowFit>,
    /// How the estimate was made, and what to do when it doesn't fit.
    pub basis: Vec<String>,
}

fn fit_window(w: &WindowReading, tokens: Option<f64>, minutes: Option<f64>) -> WindowFit {
    let by_tokens = tokens.and_then(|t| {
        let counted = w.window_tokens.filter(|c| *c >= MIN_WINDOW_TOKENS)?;
        (w.used_percent >= MIN_WINDOW_PERCENT).then_some(t * w.used_percent / counted as f64)
    });
    let by_time = minutes.and_then(|m| {
        let rate = w.rate_per_hour?;
        // past the reset the work lands in the next window, not this one
        let m = match w.resets_in_minutes {
            Some(left) => m.min(left as f64),
            None => m,
        };
        Some(rate * m / 60.0)
    });
    let cost = match (by_tokens, by_time) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let full = w.remaining_percent <= 0.0;
    WindowFit {
        id: w.id.clone(),
        label: w.label.clone(),
        used_percent: w.used_percent,
        remaining_percent: w.remaining_percent,
        resets_in_minutes: w.resets_in_minutes,
        cost_by_tokens: by_tokens.map(round1),
        cost_by_time: by_time.map(round1),
        estimated_cost_percent: cost.map(round1),
        projected_percent: cost.map(|c| round1(w.used_percent + c)),
        fits: if full {
            Some(false)
        } else {
            cost.map(|c| w.used_percent + c <= 100.0)
        },
    }
}

/// Whether work of about `tokens` (weighted the way AgentMeter counts them: input + output +
/// cache writes + 10% of cache reads) and/or `minutes` still fits in what is left.
pub fn would_fit(
    snap: &Snapshot,
    g: &GuardSettings,
    provider: &str,
    tokens: Option<f64>,
    minutes: Option<f64>,
) -> Result<Fit, String> {
    let clean = |v: Option<f64>| v.filter(|x| x.is_finite() && *x > 0.0);
    let (tokens, minutes) = (clean(tokens), clean(minutes));
    if tokens.is_none() && minutes.is_none() {
        return Err("Give `tokens` and/or `minutes` (positive numbers).".into());
    }
    let p = provider_status(snap, g, provider).ok_or_else(|| no_provider(snap, provider))?;
    let judged: Vec<&WindowReading> = p.windows.iter().filter(|w| !w.minor).collect();
    if judged.is_empty() {
        return Err(format!(
            "{} has no limit reading yet, so there is nothing to fit the work into.",
            p.name
        ));
    }
    let windows: Vec<WindowFit> = judged
        .iter()
        .map(|w| fit_window(w, tokens, minutes))
        .collect();
    let overflow = windows.iter().find(|w| w.fits == Some(false));
    let tightest = windows
        .iter()
        .min_by(|a, b| a.remaining_percent.total_cmp(&b.remaining_percent));
    let fits = match overflow {
        Some(_) => Some(false),
        None if windows.iter().any(|w| w.fits == Some(true)) => Some(true),
        None => None,
    };
    let mut basis = vec![];
    if tokens.is_some() {
        basis.push(if windows.iter().any(|w| w.cost_by_tokens.is_some()) {
            "Tokens → points: tokens × (used % ÷ weighted tokens counted on this computer since \
             the window began). Use from other devices makes this an overestimate."
                .to_string()
        } else {
            format!(
                "Tokens could not be turned into points: a window needs at least {MIN_WINDOW_TOKENS} \
                 tokens counted and {MIN_WINDOW_PERCENT}% used to go by."
            )
        });
    }
    if minutes.is_some() {
        basis.push(if windows.iter().any(|w| w.cost_by_time.is_some()) {
            "Minutes → points: minutes × the current burn rate (points per hour), counting only \
             the minutes before the window resets."
                .to_string()
        } else {
            "Minutes could not be turned into points: no burn rate yet.".to_string()
        });
    }
    if tokens.is_some() && minutes.is_some() {
        basis.push("With both given, the larger estimate counts.".into());
    }
    match (fits, overflow) {
        (Some(false), Some(w)) => basis.push(match w.resets_in_minutes {
            Some(m) => format!(
                "{} would overflow; it resets in {} — wait for it, split the work, or use a \
                 lighter model.",
                w.label,
                fmt_left(m * MIN, Lang::En)
            ),
            None => format!(
                "{} would overflow — split the work or use a lighter model.",
                w.label
            ),
        }),
        (None, _) => basis.push("Not enough data for an estimate; `fits` is null.".into()),
        _ => {}
    }
    Ok(Fit {
        provider: p.id.clone(),
        fits,
        remaining_percent: tightest.map(|w| w.remaining_percent),
        limiting_window: overflow.or(tightest).map(|w| w.id.clone()),
        windows,
        basis,
    })
}

// ------------------------------------------------------------------ the hook's verdict
/// Why a tool call counts as heavy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Heavy {
    /// A subagent (Agent / Task).
    Subagent,
    /// A build, test run, install… or a Bash call with a long timeout.
    LongCommand,
    /// A Bash call left running in the background.
    Background,
    /// A large write or a large batch of edits.
    BigWrite,
}

impl Heavy {
    pub fn label(self, lang: Lang) -> &'static str {
        match (self, lang) {
            (Heavy::Subagent, Lang::Ko) => "서브에이전트",
            (Heavy::Subagent, Lang::En) => "subagent",
            (Heavy::LongCommand, Lang::Ko) => "긴 명령",
            (Heavy::LongCommand, Lang::En) => "long command",
            (Heavy::Background, Lang::Ko) => "백그라운드 명령",
            (Heavy::Background, Lang::En) => "background command",
            (Heavy::BigWrite, Lang::Ko) => "대량 쓰기",
            (Heavy::BigWrite, Lang::En) => "large write",
        }
    }
}

fn long_segment(seg: &str) -> bool {
    let mut words = seg.split_whitespace().skip_while(|w| {
        (w.contains('=') && !w.starts_with('-'))
            || matches!(
                *w,
                "sudo" | "time" | "nice" | "env" | "exec" | "npx" | "bunx" | "pnpx"
            )
    });
    let Some(first) = words.next() else {
        return false;
    };
    let first = first.rsplit(['/', '\\']).next().unwrap_or(first);
    let first = first.strip_suffix(".exe").unwrap_or(first);
    let second = words.next().unwrap_or("");
    let third = words.next().unwrap_or("");
    match first {
        "cargo" => matches!(
            second,
            "build" | "test" | "check" | "clippy" | "run" | "bench" | "install" | "doc" | "nextest"
        ),
        "npm" | "pnpm" | "bun" | "yarn" => {
            matches!(second, "install" | "i" | "ci" | "add" | "test" | "build")
                || (second == "run" && ["build", "test", "e2e"].iter().any(|k| third.contains(k)))
                || (first == "yarn" && second.is_empty())
        }
        "make" | "cmake" | "ninja" | "gradle" | "gradlew" | "mvn" | "bazel" | "pytest" | "tox"
        | "xcodebuild" | "tauri" => true,
        "go" | "dotnet" | "swift" => matches!(second, "build" | "test"),
        "docker" | "podman" => matches!(second, "build" | "buildx" | "compose"),
        "pip" | "pip3" | "uv" => matches!(second, "install" | "sync"),
        "terraform" => matches!(second, "apply" | "plan"),
        _ => false,
    }
}

fn text_len(v: Option<&Value>) -> usize {
    v.and_then(Value::as_str).map(|s| s.len()).unwrap_or(0)
}

/// Whether a tool call is the kind worth a word when the limit is near: a subagent, a long
/// or background command, a large write. Everything else is never judged.
pub fn heavy_tool(name: &str, input: &Value) -> Option<Heavy> {
    match name {
        "Agent" | "Task" => Some(Heavy::Subagent),
        "Bash" => {
            if input.get("run_in_background").and_then(Value::as_bool) == Some(true) {
                return Some(Heavy::Background);
            }
            let long_timeout = input
                .get("timeout")
                .and_then(Value::as_f64)
                .is_some_and(|t| t >= LONG_TIMEOUT_MS);
            let cmd = input.get("command").and_then(Value::as_str).unwrap_or("");
            let long_cmd = cmd.split(['\n', ';', '|', '&']).any(long_segment);
            (long_timeout || long_cmd).then_some(Heavy::LongCommand)
        }
        "Write" => (text_len(input.get("content")) >= BIG_WRITE_CHARS).then_some(Heavy::BigWrite),
        "Edit" => (text_len(input.get("new_string")) >= BIG_WRITE_CHARS).then_some(Heavy::BigWrite),
        "NotebookEdit" => {
            (text_len(input.get("new_source")) >= BIG_WRITE_CHARS).then_some(Heavy::BigWrite)
        }
        "MultiEdit" => {
            let edits = input.get("edits").and_then(Value::as_array);
            let n = edits.map(|e| e.len()).unwrap_or(0);
            let chars: usize = edits
                .into_iter()
                .flatten()
                .map(|e| text_len(e.get("new_string")))
                .sum();
            (n >= MANY_EDITS || chars >= BIG_WRITE_CHARS).then_some(Heavy::BigWrite)
        }
        _ => None,
    }
}

fn allowed_by_list(list: &[String], tool: &str) -> bool {
    list.iter().any(|pat| match pat.strip_suffix('*') {
        Some(prefix) => tool
            .to_ascii_lowercase()
            .starts_with(&prefix.to_ascii_lowercase()),
        None => pat.eq_ignore_ascii_case(tool),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Allow,
    Warn,
    Block,
}

/// What the hook does about one tool call.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Verdict {
    pub action: Action,
    pub level: Level,
    pub heavy: Option<Heavy>,
    /// The window that decided (None when the call is simply allowed).
    pub window: Option<WindowReading>,
    /// One line for the user and the agent; empty when the call is simply allowed.
    pub message: String,
}

impl Verdict {
    fn allow(heavy: Option<Heavy>) -> Self {
        Self {
            action: Action::Allow,
            level: Level::Ok,
            heavy,
            window: None,
            message: String::new(),
        }
    }
}

/// "Claude 5H is at 86% (resets in 42m, at 15:40); at this pace it runs out in 12m"
fn describe(name: &str, w: &WindowReading, now: i64, lang: Lang) -> String {
    let mut s = match (lang, w.resets_at) {
        (Lang::En, Some(r)) => format!(
            "{name} {} is at {} (resets in {}, at {})",
            w.label,
            pct(w.used_percent),
            fmt_left(r - now, lang),
            fmt_clock(r)
        ),
        (Lang::En, None) => format!("{name} {} is at {}", w.label, pct(w.used_percent)),
        (Lang::Ko, Some(r)) => format!(
            "{name} {} {} 사용 ({} 뒤 {} 리셋)",
            w.label,
            pct(w.used_percent),
            fmt_left(r - now, lang),
            fmt_clock(r)
        ),
        (Lang::Ko, None) => format!("{name} {} {} 사용", w.label, pct(w.used_percent)),
    };
    if let (true, Some(eta)) = (w.exhaust_before_reset, w.eta) {
        let left = fmt_left(eta - now, lang);
        s.push_str(&match lang {
            Lang::En => format!("; at this pace it runs out in {left}"),
            Lang::Ko => format!(", 지금 속도면 {left} 뒤 소진"),
        });
    }
    s
}

/// Judge one tool call against the agent's limits. Never blocks unless `g.mode` is "block".
pub fn judge(
    snap: &Snapshot,
    g: &GuardSettings,
    provider: &str,
    tool: &str,
    input: &Value,
    lang: Lang,
) -> Verdict {
    if !g.enabled || allowed_by_list(&g.allow_tools, tool) {
        return Verdict::allow(None);
    }
    let Some(heavy) = heavy_tool(tool, input) else {
        return Verdict::allow(None);
    };
    let Some(p) = provider_status(snap, g, provider) else {
        return Verdict::allow(Some(heavy));
    };
    // the worst window decides; between equals, the fuller one
    let worst = p.windows.iter().filter(|w| !w.minor).max_by(|a, b| {
        a.level
            .cmp(&b.level)
            .then(a.used_percent.total_cmp(&b.used_percent))
    });
    let Some(w) = worst.filter(|w| w.level > Level::Ok) else {
        return Verdict::allow(Some(heavy));
    };
    let now = snap.at;
    let what = describe(&p.name, w, now, lang);
    let kind = heavy.label(lang);
    let block = w.level == Level::Critical && g.blocks();
    let message = match (block, lang) {
        (false, Lang::En) => format!(
            "AgentMeter: {what}. This is a heavy step ({kind}) — consider a smaller step, \
             waiting for the reset, or a lighter model."
        ),
        (false, Lang::Ko) => format!(
            "AgentMeter: {what}. 무거운 작업({kind})입니다 — 더 작은 단위로 나누거나, 리셋을 \
             기다리거나, 가벼운 모델로 전환하는 것을 고려하세요."
        ),
        (true, Lang::En) => {
            let wait = match w.resets_at {
                Some(r) => format!(
                    "This window resets in {} — wait for it, or switch",
                    fmt_left(r - now, lang)
                ),
                None => "Switch".to_string(),
            };
            format!(
                "AgentMeter guard blocked this {tool} call ({kind}): {what}. {wait} to a lighter \
                 model or a smaller step. Light tools still run."
            )
        }
        (true, Lang::Ko) => {
            let wait = match w.resets_at {
                Some(r) => format!(
                    "이 창은 {} 뒤 리셋됩니다 — 기다리거나,",
                    fmt_left(r - now, lang)
                ),
                None => "리셋 시각은 알 수 없습니다 —".to_string(),
            };
            format!(
                "AgentMeter 가드가 이 {tool} 호출({kind})을 차단했습니다: {what}. {wait} 가벼운 \
                 모델이나 더 작은 작업으로 전환하세요. 가벼운 도구는 계속 실행됩니다."
            )
        }
    };
    Verdict {
        action: if block { Action::Block } else { Action::Warn },
        level: w.level,
        heavy: Some(heavy),
        window: Some(w.clone()),
        message,
    }
}

/// One line on what is left, for the start of a session. None: no limit reading to report.
pub fn brief(p: &ProviderReading, now: i64, lang: Lang) -> Option<String> {
    let windows: Vec<&WindowReading> = p.windows.iter().filter(|w| !w.minor).collect();
    if windows.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = windows
        .iter()
        .map(|w| {
            let used = pct(w.used_percent);
            match (lang, w.resets_at) {
                (Lang::En, Some(r)) => format!(
                    "{} {used} used (resets in {})",
                    w.label,
                    fmt_left(r - now, lang)
                ),
                (Lang::En, None) => format!("{} {used} used", w.label),
                (Lang::Ko, Some(r)) => {
                    format!(
                        "{} {used} 사용 ({} 뒤 리셋)",
                        w.label,
                        fmt_left(r - now, lang)
                    )
                }
                (Lang::Ko, None) => format!("{} {used} 사용", w.label),
            }
        })
        .collect();
    if p.cost_today > 0.0 {
        parts.push(match lang {
            Lang::En => format!("${:.2} today (API-price estimate)", p.cost_today),
            Lang::Ko => format!("오늘 ${:.2} (API 가격 환산 추정)", p.cost_today),
        });
    }
    let mut line = match lang {
        Lang::En => format!("AgentMeter budget — {}: {}.", p.name, parts.join(" · ")),
        Lang::Ko => format!("AgentMeter 남은 예산 — {}: {}.", p.name, parts.join(" · ")),
    };
    let soonest = windows
        .iter()
        .filter(|w| w.exhaust_before_reset)
        .filter_map(|w| w.eta.map(|eta| (eta, w)))
        .min_by_key(|(eta, _)| *eta);
    if let Some((eta, w)) = soonest {
        let left = fmt_left(eta - now, lang);
        line.push_str(&match lang {
            Lang::En => format!(
                " At the current pace {} runs out in {left}, before it resets.",
                w.label
            ),
            Lang::Ko => format!(
                " 지금 속도면 {}은(는) 리셋 전인 {left} 뒤에 소진됩니다.",
                w.label
            ),
        });
    }
    Some(line)
}

// ------------------------------------------------------------------ today's record
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GuardDay {
    pub warn: u32,
    pub block: u32,
}

/// The last thing the guard said.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardEvent {
    pub at: i64,
    pub action: Action,
    pub tool: String,
    pub provider: String,
    pub window: String,
    pub used_percent: f64,
}

/// What the guard has done lately, kept in `guard-state.json` next to the usage cache: the
/// warnings and blocks per local day (two weeks of them) and the last one. It never leaves
/// this computer; the app can read it to show the day's count.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GuardState {
    pub v: u32,
    pub days: BTreeMap<String, GuardDay>,
    pub last: Option<GuardEvent>,
    /// When each warning was last given (`session:provider:window:level`), for the cool-down.
    pub recent: BTreeMap<String, i64>,
}

impl GuardState {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Write in one step (temp file + rename). Failing to write is never an error: the guard
    /// must not get in the way of the tool call over its own bookkeeping.
    pub fn save(&self, path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        let Ok(bytes) = serde_json::to_vec(self) else {
            return;
        };
        if std::fs::write(&tmp, bytes).is_err() || std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    pub fn today(&self, now: i64) -> GuardDay {
        self.days.get(&day_key(now)).cloned().unwrap_or_default()
    }

    /// Note a verdict. Returns the verdict to act on: a warning this session already got for
    /// the same window within the cool-down comes back as a plain allow (and is not counted).
    /// The bool says whether anything changed (whether the state is worth saving).
    pub fn record(
        &mut self,
        mut verdict: Verdict,
        session: &str,
        provider: &str,
        tool: &str,
        now: i64,
    ) -> (Verdict, bool) {
        let Some(w) = verdict.window.clone() else {
            return (verdict, false);
        };
        if verdict.action == Action::Allow {
            return (verdict, false);
        }
        if verdict.action == Action::Warn {
            let key = format!("{session}:{provider}:{}:{:?}", w.id, verdict.level);
            let last = self.recent.get(&key).copied();
            if last.is_some_and(|t| now >= t && now - t < WARN_COOLDOWN_MS) {
                verdict.action = Action::Allow;
                verdict.message.clear();
                return (verdict, false);
            }
            self.recent.insert(key, now);
        }
        self.v = 1;
        let day = self.days.entry(day_key(now)).or_default();
        match verdict.action {
            Action::Block => day.block += 1,
            _ => day.warn += 1,
        }
        self.last = Some(GuardEvent {
            at: now,
            action: verdict.action,
            tool: tool.chars().take(64).collect(),
            provider: provider.to_string(),
            window: w.id,
            used_percent: w.used_percent,
        });
        let oldest = day_key(now - 14 * DAY);
        self.days.retain(|k, _| *k >= oldest);
        self.recent
            .retain(|_, t| now - *t < WARN_COOLDOWN_MS && *t <= now);
        (verdict, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::ledger::TokenStats;
    use serde_json::json;

    const NOW: i64 = 20_000 * DAY + 13 * HOUR;

    fn window(id: &str, label: &str, used: f64, reset_in_min: i64, minutes: i64) -> UsageWindow {
        UsageWindow::new(id, label, used, Some(NOW + reset_in_min * MIN), "api").minutes(minutes)
    }

    fn provider(id: &str, name: &str, windows: Vec<UsageWindow>) -> ProviderSnapshot {
        ProviderSnapshot {
            id: id.into(),
            name: name.into(),
            enabled: true,
            plan: None,
            windows,
            source: "api".into(),
            api_error: None,
            scan_error: None,
            command_error: None,
            log_files: 1,
            exe_path: None,
            limits_at: Some(NOW - MIN),
            auth_expires_at: None,
            tokens: TokenStats {
                cost_today: 4.2,
                today: 1_000_000,
                ..Default::default()
            },
            history: vec![],
            detected: true,
            balance: None,
        }
    }

    fn snap(windows: Vec<UsageWindow>) -> Snapshot {
        Snapshot {
            at: NOW,
            providers: vec![provider("claude", "Claude", windows)],
        }
    }

    /// 5H at `used`%, burning `rate` points/hour, resetting in `reset_in_min`.
    fn burning(used: f64, rate: f64, reset_in_min: i64) -> UsageWindow {
        let mut w = window("5h", "5H", used, reset_in_min, 300);
        w.rate_per_hour = Some(rate);
        let eta = NOW + ((100.0 - used) / rate * HOUR as f64) as i64;
        w.eta = Some(eta);
        w.exhaust_before_reset = eta < NOW + reset_in_min * MIN;
        w.rate_basis = Some(RateBasis {
            method: "samples".into(),
            samples: 5,
            span_minutes: 60,
        });
        w
    }

    fn g() -> GuardSettings {
        GuardSettings::default()
    }

    fn strict() -> GuardSettings {
        GuardSettings {
            mode: "block".into(),
            ..Default::default()
        }
    }

    #[test]
    fn levels_follow_percent_and_forecast() {
        let g = g();
        let lvl = |w: &UsageWindow| window_level(w, &g, NOW);
        assert_eq!(lvl(&window("5h", "5H", 79.9, 60, 300)), Level::Ok);
        assert_eq!(lvl(&window("5h", "5H", 80.0, 60, 300)), Level::Warn);
        assert_eq!(lvl(&window("5h", "5H", 95.0, 60, 300)), Level::Critical);
        // 50% used, but at 60 points/hour it is gone in 50 min with 2 h to the reset: warn
        assert_eq!(lvl(&burning(50.0, 60.0, 120)), Level::Warn);
        // gone in 8 min (under minMinutes): critical, whatever the percentage says
        assert_eq!(lvl(&burning(92.0, 60.0, 120)), Level::Critical);
        // the same pace, but the window resets first: nothing to worry about
        assert_eq!(lvl(&burning(50.0, 60.0, 30)), Level::Ok);
        // minMinutes 0 switches the forecast rule off (the percentage still counts)
        let off = GuardSettings {
            min_minutes: 0.0,
            ..Default::default()
        };
        assert_eq!(
            window_level(&burning(92.0, 60.0, 120), &off, NOW),
            Level::Warn
        );
        // a window that has reset is not a reading of anything
        let mut stale = window("5h", "5H", 99.0, 60, 300);
        stale.stale = true;
        assert_eq!(lvl(&stale), Level::Ok);
    }

    #[test]
    fn status_reports_what_the_snapshot_holds() {
        let mut opus = window("7d_opus", "Opus", 99.0, 4000, 10080);
        opus.minor = true;
        let s = snap(vec![
            burning(78.0, 11.0, 160),
            window("7d", "WK", 23.0, 4000, 10080),
            opus,
        ]);
        let st = status(&s, &g());
        assert_eq!(st.at, NOW);
        let p = &st.providers[0];
        assert_eq!(
            (p.id.as_str(), p.cost_today, p.tokens_today),
            ("claude", 4.2, 1_000_000)
        );
        assert_eq!(p.level, Level::Ok, "a model-specific window is not judged");
        let w = &p.windows[0];
        assert_eq!((w.used_percent, w.remaining_percent), (78.0, 22.0));
        assert_eq!(w.resets_in_minutes, Some(160));
        assert_eq!(w.eta_in_minutes, Some(120));
        assert!(w.exhaust_before_reset);
        // the JSON the status line and the MCP tools hand out
        let v = serde_json::to_value(&st).unwrap();
        let jw = &v["providers"][0]["windows"][0];
        for key in [
            "id",
            "label",
            "usedPercent",
            "resetsAt",
            "eta",
            "ratePerHour",
            "level",
        ] {
            assert!(jw.get(key).is_some(), "missing {key}");
        }
        assert_eq!(v["providers"][0]["windows"][2]["minor"], json!(true));

        assert!(find_window(p, "5h").is_some());
        assert_eq!(find_window(p, "weekly").unwrap().id, "7d");
        assert_eq!(find_window(p, "WK").unwrap().id, "7d");
        assert_eq!(find_window(p, "opus").unwrap().id, "7d_opus");
        assert!(find_window(p, "month").is_none());

        // switched off or absent agents have no reading
        let mut off = s.clone();
        off.providers[0].enabled = false;
        assert!(status(&off, &g()).providers.is_empty());
        assert!(provider_status(&s, &g(), "codex").is_none());
        assert!(provider_status(&s, &g(), " Claude ").is_some());
    }

    #[test]
    fn forecast_carries_its_evidence() {
        let mut pace = window("7d", "WK", 23.0, 4000, 10080);
        pace.rate_per_hour = Some(0.2);
        pace.rate_basis = Some(RateBasis {
            method: "pace".into(),
            samples: 0,
            span_minutes: 6080,
        });
        let mut thin = burning(40.0, 20.0, 200);
        thin.id = "day".into();
        thin.rate_basis = Some(RateBasis {
            method: "samples".into(),
            samples: 2,
            span_minutes: 12,
        });
        let s = snap(vec![burning(70.0, 30.0, 120), pace, thin]);
        let f = forecast(&s, &g(), "claude", "5h").unwrap();
        assert_eq!(f.window.rate_per_hour, Some(30.0));
        assert_eq!(f.window.eta, Some(NOW + HOUR));
        assert!(f.window.exhaust_before_reset);
        assert_eq!((f.basis.method.as_str(), f.basis.samples), ("samples", 5));
        assert_eq!(f.basis.confidence, "high");
        let v = serde_json::to_value(&f).unwrap();
        assert_eq!(v["provider"], json!("claude"));
        assert_eq!(v["ratePerHour"], json!(30.0));
        assert_eq!(v["basis"]["spanMinutes"], json!(60));

        assert_eq!(
            forecast(&s, &g(), "claude", "day")
                .unwrap()
                .basis
                .confidence,
            "medium"
        );
        let wk = forecast(&s, &g(), "claude", "week").unwrap();
        assert_eq!(
            (wk.basis.method.as_str(), wk.basis.confidence.as_str()),
            ("pace", "low")
        );
        let none = forecast(
            &snap(vec![window("5h", "5H", 3.0, 290, 300)]),
            &g(),
            "claude",
            "5h",
        );
        assert_eq!(none.unwrap().basis.confidence, "none");

        let e = forecast(&s, &g(), "claude", "month").unwrap_err();
        assert!(e.contains("5h") && e.contains("7d"), "{e}");
        let e = forecast(&s, &g(), "gemini", "5h").unwrap_err();
        assert!(e.contains("claude"), "{e}");
    }

    #[test]
    fn would_fit_arithmetic() {
        // 5H: 60% used out of 3M tokens counted, burning 20 points/hour, resets in 2 h.
        let mut five = burning(60.0, 20.0, 120);
        five.window_tokens = Some(3_000_000);
        // WK: 30% used out of 30M tokens, 0.5 points/hour
        let mut week = window("7d", "WK", 30.0, 4000, 10080);
        week.window_tokens = Some(30_000_000);
        week.rate_per_hour = Some(0.5);
        let s = snap(vec![five, week]);

        // 1M tokens = 20 points of 5H (60/3M per token) and 1 point of WK
        let f = would_fit(&s, &g(), "claude", Some(1_000_000.0), None).unwrap();
        assert_eq!(f.fits, Some(true));
        let w = &f.windows[0];
        assert_eq!(w.cost_by_tokens, Some(20.0));
        assert_eq!(
            (w.estimated_cost_percent, w.projected_percent),
            (Some(20.0), Some(80.0))
        );
        assert_eq!(f.windows[1].cost_by_tokens, Some(1.0));
        assert_eq!(f.remaining_percent, Some(40.0));
        assert_eq!(f.limiting_window.as_deref(), Some("5h"));

        // 2.5M tokens = 50 points: 110% of 5H, so it doesn't fit, and the advice says why
        let f = would_fit(&s, &g(), "claude", Some(2_500_000.0), None).unwrap();
        assert_eq!(f.fits, Some(false));
        assert_eq!(f.windows[0].projected_percent, Some(110.0));
        assert_eq!(f.windows[1].fits, Some(true));
        assert!(
            f.basis.last().unwrap().contains("resets in 2h 0m"),
            "{:?}",
            f.basis
        );

        // 90 min at 20 points/hour = 30 points: fits; 3 h would be 60, but the window resets
        // after 2 h, so only 40 points land in it: exactly full, still fits
        let f = would_fit(&s, &g(), "claude", None, Some(90.0)).unwrap();
        assert_eq!(f.windows[0].cost_by_time, Some(30.0));
        assert_eq!(f.fits, Some(true));
        let f = would_fit(&s, &g(), "claude", None, Some(180.0)).unwrap();
        assert_eq!(f.windows[0].cost_by_time, Some(40.0));
        assert_eq!(f.windows[0].projected_percent, Some(100.0));
        assert_eq!(f.fits, Some(true));

        // both given: the larger estimate counts (tokens say 20, time says 30)
        let f = would_fit(&s, &g(), "claude", Some(1_000_000.0), Some(90.0)).unwrap();
        assert_eq!(f.windows[0].estimated_cost_percent, Some(30.0));

        // nothing to go by: `fits` is unknown rather than a guess
        let bare = snap(vec![window("5h", "5H", 40.0, 120, 300)]);
        let f = would_fit(&bare, &g(), "claude", Some(1_000_000.0), Some(30.0)).unwrap();
        assert_eq!(f.fits, None);
        assert_eq!(f.windows[0].estimated_cost_percent, None);
        // too little counted in the window to trust a ratio
        let mut tiny = window("5h", "5H", 0.4, 290, 300);
        tiny.window_tokens = Some(5_000);
        let f = would_fit(&snap(vec![tiny]), &g(), "claude", Some(1_000_000.0), None).unwrap();
        assert_eq!(f.fits, None);
        // a full window fits nothing, estimate or not
        let f = would_fit(
            &snap(vec![window("5h", "5H", 100.0, 30, 300)]),
            &g(),
            "claude",
            None,
            Some(5.0),
        )
        .unwrap();
        assert_eq!(f.fits, Some(false));

        assert!(would_fit(&s, &g(), "claude", None, None).is_err());
        assert!(would_fit(&s, &g(), "claude", Some(-5.0), Some(f64::NAN)).is_err());
        assert!(would_fit(&s, &g(), "codex", Some(1.0), None).is_err());
        assert!(would_fit(&snap(vec![]), &g(), "claude", Some(1.0), None).is_err());
    }

    #[test]
    fn only_heavy_tools_are_judged() {
        let heavy = |name: &str, input: Value| heavy_tool(name, &input);
        assert_eq!(
            heavy("Agent", json!({ "prompt": "x" })),
            Some(Heavy::Subagent)
        );
        assert_eq!(heavy("Task", json!({})), Some(Heavy::Subagent));
        assert_eq!(heavy("Read", json!({ "file_path": "/a" })), None);
        assert_eq!(heavy("Grep", json!({})), None);
        assert_eq!(heavy("mcp__x__y", json!({})), None);

        let bash = |cmd: &str| heavy("Bash", json!({ "command": cmd }));
        assert_eq!(bash("ls -la"), None);
        assert_eq!(bash("git status && git diff"), None);
        assert_eq!(bash("cargo test --workspace"), Some(Heavy::LongCommand));
        assert_eq!(
            bash("cd app && RUSTFLAGS=-Dwarnings cargo build"),
            Some(Heavy::LongCommand)
        );
        assert_eq!(
            bash("npm run build 2>&1 | tail -5"),
            Some(Heavy::LongCommand)
        );
        assert_eq!(bash("npm run lint"), None);
        assert_eq!(bash("npx tauri build"), Some(Heavy::LongCommand));
        assert_eq!(bash("/usr/bin/make -j8"), Some(Heavy::LongCommand));
        assert_eq!(bash("echo cargo build"), None);
        assert_eq!(
            heavy("Bash", json!({ "command": "ls", "timeout": 600000 })),
            Some(Heavy::LongCommand)
        );
        assert_eq!(
            heavy("Bash", json!({ "command": "ls", "timeout": 120000 })),
            None
        );
        assert_eq!(
            heavy(
                "Bash",
                json!({ "command": "ls", "run_in_background": true })
            ),
            Some(Heavy::Background)
        );

        let big = "x".repeat(BIG_WRITE_CHARS);
        assert_eq!(
            heavy("Write", json!({ "content": big })),
            Some(Heavy::BigWrite)
        );
        assert_eq!(heavy("Write", json!({ "content": "short" })), None);
        assert_eq!(
            heavy("Edit", json!({ "new_string": big })),
            Some(Heavy::BigWrite)
        );
        assert_eq!(heavy("Edit", json!({ "new_string": "a" })), None);
        let edits: Vec<Value> = (0..10).map(|_| json!({ "new_string": "a" })).collect();
        assert_eq!(
            heavy("MultiEdit", json!({ "edits": edits })),
            Some(Heavy::BigWrite)
        );
        assert_eq!(
            heavy("MultiEdit", json!({ "edits": [{ "new_string": "a" }] })),
            None
        );
        // odd shapes are simply not heavy
        assert_eq!(heavy("Bash", json!(null)), None);
        assert_eq!(heavy("Write", json!({ "content": 7 })), None);
        assert_eq!(heavy("MultiEdit", json!({ "edits": "no" })), None);
    }

    #[test]
    fn verdicts_warn_by_default_and_block_only_when_asked() {
        let agent = json!({ "prompt": "refactor everything" });
        let run = |s: &Snapshot, g: &GuardSettings, tool: &str, input: &Value| {
            judge(s, g, "claude", tool, input, Lang::En)
        };
        let calm = snap(vec![
            window("5h", "5H", 40.0, 120, 300),
            window("7d", "WK", 20.0, 4000, 10080),
        ]);
        let near = snap(vec![
            window("5h", "5H", 86.0, 42, 300),
            window("7d", "WK", 20.0, 4000, 10080),
        ]);
        let full = snap(vec![
            window("5h", "5H", 96.0, 12, 300),
            window("7d", "WK", 20.0, 4000, 10080),
        ]);

        assert_eq!(run(&calm, &g(), "Agent", &agent).action, Action::Allow);
        // a light tool is never judged, however full the window
        let v = run(&full, &strict(), "Read", &json!({ "file_path": "/a" }));
        assert_eq!((v.action, v.heavy), (Action::Allow, None));

        let v = run(&near, &g(), "Agent", &agent);
        assert_eq!((v.action, v.level), (Action::Warn, Level::Warn));
        assert_eq!(v.window.as_ref().unwrap().id, "5h");
        assert!(
            v.message
                .starts_with("AgentMeter: Claude 5H is at 86% (resets in 42m, at "),
            "{}",
            v.message
        );
        assert!(v.message.contains("heavy step (subagent)"));
        assert!(!v.message.contains('\n'));
        // strict mode still only warns below the limit
        assert_eq!(run(&near, &strict(), "Agent", &agent).action, Action::Warn);

        // at the limit: the default still lets it through, strict mode blocks with a way out
        let v = run(&full, &g(), "Agent", &agent);
        assert_eq!((v.action, v.level), (Action::Warn, Level::Critical));
        let v = run(&full, &strict(), "Agent", &agent);
        assert_eq!(v.action, Action::Block);
        assert!(
            v.message.contains("blocked this Agent call (subagent)"),
            "{}",
            v.message
        );
        assert!(
            v.message
                .contains("resets in 12m — wait for it, or switch to a lighter model"),
            "{}",
            v.message
        );
        let ko = judge(&full, &strict(), "claude", "Agent", &agent, Lang::Ko);
        assert!(
            ko.message.contains("12분 뒤 리셋됩니다") && ko.message.contains("차단"),
            "{}",
            ko.message
        );

        // the forecast alone can make it critical, and the message says when it runs out
        let racing = snap(vec![burning(92.0, 60.0, 120)]);
        let v = run(
            &racing,
            &strict(),
            "Bash",
            &json!({ "command": "cargo test" }),
        );
        assert_eq!(v.action, Action::Block);
        assert!(
            v.message.contains("at this pace it runs out in 8m"),
            "{}",
            v.message
        );

        // the weekly window counts too, and the worst one is named
        let week = snap(vec![
            window("5h", "5H", 82.0, 42, 300),
            window("7d", "WK", 97.0, 900, 10080),
        ]);
        let v = run(&week, &strict(), "Agent", &agent);
        assert_eq!(
            (v.action, v.window.unwrap().id.as_str()),
            (Action::Block, "7d")
        );

        // switched off, allow-listed, or no data: always allow
        let off = GuardSettings {
            enabled: false,
            ..strict()
        };
        assert_eq!(run(&full, &off, "Agent", &agent).action, Action::Allow);
        let listed = GuardSettings {
            allow_tools: vec!["agent".into(), "mcp__*".into()],
            ..strict()
        };
        assert_eq!(run(&full, &listed, "Agent", &agent).action, Action::Allow);
        assert_eq!(
            run(&full, &listed, "Bash", &json!({ "command": "make" })).action,
            Action::Block
        );
        assert_eq!(
            run(&snap(vec![]), &strict(), "Agent", &agent).action,
            Action::Allow
        );
        assert_eq!(
            judge(&full, &strict(), "codex", "Agent", &agent, Lang::En).action,
            Action::Allow
        );
        // a model-specific window at 100% is not this session's problem
        let mut opus = window("7d_opus", "Opus", 100.0, 900, 10080);
        opus.minor = true;
        assert_eq!(
            run(&snap(vec![opus]), &strict(), "Agent", &agent).action,
            Action::Allow
        );
    }

    #[test]
    fn the_days_record_counts_and_cools_down() {
        let agent = json!({});
        let near = snap(vec![window("5h", "5H", 86.0, 42, 300)]);
        let full = snap(vec![window("5h", "5H", 96.0, 12, 300)]);
        let warn = || judge(&near, &g(), "claude", "Agent", &agent, Lang::En);
        let block = || judge(&full, &strict(), "claude", "Agent", &agent, Lang::En);
        let mut st = GuardState::default();

        let (v, changed) = st.record(warn(), "s1", "claude", "Agent", NOW);
        assert!(changed && v.action == Action::Warn);
        // the same session, the same window, a minute later: said already
        let (v, changed) = st.record(warn(), "s1", "claude", "Agent", NOW + MIN);
        assert!(!changed && v.action == Action::Allow && v.message.is_empty());
        // another session hasn't heard it; and after the cool-down it is worth repeating
        assert_eq!(
            st.record(warn(), "s2", "claude", "Agent", NOW + MIN)
                .0
                .action,
            Action::Warn
        );
        let later = NOW + WARN_COOLDOWN_MS + MIN;
        assert_eq!(
            st.record(warn(), "s1", "claude", "Agent", later).0.action,
            Action::Warn
        );
        // blocks are never swallowed
        for i in 0..2 {
            let (v, changed) = st.record(block(), "s1", "claude", "Agent", later + i);
            assert!(changed && v.action == Action::Block);
        }
        assert_eq!(st.today(later), GuardDay { warn: 3, block: 2 });
        let last = st.last.clone().unwrap();
        assert_eq!(
            (last.action, last.tool.as_str(), last.window.as_str()),
            (Action::Block, "Agent", "5h")
        );
        // an allow leaves no trace
        let calm = judge(&snap(vec![]), &g(), "claude", "Agent", &agent, Lang::En);
        assert!(!st.record(calm, "s1", "claude", "Agent", later).1);

        // it survives the disk, and old days fall off
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("guard-state.json");
        st.save(&path);
        assert_eq!(GuardState::load(&path), st);
        let v: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["days"][day_key(later)]["block"], json!(2));
        let much_later = later + 20 * DAY;
        st.record(block(), "s1", "claude", "Agent", much_later);
        assert_eq!(st.days.len(), 1);
        assert_eq!(st.today(much_later).block, 1);
        // a missing or mangled file is an empty record, not an error
        assert_eq!(
            GuardState::load(&dir.path().join("nope.json")),
            GuardState::default()
        );
        std::fs::write(&path, b"{ not json").unwrap();
        assert_eq!(GuardState::load(&path), GuardState::default());
    }

    #[test]
    fn session_brief_is_one_line() {
        let s = snap(vec![
            burning(78.0, 30.0, 160),
            window("7d", "WK", 23.0, 4000, 10080),
        ]);
        let p = provider_status(&s, &g(), "claude").unwrap();
        let line = brief(&p, NOW, Lang::En).unwrap();
        assert_eq!(
            line,
            "AgentMeter budget — Claude: 5H 78% used (resets in 2h 40m) · WK 23% used (resets \
             in 2d 18h) · $4.20 today (API-price estimate). At the current pace 5H runs out in \
             44m, before it resets."
        );
        assert!(brief(&p, NOW, Lang::Ko)
            .unwrap()
            .contains("5H 78% 사용 (2시간 40분 뒤 리셋)"));
        let empty = provider_status(&snap(vec![]), &g(), "claude").unwrap();
        assert_eq!(brief(&empty, NOW, Lang::En), None);
    }

    #[test]
    fn language_and_countdowns() {
        assert_eq!(Lang::from_setting("ko", None), Lang::Ko);
        assert_eq!(Lang::from_setting("en", Some("ko-KR")), Lang::En);
        assert_eq!(Lang::from_setting("auto", Some("ko-KR")), Lang::Ko);
        assert_eq!(Lang::from_setting("auto", Some("ja-JP")), Lang::En);
        assert_eq!(Lang::from_setting("auto", None), Lang::En);
        assert_eq!(fmt_left(2 * HOUR + 13 * MIN, Lang::Ko), "2시간 13분");
        assert_eq!(fmt_left(26 * HOUR, Lang::En), "1d 2h");
        assert_eq!(fmt_left(30_000, Lang::En), "1m");
        assert_eq!(fmt_left(-5, Lang::En), "0m");
        assert_eq!(fmt_clock(NOW).len(), 5);
    }
}
