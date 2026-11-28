//! Google Antigravity CLI (`agy`), Windows only.
//! * Quota: the official, Google-signed agy.exe reports its Gemini 5-hour and weekly quotas
//!   through its status line; `agentmeter_antigravity` runs it in an isolated profile and keeps
//!   only the quota, plan and reset times (see docs/antigravity-native.md).
//! * agy.exe: the path set in Agents → Antigravity, or found on its own (`where agy`, then the
//!   default install folders). The CLI writes no token logs we read, so there are no token
//!   counts or costs for it.
//! * Hiccups: a failed collection or an empty search keeps the last good reading (up to 6 hours,
//!   never past a window's reset) and the agy.exe path; failures are retried within 10 minutes.

use super::common::*;
use crate::time::{HOUR, MIN};
use agentmeter_antigravity::Snapshot;
use std::path::{Path, PathBuf};

/// Successful readings at least this far apart (the CLI takes a few seconds to start).
const EVERY_MS: i64 = 3 * MIN;
/// After a failure the wait doubles, up to this: a slow start or a dropped connection is
/// tried again within minutes, not half an hour later.
const MAX_BACKOFF_MS: i64 = 10 * MIN;
/// Look for agy.exe again at most this often while it can't be found (sooner at first:
/// 3, then 6 minutes, so an agy.exe that is just being updated or installed turns up fast).
const SEARCH_EVERY_MS: i64 = 10 * MIN;
/// The last good reading stays up this long while newer ones fail, as other agents' readings
/// do; the UI shows how old it is. A window past its own reset is dropped earlier.
const KEEP_MS: i64 = 6 * HOUR;

/// The official CLI as this provider uses it (scripted in tests).
pub trait Cli: Send {
    /// Can quotas be collected on this platform? (Windows ConPTY and Authenticode.)
    fn supported(&self) -> bool;
    /// The official, signed agy.exe on this computer, if any.
    fn discover(&self, user_home: &Path) -> Option<PathBuf>;
    /// Run it once and read its quotas.
    fn collect(&self, exe: &Path, user_home: &Path) -> Result<Snapshot, String>;
}

struct Official;

impl Cli for Official {
    fn supported(&self) -> bool {
        cfg!(windows)
    }
    fn discover(&self, user_home: &Path) -> Option<PathBuf> {
        agentmeter_antigravity::discover(user_home)
    }
    fn collect(&self, exe: &Path, user_home: &Path) -> Result<Snapshot, String> {
        agentmeter_antigravity::collect(exe, user_home)
    }
}

pub struct Antigravity {
    cli: Box<dyn Cli>,
    /// The path from the settings, as last seen (a change starts over); `None` before the
    /// first poll, which keeps what the last run read.
    configured: Option<String>,
    found: Option<PathBuf>,
    search_due: i64,
    /// Searches that came up empty in a row.
    misses: u32,
    due: i64,
    last_run: i64,
    failures: u32,
}

impl Default for Antigravity {
    fn default() -> Self {
        Self::with_cli(Box::new(Official))
    }
}

fn user_home(ctx: &Ctx) -> PathBuf {
    ctx.env
        .var("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.env.home.clone())
}

/// Antigravity's bucket ids → the shared window ids and labels.
fn window(id: &str) -> Option<(&'static str, &'static str, i64)> {
    match id {
        "gemini-5h" => Some(("5h", "5H", 300)),
        "gemini-weekly" => Some(("7d", "WK", 10080)),
        _ => None,
    }
}

impl Antigravity {
    pub fn with_cli(cli: Box<dyn Cli>) -> Self {
        Self {
            cli,
            configured: None,
            found: None,
            search_due: 0,
            misses: 0,
            due: 0,
            last_run: 0,
            failures: 0,
        }
    }

    /// The agy.exe to run: the configured one, else one found on this computer.
    ///
    /// A path found earlier is dropped only when its file is really gone. A collection that
    /// failed or a search that came up empty says nothing about the file, and dropping the
    /// path on those made the agent look uninstalled (and vanish from the widget) until the
    /// next search.
    fn exe(&mut self, ctx: &Ctx, home: &Path, now: i64) -> Option<PathBuf> {
        let configured = ctx.cfg.antigravity_path.trim();
        if !configured.is_empty() {
            return Some(PathBuf::from(configured));
        }
        if self.found.as_ref().is_some_and(|p| !p.is_file()) {
            self.found = None;
            self.search_due = 0;
            self.misses = 0;
        }
        if self.found.is_none() && (ctx.force || now >= self.search_due) {
            // an empty search keeps the path the last run used while its file is still there
            self.found = self.cli.discover(home).or_else(|| {
                let last = ctx.state.exe_path.as_deref().map(PathBuf::from);
                last.filter(|p| p.is_file())
            });
            self.misses = match self.found {
                Some(_) => 0,
                None => (self.misses + 1).min(4),
            };
            self.search_due = now + (EVERY_MS << (self.misses.max(1) - 1)).min(SEARCH_EVERY_MS);
        }
        self.found.clone()
    }
}

impl Provider for Antigravity {
    fn id(&self) -> &'static str {
        "antigravity"
    }
    fn name(&self) -> &'static str {
        "Antigravity"
    }
    fn has_api(&self) -> bool {
        true
    }

    fn scan(&mut self, _ctx: &mut Ctx, _now: i64) -> usize {
        0
    }

    fn poll(&mut self, ctx: &mut Ctx, now: i64) {
        if !self.cli.supported() {
            return; // the collector needs Windows ConPTY and Authenticode
        }
        let configured = ctx.cfg.antigravity_path.trim().to_string();
        if self.configured.as_deref() != Some(configured.as_str()) {
            // a changed path starts over; the first poll after a start changes nothing, so
            // the reading the last run saved stays up until a new one arrives
            if self.configured.is_some() {
                self.found = None;
                self.search_due = 0;
                self.misses = 0;
                self.due = 0;
                self.failures = 0;
                ctx.state.limits = None;
                ctx.state.plan = None;
                ctx.state.samples.clear();
                ctx.state.exe_path = None;
            }
            self.configured = Some(configured);
        }
        let home = user_home(ctx);
        // every poll, before the interval check: the path shown in Agents follows a new
        // install or a removed file at once, and the search has its own interval
        let Some(exe) = self.exe(ctx, &home, now) else {
            ctx.state.exe_path = None;
            ctx.state.api_error = Some("agy.exe를 찾지 못했어요".into());
            return;
        };
        ctx.state.exe_path = Some(exe.to_string_lossy().into_owned());
        // a forced refresh retries after a failure, but never runs the CLI more than once a minute
        let retry = ctx.force && self.failures > 0 && now - self.last_run >= MIN;
        if now < self.due && !retry {
            return;
        }
        self.last_run = now;
        match self.cli.collect(&exe, &home) {
            Ok(s) => {
                self.failures = 0;
                self.due = s.captured_at + EVERY_MS;
                let windows: Vec<_> = s
                    .buckets
                    .into_iter()
                    .filter_map(|b| {
                        let (id, label, minutes) = window(&b.id)?;
                        Some(
                            UsageWindow::new(
                                id,
                                label,
                                (1.0 - b.remaining_fraction) * 100.0,
                                b.resets_at,
                                "api",
                            )
                            .minutes(minutes),
                        )
                    })
                    .collect();
                for w in &windows {
                    ctx.state
                        .record_sample(&w.id, s.captured_at, w.used_percent);
                }
                ctx.state.limits = Some(Limits {
                    at: s.captured_at,
                    windows,
                });
                ctx.state.plan = s.plan;
                ctx.state.api_error = None;
            }
            Err(e) => {
                // the last good reading stays (see `windows`); only the error is new
                self.failures = (self.failures + 1).min(4);
                self.due = now + (EVERY_MS << self.failures).min(MAX_BACKOFF_MS);
                ctx.state.api_error = Some(e);
                // a path found on its own may have gone stale: look again right away, but
                // keep it unless the search turns up an agy.exe
                if ctx.cfg.antigravity_path.trim().is_empty() {
                    if let Some(p) = self.cli.discover(&home) {
                        ctx.state.exe_path = Some(p.to_string_lossy().into_owned());
                        self.found = Some(p);
                    }
                }
            }
        }
    }

    /// The last good reading, kept while newer ones fail: hiding it after 15 minutes made the
    /// limits vanish from the widget whenever agy.exe was slow a few times in a row. It is
    /// never dressed up as fresh: `limits_at` tells the UI its age, and a window past its
    /// reset is dropped instead of being shown as 0% (we can't know what was used since).
    fn windows(&self, st: &ProviderState, now: i64) -> Vec<UsageWindow> {
        match &st.limits {
            Some(l) if now >= l.at && now - l.at < KEEP_MS => l
                .windows
                .iter()
                .filter(|w| w.resets_at.is_none_or(|r| r > now))
                .cloned()
                .collect(),
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reading_outlives_failed_polls_but_never_shows_a_fresh_zero() {
        let p = Antigravity::default();
        let at = 1_000_000;
        let st = ProviderState {
            limits: Some(Limits {
                at,
                windows: vec![
                    UsageWindow::new("5h", "5H", 42.0, Some(at + 2 * HOUR), "api"),
                    UsageWindow::new("7d", "WK", 30.0, None, "api"),
                ],
            }),
            ..Default::default()
        };
        // well past the old 15-minute cut-off: both windows, as they were read
        let w = p.windows(&st, at + 45 * MIN);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].used_percent, 42.0);
        assert!(!w[0].stale && !w[1].stale, "old is not the same as reset");
        // past its reset the 5-hour window goes away (not 0%); the weekly one stays
        let w = p.windows(&st, at + 2 * HOUR);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].id, "7d");
        assert!(p.windows(&st, at + KEEP_MS).is_empty());
        assert!(p.windows(&st, at - 1).is_empty());
    }

    #[test]
    fn bucket_ids_map_to_the_shared_windows() {
        assert_eq!(window("gemini-5h"), Some(("5h", "5H", 300)));
        assert_eq!(window("gemini-weekly"), Some(("7d", "WK", 10080)));
        assert_eq!(window("3p-weekly"), None);
    }
}
