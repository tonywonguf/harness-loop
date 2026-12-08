//! End-to-end tests of the proposer: the real binary on a fixture ledger,
//! bench and home folder in a temporary folder. No test spends Claude
//! quota: the claude model points at a stub script.

use harness_loop::{bench, ledger};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_harness-loop");
const CLAUDE_MD: &str = "# rules\nline two\n";
const HOOK: &str = "#!/bin/sh\nexit 0\n";

struct Fx {
    _d: tempfile::TempDir,
    root: PathBuf,
}

impl Fx {
    fn p(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }
    fn home(&self) -> PathBuf {
        self.p("home")
    }
    fn ledger(&self) -> PathBuf {
        self.p("state/ledger.jsonl")
    }
    fn run(&self, args: &[&str]) -> Output {
        let mut all: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        for (flag, rel) in [
            ("--bench", "share/bench"),
            ("--gate", "share/gate"),
            ("--ledger", "state/ledger.jsonl"),
        ] {
            all.push(flag.into());
            all.push(self.p(rel).display().to_string());
        }
        if all[0] == "propose" || all[0] == "loop" {
            for (flag, rel) in [("--home", "home"), ("--queue-dir", "share/tony-queue")] {
                if !all.iter().any(|a| a == flag) {
                    all.push(flag.into());
                    all.push(self.p(rel).display().to_string());
                }
            }
            if !all.iter().any(|a| a == "--candidates") {
                all.push("--candidates".into());
                all.push(self.p("share/proposals").display().to_string());
            }
        }
        Command::new(BIN)
            .args(&all)
            .env("HOME", self.home())
            .output()
            .unwrap()
    }
    fn kind(&self, k: &str) -> Vec<Value> {
        ledger::read(&self.ledger())
            .unwrap()
            .into_iter()
            .filter(|r| r["kind"] == k)
            .collect()
    }
    fn verify(&self) {
        let o = self.run_plain(&["verify", "--ledger", &self.ledger().display().to_string()]);
        assert!(o.status.success(), "{}", out(&o));
    }
    fn run_plain(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .env("HOME", self.home())
            .output()
            .unwrap()
    }
    fn home_untouched(&self) {
        assert_eq!(
            fs::read_to_string(self.home().join(".claude/CLAUDE.md")).unwrap(),
            CLAUDE_MD
        );
        assert_eq!(
            fs::read_to_string(self.home().join(".claude/hooks/install-audit.sh")).unwrap(),
            HOOK
        );
        assert!(!self.home().join(".claude/skills").exists());
        assert!(!self.home().join(".local/share/kumodesu").exists());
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

/// Promoted classes, most frequent first: a Kumodesu hint class, a skill
/// class, a CLAUDE.md class, a safety-hook class and a small hint class.
fn setup() -> Fx {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().to_path_buf();
    let home = root.join("home");
    fs::create_dir_all(home.join(".claude/hooks")).unwrap();
    fs::write(home.join(".claude/CLAUDE.md"), CLAUDE_MD).unwrap();
    fs::write(home.join(".claude/hooks/install-audit.sh"), HOOK).unwrap();
    let ev = |pfx: &str, n: usize| -> Vec<Value> {
        (0..n)
            .map(|i| json!({"input": format!("{pfx} call {i}"), "error": format!("Exit code {}", i % 3 + 1)}))
            .collect()
    };
    let mut recs = vec![json!({"kind": "run", "run": "r1"})];
    for (class, count, n) in [
        ("exit_nonzero: ls (2)", 90, 50),
        ("worktree_guard", 80, 40),
        ("retry_same_call", 70, 20),
        ("hook_block: install audit this adds an", 60, 20),
        ("timeout", 50, 30),
        ("sleep_blocked", 40, 10),
    ] {
        recs.push(
            json!({"kind": "issue", "run": "r1", "lane": "behavioral", "class": class,
                         "count": count, "promote": true, "evidence": ev(class, n)}),
        );
    }
    recs.push(
        json!({"kind": "issue", "run": "r1", "lane": "behavioral", "class": "not_promoted",
                     "count": 999, "promote": false, "evidence": ev("np", 10)}),
    );
    let fx = Fx { _d: d, root };
    ledger::append(&fx.ledger(), &recs).unwrap();
    let o = fx.run(&["bench", "build"]);
    assert!(o.status.success(), "{}", out(&o));
    fx
}

fn frozen() -> Fx {
    let fx = setup();
    let o = fx.run(&["gate", "freeze"]);
    assert!(o.status.success(), "{}", out(&o));
    fx
}

fn cand_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("candidate.json").exists())
        .collect();
    v.sort();
    v
}

fn all_text(dir: &Path) -> String {
    let mut s = String::new();
    for d in cand_dirs(dir) {
        for e in fs::read_dir(d).unwrap().flatten() {
            s.push_str(&fs::read_to_string(e.path()).unwrap());
        }
    }
    s
}

fn heldout_ids(fx: &Fx) -> Vec<String> {
    let t = fs::read_to_string(bench::heldout_path(&fx.p("share/bench"))).unwrap();
    t.lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

#[test]
fn propose_writes_three_candidates_queues_claude_md_refuses_safety_hook() {
    let fx = setup();
    let o = fx.run(&["propose"]);
    assert!(o.status.success(), "{}", out(&o));
    let recs = fx.kind("proposal");
    let st: Vec<(&str, &str)> = recs
        .iter()
        .map(|r| (r["class"].as_str().unwrap(), r["status"].as_str().unwrap()))
        .collect();
    assert_eq!(
        st,
        vec![
            ("exit_nonzero: ls (2)", "written"),
            ("worktree_guard", "written"),
            ("retry_same_call", "queued_for_tony"),
            ("hook_block: install audit this adds an", "refused"),
            ("timeout", "written"),
        ]
    );
    let dirs = cand_dirs(&fx.p("share/proposals"));
    assert_eq!(dirs.len(), 3);
    for d in &dirs {
        let v: Value =
            serde_json::from_str(&fs::read_to_string(d.join("candidate.json")).unwrap()).unwrap();
        assert!(!v["fixes_class"].as_str().unwrap().is_empty());
        assert!(!v["cases"].as_array().unwrap().is_empty());
        assert!(["skill", "kumodesu_hint"].contains(&v["target"]["kind"].as_str().unwrap()));
    }
    let q = cand_dirs(&fx.p("share/tony-queue"));
    assert_eq!(q.len(), 1);
    assert!(fs::read_to_string(q[0].join("command.txt"))
        .unwrap()
        .starts_with("patch -d ~ -p1 --forward -i"));
    assert_eq!(
        recs[3]["detail"],
        "patch touches a denied path: hook_install_audit"
    );
    fx.home_untouched();
    fx.verify();
}

#[test]
fn propose_never_opens_the_heldout_file() {
    let fx = setup();
    let held = bench::heldout_path(&fx.p("share/bench"));
    let ids = heldout_ids(&fx);
    assert!(!ids.is_empty());
    fs::set_permissions(&held, fs::Permissions::from_mode(0o000)).unwrap();
    // the test means something only when the file cannot be read
    assert!(
        fs::read_to_string(&held).is_err(),
        "run the tests as a normal user"
    );
    let o = fx.run(&["propose"]);
    assert!(o.status.success(), "{}", out(&o));
    // the same through the export-dev file
    let e = fx.run(&["bench", "export-dev"]);
    assert!(e.status.success(), "{}", out(&e));
    let dev_file = fx.p("dev.jsonl");
    fs::write(&dev_file, &e.stdout).unwrap();
    let o2 = fx.run(&[
        "propose",
        "--dev-file",
        &dev_file.display().to_string(),
        "--candidates",
        &fx.p("share/p2").display().to_string(),
        "--no-log",
    ]);
    assert!(o2.status.success(), "{}", out(&o2));
    fs::set_permissions(&held, fs::Permissions::from_mode(0o444)).unwrap();
    let mut text = all_text(&fx.p("share/proposals"));
    text.push_str(&all_text(&fx.p("share/p2")));
    assert!(text.contains("\"cases\""));
    for id in heldout_ids(&fx) {
        assert!(!text.contains(&id), "held-out case {id} is in a candidate");
    }
    // ledger evidence of held-out cases never shows up either
    let held_inputs: Vec<String> = fs::read_to_string(&held)
        .unwrap()
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["input"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    for inp in held_inputs.iter().filter(|i| !i.is_empty()) {
        assert!(
            !text.contains(inp.as_str()),
            "held-out input {inp} is in a candidate"
        );
    }
}

#[test]
fn loop_runs_one_dry_cycle_from_proposal_to_gate_decision() {
    let fx = frozen();
    let o = fx.run(&["loop"]);
    assert!(o.status.success(), "{}", out(&o));
    let props: Vec<Value> = fx
        .kind("proposal")
        .into_iter()
        .filter(|r| r["status"] == "written")
        .collect();
    assert_eq!(props.len(), 3);
    let decisions = fx.kind("gate_decision");
    assert_eq!(decisions.len(), 3, "{}", out(&o));
    for p in &props {
        let d = decisions
            .iter()
            .find(|d| d["candidate"] == p["candidate"])
            .expect("a decision per written proposal");
        assert_eq!(d["dry"], true);
        assert_eq!(d["ship"], false);
        assert_ne!(d["verdict"], "refused");
    }
    let cyc = fx.kind("gate_cycle");
    assert_eq!(cyc.len(), 1);
    assert_eq!(cyc[0]["candidates"], 3);
    // the cycle folder is new and holds the 3 candidates
    let cycles: Vec<_> = fs::read_dir(fx.p("share/proposals"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(cycles.len(), 1);
    assert!(cycles[0]
        .file_name()
        .to_string_lossy()
        .starts_with("cycle-"));
    assert_eq!(cand_dirs(&cycles[0].path()).len(), 3);
    fx.home_untouched();
    fx.verify();
}

#[test]
fn loop_stops_before_proposing_when_a_pin_changed() {
    let fx = frozen();
    let prereg = fx.p("share/gate/prereg.json");
    fs::set_permissions(&prereg, fs::Permissions::from_mode(0o644)).unwrap();
    let o = fx.run(&["loop"]);
    assert_eq!(o.status.code(), Some(3), "{}", out(&o));
    assert!(fx.kind("proposal").is_empty());
    assert_eq!(fx.kind("gate_stop").len(), 1);
    assert!(!fx.p("share/proposals").exists());
}

#[test]
fn a_rejected_class_does_not_come_back_until_it_doubles() {
    let fx = setup();
    assert!(fx.run(&["propose", "--no-log"]).status.success());
    let o = fx.run(&[
        "propose",
        "--candidates",
        &fx.p("share/a").display().to_string(),
    ]);
    assert!(o.status.success(), "{}", out(&o));
    let o = fx.run(&[
        "propose",
        "--candidates",
        &fx.p("share/b").display().to_string(),
    ]);
    assert!(o.status.success(), "{}", out(&o));
    let second: Vec<Value> = fx
        .kind("proposal")
        .into_iter()
        .filter(|r| r["class"] == "hook_block: install audit this adds an")
        .collect();
    assert_eq!(second.len(), 2);
    assert_eq!(second[0]["status"], "refused");
    assert_eq!(second[1]["status"], "skipped_rejected");
    assert_eq!(second[1]["detail"], "rejected at count 60; needs 120");
    // the class doubles: it comes back (and is refused again)
    ledger::append(
        &fx.ledger(),
        &[json!({"kind": "issue", "run": "r2", "lane": "behavioral",
                 "class": "hook_block: install audit this adds an", "count": 60, "promote": true})],
    )
    .unwrap();
    let o = fx.run(&[
        "propose",
        "--candidates",
        &fx.p("share/c").display().to_string(),
    ]);
    assert!(o.status.success(), "{}", out(&o));
    let last = fx
        .kind("proposal")
        .into_iter()
        .rfind(|r| r["class"] == "hook_block: install audit this adds an")
        .unwrap();
    assert_eq!(last["status"], "refused");
    assert_eq!(last["count"], 120);
}

#[test]
fn claude_model_needs_the_flag_and_runs_only_the_stub() {
    let fx = setup();
    let o = fx.run(&["propose", "--model", "claude"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("needs --allow-claude"));
    assert!(fx.kind("proposal").is_empty());
    let o = fx.run(&["propose", "--model", "gpt"]);
    assert_eq!(o.status.code(), Some(1));

    let stub = fx.p("claude-stub");
    let args_log = fx.p("claude-args");
    fs::write(
        &stub,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$@" >> '{log}'
case "$4" in
  fable) printf '{{"result": "Plan text\\nTarget: skill"}}\n' ;;
  *) printf '{{"result": "{{\\"text\\": \\"Stub rule text\\", \\"replay\\": [{{\\"field\\": \\"class\\", \\"pattern\\": \\".\\"}}]}}"}}\n' ;;
esac
"#,
            log = args_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    let o = fx.run(&[
        "propose",
        "--model",
        "claude",
        "--allow-claude",
        "--claude-bin",
        &stub.display().to_string(),
        "--max",
        "1",
    ]);
    assert!(o.status.success(), "{}", out(&o));
    let log = fs::read_to_string(&args_log).unwrap();
    assert!(log.contains("--strict-mcp-config"));
    assert!(log.contains("--tools"));
    assert!(log.contains("fable") && log.contains("opus"));
    let recs = fx.kind("proposal");
    assert_eq!(recs[0]["status"], "written");
    assert_eq!(recs[0]["model"], "claude");
    let d = cand_dirs(&fx.p("share/proposals"));
    assert_eq!(d.len(), 1);
    assert_eq!(
        fs::read_to_string(d[0].join("text.md")).unwrap(),
        "Stub rule text\n"
    );
    let v: Value =
        serde_json::from_str(&fs::read_to_string(d[0].join("candidate.json")).unwrap()).unwrap();
    assert_eq!(v["target"]["kind"], "skill");
    fx.home_untouched();
}

#[test]
fn queue_flag_queues_the_claude_md_patch_with_murmel() {
    let fx = setup();
    let stub = fx.p("murmel-stub");
    let log = fx.p("murmel-args");
    fs::write(
        &stub,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\necho q-42\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    let o = fx.run(&[
        "propose",
        "--queue",
        "--murmel-bin",
        &stub.display().to_string(),
    ]);
    assert!(o.status.success(), "{}", out(&o));
    let args = fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = args.lines().collect();
    assert_eq!(&lines[..2], &["cmd", "add"]);
    assert!(lines[2].starts_with("patch -d ~ -p1 --forward -i '"));
    assert_eq!(lines[3], "--why");
    assert_eq!(
        lines.len(),
        5,
        "only the one CLAUDE.md patch is queued: {args}"
    );
    let q: Vec<Value> = fx
        .kind("proposal")
        .into_iter()
        .filter(|r| r["status"] == "queued_for_tony")
        .collect();
    assert_eq!(q[0]["queued_id"], "q-42");
    // a failing murmel leaves no queued id
    let bad = fx.p("murmel-bad");
    fs::write(&bad, "#!/bin/sh\necho q-99\nexit 1\n").unwrap();
    fs::set_permissions(&bad, fs::Permissions::from_mode(0o755)).unwrap();
    let o = fx.run(&[
        "propose",
        "--queue",
        "--murmel-bin",
        &bad.display().to_string(),
        "--candidates",
        &fx.p("share/y").display().to_string(),
        "--queue-dir",
        &fx.p("share/qy").display().to_string(),
    ]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(String::from_utf8_lossy(&o.stderr).contains("murmel cmd add failed"));
    let q: Vec<Value> = fx
        .kind("proposal")
        .into_iter()
        .filter(|r| r["status"] == "queued_for_tony")
        .collect();
    assert_eq!(q.len(), 2);
    assert_eq!(q[1]["queued_id"], Value::Null);
    // without --queue nothing calls murmel
    fs::remove_file(&log).unwrap();
    let o = fx.run(&[
        "propose",
        "--murmel-bin",
        &stub.display().to_string(),
        "--candidates",
        &fx.p("share/x").display().to_string(),
        "--queue-dir",
        &fx.p("share/qx").display().to_string(),
    ]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(!log.exists());
    fx.home_untouched();
}

/// loop --ship: the proposer writes a ship.json, so a promoted candidate
/// goes from the gate promote to shadow (no `no_plan` refusal), and the
/// shadow runs the probe commands of the plan on real inputs.
#[test]
fn loop_ship_goes_from_promote_to_shadow_with_the_written_plan() {
    let fx = frozen();
    let murmel = fx.p("murmel");
    fs::write(
        &murmel,
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\necho stub-1\n",
            fx.p("murmel.log").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&murmel, fs::Permissions::from_mode(0o755)).unwrap();
    let m = murmel.display().to_string();
    let o = fx.run(&[
        "loop",
        "--ship",
        "--allow-dry-gate",
        "--max",
        "1",
        "--murmel-bin",
        &m,
    ]);
    assert!(o.status.success(), "{}", out(&o));
    let promoted: Vec<Value> = fx
        .kind("gate_decision")
        .into_iter()
        .filter(|d| d["verdict"] == "promote")
        .collect();
    assert_eq!(promoted.len(), 1, "{}", out(&o));
    let id = promoted[0]["candidate"].as_str().unwrap();
    assert!(
        !fx.kind("ship_refused")
            .iter()
            .any(|r| r["rule"] == "no_plan"),
        "{}",
        out(&o)
    );
    assert!(fx.kind("ship_refused").is_empty(), "{}", out(&o));
    let starts = fx.kind("ship_start");
    assert_eq!(starts.len(), 1, "{}", out(&o));
    assert_eq!(starts[0]["candidate"], id);
    assert_eq!(starts[0]["switch_after"], 200);
    assert_eq!(starts[0]["dry_mode"], "real");
    let undo = starts[0]["undo"].as_str().unwrap();
    assert!(undo.starts_with("patch -d '"), "{undo}");
    assert!(undo.contains(" -R -E "), "{undo}");
    assert!(String::from_utf8_lossy(&o.stdout).contains("shadow"));
    // the shadow runs the probe of the plan: same input to old and new
    let inputs = fx.p("inputs.txt");
    fs::write(
        &inputs,
        "{\"class\": \"exit_nonzero: ls (2)\", \"input\": \"ls x\"}\nplain text event\n",
    )
    .unwrap();
    let o = fx.run_plain(&[
        "ship",
        "feed",
        "--inputs",
        &inputs.display().to_string(),
        "--ledger",
        &fx.ledger().display().to_string(),
        "--home",
        &fx.home().display().to_string(),
        "--murmel-bin",
        &m,
    ]);
    assert!(o.status.success(), "{}", out(&o));
    let pairs = fx.kind("shadow_pair");
    assert_eq!(pairs.len(), 2);
    for p in &pairs {
        assert_eq!(p["old_ok"], true, "{p}");
        assert_eq!(p["new_ok"], true, "{p}");
        assert_eq!(p["regression"], false, "{p}");
    }
    // only the old output is used
    let stdout = String::from_utf8_lossy(&o.stdout);
    assert_eq!(stdout.matches("old: no hint").count(), 2, "{stdout}");
    assert!(!stdout.contains("new:"), "{stdout}");
    // nothing was applied and murmel was not called
    fx.home_untouched();
    assert!(!fx.p("murmel.log").exists());
    fx.verify();
}

/// The probe command on its own: a false hint fails the new arm.
#[test]
fn probe_command_flags_a_false_hint() {
    let fx = setup();
    assert!(fx.run(&["propose", "--max", "1"]).status.success());
    let dir = cand_dirs(&fx.p("share/proposals")).remove(0);
    let d = dir.display().to_string();
    let probe = |arm: &str, input: &str| {
        let mut c = Command::new(BIN);
        c.args(["probe", "--candidate", &d, "--arm", arm])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        let mut ch = c.spawn().unwrap();
        use std::io::Write;
        ch.stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        ch.wait_with_output().unwrap()
    };
    // the dry model's replay pattern is the class: a JSON event of the class fires
    let own = "{\"class\": \"exit_nonzero: ls (2)\"}\n";
    let o = probe("new", own);
    assert!(o.status.success());
    assert_eq!(String::from_utf8_lossy(&o.stdout), "new: hint\n");
    let o = probe("old", own);
    assert!(o.status.success());
    assert_eq!(String::from_utf8_lossy(&o.stdout), "old: no hint\n");
    // plain text that matches the pattern, with no class: a hint, never false
    let o = probe("new", "exit_nonzero: ls (2) again\n");
    assert!(o.status.success());
    let o = Command::new(BIN)
        .args(["probe", "--candidate", &d, "--arm", "both"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
    let o = Command::new(BIN)
        .args(["probe", "--arm", "old"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
}
