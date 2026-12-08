//! Read one Claude Code transcript (JSON lines) and find failure events.
//!
//! Signals: tool errors (`tool_result` with `is_error`), a retry of the same
//! call after it failed, API error messages (usage limits and others) and
//! compaction boundaries.
//!
//! Cost model (written down so that the numbers can be checked):
//! - tokens of a turn = input + cache creation + output + cache read / 10
//!   (cache reads are billed at a tenth). A streamed message repeats its
//!   usage on each record; it counts once per message id.
//! - A tool error costs the tokens of the next assistant turn (the turn that
//!   reacts to the error), shared out over the errors of that result message.
//!   Its minutes are the time from the call to that reacting turn, at most
//!   10 minutes (longer gaps are idle time, not work).
//! - A retry costs the tokens of the turn that repeats the call, unless that
//!   turn already pays for the error it reacts to (no token counts twice).
//! - A usage limit or API error costs the minutes until the next record, at
//!   most 300 minutes, and no tokens.
//! - A compaction costs its `preTokens` and its `durationMs`.

use crate::classify::classify_call;
use crate::util::parse_iso;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

pub const MAX_ERROR_MINUTES: f64 = 10.0;
pub const MAX_STOP_MINUTES: f64 = 300.0;

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub key: String,
    pub session: String,
    pub ts: String,
    /// `path:line` of the record that shows the failure.
    pub link: String,
    pub tool: String,
    /// The failed call input (raw; redacted later, before any write).
    pub input: String,
    /// The error text (raw; redacted later).
    pub error: String,
    pub tokens: f64,
    pub minutes: f64,
}

pub fn turn_tokens(usage: &Value) -> f64 {
    let g = |k: &str| usage.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    g("input_tokens")
        + g("cache_creation_input_tokens")
        + g("output_tokens")
        + g("cache_read_input_tokens") / 10.0
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Short text of a call input: the command for Bash, else the JSON.
pub fn input_text(name: &str, input: &Value) -> String {
    if name == "Bash" {
        if let Some(c) = input.get("command").and_then(Value::as_str) {
            return c.to_string();
        }
    }
    input.to_string()
}

fn minutes_between(a: &str, b: &str, cap: f64) -> f64 {
    match (parse_iso(a), parse_iso(b)) {
        (Some(x), Some(y)) if y >= x => (((y - x) as f64) / 60.0).min(cap),
        _ => 0.0,
    }
}

/// True when the line can hold a signal. Most lines (request blobs,
/// attachments, snapshots) are skipped without a JSON parse.
pub fn worth_parsing(line: &str) -> bool {
    line.contains("\"type\":\"assistant\"")
        || line.contains("\"is_error\":true")
        || line.contains("compact_boundary")
}

struct Call {
    name: String,
    input: String,
    sig: String,
    ts: String,
}

struct Pending {
    idx: usize,
    call_ts: String,
}

/// Parse one transcript. `cutoff` is an ISO time; earlier events are dropped.
pub fn scan_file(path: &Path, cutoff: &str) -> std::io::Result<Vec<Event>> {
    let f = File::open(path)?;
    let reader = BufReader::with_capacity(1 << 16, f);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let shown = path.display().to_string();
    let mut events: Vec<Event> = Vec::new();
    let mut calls: HashMap<String, Call> = HashMap::new();
    let mut seen_msgs: HashSet<String> = HashSet::new();
    let mut pending: Vec<Pending> = Vec::new();
    let mut gap_open: Option<usize> = None;
    // Signature of each call that failed and was not yet retried.
    let mut failed: HashMap<String, usize> = HashMap::new();

    for (i, line) in reader.lines().enumerate() {
        let line = match line {
            Ok(l) => l,
            Err(_) => continue, // not UTF-8: skip the line, keep reading
        };
        if !worth_parsing(&line) {
            continue;
        }
        let v: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let ts = v
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let session = v
            .get("sessionId")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| stem.clone());
        let link = format!("{shown}:{}", i + 1);
        let typ = v.get("type").and_then(Value::as_str).unwrap_or("");

        if !ts.is_empty() {
            if let Some(g) = gap_open.take() {
                events[g].minutes = minutes_between(&events[g].ts, &ts, MAX_STOP_MINUTES);
            }
        }

        match typ {
            "assistant" => {
                let msg = v.get("message").cloned().unwrap_or(Value::Null);
                if v.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true) {
                    let err = v.get("error").and_then(Value::as_str).unwrap_or("unknown");
                    let text = result_text(msg.get("content").unwrap_or(&Value::Null));
                    let key = if err == "rate_limit"
                        || text.contains("hit your")
                        || text.contains("usage limit")
                    {
                        "usage_limit".to_string()
                    } else {
                        format!("api_error: {err}")
                    };
                    events.push(Event {
                        key,
                        session,
                        ts: ts.clone(),
                        link,
                        tool: String::new(),
                        input: String::new(),
                        error: text,
                        tokens: 0.0,
                        minutes: 0.0,
                    });
                    gap_open = Some(events.len() - 1);
                    continue;
                }
                let id = msg
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let first_record = id.is_empty() || seen_msgs.insert(id);
                let tokens = if first_record {
                    msg.get("usage").map(turn_tokens).unwrap_or(0.0)
                } else {
                    0.0
                };
                let shared = first_record && !pending.is_empty();
                if shared {
                    let share = tokens / pending.len() as f64;
                    for p in pending.drain(..) {
                        events[p.idx].tokens = share;
                        events[p.idx].minutes = minutes_between(&p.call_ts, &ts, MAX_ERROR_MINUTES);
                    }
                }
                let blocks = msg
                    .get("content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                // A turn whose tokens already pay for the errors it reacts to is not
                // counted again for a retry, so that no token counts twice.
                let mut retry_tokens = if shared { 0.0 } else { tokens };
                for b in blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                {
                    let name = b
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let input = b.get("input").cloned().unwrap_or(Value::Null);
                    let sig = format!("{name}\u{1f}{input}");
                    let cid = b
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if let Some(n) = failed.get_mut(&sig) {
                        *n -= 1;
                        if *n == 0 {
                            failed.remove(&sig);
                        }
                        events.push(Event {
                            key: "retry_same_call".into(),
                            session: session.clone(),
                            ts: ts.clone(),
                            link: link.clone(),
                            tool: name.clone(),
                            input: input_text(&name, &input),
                            error: String::new(),
                            tokens: retry_tokens,
                            minutes: 0.0,
                        });
                        retry_tokens = 0.0;
                    }
                    calls.insert(
                        cid,
                        Call {
                            input: input_text(&name, &input),
                            name,
                            sig,
                            ts: ts.clone(),
                        },
                    );
                }
            }
            "user" => {
                let content = v
                    .pointer("/message/content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for b in content {
                    if b.get("type").and_then(Value::as_str) != Some("tool_result")
                        || b.get("is_error").and_then(Value::as_bool) != Some(true)
                    {
                        continue;
                    }
                    let text = result_text(b.get("content").unwrap_or(&Value::Null));
                    let cid = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                    let (tool, input, call_ts) = match calls.get(cid) {
                        Some(c) => {
                            *failed.entry(c.sig.clone()).or_insert(0) += 1;
                            (c.name.clone(), c.input.clone(), c.ts.clone())
                        }
                        None => (String::new(), String::new(), ts.clone()),
                    };
                    events.push(Event {
                        key: classify_call(&text, &tool, &input).key,
                        session: session.clone(),
                        ts: ts.clone(),
                        link: link.clone(),
                        tool,
                        input,
                        error: text,
                        tokens: 0.0,
                        minutes: 0.0,
                    });
                    pending.push(Pending {
                        idx: events.len() - 1,
                        call_ts,
                    });
                }
            }
            "system" if v.get("subtype").and_then(Value::as_str) == Some("compact_boundary") => {
                let meta = v.get("compactMetadata").cloned().unwrap_or(Value::Null);
                let trigger = meta
                    .get("trigger")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let pre = meta.get("preTokens").and_then(Value::as_f64).unwrap_or(0.0);
                let ms = meta
                    .get("durationMs")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                events.push(Event {
                    key: format!("compaction_{trigger}"),
                    session,
                    ts,
                    link,
                    tool: String::new(),
                    input: String::new(),
                    error: format!("compacted from {pre} tokens"),
                    tokens: pre,
                    minutes: ms / 60_000.0,
                });
            }
            _ => {}
        }
    }
    events.retain(|e| e.ts.as_str() >= cutoff);
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn asst(id: &str, ts: &str, usage: Value, tools: Vec<Value>) -> String {
        json!({"type":"assistant","timestamp":ts,"sessionId":"S1",
               "message":{"id":id,"usage":usage,"content":tools}})
        .to_string()
    }
    fn tool(id: &str, name: &str, input: Value) -> Value {
        json!({"type":"tool_use","id":id,"name":name,"input":input})
    }
    fn result(ts: &str, id: &str, err: bool, text: &str) -> String {
        json!({"type":"user","timestamp":ts,"sessionId":"S1",
               "message":{"content":[{"type":"tool_result","tool_use_id":id,"is_error":err,"content":text}]}})
        .to_string()
    }
    fn u(i: f64, cc: f64, o: f64, cr: f64) -> Value {
        json!({"input_tokens":i,"cache_creation_input_tokens":cc,"output_tokens":o,"cache_read_input_tokens":cr})
    }
    fn file(lines: &[String]) -> tempfile::NamedTempFile {
        let mut f = tempfile::Builder::new()
            .suffix(".jsonl")
            .tempfile()
            .unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        f
    }

    #[test]
    fn tokens_formula() {
        assert_eq!(turn_tokens(&u(1.0, 2.0, 3.0, 40.0)), 10.0);
        assert_eq!(turn_tokens(&json!({})), 0.0);
    }

    #[test]
    fn tool_error_cost_and_retry() {
        let cmd = json!({"command":"rg foo"});
        let f = file(&[
            asst(
                "m1",
                "2026-12-01T10:00:00Z",
                u(1.0, 0.0, 9.0, 0.0),
                vec![tool("t1", "Bash", cmd.clone())],
            ),
            asst("m1", "2026-12-01T10:00:00Z", u(1.0, 0.0, 9.0, 0.0), vec![]),
            result(
                "2026-12-01T10:00:30Z",
                "t1",
                true,
                "Exit code 127 bash: rg: command not found",
            ),
            asst(
                "m2",
                "2026-12-01T10:03:00Z",
                u(100.0, 0.0, 20.0, 1000.0),
                vec![tool("t2", "Bash", cmd.clone())],
            ),
            result("2026-12-01T10:03:10Z", "t2", false, "ok"),
            asst(
                "m3",
                "2026-12-01T10:04:00Z",
                u(1.0, 0.0, 1.0, 0.0),
                vec![tool("t3", "Bash", cmd)],
            ),
        ]);
        let ev = scan_file(f.path(), "2026-01-01").unwrap();
        assert_eq!(ev.len(), 2, "{ev:?}");
        let e = &ev[0];
        assert_eq!(e.key, "command_not_found: rg");
        assert_eq!(e.tool, "Bash");
        assert_eq!(e.input, "rg foo");
        assert_eq!(e.session, "S1");
        assert_eq!(e.tokens, 220.0);
        assert_eq!(e.minutes, 3.0);
        assert!(e.link.ends_with(":3"));
        let r = &ev[1];
        assert_eq!(r.key, "retry_same_call");
        assert_eq!(r.tokens, 0.0);
        assert!(r.link.ends_with(":4"));
        // The third identical call followed a success: no second retry event.
    }

    #[test]
    fn late_retry_pays_its_own_turn() {
        let cmd = json!({"command":"make"});
        let f = file(&[
            asst(
                "m1",
                "2026-12-01T10:00:00Z",
                u(0.0, 0.0, 0.0, 0.0),
                vec![tool("t1", "Bash", cmd.clone())],
            ),
            result(
                "2026-12-01T10:00:01Z",
                "t1",
                true,
                "Exit code 2 make: *** No rule",
            ),
            asst(
                "m2",
                "2026-12-01T10:00:05Z",
                u(5.0, 0.0, 0.0, 0.0),
                vec![tool("t2", "Read", json!({}))],
            ),
            asst(
                "m3",
                "2026-12-01T10:00:09Z",
                u(7.0, 0.0, 0.0, 0.0),
                vec![tool("t3", "Bash", cmd.clone()), tool("t4", "Bash", cmd)],
            ),
        ]);
        let ev = scan_file(f.path(), "").unwrap();
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert_eq!(ev[0].tokens, 5.0);
        assert_eq!(ev[1].key, "retry_same_call");
        assert_eq!(ev[1].tokens, 7.0);
        assert_eq!(ev[1].input, "make");
    }

    #[test]
    fn error_minutes_are_capped_and_shared() {
        let f = file(&[
            asst("m1", "2026-12-01T10:00:00Z", u(0.0, 0.0, 0.0, 0.0),
                 vec![tool("a", "Read", json!({"file_path":"/x"})), tool("b", "Read", json!({"file_path":"/y"}))]),
            json!({"type":"user","timestamp":"2026-12-01T10:00:01Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"a","is_error":true,"content":[{"type":"text","text":"File does not exist."}]},
                {"type":"tool_result","tool_use_id":"b","is_error":true,"content":"File does not exist."}]}}).to_string(),
            asst("m2", "2026-12-01T11:00:00Z", u(50.0, 50.0, 0.0, 0.0), vec![]),
        ]);
        let ev = scan_file(f.path(), "").unwrap();
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0].key, "bad_path");
        assert_eq!(ev[0].tokens, 50.0);
        assert_eq!(ev[1].tokens, 50.0);
        assert_eq!(ev[0].minutes, MAX_ERROR_MINUTES);
        assert_eq!(ev[0].input, "{\"file_path\":\"/x\"}");
        // session falls back to the file name when the record has none
        assert_eq!(
            ev[0].session,
            f.path().file_stem().unwrap().to_str().unwrap()
        );
    }

    #[test]
    fn usage_limit_and_api_error_and_compaction() {
        let f = file(&[
            json!({"type":"assistant","timestamp":"2026-12-01T10:00:00Z","isApiErrorMessage":true,"error":"rate_limit",
                   "message":{"content":[{"type":"text","text":"You've hit your Fable limit"}]}}).to_string(),
            asst("m1", "2026-12-01T12:00:00Z", u(0.0, 0.0, 0.0, 0.0), vec![]),
            json!({"type":"assistant","timestamp":"2026-12-01T13:00:00Z","isApiErrorMessage":true,"error":"overloaded",
                   "message":{"content":[{"type":"text","text":"Overloaded"}]}}).to_string(),
            json!({"type":"system","subtype":"compact_boundary","timestamp":"2026-12-01T23:00:00Z",
                   "compactMetadata":{"trigger":"auto","preTokens":275000,"durationMs":120000}}).to_string(),
        ]);
        let ev = scan_file(f.path(), "").unwrap();
        assert_eq!(ev.len(), 3, "{ev:?}");
        assert_eq!(ev[0].key, "usage_limit");
        assert_eq!(ev[0].minutes, 120.0);
        assert_eq!(ev[1].key, "api_error: overloaded");
        assert_eq!(ev[1].minutes, MAX_STOP_MINUTES);
        assert_eq!(ev[2].key, "compaction_auto");
        assert_eq!(ev[2].tokens, 275000.0);
        assert_eq!(ev[2].minutes, 2.0);
    }

    #[test]
    fn usage_limit_by_text() {
        let f = file(&[json!({"type":"assistant","timestamp":"2026-12-01T10:00:00Z","isApiErrorMessage":true,"error":"other",
            "message":{"content":[{"type":"text","text":"Claude usage limit reached"}]}}).to_string()]);
        assert_eq!(scan_file(f.path(), "").unwrap()[0].key, "usage_limit");
    }

    #[test]
    fn cutoff_drops_old_events_and_bad_lines_are_skipped() {
        let f = file(&[
            "{not json \"is_error\":true".to_string(),
            asst(
                "m1",
                "2026-11-01T10:00:00Z",
                u(0.0, 0.0, 0.0, 0.0),
                vec![tool("t1", "Bash", json!({"command":"x"}))],
            ),
            result("2026-11-01T10:00:01Z", "t1", true, "Exit code 1 weird"),
            result("2026-12-02T10:00:01Z", "zz", true, "Exit code 1 weird"),
        ]);
        let ev = scan_file(f.path(), "2026-12-01").unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].tool, "");
        assert_eq!(ev[0].key, "exit_nonzero: 1");
    }

    #[test]
    fn filter_and_helpers() {
        assert!(worth_parsing("{\"type\":\"assistant\"}"));
        assert!(worth_parsing("{\"is_error\":true}"));
        assert!(worth_parsing("compact_boundary"));
        assert!(!worth_parsing("{\"type\":\"user\",\"is_error\":false}"));
        assert_eq!(input_text("Bash", &json!({"command":"ls"})), "ls");
        assert_eq!(input_text("Bash", &json!({"x":1})), "{\"x\":1}");
        assert_eq!(
            input_text("Read", &json!({"command":"ls"})),
            "{\"command\":\"ls\"}"
        );
        assert_eq!(result_text(&Value::Null), "");
        assert_eq!(result_text(&json!(5)), "5");
        assert_eq!(result_text(&json!([{"text":"a"},{"text":"b"}])), "a\nb");
        assert_eq!(
            minutes_between("2026-12-01T10:00:00Z", "2026-12-01T09:00:00Z", 10.0),
            0.0
        );
        assert_eq!(minutes_between("bad", "2026-12-01T09:00:00Z", 10.0), 0.0);
        assert_eq!(
            minutes_between("2026-12-01T10:00:00Z", "2026-12-01T10:01:30Z", 10.0),
            1.5
        );
    }

    #[test]
    fn missing_file_is_an_error() {
        assert!(scan_file(Path::new("/nonexistent/x.jsonl"), "").is_err());
    }
}
