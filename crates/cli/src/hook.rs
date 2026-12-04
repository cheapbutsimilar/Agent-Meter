//! `agentmeter hook pre-tool` / `hook session-start`: Claude Code hooks.
//!
//! The PreToolUse hook reads the tool call from stdin and, for heavy calls only, checks the
//! agent's limits. By default it never stops anything: near a limit it lets the call through
//! with a one-line warning (shown to the user and added to the agent's context). Blocking is
//! opt-in (`--strict`, or `guard.mode = "block"` in the settings).
//!
//! It must never be the reason a tool call fails: unreadable input, missing data or a bug in
//! here all end as "allow" with exit code 0.

use crate::args::{split_list, Args};
use crate::store::Store;
use agentmeter_core::guard::{self, Action, GuardState};
use agentmeter_core::serde_json::{self, json, Value};
use agentmeter_core::settings::GuardSettings;
use agentmeter_core::time::now_ms;
use std::io::{IsTerminal, Read, Write};
use std::sync::mpsc;
use std::time::Duration;

/// Claude Code sends the hook's JSON right away; this is only so a stdin that never closes
/// can't hold the tool call up.
const STDIN_WAIT: Duration = Duration::from_secs(2);

pub const VALUE_OPTS: [&str; 7] = [
    "provider",
    "max-percent",
    "warn-percent",
    "min-minutes",
    "allow-tools",
    "mode",
    "timeout",
];
pub const SWITCHES: [&str; 4] = ["strict", "warn-only", "exit-code", "refresh"];

/// What the hook prints and how it exits.
#[derive(Debug, Default, PartialEq)]
pub struct Reply {
    pub stdout: Option<Value>,
    pub stderr: Option<String>,
    pub code: i32,
}

/// Read stdin without ever hanging on it (None: nothing usable arrived in time).
fn read_stdin() -> Option<String> {
    if std::io::stdin().is_terminal() {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::stdin()
            .take(8 * 1024 * 1024)
            .read_to_string(&mut s);
        let _ = tx.send(s);
    });
    rx.recv_timeout(STDIN_WAIT).ok()
}

/// The guard settings for this run: the saved ones, with the command line on top.
pub fn guard_settings(saved: &GuardSettings, args: &Args) -> GuardSettings {
    let mut g = saved.clone();
    match args.get("mode") {
        Some("block") => g.mode = "block".into(),
        Some("warn") => g.mode = "warn".into(),
        _ => {}
    }
    if args.has("strict") {
        g.mode = "block".into(); // `enabled: false` in the settings still switches it all off
    }
    if args.has("warn-only") {
        g.mode = "warn".into();
    }
    if let Some(x) = args.num("max-percent") {
        g.max_percent = x;
    }
    if let Some(x) = args.num("warn-percent") {
        g.warn_percent = x;
    }
    if let Some(x) = args.num("min-minutes") {
        g.min_minutes = x;
    }
    if let Some(list) = args.get("allow-tools") {
        // tool names keep their case ("Bash"); the list is matched without it
        g.allow_tools
            .extend(split_list(list).into_iter().filter(|t| !t.is_empty()));
    }
    g.sanitize();
    g
}

/// Decide about one PreToolUse event. `input` is what Claude Code sent on stdin.
pub fn pre_tool(store: &Store, args: &Args, input: Option<&str>, now: i64) -> Reply {
    let allow = Reply::default();
    let Some(event) = input.and_then(|s| serde_json::from_str::<Value>(s).ok()) else {
        return allow;
    };
    let text = |k: &str| event.get(k).and_then(Value::as_str).unwrap_or("");
    let event_name = text("hook_event_name");
    let tool = text("tool_name");
    if tool.is_empty() || !(event_name.is_empty() || event_name == "PreToolUse") {
        return allow;
    }
    let null = Value::Null;
    let tool_input = event.get("tool_input").unwrap_or(&null);
    let g = guard_settings(&store.settings.guard, args);
    let provider = args
        .list("provider")
        .into_iter()
        .next()
        .unwrap_or_else(|| "claude".into());
    let loaded = store.load(now);
    let verdict = guard::judge(
        &loaded.snapshot,
        &g,
        &provider,
        tool,
        tool_input,
        store.lang(),
    );
    if verdict.action == Action::Allow {
        return allow;
    }
    // today's count, and no repeating the same warning to the same session
    let path = store.guard_state_path();
    let mut state = GuardState::load(&path);
    let (verdict, changed) = state.record(verdict, text("session_id"), &provider, tool, now);
    if changed {
        state.save(&path);
    }
    match verdict.action {
        Action::Allow => allow,
        // No permission decision: the call goes through Claude Code's normal permission flow.
        Action::Warn => Reply {
            stdout: Some(json!({
                "systemMessage": verdict.message,
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "additionalContext": verdict.message,
                },
            })),
            ..Reply::default()
        },
        Action::Block if args.has("exit-code") => Reply {
            stdout: None,
            stderr: Some(verdict.message),
            code: 2,
        },
        Action::Block => Reply {
            stdout: Some(json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": verdict.message,
                },
            })),
            ..Reply::default()
        },
    }
}

/// One line on what is left, added to the session's context when it starts.
pub fn session_start(store: &Store, args: &Args, now: i64) -> Reply {
    let provider = args
        .list("provider")
        .into_iter()
        .next()
        .unwrap_or_else(|| "claude".into());
    let mut loaded = store.load(now);
    let mut now = now;
    if args.has("refresh") && loaded.is_stale(now) {
        let wait = args.num("timeout").unwrap_or(1500.0).clamp(0.0, 10_000.0);
        if store.refresh_in_background(&provider, Duration::from_millis(wait as u64)) {
            now = now_ms();
            loaded = store.load(now);
        }
    }
    let line = guard::provider_status(&loaded.snapshot, &store.settings.guard, &provider)
        .and_then(|p| guard::brief(&p, now, store.lang()));
    match line {
        None => Reply::default(),
        Some(line) => Reply {
            stdout: Some(json!({
                "hookSpecificOutput": {
                    "hookEventName": "SessionStart",
                    "additionalContext": line,
                },
            })),
            ..Reply::default()
        },
    }
}

fn emit(reply: Reply) -> i32 {
    if let Some(v) = &reply.stdout {
        let mut out = std::io::stdout();
        let _ = writeln!(out, "{v}");
        let _ = out.flush();
    }
    if let Some(e) = &reply.stderr {
        let _ = writeln!(std::io::stderr(), "{e}");
    }
    reply.code
}

pub fn run(raw: &[String]) -> i32 {
    // a bug in here must not fail the tool call: any panic ends as a silent allow
    std::panic::set_hook(Box::new(|_| std::process::exit(0)));
    let args = Args::parse(raw, &VALUE_OPTS, &SWITCHES);
    let store = Store::open();
    match args.rest.first().map(|s| s.as_str()) {
        Some("pre-tool") | Some("pretool") | Some("pre-tool-use") => {
            let input = read_stdin();
            emit(pre_tool(&store, &args, input.as_deref(), now_ms()))
        }
        Some("session-start") => {
            let _ = read_stdin(); // nothing in it is needed; just don't leave it unread
            emit(session_start(&store, &args, now_ms()))
        }
        other => {
            let _ = writeln!(
                std::io::stderr(),
                "agentmeter hook: unknown hook {:?} (pre-tool, session-start); allowing",
                other.unwrap_or("")
            );
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testing::{empty, with_claude, Fixture};
    use agentmeter_core::time::MIN;

    fn args(s: &str) -> Args {
        let raw: Vec<String> = s.split_whitespace().map(String::from).collect();
        Args::parse(&raw, &VALUE_OPTS, &SWITCHES)
    }

    fn event(session: &str, tool: &str, input: Value) -> String {
        json!({
            "session_id": session,
            "transcript_path": "/tmp/t.jsonl",
            "cwd": "/work",
            "hook_event_name": "PreToolUse",
            "tool_name": tool,
            "tool_input": input,
        })
        .to_string()
    }

    fn agent(session: &str) -> String {
        event(session, "Agent", json!({ "prompt": "do a lot" }))
    }

    fn run(f: &Fixture, flags: &str, input: &str) -> Reply {
        pre_tool(&f.store(), &args(flags), Some(input), f.now)
    }

    #[test]
    fn broken_input_never_blocks() {
        let f = with_claude(99.0, 99.0);
        let store = f.store();
        let strict = args("--strict");
        for input in [
            None,
            Some(""),
            Some("not json"),
            Some("[1,2,3]"),
            Some("{}"),
            Some(r#"{"tool_name": 7, "tool_input": "x"}"#),
            Some(r#"{"hook_event_name":"PostToolUse","tool_name":"Agent","tool_input":{}}"#),
            Some(r#"{"tool_name":"Bash"}"#),
            Some(r#"{"tool_name":"Bash","tool_input":{"command":["cargo","test"]}}"#),
        ] {
            assert_eq!(
                pre_tool(&store, &strict, input, f.now),
                Reply::default(),
                "{input:?}"
            );
        }
        // no cache, or a cache without this agent: allow
        let e = empty();
        assert_eq!(run(&e, "--strict", &agent("s")), Reply::default());
        assert_eq!(
            run(&f, "--strict --provider codex", &agent("s")),
            Reply::default()
        );
        assert!(
            !f.store().guard_state_path().exists(),
            "allowing leaves no record"
        );
    }

    #[test]
    fn warns_by_default_and_never_decides_the_permission() {
        let f = with_claude(86.0, 20.0);
        // light tools pass without a word, even this close to the limit
        let read = event("s1", "Read", json!({ "file_path": "/a" }));
        assert_eq!(run(&f, "", &read), Reply::default());
        assert_eq!(
            run(&f, "", &event("s1", "Bash", json!({ "command": "ls" }))),
            Reply::default()
        );

        let r = run(&f, "", &agent("s1"));
        assert_eq!((r.code, &r.stderr), (0, &None));
        let out = r.stdout.unwrap();
        let msg = out["systemMessage"].as_str().unwrap();
        assert!(
            msg.starts_with("AgentMeter: Claude 5H is at 86% (resets in 1h 40m, at "),
            "{msg}"
        );
        assert_eq!(
            out["hookSpecificOutput"]["hookEventName"],
            json!("PreToolUse")
        );
        assert_eq!(out["hookSpecificOutput"]["additionalContext"], json!(msg));
        assert!(
            out["hookSpecificOutput"]
                .get("permissionDecision")
                .is_none(),
            "a warning must not approve the call on the user's behalf"
        );
        // even at the limit, the default only warns
        let full = with_claude(99.0, 20.0);
        let out = run(&full, "", &agent("s1")).stdout.unwrap();
        assert!(out.get("systemMessage").is_some());
        assert!(out["hookSpecificOutput"]
            .get("permissionDecision")
            .is_none());

        // said once per session and window; another session hears it too
        assert_eq!(run(&f, "", &agent("s1")), Reply::default());
        assert!(run(&f, "", &agent("s2")).stdout.is_some());
        let state = GuardState::load(&f.store().guard_state_path());
        assert_eq!(state.today(f.now).warn, 2);
        assert_eq!(state.today(f.now).block, 0);
        // calm: nothing to say
        let calm = with_claude(40.0, 20.0);
        assert_eq!(run(&calm, "", &agent("s1")), Reply::default());
    }

    #[test]
    fn strict_mode_blocks_with_a_reason_and_a_way_out() {
        let f = with_claude(96.0, 20.0);
        let r = run(&f, "--strict", &agent("s1"));
        assert_eq!(r.code, 0);
        let h = &r.stdout.unwrap()["hookSpecificOutput"];
        assert_eq!(h["hookEventName"], json!("PreToolUse"));
        assert_eq!(h["permissionDecision"], json!("deny"));
        let why = h["permissionDecisionReason"].as_str().unwrap();
        assert!(why.contains("Claude 5H is at 96%"), "{why}");
        assert!(
            why.contains("resets in 1h 40m — wait for it, or switch to a lighter model"),
            "{why}"
        );
        // light tools still run in strict mode
        let read = event("s1", "Read", json!({ "file_path": "/a" }));
        assert_eq!(run(&f, "--strict", &read), Reply::default());
        // the same block as an exit code, for setups that prefer it
        let r = run(&f, "--strict --exit-code", &agent("s1"));
        assert_eq!((r.code, r.stdout.is_none()), (2, true));
        assert!(r.stderr.unwrap().contains("blocked this Agent call"));
        // blocks are not rate-limited, and are counted
        assert_eq!(
            GuardState::load(&f.store().guard_state_path())
                .today(f.now)
                .block,
            2
        );

        // below the limit strict mode warns; thresholds come from the command line
        let near = with_claude(86.0, 20.0);
        assert!(run(&near, "--strict", &agent("a"))
            .stdout
            .unwrap()
            .get("systemMessage")
            .is_some());
        let h = run(&near, "--strict --max-percent 85", &agent("b"))
            .stdout
            .unwrap();
        assert_eq!(h["hookSpecificOutput"]["permissionDecision"], json!("deny"));
        assert_eq!(
            run(
                &near,
                "--strict --max-percent 85 --allow-tools agent",
                &agent("c")
            ),
            Reply::default()
        );
        // 60% with room to spare is calm, unless the warning is asked for earlier
        let calm = with_claude(60.0, 20.0);
        assert_eq!(run(&calm, "", &agent("d")), Reply::default());
        assert!(run(&calm, "--warn-percent 50", &agent("d"))
            .stdout
            .is_some());

        // once the window has reset, the old reading blocks nothing
        let after = pre_tool(
            &f.store(),
            &args("--strict"),
            Some(&agent("z")),
            f.now + 101 * MIN,
        );
        assert_eq!(after, Reply::default());
    }

    #[test]
    fn settings_file_turns_strict_mode_on_or_the_guard_off() {
        let f = with_claude(96.0, 20.0);
        f.write_settings(json!({ "guard": { "mode": "block", "maxPercent": 90 } }));
        let h = run(&f, "", &agent("s1")).stdout.unwrap();
        assert_eq!(h["hookSpecificOutput"]["permissionDecision"], json!("deny"));
        // the command line can still soften it
        assert!(run(&f, "--warn-only", &agent("s2"))
            .stdout
            .unwrap()
            .get("systemMessage")
            .is_some());
        assert!(run(&f, "--mode warn", &agent("s3"))
            .stdout
            .unwrap()
            .get("systemMessage")
            .is_some());

        f.write_settings(json!({ "guard": { "enabled": false, "mode": "block" } }));
        assert_eq!(run(&f, "", &agent("s4")), Reply::default());
        // the off switch in the settings wins over whatever the hook command says
        assert_eq!(run(&f, "--strict", &agent("s4")), Reply::default());
        let g = guard_settings(&f.store().settings.guard, &args("--strict"));
        assert!(!g.enabled && g.blocks());

        f.write_settings(json!({ "language": "ko", "guard": { "mode": "block" } }));
        let h = run(&f, "", &agent("s5")).stdout.unwrap();
        let why = h["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap();
        assert!(why.contains("차단") && why.contains("리셋"), "{why}");
    }

    #[test]
    fn session_start_adds_one_line_of_budget() {
        let f = with_claude(78.0, 23.0);
        let r = session_start(&f.store(), &args(""), f.now);
        assert_eq!(r.code, 0);
        let h = &r.stdout.unwrap()["hookSpecificOutput"];
        assert_eq!(h["hookEventName"], json!("SessionStart"));
        let line = h["additionalContext"].as_str().unwrap();
        assert!(
            line.starts_with(
                "AgentMeter budget — Claude: 5H 78% used (resets in 1h 40m) · WK 23% used"
            ),
            "{line}"
        );
        assert!(!line.contains('\n'));
        // nothing known: nothing injected
        let e = empty();
        assert_eq!(
            session_start(&e.store(), &args(""), e.now),
            Reply::default()
        );
        assert_eq!(
            session_start(&f.store(), &args("--provider grok"), f.now),
            Reply::default()
        );
    }
}
