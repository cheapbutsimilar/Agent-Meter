//! DeepSeek: fixture balance responses and Harness logs only (no real API calls, no real
//! keys — every key here is made up).

use agentmeter_core::settings::Settings;
use agentmeter_core::time::{now_ms, DAY, HOUR, MIN};
use agentmeter_core::usage::{deepseek, Env, Http, HttpResponse, ProviderSnapshot, UsageService};
use ruzstd::encoding::{compress_to_vec, CompressionLevel};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// A made-up key in DeepSeek's format.
const KEY: &str = "sk-test0000fixture0000notreal0f3a9";

type Reply = Arc<Mutex<(u16, String)>>;

/// Answers every request with the current reply and remembers the Authorization headers.
struct FakeHttp {
    reply: Reply,
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl Http for FakeHttp {
    fn request(
        &self,
        _m: &str,
        url: &str,
        headers: &[(&str, String)],
        _body: Option<String>,
    ) -> Result<HttpResponse, String> {
        let auth = headers
            .iter()
            .find(|(k, _)| *k == "Authorization")
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        self.calls.lock().unwrap().push((url.to_string(), auth));
        let (status, body) = self.reply.lock().unwrap().clone();
        if status == 0 {
            return Err(format!("connection refused: {url}"));
        }
        Ok(HttpResponse { status, body })
    }
}

struct Rig {
    svc: UsageService,
    reply: Reply,
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

fn rig(home: &Path, vars: &[(&str, &str)], status: u16, body: Value) -> Rig {
    let reply = Arc::new(Mutex::new((status, body.to_string())));
    let calls = Arc::new(Mutex::new(vec![]));
    let h = FakeHttp {
        reply: reply.clone(),
        calls: calls.clone(),
    };
    let env = Env {
        home: home.to_path_buf(),
        vars: vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    };
    Rig {
        svc: UsageService::new(None, env, Box::new(h), now_ms() - HOUR),
        reply,
        calls,
    }
}

/// Only DeepSeek, so nothing else touches the fake network.
fn only(cfg: Value) -> Settings {
    let mut providers = serde_json::Map::new();
    for p in agentmeter_core::settings::PROVIDER_IDS {
        providers.insert(p.into(), json!({ "enabled": p == "deepseek" }));
    }
    providers.insert("deepseek".into(), cfg);
    Settings::default().merged(&json!({ "providers": providers }))
}

fn snap(svc: &UsageService, s: &Settings, now: i64) -> ProviderSnapshot {
    svc.snapshot(s, now)
        .providers
        .into_iter()
        .find(|p| p.id == "deepseek")
        .unwrap()
}

fn two_currencies() -> Value {
    json!({
        "is_available": true,
        "balance_infos": [
            { "currency": "CNY", "total_balance": "110.00", "granted_balance": "10.00", "topped_up_balance": "100.00" },
            { "currency": "USD", "total_balance": "3.50", "granted_balance": "0.00", "topped_up_balance": "3.50" }
        ]
    })
}

// ------------------------------------------------------------------ balance parsing

#[test]
fn parses_every_currency_from_strings() {
    let b = deepseek::parse_balance(&two_currencies(), 42).unwrap();
    assert!(b.available);
    assert_eq!(b.at, 42);
    assert_eq!(b.infos.len(), 2);
    let cny = &b.infos[0];
    assert_eq!(
        (cny.currency.as_str(), cny.total, cny.granted, cny.topped_up),
        ("CNY", 110.0, 10.0, 100.0)
    );
    assert_eq!(
        (b.infos[1].currency.as_str(), b.infos[1].total),
        ("USD", 3.5)
    );
}

#[test]
fn empty_and_unavailable_balances_do_not_panic() {
    let b =
        deepseek::parse_balance(&json!({ "is_available": false, "balance_infos": [] }), 0).unwrap();
    assert!(!b.available && b.infos.is_empty());
    // entries that can't be read are skipped, the rest is kept
    let b = deepseek::parse_balance(
        &json!({ "is_available": false, "balance_infos": [
            { "currency": "CNY", "total_balance": "abc" },
            { "total_balance": "1.00" },
            { "currency": "usd", "total_balance": 0.25 }
        ] }),
        0,
    )
    .unwrap();
    assert!(!b.available);
    assert_eq!(b.infos.len(), 1);
    assert_eq!(
        (b.infos[0].currency.as_str(), b.infos[0].total),
        ("USD", 0.25)
    );
    assert_eq!(b.infos[0].granted, 0.0, "missing parts read as 0");
}

#[test]
fn malformed_responses_are_errors() {
    for body in [
        "",
        "not json",
        "{\"is_available\": tru",
        "[1,2,3]",
        "\"hi\"",
    ] {
        assert!(deepseek::parse_balance_body(body, 0).is_err(), "{body:?}");
    }
    assert!(deepseek::parse_balance(&json!({ "error": { "message": "x" } }), 0).is_err());
    assert!(deepseek::parse_balance(&json!({ "balance_infos": "CNY 1" }), 0).is_err());
    assert!(deepseek::parse_balance_body(&two_currencies().to_string(), 0).is_ok());
}

// ------------------------------------------------------------------ the service

#[test]
fn asks_with_a_bearer_key_and_reports_the_balance() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let mut r = rig(dir.path(), &[], 200, two_currencies());
    let s = only(json!({ "apiKey": format!("  Bearer {KEY} ") }));
    assert_eq!(
        s.provider("deepseek").api_key,
        KEY,
        "pasted key is cleaned up"
    );
    r.svc.refresh(&s, true, now);
    let p = snap(&r.svc, &s, now);
    assert_eq!(p.name, "DeepSeek");
    assert!(p.detected, "a key is enough to show the agent");
    assert!(p.windows.is_empty(), "pay-as-you-go: no % windows");
    assert_eq!(p.api_error, None);
    let b = p.balance.expect("balance");
    assert_eq!(b.infos[0].total, 110.0);
    assert_eq!(b.low, None, "the warning is off by default");
    let calls = r.calls.lock().unwrap();
    assert_eq!(
        calls.as_slice(),
        [(deepseek::BALANCE_URL.to_string(), format!("Bearer {KEY}"))]
    );
}

#[test]
fn errors_keep_the_last_balance_and_never_show_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let mut r = rig(dir.path(), &[], 200, two_currencies());
    let s = only(json!({ "apiKey": KEY }));
    r.svc.refresh(&s, true, now);
    let cases: [(u16, &str, &str); 5] = [
        (
            401,
            r#"{"error":{"message":"Authentication Fails"}}"#,
            "401",
        ),
        (500, "oops", "500"),
        (200, "<html>", "응답 형식"),
        (200, r#"{"unexpected":true}"#, "잔액"),
        (0, "", "연결 실패"),
    ];
    for (i, (status, body, want)) in cases.iter().enumerate() {
        *r.reply.lock().unwrap() = (*status, body.to_string());
        let t = now + (i as i64 + 1) * MIN;
        r.svc.refresh(&s, true, t);
        let p = snap(&r.svc, &s, t);
        let err = p.api_error.clone().unwrap_or_default();
        assert!(err.contains(want), "{status}: {err}");
        assert_eq!(
            p.balance.as_ref().map(|b| b.infos[0].total),
            Some(110.0),
            "the last good reading stays"
        );
        let shown = serde_json::to_string(&p).unwrap();
        assert!(
            !shown.contains(KEY) && !shown.contains("notreal"),
            "{shown}"
        );
    }
    // 429: slow down
    *r.reply.lock().unwrap() = (429, "{}".into());
    r.svc.refresh(&s, true, now + 10 * MIN);
    assert!(snap(&r.svc, &s, now + 10 * MIN)
        .api_error
        .unwrap()
        .contains("요청이 너무 많습니다"));
}

#[test]
fn without_a_key_nothing_is_asked() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let mut r = rig(dir.path(), &[], 200, two_currencies());
    let s = only(json!({ "apiKey": "" }));
    r.svc.refresh(&s, true, now);
    let p = snap(&r.svc, &s, now);
    assert!(r.calls.lock().unwrap().is_empty());
    assert!(p.balance.is_none() && p.api_error.is_none());
    assert!(!p.detected, "no key and no Harness: not on this computer");
    assert_eq!(
        (p.log_files, p.tokens.week),
        (0, 0),
        "no usage data invented"
    );
}

#[test]
fn polls_on_the_usage_api_interval_only() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let mut r = rig(dir.path(), &[], 200, two_currencies());
    let s = only(json!({ "apiKey": KEY }));
    r.svc.refresh(&s, false, now);
    for i in 1..10 {
        r.svc.refresh(&s, false, now + i * 15_000); // log polls every 15 s
    }
    assert_eq!(r.calls.lock().unwrap().len(), 1, "not on every log poll");
    r.svc.refresh(&s, false, now + s.poll_api_sec as i64 * 1000);
    assert_eq!(r.calls.lock().unwrap().len(), 2);
}

#[test]
fn low_balance_warning_follows_its_currency() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let mut r = rig(dir.path(), &[], 200, two_currencies());
    let on = |cur: &str, below: f64| {
        only(
            json!({ "apiKey": KEY, "balanceAlert": true, "balanceAlertBelow": below, "balanceAlertCurrency": cur }),
        )
    };
    r.svc.refresh(&on("", 5.0), true, now);
    let low = |s: &Settings| snap(&r.svc, s, now).balance.unwrap().low;
    // main currency (CNY 110) against 5: fine; USD 3.50 against 5: low
    assert_eq!(low(&on("", 5.0)), None);
    assert_eq!(low(&on("usd", 5.0)), Some("USD".into()));
    assert_eq!(low(&on("CNY", 200.0)), Some("CNY".into()));
    assert_eq!(
        low(&on("EUR", 1e6)),
        None,
        "a currency the account lacks never warns"
    );
    let mut off = on("CNY", 200.0);
    off.providers.get_mut("deepseek").unwrap().balance_alert = false;
    assert_eq!(low(&off), None);
    assert_eq!(
        on("x1!", 5.0).provider("deepseek").balance_alert_currency,
        ""
    );
}

#[test]
fn spend_estimate_comes_with_its_window() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let mut r = rig(dir.path(), &[], 200, two_currencies());
    let s = only(json!({ "apiKey": KEY }));
    r.svc.refresh(&s, true, now);
    assert!(
        snap(&r.svc, &s, now).balance.unwrap().spend.is_empty(),
        "one reading: no estimate"
    );
    let mut body = two_currencies();
    body["balance_infos"][0]["total_balance"] = json!("104.25");
    *r.reply.lock().unwrap() = (200, body.to_string());
    let later = now + 2 * HOUR;
    r.svc.refresh(&s, true, later);
    let spend = snap(&r.svc, &s, later).balance.unwrap().spend;
    let day = spend
        .iter()
        .find(|e| e.currency == "CNY" && e.period == "day")
        .unwrap();
    assert_eq!((day.amount, day.observed_ms), (5.75, 2 * HOUR));
    assert!(
        spend.iter().all(|e| e.period != "month"),
        "2 h say nothing about a month"
    );
}

// ------------------------------------------------------------------ the key never leaves

#[test]
fn windows_only_ever_get_a_masked_key() {
    let s = only(json!({ "apiKey": KEY }));
    let ui = s.for_ui();
    let text = ui.to_string();
    assert!(!text.contains(KEY) && !text.contains("fixture"), "{text}");
    let d = &ui["providers"]["deepseek"];
    assert_eq!(d["apiKey"], "");
    assert_eq!(d["apiKeyMask"], "sk-…f3a9");
    assert_eq!(
        ui["providers"]["claude"]["apiKeyMask"], "",
        "no key, no mask"
    );
    // the full settings still hold it (the settings file on this computer)
    assert_eq!(s.provider("deepseek").api_key, KEY);
    // a masked key sent back changes nothing; a new key replaces it; "" removes it
    let back = s.merged(&json!({ "providers": { "deepseek": { "apiKey": "sk-…f3a9" } } }));
    assert_eq!(back.provider("deepseek").api_key, KEY);
    let other = s.merged(
        &json!({ "providers": { "deepseek": { "apiKey": "sk-another-made-up-key-1234" } } }),
    );
    assert_eq!(
        other.provider("deepseek").api_key,
        "sk-another-made-up-key-1234"
    );
    let gone = s.merged(&json!({ "providers": { "deepseek": { "apiKey": "" } } }));
    assert_eq!(gone.provider("deepseek").api_key, "");
    // MiniMax and Z.AI keys go through the same door
    let mm = only(json!({}))
        .merged(&json!({ "providers": { "minimax": { "apiKey": "mm-made-up-key-998877" } } }));
    assert!(!mm.for_ui().to_string().contains("mm-made-up-key-998877"));
}

// ------------------------------------------------------------------ DeepSeek Harness logs

fn line(v: Value) -> String {
    format!("{v}\n")
}

fn header(id: &str, seeded: bool, now: i64) -> String {
    line(
        json!({ "type": "session", "version": 4, "id": id, "createdAt": now - HOUR, "cwd": "/home/me/shop-api", "isSeeded": seeded }),
    )
}

fn message(
    seq: i64,
    ts: i64,
    id: &str,
    model: &str,
    input: i64,
    cached: i64,
    output: i64,
) -> String {
    line(json!({
        "type": "assistant/message", "seq": seq, "time": ts,
        "data": {
            "message": { "id": id, "role": "assistant", "content": [{ "type": "text", "text": "ok" }],
                         "source": { "provider": "deepseek", "model": model } },
            "usage": { "inputTokens": input, "cacheReadTokens": cached, "cacheWriteTokens": 0,
                       "outputTokens": output, "reasoningTokens": output / 2,
                       "totalTokens": input + cached + output }
        }
    }))
}

/// One zstd frame per append batch, as DSH writes them.
fn zstd(batches: &[String]) -> Vec<u8> {
    batches
        .iter()
        .flat_map(|b| compress_to_vec(b.as_bytes(), CompressionLevel::Fastest))
        .collect()
}

fn session_dir(home: &Path, project: &str, session: &str) -> std::path::PathBuf {
    let d = home.join(".dsh/sessions").join(project).join(session);
    fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn harness_logs_count_once_across_frames_forks_and_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let ts = now - 10 * MIN;
    let model = "deepseek-v4.1-flash";
    let d = session_dir(dir.path(), "--home-me-shop-api--", "s1");
    let batches = vec![
        header("s1", false, now),
        line(
            json!({ "type": "model/selection", "seq": 1, "time": ts, "data": { "provider": "deepseek", "model": model } }),
        ) + &line(
            json!({ "type": "user/message", "seq": 2, "time": ts, "data": { "message": { "content": "hi" } } }),
        ),
        message(3, ts, "msg-1", model, 1000, 4000, 500),
        // a retried call: its usage only in the stream
        line(
            json!({ "type": "assistant/attempt", "seq": 4, "time": ts, "data": { "stream": [
            { "type": "chunk", "chunk": { "type": "text", "text": "par" } },
            { "type": "chunk", "chunk": { "type": "usage", "usage": { "inputTokens": 200, "outputTokens": 10 } } }
        ] } }),
        ),
    ];
    let mut bytes = zstd(&batches);
    // and a frame still being written
    let torn = zstd(&[message(5, ts, "msg-2", model, 7, 0, 7)]);
    bytes.extend_from_slice(&torn[..torn.len() / 2]);
    fs::write(d.join("session.v4.jsonl.zstd"), &bytes).unwrap();
    // an older generation of the same session is not read
    fs::write(
        d.join("session.v3.jsonl"),
        message(1, ts, "old", model, 999_999, 0, 0),
    )
    .unwrap();
    fs::write(d.join("session.lock"), "").unwrap();

    // a fork: a copy of the parent's events, then its own
    let f = session_dir(dir.path(), "--home-me-shop-api--", "s2");
    fs::write(
        f.join("session.v4.jsonl.zstd"),
        zstd(&[
            line(json!({ "type": "session", "version": 4, "id": "s2", "cwd": "/home/me/shop-api", "isSeeded": true })),
            message(3, ts, "msg-1", model, 1000, 4000, 500)
                + &line(json!({ "type": "session/end-seed", "seq": 4, "time": ts, "data": { "inherited": true } })),
            message(5, ts, "msg-3", model, 100, 0, 50),
        ]),
    )
    .unwrap();
    // uncompressed logs (compression turned off) are read too
    let plain = session_dir(dir.path(), "--home-me-blog--", "s3");
    fs::write(
        plain.join("session.v4.jsonl"),
        header("s3", false, now)
            + &message(1, ts, "msg-4", "deepseek-v4-pro", 10, 0, 20)
            + "{\"type\":\"assistant/mess",
    )
    .unwrap();

    let s = only(json!({ "apiKey": "" }));
    let mut r = rig(dir.path(), &[], 200, json!({}));
    r.svc.refresh(&s, false, now);
    let p = snap(&r.svc, &s, now);
    assert!(p.detected, "Harness alone shows the agent");
    assert_eq!(p.log_files, 3, "one log per session");
    let d = &p.tokens.today_detail;
    assert_eq!(
        (d.input, d.cache_read, d.output, d.n),
        (1000 + 200 + 100 + 10, 4000, 500 + 10 + 50 + 20, 4),
        "the fork's copy, the torn frame, the old generation and the cut line are not counted"
    );
    assert!(
        p.tokens.cost_today > 0.0,
        "priced at DeepSeek's list prices"
    );
    let models: Vec<&str> = p.tokens.models.iter().map(|m| m.name.as_str()).collect();
    assert!(models.contains(&model) && models.contains(&"deepseek-v4-pro"));
    let projects: Vec<&str> = p.tokens.projects.iter().map(|m| m.name.as_str()).collect();
    assert!(projects.contains(&"shop-api"));

    // the torn frame is finished: only it is new
    let mut whole = zstd(&batches);
    whole.extend(zstd(&[message(5, ts, "msg-2", model, 7, 0, 7)]));
    fs::write(
        dir.path()
            .join(".dsh/sessions/--home-me-shop-api--/s1/session.v4.jsonl.zstd"),
        &whole,
    )
    .unwrap();
    r.svc.refresh(&s, false, now + MIN);
    assert_eq!(snap(&r.svc, &s, now + MIN).tokens.today_detail.n, 5);

    // a fresh start reads everything again without counting it twice
    let mut again = rig(dir.path(), &[], 200, json!({}));
    again.svc.refresh(&s, false, now + 2 * MIN);
    again.svc.refresh(&s, false, now + 3 * MIN);
    assert_eq!(snap(&again.svc, &s, now + 3 * MIN).tokens.today_detail.n, 5);
}

#[test]
fn harness_home_follows_dsh_home_and_ignores_old_logs() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let elsewhere = dir.path().join("dsh-data");
    let d = elsewhere.join("sessions/p/s");
    fs::create_dir_all(&d).unwrap();
    fs::write(
        d.join("session.v4.jsonl"),
        header("s", false, now) + &message(1, now - MIN, "m", "deepseek-v4-flash", 10, 0, 10),
    )
    .unwrap();
    let s = only(json!({}));
    let var = [("DSH_HOME", elsewhere.to_str().unwrap())];
    let mut r = rig(dir.path(), &var, 200, json!({}));
    r.svc.refresh(&s, false, now);
    assert_eq!(snap(&r.svc, &s, now).log_files, 1);
    // ~/.dsh is not looked at when DSH_HOME points elsewhere
    let mut r = rig(dir.path(), &[], 200, json!({}));
    r.svc.refresh(&s, false, now);
    assert_eq!(snap(&r.svc, &s, now).log_files, 0);

    // older than the lookback window: not read
    let old = tempfile::tempdir().unwrap();
    let d = session_dir(old.path(), "p", "s");
    fs::write(
        d.join("session.v4.jsonl"),
        header("s", false, now) + &message(1, now - 20 * DAY, "m", "deepseek-v4-flash", 10, 0, 10),
    )
    .unwrap();
    let mut r = rig(old.path(), &[], 200, json!({}));
    r.svc.refresh(&s, false, now);
    assert_eq!(snap(&r.svc, &s, now).tokens.week, 0);
}

// ------------------------------------------------------------------ review fixes (PR #5)

fn with_total(cny: &str) -> Value {
    let mut body = two_currencies();
    body["balance_infos"][0]["total_balance"] = json!(cny);
    body
}

#[test]
fn another_key_starts_the_balance_readings_over() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("usage-cache.json");
    let now = now_ms();
    let reply = Arc::new(Mutex::new((200, with_total("110.00").to_string())));
    let h = FakeHttp {
        reply: reply.clone(),
        calls: Arc::new(Mutex::new(vec![])),
    };
    let env = Env {
        home: dir.path().to_path_buf(),
        vars: Default::default(),
    };
    let mut svc = UsageService::new(Some(cache.clone()), env, Box::new(h), now - HOUR);
    let a = only(json!({ "apiKey": KEY }));
    svc.refresh(&a, true, now);
    *reply.lock().unwrap() = (200, with_total("100.00").to_string());
    svc.refresh(&a, true, now + 2 * HOUR);
    let day = |p: &ProviderSnapshot| {
        p.balance.as_ref().and_then(|b| {
            b.spend
                .iter()
                .find(|e| e.currency == "CNY")
                .map(|e| e.amount)
        })
    };
    assert_eq!(
        day(&snap(&svc, &a, now + 2 * HOUR)),
        Some(10.0),
        "same account: real spend"
    );

    // the key is swapped for another account's: until it has been asked with, nothing shows
    let b = only(json!({ "apiKey": "sk-another-made-up-account-77" }));
    let p = snap(&svc, &b, now + 2 * HOUR);
    assert!(
        p.balance.is_none(),
        "the previous account's balance is not shown under a new key"
    );
    // the new account has CNY 10: 110 → 10 must not become 100 of "spend"
    *reply.lock().unwrap() = (200, with_total("10.00").to_string());
    svc.refresh(&b, true, now + 3 * HOUR);
    let p = snap(&svc, &b, now + 3 * HOUR);
    assert_eq!(p.balance.as_ref().unwrap().infos[0].total, 10.0);
    assert_eq!(
        day(&p),
        None,
        "one reading of the new account: no estimate at all"
    );
    assert_eq!(svc.state_mut("deepseek").balance_samples["CNY"].len(), 1);

    // readings are tied to a fingerprint, never the key; the cache file holds no key
    let fp = svc.state_mut("deepseek").balance_key.clone().unwrap();
    assert_eq!(fp.len(), 16);
    assert!(fp.bytes().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(
        Some(fp),
        deepseek::key_fingerprint("sk-another-made-up-account-77")
    );
    assert_ne!(
        deepseek::key_fingerprint(KEY),
        deepseek::key_fingerprint("sk-another-made-up-account-77")
    );
    svc.save(now + 3 * HOUR, true);
    let saved = fs::read_to_string(&cache).unwrap();
    assert!(saved.contains("balanceKey"));
    assert!(
        !saved.contains("made-up-account") && !saved.contains("notreal"),
        "no key in the cache"
    );

    // the key is removed: balance and readings are gone, and stay gone with the old key back
    let none = only(json!({ "apiKey": "" }));
    svc.refresh(&none, true, now + 4 * HOUR);
    assert!(snap(&svc, &none, now + 4 * HOUR).balance.is_none());
    let st = svc.state_mut("deepseek");
    assert!(st.balance.is_none() && st.balance_samples.is_empty() && st.balance_key.is_none());
    assert!(
        snap(&svc, &a, now + 4 * HOUR).balance.is_none(),
        "not before asking again"
    );
}

#[test]
fn an_unavailable_answer_without_currency_lines_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let empty = json!({ "is_available": false, "balance_infos": [] });
    let mut r = rig(dir.path(), &[], 200, empty);
    let cfg = |alert: bool, cur: &str| {
        only(
            json!({ "apiKey": KEY, "balanceAlert": alert, "balanceAlertBelow": 5, "balanceAlertCurrency": cur }),
        )
    };
    r.svc.refresh(&cfg(true, ""), true, now);
    let p = snap(&r.svc, &cfg(true, ""), now);
    assert_eq!(p.api_error, None, "a successful answer");
    let b = p.balance.expect("kept, not dropped as 'still checking'");
    assert!(!b.available && b.infos.is_empty());
    // the warning still applies: nothing left in the watched currency
    assert_eq!(b.low.as_deref(), Some(""), "main currency, unknown here");
    let json = serde_json::to_value(&b).unwrap();
    assert_eq!(json["low"], "", "sent to the windows as an empty code");
    assert_eq!(
        snap(&r.svc, &cfg(true, "usd"), now)
            .balance
            .unwrap()
            .low
            .as_deref(),
        Some("USD")
    );
    assert_eq!(
        snap(&r.svc, &cfg(false, ""), now).balance.unwrap().low,
        None
    );
    // an available account with no lines is not "low"
    *r.reply.lock().unwrap() = (
        200,
        json!({ "is_available": true, "balance_infos": [] }).to_string(),
    );
    r.svc.refresh(&cfg(true, ""), true, now + MIN);
    let b = snap(&r.svc, &cfg(true, ""), now + MIN).balance.unwrap();
    assert!(b.available && b.low.is_none());
}
