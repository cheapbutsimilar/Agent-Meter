//! Antigravity with a scripted CLI (no agy.exe, any platform): what a failed collection or an
//! empty search may and may not take away from the widget.

use agentmeter_antigravity::{Bucket, Snapshot};
use agentmeter_core::settings::Settings;
use agentmeter_core::time::{now_ms, DAY, HOUR, MIN};
use agentmeter_core::usage::antigravity::{Antigravity, Cli};
use agentmeter_core::usage::{Env, NoHttp, ProviderSnapshot, UsageService};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

const TIMEOUT: &str = "Antigravity 한도 조회 시간 초과. CLI에서 로그인 상태를 확인하세요";

#[derive(Default)]
struct State {
    unsupported: bool,
    /// What a search finds.
    exe: Option<PathBuf>,
    /// Answers of the next collections; once used up, every collection times out.
    answers: VecDeque<Result<Snapshot, String>>,
    collects: usize,
    searches: usize,
    /// The time, and how long a collection takes on it.
    clock: Arc<AtomicI64>,
    takes: i64,
}

#[derive(Clone, Default)]
struct Script(Arc<Mutex<State>>);

impl Script {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }
    fn found(exe: &Path) -> Self {
        let s = Self::default();
        s.state().exe = Some(exe.to_path_buf());
        s
    }
    fn answer(&self, r: Result<Snapshot, String>) {
        self.state().answers.push_back(r);
    }
}

impl Cli for Script {
    fn supported(&self) -> bool {
        !self.state().unsupported
    }
    fn discover(&self, _home: &Path) -> Option<PathBuf> {
        let mut st = self.state();
        st.searches += 1;
        st.exe.clone()
    }
    fn collect(&self, _exe: &Path, _home: &Path) -> Result<Snapshot, String> {
        let mut st = self.state();
        st.collects += 1;
        st.clock.fetch_add(st.takes, SeqCst);
        st.answers.pop_front().unwrap_or(Err(TIMEOUT.into()))
    }
}

/// 42% of the 5-hour quota used (resets in 2 hours), 30% of the weekly one (in 3 days).
fn reading(at: i64) -> Snapshot {
    Snapshot {
        captured_at: at,
        plan: Some("Pro".into()),
        buckets: vec![
            Bucket {
                id: "gemini-5h".into(),
                remaining_fraction: 0.58,
                resets_at: Some(at + 2 * HOUR),
            },
            Bucket {
                id: "gemini-weekly".into(),
                remaining_fraction: 0.70,
                resets_at: Some(at + 3 * DAY),
            },
        ],
    }
}

/// Only Antigravity, polled as often as the settings allow (every minute).
fn settings(cfg: Value) -> Settings {
    let mut providers = serde_json::Map::new();
    for p in agentmeter_core::settings::PROVIDER_IDS {
        providers.insert(p.into(), json!({ "enabled": p == "antigravity" }));
    }
    providers.insert("antigravity".into(), cfg);
    Settings::default().merged(&json!({ "providers": providers, "pollApiSec": 60 }))
}

fn service(home: &Path, cache: Option<PathBuf>, cli: &Script) -> UsageService {
    let env = Env {
        home: home.to_path_buf(),
        vars: Default::default(),
    };
    let mut svc = UsageService::new(cache, env, Box::new(NoHttp), 0);
    svc.replace_provider(Box::new(Antigravity::with_cli(Box::new(cli.clone()))));
    svc
}

fn agy(svc: &UsageService, s: &Settings, now: i64) -> ProviderSnapshot {
    svc.snapshot(s, now)
        .providers
        .into_iter()
        .find(|p| p.id == "antigravity")
        .unwrap()
}

/// A stand-in agy.exe: only its presence matters here.
fn fake_exe(dir: &Path) -> PathBuf {
    let exe = dir.join("agy.exe");
    std::fs::write(&exe, b"").unwrap();
    exe
}

fn used(p: &ProviderSnapshot) -> Vec<(String, i64)> {
    p.windows
        .iter()
        .map(|w| (w.id.clone(), w.used_percent.round() as i64))
        .collect()
}

#[test]
fn the_last_reading_stays_while_collections_fail_or_do_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let cli = Script::found(&fake_exe(dir.path()));
    let s = settings(json!({}));
    let mut svc = service(dir.path(), None, &cli);
    let t0 = now_ms();
    cli.answer(Ok(reading(t0)));
    svc.refresh(&s, false, t0);
    let both = vec![("5h".to_string(), 42), ("7d".to_string(), 30)];
    assert_eq!(used(&agy(&svc, &s, t0)), both);

    // agy.exe times out from here on: every later reading fails
    for m in 1..=45 {
        let now = t0 + m * MIN;
        svc.refresh(&s, false, now);
        let p = agy(&svc, &s, now);
        assert_eq!(used(&p), both, "{m} min after the last good reading");
        assert!(p.windows.iter().all(|w| !w.stale), "old, not reset");
        assert_eq!(p.limits_at, Some(t0), "the UI shows the reading's age");
        assert_eq!(p.source, "api");
        assert_eq!(p.plan.as_deref(), Some("Pro"));
        // the first retry is three minutes after the reading
        assert_eq!(p.api_error.as_deref(), (m >= 3).then_some(TIMEOUT));
        assert!(p.detected);
    }
    assert!(cli.state().collects > 3, "and it kept trying");

    // nothing polled at all for a while (the usage worker busy, the computer asleep)
    assert_eq!(used(&agy(&svc, &s, t0 + 110 * MIN)), both);
    // past its reset the 5-hour reading is dropped, never shown as a fresh 0%
    let p = agy(&svc, &s, t0 + 2 * HOUR + MIN);
    assert_eq!(used(&p), vec![("7d".to_string(), 30)]);
    // a reading can't stand in for hours of silence: gone after six, the agent stays
    let p = agy(&svc, &s, t0 + 6 * HOUR);
    assert!(p.windows.is_empty());
    assert!(p.detected, "still installed: {:?}", p.exe_path);

    // the next good reading replaces it at once
    let t1 = t0 + 6 * HOUR + MIN;
    let mut fresh = reading(t1);
    fresh.buckets[0].remaining_fraction = 0.9;
    cli.answer(Ok(fresh));
    svc.refresh(&s, true, t1);
    let p = agy(&svc, &s, t1);
    assert_eq!(
        used(&p),
        vec![("5h".to_string(), 10), ("7d".to_string(), 30)]
    );
    assert_eq!(p.api_error, None);
}

/// agy.exe takes seconds to answer and stamps its reading when it does. The snapshot of that
/// very round has to hold the reading: without it the widget saw the limit vanish and come
/// back with every collection, and warned (with a sound) each time.
#[test]
fn a_reading_is_in_the_snapshot_of_the_round_that_took_it() {
    const TAKES: i64 = 10_000;
    let dir = tempfile::tempdir().unwrap();
    let cli = Script::found(&fake_exe(dir.path()));
    let s = settings(json!({}));
    let mut svc = service(dir.path(), None, &cli);
    let t0 = now_ms();
    let clock = Arc::new(AtomicI64::new(t0));
    {
        let mut st = cli.state();
        st.clock = clock.clone();
        st.takes = TAKES;
    }
    let time = clock.clone();
    svc.set_clock(Box::new(move || time.load(SeqCst)));

    // two collections in a row with 3% left, and the log polls (every 15 s) between them
    let mut captures = vec![];
    while captures.len() < 2 {
        let start = clock.load(SeqCst);
        let mut low = reading(start + TAKES);
        low.buckets[0].remaining_fraction = 0.03;
        cli.state().answers = VecDeque::from([Ok(low)]);
        let before = cli.state().collects;
        let snap = svc.refresh(&s, false, start).snapshot;
        let p = snap.providers.iter().find(|p| p.id == "antigravity");
        let p = p.unwrap();
        let at = (start - t0) / 1000;
        assert_eq!(
            used(p),
            vec![("5h".to_string(), 97), ("7d".to_string(), 30)],
            "{at} s"
        );
        if cli.state().collects > before {
            captures.push(start + TAKES);
            assert_eq!(p.limits_at, Some(start + TAKES));
            assert_eq!(snap.at, start + TAKES, "as of the end of the round");
        }
        clock.fetch_add(15_000, SeqCst);
    }
    assert!(captures[1] - captures[0] >= 3 * MIN);
}

#[test]
fn a_failed_collection_or_an_empty_search_keeps_the_agent_detected() {
    let dir = tempfile::tempdir().unwrap();
    let exe = fake_exe(dir.path());
    let path = exe.to_string_lossy().into_owned();
    let cli = Script::found(&exe);
    let s = settings(json!({}));
    let mut svc = service(dir.path(), None, &cli);
    let t0 = now_ms();
    cli.answer(Ok(reading(t0)));
    svc.refresh(&s, false, t0);
    assert_eq!(agy(&svc, &s, t0).exe_path.as_deref(), Some(path.as_str()));

    // collections fail and the search comes up empty too (`where agy` hiccups), while the
    // file itself is where it was: for a whole day the agent must not look uninstalled
    cli.state().exe = None;
    for m in (3..24 * 60).step_by(3) {
        let now = t0 + m * MIN;
        svc.refresh(&s, false, now);
        let p = agy(&svc, &s, now);
        assert_eq!(p.exe_path.as_deref(), Some(path.as_str()), "{m} min");
        assert!(p.detected, "{m} min: gone from the widget");
        assert_eq!(p.api_error.as_deref(), Some(TIMEOUT), "{m} min");
    }

    // only a file that is really gone takes the agent away
    std::fs::remove_file(&exe).unwrap();
    let t1 = t0 + 25 * HOUR;
    svc.refresh(&s, false, t1);
    let p = agy(&svc, &s, t1);
    assert_eq!(p.exe_path, None);
    assert!(!p.detected);
    assert_eq!(p.api_error.as_deref(), Some("agy.exe를 찾지 못했어요"));

    // reinstalled: found again by the next search, minutes later
    fake_exe(dir.path());
    cli.state().exe = Some(exe.clone());
    cli.answer(Ok(reading(t1 + 3 * MIN)));
    for m in 1..=3 {
        svc.refresh(&s, false, t1 + m * MIN);
    }
    let p = agy(&svc, &s, t1 + 3 * MIN);
    assert_eq!(p.exe_path.as_deref(), Some(path.as_str()));
    assert_eq!(p.windows.len(), 2);
}

#[test]
fn failures_are_retried_within_ten_minutes() {
    let dir = tempfile::tempdir().unwrap();
    let cli = Script::found(&fake_exe(dir.path()));
    let s = settings(json!({}));
    let mut svc = service(dir.path(), None, &cli);
    let t0 = now_ms();
    // minutes at which agy.exe was run, over two hours of failures
    let mut runs = vec![];
    for m in 0..=120 {
        let before = cli.state().collects;
        svc.refresh(&s, false, t0 + m * MIN);
        if cli.state().collects > before {
            runs.push(m);
        }
    }
    assert_eq!(&runs[..4], &[0, 6, 16, 26], "3 min doubles, up to 10");
    let longest = runs.windows(2).map(|w| w[1] - w[0]).max().unwrap();
    assert_eq!(longest, 10, "runs at {runs:?}");

    // a manual refresh tries again right away (at most once a minute)
    let before = cli.state().collects;
    svc.refresh(&s, true, t0 + 121 * MIN + 30_000);
    assert_eq!(cli.state().collects, before + 1);
}

#[test]
fn a_restart_keeps_the_saved_reading_and_path() {
    let dir = tempfile::tempdir().unwrap();
    let exe = fake_exe(dir.path());
    let path = exe.to_string_lossy().into_owned();
    let cache = dir.path().join("usage-cache.json");
    let t0 = now_ms();
    {
        let cli = Script::found(&exe);
        cli.answer(Ok(reading(t0)));
        let s = settings(json!({}));
        let mut svc = service(dir.path(), Some(cache.clone()), &cli);
        svc.refresh(&s, false, t0);
        svc.save(t0, true);
    }
    // what the last run left behind, for two different restarts
    let cache2 = dir.path().join("usage-cache-2.json");
    std::fs::copy(&cache, &cache2).unwrap();

    // restarted with the path set by hand, and agy.exe slow to answer: the first poll used
    // to see "the path changed" and throw the saved reading away
    let cli = Script::default();
    let s = settings(json!({ "antigravityPath": path }));
    let mut svc = service(dir.path(), Some(cache), &cli);
    svc.load();
    let now = t0 + 5 * MIN;
    assert_eq!(agy(&svc, &s, now).windows.len(), 2, "shown before any poll");
    svc.refresh(&s, false, now);
    let p = agy(&svc, &s, now);
    assert_eq!(cli.state().collects, 1);
    assert_eq!(p.windows.len(), 2);
    assert_eq!(p.limits_at, Some(t0));

    // a path really changed in the settings still starts over
    let other = dir.path().join("other").join("agy.exe");
    let s2 = settings(json!({ "antigravityPath": other.to_string_lossy() }));
    svc.refresh(&s2, false, now + MIN);
    let p = agy(&svc, &s2, now + MIN);
    assert!(p.windows.is_empty());
    assert_eq!(p.limits_at, None);

    // restarted with nothing set and a search that finds nothing: the saved path stands
    let cli = Script::default();
    let s = settings(json!({}));
    let mut svc = service(dir.path(), Some(cache2), &cli);
    svc.load();
    svc.refresh(&s, false, now);
    let p = agy(&svc, &s, now);
    assert_eq!(
        cli.state().searches,
        2,
        "at the start and after the failure"
    );
    assert_eq!(p.exe_path.as_deref(), Some(path.as_str()));
    assert!(p.detected);
}

#[test]
fn nothing_runs_where_collection_is_not_supported() {
    let dir = tempfile::tempdir().unwrap();
    let cli = Script::found(&fake_exe(dir.path()));
    cli.state().unsupported = true;
    let s = settings(json!({}));
    let mut svc = service(dir.path(), None, &cli);
    let now = now_ms();
    svc.refresh(&s, true, now);
    let p = agy(&svc, &s, now);
    let (searches, collects) = {
        let st = cli.state();
        (st.searches, st.collects)
    };
    assert_eq!((searches, collects), (0, 0));
    assert!(!p.detected && p.windows.is_empty() && p.api_error.is_none());
}
