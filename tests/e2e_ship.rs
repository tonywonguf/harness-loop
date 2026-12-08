//! End-to-end tests of ship, shadow, watch and rollback: the real binary
//! on a fixture ledger, bench and home folder in a temporary folder. The
//! old and new commands, the apply and undo commands and murmel are small
//! stub scripts in the same folder. Nothing outside the folder changes.

use harness_loop::ledger;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_harness-loop");

struct Fx {
    _d: tempfile::TempDir,
    root: PathBuf,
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
    fn cands(&self) -> PathBuf {
        self.p("share/proposals")
    }
    fn run_in(&self, args: &[&str], stdin: Option<&str>) -> Output {
        let mut all: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let first = all[0].clone();
        let sub = all.get(1).cloned().unwrap_or_default();
        all.push("--ledger".into());
        all.push(self.s("state/ledger.jsonl"));
        if first == "bench" || first == "gate" {
            for (f, r) in [("--bench", "share/bench"), ("--gate", "share/gate")] {
                all.push(f.into());
                all.push(self.s(r));
            }
        }
        if first == "gate" && (sub == "dummy" || sub == "cycle") {
            all.push("--candidates".into());
            all.push(self.cands().display().to_string());
        }
        if (first == "gate" && sub == "cycle") || first == "ship" {
            for (f, r) in [("--home", "home"), ("--murmel-bin", "bin/murmel")] {
                all.push(f.into());
                all.push(self.s(r));
            }
        }
        let mut c = Command::new(BIN);
        c.args(&all)
            .env("HOME", self.p("home"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        let mut si = child.stdin.take().unwrap();
        si.write_all(stdin.unwrap_or("").as_bytes()).unwrap();
        drop(si);
        child.wait_with_output().unwrap()
    }
    fn run(&self, args: &[&str]) -> Output {
        self.run_in(args, None)
    }
    fn kind(&self, k: &str) -> Vec<Value> {
        ledger::read(&self.ledger())
            .unwrap()
            .into_iter()
            .filter(|r| r["kind"] == k)
            .collect()
    }
    fn murmel_log(&self) -> String {
        fs::read_to_string(self.p("murmel.log")).unwrap_or_default()
    }
    fn verify(&self) {
        let o = self.run(&["verify"]);
        assert!(o.status.success(), "{}", out(&o));
        assert!(String::from_utf8_lossy(&o.stdout).starts_with("ok:"));
    }
}

fn out(o: &Output) -> String {
    format!(
        "status {:?}\nstdout {}\nstderr {}",
        o.status.code(),
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A ledger like the real one, a built and frozen bench, two dummy
/// candidates (dummy-1 is promoted by the dry gate), and stub scripts.
fn setup() -> Fx {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().to_path_buf();
    let fx = Fx { _d: d, root };
    fs::create_dir_all(fx.p("home")).unwrap();
    let ev = |pfx: &str, n: usize| -> Vec<Value> {
        (0..n)
            .map(|i| json!({"input": format!("{pfx} call {i}"), "error": format!("Exit code {}", i % 3 + 1)}))
            .collect()
    };
    let mut recs = vec![json!({"kind": "run", "run": "r1"})];
    for (class, n) in [
        ("exit_nonzero: ls (2)", 50),
        ("exit_nonzero: jq (5)", 40),
        ("hook_block", 45),
    ] {
        recs.push(json!({"kind": "issue", "run": "r1", "lane": "behavioral", "class": class, "evidence": ev(class, n)}));
    }
    ledger::append(&fx.ledger(), &recs).unwrap();
    for args in [
        &["bench", "build"][..],
        &["gate", "freeze"][..],
        &["gate", "dummy"][..],
    ] {
        let o = fx.run(args);
        assert!(o.status.success(), "{args:?}: {}", out(&o));
    }
    let log = fx.s("murmel.log");
    script(
        &fx.p("bin/murmel"),
        &format!("for a in \"$@\"; do printf '%s\\n' \"$a\"; done >> '{log}'\necho -- >> '{log}'\necho stub-7"),
    );
    // old: the live version; new: fails on a rare input kind
    script(&fx.p("bin/old"), "read x; echo \"old $x\"");
    script(
        &fx.p("bin/new"),
        "read x; case \"$x\" in *rare*) echo broke; exit 1;; esac; echo \"new $x\"",
    );
    // a new version that writes a file when it runs for real
    script(
        &fx.p("bin/new-writes"),
        &format!(
            "read x; if [ \"$1\" = --dry-run ]; then echo \"would write $x\"; else echo \"$x\" >> '{}'; fi",
            fx.s("written.txt")
        ),
    );
    fx
}

fn dummy1(fx: &Fx) -> PathBuf {
    fs::read_dir(fx.cands())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("dummy-1")
        })
        .unwrap()
}

fn cand_id(dir: &Path) -> String {
    let v: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("candidate.json")).unwrap()).unwrap();
    v["id"].as_str().unwrap().to_string()
}

fn write_plan(fx: &Fx, dir: &Path, n: u64, extra: Value) {
    let mut plan = json!({
        "candidate": cand_id(dir),
        "old": [fx.s("bin/old")],
        "new": [fx.s("bin/new")],
        "apply": format!("touch {}", fx.s("live-is-new")),
        "undo": format!("rm -f {} && touch {}", fx.s("live-is-new"), fx.s("undone")),
        "switch_after": n,
        "effects": ["none"],
    });
    for (k, v) in extra.as_object().unwrap() {
        plan[k] = v.clone();
    }
    fs::write(dir.join("ship.json"), plan.to_string()).unwrap();
}

fn lines(tag: &str, n: usize, rare_every: usize) -> String {
    (0..n)
        .map(|i| {
            if rare_every > 0 && i % rare_every == 0 {
                format!("rare {tag} {i}\n")
            } else {
                format!("{tag} {i}\n")
            }
        })
        .collect()
}

/// The full path: gate promote, shadow, the fixed-count switch, a watch
/// drop at count 100 and the automatic undo.
#[test]
fn dummy_goes_from_gate_promote_through_shadow_switch_drop_and_undo() {
    let fx = setup();
    let d1 = dummy1(&fx);
    write_plan(&fx, &d1, 20, json!({}));
    let o = fx.run(&["gate", "cycle", "--ship", "--allow-dry-gate"]);
    assert!(o.status.success(), "{}", out(&o));
    let starts = fx.kind("ship_start");
    assert_eq!(starts.len(), 1, "{}", out(&o));
    assert_eq!(starts[0]["candidate"], cand_id(&d1));
    assert_eq!(starts[0]["switch_after"], 20);
    // the other dummy is not promoted: no ship record at all for it
    assert!(fx.kind("ship_refused").is_empty(), "{}", out(&o));
    let st = fx.run(&["ship", "status"]);
    assert!(String::from_utf8_lossy(&st.stdout).starts_with("shadow "));

    // shadow: 19 inputs, only the old output is used, no switch yet
    let o = fx.run_in(&["ship", "feed"], Some(&lines("in", 19, 0)));
    assert!(o.status.success(), "{}", out(&o));
    let used = String::from_utf8_lossy(&o.stdout).to_string();
    assert_eq!(used.lines().count(), 19);
    assert!(used.lines().all(|l| l.starts_with("old in ")), "{used}");
    assert_eq!(fx.kind("shadow_pair").len(), 19);
    assert!(fx.kind("ship_switch").is_empty());
    assert!(!fx.p("live-is-new").exists());
    for p in fx.kind("shadow_pair") {
        assert_eq!(p["old_ok"], true);
        assert_eq!(p["new_ok"], true);
        assert_eq!(p["regression"], false);
    }

    // pair 20 is the fixed count: the switch runs the apply command
    let o = fx.run_in(&["ship", "feed"], Some("in 19\n"));
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(fx.kind("ship_switch").len(), 1);
    assert_eq!(fx.kind("ship_switch")[0]["pairs"], 20);
    assert!(fx.p("live-is-new").exists(), "apply ran");

    // watch: a new rare input kind appears (1 in 5); new fails on it.
    // 99 events: no check yet
    let watch = lines("w", 100, 5);
    let (first, last) = watch.split_at(watch.rfind("w 99").unwrap());
    let o = fx.run_in(&["ship", "feed"], Some(first));
    assert!(o.status.success(), "{}", out(&o));
    assert!(String::from_utf8_lossy(&o.stdout)
        .lines()
        .all(|l| l.starts_with("new w") || l == "broke"));
    assert!(fx.kind("watch_check").is_empty());
    assert!(fx.kind("rollback").is_empty());
    // event 100: the check finds the drop and the undo runs by itself
    let o = fx.run_in(&["ship", "feed"], Some(last));
    assert!(o.status.success(), "{}", out(&o));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("ship ended: rollback"),
        "{}",
        out(&o)
    );
    let c = &fx.kind("watch_check")[0];
    assert_eq!(c["count"], 100);
    assert_eq!(c["post_fail"], 20);
    assert_eq!(c["pre_fail"], 0);
    assert_eq!(c["drop"], true);
    let rb = &fx.kind("rollback")[0];
    assert_eq!(rb["undo_ok"], true);
    assert_eq!(rb["task"], "stub-7");
    assert!(!fx.p("live-is-new").exists(), "undo ran");
    assert!(fx.p("undone").exists(), "undo ran");
    let log = fx.murmel_log();
    assert!(log.starts_with("add\n-p\nclaude.setup\n"), "{log}");
    assert!(log.contains("harness-loop rolled back"), "{log}");
    let st = fx.run(&["ship", "status"]);
    assert!(String::from_utf8_lossy(&st.stdout).starts_with("free"));
    fx.verify();
}

#[test]
fn ship_start_without_undo_is_refused() {
    let fx = setup();
    let d1 = dummy1(&fx);
    write_plan(&fx, &d1, 5, json!({"undo": ""}));
    let o = fx.run(&["gate", "cycle"]);
    assert!(o.status.success(), "{}", out(&o));
    let o = fx.run(&[
        "ship",
        "start",
        "--candidate",
        &d1.display().to_string(),
        "--allow-dry-gate",
    ]);
    assert_eq!(o.status.code(), Some(3), "{}", out(&o));
    assert!(String::from_utf8_lossy(&o.stderr).contains("no_undo"));
    assert_eq!(fx.kind("ship_refused")[0]["rule"], "no_undo");
    assert!(fx.kind("ship_start").is_empty());
    fx.verify();
}

#[test]
fn a_dry_gate_promote_does_not_ship_without_the_flag() {
    let fx = setup();
    let d1 = dummy1(&fx);
    write_plan(&fx, &d1, 5, json!({}));
    let o = fx.run(&["gate", "cycle", "--ship"]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("refused dry_gate"),
        "{}",
        out(&o)
    );
    assert_eq!(fx.kind("ship_refused")[0]["rule"], "dry_gate");
    assert!(fx.kind("ship_start").is_empty());
}

/// The ship finds the candidate folder by the id in candidate.json, also
/// when the folder has another name.
#[test]
fn ship_finds_a_candidate_folder_by_its_id() {
    let fx = setup();
    let d1 = dummy1(&fx);
    let renamed = fx.cands().join("renamed-folder");
    fs::rename(&d1, &renamed).unwrap();
    write_plan(&fx, &renamed, 5, json!({}));
    let o = fx.run(&["gate", "cycle", "--ship", "--allow-dry-gate"]);
    assert!(o.status.success(), "{}", out(&o));
    let st = fx.kind("ship_start");
    assert_eq!(st.len(), 1, "{}", out(&o));
    assert!(st[0]["plan_path"]
        .as_str()
        .unwrap()
        .ends_with("renamed-folder/ship.json"));
}

#[test]
fn a_promoted_candidate_with_no_plan_is_refused_and_logged() {
    let fx = setup();
    let o = fx.run(&["gate", "cycle", "--ship", "--allow-dry-gate"]);
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(fx.kind("ship_refused")[0]["rule"], "no_plan");
}

#[test]
fn a_writing_candidate_runs_as_a_dry_run_and_its_switch_goes_to_tony() {
    let fx = setup();
    let d1 = dummy1(&fx);
    write_plan(
        &fx,
        &d1,
        3,
        json!({"new": [fx.s("bin/new-writes")], "effects": ["writes"], "dry_args": ["--dry-run"]}),
    );
    let o = fx.run(&[
        "ship",
        "start",
        "--candidate",
        &d1.display().to_string(),
        "--allow-dry-gate",
    ]);
    // no gate decision yet: refused
    assert_eq!(o.status.code(), Some(3), "{}", out(&o));
    assert!(fx.run(&["gate", "cycle"]).status.success());
    let o = fx.run(&[
        "ship",
        "start",
        "--candidate",
        &d1.display().to_string(),
        "--allow-dry-gate",
    ]);
    assert!(o.status.success(), "{}", out(&o));
    let o = fx.run_in(&["ship", "feed"], Some(&lines("x", 5, 0)));
    assert!(o.status.success(), "{}", out(&o));
    assert!(
        !fx.p("written.txt").exists(),
        "the new version never wrote for real"
    );
    let pairs = fx.kind("shadow_pair");
    assert_eq!(pairs.len(), 3, "the ship ends at the switch");
    assert!(pairs
        .iter()
        .all(|p| p["new_mode"] == "dry_args" && p["new_ok"] == true));
    let t = fx.kind("ship_tony");
    assert_eq!(t[0]["stage"], "switch");
    assert_eq!(t[0]["queued_id"], "stub-7");
    assert!(
        fx.murmel_log().starts_with("cmd\nadd\ntouch "),
        "{}",
        fx.murmel_log()
    );
    assert!(!fx.p("live-is-new").exists(), "apply never ran");
    assert!(fx.kind("ship_switch").is_empty());
}

#[test]
fn a_sending_candidate_with_no_dry_args_never_runs() {
    let fx = setup();
    let d1 = dummy1(&fx);
    write_plan(
        &fx,
        &d1,
        10,
        json!({"new": [fx.s("bin/new-writes")], "effects": ["sends"]}),
    );
    assert!(fx.run(&["gate", "cycle"]).status.success());
    let o = fx.run(&[
        "ship",
        "start",
        "--candidate",
        &d1.display().to_string(),
        "--allow-dry-gate",
    ]);
    assert!(o.status.success(), "{}", out(&o));
    let o = fx.run_in(&["ship", "feed"], Some(&lines("x", 4, 0)));
    assert!(o.status.success(), "{}", out(&o));
    assert!(!fx.p("written.txt").exists());
    assert!(fx
        .kind("shadow_pair")
        .iter()
        .all(|p| p["new_mode"] == "log_only" && p["new_ok"].is_null()));
}

#[test]
fn a_claude_md_candidate_is_queued_for_tony_and_never_applied() {
    let fx = setup();
    let d1 = dummy1(&fx);
    write_plan(&fx, &d1, 5, json!({"targets": ["~/.claude/CLAUDE.md"]}));
    assert!(fx.run(&["gate", "cycle"]).status.success());
    let o = fx.run(&[
        "ship",
        "start",
        "--candidate",
        &d1.display().to_string(),
        "--allow-dry-gate",
    ]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(String::from_utf8_lossy(&o.stdout).starts_with("queued for Tony: stub-7"));
    assert_eq!(fx.kind("ship_tony")[0]["rule"], "claude_md");
    assert!(fx.kind("ship_start").is_empty());
    assert!(!fx.p("live-is-new").exists());
    assert!(!fx.p("home/.claude").exists(), "home untouched");
}

#[test]
fn only_one_ship_at_a_time_and_a_regression_stops_the_shadow() {
    let fx = setup();
    let d1 = dummy1(&fx);
    write_plan(&fx, &d1, 50, json!({}));
    assert!(fx
        .run(&["gate", "cycle", "--ship", "--allow-dry-gate"])
        .status
        .success());
    assert_eq!(fx.kind("ship_start").len(), 1);
    // the same candidate again: the slot is taken
    let o = fx.run(&[
        "ship",
        "start",
        "--candidate",
        &d1.display().to_string(),
        "--allow-dry-gate",
    ]);
    assert_eq!(o.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&o.stderr).contains("slot_taken"));
    // a rare input in shadow: new fails where old passed
    let o = fx.run_in(&["ship", "feed"], Some("a\nrare b\nc\n"));
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "old a\nold rare b\n");
    assert_eq!(fx.kind("shadow_abort").len(), 1);
    assert!(!fx.p("live-is-new").exists());
    let o = fx.run_in(&["ship", "feed"], Some("d\n"));
    assert_eq!(o.status.code(), Some(1), "nothing in shadow");
}

#[test]
fn observe_and_clear_commands() {
    let fx = setup();
    let d1 = dummy1(&fx);
    write_plan(&fx, &d1, 1, json!({"undo": "false"}));
    assert!(fx
        .run(&["gate", "cycle", "--ship", "--allow-dry-gate"])
        .status
        .success());
    assert!(fx.run_in(&["ship", "feed"], Some("a\n")).status.success());
    let ev: String = (0..100).map(|_| "{\"ok\": false}\n").collect();
    fs::write(fx.p("events.jsonl"), ev).unwrap();
    let o = fx.run(&["ship", "observe", "--events", &fx.s("events.jsonl")]);
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(fx.kind("rollback")[0]["undo_ok"], false);
    let st = fx.run(&["ship", "status"]);
    assert!(String::from_utf8_lossy(&st.stdout).starts_with("blocked"));
    let o = fx.run(&["ship", "clear", "--note", "checked"]);
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(fx.kind("ship_clear").len(), 1);
    fs::write(fx.p("bad.jsonl"), "{\"x\": 1}\n").unwrap();
    let o = fx.run(&["ship", "observe", "--events", &fx.s("bad.jsonl")]);
    assert_eq!(o.status.code(), Some(1));
    fx.verify();
}

/// Session transcripts: `hit` of `n` sessions have one failed rsync call
/// at `ts`; the others have one plain turn.
fn sessions(dir: &Path, tag: &str, n: usize, hit: usize, ts: i64) {
    fs::create_dir_all(dir).unwrap();
    let at = harness_loop::util::iso(ts);
    let at2 = harness_loop::util::iso(ts + 5);
    for i in 0..n {
        let s = format!("{tag}{i:04}-0000-4000-8000-000000000000");
        let mut t = String::new();
        if i < hit {
            t += &json!({"type":"assistant","timestamp":at,"sessionId":s,
                "message":{"id":format!("m{s}"),"usage":{"input_tokens":10,"output_tokens":1},
                "content":[{"type":"tool_use","id":format!("t{s}"),"name":"Bash","input":{"command":"rsync -a x y"}}]}})
                .to_string();
            t += "\n";
            t += &json!({"type":"user","timestamp":at2,"sessionId":s,
                "message":{"content":[{"type":"tool_result","tool_use_id":format!("t{s}"),"is_error":true,
                "content":"Exit code 127 zsh: command not found: rsync"}]}})
                .to_string();
            t += "\n";
        }
        t += &json!({"type":"assistant","timestamp":at2,"sessionId":s,
            "message":{"id":format!("n{s}"),"usage":{"input_tokens":10,"output_tokens":1},"content":[]}})
            .to_string();
        t += "\n";
        fs::write(dir.join(format!("{s}.jsonl")), t).unwrap();
    }
}

/// Watch from capture metrics: nightly capture runs on a sandbox, fed into
/// the watch with `ship observe --from-capture`. A rise of the class after
/// the switch runs the undo and opens a task.
#[test]
fn a_capture_run_with_a_rise_in_the_class_triggers_rollback() {
    let fx = setup();
    let now = harness_loop::util::now_epoch();
    // the class that capture gives to the rsync failure
    sessions(&fx.p("probe"), "f", 1, 1, now);
    let class = harness_loop::transcript::scan_file(
        &fx.p("probe/f0000-0000-4000-8000-000000000000.jsonl"),
        "",
    )
    .unwrap()[0]
        .key
        .clone();
    let capture = |projects: &str, at: i64| {
        let o = fx.run(&[
            "capture",
            "--projects",
            &fx.s(projects),
            "--days",
            "1",
            "--now",
            &at.to_string(),
            "--no-murmel",
            "--no-cmd",
            "--no-router",
        ]);
        assert!(o.status.success(), "{}", out(&o));
    };
    // the night before: 5 of 100 sessions hit the class
    sessions(&fx.p("nights/1"), "a", 100, 5, now - 7200);
    capture("nights/1", now - 3600);
    let d1 = dummy1(&fx);
    write_plan(&fx, &d1, 5, json!({"watch_class": class}));
    let o = fx.run(&["gate", "cycle", "--ship", "--allow-dry-gate"]);
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(fx.kind("ship_start").len(), 1, "{}", out(&o));
    // the run of the night before fills the pre-switch window
    let o = fx.run(&["ship", "observe", "--from-capture"]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("1 pre-switch (100 events), 0 watch"),
        "{}",
        out(&o)
    );
    let o = fx.run_in(&["ship", "feed"], Some(&lines("s", 5, 0)));
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(fx.kind("ship_switch").len(), 1);
    assert!(fx.p("live-is-new").exists());
    // the next night: 40 of 100 sessions hit the class
    sessions(&fx.p("nights/2"), "b", 100, 40, now - 60);
    capture("nights/2", now + 60);
    let o = fx.run(&["ship", "observe", "--from-capture"]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("ship ended: rollback"),
        "{}",
        out(&o)
    );
    let w = &fx.kind("watch_check")[0];
    assert_eq!(w["metric"], class.as_str());
    assert_eq!(w["pre_n"], 100);
    assert_eq!(w["pre_fail"], 5);
    assert_eq!(w["post_n"], 100);
    assert_eq!(w["post_fail"], 40);
    assert_eq!(w["drop"], true);
    let rb = &fx.kind("rollback")[0];
    assert_eq!(rb["undo_ok"], true);
    assert_eq!(rb["task"], "stub-7");
    assert!(!fx.p("live-is-new").exists());
    assert!(fx.p("undone").exists());
    assert!(fx.murmel_log().contains("harness-loop rolled back"));
    // the run records carry the session count
    let runs = fx.kind("run");
    assert_eq!(
        runs.last().unwrap()["sources"]["transcripts"]["sessions"],
        100
    );
    // with the slot free, the nightly call is a no-op
    let o = fx.run(&["ship", "observe", "--from-capture"]);
    assert!(o.status.success());
    assert!(String::from_utf8_lossy(&o.stdout).starts_with("free"));
    fx.verify();
}

/// A steady class after the switch: no rollback, the ship stays in watch.
#[test]
fn a_steady_class_in_capture_runs_keeps_the_ship() {
    let fx = setup();
    let now = harness_loop::util::now_epoch();
    sessions(&fx.p("probe"), "f", 1, 1, now);
    let class = harness_loop::transcript::scan_file(
        &fx.p("probe/f0000-0000-4000-8000-000000000000.jsonl"),
        "",
    )
    .unwrap()[0]
        .key
        .clone();
    let d1 = dummy1(&fx);
    write_plan(&fx, &d1, 3, json!({"watch_class": class}));
    sessions(&fx.p("nights/1"), "a", 100, 10, now - 7200);
    let cap = |p: &str, at: i64| {
        let o = fx.run(&[
            "capture",
            "--projects",
            &fx.s(p),
            "--days",
            "1",
            "--now",
            &at.to_string(),
            "--no-murmel",
            "--no-cmd",
            "--no-router",
        ]);
        assert!(o.status.success(), "{}", out(&o));
    };
    cap("nights/1", now - 3600);
    assert!(fx
        .run(&["gate", "cycle", "--ship", "--allow-dry-gate"])
        .status
        .success());
    assert!(fx
        .run_in(&["ship", "feed"], Some(&lines("s", 3, 0)))
        .status
        .success());
    assert_eq!(fx.kind("ship_switch").len(), 1);
    sessions(&fx.p("nights/2"), "b", 100, 11, now - 60);
    cap("nights/2", now + 60);
    // one call backfills the pre window and then watches
    let o = fx.run(&["ship", "observe", "--from-capture"]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(String::from_utf8_lossy(&o.stdout).contains("1 pre-switch (100 events), 1 watch"));
    let w = &fx.kind("watch_check")[0];
    assert_eq!(
        (w["pre_fail"].as_u64(), w["post_fail"].as_u64()),
        (Some(10), Some(11))
    );
    assert_eq!(w["drop"], false);
    assert!(fx.kind("rollback").is_empty());
    assert!(fx.p("live-is-new").exists());
    let o = fx.run(&["ship", "status"]);
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("watch"),
        "{}",
        out(&o)
    );
}
