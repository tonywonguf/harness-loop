//! The shadow probe of a proposer candidate (the `old` and `new`
//! commands of the `ship.json` that the proposer writes).
//!
//! A text candidate (a skill, hook text, Kumodesu hint or script) shows
//! its instruction when one of its replay patterns matches a live event.
//! In shadow, both arms read the same real event:
//!   - `old` is the live setup without the candidate: it never shows the
//!     hint and is always ok;
//!   - `new` shows the hint when a replay pattern matches. A hint that
//!     fires on an event of another failure family is a false fire: the
//!     arm fails, so the shadow logs a regression and stops.
//!
//! The probe only reads the candidate folder and stdin. It never applies
//! the candidate.

use crate::cycle::Candidate;
use crate::propose::family;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arm {
    Old,
    New,
}

impl Arm {
    pub fn parse(s: &str) -> Option<Arm> {
        match s {
            "old" => Some(Arm::Old),
            "new" => Some(Arm::New),
            _ => None,
        }
    }
}

/// The class, input and error of one live event: a JSON line with those
/// keys, or plain text (then it is the input and the error, class unknown).
pub fn event_fields(line: &str) -> (String, String, String) {
    match serde_json::from_str::<Value>(line) {
        Ok(v) if v.is_object() => {
            let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
            (s("class"), s("input"), s("error"))
        }
        _ => (String::new(), line.to_string(), line.to_string()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    /// The hint would show.
    pub fires: bool,
    /// The hint fired on an event of another family.
    pub false_fire: bool,
}

impl Probe {
    pub fn ok(&self) -> bool {
        !self.false_fire
    }
}

/// Probe one event.
pub fn probe(c: &Candidate, arm: Arm, line: &str) -> Probe {
    if arm == Arm::Old {
        return Probe {
            fires: false,
            false_fire: false,
        };
    }
    let (class, input, error) = event_fields(line);
    let fires = c.replay.iter().any(|(f, re)| {
        re.is_match(match f.as_str() {
            "input" => &input,
            "error" => &error,
            _ => &class,
        })
    });
    let other = !class.is_empty() && family(&class) != family(&c.fixes_class);
    Probe {
        fires,
        false_fire: fires && other,
    }
}

/// One output line per event, and true when every event was ok.
pub fn run(c: &Candidate, arm: Arm, text: &str) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    let mut ok = true;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let p = probe(c, arm, line);
        ok &= p.ok();
        let what = match (arm, p.fires, p.false_fire) {
            (Arm::Old, _, _) => "old: no hint",
            (Arm::New, false, _) => "new: no hint",
            (Arm::New, true, false) => "new: hint",
            (Arm::New, true, true) => "new: false hint",
        };
        out.push(what.to_string());
    }
    (out, ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;

    fn cand(replay: &[(&str, &str)]) -> Candidate {
        Candidate {
            id: "p-x".into(),
            fixes_class: "exit_nonzero: ls (2)".into(),
            replay: replay
                .iter()
                .map(|(f, p)| (f.to_string(), Regex::new(p).unwrap()))
                .collect(),
            cases: vec![],
            text: None,
            patch: None,
            dry_effect_dev: 0.0,
            dry_effect_heldout: 0.0,
            dry_token_rise: 0.0,
        }
    }

    #[test]
    fn arm_names() {
        assert_eq!(Arm::parse("old"), Some(Arm::Old));
        assert_eq!(Arm::parse("new"), Some(Arm::New));
        assert_eq!(Arm::parse("both"), None);
    }

    #[test]
    fn event_fields_read_json_or_text() {
        assert_eq!(
            event_fields(r#"{"class": "c", "input": "i", "error": "e"}"#),
            ("c".into(), "i".into(), "e".into())
        );
        assert_eq!(
            event_fields(r#"{"input": "i"}"#),
            (String::new(), "i".into(), String::new())
        );
        assert_eq!(
            event_fields("ls /x"),
            (String::new(), "ls /x".into(), "ls /x".into())
        );
        // a JSON value that is no object is text
        assert_eq!(
            event_fields("42"),
            (String::new(), "42".into(), "42".into())
        );
    }

    #[test]
    fn old_never_fires_and_is_ok() {
        let c = cand(&[("input", ".")]);
        let p = probe(&c, Arm::Old, r#"{"class": "other", "input": "x"}"#);
        assert_eq!(
            p,
            Probe {
                fires: false,
                false_fire: false
            }
        );
        assert!(p.ok());
    }

    #[test]
    fn new_fires_on_each_field_and_flags_other_families() {
        let c = cand(&[
            ("input", "^ls "),
            ("error", "No such file"),
            ("class", "^exit_nonzero"),
        ]);
        // own family: a hint, ok
        let p = probe(
            &c,
            Arm::New,
            r#"{"class": "exit_nonzero: ls (1)", "input": "cat"}"#,
        );
        assert_eq!((p.fires, p.false_fire, p.ok()), (true, false, true));
        // input match on another family: a false hint
        let p = probe(
            &c,
            Arm::New,
            r#"{"class": "worktree_guard", "input": "ls -l"}"#,
        );
        assert_eq!((p.fires, p.false_fire, p.ok()), (true, true, false));
        // error match on another family
        let p = probe(
            &c,
            Arm::New,
            r#"{"class": "bad_path", "error": "No such file"}"#,
        );
        assert!(p.false_fire);
        // no match
        let p = probe(
            &c,
            Arm::New,
            r#"{"class": "bad_path", "input": "cat", "error": "x"}"#,
        );
        assert_eq!((p.fires, p.false_fire), (false, false));
        // class unknown (plain text): a fire is never false
        let p = probe(&c, Arm::New, "ls -l");
        assert_eq!((p.fires, p.false_fire), (true, false));
        // the error field is the error, not the input
        let c2 = cand(&[("error", "^boom$")]);
        assert!(!probe(&c2, Arm::New, r#"{"class": "x", "input": "boom"}"#).fires);
        let c3 = cand(&[("input", "^boom$")]);
        assert!(!probe(&c3, Arm::New, r#"{"class": "x", "error": "boom"}"#).fires);
        // no replay patterns: never fires
        assert!(!probe(&cand(&[]), Arm::New, "anything").fires);
    }

    #[test]
    fn run_gives_one_line_per_event_and_fails_on_any_false_hint() {
        let c = cand(&[("input", "^ls ")]);
        let text = "ls -l\n\n{\"class\": \"exit_nonzero: ls (2)\", \"input\": \"ls x\"}\ncat\n";
        let (out, ok) = run(&c, Arm::New, text);
        assert_eq!(out, vec!["new: hint", "new: hint", "new: no hint"]);
        assert!(ok);
        let (out, ok) = run(
            &c,
            Arm::New,
            "{\"class\": \"timeout\", \"input\": \"ls y\"}\nls z\n",
        );
        assert_eq!(out, vec!["new: false hint", "new: hint"]);
        assert!(!ok);
        let (out, ok) = run(
            &c,
            Arm::Old,
            "ls -l\n{\"class\": \"timeout\", \"input\": \"ls y\"}\n",
        );
        assert_eq!(out, vec!["old: no hint", "old: no hint"]);
        assert!(ok);
        let (out, ok) = run(&c, Arm::New, "");
        assert!(out.is_empty() && ok);
    }
}
