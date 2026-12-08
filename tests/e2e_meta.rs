//! End-to-end tests of the weekly meta check: the real binary on a
//! fixture ledger, Murmel export, transcripts, bench and gate in a
//! temporary folder. murmel and task are stub scripts that log their
//! arguments. Nothing outside the folder changes.

use harness_loop::{ledger, transcript, util};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_harness-loop");
const NOW: &str = "2026-12-20T00:00:00Z";
const SWITCH: &str = "2026-12-10T00:00:00Z";

struct Fx {
    _d: tempfile::TempDir,
    root: PathBuf,
    class: String,
}

fn epoch(s: &str) -> i64 {
    util::parse_iso(s).unwrap()
}

fn exe(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn sid(i: usize) -> String {
    format!(
        "{:08x}-0000-4000-8000-000000000000",
        0xa000_0000u64 + i as u64
    )
}

/// One session transcript with one failed call at `ts`.
fn transcript(session: &str, ts: i64) -> String {
    let at = util::iso(ts);
    let at2 = util::iso(ts + 5);
    let at3 = util::iso(ts + 30);
    [
        json!({"type":"assistant","timestamp":at,"sessionId":session,
            "message":{"id":format!("m-{session}"),"usage":{"input_tokens":100,"output_tokens":10},
            "content":[{"type":"tool_use","id":format!("t-{session}"),"name":"Bash","input":{"command":"rsync -a x y"}}]}}),
        json!({"type":"user","timestamp":at2,"sessionId":session,
            "message":{"content":[{"type":"tool_result","tool_use_id":format!("t-{session}"),"is_error":true,
            "content":"Exit code 127 zsh: command not found: rsync"}]}}),
        json!({"type":"assistant","timestamp":at3,"sessionId":session,
            "message":{"id":format!("n-{session}"),"usage":{"input_tokens":100,"output_tokens":10},"content":[]}}),
    ]
    .iter()
    .map(|v| v.to_string() + "\n")
    .collect()
}

impl Fx {
    fn p(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }
    fn s(&self, rel: &str) -> String {
        self.p(rel).display().to_string()
    }
    fn ledger(&self) -> PathBuf {
        self.p("state/ledger.jsonl")
    }
    fn records(&self) -> Vec<Value> {
        ledger::read(&self.ledger()).unwrap()
    }
    fn murmel_log(&self) -> String {
        fs::read_to_string(self.p("murmel.log")).unwrap_or_default()
    }
    fn run(&self, extra: &[&str]) -> Output {
        let mut args: Vec<String> = vec![
            "meta".into(),
            "--ledger".into(),
            self.s("state/ledger.jsonl"),
            "--bench".into(),
            self.s("share/bench"),
            "--gate".into(),
            self.s("share/gate"),
            "--projects".into(),
            self.s("projects"),
            "--murmel-bin".into(),
            self.s("bin/murmel"),
            "--now".into(),
            epoch(NOW).to_string(),
        ];
        args.extend(extra.iter().map(|s| s.to_string()));
        if extra.contains(&"--murmel-export") {
        } else if !extra.contains(&"--default-source") {
            args.push("--murmel-export".into());
            args.push(self.s("murmel.json"));
        } else {
            args.retain(|a| a != "--default-source");
        }
        let path = format!(
            "{}:{}",
            self.s("bin"),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::new(BIN)
            .args(&args)
            .env("HOME", self.p("home"))
            .env("PATH", path)
            .output()
            .unwrap()
    }
    fn add_ship(&self, gain: f64, base: f64) {
        let c = "p-rsync-1234";
        ledger::append(
            &self.ledger(),
            &[
                json!({"kind": "proposal", "candidate": c, "class": self.class, "status": "written"}),
                json!({"kind": "gate_decision", "candidate": c, "verdict": "promote", "dry": false,
                       "heldout": {"gain": gain, "base_pass1": base, "cases": 8}}),
                json!({"kind": "ship_start", "ship": format!("{c}@1"), "candidate": c,
                       "at": "2026-12-09T00:00:00Z"}),
                json!({"kind": "ship_switch", "ship": format!("{c}@1"), "at": SWITCH}),
            ],
        )
        .unwrap();
    }
}

/// 6 tasks finished before the switch and 6 after. A task with `hit`
/// has a session transcript with one failure inside its time.
fn fixture(hit_before: bool, hit_after: bool) -> Fx {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().to_path_buf();
    for dir in [
        "state",
        "share/bench/heldout",
        "share/gate",
        "projects/-home-u",
        "bin",
        "home",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let mut tasks = Vec::new();
    let switch = epoch(SWITCH);
    for i in 0..12 {
        let before = i < 6;
        let finished = if before {
            switch - (i as i64 + 1) * 86_400
        } else {
            switch + (i as i64 - 5) * 86_400
        };
        let s = sid(i);
        tasks.push(json!({
            "uuid": format!("{:08x}-task-{i}", 0xb000_0000u64 + i as u64),
            "status": if i % 2 == 0 { "completed" } else { "pending" },
            "entry": util::compact(finished - 7200),
            "end": util::compact(finished),
            "hive_review": finished.to_string(),
            "annotations": [{"entry": util::compact(finished - 3600),
                             "description": format!("Milestone (session {}): step done", &s[..8])}],
        }));
        if (before && hit_before) || (!before && hit_after) {
            fs::write(
                root.join(format!("projects/-home-u/{s}.jsonl")),
                transcript(&s, finished - 3600),
            )
            .unwrap();
        }
    }
    // a deleted task and an open task are never sampled
    tasks
        .push(json!({"uuid": "deleted-1", "status": "deleted", "hive_review": switch.to_string()}));
    tasks.push(json!({"uuid": "open-1", "status": "pending", "entry": "20261201T000000Z"}));
    fs::write(root.join("murmel.json"), Value::Array(tasks).to_string()).unwrap();
    // the class that the scanner gives to this failure
    let probe = root.join("probe.jsonl");
    fs::write(&probe, transcript(&sid(99), switch)).unwrap();
    let class = transcript::scan_file(&probe, "").unwrap()[0].key.clone();
    fs::remove_file(&probe).unwrap();
    // bench and gate files, read only as after `gate freeze`
    for (rel, text) in [
        ("share/bench/dev.jsonl", "{}\n"),
        ("share/bench/heldout/cases.jsonl", "{}\n"),
        ("share/bench/suites.json", "{}\n"),
        ("share/gate/prereg.json", "{}\n"),
        ("share/gate/pins.json", "{}\n"),
    ] {
        let p = root.join(rel);
        fs::write(&p, text).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o444)).unwrap();
    }
    ledger::append(
        &root.join("state/ledger.jsonl"),
        &[json!({"kind": "run", "run": "r1"})],
    )
    .unwrap();
    let log = root.join("murmel.log");
    exe(
        &root.join("bin/murmel"),
        &format!(
            "for a in \"$@\"; do printf '%s\\n' \"$a\"; done >> '{}'; echo -- >> '{}'; echo 'Added task 42 (abcd1234)'",
            log.display(),
            log.display()
        ),
    );
    let tlog = root.join("task.log");
    exe(
        &root.join("bin/task"),
        &format!(
            "printf '%s\\n' \"$@\" >> '{}'; cat '{}'",
            tlog.display(),
            root.join("murmel.json").display()
        ),
    );
    Fx { _d: d, root, class }
}

/// Bytes, mode and modification time of each file under the folders.
fn snapshot(dirs: &[&Path]) -> Vec<(PathBuf, Vec<u8>, u32, std::time::SystemTime)> {
    let mut out = Vec::new();
    let mut stack: Vec<PathBuf> = dirs.iter().map(|d| d.to_path_buf()).collect();
    while let Some(d) = stack.pop() {
        if d.is_file() {
            let m = fs::metadata(&d).unwrap();
            out.push((
                d.clone(),
                fs::read(&d).unwrap(),
                m.permissions().mode(),
                m.modified().unwrap(),
            ));
            continue;
        }
        for e in fs::read_dir(&d).unwrap().flatten() {
            stack.push(e.path());
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn last_meta(f: &Fx) -> Value {
    f.records()
        .into_iter()
        .rev()
        .find(|r| r["kind"] == "meta_check")
        .expect("a meta_check record")
}

#[test]
fn divergence_opens_one_approval_task_and_changes_no_murmel_or_bench_file() {
    // the bench says the class goes away; in real work every task still hits it
    let f = fixture(true, true);
    f.add_ship(0.8, 0.2);
    let watched = [
        f.p("share/bench"),
        f.p("share/gate"),
        f.p("murmel.json"),
        f.p("projects"),
    ];
    let refs: Vec<&Path> = watched.iter().map(|p| p.as_path()).collect();
    let before = snapshot(&refs);
    let n0 = f.records().len();
    let o = f.run(&[]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("diverge"), "{out}");
    assert!(out.contains("approval task"), "{out}");
    assert_eq!(
        snapshot(&refs),
        before,
        "the meta check changed a read-only file"
    );
    let recs = f.records();
    assert_eq!(recs.len(), n0 + 1, "exactly one record is appended");
    let m = last_meta(&f);
    assert_eq!(m["verdict"], "diverge");
    assert_eq!(m["class"], f.class.as_str());
    assert_eq!(m["candidate"], "p-rsync-1234");
    assert_eq!(m["sampled_before"].as_array().unwrap().len(), 5);
    assert_eq!(m["sampled_after"].as_array().unwrap().len(), 5);
    assert_eq!(m["compare"]["share_before"], 1.0);
    assert_eq!(m["compare"]["share_after"], 1.0);
    assert_eq!(m["compare"]["share_expected"], 0.0);
    assert_eq!(m["rule"]["band_floor"], 0.25);
    assert_eq!(m["finished_tasks"], 12);
    assert_eq!(m["bench_files"], 5);
    assert_eq!(m["task"], "Added task 42 (abcd1234)");
    assert_eq!(m["murmel_source"], "file");
    // one murmel call: a priority H task (Tony approves it), never an approval
    let log = f.murmel_log();
    assert_eq!(
        log.matches("\n--\n").count() + usize::from(log.starts_with("--")),
        1,
        "{log}"
    );
    let args: Vec<&str> = log.lines().collect();
    assert_eq!(
        &args[..5],
        &["add", "-p", "claude.setup", "--priority", "H"]
    );
    assert!(log.contains("harness-loop meta check"));
    for bad in [
        "approve",
        "accept",
        "propose",
        "done",
        "modify",
        "bench build",
    ] {
        assert!(!args.contains(&bad), "murmel got {bad}");
    }
    // the loop never refreshes the bench: no bench, gate or freeze record
    assert!(!recs[n0..]
        .iter()
        .any(|r| r["kind"] == "freeze" || r["kind"] == "gate_stop"));
    let v = Command::new(BIN)
        .args(["verify", "--ledger", &f.s("state/ledger.jsonl")])
        .output()
        .unwrap();
    assert!(v.status.success());
}

#[test]
fn a_match_opens_no_task() {
    // the bench says the class goes away, and it did
    let f = fixture(true, false);
    f.add_ship(0.8, 0.2);
    let o = f.run(&[]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let m = last_meta(&f);
    assert_eq!(m["verdict"], "match");
    assert_eq!(m["compare"]["share_after"], 0.0);
    assert!(m.get("task").is_none());
    assert_eq!(f.murmel_log(), "");
    // class hits count each sampled task once
    assert_eq!(m["class_hits"][f.class.as_str()], 5);
}

#[test]
fn no_task_flag_and_no_log_flag() {
    let f = fixture(true, true);
    f.add_ship(0.8, 0.2);
    let n0 = f.records().len();
    let o = f.run(&["--no-task", "--no-log"]);
    assert!(o.status.success());
    assert!(String::from_utf8_lossy(&o.stdout).contains("diverge"));
    assert_eq!(f.murmel_log(), "");
    assert_eq!(f.records().len(), n0);
}

#[test]
fn with_no_shipped_candidate_it_samples_ten_and_opens_no_task() {
    let f = fixture(true, false);
    let o = f.run(&[]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let m = last_meta(&f);
    assert_eq!(m["verdict"], "no_shipped_gain");
    assert_eq!(m["why"], "no_switch");
    assert_eq!(m["sampled_before"].as_array().unwrap().len(), 10);
    assert!(m["sampled_after"].as_array().unwrap().is_empty());
    assert!(m.get("compare").is_none());
    assert_eq!(f.murmel_log(), "");
    // deleted and open tasks are never sampled
    let s = m["sampled_before"].to_string();
    assert!(!s.contains("deleted") && !s.contains("open-1"));
}

#[test]
fn the_same_week_gives_the_same_sample() {
    let f = fixture(true, true);
    let a = f.run(&["--no-log"]);
    let b = f.run(&["--no-log"]);
    assert_eq!(a.stdout, b.stdout);
    f.run(&[]);
    let s1 = last_meta(&f)["sampled_before"].clone();
    f.run(&["--salt", "another"]);
    let s2 = last_meta(&f);
    assert_eq!(s2["salt"], "another");
    assert_ne!(s1, s2["sampled_before"]);
    assert_eq!(last_meta(&f)["salt"], "another", "the salt is logged");
    f.run(&[]);
    assert_eq!(
        last_meta(&f)["salt"],
        format!("week-{}", epoch(NOW).div_euclid(7 * 86_400))
    );
}

#[test]
fn default_source_runs_task_export_read_only() {
    let f = fixture(true, true);
    f.add_ship(0.8, 0.2);
    let o = f.run(&["--default-source", "--no-task"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let m = last_meta(&f);
    assert_eq!(m["murmel_source"], "command");
    assert_eq!(m["finished_tasks"], 12);
    let args = fs::read_to_string(f.p("task.log")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(
        args,
        vec![
            "rc.verbose=nothing",
            "rc.hooks=off",
            "rc.gc=off",
            "rc.confirmation=off",
            "export"
        ]
    );
}

#[test]
fn a_missing_export_or_a_broken_ledger_stops_it() {
    let f = fixture(true, true);
    let n0 = f.records().len();
    let o = f.run(&["--murmel-export", "/no/such/file"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("no Murmel export"));
    assert_eq!(f.records().len(), n0);
    // a changed ledger line: refused, nothing written
    let text = fs::read_to_string(f.ledger()).unwrap();
    fs::write(f.ledger(), text.replace("r1", "r2")).unwrap();
    let o = f.run(&[]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(f.ledger()).unwrap(),
        text.replace("r1", "r2")
    );
    assert_eq!(f.murmel_log(), "");
}

#[test]
fn a_failed_murmel_add_is_logged_not_hidden() {
    let f = fixture(true, true);
    f.add_ship(0.8, 0.2);
    exe(&f.p("bin/murmel"), "echo no >&2; exit 1");
    let o = f.run(&[]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let m = last_meta(&f);
    assert_eq!(m["verdict"], "diverge");
    assert_eq!(m["task"], "murmel add failed: exit status: 1");
    // a murmel that cannot start is logged too
    fs::remove_file(f.p("bin/murmel")).unwrap();
    f.run(&[]);
    assert!(last_meta(&f)["task"]
        .as_str()
        .unwrap()
        .starts_with("murmel add: "));
}
