//! DeepSeek: the prepaid account balance from the official API, with an API key from
//! Settings, plus tokens and cost from DeepSeek Harness's local session logs when there are
//! any. DeepSeek bills pay-as-you-go, so there are no % windows.
//!
//! Balance
//! * `GET https://api.deepseek.com/user/balance` with `Authorization: Bearer <key>`.
//! * `{ "is_available": true, "balance_infos": [{ "currency": "CNY", "total_balance":
//!   "110.00", "granted_balance": "10.00", "topped_up_balance": "100.00" }] }`. The amounts
//!   are strings, and an account can hold more than one currency (CNY and USD).
//! * Asked on the same cadence as the other usage APIs (`pollApiSec`, 429 backs off).
//! * Each reading is kept for a while, so how the balance went down gives a clearly
//!   labelled spend estimate (with the window it was observed over).
//!
//! DeepSeek Harness (`dsh`) logs
//! * `<home>/sessions/<project>/<session>/session.v<N>.jsonl[.zstd]`, `<home>` being
//!   `DSH_HOME` or `~/.dsh` (`%USERPROFILE%\.dsh` on Windows). One append-only event log per
//!   session; older format generations can sit next to the current one, and only the
//!   highest counts. Compressed logs are concatenated zstd frames, one per append batch; a
//!   frame still being written is left for the next read.
//! * Line 1 is the header `{ "type": "session", "id", "cwd", "isSeeded", … }`; then
//!   `{ "type", "seq", "time" (epoch ms), "data" }` events. Usage
//!   `{ inputTokens (cache miss), cacheReadTokens, cacheWriteTokens, outputTokens,
//!   reasoningTokens (already in outputTokens) }` sits on `assistant/message` (`data.usage`,
//!   or the last `usage` chunk of `data.stream`), on retried `assistant/attempt`s (stream
//!   only) and on `compaction/summary`. The model is `data.message.source.model`.
//! * A forked session starts with a copy of its parent's events (`isSeeded`), which end at
//!   `session/end-seed`: those were counted with the parent.
//! * DeepSeek publishes no schema for these files: the layout follows what DSH 0.2.x writes
//!   (format v4). Lines of any other shape are ignored, never guessed at.

use super::common::*;
use super::files::{dedup_paths, list_files, split_paths, FileInfo, ListOptions};
use super::ledger::{Ledger, Tokens};
use crate::settings::ProviderConfig;
use crate::time::{DAY, HOUR};
use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const BALANCE_URL: &str = "https://api.deepseek.com/user/balance";
pub const ID: &str = "deepseek";

/// Logs larger than this are skipped (a session log this big is not a real one).
const MAX_LOG_BYTES: u64 = 64 << 20;
/// Balance readings are kept this long for the spend estimate…
const SAMPLE_KEEP_MS: i64 = 31 * DAY;
/// …and an unchanged reading is stored at most this often.
const SAMPLE_EVERY_MS: i64 = HOUR;
const MAX_SAMPLES: usize = 3000;

#[derive(Default)]
pub struct DeepSeek {
    logs: HashMap<PathBuf, LogState>,
}

/// How far one session log has been read.
#[derive(Default, Clone)]
struct LogState {
    size: u64,
    mtime: i64,
    /// Bytes of the file consumed (complete zstd frames, or complete lines).
    offset: u64,
    /// Decoded text after the last complete line.
    pending: Vec<u8>,
    session: Option<String>,
    project: Option<String>,
    /// Inside a fork's copy of its parent's events (until `session/end-seed`).
    seeding: bool,
    /// The last model picked in this session (`model/selection`).
    model: Option<String>,
}

impl Provider for DeepSeek {
    fn id(&self) -> &'static str {
        ID
    }
    fn name(&self) -> &'static str {
        "DeepSeek"
    }
    fn has_api(&self) -> bool {
        true
    }

    fn scan(&mut self, ctx: &mut Ctx, now: i64) -> usize {
        let since = now - ctx.lookback_days * DAY;
        let homes = harness_homes(ctx.env, ctx.cfg);
        let mut files = 0;
        let mut seen = HashSet::new();
        for home in &homes {
            for f in session_logs(&home.join("sessions"), since) {
                if !seen.insert(f.path.clone()) {
                    continue;
                }
                files += 1;
                let st = self.logs.entry(f.path.clone()).or_default();
                read_log(ctx.ledger, &f, st, now);
            }
        }
        self.logs.retain(|p, _| seen.contains(p));
        // Harness on this computer, or a key to ask the balance with: the agent is here
        ctx.state.installed =
            !ctx.cfg.api_key.trim().is_empty() || homes.iter().any(|h| h.join("sessions").is_dir());
        files
    }

    fn poll(&mut self, ctx: &mut Ctx, now: i64) {
        let key = ctx.cfg.api_key.trim().to_string();
        // a replaced or removed key is another account: its readings must not carry over
        bind_balance_to_key(ctx.state, &key);
        if key.is_empty() {
            // nothing to ask with yet: the Agents page asks for a key
            ctx.state.api_error = None;
            return;
        }
        let headers = [
            ("Authorization", format!("Bearer {key}")),
            ("Accept", "application/json".to_string()),
            ("User-Agent", "agentmeter/0.2".to_string()),
        ];
        match fetch_json(ctx.http, "GET", BALANCE_URL, &headers, None) {
            // the error text of the HTTP client names the URL, never the headers
            Err(e) => {
                ctx.state.api_error = Some(format!(
                    "연결 실패: {}",
                    e.chars().take(120).collect::<String>()
                ))
            }
            Ok(r) if r.status == 429 => {
                ctx.state.api_error = Some("요청이 너무 많습니다 (잠시 후 재시도)".into());
                ctx.backoff = true;
            }
            Ok(r) if r.status == 401 || r.status == 403 => {
                ctx.state.api_error = Some(format!("API 키가 올바르지 않습니다 ({})", r.status));
            }
            Ok(r) if !r.ok() => ctx.state.api_error = Some(format!("잔액 API 오류 ({})", r.status)),
            Ok(r) => match r.json.as_ref().map(|j| parse_balance(j, now)) {
                Some(Ok(b)) => {
                    ctx.state.api_error = None;
                    record_balance(&mut ctx.state.balance_samples, &b, now);
                    ctx.state.balance = Some(b);
                }
                Some(Err(e)) => ctx.state.api_error = Some(e),
                None => ctx.state.api_error = Some("잔액 API 오류 (응답 형식)".into()),
            },
        }
    }

    fn windows(&self, _st: &ProviderState, _now: i64) -> Vec<UsageWindow> {
        vec![]
    }
}

// ------------------------------------------------------------------ balance
/// An amount: `"110.00"` (as documented) or a plain number.
fn amount(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    let n = v
        .as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))?;
    n.is_finite().then_some(n)
}

/// A balance response body as text (malformed JSON is an error, not a panic).
pub fn parse_balance_body(body: &str, now: i64) -> Result<Balance, String> {
    let json: Value =
        serde_json::from_str(body).map_err(|_| "잔액 API 오류 (응답 형식)".to_string())?;
    parse_balance(&json, now)
}

/// Read one balance response (body of an HTTP 200).
pub fn parse_balance(json: &Value, now: i64) -> Result<Balance, String> {
    let Some(obj) = json.as_object() else {
        return Err("잔액 API 오류 (응답 형식)".into());
    };
    let list = obj.get("balance_infos");
    if list.is_some_and(|l| !l.is_array() && !l.is_null()) {
        return Err("잔액 API 오류 (응답 형식)".into());
    }
    if !obj.contains_key("is_available") && list.is_none() {
        return Err("응답에 잔액 정보가 없습니다".into());
    }
    let mut infos: Vec<BalanceInfo> = vec![];
    for b in list.and_then(|l| l.as_array()).into_iter().flatten() {
        let Some(currency) = str_of(b.get("currency"))
            .map(|c| c.trim().to_ascii_uppercase())
            .filter(|c| !c.is_empty() && c.len() <= 8)
        else {
            continue;
        };
        let Some(total) = amount(b.get("total_balance")) else {
            continue;
        };
        if infos.iter().any(|i| i.currency == currency) {
            continue;
        }
        infos.push(BalanceInfo {
            currency,
            total,
            granted: amount(b.get("granted_balance")).unwrap_or(0.0),
            topped_up: amount(b.get("topped_up_balance")).unwrap_or(0.0),
        });
    }
    let available = obj
        .get("is_available")
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| infos.iter().any(|i| i.total > 0.0));
    Ok(Balance {
        at: now,
        available,
        infos,
        low: None,
        spend: vec![],
    })
}

/// A short fingerprint of an API key (the first 8 bytes of its SHA-256, in hex), to tell
/// which key readings came from without keeping the key itself. `None` for no key.
pub fn key_fingerprint(key: &str) -> Option<String> {
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    let digest = Sha256::digest(key.as_bytes());
    Some(digest[..8].iter().map(|b| format!("{b:02x}")).collect())
}

/// Tie the stored balance and its readings to `key`: when the key changed (another account)
/// or is gone, the last balance and every reading are dropped, so a drop from one account's
/// total to another's never shows up as spend.
pub fn bind_balance_to_key(state: &mut ProviderState, key: &str) {
    let fp = key_fingerprint(key);
    if state.balance_key != fp {
        state.balance = None;
        state.balance_samples.clear();
        state.balance_key = fp;
    }
}

/// Keep a reading for the spend estimate: when it changed, else at most once an hour.
pub fn record_balance(samples: &mut BTreeMap<String, Vec<(i64, f64)>>, b: &Balance, now: i64) {
    for i in &b.infos {
        let v = samples.entry(i.currency.clone()).or_default();
        let keep = match v.last() {
            Some((t, total)) => {
                now > *t && ((total - i.total).abs() > 1e-9 || now - t >= SAMPLE_EVERY_MS)
            }
            None => true,
        };
        if keep {
            v.push((now, i.total));
        }
    }
    for v in samples.values_mut() {
        v.retain(|(t, _)| *t >= now - SAMPLE_KEEP_MS);
        if v.len() > MAX_SAMPLES {
            let drop = v.len() - MAX_SAMPLES;
            v.drain(..drop);
        }
    }
    samples.retain(|_, v| !v.is_empty());
}

/// Spend over the last day and month, estimated from the readings: every drop between two
/// readings counts as spend, every rise (a top-up) is skipped. A period is only reported
/// once its readings cover a fair part of it (1 h for the day, 2 days for the month), and
/// always with the span they actually cover.
pub fn spend_estimates(
    samples: &BTreeMap<String, Vec<(i64, f64)>>,
    now: i64,
) -> Vec<SpendEstimate> {
    let mut out = vec![];
    for (currency, v) in samples {
        for (period, len, min) in [("day", DAY, HOUR), ("month", 30 * DAY, 2 * DAY)] {
            let pts: Vec<&(i64, f64)> = v.iter().filter(|(t, _)| *t >= now - len).collect();
            let (Some(first), Some(last)) = (pts.first(), pts.last()) else {
                continue;
            };
            let observed = last.0 - first.0;
            if observed < min {
                continue;
            }
            let spent: f64 = pts.windows(2).map(|w| (w[0].1 - w[1].1).max(0.0)).sum();
            out.push(SpendEstimate {
                currency: currency.clone(),
                period: period.into(),
                amount: round2(spent),
                observed_ms: observed,
            });
        }
    }
    out
}

/// The currency whose total is under the configured warning amount, when the warning is on.
/// An empty currency setting watches the account's first (main) currency. With nothing in
/// the watched currency at all while the platform says the account can't pay
/// (`is_available: false`, e.g. an empty `balance_infos`), the balance is as low as it gets:
/// that warns too, with the watched currency ("" when it is the main one, unknown here).
pub fn low_balance(b: &Balance, cfg: &ProviderConfig) -> Option<String> {
    if !cfg.balance_alert || cfg.balance_alert_below <= 0.0 {
        return None;
    }
    let want = cfg.balance_alert_currency.trim();
    let info = if want.is_empty() {
        b.infos.first()
    } else {
        b.infos
            .iter()
            .find(|i| i.currency.eq_ignore_ascii_case(want))
    };
    match info {
        Some(i) => (i.total < cfg.balance_alert_below).then(|| i.currency.clone()),
        None if !b.available => Some(want.to_ascii_uppercase()),
        None => None,
    }
}

/// `sk-…f3a9`: enough to tell keys apart, never enough to use one. Short keys show nothing.
pub fn mask_key(key: &str) -> String {
    let key = key.trim();
    let chars: Vec<char> = key.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    if chars.len() < 12 {
        return "••••".into();
    }
    let head: String = if key.starts_with("sk-") {
        "sk-".into()
    } else {
        chars[..2].iter().collect()
    };
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

// ------------------------------------------------------------------ DeepSeek Harness logs
/// Folders DeepSeek Harness may keep its data in (each holding `sessions/`).
pub fn harness_homes(env: &Env, cfg: &ProviderConfig) -> Vec<PathBuf> {
    let home = &env.home;
    let mut dirs = split_paths(&cfg.log_path, home);
    match env.var("DSH_HOME") {
        Some(d) => dirs.extend(split_paths(d, home)),
        None => dirs.push(home.join(".dsh")),
    }
    dirs.extend(split_paths(&cfg.extra_paths, home));
    dedup_paths(dirs)
}

/// `session.jsonl[.zstd]` is generation 0, `session.v<N>.jsonl[.zstd]` generation N.
fn generation(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("session")?;
    let rest = rest.strip_suffix(".zstd").unwrap_or(rest);
    let rest = rest.strip_suffix(".jsonl")?;
    if rest.is_empty() {
        return Some(0);
    }
    let n = rest.strip_prefix(".v")?;
    if n.is_empty() || n.len() > 4 || n.starts_with('0') || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

/// The current log of every session under `root` (`<project>/<session>/session…`): the
/// highest generation in each session folder.
fn session_logs(root: &Path, since: i64) -> Vec<FileInfo> {
    let all = list_files(
        root,
        &ListOptions {
            matches: &|n| generation(n).is_some(),
            skip_dir: None,
            modified_since: since,
            max_depth: 2,
        },
    );
    let mut best: BTreeMap<PathBuf, (u32, FileInfo)> = BTreeMap::new();
    for f in all {
        // only `<project>/<session>/<file>`, two levels below `sessions/`
        let depth = f.path.strip_prefix(root).map(|p| p.components().count());
        if depth.ok() != Some(3) {
            continue;
        }
        let gen = f
            .path
            .file_name()
            .and_then(|n| generation(&n.to_string_lossy()))
            .unwrap_or(0);
        let dir = f.path.parent().map(Path::to_path_buf).unwrap_or_default();
        let compressed = f.path.extension().is_some_and(|e| e == "zstd");
        match best.get(&dir) {
            // the same generation both ways: the compressed one is what DSH writes by default
            Some((g, b))
                if *g > gen
                    || (*g == gen
                        && b.path.extension().is_some_and(|e| e == "zstd")
                        && !compressed) => {}
            _ => {
                best.insert(dir, (gen, f));
            }
        }
    }
    // a current log this big is not a real session: skipped (not swapped for an older one)
    best.into_values()
        .map(|(_, f)| f)
        .filter(|f| f.size <= MAX_LOG_BYTES)
        .collect()
}

/// Read what was added to one log since the last time.
fn read_log(ledger: &mut Ledger, f: &FileInfo, st: &mut LogState, now: i64) {
    if f.size == st.size && f.mtime == st.mtime {
        return;
    }
    if f.size < st.offset {
        // rewritten from scratch: start over (the ledger keys keep it from counting twice)
        *st = LogState::default();
    }
    let Ok(mut file) = std::fs::File::open(&f.path) else {
        return;
    };
    let mut bytes = vec![];
    if file.seek(SeekFrom::Start(st.offset)).is_err() || file.read_to_end(&mut bytes).is_err() {
        return;
    }
    st.size = f.size;
    st.mtime = f.mtime;
    let session_dir = f
        .path
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_string());
    let project_dir = f
        .path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().trim_matches('-').to_string())
        .filter(|n| !n.is_empty());
    if st.project.is_none() {
        st.project = project_dir;
    }
    let mut on_text = |st: &mut LogState, text: &[u8]| {
        st.pending.extend_from_slice(text);
        let Some(end) = memchr::memrchr(b'\n', &st.pending) else {
            return;
        };
        let lines: Vec<u8> = st.pending.drain(..=end).collect();
        for line in lines.split(|b| *b == b'\n') {
            if line.len() < 2 {
                continue;
            }
            if let Ok(v) = serde_json::from_slice::<Value>(line) {
                on_event(ledger, st, &v, session_dir.as_deref(), f.mtime, now);
            }
        }
    };
    if f.path.extension().is_some_and(|e| e == "zstd") {
        let (frames, used) = zstd_frames(&bytes);
        for text in frames {
            on_text(st, &text);
        }
        st.offset += used as u64;
    } else {
        // plain JSONL: only complete lines are taken
        let end = memchr::memrchr(b'\n', &bytes).map(|i| i + 1).unwrap_or(0);
        on_text(st, &bytes[..end]);
        st.offset += end as u64;
    }
}

/// Decode the complete zstd frames at the start of `bytes`: their text, and how many bytes
/// they took. Stops at a frame still being written, or one that is damaged.
pub fn zstd_frames(bytes: &[u8]) -> (Vec<Vec<u8>>, usize) {
    let mut out = vec![];
    let mut dec = FrameDecoder::new();
    let mut input = bytes;
    let mut used = 0;
    while !input.is_empty() {
        match dec.init(&mut input) {
            Ok(()) => {}
            Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
                length,
                ..
            })) => {
                let Some(rest) = input.get(length as usize..) else {
                    break;
                };
                input = rest;
                used = bytes.len() - input.len();
                continue;
            }
            Err(_) => break,
        }
        if !matches!(
            dec.decode_blocks(&mut input, BlockDecodingStrategy::All),
            Ok(true)
        ) {
            break;
        }
        let Some(text) = dec.collect() else { break };
        if let (Some(want), Some(got)) =
            (dec.get_checksum_from_data(), dec.get_calculated_checksum())
        {
            if want != got {
                break;
            }
        }
        out.push(text);
        used = bytes.len() - input.len();
    }
    (out, used)
}

/// The usage object of an event: `data.usage`, else the last `usage` chunk of `data.stream`.
fn usage_of(data: &Value, from_stream_only: bool) -> Option<&Value> {
    let direct = if from_stream_only {
        None
    } else {
        data.get("usage").filter(|u| u.is_object())
    };
    direct.or_else(|| {
        data.get("stream")?.as_array()?.iter().rev().find_map(|c| {
            let chunk = c.get("chunk").unwrap_or(c);
            (str_of(chunk.get("type")) == Some("usage"))
                .then(|| chunk.get("usage"))
                .flatten()
                .filter(|u| u.is_object())
        })
    })
}

/// One event line of a Harness session log.
fn on_event(
    ledger: &mut Ledger,
    st: &mut LogState,
    ev: &Value,
    session_dir: Option<&str>,
    mtime: i64,
    now: i64,
) {
    let kind = str_of(ev.get("type")).unwrap_or("");
    let data = ev.get("data").unwrap_or(&Value::Null);
    match kind {
        "session" => {
            st.session = str_of(ev.get("id")).map(String::from);
            st.seeding = ev.get("isSeeded").and_then(|v| v.as_bool()) == Some(true);
            if let Some(p) = str_of(ev.get("cwd")).and_then(project_name) {
                st.project = Some(p);
            }
            return;
        }
        "session/end-seed" => {
            st.seeding = false;
            return;
        }
        "model/selection" => {
            if let Some(m) = str_of(data.get("model")) {
                st.model = Some(m.to_string());
            }
            return;
        }
        _ => {}
    }
    // a fork's copy of its parent's events was counted with the parent
    if st.seeding {
        return;
    }
    let session = st
        .session
        .clone()
        .or_else(|| session_dir.map(String::from))
        .unwrap_or_default();
    let seq = ev.get("seq").and_then(|v| v.as_i64());
    let at = |what: &str| seq.map(|s| format!("{session}:{what}:{s}"));
    let (usage, key, model) = match kind {
        "assistant/message" => {
            let msg = data.get("message").unwrap_or(&Value::Null);
            let key = str_of(msg.get("id"))
                .map(|id| format!("m:{id}"))
                .or_else(|| at("message"));
            let model = str_of(msg.pointer("/source/model")).map(String::from);
            (usage_of(data, false), key, model)
        }
        // a retried call the provider still answered (and billed)
        "assistant/attempt" => (usage_of(data, true), at("attempt"), None),
        "compaction/summary" => {
            let key = str_of(data.get("compactionId"))
                .map(|id| format!("c:{id}"))
                .or_else(|| at("compaction"));
            (
                usage_of(data, false),
                key,
                str_of(data.get("model")).map(String::from),
            )
        }
        _ => return,
    };
    let (Some(u), Some(key)) = (usage, key) else {
        return;
    };
    let t = Tokens {
        input: num(u.get("inputTokens")),
        cache_read: num(u.get("cacheReadTokens")),
        cache_write: num(u.get("cacheWriteTokens")),
        // reasoningTokens are already part of outputTokens
        output: num(u.get("outputTokens")),
    };
    let ts = ev
        .get("time")
        .and_then(|v| v.as_f64())
        .filter(|t| *t > 0.0)
        .map(|t| {
            if t < 1e11 {
                (t * 1000.0) as i64
            } else {
                t as i64
            }
        })
        .unwrap_or(mtime);
    let model = model.or_else(|| st.model.clone());
    ledger.record(
        ID,
        &key,
        ts,
        t,
        model.as_deref(),
        st.project.as_deref(),
        now,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_keys() {
        assert_eq!(mask_key("sk-madeup-not-a-real-key-f3a9"), "sk-…f3a9");
        assert_eq!(mask_key("  sk-madeup-not-a-real-key-f3a9\n"), "sk-…f3a9");
        assert_eq!(mask_key("abcdefghijklmnop"), "ab…mnop");
        assert_eq!(mask_key("sk-short"), "••••");
        assert_eq!(mask_key(""), "");
        let key = "sk-madeupfixturemiddlepartf3a9";
        let m = mask_key(key);
        assert!(!m.contains("fixture"), "the middle never shows");
        assert!(m.chars().count() <= 8);
    }

    #[test]
    fn generations() {
        assert_eq!(generation("session.jsonl"), Some(0));
        assert_eq!(generation("session.jsonl.zstd"), Some(0));
        assert_eq!(generation("session.v4.jsonl.zstd"), Some(4));
        assert_eq!(generation("session.v12.jsonl"), Some(12));
        assert_eq!(generation("session.v05.jsonl"), None);
        assert_eq!(generation("session.lock"), None);
        assert_eq!(generation("session.v4.json"), None);
    }

    #[test]
    fn spend_from_balance_drops() {
        let mut s = BTreeMap::new();
        let b = |total: f64| Balance {
            infos: vec![BalanceInfo {
                currency: "CNY".into(),
                total,
                ..Default::default()
            }],
            ..Default::default()
        };
        let t0 = 100 * DAY;
        record_balance(&mut s, &b(100.0), t0);
        // too short a window for anything yet
        assert!(spend_estimates(&s, t0).is_empty());
        record_balance(&mut s, &b(90.0), t0 + HOUR);
        record_balance(&mut s, &b(150.0), t0 + 2 * HOUR); // a top-up is not spend
        record_balance(&mut s, &b(145.5), t0 + 3 * HOUR);
        let e = spend_estimates(&s, t0 + 3 * HOUR);
        assert_eq!(
            e.len(),
            1,
            "a day estimate only: 3 h are too few for a month"
        );
        assert_eq!((e[0].period.as_str(), e[0].amount), ("day", 14.5));
        assert_eq!(e[0].observed_ms, 3 * HOUR);
        // an unchanged reading is kept at most hourly
        record_balance(&mut s, &b(145.5), t0 + 3 * HOUR + 60_000);
        assert_eq!(s["CNY"].len(), 4);
    }
}
