//! Sources other than transcripts: Murmel notes (Taskwarrior export),
//! command queue outcomes (`murmel cmd trail --json`) and the Kumodesu
//! router log. All are read only. Each parser takes the text, so tests can
//! feed fixtures; `main` reads the files or runs the read-only commands.

use crate::transcript::Event;
use crate::util::iso;
use serde_json::Value;

fn ev(key: &str, ts: String, link: String, input: String, error: String, minutes: f64) -> Event {
    Event {
        key: key.to_string(),
        session: String::new(),
        ts,
        link,
        tool: String::new(),
        input,
        error,
        tokens: 0.0,
        minutes,
    }
}

/// `20261127T123456Z` to the ISO form used everywhere else.
pub fn tw_to_iso(s: &str) -> String {
    if s.len() >= 15 && s.as_bytes()[8] == b'T' {
        format!(
            "{}-{}-{}T{}:{}:{}Z",
            &s[0..4],
            &s[4..6],
            &s[6..8],
            &s[9..11],
            &s[11..13],
            &s[13..15]
        )
    } else {
        s.to_string()
    }
}

/// True when a handoff note names a real blocker (not "none").
pub fn has_blocker(note: &str) -> bool {
    match note.find("Blockers:") {
        Some(i) => {
            let rest = note[i + 9..].trim_start().to_lowercase();
            !(rest.is_empty()
                || rest.starts_with("none")
                || rest.starts_with("no ")
                || rest.starts_with("n/a")
                || rest.starts_with('-'))
        }
        None => false,
    }
}

/// Murmel notes from `task export` JSON. Classes:
/// `murmel_sent_back` (Tony sent a task back from review),
/// `murmel_blocker` (a handoff note names a blocker),
/// `murmel_db_locked` (a "database is locked" error was noted).
pub fn murmel_events(export: &str, cutoff_iso: &str) -> Vec<Event> {
    let tasks: Vec<Value> = serde_json::from_str(export).unwrap_or_default();
    let mut out = Vec::new();
    for t in &tasks {
        let uuid = t.get("uuid").and_then(Value::as_str).unwrap_or("");
        let short = uuid.get(..8).unwrap_or(uuid);
        for a in t
            .get("annotations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let entry = tw_to_iso(a.get("entry").and_then(Value::as_str).unwrap_or(""));
            if entry.as_str() < cutoff_iso {
                continue;
            }
            let d = a.get("description").and_then(Value::as_str).unwrap_or("");
            let key = if d.contains("sent back by the user:") {
                "murmel_sent_back"
            } else if d.contains("database is locked") {
                "murmel_db_locked"
            } else if has_blocker(d) {
                "murmel_blocker"
            } else {
                continue;
            };
            out.push(ev(
                key,
                entry,
                format!("murmel:{short}"),
                String::new(),
                d.to_string(),
                0.0,
            ));
        }
    }
    out
}

/// Command queue items from `murmel cmd trail --json`. Classes:
/// `cmd_failed` (Tony ran it and it exited non-zero), `cmd_rejected`,
/// `cmd_replied` (Tony wrote a reply instead), `cmd_withdrawn`.
/// Minutes: how long the item waited for Tony (at most one day).
pub fn cmd_events(trail: &str, cutoff_epoch: i64) -> Vec<Event> {
    let items: Vec<Value> = serde_json::from_str(trail).unwrap_or_default();
    let mut out = Vec::new();
    for it in &items {
        let created = it.get("created").and_then(Value::as_i64).unwrap_or(0);
        if created < cutoff_epoch {
            continue;
        }
        let status = it.get("status").and_then(Value::as_str).unwrap_or("");
        let exit = it.pointer("/outcome/exit").and_then(Value::as_i64);
        let decided = it
            .pointer("/decision/at")
            .and_then(Value::as_i64)
            .or_else(|| it.pointer("/outcome/at").and_then(Value::as_i64));
        let reason = it
            .pointer("/decision/reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        let (key, error) = match (status, exit) {
            ("done", Some(code)) if code != 0 => ("cmd_failed", format!("exit {code}")),
            ("rejected", _) => ("cmd_rejected", format!("rejected: {reason}")),
            ("replied", _) => ("cmd_replied", format!("reply: {reason}")),
            ("withdrawn", _) => ("cmd_withdrawn", "withdrawn by the agent".to_string()),
            _ => continue,
        };
        let minutes = decided
            .filter(|d| *d >= created)
            .map(|d| ((d - created) as f64 / 60.0).min(1440.0))
            .unwrap_or(0.0);
        let id = it.get("id").and_then(Value::as_str).unwrap_or("?");
        let cmd = it
            .get("cmd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        out.push(ev(
            key,
            iso(created),
            format!("cmd:{id}"),
            cmd,
            error,
            minutes,
        ));
    }
    out
}

/// Kumodesu router log (JSON lines). Classes: `router_deadline` (the hook
/// gave up at its time limit; the limit is its cost) and
/// `router_log_bad_line` (a line that is not JSON, after a line in the window).
pub fn router_events(log: &str, cutoff_epoch: i64) -> Vec<Event> {
    let mut out = Vec::new();
    let mut last_ts: Option<i64> = None;
    for (i, line) in log.lines().enumerate() {
        let link = format!("router:{}", i + 1);
        match serde_json::from_str::<Value>(line) {
            Ok(v) => {
                let ts = v.get("ts").and_then(Value::as_f64).map(|t| t as i64);
                if ts.is_some() {
                    last_ts = ts;
                }
                if v.get("event").and_then(Value::as_str) == Some("deadline") {
                    if let Some(t) = ts.filter(|t| *t >= cutoff_epoch) {
                        let ms = v.get("ms").and_then(Value::as_f64).unwrap_or(0.0);
                        out.push(ev(
                            "router_deadline",
                            iso(t),
                            link,
                            String::new(),
                            format!("deadline after {ms:.0} ms"),
                            ms / 60_000.0,
                        ));
                    }
                }
            }
            Err(_) => {
                if line.trim().is_empty() {
                    continue;
                }
                if let Some(t) = last_ts.filter(|t| *t >= cutoff_epoch) {
                    let head: String = line.chars().take(80).collect();
                    out.push(ev(
                        "router_log_bad_line",
                        iso(t),
                        link,
                        String::new(),
                        head,
                        0.0,
                    ));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn blockers() {
        assert!(has_blocker(
            "Done: x. Next: y. Blockers: only Tony can see the app."
        ));
        for s in [
            "Blockers: none",
            "Blockers: None.",
            "Blockers: no blocker",
            "Blockers: n/a",
            "Blockers: -",
            "Blockers:",
            "no field",
        ] {
            assert!(!has_blocker(s), "{s}");
        }
    }

    #[test]
    fn murmel() {
        let export = json!([
            {"uuid":"759622b0-23cd","annotations":[
                {"entry":"20261203T100000Z","description":"T (session a): sent back by the user: tests missing"},
                {"entry":"20261203T100001Z","description":"T: Error: database is locked"},
                {"entry":"20261203T100002Z","description":"T: Done: a. Next: b. Blockers: Tony must log in"},
                {"entry":"20261203T100003Z","description":"T: Done: a. Next: b. Blockers: none"},
                {"entry":"20261101T100000Z","description":"sent back by the user: old"}]},
            {"uuid":"x"}
        ]).to_string();
        let ev = murmel_events(&export, "2026-12-01T00:00:00Z");
        let keys: Vec<_> = ev.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(
            keys,
            ["murmel_sent_back", "murmel_db_locked", "murmel_blocker"]
        );
        assert_eq!(ev[0].link, "murmel:759622b0");
        assert_eq!(ev[0].ts, "2026-12-03T10:00:00Z");
        assert!(murmel_events("not json", "").is_empty());
    }

    #[test]
    fn tw_dates() {
        assert_eq!(tw_to_iso("20261203T100203Z"), "2026-12-03T10:02:03Z");
        assert_eq!(tw_to_iso("short"), "short");
        assert_eq!(tw_to_iso("2026120310020300"), "2026120310020300");
    }

    #[test]
    fn cmd_queue() {
        let trail = json!([
            {"id":"owt1l4wh","created":1000,"status":"done","outcome":{"at":1100,"exit":0},"decision":{"at":1060}},
            {"id":"unoa0670","created":1000,"status":"done","outcome":{"at":1100,"exit":1},"decision":{"at":1060},"cmd":"make x"},
            {"id":"4r4gre8v","created":1000,"status":"done","outcome":{"at":1300,"exit":128}},
            {"id":"r1","created":1000,"status":"rejected","decision":{"at":200000,"reason":"no"}},
            {"id":"p1","created":1000,"status":"replied","decision":{"at":1000,"reason":"do y"}},
            {"id":"w1","created":1000,"status":"withdrawn"},
            {"id":"old","created":10,"status":"rejected"},
            {"id":"pend","created":1000,"status":"pending"},
            {"id":"back","created":1000,"status":"rejected","decision":{"at":5}}
        ]).to_string();
        let ev = cmd_events(&trail, 500);
        let got: Vec<_> = ev
            .iter()
            .map(|e| (e.link.as_str(), e.key.as_str(), e.minutes))
            .collect();
        assert_eq!(
            got,
            [
                ("cmd:unoa0670", "cmd_failed", 1.0),
                ("cmd:4r4gre8v", "cmd_failed", 5.0),
                ("cmd:r1", "cmd_rejected", 1440.0),
                ("cmd:p1", "cmd_replied", 0.0),
                ("cmd:w1", "cmd_withdrawn", 0.0),
                ("cmd:back", "cmd_rejected", 0.0),
            ]
        );
        assert_eq!(ev[0].error, "exit 1");
        assert_eq!(ev[0].input, "make x");
        assert_eq!(ev[1].error, "exit 128");
        assert_eq!(ev[2].error, "rejected: no");
        assert!(cmd_events("[", 0).is_empty());
    }

    #[test]
    fn router() {
        let log = [
            r#"{"event":"deadline","limit_ms":3000,"ms":3004.5,"ts":1000}"#,
            r#"{"event":"prompt","ts":2000}"#,
            r#"{{"event":"deadline","ts":2001}"#,
            "",
            r#"{"event":"deadline","ms":3000.0,"ts":3000}"#,
            r#"{"event":"deadline","ms":3000.0}"#,
        ]
        .join("\n");
        let ev = router_events(&log, 1500);
        let got: Vec<_> = ev
            .iter()
            .map(|e| (e.key.as_str(), e.link.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("router_log_bad_line", "router:3"),
                ("router_deadline", "router:5")
            ]
        );
        assert_eq!(ev[1].minutes, 0.05);
        assert_eq!(ev[1].ts, iso(3000));
        assert_eq!(ev[0].ts, iso(2000));
        // a bad line before any line in the window is not counted
        assert!(router_events("{{bad\n{\"ts\":1}", 1500).is_empty());
        assert_eq!(router_events(&log, 0).len(), 3);
    }
}
