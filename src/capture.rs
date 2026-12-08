//! Capture: find transcripts, scan them, add the other sources, group the
//! events into issues and build the ledger records. Read only: this module
//! opens source files for reading and never writes to them.

use crate::classify::lane_of;
use crate::redact::{redact_head_tail, redact_trunc};
use crate::transcript::{scan_file, Event};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Evidence items kept per issue (the newest ones).
pub const EVIDENCE_PER_ISSUE: usize = 5;
/// A class goes on to the proposal stage at this count ...
pub const PROMOTE_COUNT: u64 = 3;
/// ... or when it costs more than this many minutes.
pub const PROMOTE_MINUTES: f64 = 30.0;

/// All `*.jsonl` files under `root` (sub-agent transcripts too) changed
/// after `since`. Folders of claude-mem observer sessions are skipped unless
/// `observers` is true: they are note-taking runs, not harness work.
pub fn find_transcripts(root: &Path, since: SystemTime, observers: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for e in rd.flatten() {
            let p = e.path();
            let ft = match e.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if ft.is_dir() {
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if !observers && name.contains("observer-sessions") {
                    continue;
                }
                stack.push(p);
            } else if ft.is_file() && p.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                let fresh = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .map(|t| t >= since)
                    .unwrap_or(false);
                if fresh {
                    out.push(p);
                }
            }
        }
    }
    out.sort();
    out
}

/// The session of a transcript: the file name, or for a sub-agent
/// transcript (`<session>/subagents/agent-*.jsonl`) the session folder.
pub fn session_of_path(p: &Path) -> String {
    let parent = p.parent();
    if parent.and_then(|d| d.file_name()).and_then(|s| s.to_str()) == Some("subagents") {
        if let Some(s) = parent
            .and_then(|d| d.parent())
            .and_then(|d| d.file_name())
            .and_then(|s| s.to_str())
        {
            return s.to_string();
        }
    }
    p.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string()
}

/// Distinct sessions of the scanned transcripts: the base of the watch
/// metric (the share of sessions that hit a class).
pub fn count_sessions(files: &[PathBuf]) -> usize {
    files
        .iter()
        .map(|f| session_of_path(f))
        .collect::<BTreeSet<_>>()
        .len()
}

pub fn since_time(days: f64, now: SystemTime) -> SystemTime {
    now.checked_sub(Duration::from_secs_f64(days * 86_400.0))
        .filter(|t| *t >= SystemTime::UNIX_EPOCH)
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Time of the last `run` record in a ledger (epoch seconds).
pub fn last_run_epoch(recs: &[Value]) -> Option<i64> {
    recs.iter()
        .rev()
        .find(|r| r["kind"] == "run")
        .and_then(|r| r["run"].as_str())
        .and_then(crate::util::parse_iso)
}

/// Start of the capture window: `days` back from `now`, or the last run
/// when that is later. A last run in the future is ignored.
pub fn window_start(now: i64, days: f64, last: Option<i64>) -> i64 {
    let by_days = now - (days * 86_400.0) as i64;
    match last {
        Some(l) if l > by_days && l <= now => l,
        _ => by_days,
    }
}

/// Scan all files. A file that cannot be read is counted, not fatal.
pub fn scan_all(files: &[PathBuf], cutoff_iso: &str) -> (Vec<Event>, usize) {
    let mut all = Vec::new();
    let mut unreadable = 0;
    for f in files {
        match scan_file(f, cutoff_iso) {
            Ok(mut ev) => all.append(&mut ev),
            Err(_) => unreadable += 1,
        }
    }
    (all, unreadable)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Issue {
    pub class: String,
    pub count: u64,
    pub tokens: f64,
    pub minutes: f64,
    pub sessions: usize,
    pub first_ts: String,
    pub last_ts: String,
    pub evidence: Vec<Event>,
}

impl Issue {
    pub fn promote(&self) -> bool {
        self.count >= PROMOTE_COUNT || self.minutes > PROMOTE_MINUTES
    }
}

/// Group events by class. Sorted by count, then tokens, both high first.
pub fn group(events: Vec<Event>) -> Vec<Issue> {
    let mut by: BTreeMap<String, Vec<Event>> = BTreeMap::new();
    for e in events {
        by.entry(e.key.clone()).or_default().push(e);
    }
    let mut issues: Vec<Issue> = by
        .into_iter()
        .map(|(class, mut ev)| {
            ev.sort_by(|a, b| b.ts.cmp(&a.ts));
            let sessions: BTreeSet<&str> = ev
                .iter()
                .map(|e| e.session.as_str())
                .filter(|s| !s.is_empty())
                .collect();
            Issue {
                count: ev.len() as u64,
                tokens: ev.iter().map(|e| e.tokens).sum(),
                minutes: ev.iter().map(|e| e.minutes).sum(),
                sessions: sessions.len(),
                first_ts: ev.last().map(|e| e.ts.clone()).unwrap_or_default(),
                last_ts: ev.first().map(|e| e.ts.clone()).unwrap_or_default(),
                evidence: ev.into_iter().take(EVIDENCE_PER_ISSUE).collect(),
                class,
            }
        })
        .collect();
    issues.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then(
                b.tokens
                    .partial_cmp(&a.tokens)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then(a.class.cmp(&b.class))
    });
    issues
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// The ledger record of one issue. Every free text passes `redact_trunc`.
pub fn issue_record(run: &str, window_days: f64, i: &Issue) -> Value {
    let evidence: Vec<Value> = i
        .evidence
        .iter()
        .map(|e| {
            json!({
                "link": redact_trunc(&e.link, 300),
                "session": e.session,
                "ts": e.ts,
                "tool": e.tool,
                "input": redact_trunc(&e.input, 400),
                "error": redact_head_tail(&e.error, 600),
            })
        })
        .collect();
    json!({
        "kind": "issue",
        "run": run,
        "class": redact_trunc(&i.class, 120),
        "lane": lane_of(&i.class).as_str(),
        "count": i.count,
        "tokens": i.tokens.round(),
        "minutes": round1(i.minutes),
        "sessions": i.sessions,
        "first_ts": i.first_ts,
        "last_ts": i.last_ts,
        "window_days": window_days,
        "promote": i.promote(),
        "evidence": evidence,
    })
}

/// Records for one capture run: a `run` record, then one record per issue.
pub fn run_records(run: &str, window_days: f64, sources: Value, issues: &[Issue]) -> Vec<Value> {
    let events: u64 = issues.iter().map(|i| i.count).sum();
    let mut recs = vec![json!({
        "kind": "run",
        "run": run,
        "window_days": window_days,
        "sources": sources,
        "issues": issues.len(),
        "events": events,
        "promoted": issues.iter().filter(|i| i.promote()).count(),
    })];
    recs.extend(issues.iter().map(|i| issue_record(run, window_days, i)));
    recs
}

/// A short text table of the top issues.
pub fn table(issues: &[Issue], top: usize) -> String {
    let mut s = format!(
        "{:<46} {:>13} {:>6} {:>10} {:>8}\n",
        "class", "lane", "count", "tokens", "minutes"
    );
    for i in issues.iter().take(top) {
        let class: String = i.class.chars().take(46).collect();
        s.push_str(&format!(
            "{:<46} {:>13} {:>6} {:>10.0} {:>8.1}\n",
            class,
            lane_of(&i.class).as_str(),
            i.count,
            i.tokens,
            i.minutes
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn e(key: &str, ts: &str, session: &str, tokens: f64, minutes: f64) -> Event {
        Event {
            key: key.into(),
            session: session.into(),
            ts: ts.into(),
            link: format!("/p/{session}.jsonl:1"),
            tool: "Bash".into(),
            input: "export GH_TOKEN=abc123secret && rg x".into(),
            error: "password=hunter22 failed".into(),
            tokens,
            minutes,
        }
    }

    #[test]
    fn grouping_counts_and_order() {
        let ev = vec![
            e("a", "2026-12-01T01:00:00Z", "s1", 10.0, 1.0),
            e("b", "2026-12-01T02:00:00Z", "s1", 5.0, 40.0),
            e("a", "2026-12-02T01:00:00Z", "s2", 20.0, 2.0),
            e("a", "2026-12-03T01:00:00Z", "", 0.0, 0.0),
            e("c", "2026-12-01T02:00:00Z", "s3", 1.0, 0.0),
            e("d", "2026-12-01T02:00:00Z", "s3", 9.0, 0.0),
        ];
        let is = group(ev);
        let names: Vec<_> = is.iter().map(|i| i.class.as_str()).collect();
        assert_eq!(names, ["a", "d", "b", "c"]);
        let a = &is[0];
        assert_eq!(a.count, 3);
        assert_eq!(a.tokens, 30.0);
        assert_eq!(a.minutes, 3.0);
        assert_eq!(a.sessions, 2);
        assert_eq!(a.first_ts, "2026-12-01T01:00:00Z");
        assert_eq!(a.last_ts, "2026-12-03T01:00:00Z");
        assert_eq!(a.evidence[0].ts, "2026-12-03T01:00:00Z");
        assert!(a.promote());
        assert!(is[2].promote(), "b costs 40 minutes");
        assert!(!is[3].promote());
    }

    #[test]
    fn promote_edges() {
        let mut i = group(vec![e("x", "t", "s", 0.0, 30.0)]).remove(0);
        assert!(!i.promote(), "30 minutes is not more than 30");
        i.minutes = 30.1;
        assert!(i.promote());
        i.minutes = 0.0;
        i.count = 2;
        assert!(!i.promote());
        i.count = 3;
        assert!(i.promote());
    }

    #[test]
    fn evidence_is_capped() {
        let ev: Vec<Event> = (0..9)
            .map(|n| e("a", &format!("2026-12-0{n}"), "s", 0.0, 0.0))
            .collect();
        let is = group(ev);
        assert_eq!(is[0].evidence.len(), EVIDENCE_PER_ISSUE);
        assert_eq!(is[0].count, 9);
    }

    #[test]
    fn records_are_redacted_and_complete() {
        let is = group(vec![
            e(
                "command_not_found: rsync",
                "2026-12-01T01:00:00Z",
                "s1",
                10.44,
                1.26,
            ),
            e(
                "command_not_found: rsync",
                "2026-12-01T02:00:00Z",
                "s1",
                0.0,
                0.0,
            ),
        ]);
        let recs = run_records("R1", 7.0, json!({"transcripts": 2}), &is);
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0]["kind"], "run");
        assert_eq!(recs[0]["events"], 2);
        assert_eq!(recs[0]["issues"], 1);
        assert_eq!(recs[0]["promoted"], 0);
        assert_eq!(recs[0]["sources"]["transcripts"], 2);
        let r = &recs[1];
        assert_eq!(r["kind"], "issue");
        assert_eq!(r["run"], "R1");
        assert_eq!(r["lane"], "deterministic");
        assert_eq!(r["tokens"], 10.0);
        assert_eq!(r["minutes"], 1.3);
        assert_eq!(r["promote"], false);
        assert_eq!(r["window_days"], 7.0);
        let text = r.to_string();
        assert!(!text.contains("abc123secret"), "{text}");
        assert!(!text.contains("hunter22"), "{text}");
        assert!(text.contains("[REDACTED]"));
        assert_eq!(r["evidence"][0]["link"], "/p/s1.jsonl:1");
    }

    #[test]
    fn find_files_filters() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        fs::create_dir_all(p.join("proj/sess/subagents")).unwrap();
        fs::create_dir_all(p.join("-home-tony--claude-mem-observer-sessions--1")).unwrap();
        for f in [
            "proj/a.jsonl",
            "proj/sess/subagents/b.jsonl",
            "proj/c.txt",
            "-home-tony--claude-mem-observer-sessions--1/o.jsonl",
        ] {
            fs::File::create(p.join(f))
                .unwrap()
                .write_all(b"{}\n")
                .unwrap();
        }
        let now = SystemTime::now();
        let got = find_transcripts(p, since_time(1.0, now), false);
        let names: Vec<_> = got
            .iter()
            .map(|x| x.strip_prefix(p).unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["proj/a.jsonl", "proj/sess/subagents/b.jsonl"]);
        assert_eq!(find_transcripts(p, since_time(1.0, now), true).len(), 3);
        // files older than the window are skipped
        let future = now + Duration::from_secs(3600);
        assert!(find_transcripts(p, future, true).is_empty());
        assert!(find_transcripts(&p.join("missing"), since_time(1.0, now), true).is_empty());
    }

    #[test]
    fn since_and_scan_all() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(86_400 * 10);
        assert_eq!(
            since_time(1.0, now),
            SystemTime::UNIX_EPOCH + Duration::from_secs(86_400 * 9)
        );
        assert_eq!(since_time(100.0, now), SystemTime::UNIX_EPOCH);
        let (ev, bad) = scan_all(&[PathBuf::from("/nonexistent.jsonl")], "");
        assert!(ev.is_empty());
        assert_eq!(bad, 1);
    }

    #[test]
    fn window() {
        assert_eq!(window_start(1000, 0.01, None), 1000 - 864);
        assert_eq!(window_start(1000, 0.01, Some(500)), 500);
        assert_eq!(window_start(1000, 0.01, Some(100)), 136);
        assert_eq!(window_start(1000, 0.01, Some(136)), 136);
        assert_eq!(window_start(1000, 0.01, Some(1000)), 1000);
        assert_eq!(window_start(1000, 0.01, Some(2000)), 136);
        let recs = vec![
            json!({"kind":"run","run":"2026-12-01T00:00:00Z"}),
            json!({"kind":"run","run":"2026-12-02T00:00:00Z"}),
            json!({"kind":"issue","run":"2026-12-09T00:00:00Z"}),
        ];
        assert_eq!(
            last_run_epoch(&recs),
            crate::util::parse_iso("2026-12-02T00:00:00Z")
        );
        assert_eq!(last_run_epoch(&[]), None);
    }

    #[test]
    fn table_lists_top() {
        let is = group(vec![
            e("a", "t", "s", 1234.0, 2.5),
            e("b", "t", "s", 0.0, 0.0),
            e("a", "t", "s", 0.0, 0.0),
        ]);
        let t = table(&is, 1);
        assert_eq!(t.lines().count(), 2);
        assert!(t.lines().nth(1).unwrap().starts_with("a "));
        assert!(t.contains("1234"));
        assert!(t.contains("2.5"));
        assert!(t.contains("behavioral"));
    }

    #[test]
    fn sessions_of_paths_count_sub_agents_with_their_session() {
        let p = |s: &str| PathBuf::from(s);
        assert_eq!(session_of_path(&p("/x/-home/abc-1.jsonl")), "abc-1");
        assert_eq!(
            session_of_path(&p("/x/-home/abc-1/subagents/agent-9.jsonl")),
            "abc-1"
        );
        // a folder named subagents at the top has no session folder above it
        assert_eq!(session_of_path(&p("subagents/agent-9.jsonl")), "agent-9");
        assert_eq!(session_of_path(&p("/x/other/agent-9.jsonl")), "agent-9");
        let files = vec![
            p("/x/-home/abc-1.jsonl"),
            p("/x/-home/abc-1/subagents/agent-9.jsonl"),
            p("/x/-home/abc-1/subagents/agent-8.jsonl"),
            p("/x/-home/def-2.jsonl"),
        ];
        assert_eq!(count_sessions(&files), 2);
        assert_eq!(count_sessions(&[]), 0);
    }
}
