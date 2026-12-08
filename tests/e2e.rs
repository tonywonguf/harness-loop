//! End-to-end tests: run the real binary on fixture data, as the timer does.

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_harness-loop");
/// 2026-12-04T12:00:00Z
const NOW: i64 = 1_796_385_600;

fn run(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .env("HOME", "/nonexistent-home")
        .output()
        .unwrap()
}

fn workdir() -> tempfile::TempDir {
    // Not under /tmp: the fast lane skips /tmp files as throwaway.
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

struct Fixture {
    _d: tempfile::TempDir,
    root: PathBuf,
    projects: PathBuf,
    murmel: PathBuf,
    trail: PathBuf,
    router: PathBuf,
    ledger: PathBuf,
    script: PathBuf,
}

fn line(v: Value) -> String {
    v.to_string() + "\n"
}

fn fixture() -> Fixture {
    let d = workdir();
    let root = d.path().to_path_buf();
    let projects = root.join("projects");
    fs::create_dir_all(projects.join("-home-u")).unwrap();
    fs::create_dir_all(projects.join("-home-u--claude-mem-observer-sessions")).unwrap();
    let script = root.join("work/tool.py");
    fs::create_dir_all(script.parent().unwrap()).unwrap();
    fs::write(
        &script,
        "import sys\n\ndef main():\n    return json.dumps(sys.argv)\n",
    )
    .unwrap();
    let tb = format!(
        "Exit code 1 Traceback (most recent call last):\n  File \"{}\", line 4, in main\nNameError: name 'json' is not defined",
        script.display()
    );
    let mut t = String::new();
    let a = |id: &str, ts: &str, tools: Value| {
        line(json!({"type":"assistant","timestamp":ts,"sessionId":"S1",
            "message":{"id":id,"usage":{"input_tokens":100,"output_tokens":10},"content":tools}}))
    };
    let r = |ts: &str, id: &str, text: &str| {
        line(json!({"type":"user","timestamp":ts,"sessionId":"S1",
            "message":{"content":[{"type":"tool_result","tool_use_id":id,"is_error":true,"content":text}]}}))
    };
    for i in 0..3 {
        let id = format!("t{i}");
        t += &a(
            &format!("m{i}a"),
            &format!("2026-12-03T10:0{i}:00Z"),
            json!([{"type":"tool_use","id":id,"name":"Bash","input":{"command":"export GH_TOKEN=ghp_0123456789abcdefghijABCDEFGHIJ; rsync -a x y"}}]),
        );
        t += &r(
            &format!("2026-12-03T10:0{i}:05Z"),
            &id,
            "Exit code 127 zsh: command not found: rsync",
        );
    }
    t += &a(
        "m9",
        "2026-12-03T11:00:00Z",
        json!([{"type":"tool_use","id":"py","name":"Bash","input":{"command":"python3 tool.py"}}]),
    );
    t += &r("2026-12-03T11:00:01Z", "py", &tb);
    t += &a("m10", "2026-12-03T11:00:30Z", json!([]));
    // an event before the window
    t += &a(
        "old",
        "2026-11-01T10:00:00Z",
        json!([{"type":"tool_use","id":"o","name":"Bash","input":{"command":"x"}}]),
    );
    t += &r(
        "2026-11-01T10:00:01Z",
        "o",
        "Exit code 127 zsh: command not found: oldtool",
    );
    fs::write(projects.join("-home-u/s1.jsonl"), t).unwrap();
    fs::write(
        projects.join("-home-u--claude-mem-observer-sessions/o.jsonl"),
        r("2026-12-03T10:00:00Z", "x", "Exit code 1 observer noise"),
    )
    .unwrap();
    let murmel = root.join("export.json");
    fs::write(&murmel, json!([{"uuid":"759622b0-aaaa","annotations":[
        {"entry":"20261203T100000Z","description":"T (session a): sent back by the user: tests missing, password=hunter22"}]}]).to_string()).unwrap();
    let trail = root.join("trail.json");
    fs::write(&trail, json!([
        {"id":"unoa0670","created":NOW - 3600,"status":"done","outcome":{"at":NOW,"exit":1},"decision":{"at":NOW - 60},"cmd":"make"},
        {"id":"owt1l4wh","created":NOW - 3600,"status":"done","outcome":{"at":NOW,"exit":0}}
    ]).to_string()).unwrap();
    let router = root.join("hook.jsonl");
    fs::write(
        &router,
        format!(
            "{{\"event\":\"deadline\",\"ms\":3001,\"ts\":{}}}\n{{{{bad\n",
            NOW - 100
        ),
    )
    .unwrap();
    let ledger = root.join("state/ledger.jsonl");
    Fixture {
        _d: d,
        root,
        projects,
        murmel,
        trail,
        router,
        ledger,
        script,
    }
}

fn capture(f: &Fixture, extra: &[&str]) -> Output {
    let now = NOW.to_string();
    let mut args = vec![
        "capture",
        "--projects",
        f.projects.to_str().unwrap(),
        "--murmel-export",
        f.murmel.to_str().unwrap(),
        "--cmd-trail",
        f.trail.to_str().unwrap(),
        "--router-log",
        f.router.to_str().unwrap(),
        "--ledger",
        f.ledger.to_str().unwrap(),
        "--now",
        &now,
        "--days",
        "7",
    ];
    args.extend_from_slice(extra);
    run(&args)
}

fn snapshot(paths: &[&Path]) -> Vec<(Vec<u8>, std::time::SystemTime)> {
    paths
        .iter()
        .map(|p| {
            (
                fs::read(p).unwrap(),
                fs::metadata(p).unwrap().modified().unwrap(),
            )
        })
        .collect()
}

fn records(p: &Path) -> Vec<Value> {
    fs::read_to_string(p)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn touch_now(f: &Fixture) {
    // Transcripts are picked by mtime; set it inside the window.
    let p = f.projects.join("-home-u/s1.jsonl");
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(NOW as u64 - 3600);
    fs::File::options()
        .write(true)
        .open(&p)
        .unwrap()
        .set_modified(t)
        .unwrap();
    let o = f
        .projects
        .join("-home-u--claude-mem-observer-sessions/o.jsonl");
    fs::File::options()
        .write(true)
        .open(&o)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

#[test]
fn capture_writes_a_verified_redacted_ledger_and_reads_sources_only() {
    let f = fixture();
    touch_now(&f);
    let s1 = f.projects.join("-home-u/s1.jsonl");
    let sources: Vec<&Path> = vec![&s1, &f.murmel, &f.trail, &f.router, &f.script];
    let before = snapshot(&sources);
    let out = capture(&f, &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(snapshot(&sources), before, "a source file changed");

    let text = fs::read_to_string(&f.ledger).unwrap();
    assert!(!text.contains("ghp_0123456789"), "token leaked");
    assert!(!text.contains("hunter22"), "password leaked");
    assert!(text.contains("[REDACTED]"));
    assert!(
        !text.contains("observer noise"),
        "observer sessions must be skipped"
    );
    assert!(!text.contains("oldtool"), "old events must be dropped");

    let recs = records(&f.ledger);
    assert_eq!(recs[0]["kind"], "run");
    let class = |c: &str| recs.iter().find(|r| r["class"] == c).cloned();
    let rs = class("command_not_found: rsync").expect("rsync issue");
    assert_eq!(rs["count"], 3);
    assert_eq!(rs["promote"], true);
    assert_eq!(rs["lane"], "deterministic");
    assert!(rs["tokens"].as_f64().unwrap() > 0.0);
    assert!(rs["evidence"][0]["link"]
        .as_str()
        .unwrap()
        .contains("s1.jsonl:"));
    let se = class("script_error").expect("script error issue");
    assert!(se["evidence"][0]["error"]
        .as_str()
        .unwrap()
        .contains("NameError: name 'json'"));
    assert!(class("murmel_sent_back").is_some());
    assert_eq!(class("cmd_failed").unwrap()["count"], 1);
    assert!(class("router_deadline").is_some());
    assert!(class("router_log_bad_line").is_some());

    let v = run(&["verify", "--ledger", f.ledger.to_str().unwrap()]);
    assert!(v.status.success());
    assert!(String::from_utf8_lossy(&v.stdout).starts_with("ok: "));

    let rep = run(&["report", "--ledger", f.ledger.to_str().unwrap()]);
    assert!(String::from_utf8_lossy(&rep.stdout).contains("command_not_found: rsync"));

    // a second night appends; the chain still verifies
    let out = capture(&f, &[]);
    assert!(out.status.success());
    assert!(run(&["verify", "--ledger", f.ledger.to_str().unwrap()])
        .status
        .success());
    assert_eq!(
        records(&f.ledger)
            .iter()
            .filter(|r| r["kind"] == "run")
            .count(),
        2
    );
}

#[test]
fn dry_run_writes_nothing() {
    let f = fixture();
    touch_now(&f);
    let out = capture(&f, &["--dry-run"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("command_not_found: rsync"));
    assert!(!f.ledger.exists());
    assert!(!f.root.join("state").exists());
}

#[test]
fn tampered_ledger_is_detected_and_never_appended() {
    let f = fixture();
    touch_now(&f);
    assert!(capture(&f, &[]).status.success());
    let good = fs::read_to_string(&f.ledger).unwrap();

    // changed line
    fs::write(&f.ledger, good.replacen("\"count\":3", "\"count\":1", 1)).unwrap();
    let v = run(&["verify", "--ledger", f.ledger.to_str().unwrap()]);
    assert_eq!(v.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&v.stdout).starts_with("BROKEN"));
    let before = fs::read(&f.ledger).unwrap();
    let out = capture(&f, &[]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "capture must refuse a broken ledger"
    );
    assert_eq!(fs::read(&f.ledger).unwrap(), before);

    // removed last line
    let mut lines: Vec<&str> = good.lines().collect();
    lines.pop();
    fs::write(&f.ledger, lines.join("\n") + "\n").unwrap();
    assert_eq!(
        run(&["verify", "--ledger", f.ledger.to_str().unwrap()])
            .status
            .code(),
        Some(2)
    );

    // removed middle line
    let mut lines: Vec<&str> = good.lines().collect();
    lines.remove(1);
    fs::write(&f.ledger, lines.join("\n") + "\n").unwrap();
    assert_eq!(
        run(&["verify", "--ledger", f.ledger.to_str().unwrap()])
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn fast_lane_end_to_end() {
    let f = fixture();
    touch_now(&f);
    assert!(capture(&f, &[]).status.success());
    let cands = f.root.join("cands");
    let calls = f.root.join("calls.log");
    let stub = f.root.join("murmel");
    fs::write(&stub, format!(
        "#!/bin/sh\necho \"$1\" >> {}\n[ \"$1\" = add ] && echo '{{\"uuid\":\"bbbb1111-2222-3333-4444-555566667777\"}}'\nexit 0\n",
        calls.display()
    )).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    let script_before = fs::read(&f.script).unwrap();
    let args = [
        "fastlane",
        "--ledger",
        f.ledger.to_str().unwrap(),
        "--candidates",
        cands.to_str().unwrap(),
        "--open-tasks",
        "--scratch",
        // an empty item in the list is ignored (it must not match every path)
        "/nonexistent-scratch,",
        "--murmel-bin",
        stub.to_str().unwrap(),
    ];
    let out = run(&args);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("new"), "{stdout}");
    assert!(stdout.contains("add 'import json' to tool.py"), "{stdout}");
    assert_eq!(
        fs::read(&f.script).unwrap(),
        script_before,
        "the live file must not change"
    );

    // the python candidate: repro fails now, passes on a patched copy
    let dir = fs::read_dir(&cands)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            fs::read_to_string(p.join("candidate.json"))
                .unwrap()
                .contains("python_import")
        })
        .unwrap();
    let st = Command::new("sh")
        .arg(dir.join("repro.sh"))
        .arg(&f.script)
        .status()
        .unwrap();
    assert_eq!(st.code(), Some(1));
    let copy = f.root.join("copy.py");
    fs::copy(&f.script, &copy).unwrap();
    assert!(Command::new("patch")
        .arg("-s")
        .arg(&copy)
        .arg(dir.join("patch.diff"))
        .status()
        .unwrap()
        .success());
    assert_eq!(
        Command::new("sh")
            .arg(dir.join("repro.sh"))
            .arg(&copy)
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
    let meta: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("candidate.json")).unwrap()).unwrap();
    assert_eq!(meta["task"], "bbbb1111-2222-3333-4444-555566667777");

    let adds = || {
        fs::read_to_string(&calls)
            .unwrap_or_default()
            .lines()
            .filter(|l| *l == "add")
            .count()
    };
    let first = adds();
    assert!(first >= 1);
    // second run: duplicates only, no new task
    let out2 = run(&args);
    assert!(String::from_utf8_lossy(&out2.stdout).contains("duplicate"));
    assert_eq!(adds(), first, "a second run must not open a second task");
    // the decisions are in the ledger, and it still verifies
    assert!(run(&["verify", "--ledger", f.ledger.to_str().unwrap()])
        .status
        .success());
    assert!(records(&f.ledger)
        .iter()
        .any(|r| r["kind"] == "fastlane" && r["status"] == "new"));
}

#[test]
fn cli_errors() {
    assert_eq!(run(&[]).status.code(), Some(1));
    assert_eq!(run(&["nope"]).status.code(), Some(1));
    assert_eq!(run(&["capture", "--days"]).status.code(), Some(1));
    assert_eq!(run(&["capture", "--bogus"]).status.code(), Some(1));
    assert_eq!(run(&["capture", "--days", "x"]).status.code(), Some(1));
    // an unknown argument after a valid command line is refused
    let d = workdir();
    let l = d.path().join("l.jsonl");
    let ls = l.to_str().unwrap();
    assert!(run(&["verify", "--ledger", ls]).status.success());
    assert_eq!(
        run(&["verify", "--ledger", ls, "--bogus"]).status.code(),
        Some(1)
    );
    assert_eq!(run(&["report", "--ledger", ls, "x"]).status.code(), Some(1));
    assert!(run(&["help"]).status.success());
    assert!(String::from_utf8_lossy(&run(&["help"]).stdout).contains("fastlane"));
}

#[test]
fn since_last_starts_at_the_last_run() {
    let f = fixture();
    touch_now(&f);
    assert!(capture(&f, &[]).status.success());
    // the next night: nothing new happened since the last run
    let next = (NOW + 86_400).to_string();
    let out = run(&[
        "capture",
        "--projects",
        f.projects.to_str().unwrap(),
        "--murmel-export",
        f.murmel.to_str().unwrap(),
        "--cmd-trail",
        f.trail.to_str().unwrap(),
        "--router-log",
        f.router.to_str().unwrap(),
        "--ledger",
        f.ledger.to_str().unwrap(),
        "--now",
        &next,
        "--days",
        "7",
        "--since-last",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let recs = records(&f.ledger);
    let runs: Vec<&Value> = recs.iter().filter(|r| r["kind"] == "run").collect();
    assert_eq!(runs.len(), 2);
    assert_eq!(
        runs[1]["events"], 0,
        "events before the last run must not count twice"
    );
    assert_eq!(runs[1]["sources"]["cutoff"], "2026-12-04T12:00:00Z");
}

fn exe(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// With no source files given, capture runs `task export` and
/// `murmel cmd trail --json`, and writes to the ledger under HOME.
#[test]
fn default_sources_and_default_ledger() {
    let f = fixture();
    touch_now(&f);
    let bin = f.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    exe(
        &bin.join("task"),
        &format!("#!/bin/sh\ncat {}\n", f.murmel.display()),
    );
    exe(
        &bin.join("murmel"),
        &format!(
            "#!/bin/sh\n[ \"$1 $2 $3\" = 'cmd trail --json' ] || exit 9\ncat {}\n",
            f.trail.display()
        ),
    );
    let home = f.root.join("home");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let now = NOW.to_string();
    let out = Command::new(BIN)
        .args([
            "capture",
            "--projects",
            f.projects.to_str().unwrap(),
            "--router-log",
            f.router.to_str().unwrap(),
            "--now",
            &now,
            "--days",
            "7",
        ])
        .env("HOME", &home)
        .env_remove("XDG_STATE_HOME")
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ledger = home.join(".local/state/harness-loop/ledger.jsonl");
    let recs = records(&ledger);
    let has = |c: &str| recs.iter().any(|r| r["class"] == c);
    assert!(has("murmel_sent_back"), "task export was not read");
    assert!(has("cmd_failed"), "the command trail was not read");
}

#[test]
fn dry_run_ignores_a_broken_ledger() {
    let f = fixture();
    touch_now(&f);
    fs::create_dir_all(f.ledger.parent().unwrap()).unwrap();
    fs::write(&f.ledger, "not json\n").unwrap();
    let out = capture(&f, &["--dry-run"]);
    assert!(
        out.status.success(),
        "a dry run writes nothing, so it needs no ledger"
    );
    assert_eq!(fs::read_to_string(&f.ledger).unwrap(), "not json\n");
}

/// A transcript that did not change since the window start is not opened.
#[test]
fn unchanged_transcripts_are_skipped() {
    let f = fixture();
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(NOW as u64 - 30 * 86_400);
    fs::File::options()
        .write(true)
        .open(f.projects.join("-home-u/s1.jsonl"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    assert!(capture(&f, &[]).status.success());
    let recs = records(&f.ledger);
    assert!(!recs
        .iter()
        .any(|r| r["class"] == "command_not_found: rsync"));
}

/// --max-tasks limits new tasks; with no --open-tasks none is opened;
/// --no-log leaves the ledger as it was.
#[test]
fn fast_lane_task_limit_and_no_log() {
    let f = fixture();
    // a second script with a missing import: a second candidate on any
    // machine (a missing-program candidate depends on what is installed)
    let script2 = f.root.join("work/tool2.py");
    fs::write(&script2, "def main():\n    return os.getcwd()\n").unwrap();
    let tb2 = format!(
        "Exit code 1 Traceback (most recent call last):\n  File \"{}\", line 2, in main\nNameError: name 'os' is not defined",
        script2.display()
    );
    let mut t = String::new();
    t += &line(
        json!({"type":"assistant","timestamp":"2026-12-03T12:00:00Z","sessionId":"S2",
        "message":{"id":"zm0","usage":{"input_tokens":100,"output_tokens":10},
        "content":[{"type":"tool_use","id":"z0","name":"Bash","input":{"command":"python3 tool2.py"}}]}}),
    );
    t += &line(
        json!({"type":"user","timestamp":"2026-12-03T12:00:05Z","sessionId":"S2",
        "message":{"content":[{"type":"tool_result","tool_use_id":"z0","is_error":true,"content":tb2}]}}),
    );
    t += &line(
        json!({"type":"assistant","timestamp":"2026-12-03T12:00:30Z","sessionId":"S2",
        "message":{"id":"zm1","usage":{"input_tokens":100,"output_tokens":10},"content":[]}}),
    );
    fs::write(f.projects.join("-home-u/s2.jsonl"), t).unwrap();
    touch_now(&f);
    fs::File::options()
        .write(true)
        .open(f.projects.join("-home-u/s2.jsonl"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(NOW as u64 - 3600))
        .unwrap();
    assert!(capture(&f, &[]).status.success());
    let calls = f.root.join("calls.log");
    let stub = f.root.join("murmel");
    exe(&stub, &format!(
        "#!/bin/sh\necho \"$1\" >> {}\n[ \"$1\" = add ] && echo '{{\"uuid\":\"bbbb1111-2222-3333-4444-555566667777\"}}'\nexit 0\n",
        calls.display()
    ));
    let adds = || {
        fs::read_to_string(&calls)
            .unwrap_or_default()
            .lines()
            .filter(|l| *l == "add")
            .count()
    };
    let base = |cands: &Path| -> Vec<String> {
        [
            "fastlane",
            "--ledger",
            f.ledger.to_str().unwrap(),
            "--candidates",
            cands.to_str().unwrap(),
            "--scratch",
            "/nonexistent-scratch",
            "--murmel-bin",
            stub.to_str().unwrap(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    };
    let go = |args: Vec<String>| {
        let v: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let out = run(&v);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    // no --open-tasks, --no-log: candidates only, ledger unchanged
    let ledger_before = fs::read(&f.ledger).unwrap();
    let out = go([base(&f.root.join("c1")), vec!["--no-log".into()]].concat());
    assert!(out.matches("new ").count() >= 2, "{out}");
    assert_eq!(adds(), 0, "tasks opened without --open-tasks");
    assert_eq!(
        fs::read(&f.ledger).unwrap(),
        ledger_before,
        "--no-log wrote the ledger"
    );

    // --open-tasks --max-tasks 1: two new candidates, one task
    let out = go([
        base(&f.root.join("c2")),
        vec!["--open-tasks".into(), "--max-tasks".into(), "1".into()],
    ]
    .concat());
    assert!(out.matches("new ").count() >= 2, "{out}");
    assert_eq!(adds(), 1, "{out}");
}
