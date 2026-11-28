//! Qwen Code: tokens and cost from its local chat recordings. Qwen offers no usage-limit
//! endpoint, so there are no % windows: this agent shows tokens and the API-equivalent cost.
//! * Logs (Qwen Code 0.4+): `<home>/projects/<project>/chats/*.jsonl` and
//!   `chats/archive/*.jsonl`. Each line is a Claude Code-style envelope (`uuid`, `sessionId`,
//!   `timestamp`, `type`, `cwd`, `model`); `assistant` records carry Gemini-style
//!   `usageMetadata`: `promptTokenCount` (cache reads included), `candidatesTokenCount`,
//!   `thoughtsTokenCount` (billed as output) and `cachedContentTokenCount`.
//!   Qwen records no cache writes.
//! * Logs (Qwen Code up to 0.3): `<home>/tmp/<project hash>/chats/session-*.json`, one JSON
//!   document per session whose `qwen` messages carry
//!   `tokens { input, output, cached, thoughts, tool }`, as Gemini CLI's do.
//! * `<home>`: the configured folder, `QWEN_RUNTIME_DIR` or `advanced.runtimeOutputDir`
//!   (Qwen Code keeps its session data there when set), `QWEN_HOME`, else `~/.qwen`. Both
//!   layouts are read in every one of them.
//! * A turn counts once however often it is on disk: a record keeps its `uuid` when its
//!   session is archived (`chats/archive/`) or forked (copied into a new session file).
//! * Recording is on by default; `general.chatRecording` (or `--chat-recording`) turns it off.
//! * Installed: a Qwen Code home folder or the `qwen` command is enough to show the agent,
//!   also when nothing was recorded in the lookback window.

use super::common::*;
use super::files::{dedup_paths, list_files, split_paths, ListOptions};
use super::ledger::{Ledger, Tokens};
use crate::time::{parse_time, DAY, MIN};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Look for the `qwen` command at most this often (and on a manual refresh).
const CLI_EVERY_MS: i64 = 10 * MIN;

#[derive(Default)]
pub struct Qwen {
    /// When the `qwen` command was last looked for (0: never), and whether it was there.
    cli_checked: i64,
    cli: bool,
}

/// A path from an environment variable or a settings file, with a leading `~` expanded.
fn expand(path: &str, home: &Path) -> PathBuf {
    let path = path.trim();
    match path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        Some(rest) => home.join(rest),
        None if path == "~" => home.to_path_buf(),
        None => PathBuf::from(path),
    }
}

/// `advanced.runtimeOutputDir` of Qwen Code's own settings: where it keeps session data
/// instead of its home folder (absolute paths only; a relative one depends on where it ran).
fn runtime_output_dir(qwen_home: &Path, home: &Path) -> Option<PathBuf> {
    let bytes = std::fs::read(qwen_home.join("settings.json")).ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    let dir = expand(str_of(v.pointer("/advanced/runtimeOutputDir"))?, home);
    dir.is_absolute().then_some(dir)
}

/// Is this a chat recording: `…/chats/x` or `…/chats/archive/x`?
fn in_chats(path: &Path) -> bool {
    path.parent().is_some_and(|p| {
        p.ends_with("chats")
            || (p.ends_with("archive") && p.parent().is_some_and(|q| q.ends_with("chats")))
    })
}

/// Is the `qwen` command on PATH or where npm, bun and volta put global commands?
fn find_cli(env: &Env) -> bool {
    let mut dirs: Vec<PathBuf> = env
        .var("PATH")
        .or_else(|| env.var("Path"))
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    if let Some(appdata) = env.var("APPDATA") {
        dirs.push(Path::new(appdata).join("npm"));
    }
    for rel in [".local/bin", ".npm-global/bin", ".bun/bin", ".volta/bin"] {
        dirs.push(env.home.join(rel));
    }
    dirs.iter().any(|d| {
        ["qwen", "qwen.cmd", "qwen.exe"]
            .iter()
            .any(|name| d.join(name).is_file())
    })
}

impl Qwen {
    /// Folders Qwen Code may keep its data in, most specific first.
    pub fn homes(ctx: &Ctx) -> Vec<PathBuf> {
        let home = &ctx.env.home;
        let mut dirs = split_paths(&ctx.cfg.log_path, home);
        if let Some(d) = ctx.env.var("QWEN_RUNTIME_DIR") {
            dirs.push(expand(d, home));
        }
        let qwen_home = ctx
            .env
            .var("QWEN_HOME")
            .map(|d| expand(d, home))
            .unwrap_or_else(|| home.join(".qwen"));
        dirs.extend(runtime_output_dir(&qwen_home, home));
        dirs.push(qwen_home);
        dirs.extend(split_paths(&ctx.cfg.extra_paths, home));
        dedup_paths(dirs)
    }

    /// Where the recordings of one home are: `projects/` (0.4+) and `tmp/` (earlier versions)
    /// when it has them, each `<project>/chats[/archive]`; else the folder itself, which may
    /// be a `projects/` folder or a single project.
    fn roots(home: &Path) -> Vec<(PathBuf, bool)> {
        let known: Vec<_> = ["projects", "tmp"]
            .iter()
            .map(|sub| home.join(sub))
            .filter(|d| d.is_dir())
            .map(|d| (d, true))
            .collect();
        if known.is_empty() {
            vec![(home.to_path_buf(), false)]
        } else {
            known
        }
    }

    fn has_cli(&mut self, ctx: &Ctx, now: i64) -> bool {
        if ctx.force || self.cli_checked == 0 || now - self.cli_checked >= CLI_EVERY_MS {
            self.cli_checked = now;
            self.cli = find_cli(ctx.env);
        }
        self.cli
    }
}

impl Provider for Qwen {
    fn id(&self) -> &'static str {
        "qwen"
    }
    fn name(&self) -> &'static str {
        "Qwen"
    }

    fn scan(&mut self, ctx: &mut Ctx, now: i64) -> usize {
        let since = now - ctx.lookback_days * DAY;
        let homes = Self::homes(ctx);
        // one home may sit inside another (a configured `…/.qwen/projects` next to `~/.qwen`)
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut files = 0;
        for (root, known) in homes.iter().flat_map(|h| Self::roots(h)) {
            // in a known layout only `<project>/chats/archive` is worth walking: `tmp/` also
            // holds tool output and checkpoints
            let chats_only = |name: &str, depth: usize, _: &Path| match depth {
                0 => false,
                1 => name != "chats",
                _ => name != "archive",
            };
            let list = list_files(
                &root,
                &ListOptions {
                    matches: &|n| {
                        n.ends_with(".jsonl") || (n.starts_with("session-") && n.ends_with(".json"))
                    },
                    skip_dir: if known { Some(&chats_only) } else { None },
                    modified_since: since,
                    max_depth: 5,
                },
            );
            for f in list {
                if !in_chats(&f.path) || !seen.insert(f.path.clone()) {
                    continue;
                }
                files += 1;
                let stem = f
                    .path
                    .file_stem()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if f.path.extension().is_some_and(|e| e == "json") {
                    // up to 0.3: the whole session in one document, rewritten on every turn
                    if let Some(doc) = ctx.cursors.read_whole_if_changed(&f, now) {
                        let session = str_of(doc.get("sessionId")).unwrap_or(&stem);
                        let msgs = doc.get("messages").and_then(|m| m.as_array());
                        for m in msgs.into_iter().flatten() {
                            on_session_message(ctx.ledger, session, m, now);
                        }
                    }
                    continue;
                }
                let mtime = f.mtime;
                let project_dir = f
                    .path
                    .ancestors()
                    .find(|a| a.ends_with("chats"))
                    .and_then(|c| c.parent())
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().to_string());
                let ledger = &mut *ctx.ledger;
                let _ = ctx
                    .cursors
                    .read_jsonl(&f, &[b"usageMetadata"], now, &mut |rec, offset| {
                        on_record(
                            ledger,
                            rec,
                            mtime,
                            project_dir.as_deref(),
                            &stem,
                            offset,
                            now,
                        )
                    });
            }
        }
        // Recordings older than the lookback window, or none at all (recording turned off,
        // or Qwen Code never run): the agent is still here, so say so instead of "not found".
        ctx.state.installed =
            files > 0 || homes.iter().any(|h| h.is_dir()) || self.has_cli(ctx, now);
        files
    }

    fn windows(&self, _st: &ProviderState, _now: i64) -> Vec<UsageWindow> {
        vec![]
    }
}

/// Count one recorded line if it is an assistant turn with usage. `file` is the recording's
/// name without its extension: the session id, for records that don't carry one.
pub fn on_record(
    ledger: &mut Ledger,
    rec: &Value,
    mtime: i64,
    project_dir: Option<&str>,
    file: &str,
    offset: u64,
    now: i64,
) {
    if str_of(rec.get("type")) != Some("assistant") {
        return;
    }
    let Some(u) = rec
        .get("usageMetadata")
        .or_else(|| rec.pointer("/message/usageMetadata"))
        .filter(|u| u.is_object())
    else {
        return;
    };
    let prompt = num(u.get("promptTokenCount"));
    let cached = num(u.get("cachedContentTokenCount")).min(prompt);
    let output = num(u.get("candidatesTokenCount")) + num(u.get("thoughtsTokenCount"));
    if prompt <= 0.0 && output <= 0.0 {
        return;
    }
    let stamp = rec.get("timestamp").and_then(parse_time);
    let session = str_of(rec.get("sessionId")).unwrap_or(file);
    // The same turn can be on disk several times: archiving moves its file to
    // `chats/archive/`, and forking a session copies its records into a new file under a new
    // `sessionId`. The record's `uuid` survives both, so it alone is the key.
    let key = match str_of(rec.get("uuid")) {
        Some(uuid) => {
            // events an earlier version recorded as `session:uuid` keep that key, also for
            // the copy a fork made of them
            let origin = str_of(rec.pointer("/forkedFrom/sessionId"));
            [Some(session), origin]
                .into_iter()
                .flatten()
                .map(|s| format!("{s}:{uuid}"))
                .find(|old| ledger.contains("qwen", old))
                .unwrap_or_else(|| uuid.to_string())
        }
        // No uuid: the session, time and token counts identify the turn. Not the line's
        // offset, which differs between a live file and its rewritten archive copy.
        None => {
            // An earlier version keyed these `time:prompt:output:offset` (the file's time for
            // a record without one). Such an event keeps its key, or reading its line again
            // (a file cut short, a session moved to the archive) would count it twice. With
            // a timestamp any offset is the same turn; without one every line of the file
            // shares the time, so only the same line is.
            let old = format!("{}:{prompt}:{output}:", stamp.unwrap_or(mtime));
            let known = match stamp {
                Some(_) => ledger.key_with_prefix("qwen", &old),
                None => Some(format!("{old}{offset}")).filter(|k| ledger.contains("qwen", k)),
            };
            known.unwrap_or_else(|| match stamp {
                Some(ts) => format!("{session}:{ts}:{prompt}:{output}"),
                None => format!("{session}:{offset}:{prompt}:{output}"),
            })
        }
    };
    let project = str_of(rec.get("cwd"))
        .and_then(project_name)
        .or_else(|| project_dir.map(String::from));
    let model = str_of(rec.get("model")).or_else(|| str_of(rec.pointer("/message/model")));
    ledger.record(
        "qwen",
        &key,
        stamp.unwrap_or(mtime),
        Tokens {
            input: prompt - cached,
            cache_read: cached,
            output,
            cache_write: 0.0,
        },
        model,
        project.as_deref(),
        now,
    );
}

/// One message of a session document (Qwen Code up to 0.3): `qwen` messages carry `tokens`.
fn on_session_message(ledger: &mut Ledger, session: &str, m: &Value, now: i64) {
    if str_of(m.get("type")) != Some("qwen") {
        return;
    }
    let (Some(t), Some(id)) = (
        m.get("tokens").filter(|t| t.is_object()),
        str_of(m.get("id")),
    ) else {
        return;
    };
    let Some(ts) = m.get("timestamp").and_then(parse_time) else {
        return;
    };
    let cached = num(t.get("cached")).min(num(t.get("input")));
    ledger.record(
        "qwen",
        &format!("{session}:{id}"),
        ts,
        Tokens {
            input: num(t.get("input")) - cached + num(t.get("tool")),
            cache_read: cached,
            output: num(t.get("output")) + num(t.get("thoughts")),
            cache_write: 0.0,
        },
        str_of(m.get("model")),
        None,
        now,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn turn(session: &str, uuid: &str, ts: &str) -> Value {
        json!({
            "uuid": uuid, "sessionId": session, "timestamp": ts, "type": "assistant",
            "model": "qwen3-coder-plus",
            "usageMetadata": { "promptTokenCount": 100, "candidatesTokenCount": 50 }
        })
    }

    #[test]
    fn events_recorded_by_an_earlier_version_are_not_counted_again() {
        let now = parse_time(&json!("2026-11-28T12:00:00Z")).unwrap();
        let ts = "2026-11-28T11:00:00Z";
        let mut ledger = Ledger::new(8, 0);
        // as 0.2.37 keyed it: session and uuid
        let t = Tokens {
            input: 100.0,
            output: 50.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let at = now - 60 * MIN;
        ledger.record("qwen", "s0:a1", at, t, Some("qwen3-coder-plus"), None, now);
        assert_eq!(ledger.sum("qwen", 0, i64::MAX), 150);
        // its file moved to the archive and is read again from the start
        on_record(&mut ledger, &turn("s0", "a1", ts), now, None, "s0", 0, now);
        // and the session was forked: the same record under a new session id
        let mut copy = turn("s1", "a1", ts);
        copy["forkedFrom"] = json!({ "sessionId": "s0", "messageUuid": "a1" });
        on_record(&mut ledger, &copy, now, None, "s1", 0, now);
        assert_eq!(ledger.sum("qwen", 0, i64::MAX), 150);
        // a new turn is keyed by its uuid alone
        on_record(&mut ledger, &turn("s1", "a2", ts), now, None, "s1", 0, now);
        assert!(ledger.contains("qwen", "a2"));
        assert_eq!(ledger.sum("qwen", 0, i64::MAX), 300);
    }

    #[test]
    fn turns_without_a_uuid_recorded_by_an_earlier_version_are_not_counted_again() {
        let now = parse_time(&json!("2026-11-28T12:00:00Z")).unwrap();
        let at = now - 60 * MIN;
        let (prompt, output) = (100.0, 50.0);
        let t = Tokens {
            input: prompt,
            output,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let total = |l: &Ledger| l.sum("qwen", 0, i64::MAX);
        let bare = |timestamp: Option<&str>| {
            let mut rec = json!({
                "sessionId": "s1", "type": "assistant", "model": "qwen3-coder-plus",
                "usageMetadata": { "promptTokenCount": prompt, "candidatesTokenCount": output }
            });
            if let Some(ts) = timestamp {
                rec["timestamp"] = json!(ts);
            }
            rec
        };

        // as 0.2.37 keyed it: time, token counts and the line's offset in the live file
        let mut ledger = Ledger::new(8, 0);
        let old = format!("{at}:{prompt}:{output}:412");
        ledger.record("qwen", &old, at, t, Some("qwen3-coder-plus"), None, now);
        assert_eq!(total(&ledger), 150);
        let rec = bare(Some("2026-11-28T11:00:00Z"));
        // the file was cut short and is read again from its start: same line, same offset
        on_record(&mut ledger, &rec, now, None, "s1", 412, now);
        assert_eq!(total(&ledger), 150);
        // its session was archived: the copy holds the line at another offset
        on_record(&mut ledger, &rec, now, None, "s1", 0, now);
        assert_eq!(total(&ledger), 150);
        assert!(ledger.contains("qwen", &old), "the event it already had");
        // another turn of the session is a new event, under the new key
        let later = bare(Some("2026-11-28T11:05:00Z"));
        on_record(&mut ledger, &later, now, None, "s1", 0, now);
        on_record(&mut ledger, &later, now, None, "s1", 980, now);
        assert_eq!(total(&ledger), 300);

        // no timestamp either: 0.2.37 used the file's time, and only the same line (same
        // offset) is the same turn, since every line of the file shares that time
        let mut ledger = Ledger::new(8, 0);
        let old = format!("{at}:{prompt}:{output}:412");
        ledger.record("qwen", &old, at, t, Some("qwen3-coder-plus"), None, now);
        on_record(&mut ledger, &bare(None), at, None, "s1", 412, now);
        assert_eq!(total(&ledger), 150);
        on_record(&mut ledger, &bare(None), at, None, "s1", 700, now);
        assert_eq!(total(&ledger), 300, "another line with the same counts");
    }

    #[test]
    fn paths_from_the_environment_expand_the_home_folder() {
        let home = Path::new("/home/me");
        assert_eq!(expand("~/q", home), home.join("q"));
        assert_eq!(expand(" ~ ", home), home);
        assert_eq!(expand("/data/qwen", home), PathBuf::from("/data/qwen"));
    }
}
