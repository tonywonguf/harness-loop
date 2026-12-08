//! Append-only issue ledger: JSON lines with a hash chain.
//!
//! Each line is one JSON object with the fields `seq` (0, 1, 2, ...),
//! `prev` (the hash of the line before, or 64 zeros for the first line) and
//! `hash` = sha256(prev + "\n" + the line without `hash`, keys sorted).
//! A head file `<ledger>.head` holds "<seq> <hash>" of the last line, so that
//! a cut at the end (a removed last line) is also found.
//!
//! The ledger never rewrites a line. `append` refuses to write to a ledger
//! that does not verify.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, PartialEq, Eq)]
pub enum LedgerError {
    /// Line number (1-based) and what is wrong with it.
    Broken(usize, String),
    /// The head file does not match the last line.
    Head(String),
    Io(String),
}

impl std::fmt::Display for LedgerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LedgerError::Broken(n, why) => write!(f, "ledger line {n}: {why}"),
            LedgerError::Head(why) => write!(f, "ledger head: {why}"),
            LedgerError::Io(why) => write!(f, "ledger io: {why}"),
        }
    }
}

pub fn head_path(ledger: &Path) -> PathBuf {
    let mut s = ledger.as_os_str().to_owned();
    s.push(".head");
    PathBuf::from(s)
}

/// sha256 hex of prev + "\n" + canonical JSON of the record (no `hash` key).
/// serde_json without `preserve_order` keeps object keys sorted, so the
/// serialized form is canonical.
pub fn hash_record(prev: &str, rec: &Map<String, Value>) -> String {
    let mut body = rec.clone();
    body.remove("hash");
    let text = serde_json::to_string(&Value::Object(body)).expect("serialize");
    let mut h = Sha256::new();
    h.update(prev.as_bytes());
    h.update(b"\n");
    h.update(text.as_bytes());
    hex(&h.finalize())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The state at the end of a verified ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tip {
    pub next_seq: u64,
    pub last_hash: String,
}

/// Check every line and the head file. Returns the tip for the next append.
pub fn verify(ledger: &Path) -> Result<Tip, LedgerError> {
    let text = match fs::read_to_string(ledger) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if head_path(ledger).exists() {
                return Err(LedgerError::Head(
                    "head file exists but the ledger is gone".into(),
                ));
            }
            return Ok(Tip {
                next_seq: 0,
                last_hash: GENESIS.into(),
            });
        }
        Err(e) => return Err(LedgerError::Io(e.to_string())),
    };
    let mut prev = GENESIS.to_string();
    let mut seq: u64 = 0;
    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        let v: Value = serde_json::from_str(line)
            .map_err(|e| LedgerError::Broken(n, format!("not JSON: {e}")))?;
        let obj = v
            .as_object()
            .ok_or_else(|| LedgerError::Broken(n, "not an object".into()))?;
        let got_seq = obj.get("seq").and_then(Value::as_u64);
        if got_seq != Some(seq) {
            return Err(LedgerError::Broken(
                n,
                format!("seq {got_seq:?}, want {seq}"),
            ));
        }
        let got_prev = obj.get("prev").and_then(Value::as_str).unwrap_or("");
        if got_prev != prev {
            return Err(LedgerError::Broken(
                n,
                "prev does not match the line before".into(),
            ));
        }
        let got_hash = obj.get("hash").and_then(Value::as_str).unwrap_or("");
        let want = hash_record(&prev, obj);
        if got_hash != want {
            return Err(LedgerError::Broken(
                n,
                "hash does not match the content".into(),
            ));
        }
        prev = want;
        seq += 1;
    }
    if !text.is_empty() && !text.ends_with('\n') {
        return Err(LedgerError::Broken(
            seq as usize,
            "last line has no newline".into(),
        ));
    }
    let tip = Tip {
        next_seq: seq,
        last_hash: prev,
    };
    check_head(ledger, &tip)?;
    Ok(tip)
}

fn check_head(ledger: &Path, tip: &Tip) -> Result<(), LedgerError> {
    let hp = head_path(ledger);
    match fs::read_to_string(&hp) {
        Ok(h) => {
            let want = head_line(tip);
            if h.trim() != want {
                return Err(LedgerError::Head(format!(
                    "head says '{}', ledger ends at '{want}'",
                    h.trim()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if tip.next_seq == 0 {
                Ok(())
            } else {
                Err(LedgerError::Head("head file is missing".into()))
            }
        }
        Err(e) => Err(LedgerError::Io(e.to_string())),
    }
}

fn head_line(tip: &Tip) -> String {
    if tip.next_seq == 0 {
        format!("-1 {}", GENESIS)
    } else {
        format!("{} {}", tip.next_seq - 1, tip.last_hash)
    }
}

/// Append records. Each record must be a JSON object without `seq`, `prev`
/// or `hash`; those are set here. Verifies the whole ledger first.
pub fn append(ledger: &Path, records: &[Value]) -> Result<Tip, LedgerError> {
    let mut tip = verify(ledger)?;
    if let Some(dir) = ledger.parent() {
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(dir).map_err(|e| LedgerError::Io(e.to_string()))?;
        }
    }
    let mut out = String::new();
    for r in records {
        let mut obj = r
            .as_object()
            .cloned()
            .ok_or_else(|| LedgerError::Io("record is not an object".into()))?;
        for k in ["seq", "prev", "hash"] {
            if obj.contains_key(k) {
                return Err(LedgerError::Io(format!("record sets reserved key {k}")));
            }
        }
        obj.insert("seq".into(), Value::from(tip.next_seq));
        obj.insert("prev".into(), Value::from(tip.last_hash.clone()));
        let h = hash_record(&tip.last_hash, &obj);
        obj.insert("hash".into(), Value::from(h.clone()));
        out.push_str(&serde_json::to_string(&Value::Object(obj)).expect("serialize"));
        out.push('\n');
        tip = Tip {
            next_seq: tip.next_seq + 1,
            last_hash: h,
        };
    }
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(ledger)
        .map_err(|e| LedgerError::Io(e.to_string()))?;
    f.write_all(out.as_bytes())
        .map_err(|e| LedgerError::Io(e.to_string()))?;
    f.sync_all().map_err(|e| LedgerError::Io(e.to_string()))?;
    let hp = head_path(ledger);
    let tmp = head_path(&ledger.with_extension("headtmp"));
    fs::write(&tmp, head_line(&tip) + "\n").map_err(|e| LedgerError::Io(e.to_string()))?;
    fs::rename(&tmp, &hp).map_err(|e| LedgerError::Io(e.to_string()))?;
    Ok(tip)
}

/// Read all records of a verified ledger.
pub fn read(ledger: &Path) -> Result<Vec<Value>, LedgerError> {
    verify(ledger)?;
    let text = fs::read_to_string(ledger).unwrap_or_default();
    Ok(text
        .lines()
        .map(|l| serde_json::from_str(l).expect("verified line"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn setup(n: usize) -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("ledger.jsonl");
        let recs: Vec<Value> = (0..n).map(|i| json!({"kind":"issue","n":i})).collect();
        append(&p, &recs).unwrap();
        (d, p)
    }

    fn lines(p: &Path) -> Vec<String> {
        fs::read_to_string(p)
            .unwrap()
            .lines()
            .map(String::from)
            .collect()
    }
    fn write_lines(p: &Path, l: &[String]) {
        fs::write(p, l.join("\n") + "\n").unwrap();
    }

    #[test]
    fn empty_ledger_verifies() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("l.jsonl");
        assert_eq!(
            verify(&p).unwrap(),
            Tip {
                next_seq: 0,
                last_hash: GENESIS.into()
            }
        );
    }

    #[test]
    fn append_and_verify_and_chain() {
        let (_d, p) = setup(3);
        let tip = verify(&p).unwrap();
        assert_eq!(tip.next_seq, 3);
        let tip2 = append(&p, &[json!({"kind":"x"})]).unwrap();
        assert_eq!(tip2.next_seq, 4);
        let recs = read(&p).unwrap();
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[0]["prev"], GENESIS);
        assert_eq!(recs[1]["prev"], recs[0]["hash"]);
        assert_eq!(recs[3]["seq"], 3);
        assert_eq!(recs[3]["hash"].as_str().unwrap(), tip2.last_hash);
        let head = fs::read_to_string(head_path(&p)).unwrap();
        assert_eq!(head.trim(), format!("3 {}", tip2.last_hash));
    }

    #[test]
    fn changed_line_is_detected() {
        let (_d, p) = setup(3);
        let mut l = lines(&p);
        l[1] = l[1].replace("\"n\":1", "\"n\":7");
        write_lines(&p, &l);
        assert!(matches!(verify(&p), Err(LedgerError::Broken(2, _))));
    }

    #[test]
    fn changed_line_with_new_hash_is_detected_at_next_line() {
        let (_d, p) = setup(3);
        let mut l = lines(&p);
        let mut obj: Map<String, Value> = serde_json::from_str(&l[1]).unwrap();
        obj.insert("n".into(), json!(9));
        let prev = obj["prev"].as_str().unwrap().to_string();
        let h = hash_record(&prev, &obj);
        obj.insert("hash".into(), json!(h));
        l[1] = serde_json::to_string(&obj).unwrap();
        write_lines(&p, &l);
        assert!(matches!(verify(&p), Err(LedgerError::Broken(3, _))));
    }

    #[test]
    fn removed_middle_line_is_detected() {
        let (_d, p) = setup(3);
        let mut l = lines(&p);
        l.remove(1);
        write_lines(&p, &l);
        assert!(matches!(verify(&p), Err(LedgerError::Broken(2, _))));
    }

    #[test]
    fn removed_last_line_is_detected_by_head() {
        let (_d, p) = setup(3);
        let mut l = lines(&p);
        l.pop();
        write_lines(&p, &l);
        assert!(matches!(verify(&p), Err(LedgerError::Head(_))));
    }

    #[test]
    fn removed_all_lines_is_detected() {
        let (_d, p) = setup(2);
        fs::write(&p, "").unwrap();
        assert!(matches!(verify(&p), Err(LedgerError::Head(_))));
        fs::remove_file(&p).unwrap();
        assert!(matches!(verify(&p), Err(LedgerError::Head(_))));
    }

    #[test]
    fn missing_head_is_detected() {
        let (_d, p) = setup(2);
        fs::remove_file(head_path(&p)).unwrap();
        assert!(matches!(verify(&p), Err(LedgerError::Head(_))));
    }

    #[test]
    fn inserted_line_is_detected() {
        let (_d, p) = setup(3);
        let mut l = lines(&p);
        let copy = l[0].clone();
        l.insert(1, copy);
        write_lines(&p, &l);
        assert!(matches!(verify(&p), Err(LedgerError::Broken(2, _))));
    }

    #[test]
    fn swapped_lines_are_detected() {
        let (_d, p) = setup(3);
        let mut l = lines(&p);
        l.swap(0, 1);
        write_lines(&p, &l);
        assert!(matches!(verify(&p), Err(LedgerError::Broken(1, _))));
    }

    #[test]
    fn bad_json_and_partial_line_are_detected() {
        let (_d, p) = setup(2);
        let mut l = lines(&p);
        l[1] = "{oops".into();
        write_lines(&p, &l);
        assert!(matches!(verify(&p), Err(LedgerError::Broken(2, _))));
        let (_d2, p2) = setup(2);
        let t = fs::read_to_string(&p2).unwrap();
        fs::write(&p2, t.trim_end()).unwrap();
        assert!(matches!(verify(&p2), Err(LedgerError::Broken(_, _))));
        let (_d3, p3) = setup(1);
        fs::write(&p3, "[1]\n").unwrap();
        assert!(matches!(verify(&p3), Err(LedgerError::Broken(1, _))));
    }

    #[test]
    fn append_refuses_broken_ledger() {
        let (_d, p) = setup(2);
        let mut l = lines(&p);
        l[0] = l[0].replace("issue", "other");
        write_lines(&p, &l);
        let before = fs::read_to_string(&p).unwrap();
        assert!(append(&p, &[json!({"k":1})]).is_err());
        assert_eq!(fs::read_to_string(&p).unwrap(), before);
    }

    #[test]
    fn append_refuses_reserved_keys_and_non_objects() {
        let (_d, p) = setup(1);
        for bad in [
            json!({"seq":5}),
            json!({"prev":"x"}),
            json!({"hash":"x"}),
            json!(3),
        ] {
            assert!(append(&p, &[bad]).is_err());
        }
        assert_eq!(verify(&p).unwrap().next_seq, 1);
    }

    #[test]
    fn hash_ignores_hash_field_and_depends_on_prev() {
        let mut m = Map::new();
        m.insert("a".into(), json!(1));
        let h1 = hash_record(GENESIS, &m);
        m.insert("hash".into(), json!("zzz"));
        assert_eq!(hash_record(GENESIS, &m), h1);
        assert_ne!(hash_record("ff", &m), h1);
        assert_eq!(h1.len(), 64);
        assert_eq!(hex(&[0, 255, 16]), "00ff10");
    }

    #[test]
    fn floats_survive_the_round_trip() {
        // gate decisions hold p-values and shares; each must read back exactly
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("l.jsonl");
        let vals: Vec<f64> = vec![
            0.1 + 0.2,
            1.0 / 3.0,
            2.0 / 65536.0,
            0.031_25,
            1e-300,
            5.4e-17,
            std::f64::consts::LN_2,
            1.0 - 1e-16,
        ];
        let recs: Vec<Value> = vals
            .iter()
            .map(|v| json!({"kind": "gate_decision", "p": v, "gain": v / 7.0}))
            .collect();
        append(&p, &recs).unwrap();
        assert!(verify(&p).is_ok());
        let back = read(&p).unwrap();
        for (r, v) in back.iter().zip(&vals) {
            assert_eq!(r["p"].as_f64().unwrap(), *v);
        }
    }

    #[test]
    fn head_path_appends_suffix() {
        assert_eq!(
            head_path(Path::new("/a/l.jsonl")),
            PathBuf::from("/a/l.jsonl.head")
        );
    }

    #[test]
    fn error_display() {
        assert_eq!(
            LedgerError::Broken(2, "x".into()).to_string(),
            "ledger line 2: x"
        );
        assert_eq!(LedgerError::Head("y".into()).to_string(), "ledger head: y");
        assert_eq!(LedgerError::Io("z".into()).to_string(), "ledger io: z");
    }
}
