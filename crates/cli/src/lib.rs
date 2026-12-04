//! `agentmeter` on the command line: AgentMeter's numbers where Claude Code can use them.
//!
//! * `statusline`      – one line for Claude Code's status line
//! * `hook pre-tool`   – PreToolUse guard: warns (or, opted in, blocks) heavy steps near a limit
//! * `hook session-start` – one line of remaining budget at the start of a session
//! * `mcp`             – MCP server (stdio): usage.status, usage.forecast, usage.would_fit
//! * `refresh`         – collect now and update the cache (what the app does while it runs)
//! * `snippet`         – ready-to-paste Claude Code configuration for this executable
//!
//! All of them read the data folder the desktop app keeps, and judge with
//! `agentmeter_core::guard`, so they say the same numbers as the widget. The app's own
//! executable runs these commands too (see [`is_command`]).

mod args;
pub mod hook;
mod http;
pub mod mcp;
pub mod statusline;
pub mod store;

use agentmeter_core::guard;
use agentmeter_core::serde_json::{self, json};
use agentmeter_core::settings::PROVIDER_IDS;
use agentmeter_core::time::now_ms;
use args::Args;
use std::io::Write;
use store::{RefreshReport, Store};

const COMMANDS: [&str; 6] = ["statusline", "hook", "mcp", "refresh", "snippet", "help"];

/// Whether a first argument asks for the command line rather than the desktop app.
pub fn is_command(arg: &str) -> bool {
    COMMANDS.contains(&arg)
}

fn say(text: &str) {
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{text}");
    let _ = out.flush();
}

fn program() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_string()))
        .unwrap_or_else(|| "agentmeter".into())
}

fn help() -> String {
    let p = program();
    format!(
        "{p} {version} — AgentMeter's usage numbers for Claude Code (local data only)

USAGE
  {p} statusline [--provider claude] [--windows 5h,7d] [--json] [--ansi | --no-color]
                 [--value used|remaining|auto] [--reset clock|relative|none]
                 [--max-width N] [--refresh [--timeout MS]]
      One line such as `5h 78% ↻15:40 · wk 23% · $4.2 today`. Reads the cache only.

  {p} hook pre-tool [--strict] [--max-percent N] [--warn-percent N] [--min-minutes N]
                    [--allow-tools A,B] [--provider claude] [--exit-code]
      Claude Code PreToolUse hook. Heavy steps near a limit get a one-line warning;
      with --strict (or guard.mode = \"block\" in the settings) they are denied.

  {p} hook session-start [--provider claude] [--refresh]
      Adds one line of remaining budget to a new session's context.

  {p} mcp [--no-refresh] [--timeout MS] [--underscore-names]
      MCP server on stdio: usage.status, usage.forecast, usage.would_fit.

  {p} refresh [--provider claude | --all] [--force]
      Collect now and update the cache (the desktop app does this while it runs).

  {p} snippet
      Print Claude Code configuration (status line, hook, MCP) for this executable.

ENVIRONMENT
  AGENTMETER_DATA_DIR   data folder (default: the desktop app's)
  AGENTMETER_OFFLINE=1  never use the network, also not for `refresh`",
        version = env!("CARGO_PKG_VERSION")
    )
}

fn refresh(raw: &[String]) -> i32 {
    let args = Args::parse(raw, &["provider"], &["all", "force"]);
    let store = Store::open();
    let mut providers = args.list("provider");
    if args.has("all") || providers.iter().any(|p| p == "all") {
        providers = PROVIDER_IDS.iter().map(|s| s.to_string()).collect();
    } else if providers.is_empty() {
        providers = vec!["claude".into()];
    }
    match store.refresh(&providers, args.has("force"), now_ms()) {
        RefreshReport::Fresh { age_ms } => say(&format!(
            "cache is fresh ({}s old, kept by the app or a recent refresh); nothing to do (--force to collect anyway)",
            age_ms / 1000
        )),
        RefreshReport::Busy => say(
            "another refresh is under way or just finished; nothing to do (--force to collect anyway)",
        ),
        RefreshReport::Done { asked } => {
            let now = now_ms();
            let loaded = store.load(now);
            let status = guard::status(&loaded.snapshot, &store.settings.guard);
            let opts = statusline::Opts {
                providers: providers.clone(),
                reset: statusline::Reset::Relative,
                width: 400,
                ..statusline::Opts::default()
            };
            say(&format!(
                "refreshed ({}): {}",
                if asked.is_empty() {
                    "local logs only".to_string()
                } else {
                    format!("logs + usage API of {}", asked.join(", "))
                },
                statusline::render(&status, loaded.saved_at, &opts)
            ));
        }
    }
    0
}

/// The executable as a shell word: forward slashes (every Windows shell takes them), quoted
/// only when it has to be.
fn exe_word() -> (String, String) {
    let path = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "agentmeter".into());
    let path = if cfg!(target_os = "windows") {
        path.trim_start_matches(r"\\?\").replace('\\', "/")
    } else {
        path
    };
    let word = if path.contains(' ') {
        format!("\"{path}\"")
    } else {
        path.clone()
    };
    (path, word)
}

fn snippet() -> String {
    let (path, word) = exe_word();
    let settings = json!({
        "statusLine": { "type": "command", "command": format!("{word} statusline --ansi") },
        "hooks": {
            "PreToolUse": [{
                "matcher": "Bash|Write|Edit|MultiEdit|NotebookEdit|Agent|Task",
                "hooks": [{ "type": "command", "command": format!("{word} hook pre-tool"), "timeout": 10 }]
            }]
        }
    });
    let mcp = json!({ "mcpServers": { "agentmeter": { "command": path, "args": ["mcp"] } } });
    let pretty = |v: &serde_json::Value| serde_json::to_string_pretty(v).unwrap_or_default();
    format!(
        "# Merge into ~/.claude/settings.json (status line + guard hook; warn-only by default,\n\
         # add --strict to the hook command to let it block):\n{}\n\n\
         # MCP server: run\n#   claude mcp add --scope user agentmeter -- {word} mcp\n\
         # or put this in a project's .mcp.json:\n{}",
        pretty(&settings),
        pretty(&mcp)
    )
}

/// Run a command line (without the program name). Returns the exit code.
pub fn run(args: &[String]) -> i32 {
    let rest = args.get(1..).unwrap_or(&[]);
    match args.first().map(|s| s.as_str()) {
        Some("statusline") => statusline::run(rest),
        Some("hook") => hook::run(rest),
        Some("mcp") => mcp::run(rest),
        Some("refresh") => refresh(rest),
        Some("snippet") => {
            say(&snippet());
            0
        }
        Some("help") | Some("--help") | Some("-h") | None => {
            say(&help());
            0
        }
        Some("--version") | Some("-V") => {
            say(&format!("{} {}", program(), env!("CARGO_PKG_VERSION")));
            0
        }
        Some(other) => {
            let _ = writeln!(
                std::io::stderr(),
                "{}: unknown command \"{other}\" (try `help`)",
                program()
            );
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_told_from_the_apps_own_arguments() {
        for c in ["statusline", "hook", "mcp", "refresh", "snippet", "help"] {
            assert!(is_command(c));
        }
        // what the app itself may be started with is left to the app
        for c in ["", "--flag", "agentmeter://x", "--help", "C:\\file"] {
            assert!(!is_command(c), "{c}");
        }
    }

    #[test]
    fn snippet_is_valid_configuration() {
        let text = snippet();
        let blocks: Vec<serde_json::Value> = text
            .split("\n\n")
            .map(|b| {
                let json: String = b.lines().filter(|l| !l.starts_with('#')).collect();
                serde_json::from_str(&json).expect("each block is JSON under its comments")
            })
            .collect();
        assert_eq!(blocks[0]["statusLine"]["type"], json!("command"));
        assert!(blocks[0]["statusLine"]["command"]
            .as_str()
            .unwrap()
            .ends_with(" statusline --ansi"));
        let hook = &blocks[0]["hooks"]["PreToolUse"][0];
        assert!(hook["matcher"].as_str().unwrap().contains("Agent"));
        let cmd = hook["hooks"][0]["command"].as_str().unwrap();
        assert!(cmd.ends_with(" hook pre-tool") && !cmd.contains("--strict"));
        assert_eq!(
            blocks[1]["mcpServers"]["agentmeter"]["args"],
            json!(["mcp"])
        );
        assert!(help().contains("hook pre-tool"));
    }
}
