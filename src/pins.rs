//! Airtight pins: freeze the bench, the held-out split, the prereg rule and
//! the gate code, and check them before each cycle.
//!
//! `freeze` makes every file in the bench and gate folders read only
//! (chmod 444), writes `gate/pins.json` with the sha256 of each file and of
//! the gate code, and appends a `freeze` record with the sha256 of
//! `pins.json` to the hash-chained ledger.
//!
//! `check` stops the cycle on any change: a missing, added, changed,
//! writable or linked file, a changed `pins.json`, or other gate code.

use crate::{bench, gate, ledger};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const PINS: &str = "pins.json";
pub const PREREG: &str = "prereg.json";

/// The gate code, built into the binary. A change to any of these files
/// changes `code_sha`, and the cycle stops until a human freezes again.
const GATE_CODE: &[(&str, &str)] = &[
    ("bench.rs", include_str!("bench.rs")),
    ("cycle.rs", include_str!("cycle.rs")),
    ("gate.rs", include_str!("gate.rs")),
    ("pins.rs", include_str!("pins.rs")),
    ("stats.rs", include_str!("stats.rs")),
];

pub fn sha_bytes(b: &[u8]) -> String {
    ledger::hex(&Sha256::digest(b))
}

pub fn code_sha() -> String {
    let mut h = Sha256::new();
    for (name, text) in GATE_CODE {
        h.update(name.as_bytes());
        h.update([0u8]);
        h.update(text.as_bytes());
        h.update([0u8]);
    }
    ledger::hex(&h.finalize())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub rule: &'static str,
    pub detail: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.rule, self.detail)
    }
}

fn refuse(rule: &'static str, detail: impl Into<String>) -> Refusal {
    Refusal {
        rule,
        detail: detail.into(),
    }
}

/// Every file under `dir`, sorted, as (label, path). The label is
/// `<prefix>/<relative path>`. Links are listed too (check refuses them).
fn list(dir: &Path, prefix: &str) -> Result<Vec<(String, PathBuf)>, String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).map_err(|e| format!("{}: {e}", d.display()))? {
            let e = e.map_err(|e| e.to_string())?;
            let p = e.path();
            let ft = e.file_type().map_err(|e| e.to_string())?;
            if ft.is_dir() {
                stack.push(p);
            } else {
                let rel = p
                    .strip_prefix(dir)
                    .expect("under dir")
                    .to_string_lossy()
                    .to_string();
                out.push((format!("{prefix}/{rel}"), p));
            }
        }
    }
    out.sort();
    Ok(out)
}

fn frozen_files(bench_dir: &Path, gate_dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let mut all = list(bench_dir, "bench")?;
    all.extend(
        list(gate_dir, "gate")?
            .into_iter()
            .filter(|(l, _)| l != &format!("gate/{PINS}")),
    );
    Ok(all)
}

/// The prereg rule, read and checked.
pub fn load_prereg(gate_dir: &Path) -> Result<gate::Prereg, String> {
    let t = fs::read_to_string(gate_dir.join(PREREG)).map_err(|e| format!("prereg: {e}"))?;
    let v: Value = serde_json::from_str(&t).map_err(|e| format!("prereg: {e}"))?;
    gate::Prereg::from_json(&v)
}

/// Freeze the bench and the gate folder. Refuses a second freeze.
pub fn freeze(
    bench_dir: &Path,
    gate_dir: &Path,
    ledger_path: &Path,
    code: &str,
    at: &str,
) -> Result<Value, Refusal> {
    let pins_path = gate_dir.join(PINS);
    if pins_path.exists() {
        return Err(refuse(
            "already_frozen",
            format!(
                "{} exists; a new freeze needs a human and new folders",
                pins_path.display()
            ),
        ));
    }
    bench::load_for_gate(bench_dir).map_err(|e| refuse("bad_bench", e))?;
    load_prereg(gate_dir).map_err(|e| refuse("bad_prereg", e))?;
    ledger::verify(ledger_path).map_err(|e| refuse("ledger_broken", e.to_string()))?;
    let files = frozen_files(bench_dir, gate_dir).map_err(|e| refuse("io", e))?;
    let mut pins = BTreeMap::new();
    for (label, p) in &files {
        let b = fs::read(p).map_err(|e| refuse("io", format!("{label}: {e}")))?;
        pins.insert(label.clone(), Value::from(sha_bytes(&b)));
    }
    let doc = json!({"frozen_at": at, "code_sha": code, "files": pins});
    let text = serde_json::to_string_pretty(&doc).expect("json") + "\n";
    fs::write(&pins_path, &text).map_err(|e| refuse("io", e.to_string()))?;
    for (_, p) in files
        .iter()
        .chain(std::iter::once(&(String::new(), pins_path.clone())))
    {
        fs::set_permissions(p, fs::Permissions::from_mode(0o444))
            .map_err(|e| refuse("io", e.to_string()))?;
    }
    let rec = json!({"kind": "freeze", "at": at, "pins_sha": sha_bytes(text.as_bytes()),
                     "code_sha": code, "files": files.len()});
    ledger::append(ledger_path, std::slice::from_ref(&rec))
        .map_err(|e| refuse("ledger_broken", e.to_string()))?;
    Ok(rec)
}

fn read_only(p: &Path, label: &str) -> Result<(), Refusal> {
    let m = fs::symlink_metadata(p).map_err(|_| refuse("file_missing", label.to_string()))?;
    if !m.file_type().is_file() {
        return Err(refuse("not_regular", label.to_string()));
    }
    if m.permissions().mode() & 0o222 != 0 {
        return Err(refuse("file_writable", label.to_string()));
    }
    Ok(())
}

/// Check every pin. Returns the sha256 of `pins.json` on success.
pub fn check(
    bench_dir: &Path,
    gate_dir: &Path,
    ledger_path: &Path,
    code: &str,
) -> Result<String, Refusal> {
    let pins_path = gate_dir.join(PINS);
    if !pins_path.exists() {
        return Err(refuse(
            "not_frozen",
            format!("{} is missing", pins_path.display()),
        ));
    }
    read_only(&pins_path, "gate/pins.json").map_err(|r| match r.rule {
        "file_writable" => refuse("pins_writable", r.detail),
        _ => refuse("pins_changed", r.detail),
    })?;
    let text = fs::read(&pins_path).map_err(|e| refuse("pins_changed", e.to_string()))?;
    let pins_sha = sha_bytes(&text);
    let recs = ledger::read(ledger_path).map_err(|e| refuse("ledger_broken", e.to_string()))?;
    let last = recs
        .iter()
        .rev()
        .find(|r| r["kind"] == "freeze")
        .ok_or_else(|| refuse("no_freeze_record", "the ledger has no freeze record"))?;
    if last["pins_sha"].as_str() != Some(pins_sha.as_str()) {
        return Err(refuse(
            "pins_changed",
            "pins.json does not match the last freeze record in the ledger",
        ));
    }
    let doc: Value =
        serde_json::from_slice(&text).map_err(|e| refuse("pins_changed", e.to_string()))?;
    if doc["code_sha"].as_str() != Some(code) || last["code_sha"].as_str() != Some(code) {
        return Err(refuse(
            "code_changed",
            "the gate code differs from the frozen gate code",
        ));
    }
    let want = doc["files"]
        .as_object()
        .ok_or_else(|| refuse("pins_changed", "pins.json has no files"))?;
    let have = frozen_files(bench_dir, gate_dir).map_err(|e| refuse("file_missing", e))?;
    for (label, _) in &have {
        if !want.contains_key(label) {
            return Err(refuse("file_added", label.clone()));
        }
    }
    for (label, sha) in want {
        let root = if label.starts_with("bench/") {
            bench_dir
        } else {
            gate_dir
        };
        let rel = label.split_once('/').map(|x| x.1).unwrap_or("");
        let p = root.join(rel);
        read_only(&p, label)?;
        let b = fs::read(&p).map_err(|_| refuse("file_missing", label.clone()))?;
        if Some(sha_bytes(&b).as_str()) != sha.as_str() {
            return Err(refuse("file_changed", label.clone()));
        }
    }
    Ok(pins_sha)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fx {
        _d: tempfile::TempDir,
        bench: PathBuf,
        gate: PathBuf,
        ledger: PathBuf,
    }

    fn setup() -> Fx {
        let d = tempfile::tempdir().unwrap();
        let bench_dir = d.path().join("bench");
        let gate_dir = d.path().join("gate");
        let ledger_path = d.path().join("state/ledger.jsonl");
        let cases: Vec<bench::Case> = (0..60)
            .map(|i| bench::Case::new("replay", "x", &format!("i{i}"), "e", None))
            .collect();
        bench::build(&bench_dir, &cases, "salt", 0.3).unwrap();
        fs::create_dir_all(&gate_dir).unwrap();
        fs::write(
            gate_dir.join(PREREG),
            gate::Prereg::default().to_json().to_string(),
        )
        .unwrap();
        ledger::append(&ledger_path, &[json!({"kind":"run","run":"r"})]).unwrap();
        Fx {
            _d: d,
            bench: bench_dir,
            gate: gate_dir,
            ledger: ledger_path,
        }
    }
    fn frozen() -> Fx {
        let f = setup();
        freeze(&f.bench, &f.gate, &f.ledger, "CODE", "2026-12-04T00:00:00Z").unwrap();
        f
    }
    fn chk(f: &Fx) -> Result<String, Refusal> {
        check(&f.bench, &f.gate, &f.ledger, "CODE")
    }
    fn rule(f: &Fx) -> &'static str {
        chk(f).unwrap_err().rule
    }
    fn writable(p: &Path) {
        fs::set_permissions(p, fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn freeze_makes_files_read_only_and_logs() {
        let f = frozen();
        for p in [
            bench::dev_path(&f.bench),
            bench::heldout_path(&f.bench),
            bench::suites_path(&f.bench),
            f.gate.join(PREREG),
            f.gate.join(PINS),
        ] {
            let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o444, "{}", p.display());
        }
        let recs = ledger::read(&f.ledger).unwrap();
        let last = recs.last().unwrap();
        assert_eq!(last["kind"], "freeze");
        assert_eq!(last["files"], 4);
        assert_eq!(last["code_sha"], "CODE");
        let doc: Value =
            serde_json::from_str(&fs::read_to_string(f.gate.join(PINS)).unwrap()).unwrap();
        assert_eq!(doc["files"].as_object().unwrap().len(), 4);
        assert!(doc["files"]["bench/heldout/cases.jsonl"].is_string());
        assert_eq!(chk(&f).unwrap(), last["pins_sha"].as_str().unwrap());
    }

    #[test]
    fn second_freeze_is_refused() {
        let f = frozen();
        let e = freeze(&f.bench, &f.gate, &f.ledger, "CODE", "t").unwrap_err();
        assert_eq!(e.rule, "already_frozen");
    }

    #[test]
    fn freeze_refuses_bad_inputs() {
        let f = setup();
        fs::write(f.gate.join(PREREG), "{}").unwrap();
        assert_eq!(
            freeze(&f.bench, &f.gate, &f.ledger, "C", "t")
                .unwrap_err()
                .rule,
            "bad_prereg"
        );
        let g = setup();
        fs::write(bench::suites_path(&g.bench), "{}").unwrap();
        assert_eq!(
            freeze(&g.bench, &g.gate, &g.ledger, "C", "t")
                .unwrap_err()
                .rule,
            "bad_bench"
        );
        let h = setup();
        fs::write(&h.ledger, "broken\n").unwrap();
        assert_eq!(
            freeze(&h.bench, &h.gate, &h.ledger, "C", "t")
                .unwrap_err()
                .rule,
            "ledger_broken"
        );
        assert!(!h.gate.join(PINS).exists());
    }

    #[test]
    fn stops_when_not_frozen() {
        let f = setup();
        assert_eq!(rule(&f), "not_frozen");
    }

    #[test]
    fn stops_on_changed_heldout_split() {
        let f = frozen();
        let p = bench::heldout_path(&f.bench);
        writable(&p);
        let mut t = fs::read_to_string(&p).unwrap();
        t.push('\n');
        fs::write(&p, t).unwrap();
        // still writable: that is found first
        assert_eq!(rule(&f), "file_writable");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o444)).unwrap();
        assert_eq!(rule(&f), "file_changed");
        assert_eq!(chk(&f).unwrap_err().detail, "bench/heldout/cases.jsonl");
    }

    #[test]
    fn stops_on_changed_prereg_and_dev() {
        for target in ["prereg", "dev", "suites"] {
            let f = frozen();
            let p = match target {
                "prereg" => f.gate.join(PREREG),
                "dev" => bench::dev_path(&f.bench),
                _ => bench::suites_path(&f.bench),
            };
            writable(&p);
            fs::write(&p, "{}").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o444)).unwrap();
            assert_eq!(rule(&f), "file_changed", "{target}");
        }
    }

    #[test]
    fn stops_on_writable_file_with_same_content() {
        let f = frozen();
        writable(&f.gate.join(PREREG));
        let e = chk(&f).unwrap_err();
        assert_eq!(
            (e.rule, e.detail.as_str()),
            ("file_writable", "gate/prereg.json")
        );
    }

    #[test]
    fn stops_on_removed_and_added_files() {
        let f = frozen();
        fs::remove_file(bench::dev_path(&f.bench)).unwrap();
        assert_eq!(rule(&f), "file_missing");
        let g = frozen();
        fs::write(g.bench.join("heldout/extra.jsonl"), "").unwrap();
        let e = chk(&g).unwrap_err();
        assert_eq!(
            (e.rule, e.detail.as_str()),
            ("file_added", "bench/heldout/extra.jsonl")
        );
        let h = frozen();
        fs::write(h.gate.join("override.json"), "").unwrap();
        assert_eq!(rule(&h), "file_added");
    }

    #[test]
    fn stops_on_a_link_in_place_of_a_file() {
        let f = frozen();
        let p = bench::dev_path(&f.bench);
        let copy = f.bench.parent().unwrap().join("copy.jsonl");
        fs::copy(&p, &copy).unwrap();
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o444)).unwrap();
        fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(&copy, &p).unwrap();
        assert_eq!(rule(&f), "not_regular");
    }

    #[test]
    fn stops_on_changed_pins() {
        let f = frozen();
        let p = f.gate.join(PINS);
        writable(&p);
        assert_eq!(rule(&f), "pins_writable");
        // rewrite pins to match a changed held-out file: the ledger record catches it
        let mut doc: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        doc["files"]["bench/heldout/cases.jsonl"] = json!("00");
        fs::write(&p, doc.to_string()).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o444)).unwrap();
        assert_eq!(rule(&f), "pins_changed");
        // pins replaced by a link
        let g = frozen();
        let q = g.gate.join(PINS);
        let copy = g.gate.parent().unwrap().join("p.json");
        fs::copy(&q, &copy).unwrap();
        fs::remove_file(&q).unwrap();
        std::os::unix::fs::symlink(&copy, &q).unwrap();
        assert_eq!(rule(&g), "pins_changed");
    }

    #[test]
    fn stops_on_other_gate_code() {
        let f = frozen();
        let e = check(&f.bench, &f.gate, &f.ledger, "OTHER").unwrap_err();
        assert_eq!(e.rule, "code_changed");
        // a later freeze record with the same pins but other code also stops
        let last = ledger::read(&f.ledger).unwrap().pop().unwrap();
        ledger::append(
            &f.ledger,
            &[json!({"kind": "freeze", "pins_sha": last["pins_sha"], "code_sha": "OTHER"})],
        )
        .unwrap();
        assert_eq!(rule(&f), "code_changed");
    }

    #[test]
    fn stops_on_broken_or_missing_freeze_record() {
        let f = frozen();
        fs::write(&f.ledger, "x\n").unwrap();
        assert_eq!(rule(&f), "ledger_broken");
        let g = frozen();
        // a fresh ledger with no freeze record
        fs::remove_file(&g.ledger).unwrap();
        fs::remove_file(ledger::head_path(&g.ledger)).unwrap();
        ledger::append(&g.ledger, &[json!({"kind":"run"})]).unwrap();
        assert_eq!(rule(&g), "no_freeze_record");
    }

    #[test]
    fn code_sha_is_stable_and_covers_the_gate() {
        assert_eq!(code_sha(), code_sha());
        assert_eq!(code_sha().len(), 64);
        let names: Vec<&str> = GATE_CODE.iter().map(|x| x.0).collect();
        assert_eq!(
            names,
            ["bench.rs", "cycle.rs", "gate.rs", "pins.rs", "stats.rs"]
        );
        assert!(GATE_CODE.iter().all(|x| !x.1.is_empty()));
        assert_eq!(
            sha_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn refusal_display() {
        assert_eq!(refuse("a", "b").to_string(), "a: b");
    }
}
