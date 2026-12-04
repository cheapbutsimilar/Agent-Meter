//! `agentmeter mcp`: an MCP server on stdio, so an agent can ask about its own limits.
//!
//! JSON-RPC 2.0, one message per line. stdout carries nothing but protocol messages; anything
//! else goes to stderr. Three tools, answered from the same reading as the status line:
//!
//! * `usage.status`    – every agent's windows: used %, reset, ETA
//! * `usage.forecast`  – one window's burn rate and forecast, with the evidence
//! * `usage.would_fit` – whether work of so many tokens / minutes still fits
//!
//! A tool call never takes the server down: every failure is a result with `isError`.

use crate::args::Args;
use crate::store::{Loaded, Store};
use agentmeter_core::guard::{self, Lang};
use agentmeter_core::serde_json::{self, json, Value};
use agentmeter_core::time::now_ms;
use std::io::{BufRead, Write};
use std::time::Duration;

/// Protocol revisions this server speaks (it only uses what all of them share).
const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// At most one background refresh per this long, however many calls come in.
const REFRESH_EVERY_MS: i64 = 60_000;

pub const VALUE_OPTS: [&str; 1] = ["timeout"];
pub const SWITCHES: [&str; 2] = ["no-refresh", "underscore-names"];

pub struct Server {
    /// How long a tool call waits for a refresh it had to start (ms).
    pub refresh_wait_ms: u64,
    pub allow_refresh: bool,
    /// Advertise `usage_status` instead of `usage.status` (both are always accepted).
    pub underscore_names: bool,
    /// Protocol revision agreed in `initialize`.
    protocol: String,
    last_refresh: i64,
    open: Box<dyn Fn() -> Store>,
}

fn tool_defs(underscore: bool) -> Value {
    let name = |n: &str| {
        if underscore {
            n.replace('.', "_")
        } else {
            n.to_string()
        }
    };
    let provider = json!({
        "type": "string",
        "description": "Agent id: claude (default), codex, gemini, antigravity, grok, minimax, zai, qwen, deepseek."
    });
    json!([
        {
            "name": name("usage.status"),
            "description": "Current usage limits of the coding agents on this computer, from AgentMeter's local data: per agent, each rate-limit window (5-hour, weekly, …) with used %, reset time, burn rate and when it would run out. Call this to see how much of your own limit is left.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "description": "Only this agent (claude, codex, …). Omit for all agents with data." }
                }
            }
        },
        {
            "name": name("usage.forecast"),
            "description": "Forecast for one rate-limit window: burn rate (percentage points per hour), ETA to 100%, whether it runs out before the window resets, and what the forecast is based on (number of readings, time span, confidence).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": provider,
                    "window": { "type": "string", "description": "Window id: 5h (default), 7d (weekly), or another id that usage.status lists." }
                }
            }
        },
        {
            "name": name("usage.would_fit"),
            "description": "Whether a piece of work fits in the remaining limit. Give an estimate of its size in tokens and/or its duration in minutes; returns fits (true, false, or null when there is too little data), the remaining %, and how the estimate was made.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tokens": { "type": "number", "description": "Estimated tokens the work will use (input + output + cache writes; cache reads count 10%)." },
                    "minutes": { "type": "number", "description": "Estimated duration in minutes, at the current burn rate." },
                    "provider": provider
                }
            }
        }
    ])
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

impl Server {
    pub fn new(open: Box<dyn Fn() -> Store>) -> Self {
        Self {
            refresh_wait_ms: 4000,
            allow_refresh: true,
            underscore_names: false,
            protocol: PROTOCOLS[1].to_string(),
            last_refresh: 0,
            open,
        }
    }

    /// The cache's snapshot; when there is none (or it is stale), one short attempt to have
    /// it collected first.
    fn snapshot(&mut self, store: &Store, provider: &str) -> Result<(Loaded, i64), String> {
        let mut now = now_ms();
        let mut loaded = store.load_with_events(now);
        let mut tried = false;
        if loaded.is_stale(now) && self.allow_refresh && now - self.last_refresh >= REFRESH_EVERY_MS
        {
            self.last_refresh = now;
            tried = true;
            let wait = Duration::from_millis(self.refresh_wait_ms);
            if store.refresh_in_background(provider, wait) {
                now = now_ms();
                loaded = store.load_with_events(now);
            }
        }
        if loaded.saved_at.is_none() {
            return Err(format!(
                "No AgentMeter usage data yet (no cache at {}). {} Start the AgentMeter app, or \
                 run `agentmeter refresh`, then call this tool again.",
                store.cache_path().display(),
                if tried {
                    "A refresh was started but had not finished after a short wait."
                } else {
                    "No refresh was attempted."
                }
            ));
        }
        Ok((loaded, now))
    }

    fn call_tool(&mut self, name: &str, args: &Value) -> Result<Value, String> {
        let store = (self.open)();
        let g = store.settings.guard.clone();
        let text = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let number = |k: &str| match args.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
                .map(Some)
                .ok_or_else(|| format!("`{k}` must be a number.")),
        };
        let provider = text("provider").unwrap_or("claude").to_ascii_lowercase();
        match name.replace('.', "_").as_str() {
            "usage_status" => {
                let only = text("provider").map(|_| provider.as_str());
                let (loaded, now) = self.snapshot(&store, only.unwrap_or("all"))?;
                let mut status = guard::status(&loaded.snapshot, &g);
                if let Some(id) = only {
                    status.providers.retain(|p| p.id == id);
                    if status.providers.is_empty() {
                        return Err(format!(
                            "No usage data for provider \"{id}\" (not installed, switched off in \
                             AgentMeter, or never read)."
                        ));
                    }
                }
                let summary: Vec<String> = status
                    .providers
                    .iter()
                    .filter_map(|p| guard::brief(p, now, Lang::En))
                    .collect();
                let mut v = serde_json::to_value(&status).map_err(|e| e.to_string())?;
                v["savedAt"] = json!(loaded.saved_at);
                v["ageSeconds"] = json!(loaded.age_ms(now).map(|a| a / 1000));
                v["stale"] = json!(loaded.is_stale(now));
                v["summary"] = json!(summary);
                Ok(v)
            }
            "usage_forecast" => {
                let window = text("window").unwrap_or("5h");
                let (loaded, now) = self.snapshot(&store, &provider)?;
                let f = guard::forecast(&loaded.snapshot, &g, &provider, window)?;
                let mut v = serde_json::to_value(&f).map_err(|e| e.to_string())?;
                v["stale"] = json!(loaded.is_stale(now));
                Ok(v)
            }
            "usage_would_fit" => {
                let (tokens, minutes) = (number("tokens")?, number("minutes")?);
                let (loaded, now) = self.snapshot(&store, &provider)?;
                let fit = guard::would_fit(&loaded.snapshot, &g, &provider, tokens, minutes)?;
                let mut v = serde_json::to_value(&fit).map_err(|e| e.to_string())?;
                v["stale"] = json!(loaded.is_stale(now));
                Ok(v)
            }
            _ => Err(format!(
                "Unknown tool \"{name}\". Tools: usage.status, usage.forecast, usage.would_fit."
            )),
        }
    }

    /// Answer one JSON-RPC message (None: a notification, nothing to send).
    pub fn handle(&mut self, line: &str) -> Option<Value> {
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            return Some(rpc_error(Value::Null, -32700, "Parse error"));
        };
        if !msg.is_object() {
            return Some(rpc_error(Value::Null, -32600, "Invalid Request"));
        }
        let id = msg.get("id").cloned().filter(|i| !i.is_null());
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            // a response to something we never asked, or junk: answer only if it had an id
            return (id.is_some() && msg.get("result").is_none() && msg.get("error").is_none())
                .then(|| rpc_error(id.unwrap_or(Value::Null), -32600, "Invalid Request"));
        };
        let id = id?; // notifications (initialized, cancelled, …) get no answer
        let null = Value::Null;
        let params = msg.get("params").unwrap_or(&null);
        Some(match method {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Value::as_str);
                self.protocol = asked
                    .filter(|v| PROTOCOLS.contains(v))
                    .unwrap_or(PROTOCOLS[0])
                    .to_string();
                rpc_result(
                    id,
                    json!({
                        "protocolVersion": self.protocol,
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": { "name": "agentmeter", "version": env!("CARGO_PKG_VERSION") },
                        "instructions": "Usage limits of the coding agents on this computer, read from AgentMeter's local data (nothing leaves the machine). Before a long or heavy step, check usage.status, or usage.would_fit with an estimate.",
                    }),
                )
            }
            "ping" => rpc_result(id, json!({})),
            "tools/list" => rpc_result(id, json!({ "tools": tool_defs(self.underscore_names) })),
            "tools/call" => {
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return Some(rpc_error(id, -32602, "Invalid params: missing tool name"));
                };
                let empty = json!({});
                let args = params
                    .get("arguments")
                    .filter(|a| a.is_object())
                    .unwrap_or(&empty);
                let result = match self.call_tool(name, args) {
                    Ok(v) => {
                        let text = serde_json::to_string_pretty(&v).unwrap_or_default();
                        let mut r = json!({ "content": [{ "type": "text", "text": text }], "isError": false });
                        if self.protocol.as_str() >= "2025-06-18" {
                            r["structuredContent"] = v;
                        }
                        r
                    }
                    Err(e) => {
                        json!({ "content": [{ "type": "text", "text": e }], "isError": true })
                    }
                };
                rpc_result(id, result)
            }
            _ => rpc_error(id, -32601, &format!("Method not found: {method}")),
        })
    }

    /// Serve until the input ends.
    pub fn serve(&mut self, input: impl BufRead, mut output: impl Write) {
        for line in input.lines() {
            let Ok(line) = line else { break };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(reply) = self.handle(line) {
                if writeln!(output, "{reply}").is_err() || output.flush().is_err() {
                    break; // the client is gone
                }
            }
        }
    }
}

pub fn run(raw: &[String]) -> i32 {
    let args = Args::parse(raw, &VALUE_OPTS, &SWITCHES);
    let mut server = Server::new(Box::new(Store::open));
    server.allow_refresh = !args.has("no-refresh");
    server.underscore_names = args.has("underscore-names");
    if let Some(ms) = args.num("timeout") {
        server.refresh_wait_ms = ms.clamp(0.0, 30_000.0) as u64;
    }
    let _ = writeln!(std::io::stderr(), "agentmeter mcp: serving on stdio");
    server.serve(std::io::stdin().lock(), std::io::stdout().lock());
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testing::{empty, with_claude, Fixture};

    fn server(f: &Fixture) -> Server {
        let env = f.env();
        let mut s = Server::new(Box::new(move || Store::with_env(env.clone())));
        s.allow_refresh = false; // the tests never start processes
        s
    }

    fn call(s: &mut Server, name: &str, args: Value) -> Value {
        let req = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                          "params": { "name": name, "arguments": args } });
        let r = s.handle(&req.to_string()).unwrap();
        assert_eq!(r["id"], json!(7));
        r["result"].clone()
    }

    fn payload(result: &Value) -> Value {
        assert_eq!(result["isError"], json!(false), "{result}");
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn handshake_and_tool_list() {
        let f = with_claude(78.0, 23.0);
        let mut s = server(&f);
        let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-06-18", "capabilities": {},
                        "clientInfo": { "name": "t", "version": "0" } } });
        let r = s.handle(&init.to_string()).unwrap();
        assert_eq!(r["jsonrpc"], json!("2.0"));
        assert_eq!(r["result"]["protocolVersion"], json!("2025-06-18"));
        assert_eq!(r["result"]["serverInfo"]["name"], json!("agentmeter"));
        assert!(r["result"]["capabilities"]["tools"].is_object());
        // a revision it doesn't know: it offers its newest
        let odd = json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize",
                          "params": { "protocolVersion": "2099-01-01" } });
        let r = s.handle(&odd.to_string()).unwrap();
        assert_eq!(r["result"]["protocolVersion"], json!(PROTOCOLS[0]));

        // notifications get no answer; ping does
        assert!(s
            .handle(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none());
        assert!(s
            .handle(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{}}"#)
            .is_none());
        let r = s
            .handle(r#"{"jsonrpc":"2.0","id":"p","method":"ping"}"#)
            .unwrap();
        assert_eq!(
            (r["id"].clone(), r["result"].clone()),
            (json!("p"), json!({}))
        );

        let r = s
            .handle(r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#)
            .unwrap();
        let tools = r["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["usage.status", "usage.forecast", "usage.would_fit"]);
        for t in tools {
            assert_eq!(t["inputSchema"]["type"], json!("object"));
            assert!(t["description"].as_str().unwrap().len() > 40);
        }
        s.underscore_names = true;
        let r = s
            .handle(r#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#)
            .unwrap();
        assert_eq!(r["result"]["tools"][0]["name"], json!("usage_status"));
    }

    #[test]
    fn protocol_errors_are_answers_not_crashes() {
        let f = with_claude(78.0, 23.0);
        let mut s = server(&f);
        assert_eq!(s.handle("{ nope").unwrap()["error"]["code"], json!(-32700));
        assert_eq!(s.handle("[1,2]").unwrap()["error"]["code"], json!(-32600));
        assert_eq!(
            s.handle(r#"{"id":5}"#).unwrap()["error"]["code"],
            json!(-32600)
        );
        assert!(s
            .handle(r#"{"jsonrpc":"2.0","id":5,"result":{}}"#)
            .is_none());
        let r = s
            .handle(r#"{"jsonrpc":"2.0","id":6,"method":"resources/list"}"#)
            .unwrap();
        assert_eq!(r["error"]["code"], json!(-32601));
        let r = s
            .handle(r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{}}"#)
            .unwrap();
        assert_eq!(r["error"]["code"], json!(-32602));
        // a tool that fails is a result with isError, and the server keeps going
        let r = call(&mut s, "usage.nope", json!({}));
        assert_eq!(r["isError"], json!(true));
        let r = call(&mut s, "usage.would_fit", json!({ "tokens": "lots" }));
        assert_eq!(r["isError"], json!(true));
        assert!(r["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("`tokens` must be a number"));
        let r = call(&mut s, "usage.would_fit", json!({}));
        assert!(r["content"][0]["text"].as_str().unwrap().contains("tokens"));
        let r = call(&mut s, "usage.forecast", json!({ "window": "month" }));
        assert!(
            r["content"][0]["text"].as_str().unwrap().contains("5h, 7d"),
            "{r}"
        );
        let r = call(&mut s, "usage.status", json!({ "provider": "grok" }));
        assert_eq!(r["isError"], json!(true));
        assert!(payload(&call(&mut s, "usage.status", json!({})))["providers"].is_array());
    }

    #[test]
    fn the_three_tools_say_what_the_cache_says() {
        let f = with_claude(78.0, 23.0);
        let mut s = server(&f);
        s.handle(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#);

        let r = call(&mut s, "usage.status", json!({}));
        let v = payload(&r);
        assert_eq!(r["structuredContent"], v, "the same data, structured");
        assert_eq!(v["stale"], json!(false));
        let p = &v["providers"][0];
        assert_eq!(p["id"], json!("claude"));
        assert_eq!(p["windows"][0]["id"], json!("5h"));
        assert_eq!(p["windows"][0]["usedPercent"], json!(78.0));
        assert_eq!(p["windows"][0]["remainingPercent"], json!(22.0));
        assert!(p["windows"][0]["resetsAt"].is_i64());
        assert_eq!(p["windows"][1]["usedPercent"], json!(23.0));
        assert!(v["summary"][0].as_str().unwrap().contains("5H 78% used"));
        // the underscore spelling of a name is the same tool
        let v2 = payload(&call(
            &mut s,
            "usage_status",
            json!({ "provider": "Claude" }),
        ));
        assert_eq!(v2["providers"][0]["windows"][0]["usedPercent"], json!(78.0));
        assert_eq!(v2["providers"][0]["windows"][1]["id"], json!("7d"));

        let v = payload(&call(&mut s, "usage.forecast", json!({})));
        assert_eq!(
            (v["provider"].clone(), v["id"].clone()),
            (json!("claude"), json!("5h"))
        );
        // 78% after 200 of the window's 300 minutes: 23.4 points/hour by pace alone
        assert_eq!(v["ratePerHour"], json!(23.4));
        assert_eq!(v["basis"]["method"], json!("pace"));
        assert_eq!(v["basis"]["confidence"], json!("low"));
        assert_eq!(v["exhaustBeforeReset"], json!(true));
        assert!(v["eta"].is_i64());
        let wk = payload(&call(
            &mut s,
            "usage.forecast",
            json!({ "window": "weekly" }),
        ));
        assert_eq!(wk["id"], json!("7d"));

        // 30 minutes at 23.4 points/hour = 11.7 points: 89.7%, fits; two hours don't
        let v = payload(&call(&mut s, "usage.would_fit", json!({ "minutes": 30 })));
        assert_eq!(v["fits"], json!(true));
        assert_eq!(v["remainingPercent"], json!(22.0));
        assert_eq!(v["windows"][0]["estimatedCostPercent"], json!(11.7));
        assert_eq!(v["windows"][0]["projectedPercent"], json!(89.7));
        let v = payload(&call(&mut s, "usage.would_fit", json!({ "minutes": 120 })));
        assert_eq!(v["fits"], json!(false));
        assert_eq!(v["limitingWindow"], json!("5h"));
        assert!(v["basis"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b.as_str().unwrap().contains("would overflow")));
        // tokens alone can't be judged without tokens counted in the window: unknown, not a guess
        let v = payload(&call(
            &mut s,
            "usage.would_fit",
            json!({ "tokens": 500000 }),
        ));
        assert_eq!(v["fits"], json!(null));
    }

    #[test]
    fn no_cache_is_a_clear_error_and_older_clients_get_plain_text() {
        let e = empty();
        let mut s = server(&e);
        s.handle(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#);
        for tool in ["usage.status", "usage.forecast", "usage.would_fit"] {
            let r = call(&mut s, tool, json!({ "minutes": 5 }));
            assert_eq!(r["isError"], json!(true));
            let text = r["content"][0]["text"].as_str().unwrap();
            assert!(text.contains("No AgentMeter usage data yet"), "{text}");
            assert!(text.contains("agentmeter refresh"), "{text}");
        }
        let f = with_claude(10.0, 5.0);
        let mut s = server(&f);
        s.handle(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#);
        let r = call(&mut s, "usage.status", json!({}));
        assert!(r.get("structuredContent").is_none());
        assert!(payload(&r)["providers"].is_array());
    }

    #[test]
    fn serves_lines_until_the_input_ends() {
        let f = with_claude(78.0, 23.0);
        let mut s = server(&f);
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            "\n",
            "garbage\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "\n",
        );
        let mut out = Vec::new();
        s.serve(input.as_bytes(), &mut out);
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).expect("only JSON-RPC on stdout"))
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["id"], json!(1));
        assert_eq!(lines[1]["error"]["code"], json!(-32700));
        assert_eq!(lines[2]["result"]["tools"].as_array().unwrap().len(), 3);
    }
}
