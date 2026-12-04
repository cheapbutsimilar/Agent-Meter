//! `agentmeter statusline`: one line for Claude Code's status line (or tmux, waybar, …).
//!
//! ```text
//! 5h 78% ↻15:40 · wk 23% · $4.2 today
//! ```
//!
//! It is run often, so it only reads the cache the app keeps: no network, nothing written,
//! stdin never waited for. Whatever happens it prints a line and exits 0, because Claude Code
//! blanks the status line of a command that fails or prints nothing.

use crate::args::Args;
use crate::store::{Loaded, Store};
use agentmeter_core::guard::{self, fmt_clock, Level, ProviderReading, Status, WindowReading};
use agentmeter_core::serde_json::{self, json};
use agentmeter_core::time::{now_ms, DAY, MIN};
use std::io::{IsTerminal, Write};
use std::time::Duration;

/// Limits read longer ago than this get an "(…m old)" note.
const OLD_MS: i64 = 15 * MIN;
const DEFAULT_WIDTH: usize = 100;
const MAX_WIDTH: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reset {
    Clock,
    Relative,
    Off,
}

#[derive(Debug, Clone)]
pub struct Opts {
    /// Agent ids; "all" = every agent with data.
    pub providers: Vec<String>,
    /// Window ids to show; empty = the agent's main windows.
    pub windows: Vec<String>,
    pub remaining: bool,
    pub reset: Reset,
    pub color: bool,
    pub width: usize,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            providers: vec!["claude".into()],
            windows: vec![],
            remaining: false,
            reset: Reset::Clock,
            color: false,
            width: DEFAULT_WIDTH,
        }
    }
}

struct Seg {
    plain: String,
    colored: String,
    /// Which agent it belongs to (segments of one agent are joined with " · ").
    group: usize,
    /// What goes first when the line is too wide: the lowest number.
    keep: u8,
}

fn paint(text: &str, level: Level) -> String {
    match level {
        Level::Ok => text.to_string(),
        Level::Warn => format!("\x1b[33m{text}\x1b[0m"),
        Level::Critical => format!("\x1b[31m{text}\x1b[0m"),
    }
}

/// "1h12m" / "2d18h" / "42m": a countdown short enough for a status line.
fn short_left(ms: i64) -> String {
    let m = (ms.max(0) + 59_999) / 60_000;
    let (d, h, mm) = (m / 1440, (m % 1440) / 60, m % 60);
    match (d > 0, h > 0) {
        (true, _) => format!("{d}d{h}h"),
        (false, true) => format!("{h}h{mm}m"),
        (false, false) => format!("{mm}m"),
    }
}

fn money(usd: f64) -> String {
    if usd >= 100.0 {
        format!("${:.0}", usd)
    } else {
        format!("${:.1}", usd)
    }
}

fn window_seg(w: &WindowReading, o: &Opts, now: i64, group: usize, keep: u8) -> Seg {
    let label = w.label.to_lowercase();
    let number = if o.remaining {
        format!("{}% left", w.remaining_percent.round() as i64)
    } else {
        format!("{}%", w.used_percent.round() as i64)
    };
    let mut tail = String::new();
    if let Some(r) = w.resets_at.filter(|r| *r > now) {
        match o.reset {
            // a clock time only says something for today's resets
            Reset::Clock if r - now < DAY => tail.push_str(&format!(" ↻{}", fmt_clock(r))),
            Reset::Relative => tail.push_str(&format!(" ↻{}", short_left(r - now))),
            _ => {}
        }
    }
    let mut out = String::new();
    if let (true, Some(eta)) = (w.exhaust_before_reset, w.eta.filter(|e| *e > now)) {
        out = match o.reset {
            Reset::Relative => format!(" out~{}", short_left(eta - now)),
            _ => format!(" out~{}", fmt_clock(eta)),
        };
    }
    Seg {
        plain: format!("{label} {number}{tail}{out}"),
        colored: format!(
            "{label} {}{tail}{}",
            paint(&number, w.level),
            if out.is_empty() {
                String::new()
            } else {
                paint(&out, w.level.max(Level::Warn))
            }
        ),
        group,
        keep,
    }
}

fn plain_seg(text: String, group: usize, keep: u8, dim: bool) -> Seg {
    Seg {
        colored: if dim {
            format!("\x1b[2m{text}\x1b[0m")
        } else {
            text.clone()
        },
        plain: text,
        group,
        keep,
    }
}

/// The windows to show for an agent: the ones asked for, or its main ones.
fn pick_windows<'a>(p: &'a ProviderReading, wanted: &[String]) -> Vec<&'a WindowReading> {
    if wanted.is_empty() {
        return p.windows.iter().filter(|w| !w.minor).collect();
    }
    let mut out: Vec<&WindowReading> = vec![];
    for q in wanted {
        if let Some(w) = guard::find_window(p, q) {
            if !out.iter().any(|x| x.id == w.id) {
                out.push(w);
            }
        }
    }
    out
}

fn picked_providers<'a>(
    status: &'a Status,
    o: &Opts,
) -> Vec<(String, Option<&'a ProviderReading>)> {
    if o.providers.iter().any(|p| p == "all") {
        return status
            .providers
            .iter()
            .map(|p| (p.id.clone(), Some(p)))
            .collect();
    }
    o.providers
        .iter()
        .map(|id| (id.clone(), status.providers.iter().find(|p| &p.id == id)))
        .collect()
}

fn join(segs: &[Seg], names: &[String], color: bool) -> String {
    let mut line = String::new();
    let mut last_group = None;
    for s in segs {
        match last_group {
            None => {}
            Some(g) if g == s.group => line.push_str(" · "),
            Some(_) => line.push_str(" | "),
        }
        if last_group != Some(s.group) && names.len() > 1 {
            line.push_str(&names[s.group]);
            line.push(' ');
        }
        line.push_str(if color { &s.colored } else { &s.plain });
        last_group = Some(s.group);
    }
    line
}

/// The line. `saved_at` is when the cache was written (None: there is none).
pub fn render(status: &Status, saved_at: Option<i64>, o: &Opts) -> String {
    let now = status.at;
    let picked = picked_providers(status, o);
    let width = o.width.max(20);
    if picked.iter().all(|(_, p)| p.is_none()) {
        let line = match saved_at {
            None => "AgentMeter: no data yet (start the app)".into(),
            Some(_) => format!("AgentMeter: no {} data", o.providers.join("/")),
        };
        return cut(line, width);
    }
    let names: Vec<String> = picked.iter().map(|(id, _)| id.clone()).collect();
    let mut segs: Vec<Seg> = vec![];
    for (group, (_, p)) in picked.iter().enumerate() {
        let Some(p) = p else {
            segs.push(plain_seg("no data".into(), group, 3, false));
            continue;
        };
        let windows = pick_windows(p, &o.windows);
        if windows.is_empty() {
            segs.push(plain_seg("no limit data".into(), group, 3, false));
        }
        for (i, w) in windows.iter().enumerate() {
            let keep = 200u8.saturating_sub(i as u8).max(10);
            segs.push(window_seg(w, o, now, group, keep));
        }
        if p.cost_today >= 0.05 {
            segs.push(plain_seg(
                format!("{} today", money(p.cost_today)),
                group,
                2,
                false,
            ));
        }
        // how old the limit reading is, when it is old enough to matter
        let read_at = if windows.iter().any(|w| w.source == "api") {
            p.limits_at.or(saved_at)
        } else {
            saved_at
        };
        if let Some(age) = read_at.map(|t| now - t).filter(|a| *a > OLD_MS) {
            if !windows.is_empty() {
                segs.push(plain_seg(
                    format!("({} old)", short_left(age)),
                    group,
                    1,
                    true,
                ));
            }
        }
    }
    // too wide: drop the least important segment until it fits
    while segs.len() > 1 && join(&segs, &names, false).chars().count() > width {
        let weakest = segs
            .iter()
            .enumerate()
            .min_by_key(|(i, s)| (s.keep, std::cmp::Reverse(*i)))
            .map(|(i, _)| i)
            .unwrap_or(segs.len() - 1);
        segs.remove(weakest);
    }
    let plain = join(&segs, &names, false);
    if plain.chars().count() > width {
        return cut(plain, width);
    }
    join(&segs, &names, o.color)
}

fn cut(line: String, width: usize) -> String {
    if line.chars().count() <= width {
        return line;
    }
    let head: String = line.chars().take(width.saturating_sub(1)).collect();
    format!("{head}…")
}

/// `--json`: the same reading as data (for tmux, waybar, Starship, scripts).
pub fn render_json(status: &Status, saved_at: Option<i64>, o: &Opts, stale: bool) -> String {
    let providers: Vec<serde_json::Value> = picked_providers(status, o)
        .into_iter()
        .filter_map(|(_, p)| p)
        .map(|p| {
            let mut p = p.clone();
            if !o.windows.is_empty() {
                let ids: Vec<String> = pick_windows(&p, &o.windows)
                    .iter()
                    .map(|w| w.id.clone())
                    .collect();
                p.windows.retain(|w| ids.contains(&w.id));
            }
            serde_json::to_value(p).unwrap_or(serde_json::Value::Null)
        })
        .collect();
    json!({
        "at": status.at,
        "savedAt": saved_at,
        "ageSeconds": saved_at.map(|t| (status.at - t).max(0) / 1000),
        "stale": stale,
        "providers": providers,
    })
    .to_string()
}

fn terminal_width(args: &Args, columns: Option<&str>) -> usize {
    args.num("max-width")
        .map(|w| w as usize)
        .or_else(|| {
            // Claude Code puts the terminal's width in COLUMNS; leave room for its padding
            columns
                .and_then(|c| c.trim().parse::<usize>().ok())
                .filter(|c| *c > 0)
                .map(|c| c.saturating_sub(4).min(MAX_WIDTH))
        })
        .unwrap_or(DEFAULT_WIDTH)
        .clamp(20, 400)
}

pub fn options(args: &Args, store: &Store, tty: bool) -> Opts {
    let providers = args.list("provider");
    let remaining = match args.get("value") {
        Some("remaining") => true,
        Some("auto") => store.settings.value_mode == "remaining",
        _ => false,
    };
    Opts {
        providers: if providers.is_empty() {
            vec!["claude".into()]
        } else {
            providers
        },
        windows: args.list("windows"),
        remaining,
        reset: match args.get("reset") {
            Some("relative") => Reset::Relative,
            Some("none") | Some("off") => Reset::Off,
            _ => Reset::Clock,
        },
        color: if args.has("no-color") {
            false
        } else {
            args.has("ansi") || (tty && store.env.var("NO_COLOR").is_none())
        },
        width: terminal_width(args, store.env.var("COLUMNS")),
    }
}

pub const VALUE_OPTS: [&str; 6] = [
    "provider",
    "windows",
    "value",
    "reset",
    "max-width",
    "timeout",
];
pub const SWITCHES: [&str; 4] = ["json", "ansi", "no-color", "refresh"];

fn load(store: &Store, args: &Args, o: &Opts) -> Loaded {
    let mut loaded = store.load(now_ms());
    if args.has("refresh") && loaded.is_stale(now_ms()) {
        let wait = args.num("timeout").unwrap_or(1500.0).clamp(0.0, 10_000.0);
        let first = o.providers.first().map(|s| s.as_str()).unwrap_or("claude");
        let provider = if first == "all" { "all" } else { first };
        if store.refresh_in_background(provider, Duration::from_millis(wait as u64)) {
            loaded = store.load(now_ms());
        }
    }
    loaded
}

pub fn run(raw: &[String]) -> i32 {
    // whatever goes wrong, the status line gets a line and a clean exit
    std::panic::set_hook(Box::new(|_| {
        let _ = writeln!(std::io::stdout(), "AgentMeter: unavailable");
        std::process::exit(0);
    }));
    // Claude Code pipes session JSON to stdin. It isn't needed, so it is never waited for:
    // a helper thread swallows it, and the process ends without it.
    if !std::io::stdin().is_terminal() {
        std::thread::spawn(|| {
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        });
    }
    let args = Args::parse(raw, &VALUE_OPTS, &SWITCHES);
    let store = Store::open();
    let o = options(&args, &store, std::io::stdout().is_terminal());
    let loaded = load(&store, &args, &o);
    let status = guard::status(&loaded.snapshot, &store.settings.guard);
    let line = if args.has("json") {
        let stale = loaded.is_stale(status.at);
        render_json(&status, loaded.saved_at, &o, stale)
    } else {
        render(&status, loaded.saved_at, &o)
    };
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testing::{empty, with_claude};
    use agentmeter_core::settings::GuardSettings;
    use agentmeter_core::time::HOUR;

    fn window(id: &str, label: &str, used: f64, resets_at: Option<i64>, now: i64) -> WindowReading {
        WindowReading {
            id: id.into(),
            label: label.into(),
            used_percent: used,
            remaining_percent: 100.0 - used,
            resets_at,
            resets_in_minutes: resets_at.map(|r| (r - now) / MIN),
            rate_per_hour: None,
            eta: None,
            eta_in_minutes: None,
            exhaust_before_reset: false,
            level: if used >= 95.0 {
                Level::Critical
            } else if used >= 80.0 {
                Level::Warn
            } else {
                Level::Ok
            },
            source: "api".into(),
            minor: false,
            window_minutes: Some(if id == "5h" { 300 } else { 10080 }),
            window_tokens: None,
            rate_basis: None,
        }
    }

    fn status(now: i64, five: f64, week: f64, cost: f64) -> Status {
        Status {
            at: now,
            providers: vec![ProviderReading {
                id: "claude".into(),
                name: "Claude".into(),
                plan: None,
                level: Level::Ok,
                windows: vec![
                    window("5h", "5H", five, Some(now + 100 * MIN), now),
                    window("7d", "WK", week, Some(now + 70 * HOUR), now),
                ],
                cost_today: cost,
                tokens_today: 0,
                limits_at: Some(now - MIN),
                api_error: None,
            }],
        }
    }

    const NOW: i64 = 1_800_000_000_000;

    #[test]
    fn the_line() {
        let st = status(NOW, 78.0, 23.0, 4.2);
        let o = Opts::default();
        let reset = fmt_clock(NOW + 100 * MIN);
        let line = render(&st, Some(NOW), &o);
        assert_eq!(line, format!("5h 78% ↻{reset} · wk 23% · $4.2 today"));
        assert!(!line.contains('\x1b') && !line.contains('\n'));

        // remaining instead of used says so; relative resets show for every window
        let left = Opts {
            remaining: true,
            reset: Reset::Relative,
            ..Opts::default()
        };
        assert_eq!(
            render(&st, Some(NOW), &left),
            "5h 22% left ↻1h40m · wk 77% left ↻2d22h · $4.2 today"
        );
        let bare = Opts {
            reset: Reset::Off,
            windows: vec!["weekly".into()],
            ..Opts::default()
        };
        assert_eq!(render(&st, Some(NOW), &bare), "wk 23% · $4.2 today");
        // nothing spent today: no cost segment; big sums lose the decimals
        assert_eq!(
            render(&status(NOW, 5.0, 1.0, 0.0), Some(NOW), &bare),
            "wk 1%"
        );
        assert!(render(&status(NOW, 5.0, 1.0, 123.4), Some(NOW), &bare).ends_with("$123 today"));
    }

    #[test]
    fn forecast_and_colour() {
        let mut st = status(NOW, 88.0, 23.0, 0.0);
        st.providers[0].windows[0].exhaust_before_reset = true;
        st.providers[0].windows[0].eta = Some(NOW + 30 * MIN);
        let out = fmt_clock(NOW + 30 * MIN);
        let reset = fmt_clock(NOW + 100 * MIN);
        let plain = render(&st, Some(NOW), &Opts::default());
        assert_eq!(plain, format!("5h 88% ↻{reset} out~{out} · wk 23%"));
        let colour = Opts {
            color: true,
            ..Opts::default()
        };
        let line = render(&st, Some(NOW), &colour);
        assert!(line.contains("\x1b[33m88%\x1b[0m"), "{line:?}");
        assert!(
            line.contains("wk 23%"),
            "calm windows stay uncoloured: {line:?}"
        );
        let red = render(&status(NOW, 97.0, 23.0, 0.0), Some(NOW), &colour);
        assert!(red.contains("\x1b[31m97%\x1b[0m"), "{red:?}");
    }

    #[test]
    fn old_readings_missing_data_and_narrow_terminals() {
        let mut st = status(NOW, 78.0, 23.0, 4.2);
        st.providers[0].limits_at = Some(NOW - 50 * MIN);
        let line = render(&st, Some(NOW), &Opts::default());
        assert!(line.ends_with("$4.2 today · (50m old)"), "{line}");

        // narrow: the note goes first, then the cost, then the later windows
        let narrow = |width| Opts {
            width,
            ..Opts::default()
        };
        let reset = fmt_clock(NOW + 100 * MIN);
        assert_eq!(
            render(&st, Some(NOW), &narrow(38)),
            format!("5h 78% ↻{reset} · wk 23% · $4.2 today")
        );
        assert_eq!(
            render(&st, Some(NOW), &narrow(30)),
            format!("5h 78% ↻{reset} · wk 23%")
        );
        assert_eq!(
            render(&st, Some(NOW), &narrow(21)),
            format!("5h 78% ↻{reset}")
        );
        let long = Opts {
            providers: vec!["a-very-long-agent-name-that-does-not-exist".into()],
            width: 20,
            ..Opts::default()
        };
        let cut = render(&st, Some(NOW), &long);
        assert_eq!(cut.chars().count(), 20);
        assert!(cut.ends_with('…'));

        // no cache at all, or none for this agent: still a line
        let nothing = Status {
            at: NOW,
            providers: vec![],
        };
        assert_eq!(
            render(&nothing, None, &Opts::default()),
            "AgentMeter: no data yet (start the app)"
        );
        assert_eq!(
            render(&nothing, Some(NOW), &Opts::default()),
            "AgentMeter: no claude data"
        );
        let mut no_limits = status(NOW, 0.0, 0.0, 1.25);
        no_limits.providers[0].windows.clear();
        assert_eq!(
            render(&no_limits, Some(NOW), &Opts::default()),
            "no limit data · $1.2 today"
        );

        // several agents: each named
        let mut two = status(NOW, 78.0, 23.0, 0.0);
        let mut codex = two.providers[0].clone();
        codex.id = "codex".into();
        codex.windows.truncate(1);
        codex.windows[0].used_percent = 12.0;
        two.providers.push(codex);
        let both = Opts {
            providers: vec!["claude".into(), "codex".into(), "gemini".into()],
            reset: Reset::Off,
            ..Opts::default()
        };
        assert_eq!(
            render(&two, Some(NOW), &both),
            "claude 5h 78% · wk 23% | codex 5h 12% | gemini no data"
        );
        let all = Opts {
            providers: vec!["all".into()],
            reset: Reset::Off,
            ..Opts::default()
        };
        assert_eq!(
            render(&two, Some(NOW), &all),
            "claude 5h 78% · wk 23% | codex 5h 12%"
        );
    }

    #[test]
    fn json_for_other_bars() {
        let st = status(NOW, 78.0, 23.0, 4.2);
        let o = Opts {
            windows: vec!["5h".into()],
            ..Opts::default()
        };
        let line = render_json(&st, Some(NOW - 5000), &o, false);
        assert!(!line.contains('\n'));
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["at"], json!(NOW));
        assert_eq!(v["ageSeconds"], json!(5));
        assert_eq!(v["providers"][0]["id"], json!("claude"));
        let w = &v["providers"][0]["windows"];
        assert_eq!(w.as_array().unwrap().len(), 1);
        assert_eq!(w[0]["usedPercent"], json!(78.0));
        assert_eq!(w[0]["resetsAt"], json!(NOW + 100 * MIN));
        assert!(w[0].get("eta").is_some() && w[0].get("label").is_some());
        // no data: still valid JSON with an empty list
        let none = Status {
            at: NOW,
            providers: vec![],
        };
        let v: serde_json::Value =
            serde_json::from_str(&render_json(&none, None, &o, true)).unwrap();
        assert_eq!(v["providers"], json!([]));
        assert_eq!(v["savedAt"], json!(null));
    }

    #[test]
    fn options_and_the_cache_end_to_end() {
        let f = with_claude(78.0, 23.0);
        let store = f.store();
        let parse = |s: &str| {
            let raw: Vec<String> = s.split_whitespace().map(String::from).collect();
            Args::parse(&raw, &VALUE_OPTS, &SWITCHES)
        };
        let o = options(&parse(""), &store, false);
        assert_eq!(o.providers, vec!["claude"]);
        assert!(!o.color && !o.remaining && o.reset == Reset::Clock);
        assert_eq!(o.width, DEFAULT_WIDTH);
        // a terminal gets colour unless told otherwise; --ansi forces it through a pipe
        assert!(options(&parse(""), &store, true).color);
        assert!(!options(&parse("--no-color"), &store, true).color);
        assert!(options(&parse("--ansi"), &store, false).color);
        let o = options(
            &parse("--provider codex,claude --windows 5h,7d --value auto --reset relative --max-width 60"),
            &store,
            false,
        );
        assert_eq!(o.providers, vec!["codex", "claude"]);
        assert_eq!(o.windows, vec!["5h", "7d"]);
        assert!(o.remaining, "auto follows the app's used/remaining setting");
        assert_eq!((o.reset, o.width), (Reset::Relative, 60));
        assert_eq!(terminal_width(&parse(""), Some("84")), 80);
        assert_eq!(terminal_width(&parse(""), Some("300")), MAX_WIDTH);
        assert_eq!(terminal_width(&parse(""), Some("junk")), DEFAULT_WIDTH);

        // the real path: cache → snapshot → reading → line
        let loaded = store.load(f.now);
        let status = guard::status(&loaded.snapshot, &GuardSettings::default());
        let line = render(&status, loaded.saved_at, &Opts::default());
        assert!(line.starts_with("5h 78% ↻"), "{line}");
        assert!(line.contains(" · wk 23%"), "{line}");

        let e = empty();
        let loaded = e.store().load(e.now);
        let status = guard::status(&loaded.snapshot, &GuardSettings::default());
        assert_eq!(
            render(&status, loaded.saved_at, &Opts::default()),
            "AgentMeter: no data yet (start the app)"
        );
    }
}
