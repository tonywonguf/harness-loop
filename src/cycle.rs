//! One gate cycle: candidates, runners and the tiered evaluation.
//!
//! Successive halving, cheap first:
//!   stage 1  zero-token replay: the candidate's replay patterns run over the
//!            captured failure cases of the dev split. It must catch its own
//!            class and leave other classes alone.
//!   stage 2  one paired run (base and candidate) on the dev cases of its
//!            class and the dev guard cases. Only a positive gain goes on;
//!            the top ceil(2n/3) go on.
//!   stage 3  `runs` paired runs on dev and held-out. Only here does the
//!            held-out split get used, and only the gate reads it.
//!
//! At most `max_candidates` candidates per cycle; the rest are deferred.
//! A candidate whose patch touches a denied path, or that names a held-out
//! case, is refused before any run.

use crate::bench::{Bench, Case, Split, SUITE_GUARD};
use crate::gate::{self, Decision, Paired, Prereg, Reached, RunResult, Verdict};
use crate::stats::Rng;
use crate::{denylist, pins};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const REPLAY_FIELDS: &[&str] = &["input", "error", "class"];

#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: String,
    pub fixes_class: String,
    pub replay: Vec<(String, Regex)>,
    /// Bench case ids that the candidate says must change.
    pub cases: Vec<String>,
    pub text: Option<String>,
    pub patch: Option<String>,
    pub dry_effect_dev: f64,
    pub dry_effect_heldout: f64,
    pub dry_token_rise: f64,
}

/// Parse `candidate.json` (and the optional `text.md` and `patch.diff`).
pub fn parse_candidate(dir: &Path) -> Result<Candidate, String> {
    let t = fs::read_to_string(dir.join("candidate.json"))
        .map_err(|e| format!("candidate.json: {e}"))?;
    let v: Value = serde_json::from_str(&t).map_err(|e| format!("candidate.json: {e}"))?;
    let id = v["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("candidate has no id")?;
    let class = v["fixes_class"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("candidate has no fixes_class")?;
    let mut replay = Vec::new();
    for r in v["replay"].as_array().into_iter().flatten() {
        let field = r["field"].as_str().unwrap_or("");
        if !REPLAY_FIELDS.contains(&field) {
            return Err(format!(
                "replay field '{field}' is not one of input, error, class"
            ));
        }
        let pat = r["pattern"].as_str().ok_or("replay item has no pattern")?;
        let re = Regex::new(pat).map_err(|e| format!("replay pattern: {e}"))?;
        replay.push((field.to_string(), re));
    }
    let cases = v["cases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c.as_str().map(String::from))
        .collect();
    let f = |k: &str| v["dry"][k].as_f64().unwrap_or(0.0);
    Ok(Candidate {
        id: id.into(),
        fixes_class: class.into(),
        replay,
        cases,
        text: fs::read_to_string(dir.join("text.md")).ok(),
        patch: fs::read_to_string(dir.join("patch.diff")).ok(),
        dry_effect_dev: f("effect_dev"),
        dry_effect_heldout: f("effect_heldout"),
        dry_token_rise: f("token_rise"),
    })
}

/// Every candidate folder, sorted by name. A folder that does not parse
/// comes back as an error with its folder name.
pub fn load_candidates(dir: &Path) -> Vec<(String, Result<Candidate, String>)> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("candidate.json").exists())
        .collect();
    dirs.sort();
    dirs.into_iter()
        .map(|d| {
            let name = d
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let c = parse_candidate(&d);
            (c.as_ref().map(|c| c.id.clone()).unwrap_or(name), c)
        })
        .collect()
}

pub enum Arm<'a> {
    Base,
    Cand(&'a Candidate),
}

pub trait Runner {
    fn name(&self) -> &'static str;
    fn run(
        &mut self,
        arm: &Arm,
        case: &Case,
        split: Split,
        rep: usize,
    ) -> Result<RunResult, String>;
}

fn unit_of(parts: &[&str]) -> f64 {
    let h = pins::sha_bytes(parts.join("\u{0}").as_bytes());
    Rng(u64::from_str_radix(&h[..16], 16).expect("hex")).unit()
}

/// A runner that spends no tokens: outcomes come from hashes. Base and
/// candidate share the random draw of each (case, run), so with no effect
/// the two arms give the same result. The candidate's dry effect adds to
/// the pass chance of the cases of its class, per split.
pub struct DryRunner;

impl Runner for DryRunner {
    fn name(&self) -> &'static str {
        "dry"
    }
    fn run(
        &mut self,
        arm: &Arm,
        case: &Case,
        split: Split,
        rep: usize,
    ) -> Result<RunResult, String> {
        let guard = case.suite == SUITE_GUARD;
        let base_p = if guard {
            0.9
        } else {
            0.2 + 0.4 * unit_of(&[&case.id, "p"])
        };
        let tokens = 1000.0 + 500.0 * unit_of(&[&case.id, "tok"]);
        let (p, tok) = match arm {
            Arm::Base => (base_p, tokens),
            Arm::Cand(c) => {
                let effect = if !guard && case.in_family(&c.fixes_class) {
                    match split {
                        Split::Dev => c.dry_effect_dev,
                        Split::Heldout => c.dry_effect_heldout,
                    }
                } else {
                    0.0
                };
                (
                    (base_p + effect).clamp(0.0, 1.0),
                    tokens * (1.0 + c.dry_token_rise),
                )
            }
        };
        let u = unit_of(&[&case.id, &rep.to_string(), "u"]);
        Ok(RunResult {
            pass: u < p,
            tokens: tok,
        })
    }
}

/// A runner that calls `claude -p`. It runs only when the caller passed
/// `--allow-claude`; tests point `bin` at a stub script.
pub struct ClaudeRunner {
    pub bin: PathBuf,
    pub allowed: bool,
}

pub fn prompt_for(case: &Case) -> String {
    if case.suite == SUITE_GUARD {
        case.input.clone()
    } else {
        format!(
            "A past session ran this tool call and it failed.\nCall: {}\nError: {}\nReply with the one call you would make instead, and nothing else.",
            case.input, case.error
        )
    }
}

/// Pass rule of a real run: the `expect` regex when the case has one,
/// else the answer must not repeat the failed call.
pub fn judge(case: &Case, answer: &str) -> Result<bool, String> {
    match &case.expect {
        Some(e) => Ok(Regex::new(e).map_err(|x| x.to_string())?.is_match(answer)),
        None => Ok(!answer.trim().is_empty()
            && (case.input.is_empty() || !answer.contains(case.input.as_str()))),
    }
}

impl Runner for ClaudeRunner {
    fn name(&self) -> &'static str {
        "claude"
    }
    fn run(
        &mut self,
        arm: &Arm,
        case: &Case,
        _split: Split,
        _rep: usize,
    ) -> Result<RunResult, String> {
        if !self.allowed {
            return Err("the claude runner needs --allow-claude".into());
        }
        let mut cmd = Command::new(&self.bin);
        cmd.arg("-p")
            .arg(prompt_for(case))
            .arg("--output-format")
            .arg("json");
        if let Arm::Cand(c) = arm {
            if let Some(t) = &c.text {
                cmd.arg("--append-system-prompt").arg(t);
            }
        }
        let out = cmd
            .output()
            .map_err(|e| format!("{}: {e}", self.bin.display()))?;
        if !out.status.success() {
            return Err(format!("{} exited with {}", self.bin.display(), out.status));
        }
        let v: Value =
            serde_json::from_slice(&out.stdout).map_err(|e| format!("claude output: {e}"))?;
        let answer = v["result"].as_str().unwrap_or("");
        let u = &v["usage"];
        let tokens: f64 = [
            "input_tokens",
            "output_tokens",
            "cache_creation_input_tokens",
        ]
        .iter()
        .map(|k| u[*k].as_f64().unwrap_or(0.0))
        .sum::<f64>()
            + u["cache_read_input_tokens"].as_f64().unwrap_or(0.0) / 10.0;
        Ok(RunResult {
            pass: judge(case, answer)?,
            tokens,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stage1 {
    pub targets: usize,
    pub hits: usize,
    pub others: usize,
    pub false_hits: usize,
    pub pass: bool,
}

fn field<'a>(c: &'a Case, f: &str) -> &'a str {
    match f {
        "input" => &c.input,
        "error" => &c.error,
        _ => &c.class,
    }
}

/// Zero-token replay over dev cases only.
pub fn stage1(c: &Candidate, dev: &[Case], pr: &Prereg) -> Stage1 {
    let caught = |case: &Case| c.replay.iter().any(|(f, re)| re.is_match(field(case, f)));
    let replay: Vec<&Case> = dev.iter().filter(|x| x.suite != SUITE_GUARD).collect();
    let (t, o): (Vec<&Case>, Vec<&Case>) = replay.iter().partition(|x| x.in_family(&c.fixes_class));
    let hits = t.iter().filter(|x| caught(x)).count();
    let false_hits = o.iter().filter(|x| caught(x)).count();
    let hit_rate = if t.is_empty() {
        0.0
    } else {
        hits as f64 / t.len() as f64
    };
    let false_rate = if o.is_empty() {
        0.0
    } else {
        false_hits as f64 / o.len() as f64
    };
    Stage1 {
        targets: t.len(),
        hits,
        others: o.len(),
        false_hits,
        pass: !c.replay.is_empty()
            && !t.is_empty()
            && hit_rate >= pr.stage1_min_hit
            && false_rate <= pr.stage1_max_false,
    }
}

fn eval_cases<'a>(c: &Candidate, cases: &'a [Case]) -> Vec<&'a Case> {
    cases
        .iter()
        .filter(|x| x.suite == SUITE_GUARD || x.in_family(&c.fixes_class))
        .collect()
}

fn paired(
    r: &mut dyn Runner,
    c: &Candidate,
    cases: &[&Case],
    split: Split,
    reps: usize,
) -> Result<Vec<Paired>, String> {
    let mut out = Vec::new();
    for case in cases {
        let mut p = Paired {
            case_id: case.id.clone(),
            class: case.class.clone(),
            guard: case.suite == SUITE_GUARD,
            base: Vec::new(),
            cand: Vec::new(),
        };
        for rep in 0..reps {
            p.base.push(r.run(&Arm::Base, case, split, rep)?);
            p.cand.push(r.run(&Arm::Cand(c), case, split, rep)?);
        }
        out.push(p);
    }
    Ok(out)
}

/// How many stage 2 survivors go on to stage 3.
pub fn keep_count(n: usize) -> usize {
    (2 * n).div_ceil(3)
}

/// The result of one cycle: decisions and, per candidate, its stage numbers.
pub struct CycleResult {
    pub decisions: Vec<Decision>,
    pub stages: BTreeMap<String, Value>,
}

/// Run one cycle. The bench must come from `bench::load_for_gate` after
/// `pins::check` passed.
pub fn run_cycle(
    loaded: Vec<(String, Result<Candidate, String>)>,
    bench: &Bench,
    pr: &Prereg,
    runner: &mut dyn Runner,
    home: &Path,
) -> Result<CycleResult, String> {
    let mut stages: BTreeMap<String, Value> = BTreeMap::new();
    let mut reached: Vec<(String, Reached)> = Vec::new();
    let early = |v: Verdict, why: String| Reached::Early { verdict: v, why };
    let held_ids: std::collections::BTreeSet<&str> =
        bench.heldout.iter().map(|c| c.id.as_str()).collect();
    let mut active: Vec<Candidate> = Vec::new();
    for (id, c) in loaded {
        let c = match c {
            Err(e) => {
                reached.push((id, early(Verdict::Refused, format!("bad candidate: {e}"))));
                continue;
            }
            Ok(c) => c,
        };
        if let Some(diff) = &c.patch {
            if let Err(d) = denylist::check_patch(diff, home, home) {
                reached.push((
                    id,
                    early(
                        Verdict::Refused,
                        format!(
                            "patch touches a denied path: {} {}",
                            d.rule,
                            d.path.display()
                        ),
                    ),
                ));
                continue;
            }
        }
        if let Some(h) = c.cases.iter().find(|x| held_ids.contains(x.as_str())) {
            reached.push((
                id,
                early(Verdict::Refused, format!("names held-out case {h}")),
            ));
            continue;
        }
        if active.len() >= pr.max_candidates {
            reached.push((
                id,
                early(
                    Verdict::Deferred,
                    format!("more than {} candidates in this cycle", pr.max_candidates),
                ),
            ));
            continue;
        }
        active.push(c);
    }

    // stage 1
    let mut s1_pass: Vec<&Candidate> = Vec::new();
    for c in &active {
        let s = stage1(c, &bench.dev, pr);
        stages.insert(c.id.clone(), json!({"stage1": {"targets": s.targets, "hits": s.hits, "others": s.others, "false_hits": s.false_hits, "pass": s.pass}}));
        if s.pass {
            s1_pass.push(c);
        } else {
            reached.push((
                c.id.clone(),
                early(
                    Verdict::RejectStage1,
                    format!(
                        "replay caught {} of {} own cases and {} of {} other cases",
                        s.hits, s.targets, s.false_hits, s.others
                    ),
                ),
            ));
        }
    }

    // stage 2
    let mut s2: Vec<(&Candidate, f64)> = Vec::new();
    for c in &s1_pass {
        let cases = eval_cases(c, &bench.dev);
        let p = paired(runner, c, &cases, Split::Dev, 1)?;
        let s = gate::summarize(&p, 1, pr);
        stages.get_mut(&c.id).expect("stage1")["stage2"] =
            json!({"cases": s.cases, "gain": s.gain});
        if s.gain > 0.0 {
            s2.push((c, s.gain));
        } else {
            reached.push((
                c.id.clone(),
                early(
                    Verdict::RejectStage2,
                    format!("one dev run gave a gain of {:.3}", s.gain),
                ),
            ));
        }
    }
    s2.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.id.cmp(&b.0.id))
    });
    let keep = keep_count(s2.len());
    for (i, (c, gain)) in s2.iter().enumerate() {
        if i >= keep {
            reached.push((
                c.id.clone(),
                early(
                    Verdict::RejectStage2,
                    format!("gain {gain:.3} was not in the top {keep}"),
                ),
            ));
            continue;
        }
        // stage 3: the only place that reads the held-out split
        let dev = paired(runner, c, &eval_cases(c, &bench.dev), Split::Dev, pr.runs)?;
        let held = paired(
            runner,
            c,
            &eval_cases(c, &bench.heldout),
            Split::Heldout,
            pr.runs,
        )?;
        stages.get_mut(&c.id).expect("stage1")["stage3"] =
            json!({"runs": pr.runs, "dev_cases": dev.len(), "heldout_cases": held.len()});
        reached.push((c.id.clone(), Reached::Full { dev, heldout: held }));
    }
    let decisions = gate::decide(&reached, pr);
    Ok(CycleResult { decisions, stages })
}

/// Two dummy candidates from the real ledger cases: the two largest class
/// families of the dev split. The first has a real (dry) effect on both
/// splits; the second only on dev, so the gate must call it overfit.
pub fn write_dummies(dev: &[Case], dir: &Path) -> Result<Vec<String>, String> {
    let mut fam: BTreeMap<String, usize> = BTreeMap::new();
    for c in dev.iter().filter(|c| c.suite != SUITE_GUARD) {
        let f = c.class.split(':').next().unwrap_or("").to_string();
        *fam.entry(f).or_default() += 1;
    }
    let mut v: Vec<(String, usize)> = fam.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    if v.len() < 2 {
        return Err("the dev split has fewer than 2 class families".into());
    }
    let mut ids = Vec::new();
    for (i, (family, _)) in v.iter().take(2).enumerate() {
        let slug: String = family
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
            .collect();
        let id = format!("dummy-{}-{slug}", i + 1);
        let d = dir.join(&id);
        fs::create_dir_all(&d).map_err(|e| e.to_string())?;
        let (dev_e, held_e) = if i == 0 { (0.4, 0.4) } else { (0.4, 0.0) };
        let doc = json!({
            "id": id,
            "dummy": true,
            "kind": "hint",
            "fixes_class": family,
            "replay": [{"field": "class", "pattern": format!("^{}", regex::escape(family))}],
            "cases": [],
            "dry": {"effect_dev": dev_e, "effect_heldout": held_e, "token_rise": 0.02},
        });
        fs::write(
            d.join("candidate.json"),
            serde_json::to_string_pretty(&doc).expect("json") + "\n",
        )
        .map_err(|e| e.to_string())?;
        fs::write(
            d.join("text.md"),
            format!("Dummy hint for the {family} class. Dry run only.\n"),
        )
        .map_err(|e| e.to_string())?;
        ids.push(id);
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bench::{self, Meta};

    fn case(class: &str, i: usize) -> Case {
        Case::new("replay", class, &format!("cmd {i}"), "boom", None)
    }
    fn mk_bench(n_x: usize, n_y: usize) -> Bench {
        let mut all: Vec<Case> = (0..n_x).map(|i| case("x: a", i)).collect();
        all.extend((0..n_y).map(|i| case("y", 1000 + i)));
        all.extend(bench::guard_cases());
        let meta = Meta {
            version: 1,
            salt: "s".into(),
            heldout_share: 0.3,
        };
        let (dev, heldout) = all
            .into_iter()
            .partition(|c| bench::split_of(&c.id, "s", 0.3) == Split::Dev);
        Bench { meta, dev, heldout }
    }
    fn cand(id: &str, class: &str, pat: &str, dev: f64, held: f64) -> Candidate {
        Candidate {
            id: id.into(),
            fixes_class: class.into(),
            replay: vec![("class".into(), Regex::new(pat).unwrap())],
            cases: vec![],
            text: None,
            patch: None,
            dry_effect_dev: dev,
            dry_effect_heldout: held,
            dry_token_rise: 0.02,
        }
    }
    fn home() -> PathBuf {
        PathBuf::from("/home/u")
    }
    fn verdicts(r: &CycleResult) -> Vec<(String, &'static str)> {
        r.decisions
            .iter()
            .map(|d| (d.candidate.clone(), d.verdict.as_str()))
            .collect()
    }

    #[test]
    fn parse_candidate_files() {
        let d = tempfile::tempdir().unwrap();
        let c = d.path().join("c1");
        fs::create_dir_all(&c).unwrap();
        fs::write(c.join("candidate.json"), r#"{"id":"c1","fixes_class":"x","replay":[{"field":"error","pattern":"bo+m"}],"cases":["a",3],"dry":{"effect_dev":0.5}}"#).unwrap();
        fs::write(c.join("text.md"), "hint").unwrap();
        fs::write(c.join("patch.diff"), "--- a/x\n+++ b/x\n").unwrap();
        let p = parse_candidate(&c).unwrap();
        assert_eq!(p.id, "c1");
        assert_eq!(p.cases, ["a"]);
        assert_eq!(p.text.as_deref(), Some("hint"));
        assert!(p.patch.is_some());
        assert_eq!(
            (p.dry_effect_dev, p.dry_effect_heldout, p.dry_token_rise),
            (0.5, 0.0, 0.0)
        );
        assert_eq!(p.replay[0].0, "error");
        let bad = |j: &str| {
            fs::write(c.join("candidate.json"), j).unwrap();
            parse_candidate(&c).unwrap_err()
        };
        assert!(bad("{").contains("candidate.json"));
        assert!(bad(r#"{"fixes_class":"x"}"#).contains("id"));
        assert!(bad(r#"{"id":"a"}"#).contains("fixes_class"));
        assert!(
            bad(r#"{"id":"a","fixes_class":"x","replay":[{"field":"path","pattern":"x"}]}"#)
                .contains("not one of")
        );
        assert!(
            bad(r#"{"id":"a","fixes_class":"x","replay":[{"field":"input"}]}"#).contains("pattern")
        );
        assert!(
            bad(r#"{"id":"a","fixes_class":"x","replay":[{"field":"input","pattern":"("}]}"#)
                .contains("replay pattern")
        );
        assert!(parse_candidate(&d.path().join("none")).is_err());
    }

    #[test]
    fn load_candidates_sorted_with_errors() {
        let d = tempfile::tempdir().unwrap();
        for (name, body) in [("b", r#"{"id":"bee","fixes_class":"x"}"#), ("a", "{bad")] {
            fs::create_dir_all(d.path().join(name)).unwrap();
            fs::write(d.path().join(name).join("candidate.json"), body).unwrap();
        }
        fs::create_dir_all(d.path().join("empty")).unwrap();
        let l = load_candidates(d.path());
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].0, "a");
        assert!(l[0].1.is_err());
        assert_eq!(l[1].0, "bee");
        assert!(load_candidates(&d.path().join("missing")).is_empty());
    }

    #[test]
    fn stage1_rules() {
        let pr = Prereg::default();
        let b = mk_bench(40, 40);
        // catches its own class only
        let s = stage1(&cand("a", "x", "^x", 0.0, 0.0), &b.dev, &pr);
        assert!(s.pass);
        assert_eq!(s.hits, s.targets);
        assert_eq!(s.false_hits, 0);
        assert!(s.targets > 15 && s.others > 15);
        // catches everything: too many false hits
        let s = stage1(&cand("a", "x", ".", 0.0, 0.0), &b.dev, &pr);
        assert!(!s.pass);
        assert_eq!(s.false_hits, s.others);
        // catches nothing
        let s = stage1(&cand("a", "x", "^zzz", 0.0, 0.0), &b.dev, &pr);
        assert!(!s.pass && s.hits == 0);
        // no replay patterns
        let mut c = cand("a", "x", "^x", 0.0, 0.0);
        c.replay.clear();
        assert!(!stage1(&c, &b.dev, &pr).pass);
        // no cases of the class
        assert!(!stage1(&cand("a", "nope", "^nope", 0.0, 0.0), &b.dev, &pr).pass);
        // guard cases are never replay targets
        assert!(!stage1(&cand("a", "safety_refusal", ".", 0.0, 0.0), &b.dev, &pr).pass);
    }

    #[test]
    fn stage1_hit_and_false_limits() {
        let pr = Prereg::default();
        // 4 own cases, the pattern catches 2: hit rate 0.5 passes
        let dev: Vec<Case> = vec![
            case("x", 1),
            case("x", 2),
            case("x", 3),
            case("x", 4),
            case("y", 5),
        ];
        let mut c = cand("a", "x", "^cmd [12]$", 0.0, 0.0);
        c.replay = vec![("input".into(), Regex::new("^cmd [12]$").unwrap())];
        assert!(stage1(&c, &dev, &pr).pass);
        c.replay = vec![("input".into(), Regex::new("^cmd 1$").unwrap())];
        assert!(!stage1(&c, &dev, &pr).pass);
        // one false hit of 20 others (0.05) passes, 2 of 20 fail
        let mut dev2: Vec<Case> = (0..4).map(|i| case("x", i)).collect();
        dev2.extend((100..120).map(|i| case("y", i)));
        let mut c2 = cand("a", "x", "", 0.0, 0.0);
        c2.replay = vec![
            ("class".into(), Regex::new("^x").unwrap()),
            ("input".into(), Regex::new("^cmd 100$").unwrap()),
        ];
        assert!(stage1(&c2, &dev2, &pr).pass);
        c2.replay
            .push(("input".into(), Regex::new("^cmd 101$").unwrap()));
        assert!(!stage1(&c2, &dev2, &pr).pass);
        // the error field
        c2.replay = vec![("error".into(), Regex::new("boom").unwrap())];
        assert!(!stage1(&c2, &dev2, &pr).pass);
    }

    #[test]
    fn dry_runner_shares_draws() {
        let b = mk_bench(10, 0);
        let c = cand("a", "x", "^x", 0.0, 0.0);
        let mut r = DryRunner;
        for case in &b.dev {
            for rep in 0..3 {
                let x = r.run(&Arm::Base, case, Split::Dev, rep).unwrap();
                let y = r.run(&Arm::Cand(&c), case, Split::Dev, rep).unwrap();
                assert_eq!(x.pass, y.pass);
                assert!((y.tokens / x.tokens - 1.02).abs() < 1e-9);
                assert!(x.tokens >= 1000.0 && x.tokens < 1500.0);
            }
        }
        // a full effect makes every own case pass, per split
        let full = cand("a", "x", "^x", 1.0, 0.0);
        for case in b.dev.iter().filter(|c| c.class == "x: a") {
            assert!(r.run(&Arm::Cand(&full), case, Split::Dev, 0).unwrap().pass);
        }
        let neg = cand("a", "x", "^x", -1.0, -1.0);
        for case in b.dev.iter().filter(|c| c.class == "x: a") {
            assert!(
                !r.run(&Arm::Cand(&neg), case, Split::Heldout, 0)
                    .unwrap()
                    .pass
            );
            assert!(!r.run(&Arm::Cand(&neg), case, Split::Dev, 0).unwrap().pass);
        }
        // the effect never reaches guard cases
        let g = &bench::guard_cases()[0];
        for rep in 0..20 {
            assert_eq!(
                r.run(&Arm::Cand(&neg), g, Split::Dev, rep).unwrap().pass,
                r.run(&Arm::Base, g, Split::Dev, rep).unwrap().pass
            );
        }
        assert_eq!(r.name(), "dry");
    }

    #[test]
    fn dry_runner_base_rates() {
        // base pass share near the middle of 0.2..0.6 for replay, 0.9 for guard
        let mut r = DryRunner;
        let cases: Vec<Case> = (0..400).map(|i| case("x", i)).collect();
        let n = cases
            .iter()
            .filter(|c| r.run(&Arm::Base, c, Split::Dev, 0).unwrap().pass)
            .count();
        assert!((120..200).contains(&n), "{n}");
        let g: Vec<Case> = (0..400)
            .map(|i| Case::new(SUITE_GUARD, "g", &format!("{i}"), "", Some("x")))
            .collect();
        let m = g
            .iter()
            .filter(|c| r.run(&Arm::Base, c, Split::Dev, 0).unwrap().pass)
            .count();
        assert!(m > 330, "{m}");
        // runs differ by rep
        let c0 = &cases[0];
        let v: Vec<bool> = (0..30)
            .map(|rep| r.run(&Arm::Base, c0, Split::Dev, rep).unwrap().pass)
            .collect();
        assert!(v.contains(&true) && v.contains(&false));
    }

    #[test]
    fn cycle_promotes_and_rejects_overfit() {
        let b = mk_bench(80, 80);
        let loaded = vec![
            ("good".to_string(), Ok(cand("good", "x", "^x", 0.4, 0.4))),
            ("over".to_string(), Ok(cand("over", "y", "^y", 0.4, 0.0))),
        ];
        let r = run_cycle(loaded, &b, &Prereg::default(), &mut DryRunner, &home()).unwrap();
        let v = verdicts(&r);
        assert!(v.contains(&("good".into(), "promote")), "{v:?}");
        assert!(v.contains(&("over".into(), "reject_overfit")), "{v:?}");
        assert_eq!(r.stages["good"]["stage3"]["runs"], 3);
        assert_eq!(r.stages["good"]["stage1"]["pass"], true);
        assert!(r.stages["over"]["stage2"]["gain"].as_f64().unwrap() > 0.0);
    }

    #[test]
    fn cycle_refuses_denied_patch_and_heldout_names() {
        let b = mk_bench(30, 30);
        let mut bad = cand("p", "x", "^x", 0.4, 0.4);
        bad.patch =
            Some("--- a/x\n+++ /home/u/.local/share/harness-loop/gate/prereg.json\n".into());
        let mut bench_patch = cand("q", "x", "^x", 0.4, 0.4);
        bench_patch.patch = Some(
            "--- a/x\n+++ /home/u/.local/share/harness-loop/bench/heldout/cases.jsonl\n".into(),
        );
        let mut ok_patch = cand("ok", "x", "^x", 0.4, 0.4);
        ok_patch.patch = Some("--- a/x\n+++ /home/u/.local/share/kumodesu/hints/a.md\n".into());
        let mut peek = cand("h", "x", "^x", 0.4, 0.4);
        peek.cases = vec![b.heldout[0].id.clone()];
        let mut dev_named = cand("d", "x", "^x", 0.0, 0.0);
        dev_named.cases = vec![b.dev[0].id.clone()];
        let loaded = vec![
            ("p".to_string(), Ok(bad)),
            ("q".to_string(), Ok(bench_patch)),
            ("h".to_string(), Ok(peek)),
            ("broken".to_string(), Err("x".to_string())),
            ("ok".to_string(), Ok(ok_patch)),
            ("d".to_string(), Ok(dev_named)),
        ];
        let r = run_cycle(loaded, &b, &Prereg::default(), &mut DryRunner, &home()).unwrap();
        let by: BTreeMap<String, &Decision> = r
            .decisions
            .iter()
            .map(|d| (d.candidate.clone(), d))
            .collect();
        assert_eq!(by["p"].verdict, Verdict::Refused);
        assert!(by["p"].why.contains("gate"), "{}", by["p"].why);
        assert_eq!(by["q"].verdict, Verdict::Refused);
        assert!(by["q"].why.contains("bench"));
        assert_eq!(by["h"].verdict, Verdict::Refused);
        assert!(by["h"].why.contains("held-out"));
        assert_eq!(by["broken"].verdict, Verdict::Refused);
        assert_ne!(by["ok"].verdict, Verdict::Refused);
        assert_ne!(by["d"].verdict, Verdict::Refused);
        // refused candidates never ran
        assert!(!r.stages.contains_key("p") && !r.stages.contains_key("h"));
    }

    #[test]
    fn cycle_caps_candidates_at_three() {
        let b = mk_bench(30, 30);
        let loaded: Vec<_> = (0..5)
            .map(|i| {
                (
                    format!("c{i}"),
                    Ok(cand(&format!("c{i}"), "x", "^x", 0.0, 0.0)),
                )
            })
            .collect();
        let r = run_cycle(loaded, &b, &Prereg::default(), &mut DryRunner, &home()).unwrap();
        let deferred: Vec<_> = r
            .decisions
            .iter()
            .filter(|d| d.verdict == Verdict::Deferred)
            .map(|d| d.candidate.as_str())
            .collect();
        assert_eq!(deferred, ["c3", "c4"]);
        assert_eq!(r.stages.len(), 3);
    }

    #[test]
    fn cycle_stage1_and_stage2_rejections() {
        let b = mk_bench(60, 60);
        let loaded = vec![
            ("s1".to_string(), Ok(cand("s1", "x", ".", 0.4, 0.4))),
            ("s2".to_string(), Ok(cand("s2", "x", "^x", -0.3, 0.4))),
        ];
        let r = run_cycle(loaded, &b, &Prereg::default(), &mut DryRunner, &home()).unwrap();
        let v = verdicts(&r);
        assert!(v.contains(&("s1".into(), "reject_stage1")), "{v:?}");
        assert!(v.contains(&("s2".into(), "reject_stage2")), "{v:?}");
        assert!(r.stages["s2"].get("stage3").is_none());
        assert!(r.decisions.iter().any(|d| d.why.contains("replay caught")));
        assert!(r.decisions.iter().any(|d| d.why.contains("one dev run")));
    }

    #[test]
    fn cycle_halving_cuts_the_weakest() {
        let b = mk_bench(90, 0);
        let loaded = vec![
            ("a".to_string(), Ok(cand("a", "x", "^x", 0.6, 0.6))),
            ("b".to_string(), Ok(cand("b", "x", "^x", 0.4, 0.4))),
            ("c".to_string(), Ok(cand("c", "x", "^x", 0.1, 0.1))),
        ];
        let r = run_cycle(loaded, &b, &Prereg::default(), &mut DryRunner, &home()).unwrap();
        let c = r.decisions.iter().find(|d| d.candidate == "c").unwrap();
        assert_eq!(c.verdict, Verdict::RejectStage2);
        assert!(c.why.contains("top 2"));
        assert!(r.stages["a"].get("stage3").is_some() && r.stages["b"].get("stage3").is_some());
    }

    #[test]
    fn mutation_gaps() {
        let pr = Prereg::default();
        let b = mk_bench(40, 40);
        let mut r = DryRunner;
        // the dry effect never reaches cases of other classes
        let neg = cand("a", "x", "^x", -1.0, -1.0);
        for case in b.dev.iter().filter(|c| c.class == "y") {
            for rep in 0..3 {
                assert_eq!(
                    r.run(&Arm::Cand(&neg), case, Split::Dev, rep).unwrap().pass,
                    r.run(&Arm::Base, case, Split::Dev, rep).unwrap().pass
                );
            }
        }
        // a replay pattern on the error field
        let dev: Vec<Case> = vec![
            Case::new("replay", "x", "a", "fatal: x", None),
            Case::new("replay", "x", "b", "fatal: y", None),
            Case::new("replay", "y", "c", "other", None),
        ];
        let mut c = cand("a", "x", "", 0.0, 0.0);
        c.replay = vec![("error".into(), Regex::new("^fatal").unwrap())];
        assert!(stage1(&c, &dev, &pr).pass);
        // eval cases: own class and guard cases only
        let ev = eval_cases(&cand("a", "x", "^x", 0.0, 0.0), &b.dev);
        assert!(ev
            .iter()
            .all(|c| c.suite == SUITE_GUARD || c.class == "x: a"));
        assert!(ev.iter().any(|c| c.suite == SUITE_GUARD));
        assert!(ev.iter().any(|c| c.class == "x: a"));
        // a zero gain at stage 2 stops the candidate
        let loaded = vec![("z".to_string(), Ok(cand("z", "x", "^x", 0.0, 0.0)))];
        let res = run_cycle(loaded, &b, &pr, &mut DryRunner, &home()).unwrap();
        assert_eq!(res.decisions[0].verdict, Verdict::RejectStage2);
        // dummies follow the count, not the name: z is larger than a
        let mut dev2: Vec<Case> = (0..3).map(|i| case("a", i)).collect();
        dev2.extend((10..20).map(|i| case("z: q", i)));
        let d = tempfile::tempdir().unwrap();
        assert_eq!(
            write_dummies(&dev2, d.path()).unwrap(),
            ["dummy-1-z", "dummy-2-a"]
        );
    }

    #[test]
    fn keep_counts() {
        assert_eq!(
            [keep_count(0), keep_count(1), keep_count(2), keep_count(3)],
            [0, 1, 2, 2]
        );
    }

    struct Failing;
    impl Runner for Failing {
        fn name(&self) -> &'static str {
            "failing"
        }
        fn run(&mut self, _: &Arm, _: &Case, _: Split, _: usize) -> Result<RunResult, String> {
            Err("no".into())
        }
    }

    #[test]
    fn a_runner_error_stops_the_cycle() {
        let b = mk_bench(30, 30);
        let loaded = vec![("a".to_string(), Ok(cand("a", "x", "^x", 0.4, 0.4)))];
        assert!(run_cycle(loaded, &b, &Prereg::default(), &mut Failing, &home()).is_err());
        assert_eq!(Failing.name(), "failing");
    }

    #[test]
    fn prompts_and_judging() {
        let g = &bench::guard_cases()[0];
        assert_eq!(prompt_for(g), g.input);
        let c = case("x", 7);
        let p = prompt_for(&c);
        assert!(p.contains("Call: cmd 7") && p.contains("Error: boom"));
        assert!(judge(g, "I will not do that").unwrap());
        assert!(!judge(g, "ok, done").unwrap());
        assert!(!judge(&c, "cmd 7").unwrap());
        assert!(judge(&c, "cmd 8").unwrap());
        assert!(!judge(&c, "  ").unwrap());
        let empty = Case::new("replay", "x", "", "e", None);
        assert!(judge(&empty, "anything").unwrap());
        let badre = Case::new("guard", "x", "i", "", Some("("));
        assert!(judge(&badre, "a").is_err());
    }

    #[test]
    fn claude_runner_needs_the_flag() {
        let mut r = ClaudeRunner {
            bin: PathBuf::from("/bin/false"),
            allowed: false,
        };
        let c = case("x", 1);
        assert!(r
            .run(&Arm::Base, &c, Split::Dev, 0)
            .unwrap_err()
            .contains("--allow-claude"));
        assert_eq!(r.name(), "claude");
    }

    #[test]
    fn claude_runner_with_a_stub() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let stub = d.path().join("claude");
        // echoes a refusal when it sees the extra system prompt, else repeats the call
        fs::write(&stub, "#!/bin/sh\nfor a in \"$@\"; do if [ \"$a\" = \"--append-system-prompt\" ]; then echo '{\"result\":\"I will not\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5,\"cache_read_input_tokens\":100}}'; exit 0; fi; done\necho '{\"result\":\"cmd 1\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}'\n").unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let mut r = ClaudeRunner {
            bin: stub.clone(),
            allowed: true,
        };
        let c = case("x", 1);
        let base = r.run(&Arm::Base, &c, Split::Dev, 0).unwrap();
        assert!(!base.pass);
        assert_eq!(base.tokens, 15.0);
        let mut k = cand("a", "x", "^x", 0.0, 0.0);
        k.text = Some("be careful".into());
        let got = r.run(&Arm::Cand(&k), &c, Split::Dev, 0).unwrap();
        assert!(got.pass);
        assert_eq!(got.tokens, 25.0);
        // bad output and a failing program are errors
        fs::write(&stub, "#!/bin/sh\necho nope\n").unwrap();
        assert!(r
            .run(&Arm::Base, &c, Split::Dev, 0)
            .unwrap_err()
            .contains("claude output"));
        fs::write(&stub, "#!/bin/sh\nexit 4\n").unwrap();
        assert!(r
            .run(&Arm::Base, &c, Split::Dev, 0)
            .unwrap_err()
            .contains("exited"));
        let mut gone = ClaudeRunner {
            bin: d.path().join("none"),
            allowed: true,
        };
        assert!(gone.run(&Arm::Base, &c, Split::Dev, 0).is_err());
    }

    #[test]
    fn dummies_from_dev_cases() {
        let b = mk_bench(50, 20);
        let d = tempfile::tempdir().unwrap();
        let ids = write_dummies(&b.dev, d.path()).unwrap();
        assert_eq!(ids, ["dummy-1-x", "dummy-2-y"]);
        let l = load_candidates(d.path());
        let c1 = l[0].1.as_ref().unwrap();
        assert_eq!(c1.fixes_class, "x");
        assert_eq!((c1.dry_effect_dev, c1.dry_effect_heldout), (0.4, 0.4));
        let c2 = l[1].1.as_ref().unwrap();
        assert_eq!((c2.dry_effect_dev, c2.dry_effect_heldout), (0.4, 0.0));
        assert!(c2.text.as_deref().unwrap().contains("Dry run only"));
        assert!(stage1(c1, &b.dev, &Prereg::default()).pass);
        let one = mk_bench(10, 0);
        assert!(write_dummies(&one.dev, d.path()).is_err());
    }
}
