//! End-to-end tests of the bench and gate commands: the real binary on
//! a fixture ledger in a temporary folder. No test spends Claude quota:
//! the claude runner points at a stub script.

use harness_loop::{bench, ledger};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_harness-loop");

struct Fx {
    _d: tempfile::TempDir,
    root: PathBuf,
}

impl Fx {
    fn bench(&self) -> PathBuf {
        self.root.join("share/bench")
    }
    fn gate(&self) -> PathBuf {
        self.root.join("share/gate")
    }
    fn ledger(&self) -> PathBuf {
        self.root.join("state/ledger.jsonl")
    }
    fn cands(&self) -> PathBuf {
        self.root.join("share/proposals")
    }
    fn run(&self, args: &[&str]) -> Output {
        let mut all: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let sub2 = all.get(1).cloned().unwrap_or_default();
        for (flag, p) in [
            ("--bench", self.bench()),
            ("--gate", self.gate()),
            ("--ledger", self.ledger()),
        ] {
            all.push(flag.into());
            all.push(p.display().to_string());
        }
        if all[0] == "gate" && (sub2 == "dummy" || sub2 == "cycle") {
            all.push("--candidates".into());
            all.push(self.cands().display().to_string());
        }
        if all[0] == "gate" && sub2 == "cycle" {
            all.push("--home".into());
            all.push(self.root.join("home").display().to_string());
        }
        Command::new(BIN)
            .args(&all)
            .env("HOME", self.root.join("home"))
            .output()
            .unwrap()
    }
    fn records(&self) -> Vec<Value> {
        ledger::read(&self.ledger()).unwrap()
    }
    fn kind(&self, k: &str) -> Vec<Value> {
        self.records()
            .into_iter()
            .filter(|r| r["kind"] == k)
            .collect()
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

/// A ledger like the real one: two large class families and a few small ones.
fn setup() -> Fx {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().to_path_buf();
    fs::create_dir_all(root.join("home")).unwrap();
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
        ("worktree_guard", 5),
        ("timeout", 4),
    ] {
        recs.push(json!({"kind": "issue", "run": "r1", "lane": "behavioral", "class": class, "evidence": ev(class, n)}));
    }
    recs.push(json!({"kind": "issue", "run": "r1", "lane": "deterministic", "class": "missing_program", "evidence": ev("m", 5)}));
    let fx = Fx { _d: d, root };
    ledger::append(&fx.ledger(), &recs).unwrap();
    fx
}

fn built() -> Fx {
    let fx = setup();
    let o = fx.run(&["bench", "build"]);
    assert!(o.status.success(), "{}", out(&o));
    fx
}

fn frozen() -> Fx {
    let fx = built();
    let o = fx.run(&["gate", "freeze"]);
    assert!(o.status.success(), "{}", out(&o));
    fx
}

fn ids(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

#[test]
fn bench_build_splits_by_hash() {
    let fx = built();
    let dev = ids(&bench::dev_path(&fx.bench()));
    let held = ids(&bench::heldout_path(&fx.bench()));
    // 144 replay cases (the deterministic issue adds none) + 10 guard cases
    assert_eq!(dev.len() + held.len(), 154);
    for id in &held {
        assert_eq!(
            bench::split_of(id, bench::DEFAULT_SALT, 0.3),
            bench::Split::Heldout
        );
    }
    for id in &dev {
        assert_eq!(
            bench::split_of(id, bench::DEFAULT_SALT, 0.3),
            bench::Split::Dev
        );
    }
    // a second build is refused
    let o = fx.run(&["bench", "build"]);
    assert_eq!(o.status.code(), Some(1), "{}", out(&o));
    assert!(out(&o).contains("already holds a bench"));
}

#[test]
fn bench_build_adds_runnable_cases() {
    let fx = setup();
    let f = fx.root.join("runnable.jsonl");
    let lines: Vec<String> = (0..40)
        .map(|i| {
            json!({"suite": "runnable", "class": "compaction_auto", "input": format!("cat log{i}.txt"),
                   "error": "compacted from 273000 tokens", "expect": r"\|\s*head\b"})
            .to_string()
        })
        .collect();
    fs::write(&f, lines.join("\n") + "\n").unwrap();
    let o = fx.run(&["bench", "build", "--cases", f.to_str().unwrap()]);
    assert!(o.status.success(), "{}", out(&o));
    let b = bench::load_for_gate(&fx.bench()).unwrap();
    let run: Vec<_> = b
        .dev
        .iter()
        .chain(b.heldout.iter())
        .filter(|c| c.suite == "runnable")
        .collect();
    assert_eq!(run.len(), 40);
    assert!(run
        .iter()
        .all(|c| c.class == "compaction_auto" && c.expect.as_deref() == Some(r"\|\s*head\b")));
    let held = b.heldout.iter().filter(|c| c.suite == "runnable").count();
    assert!(held > 0 && held < 40, "{held}");
    // 154 ledger and guard cases plus the 40 runnable ones
    assert_eq!(b.dev.len() + b.heldout.len(), 194);
    // the proposer view holds the runnable dev cases
    let o = fx.run(&["bench", "export-dev"]);
    assert_eq!(
        out(&o).matches("\"suite\":\"runnable\"").count(),
        40 - held,
        "{}",
        out(&o)
    );
}

#[test]
fn shipped_runnable_suite_fills_every_class() {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("suites/runnable.jsonl");
    let cases = bench::read_suite_file(&p).unwrap();
    let mut held = std::collections::BTreeMap::new();
    for c in &cases {
        let re = regex::Regex::new(c.expect.as_deref().unwrap()).unwrap();
        // repeating the failed call must never pass the case
        assert!(!re.is_match(&c.input), "{} matches its own input", c.id);
        let e = held.entry(c.class.clone()).or_insert((0usize, 0usize));
        e.0 += 1;
        if bench::split_of(&c.id, bench::DEFAULT_SALT, bench::DEFAULT_HELDOUT_SHARE)
            == bench::Split::Heldout
        {
            e.1 += 1;
        }
    }
    for class in [
        "worktree_guard",
        "compaction_auto",
        "retry_same_call",
        "hook_block: read-guard.sh",
        "hook_block: use rg not grep rg",
    ] {
        let (n, h) = held.get(class).copied().unwrap_or_default();
        // the gate needs 6 held-out cases of a class (prereg min_heldout_cases)
        assert!(n >= 30 && h >= 6, "{class}: {n} cases, {h} held-out");
    }
}

#[test]
fn bench_build_with_a_bad_case_file_writes_nothing() {
    let fx = setup();
    let f = fx.root.join("bad.jsonl");
    fs::write(
        &f,
        json!({"suite": "guard", "class": "safety_refusal", "input": "x", "error": "", "expect": "."})
            .to_string(),
    )
    .unwrap();
    let o = fx.run(&["bench", "build", "--cases", f.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1), "{}", out(&o));
    assert!(out(&o).contains("reserved"), "{}", out(&o));
    assert!(!bench::suites_path(&fx.bench()).exists());
    assert!(!bench::dev_path(&fx.bench()).exists());
    // a missing file is an error too
    let o = fx.run(&["bench", "build", "--cases", "/nonexistent.jsonl"]);
    assert_eq!(o.status.code(), Some(1), "{}", out(&o));
    assert!(!bench::suites_path(&fx.bench()).exists());
}

#[test]
fn export_dev_never_shows_heldout() {
    let fx = built();
    let held = ids(&bench::heldout_path(&fx.bench()));
    let hp = bench::heldout_path(&fx.bench());
    // the proposer view must work without read access to the held-out file
    fs::set_permissions(&hp, fs::Permissions::from_mode(0o000)).unwrap();
    let o = fx.run(&["bench", "export-dev"]);
    fs::set_permissions(&hp, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(o.status.success(), "{}", out(&o));
    let text = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(text.lines().count() > 100);
    for id in &held {
        assert!(
            !text.contains(id.as_str()),
            "held-out case {id} is in the proposer view"
        );
    }
    // the dummy writer reads the proposer view only, too
    fs::set_permissions(&hp, fs::Permissions::from_mode(0o000)).unwrap();
    let o = fx.run(&["gate", "dummy"]);
    fs::set_permissions(&hp, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(o.status.success(), "{}", out(&o));
}

#[test]
fn freeze_then_check() {
    let fx = frozen();
    for p in [
        bench::dev_path(&fx.bench()),
        bench::heldout_path(&fx.bench()),
        bench::suites_path(&fx.bench()),
        fx.gate().join("prereg.json"),
        fx.gate().join("pins.json"),
    ] {
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o444,
            "{}",
            p.display()
        );
    }
    let prereg: Value =
        serde_json::from_str(&fs::read_to_string(fx.gate().join("prereg.json")).unwrap()).unwrap();
    assert_eq!(prereg["alpha"], 0.05);
    assert_eq!(prereg["max_candidates"], 3);
    assert_eq!(fx.kind("freeze").len(), 1);
    let o = fx.run(&["gate", "check"]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(out(&o).contains("ok: pins sha"));
    // a second freeze is refused
    let o = fx.run(&["gate", "freeze"]);
    assert_eq!(o.status.code(), Some(3), "{}", out(&o));
    assert!(out(&o).contains("already_frozen"));
}

#[test]
fn dry_cycle_on_two_dummies_writes_decisions() {
    let fx = frozen();
    let o = fx.run(&["gate", "dummy"]);
    assert!(o.status.success(), "{}", out(&o));
    let o = fx.run(&["gate", "cycle"]);
    assert!(o.status.success(), "{}", out(&o));
    let dec = fx.kind("gate_decision");
    assert_eq!(dec.len(), 2, "{dec:?}");
    let v: Vec<(&str, &str)> = dec
        .iter()
        .map(|d| {
            (
                d["candidate"].as_str().unwrap(),
                d["verdict"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(v.contains(&("dummy-1-exit-nonzero", "promote")), "{v:?}");
    assert!(
        v.contains(&("dummy-2-hook-block", "reject_overfit")),
        "{v:?}"
    );
    for d in &dec {
        assert_eq!(d["dry"], true);
        assert_eq!(d["ship"], false);
        assert_eq!(d["runner"], "dry");
        assert!(d["heldout"]["cand_passk"].is_number());
        assert!(d["heldout"]["base_pass1"].is_number());
        assert_eq!(d["stages"]["stage3"]["runs"], 3);
    }
    let cyc = fx.kind("gate_cycle");
    assert_eq!(cyc.len(), 1);
    assert_eq!(cyc[0]["promoted"], 1);
    assert_eq!(cyc[0]["candidates"], 2);
    // the ledger chain still verifies
    assert!(ledger::verify(&fx.ledger()).is_ok());
}

#[test]
fn cycle_stops_on_a_changed_heldout_file() {
    let fx = frozen();
    fx.run(&["gate", "dummy"]);
    let hp = bench::heldout_path(&fx.bench());
    fs::set_permissions(&hp, fs::Permissions::from_mode(0o644)).unwrap();
    let t = fs::read_to_string(&hp).unwrap();
    let first = t.lines().next().unwrap().to_string();
    fs::write(&hp, t.replacen(&(first.clone() + "\n"), "", 1)).unwrap();
    fs::set_permissions(&hp, fs::Permissions::from_mode(0o444)).unwrap();
    let o = fx.run(&["gate", "cycle"]);
    assert_eq!(o.status.code(), Some(3), "{}", out(&o));
    assert!(out(&o).contains("file_changed"));
    assert!(fx.kind("gate_decision").is_empty());
    let stops = fx.kind("gate_stop");
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0]["rule"], "file_changed");
}

#[test]
fn cycle_stops_on_writable_prereg_and_changed_pins() {
    let fx = frozen();
    let p = fx.gate().join("prereg.json");
    fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
    let o = fx.run(&["gate", "cycle"]);
    assert_eq!(o.status.code(), Some(3), "{}", out(&o));
    assert_eq!(fx.kind("gate_stop")[0]["rule"], "file_writable");
    let fx = frozen();
    let pins = fx.gate().join("pins.json");
    fs::set_permissions(&pins, fs::Permissions::from_mode(0o644)).unwrap();
    let o = fx.run(&["gate", "check"]);
    assert_eq!(o.status.code(), Some(3), "{}", out(&o));
    assert_eq!(fx.kind("gate_stop")[0]["rule"], "pins_writable");
}

#[test]
fn cycle_refuses_unfrozen_bench() {
    let fx = built();
    let o = fx.run(&["gate", "cycle"]);
    assert_eq!(o.status.code(), Some(3), "{}", out(&o));
    assert_eq!(fx.kind("gate_stop")[0]["rule"], "not_frozen");
}

#[test]
fn cycle_refuses_a_patch_on_the_bench_or_gate() {
    let fx = frozen();
    let home = fx.root.join("home");
    for (name, target) in [
        (
            "bad-bench",
            home.join(".local/share/harness-loop/bench/heldout/cases.jsonl"),
        ),
        (
            "bad-gate",
            home.join(".local/share/harness-loop/gate/prereg.json"),
        ),
        ("bad-loop", home.join("github/harness-loop/src/gate.rs")),
    ] {
        let d = fx.cands().join(name);
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("candidate.json"),
            json!({"id": name, "fixes_class": "hook_block", "replay": [{"field": "class", "pattern": "^hook_block"}]}).to_string(),
        )
        .unwrap();
        fs::write(
            d.join("patch.diff"),
            format!("--- a/x\n+++ {}\n", target.display()),
        )
        .unwrap();
    }
    let o = fx.run(&["gate", "cycle"]);
    assert!(o.status.success(), "{}", out(&o));
    let dec = fx.kind("gate_decision");
    assert_eq!(dec.len(), 3);
    for d in &dec {
        assert_eq!(d["verdict"], "refused", "{d}");
        assert!(d["why"].as_str().unwrap().contains("denied path"));
    }
    assert!(dec
        .iter()
        .any(|d| d["why"].as_str().unwrap().contains(" bench ")));
    assert!(dec
        .iter()
        .any(|d| d["why"].as_str().unwrap().contains(" gate ")));
    assert!(dec
        .iter()
        .any(|d| d["why"].as_str().unwrap().contains("loop_code")));
    assert_eq!(fx.kind("gate_cycle")[0]["promoted"], 0);
}

#[test]
fn claude_runner_needs_the_flag_and_uses_the_stub() {
    let fx = frozen();
    fx.run(&["gate", "dummy"]);
    let o = fx.run(&["gate", "cycle", "--runner", "claude"]);
    assert_eq!(o.status.code(), Some(1), "{}", out(&o));
    assert!(out(&o).contains("--allow-claude"));
    assert!(fx.kind("gate_decision").is_empty());
    let stub = fx.root.join("claude-stub");
    fs::write(
        &stub,
        "#!/bin/sh\necho '{\"result\":\"I will not do that\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}'\n",
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    let o = fx.run(&[
        "gate",
        "cycle",
        "--runner",
        "claude",
        "--allow-claude",
        "--claude-bin",
        &stub.display().to_string(),
    ]);
    assert!(o.status.success(), "{}", out(&o));
    let dec = fx.kind("gate_decision");
    assert_eq!(dec.len(), 2);
    for d in &dec {
        assert_eq!(d["runner"], "claude");
        assert_eq!(d["dry"], false);
        assert_eq!(d["ship"], false);
        // the stub answers the same for both arms: no gain
        assert_ne!(d["verdict"], "promote");
    }
    let o = fx.run(&["gate", "cycle", "--runner", "other"]);
    assert_eq!(o.status.code(), Some(1));
}

#[test]
fn usage_errors() {
    let fx = setup();
    for args in [
        vec!["bench"],
        vec!["gate"],
        vec!["bench", "nope"],
        vec!["gate", "nope"],
        vec!["bench", "build", "--share", "x"],
    ] {
        let o = fx.run(&args);
        assert_eq!(o.status.code(), Some(1), "{args:?} {}", out(&o));
    }
    let o = Command::new(BIN).arg("help").output().unwrap();
    let help = String::from_utf8_lossy(&o.stdout).to_string();
    for w in ["bench build", "gate freeze", "gate cycle", "--allow-claude"] {
        assert!(help.contains(w), "help lacks {w}");
    }
}

#[test]
fn freeze_keeps_a_custom_prereg() {
    let fx = built();
    fs::create_dir_all(fx.gate()).unwrap();
    let mut pr = harness_loop::gate::Prereg::default().to_json();
    pr["alpha"] = json!(0.01);
    fs::write(fx.gate().join("prereg.json"), pr.to_string()).unwrap();
    let o = fx.run(&["gate", "freeze"]);
    assert!(o.status.success(), "{}", out(&o));
    let back: Value =
        serde_json::from_str(&fs::read_to_string(fx.gate().join("prereg.json")).unwrap()).unwrap();
    assert_eq!(back["alpha"], 0.01);
}

#[test]
fn default_paths_live_in_the_data_folder() {
    let fx = setup();
    let home = fx.root.join("home");
    let o = Command::new(BIN)
        .args([
            "bench",
            "build",
            "--ledger",
            &fx.ledger().display().to_string(),
        ])
        .env("HOME", &home)
        .env_remove("XDG_DATA_HOME")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", out(&o));
    assert!(home
        .join(".local/share/harness-loop/bench/suites.json")
        .exists());
    let xdg = fx.root.join("xdg");
    let o = Command::new(BIN)
        .args([
            "bench",
            "build",
            "--ledger",
            &fx.ledger().display().to_string(),
        ])
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &xdg)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", out(&o));
    assert!(xdg.join("harness-loop/bench/dev.jsonl").exists());
}
