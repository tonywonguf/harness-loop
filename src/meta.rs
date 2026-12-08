//! Stage 7 of epic 759622b0: the weekly meta check.
//!
//! The bench says that a shipped candidate cuts the failures of its
//! class. The meta check tests that claim on real work: it samples 10
//! finished Murmel tasks (5 finished before the switch of the last
//! shipped candidate, 5 after), finds which failure classes each task
//! hit (in the transcripts of its sessions, and in its own notes), and
//! compares the real share of tasks that hit the class with the share
//! that the bench gain predicts.
//!
//! The band is preregistered: the constants below are the rule, they are
//! logged with each report, and the loop cannot change its own code (the
//! path denylist refuses it). When the real share is outside the band,
//! the meta check opens a task that needs Tony's approval to refresh the
//! bench. The loop never refreshes the bench itself.
//!
//! Read only: this module has no write call and runs no program. It reads
//! a Murmel export, transcripts, the ledger records and the bench and
//! gate files (only to show that they did not change).

use crate::transcript::Event;
use crate::{pins, sources, util};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Finished tasks in one sample.
pub const SAMPLE: usize = 10;
/// Tasks on each side of the switch.
pub const PER_SIDE: usize = 5;
/// The fewest tasks on a side for a comparison.
pub const MIN_SIDE: usize = 3;
/// Tasks finished in this many days before the switch form the "before" pool.
pub const WINDOW_DAYS: i64 = 28;
/// Width of the band in standard errors.
pub const Z: f64 = 2.0;
/// The narrowest band: with 5 tasks a side, one task is 0.2.
pub const BAND_FLOOR: f64 = 0.25;

/// The preregistered rule, logged in each report.
pub fn rule() -> Value {
    json!({"sample": SAMPLE, "per_side": PER_SIDE, "min_side": MIN_SIDE,
           "window_days": WINDOW_DAYS, "z": Z, "band_floor": BAND_FLOOR})
}

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub uuid: String,
    pub entry: i64,
    pub finished: i64,
    /// First 8 characters of each session id that worked on the task.
    pub sessions: Vec<String>,
    pub raw: Value,
}

/// `20261127T004049Z` to epoch seconds.
pub fn tw_epoch(s: &str) -> Option<i64> {
    util::parse_iso(&sources::tw_to_iso(s))
}

fn is_hex8(s: &str) -> bool {
    s.len() == 8
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Session ids (first 8 characters) of a task: from agent fields
/// (`hive_agent_<session uuid>.<role>`) and from notes that name a
/// session (`(session 2c431783)`).
pub fn sessions_of(t: &Value) -> Vec<String> {
    let mut out = BTreeSet::new();
    if let Some(m) = t.as_object() {
        for k in m.keys() {
            if let Some(rest) = k.strip_prefix("hive_agent_") {
                if let Some(p) = rest.get(..8).filter(|p| is_hex8(p)) {
                    out.insert(p.to_string());
                }
            }
        }
    }
    for a in t["annotations"].as_array().into_iter().flatten() {
        let d = a["description"].as_str().unwrap_or("");
        for part in d.split("session ").skip(1) {
            if let Some(p) = part.get(..8).filter(|p| is_hex8(p)) {
                out.insert(p.to_string());
            }
        }
    }
    out.into_iter().collect()
}

/// When an agent finished the task: the review time (`hive_review`,
/// epoch seconds), or else the end time of a completed task.
pub fn finished_at(t: &Value) -> Option<i64> {
    if let Some(r) = t["hive_review"]
        .as_str()
        .and_then(|s| s.trim().parse::<i64>().ok())
    {
        return Some(r);
    }
    if t["status"] == "completed" {
        return t["end"].as_str().and_then(tw_epoch);
    }
    None
}

/// Finished tasks of a Taskwarrior export. Deleted tasks are left out.
pub fn finished_tasks(export: &str) -> Result<Vec<Task>, String> {
    let all: Vec<Value> =
        serde_json::from_str(export).map_err(|e| format!("murmel export: {e}"))?;
    Ok(all
        .into_iter()
        .filter(|t| t["status"] != "deleted")
        .filter_map(|t| {
            let finished = finished_at(&t)?;
            Some(Task {
                uuid: t["uuid"].as_str()?.to_string(),
                entry: t["entry"].as_str().and_then(tw_epoch).unwrap_or(finished),
                finished,
                sessions: sessions_of(&t),
                raw: t,
            })
        })
        .collect())
}

/// The sample order: sha256 of the salt and the task id. Nobody picks a task.
pub fn sample_key(salt: &str, uuid: &str) -> String {
    pins::sha_bytes(format!("{salt}\u{0}{uuid}").as_bytes())
}

/// The first `n` tasks in sample order.
pub fn pick<'a>(mut pool: Vec<&'a Task>, salt: &str, n: usize) -> Vec<&'a Task> {
    pool.sort_by_cached_key(|t| sample_key(salt, &t.uuid));
    pool.truncate(n);
    pool
}

/// The salt of a week: the same week gives the same sample.
pub fn week_salt(now: i64) -> String {
    format!("week-{}", now.div_euclid(7 * 86_400))
}

/// The last candidate that switched live, with its bench gain.
#[derive(Debug, Clone, PartialEq)]
pub struct Shipped {
    pub candidate: String,
    pub ship: String,
    pub class: String,
    pub switch_at: i64,
    /// The time of its rollback, if it was rolled back.
    pub end_at: Option<i64>,
    /// Held-out gain of the pass share (gate decision).
    pub gain: f64,
    /// Held-out pass share of the base arm.
    pub base_pass: f64,
    pub dry: bool,
}

fn at_of(r: &Value) -> Option<i64> {
    r["at"].as_str().and_then(util::parse_iso)
}

/// The last switched candidate. The error names why there is none:
/// `no_switch`, `no_promote` (no promote decision for it) or `no_class`
/// (no proposal record names its class).
pub fn last_shipped(recs: &[Value]) -> Result<Shipped, &'static str> {
    let mut cand_of: BTreeMap<&str, &str> = BTreeMap::new();
    let mut last: Option<(&str, i64)> = None;
    for r in recs {
        let ship = r["ship"].as_str().unwrap_or("");
        match r["kind"].as_str().unwrap_or("") {
            "ship_start" => {
                cand_of.insert(ship, r["candidate"].as_str().unwrap_or(""));
            }
            "ship_switch" => {
                if let Some(at) = at_of(r) {
                    last = Some((ship, at));
                }
            }
            _ => {}
        }
    }
    let (ship, switch_at) = last.ok_or("no_switch")?;
    let candidate = cand_of.get(ship).copied().unwrap_or("");
    let end_at = recs
        .iter()
        .filter(|r| r["kind"] == "rollback" && r["ship"] == ship)
        .find_map(at_of);
    let d = recs
        .iter()
        .rev()
        .find(|r| r["kind"] == "gate_decision" && r["candidate"] == candidate)
        .filter(|d| d["verdict"] == "promote")
        .ok_or("no_promote")?;
    let class = recs
        .iter()
        .rev()
        .find(|r| r["kind"] == "proposal" && r["candidate"] == candidate)
        .and_then(|r| r["class"].as_str())
        .filter(|c| !c.is_empty())
        .ok_or("no_class")?;
    Ok(Shipped {
        candidate: candidate.to_string(),
        ship: ship.to_string(),
        class: class.to_string(),
        switch_at,
        end_at,
        gain: d["heldout"]["gain"].as_f64().unwrap_or(0.0),
        base_pass: d["heldout"]["base_pass1"].as_f64().unwrap_or(0.0),
        dry: d["dry"] != false,
    })
}

/// The sample: with a shipped candidate, up to `PER_SIDE` tasks finished
/// in the `WINDOW_DAYS` before its switch and up to `PER_SIDE` finished
/// after it (and before its rollback); with none, `SAMPLE` tasks.
pub fn sample<'a>(
    tasks: &'a [Task],
    salt: &str,
    shipped: Option<&Shipped>,
) -> (Vec<&'a Task>, Vec<&'a Task>) {
    match shipped {
        None => (pick(tasks.iter().collect(), salt, SAMPLE), Vec::new()),
        Some(s) => {
            let from = s.switch_at - WINDOW_DAYS * 86_400;
            let before = tasks
                .iter()
                .filter(|t| t.finished >= from && t.finished < s.switch_at)
                .collect();
            let after = tasks
                .iter()
                .filter(|t| t.finished >= s.switch_at && s.end_at.is_none_or(|e| t.finished < e))
                .collect();
            (pick(before, salt, PER_SIDE), pick(after, salt, PER_SIDE))
        }
    }
}

/// True when a transcript path belongs to one of the sessions.
pub fn path_of_sessions(path: &Path, sessions: &BTreeSet<String>) -> bool {
    path.iter().any(|c| {
        c.to_str()
            .and_then(|s| s.get(..8))
            .is_some_and(|p| sessions.contains(p))
    })
}

/// The failure classes that a task hit: events of its sessions between
/// its start and its finish, and the classes of its own notes (a send
/// back by Tony comes after the finish, so notes have no end time).
pub fn task_classes(t: &Task, events: &[Event]) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = events
        .iter()
        .filter(|e| {
            e.session
                .get(..8)
                .is_some_and(|p| t.sessions.iter().any(|s| s == p))
        })
        .filter(|e| util::parse_iso(&e.ts).is_some_and(|x| x >= t.entry && x <= t.finished))
        .map(|e| e.key.clone())
        .collect();
    let one = Value::Array(vec![t.raw.clone()]).to_string();
    out.extend(sources::murmel_events(&one, "").into_iter().map(|e| e.key));
    out
}

/// The share of tasks that hit a class after the switch, as the bench
/// predicts it: the bench gain cuts the fail share of the class by
/// `gain / (1 - base_pass)`.
pub fn expected_after(h0: f64, gain: f64, base_pass: f64) -> f64 {
    let cut = if base_pass < 1.0 {
        (gain / (1.0 - base_pass)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    h0 * (1.0 - cut)
}

/// The band around the expected share: `Z` standard errors of the two
/// shares, never less than `BAND_FLOOR`.
pub fn band(h0: f64, n0: usize, h_exp: f64, n1: usize) -> f64 {
    let v = |p: f64, n: usize| {
        if n == 0 {
            0.0
        } else {
            p * (1.0 - p) / n as f64
        }
    };
    (Z * (v(h0, n0) + v(h_exp, n1)).sqrt()).max(BAND_FLOOR)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// No candidate switched live, so no bench gain can be checked.
    NoShippedGain,
    /// Too few finished tasks on a side of the switch.
    TooFewTasks,
    Match,
    Diverge,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::NoShippedGain => "no_shipped_gain",
            Verdict::TooFewTasks => "too_few_tasks",
            Verdict::Match => "match",
            Verdict::Diverge => "diverge",
        }
    }
}

fn share(hits: &[bool]) -> f64 {
    if hits.is_empty() {
        0.0
    } else {
        hits.iter().filter(|h| **h).count() as f64 / hits.len() as f64
    }
}

/// The comparison of one shipped gain with the sampled tasks.
/// `before` and `after` say per task whether it hit the class.
pub fn judge(s: &Shipped, before: &[bool], after: &[bool]) -> (Verdict, Value) {
    let (n0, n1) = (before.len(), after.len());
    let h0 = share(before);
    let h1 = share(after);
    let h_exp = expected_after(h0, s.gain, s.base_pass);
    let b = band(h0, n0, h_exp, n1);
    let diff = h1 - h_exp;
    let verdict = if n0 < MIN_SIDE || n1 < MIN_SIDE {
        Verdict::TooFewTasks
    } else if diff.abs() > b {
        Verdict::Diverge
    } else {
        Verdict::Match
    };
    let detail = json!({"n_before": n0, "n_after": n1, "share_before": h0,
        "share_after": h1, "share_expected": h_exp, "diff": diff, "band": b,
        "bench_gain": s.gain, "bench_base_pass": s.base_pass});
    (verdict, detail)
}

/// The sha256 and mode of each file under the folders (sorted). The meta
/// check reads it before and after its run: any change stops it.
pub fn fingerprint(dirs: &[&Path]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut stack: Vec<std::path::PathBuf> = dirs.iter().map(|d| d.to_path_buf()).collect();
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(m) = fs::symlink_metadata(&p) else {
                continue;
            };
            if m.is_dir() {
                stack.push(p);
            } else {
                let sha = fs::read(&p)
                    .map(|b| pins::sha_bytes(&b))
                    .unwrap_or_else(|_| "unreadable".into());
                out.insert(
                    p.display().to_string(),
                    format!("{sha} {:o}", m.permissions().mode() & 0o7777),
                );
            }
        }
    }
    out
}

/// The arguments of `murmel add` for the approval task. Priority H:
/// Murmel needs Tony's approval before anyone works on it.
pub fn approval_task_args(project: &str, s: &Shipped, detail: &Value, at: &str) -> Vec<String> {
    let summary = format!(
        "The weekly meta check of {at} found that the bench gain of {} (class {}) does not match real work: \
         {:.2} of sampled tasks hit the class after the switch, the bench predicted {:.2} (band {:.2}). \
         A person refreshes the bench; the loop never does.",
        s.candidate,
        s.class,
        detail["share_after"].as_f64().unwrap_or(0.0),
        detail["share_expected"].as_f64().unwrap_or(0.0),
        detail["band"].as_f64().unwrap_or(0.0),
    );
    [
        "add",
        "-p",
        project,
        "--priority",
        "H",
        "-t",
        "harness-loop",
        "-g",
        "Refresh the frozen bench so that its gains match real outcomes again.",
        "-S",
        &summary,
        "-c",
        "Find why the bench gain and the real outcome differ (meta_check record in the ledger)",
        "-c",
        "A new bench folder is built and frozen by a person, never by the loop",
        &format!(
            "harness-loop meta check: bench gain of {} does not match real work",
            s.class
        ),
    ]
    .iter()
    .map(|x| x.to_string())
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(uuid: &str, finished: i64, sessions: &[&str]) -> Task {
        Task {
            uuid: uuid.into(),
            entry: finished - 3600,
            finished,
            sessions: sessions.iter().map(|s| s.to_string()).collect(),
            raw: json!({"uuid": uuid}),
        }
    }

    fn ev(key: &str, session: &str, ts: &str) -> Event {
        Event {
            key: key.into(),
            session: session.into(),
            ts: ts.into(),
            link: String::new(),
            tool: String::new(),
            input: String::new(),
            error: String::new(),
            tokens: 0.0,
            minutes: 0.0,
        }
    }

    fn shipped() -> Shipped {
        Shipped {
            candidate: "p-x".into(),
            ship: "p-x@1".into(),
            class: "worktree_guard".into(),
            switch_at: 1_000_000,
            end_at: None,
            gain: 0.4,
            base_pass: 0.2,
            dry: false,
        }
    }

    #[test]
    fn rule_holds_the_constants() {
        let r = rule();
        assert_eq!(r["sample"], 10);
        assert_eq!(r["per_side"], 5);
        assert_eq!(r["min_side"], 3);
        assert_eq!(r["window_days"], 28);
        assert_eq!(r["z"], 2.0);
        assert_eq!(r["band_floor"], 0.25);
        assert_eq!(SAMPLE, 2 * PER_SIDE);
    }

    #[test]
    fn tw_epoch_parses_taskwarrior_dates() {
        assert_eq!(tw_epoch("19700101T000100Z"), Some(60));
        assert_eq!(
            tw_epoch("20261127T004049Z"),
            util::parse_iso("2026-11-27T00:40:49Z")
        );
        assert_eq!(tw_epoch("bad"), None);
    }

    #[test]
    fn sessions_come_from_agent_fields_and_notes() {
        let t = json!({
            "hive_agent_2c431783-e076-4952-a0ba-4a49894c5eba.shadow": "1 x",
            "hive_agent_zzzz": "not hex",
            "hive_lead": "1 99999999-aaaa/lead",
            "annotations": [
                {"description": "Milestone (session ab12cd34): done"},
                {"description": "two: session 00000000 and session ffffffff."},
                {"description": "session ABCDEF12 is upper case, session 12345 short"},
            ]
        });
        assert_eq!(
            sessions_of(&t),
            vec!["00000000", "2c431783", "ab12cd34", "ffffffff"]
        );
        assert!(sessions_of(&json!({})).is_empty());
    }

    #[test]
    fn finished_is_review_time_then_end_of_completed() {
        assert_eq!(
            finished_at(&json!({"hive_review": "1796454981", "status": "pending"})),
            Some(1_796_454_981)
        );
        // review time wins over the end
        assert_eq!(
            finished_at(
                &json!({"hive_review": " 50 ", "status": "completed", "end": "19700101T000100Z"})
            ),
            Some(50)
        );
        assert_eq!(
            finished_at(&json!({"status": "completed", "end": "19700101T000100Z"})),
            Some(60)
        );
        assert_eq!(
            finished_at(&json!({"status": "pending", "end": "19700101T000100Z"})),
            None
        );
        assert_eq!(
            finished_at(&json!({"hive_review": "x", "status": "pending"})),
            None
        );
    }

    #[test]
    fn finished_tasks_skip_open_and_deleted_and_refuse_bad_json() {
        let ex = json!([
            {"uuid": "a", "status": "completed", "entry": "19700101T000000Z", "end": "19700101T000100Z"},
            {"uuid": "b", "status": "pending", "hive_review": "70"},
            {"uuid": "c", "status": "pending"},
            {"uuid": "d", "status": "deleted", "hive_review": "70"},
            {"status": "completed", "end": "19700101T000100Z"},
        ])
        .to_string();
        let t = finished_tasks(&ex).unwrap();
        let ids: Vec<&str> = t.iter().map(|t| t.uuid.as_str()).collect();
        assert_eq!(ids, vec!["a", "b"]);
        assert_eq!((t[0].entry, t[0].finished), (0, 60));
        // no entry: the finish time stands in
        assert_eq!((t[1].entry, t[1].finished), (70, 70));
        assert!(finished_tasks("not json").is_err());
    }

    #[test]
    fn sample_is_fixed_by_the_salt_and_never_more_than_asked() {
        let tasks: Vec<Task> = (0..30)
            .map(|i| task(&format!("t{i}"), 100 + i, &[]))
            .collect();
        let a = pick(tasks.iter().collect(), "week-1", 10);
        let b = pick(tasks.iter().rev().collect(), "week-1", 10);
        assert_eq!(a.len(), 10);
        assert_eq!(a, b, "the order of the input does not matter");
        let c = pick(tasks.iter().collect(), "week-2", 10);
        assert_ne!(a, c, "another week gives another sample");
        // sorted by key
        let keys: Vec<String> = a.iter().map(|t| sample_key("week-1", &t.uuid)).collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        assert_eq!(pick(tasks.iter().take(3).collect(), "s", 10).len(), 3);
        assert_eq!(sample_key("a", "b"), pins::sha_bytes(b"a\0b"));
    }

    #[test]
    fn week_salt_changes_each_week() {
        assert_eq!(week_salt(0), "week-0");
        assert_eq!(week_salt(7 * 86_400 - 1), "week-0");
        assert_eq!(week_salt(7 * 86_400), "week-1");
    }

    #[test]
    fn sample_splits_at_the_switch_inside_the_window() {
        let s = shipped();
        let day = 86_400;
        let tasks = vec![
            task("old", s.switch_at - 29 * day, &[]), // outside the window
            task("b1", s.switch_at - 28 * day, &[]),  // the window edge is in
            task("b2", s.switch_at - 1, &[]),
            task("a1", s.switch_at, &[]), // the switch second is after
            task("a2", s.switch_at + day, &[]),
        ];
        let (b, a) = sample(&tasks, "x", Some(&s));
        let mut bi: Vec<&str> = b.iter().map(|t| t.uuid.as_str()).collect();
        let mut ai: Vec<&str> = a.iter().map(|t| t.uuid.as_str()).collect();
        bi.sort();
        ai.sort();
        assert_eq!(bi, vec!["b1", "b2"]);
        assert_eq!(ai, vec!["a1", "a2"]);
        // a rollback ends the after pool
        let mut r = s.clone();
        r.end_at = Some(s.switch_at + day);
        let (_, a) = sample(&tasks, "x", Some(&r));
        assert_eq!(
            a.iter().map(|t| t.uuid.as_str()).collect::<Vec<_>>(),
            vec!["a1"]
        );
        // with no ship: one pool of SAMPLE
        let many: Vec<Task> = (0..15).map(|i| task(&format!("t{i}"), i, &[])).collect();
        let (b, a) = sample(&many, "x", None);
        assert_eq!((b.len(), a.len()), (10, 0));
        // each side holds at most PER_SIDE
        let side: Vec<Task> = (0..12)
            .map(|i| task(&format!("t{i}"), s.switch_at + i - 6, &[]))
            .collect();
        let (b, a) = sample(&side, "x", Some(&s));
        assert_eq!((b.len(), a.len()), (5, 5));
    }

    fn rec(kind: &str, extra: Value) -> Value {
        let mut v = extra;
        v["kind"] = json!(kind);
        v
    }

    fn ship_recs() -> Vec<Value> {
        vec![
            rec("proposal", json!({"candidate": "p-a", "class": "class_a"})),
            rec(
                "gate_decision",
                json!({"candidate": "p-a", "verdict": "promote", "dry": false,
                "heldout": {"gain": 0.3, "base_pass1": 0.4}}),
            ),
            rec(
                "ship_start",
                json!({"ship": "p-a@1", "candidate": "p-a", "at": "2026-12-01T00:00:00Z"}),
            ),
            rec(
                "ship_switch",
                json!({"ship": "p-a@1", "at": "2026-12-02T00:00:00Z"}),
            ),
        ]
    }

    #[test]
    fn last_shipped_reads_switch_gain_class_and_rollback() {
        let recs = ship_recs();
        let s = last_shipped(&recs).unwrap();
        assert_eq!(s.candidate, "p-a");
        assert_eq!(s.ship, "p-a@1");
        assert_eq!(s.class, "class_a");
        assert_eq!(
            s.switch_at,
            util::parse_iso("2026-12-02T00:00:00Z").unwrap()
        );
        assert_eq!(s.end_at, None);
        assert_eq!((s.gain, s.base_pass, s.dry), (0.3, 0.4, false));
        let mut r2 = recs.clone();
        r2.push(rec(
            "rollback",
            json!({"ship": "other@1", "at": "2026-12-03T00:00:00Z"}),
        ));
        assert_eq!(last_shipped(&r2).unwrap().end_at, None);
        r2.push(rec(
            "rollback",
            json!({"ship": "p-a@1", "at": "2026-12-04T00:00:00Z"}),
        ));
        assert_eq!(
            last_shipped(&r2).unwrap().end_at,
            util::parse_iso("2026-12-04T00:00:00Z")
        );
        // a dry promote is marked
        let mut r3 = recs.clone();
        r3[1]["dry"] = json!(true);
        assert!(last_shipped(&r3).unwrap().dry);
    }

    #[test]
    fn last_shipped_names_why_there_is_none() {
        let recs = ship_recs();
        assert_eq!(last_shipped(&recs[..3]), Err("no_switch"));
        let mut r = recs.clone();
        r[1]["verdict"] = json!("reject_overfit");
        assert_eq!(last_shipped(&r), Err("no_promote"));
        // the last decision counts, not an older promote
        let mut r = recs.clone();
        r.insert(
            2,
            rec(
                "gate_decision",
                json!({"candidate": "p-a", "verdict": "reject_stage2"}),
            ),
        );
        assert_eq!(last_shipped(&r), Err("no_promote"));
        let mut r = recs.clone();
        r[0]["class"] = json!("");
        assert_eq!(last_shipped(&r), Err("no_class"));
        let r: Vec<Value> = recs[1..].to_vec();
        assert_eq!(last_shipped(&r), Err("no_class"));
        // the last switch wins
        let mut r = recs.clone();
        r.push(rec(
            "proposal",
            json!({"candidate": "p-b", "class": "class_b"}),
        ));
        r.push(rec(
            "gate_decision",
            json!({"candidate": "p-b", "verdict": "promote", "dry": false,
            "heldout": {"gain": 0.1, "base_pass1": 0.5}}),
        ));
        r.push(rec(
            "ship_start",
            json!({"ship": "p-b@2", "candidate": "p-b"}),
        ));
        r.push(rec(
            "ship_switch",
            json!({"ship": "p-b@2", "at": "2026-12-05T00:00:00Z"}),
        ));
        assert_eq!(last_shipped(&r).unwrap().class, "class_b");
        // a switch with no time is ignored
        let mut r = recs.clone();
        r.push(rec("ship_switch", json!({"ship": "p-a@1"})));
        assert!(last_shipped(&r).is_ok());
    }

    #[test]
    fn path_matches_session_folders_and_files() {
        let s: BTreeSet<String> = ["2c431783".to_string()].into_iter().collect();
        assert!(path_of_sessions(
            Path::new("/p/-home/2c431783-e076-4952-a0ba-4a49894c5eba.jsonl"),
            &s
        ));
        assert!(path_of_sessions(
            Path::new("/p/-home/2c431783-e076/subagents/agent-1.jsonl"),
            &s
        ));
        assert!(!path_of_sessions(
            Path::new("/p/-home/ff500129-49ee.jsonl"),
            &s
        ));
        assert!(!path_of_sessions(Path::new("/a/b"), &s));
    }

    #[test]
    fn task_classes_use_its_sessions_and_its_time_and_its_notes() {
        let mut t = task(
            "u",
            util::parse_iso("2026-12-02T10:00:00Z").unwrap(),
            &["aaaaaaaa"],
        );
        t.raw = json!({"uuid": "u", "annotations": [
            {"entry": "20261203T000000Z", "description": "sent back by the user: missing tests"}]});
        let events = vec![
            ev("in_time", "aaaaaaaa-1111", "2026-12-02T09:30:00.123Z"),
            ev("at_start", "aaaaaaaa-1111", "2026-12-02T09:00:00.500Z"),
            ev("at_end", "aaaaaaaa-1111", "2026-12-02T10:00:00Z"),
            ev("too_early", "aaaaaaaa-1111", "2026-12-02T08:59:59Z"),
            ev("too_late", "aaaaaaaa-1111", "2026-12-02T10:00:01Z"),
            ev("other_session", "bbbbbbbb-1111", "2026-12-02T09:30:00Z"),
            ev("no_session", "", "2026-12-02T09:30:00Z"),
        ];
        let got: Vec<String> = task_classes(&t, &events).into_iter().collect();
        assert_eq!(
            got,
            vec!["at_end", "at_start", "in_time", "murmel_sent_back"]
        );
    }

    #[test]
    fn expected_share_follows_the_bench_cut() {
        // base pass 0.2, gain 0.4: the fail share 0.8 falls by 0.4, a cut of half
        assert!((expected_after(0.6, 0.4, 0.2) - 0.3).abs() < 1e-12);
        // the cut is at most all failures and never negative
        assert_eq!(expected_after(0.6, 0.9, 0.2), 0.0);
        assert_eq!(expected_after(0.6, -0.2, 0.2), 0.6);
        // a base that always passes predicts no cut
        assert_eq!(expected_after(0.6, 0.4, 1.0), 0.6);
        assert_eq!(expected_after(0.0, 0.4, 0.2), 0.0);
    }

    #[test]
    fn band_is_z_errors_with_a_floor() {
        assert_eq!(band(0.0, 5, 0.0, 5), BAND_FLOOR);
        let b = band(0.5, 5, 0.5, 5);
        assert!((b - 2.0 * (0.05f64 + 0.05).sqrt()).abs() < 1e-12, "{b}");
        // an empty side adds nothing
        let one = band(0.5, 5, 0.5, 0);
        assert!((one - 2.0 * 0.05f64.sqrt()).abs() < 1e-12);
        let other = band(0.5, 0, 0.5, 5);
        assert!((one - other).abs() < 1e-12);
        // a large sample: the floor wins
        assert_eq!(band(0.5, 10_000, 0.5, 10_000), BAND_FLOOR);
    }

    #[test]
    fn judge_flags_divergence_beyond_the_band_both_ways() {
        let mut s = shipped(); // gain 0.4, base 0.2: cut of half
        let t = true;
        let f = false;
        // before 4 of 5, expected 0.4 after; real 4 of 5 after: diff 0.4
        let (v, d) = judge(&s, &[t, t, t, t, f], &[t, t, t, t, f]);
        assert_eq!(d["share_before"], 0.8);
        assert_eq!(d["share_after"], 0.8);
        assert!((d["share_expected"].as_f64().unwrap() - 0.4).abs() < 1e-12);
        assert_eq!(d["n_before"], 5);
        assert_eq!(d["n_after"], 5);
        assert_eq!(d["bench_gain"], 0.4);
        assert_eq!(d["bench_base_pass"], 0.2);
        let b = d["band"].as_f64().unwrap();
        // 2 * sqrt(0.8 * 0.2 / 5 + 0.4 * 0.6 / 5) = 0.566
        assert!((b - 2.0 * 0.08f64.sqrt()).abs() < 1e-12, "{b}");
        assert_eq!(v, Verdict::Match, "0.4 is inside a band of {b}");
        // the bench says all failures go; none went
        s.gain = 0.8;
        let (v, d) = judge(&s, &[t, t, t, t, t], &[t, t, t, t, t]);
        assert_eq!(d["share_expected"], 0.0);
        assert_eq!(d["diff"], 1.0);
        assert_eq!(v, Verdict::Diverge);
        // the real fall is far bigger than the bench said: also a divergence
        s.gain = 0.0;
        let (v, _) = judge(&s, &[t, t, t, t, t], &[f, f, f, f, f]);
        assert_eq!(v, Verdict::Diverge);
        // just as predicted
        s.gain = 0.8;
        let (v, d) = judge(&s, &[t, t, t, f, f], &[f, f, f, f, f]);
        assert_eq!(d["diff"], 0.0);
        assert_eq!(v, Verdict::Match);
    }

    #[test]
    fn judge_needs_min_side_tasks_on_each_side() {
        let mut s = shipped();
        s.gain = 0.8;
        let t = true;
        let (v, _) = judge(&s, &[t, t], &[t, t, t, t, t]);
        assert_eq!(v, Verdict::TooFewTasks);
        let (v, _) = judge(&s, &[t, t, t, t, t], &[t, t]);
        assert_eq!(v, Verdict::TooFewTasks);
        let (v, _) = judge(&s, &[t, t, t], &[t, t, t]);
        assert_eq!(v, Verdict::Diverge);
        let (v, d) = judge(&s, &[], &[]);
        assert_eq!(v, Verdict::TooFewTasks);
        assert_eq!(d["share_before"], 0.0);
    }

    #[test]
    fn edge_of_the_band_is_no_divergence() {
        // diff exactly equal to the band is no divergence
        let mut s = shipped();
        s.gain = 0.0;
        s.base_pass = 0.0;
        let t = true;
        let f = false;
        // h0 = 1, h_exp = 1 (no cut), variance 0 so band = floor 0.25;
        // h1 = 0.75 gives |diff| = 0.25
        let (v, d) = judge(&s, &[t, t, t, t], &[t, t, t, f]);
        assert_eq!(d["band"], 0.25);
        assert_eq!(v, Verdict::Match);
        let (v, _) = judge(&s, &[t, t, t, t, t], &[t, t, t, f, f]);
        assert_eq!(v, Verdict::Diverge);
    }

    #[test]
    fn verdict_names() {
        assert_eq!(Verdict::NoShippedGain.as_str(), "no_shipped_gain");
        assert_eq!(Verdict::TooFewTasks.as_str(), "too_few_tasks");
        assert_eq!(Verdict::Match.as_str(), "match");
        assert_eq!(Verdict::Diverge.as_str(), "diverge");
    }

    #[test]
    fn fingerprint_sees_bytes_modes_and_new_files() {
        let d = tempfile::tempdir().unwrap();
        let sub = d.path().join("heldout");
        fs::create_dir_all(&sub).unwrap();
        fs::write(d.path().join("a.json"), "a").unwrap();
        fs::write(sub.join("cases.jsonl"), "b").unwrap();
        let f0 = fingerprint(&[d.path()]);
        assert_eq!(f0.len(), 2);
        let a = d.path().join("a.json").display().to_string();
        assert!(f0[&a].starts_with(&pins::sha_bytes(b"a")));
        assert_eq!(fingerprint(&[d.path()]), f0, "a read changes nothing");
        fs::set_permissions(d.path().join("a.json"), fs::Permissions::from_mode(0o444)).unwrap();
        let f1 = fingerprint(&[d.path()]);
        assert_ne!(f1, f0);
        assert!(f1[&a].ends_with(" 444"), "{}", f1[&a]);
        fs::write(sub.join("cases.jsonl"), "c").unwrap();
        assert_ne!(fingerprint(&[d.path()]), f1);
        fs::write(sub.join("new"), "").unwrap();
        assert_eq!(fingerprint(&[d.path()]).len(), 3);
        assert!(fingerprint(&[Path::new("/no/such/dir")]).is_empty());
    }

    #[test]
    fn approval_task_is_priority_h_and_names_the_class() {
        let s = shipped();
        let d = json!({"share_after": 0.8, "share_expected": 0.1, "band": 0.3});
        let a = approval_task_args("claude.setup", &s, &d, "2026-12-05T00:00:00Z");
        assert_eq!(&a[..5], &["add", "-p", "claude.setup", "--priority", "H"]);
        assert!(a.windows(2).any(|w| w[0] == "-t" && w[1] == "harness-loop"));
        let summary = &a[a.iter().position(|x| x == "-S").unwrap() + 1];
        assert!(summary.contains("0.80") && summary.contains("0.10") && summary.contains("0.30"));
        assert!(summary.contains("worktree_guard") && summary.contains("p-x"));
        assert!(summary.contains("never does"));
        assert_eq!(a.iter().filter(|x| *x == "-c").count(), 2);
        assert!(a.last().unwrap().contains("worktree_guard"));
        assert!(!a
            .iter()
            .any(|x| x == "approve" || x == "propose" || x == "accept"));
    }
}
