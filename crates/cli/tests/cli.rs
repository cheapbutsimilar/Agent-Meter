//! The real executable, end to end: a temporary data folder with a cache in it, no network
//! (`AGENTMETER_OFFLINE=1`), and the three ways out driven the way Claude Code drives them.

use agentmeter_core::serde_json::{self, json, Value};
use agentmeter_core::time::{now_ms, HOUR, MIN};
use agentmeter_core::usage::common::Limits;
use agentmeter_core::usage::{Env, NoHttp, UsageService, UsageWindow};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_agentmeter-cli");

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        let h = Self { dir };
        // English whatever the machine's language, so the texts can be checked
        h.settings(json!({ "language": "en" }));
        h
    }
    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }
    fn settings(&self, v: Value) {
        std::fs::create_dir_all(self.data()).unwrap();
        std::fs::write(self.data().join("settings.json"), v.to_string()).unwrap();
    }
    /// What the app would have saved: Claude's 5H at `five`% (resets in 100 min), WK at `week`%.
    fn with_claude(self, five: f64, week: f64) -> Self {
        let now = now_ms();
        let env = Env {
            home: self.dir.path().join("home"),
            vars: HashMap::new(),
        };
        let cache = self.data().join("usage-cache.json");
        let mut svc = UsageService::new(Some(cache), env, Box::new(NoHttp), now);
        let st = svc.state_mut("claude");
        st.log_files = 1;
        st.limits = Some(Limits {
            at: now - MIN,
            windows: vec![
                UsageWindow::new("5h", "5H", five, Some(now + 100 * MIN), "api").minutes(300),
                UsageWindow::new("7d", "WK", week, Some(now + 70 * HOUR), "api").minutes(10080),
            ],
        });
        svc.save(now, true);
        self
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(EXE);
        c.args(args)
            .env("AGENTMETER_DATA_DIR", self.data())
            .env("AGENTMETER_OFFLINE", "1")
            .env("HOME", self.dir.path().join("home"))
            .env("USERPROFILE", self.dir.path().join("home"))
            .env_remove("COLUMNS")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }
}

struct Output {
    code: i32,
    stdout: String,
    stderr: String,
    took: Duration,
}

/// Wait for a child without ever hanging the test run.
fn finish(mut child: Child, limit: Duration) -> Output {
    let start = Instant::now();
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let out_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let err_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            panic!("the command did not finish within {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    Output {
        code: status.code().unwrap_or(-1),
        took: start.elapsed(),
        stdout: out_t.join().unwrap(),
        stderr: err_t.join().unwrap(),
    }
}

/// Run with `input` on stdin, then close it.
fn run(home: &Home, args: &[&str], input: &str) -> Output {
    let mut child = home.command(args).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let _ = stdin.write_all(input.as_bytes());
    drop(stdin);
    finish(child, Duration::from_secs(20))
}

/// Run with stdin left open and silent, as a caller that never sends or closes anything.
fn run_stdin_open(home: &Home, args: &[&str]) -> Output {
    let mut child = home.command(args).spawn().unwrap();
    let stdin = child.stdin.take().unwrap();
    let out = finish(child, Duration::from_secs(20));
    drop(stdin);
    out
}

fn wait_for(path: &Path, limit: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

fn pre_tool_event(tool: &str, input: Value) -> String {
    json!({
        "session_id": "it", "transcript_path": "/tmp/t.jsonl", "cwd": "/w",
        "hook_event_name": "PreToolUse", "tool_name": tool, "tool_input": input,
    })
    .to_string()
}

#[test]
fn statusline_prints_one_line_and_exits_zero() {
    let home = Home::new().with_claude(78.0, 23.0);
    // Claude Code pipes session JSON in; nothing in it is needed
    let out = run(
        &home,
        &["statusline"],
        r#"{"session_id":"x","model":{"id":"claude"}}"#,
    );
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout.lines().count(), 1, "{:?}", out.stdout);
    let line = out.stdout.trim_end();
    assert!(line.starts_with("5h 78% ↻"), "{line}");
    assert!(line.contains(" · wk 23%"), "{line}");
    assert!(
        !line.contains('\x1b'),
        "no colour into a pipe unless asked: {line:?}"
    );
    assert!(line.chars().count() <= 100, "{line}");

    let ansi = run(
        &home,
        &["statusline", "--ansi", "--windows", "7d", "--reset", "none"],
        "",
    );
    assert_eq!(ansi.stdout.trim_end(), "wk 23%");

    // stdin that is never written to or closed must not hold the line up
    let open = run_stdin_open(&home, &["statusline"]);
    assert_eq!(open.code, 0);
    assert!(open.stdout.starts_with("5h 78%"));
    assert!(open.took < Duration::from_secs(5), "{:?}", open.took);

    let json = run(&home, &["statusline", "--json"], "");
    assert_eq!(json.code, 0);
    assert_eq!(json.stdout.lines().count(), 1);
    let v: Value = serde_json::from_str(json.stdout.trim()).unwrap();
    assert!(v["at"].is_i64());
    assert_eq!(v["providers"][0]["id"], json!("claude"));
    let w = &v["providers"][0]["windows"][0];
    assert_eq!(
        (w["id"].clone(), w["label"].clone()),
        (json!("5h"), json!("5H"))
    );
    assert_eq!(w["usedPercent"], json!(78.0));
    assert!(w["resetsAt"].is_i64() && w["eta"].is_i64());
}

#[test]
fn statusline_never_fails_without_data_or_with_odd_arguments() {
    let home = Home::new();
    let out = run(&home, &["statusline"], "");
    assert_eq!(out.code, 0);
    assert_eq!(
        out.stdout.trim_end(),
        "AgentMeter: no data yet (start the app)"
    );
    let out = run(&home, &["statusline", "--json"], "");
    assert_eq!(out.code, 0);
    let v: Value = serde_json::from_str(out.stdout.trim()).unwrap();
    assert_eq!(v["providers"], json!([]));

    // a cache and settings that are not what they should be
    std::fs::write(home.data().join("usage-cache.json"), b"\x00\x01 not json").unwrap();
    std::fs::write(home.data().join("settings.json"), b"{{{{").unwrap();
    let out = run(
        &home,
        &[
            "statusline",
            "--wat",
            "--max-width",
            "x",
            "--provider",
            "",
            "extra",
        ],
        "",
    );
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout.lines().count(), 1);
    assert!(!out.stdout.trim().is_empty());
}

#[test]
fn statusline_refresh_collects_in_the_background() {
    // No cache and no app: --refresh starts `refresh` as its own process (offline here, so
    // it only looks for local logs) and the line still comes back promptly.
    let home = Home::new();
    let out = run(&home, &["statusline", "--refresh", "--timeout", "3000"], "");
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout.lines().count(), 1);
    assert!(out.stdout.starts_with("AgentMeter: no "), "{}", out.stdout);
    assert!(
        wait_for(
            &home.data().join("usage-cache.json"),
            Duration::from_secs(20)
        ),
        "the background refresh writes the cache"
    );
    // and `refresh` itself leaves a cache that young alone
    let again = run(&home, &["refresh"], "");
    assert_eq!(again.code, 0);
    assert!(again.stdout.contains("cache is fresh"), "{}", again.stdout);
    let forced = run(&home, &["refresh", "--force"], "");
    assert_eq!(forced.code, 0);
    assert!(
        forced.stdout.starts_with("refreshed (local logs only)"),
        "{}",
        forced.stdout
    );
}

#[test]
fn hook_warns_by_default_blocks_only_in_strict_mode_and_never_crashes() {
    let home = Home::new().with_claude(96.0, 20.0);
    let agent = pre_tool_event("Agent", json!({ "prompt": "big refactor" }));

    // default: allowed, with a warning for the user and the agent, and no permission decision
    let out = run(&home, &["hook", "pre-tool"], &agent);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let v: Value = serde_json::from_str(out.stdout.trim()).unwrap();
    let msg = v["systemMessage"].as_str().unwrap();
    assert!(msg.starts_with("AgentMeter: Claude 5H is at 96%"), "{msg}");
    assert_eq!(v["hookSpecificOutput"]["additionalContext"], json!(msg));
    assert!(v["hookSpecificOutput"].get("permissionDecision").is_none());

    // strict: denied in Claude Code's own terms, with the reason and what to do instead
    let out = run(&home, &["hook", "pre-tool", "--strict"], &agent);
    assert_eq!(out.code, 0);
    let v: Value = serde_json::from_str(out.stdout.trim()).unwrap();
    let h = &v["hookSpecificOutput"];
    assert_eq!(h["hookEventName"], json!("PreToolUse"));
    assert_eq!(h["permissionDecision"], json!("deny"));
    let why = h["permissionDecisionReason"].as_str().unwrap();
    assert!(
        why.contains("resets in 1h 40m — wait for it, or switch to a lighter model"),
        "{why}"
    );
    let out = run(
        &home,
        &["hook", "pre-tool", "--strict", "--exit-code"],
        &agent,
    );
    assert_eq!(out.code, 2);
    assert!(out.stdout.is_empty());
    assert!(
        out.stderr
            .contains("AgentMeter guard blocked this Agent call"),
        "{}",
        out.stderr
    );

    // a light tool is not its business, strict or not
    let read = pre_tool_event("Read", json!({ "file_path": "/a" }));
    let out = run(&home, &["hook", "pre-tool", "--strict"], &read);
    assert_eq!((out.code, out.stdout.as_str()), (0, ""));

    // whatever arrives on stdin, the tool call is not held up or failed
    for bad in [
        "",
        "not json",
        "{",
        "[]",
        "null",
        r#"{"tool_name":{}}"#,
        "\u{feff}{}",
    ] {
        let out = run(&home, &["hook", "pre-tool", "--strict"], bad);
        assert_eq!(
            (out.code, out.stdout.as_str()),
            (0, ""),
            "input {bad:?}: {}",
            out.stderr
        );
    }
    let out = run(
        &home,
        &[
            "hook",
            "pre-tool",
            "--strict",
            "--max-percent",
            "abc",
            "--wat",
        ],
        &agent,
    );
    assert_eq!(out.code, 0);
    let out = run(&home, &["hook", "nonsense"], &agent);
    assert_eq!((out.code, out.stdout.as_str()), (0, ""));
    let open = run_stdin_open(&home, &["hook", "pre-tool", "--strict"]);
    assert_eq!((open.code, open.stdout.as_str()), (0, ""));
    assert!(open.took < Duration::from_secs(10), "{:?}", open.took);

    // the day's count is on disk for the app to read: 1 warning, 3 blocks (the two strict
    // calls above and the one with the unreadable --max-percent)
    let state: Value =
        serde_json::from_slice(&std::fs::read(home.data().join("guard-state.json")).unwrap())
            .unwrap();
    let day = state["days"].as_object().unwrap().values().next().unwrap();
    assert_eq!(
        (day["warn"].clone(), day["block"].clone()),
        (json!(1), json!(3))
    );
    assert_eq!(state["last"]["action"], json!("block"));

    // strict mode from the settings file, without any flag
    home.settings(json!({ "language": "en", "guard": { "mode": "block" } }));
    let out = run(&home, &["hook", "pre-tool"], &agent);
    let v: Value = serde_json::from_str(out.stdout.trim()).unwrap();
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], json!("deny"));

    let start = run(
        &home,
        &["hook", "session-start"],
        r#"{"hook_event_name":"SessionStart","source":"startup"}"#,
    );
    assert_eq!(start.code, 0);
    let v: Value = serde_json::from_str(start.stdout.trim()).unwrap();
    assert_eq!(
        v["hookSpecificOutput"]["hookEventName"],
        json!("SessionStart")
    );
    let line = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        line.starts_with("AgentMeter budget — Claude: 5H 96% used"),
        "{line}"
    );
}

/// An MCP client on the child's stdio.
struct Mcp {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl Mcp {
    fn start(home: &Home, args: &[&str]) -> Self {
        let mut child = home.command(args).spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }
    fn send(&mut self, msg: Value) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    }
    fn recv(&mut self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(20))
            .expect("an answer from the server");
        serde_json::from_str(&line).expect("stdout carries only JSON-RPC")
    }
    fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let r = self.recv();
        assert_eq!(r["jsonrpc"], json!("2.0"));
        assert_eq!(r["id"], json!(id));
        r
    }
    fn call(&mut self, id: i64, tool: &str, args: Value) -> Value {
        self.request(id, "tools/call", json!({ "name": tool, "arguments": args }))["result"].clone()
    }
    /// Close stdin; the server ends on its own.
    fn close(mut self) -> (i32, Vec<String>) {
        drop(self.child.stdin.take());
        let start = Instant::now();
        let status = loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                break s;
            }
            if start.elapsed() > Duration::from_secs(20) {
                let _ = self.child.kill();
                panic!("the server did not end when its input closed");
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let rest: Vec<String> = self.lines.try_iter().collect();
        (status.code().unwrap_or(-1), rest)
    }
}

#[test]
fn mcp_round_trip_over_stdio() {
    let home = Home::new().with_claude(78.0, 23.0);
    let mut mcp = Mcp::start(&home, &["mcp"]);

    let init = mcp.request(
        1,
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": { "name": "it", "version": "0" } }),
    );
    assert_eq!(init["result"]["protocolVersion"], json!("2025-06-18"));
    assert_eq!(init["result"]["serverInfo"]["name"], json!("agentmeter"));
    assert!(init["result"]["capabilities"]["tools"].is_object());
    mcp.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    let list = mcp.request(2, "tools/list", json!({}));
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["usage.status", "usage.forecast", "usage.would_fit"]);

    let status = mcp.call(3, "usage.status", json!({}));
    assert_eq!(status["isError"], json!(false), "{status}");
    let v: Value = serde_json::from_str(status["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(v["providers"][0]["id"], json!("claude"));
    assert_eq!(v["providers"][0]["windows"][0]["usedPercent"], json!(78.0));
    assert_eq!(v["providers"][0]["windows"][1]["usedPercent"], json!(23.0));
    assert_eq!(
        status["structuredContent"]["providers"][0]["id"],
        json!("claude")
    );

    let forecast = mcp.call(
        4,
        "usage.forecast",
        json!({ "provider": "claude", "window": "5h" }),
    );
    let f = &forecast["structuredContent"];
    assert_eq!(f["ratePerHour"], json!(23.4));
    assert_eq!(f["exhaustBeforeReset"], json!(true));
    assert_eq!(f["basis"]["confidence"], json!("low"));

    let fit = mcp.call(5, "usage.would_fit", json!({ "minutes": 30 }));
    assert_eq!(fit["structuredContent"]["fits"], json!(true));
    assert_eq!(fit["structuredContent"]["remainingPercent"], json!(22.0));
    let fit = mcp.call(
        6,
        "usage_would_fit",
        json!({ "minutes": 240, "tokens": 1000 }),
    );
    assert_eq!(fit["structuredContent"]["fits"], json!(false));

    // mistakes are answers; the server stays up
    assert_eq!(
        mcp.call(7, "usage.would_fit", json!({}))["isError"],
        json!(true)
    );
    assert_eq!(mcp.call(8, "nope", json!({}))["isError"], json!(true));
    let unknown = mcp.request(9, "prompts/list", json!({}));
    assert_eq!(unknown["error"]["code"], json!(-32601));
    mcp.send(json!("just a string"));
    assert_eq!(mcp.recv()["error"]["code"], json!(-32600));
    assert_eq!(mcp.request(10, "ping", json!({}))["result"], json!({}));

    let (code, rest) = mcp.close();
    assert_eq!(code, 0);
    assert!(rest.is_empty(), "nothing unasked on stdout: {rest:?}");
}

#[test]
fn mcp_without_a_cache_tries_once_and_says_so_clearly() {
    let home = Home::new();
    // no refresh allowed: a clear error, not a dead tool call
    let mut mcp = Mcp::start(&home, &["mcp", "--no-refresh"]);
    mcp.request(1, "initialize", json!({ "protocolVersion": "2025-06-18" }));
    let r = mcp.call(2, "usage.status", json!({}));
    assert_eq!(r["isError"], json!(true));
    let text = r["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("No AgentMeter usage data yet"), "{text}");
    assert!(text.contains("No refresh was attempted"), "{text}");
    assert_eq!(mcp.close().0, 0);

    // allowed: one background collection (offline here, so there is still no limit to
    // report), after which the tools answer from the cache it wrote
    let mut mcp = Mcp::start(&home, &["mcp", "--timeout", "15000"]);
    mcp.request(1, "initialize", json!({ "protocolVersion": "2025-06-18" }));
    let r = mcp.call(2, "usage.status", json!({}));
    assert_eq!(r["isError"], json!(false), "{r}");
    assert!(home.data().join("usage-cache.json").exists());
    let r = mcp.call(3, "usage.forecast", json!({}));
    assert_eq!(r["isError"], json!(true));
    let text = r["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("No usage data for provider \"claude\""),
        "{text}"
    );
    assert_eq!(mcp.close().0, 0);
}

#[test]
fn help_version_and_unknown_commands() {
    let home = Home::new();
    let out = run(&home, &["help"], "");
    assert_eq!(out.code, 0);
    for word in ["statusline", "hook pre-tool", "mcp", "refresh", "--strict"] {
        assert!(out.stdout.contains(word), "help mentions {word}");
    }
    assert!(run(&home, &["--version"], "")
        .stdout
        .contains(env!("CARGO_PKG_VERSION")));
    let out = run(&home, &["frobnicate"], "");
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("unknown command"));
    let out = run(&home, &["snippet"], "");
    assert_eq!(out.code, 0);
    assert!(out.stdout.contains("\"statusLine\"") && out.stdout.contains("claude mcp add"));
}
