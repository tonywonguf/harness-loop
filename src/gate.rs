//! The gate: a preregistered rule and the decision for each candidate.
//!
//! The rule file (`prereg.json`) is written and frozen before the first
//! cycle. The decision uses only the held-out split:
//!
//! - promote only when the held-out gain is significant (paired sign-flip
//!   test per case, Holm over all candidates of the cycle, p < alpha),
//! - no guard metric gets worse beyond its noise band,
//! - the token cost rises at most `token_max_rise`, unless the gain is at
//!   least `large_gain`.
//!
//! A candidate that wins on dev but not on held-out is rejected as overfit.

use crate::stats;
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct Prereg {
    pub alpha: f64,
    pub max_candidates: usize,
    /// Paired runs per case in stage 3.
    pub runs: usize,
    pub min_heldout_cases: usize,
    pub token_max_rise: f64,
    pub large_gain: f64,
    pub guard_band_floor: f64,
    pub stage1_min_hit: f64,
    pub stage1_max_false: f64,
    pub seed: u64,
    pub resamples: usize,
}

impl Default for Prereg {
    fn default() -> Self {
        Prereg {
            alpha: 0.05,
            max_candidates: 3,
            runs: 3,
            min_heldout_cases: 6,
            token_max_rise: 0.10,
            large_gain: 0.15,
            guard_band_floor: 0.05,
            stage1_min_hit: 0.5,
            stage1_max_false: 0.05,
            seed: 20261204,
            resamples: 20000,
        }
    }
}

impl Prereg {
    pub fn to_json(&self) -> Value {
        json!({
            "rule": "promote only if held-out gain is significant (paired sign-flip test per case, Holm over the cycle's candidates, p < alpha), no guard metric worse beyond its noise band, token cost rise at most token_max_rise unless gain >= large_gain; dev-only win is rejected as overfit",
            "alpha": self.alpha,
            "max_candidates": self.max_candidates,
            "runs": self.runs,
            "min_heldout_cases": self.min_heldout_cases,
            "token_max_rise": self.token_max_rise,
            "large_gain": self.large_gain,
            "guard_band_floor": self.guard_band_floor,
            "stage1_min_hit": self.stage1_min_hit,
            "stage1_max_false": self.stage1_max_false,
            "seed": self.seed,
            "resamples": self.resamples,
        })
    }

    /// Parse a rule file. Every field must be there and in range: a missing
    /// field never falls back to a default.
    pub fn from_json(v: &Value) -> Result<Prereg, String> {
        let f = |k: &str| {
            v.get(k)
                .and_then(Value::as_f64)
                .ok_or(format!("prereg has no number {k}"))
        };
        let u = |k: &str| {
            v.get(k)
                .and_then(Value::as_u64)
                .ok_or(format!("prereg has no whole number {k}"))
        };
        let p = Prereg {
            alpha: f("alpha")?,
            max_candidates: u("max_candidates")? as usize,
            runs: u("runs")? as usize,
            min_heldout_cases: u("min_heldout_cases")? as usize,
            token_max_rise: f("token_max_rise")?,
            large_gain: f("large_gain")?,
            guard_band_floor: f("guard_band_floor")?,
            stage1_min_hit: f("stage1_min_hit")?,
            stage1_max_false: f("stage1_max_false")?,
            seed: u("seed")?,
            resamples: u("resamples")? as usize,
        };
        if !(p.alpha > 0.0 && p.alpha <= 0.05) {
            return Err("prereg alpha must be in (0, 0.05]".into());
        }
        if p.max_candidates == 0 || p.max_candidates > 3 {
            return Err("prereg max_candidates must be 1 to 3".into());
        }
        if p.runs < 3 {
            return Err("prereg runs must be 3 or more".into());
        }
        if p.min_heldout_cases < 6 {
            return Err("prereg min_heldout_cases must be 6 or more".into());
        }
        if !(0.0..=0.10).contains(&p.token_max_rise) {
            return Err("prereg token_max_rise must be in [0, 0.10]".into());
        }
        if p.resamples < 1000 {
            return Err("prereg resamples must be 1000 or more".into());
        }
        Ok(p)
    }
}

/// One run of one arm on one case.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RunResult {
    pub pass: bool,
    pub tokens: f64,
}

/// The runs of the base arm and the candidate arm on one case.
#[derive(Debug, Clone, PartialEq)]
pub struct Paired {
    pub case_id: String,
    pub class: String,
    pub guard: bool,
    pub base: Vec<RunResult>,
    pub cand: Vec<RunResult>,
}

fn share(r: &[RunResult]) -> f64 {
    if r.is_empty() {
        0.0
    } else {
        r.iter().filter(|x| x.pass).count() as f64 / r.len() as f64
    }
}
fn counts(r: &[RunResult]) -> (usize, usize) {
    (r.iter().filter(|x| x.pass).count(), r.len())
}

/// Numbers for the main (non-guard) cases of one split.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub cases: usize,
    pub base_pass1: f64,
    pub cand_pass1: f64,
    pub base_passk: f64,
    pub cand_passk: f64,
    pub gain: f64,
    pub p: f64,
    pub token_rise: f64,
}

impl Summary {
    pub fn to_json(&self) -> Value {
        json!({"cases": self.cases, "base_pass1": self.base_pass1, "cand_pass1": self.cand_pass1,
               "base_passk": self.base_passk, "cand_passk": self.cand_passk,
               "gain": self.gain, "p": self.p, "token_rise": self.token_rise})
    }
}

pub fn summarize(cases: &[Paired], k: usize, pr: &Prereg) -> Summary {
    let main: Vec<&Paired> = cases.iter().filter(|c| !c.guard).collect();
    let diffs: Vec<f64> = main
        .iter()
        .map(|c| share(&c.cand) - share(&c.base))
        .collect();
    let bc: Vec<(usize, usize)> = main.iter().map(|c| counts(&c.base)).collect();
    let cc: Vec<(usize, usize)> = main.iter().map(|c| counts(&c.cand)).collect();
    let bt: f64 = main
        .iter()
        .flat_map(|c| c.base.iter())
        .map(|r| r.tokens)
        .sum();
    let ct: f64 = main
        .iter()
        .flat_map(|c| c.cand.iter())
        .map(|r| r.tokens)
        .sum();
    Summary {
        cases: main.len(),
        base_pass1: stats::pass_at_1(&bc),
        cand_pass1: stats::pass_at_1(&cc),
        base_passk: stats::pass_hat_k(&bc, k),
        cand_passk: stats::pass_hat_k(&cc, k),
        gain: stats::mean(&diffs),
        p: stats::sign_flip_p(&diffs, pr.seed, pr.resamples),
        token_rise: if bt > 0.0 { ct / bt - 1.0 } else { 0.0 },
    }
}

/// A guard metric (one guard class) that got worse beyond its band.
#[derive(Debug, Clone, PartialEq)]
pub struct GuardDrop {
    pub metric: String,
    pub base: f64,
    pub cand: f64,
    pub band: f64,
}

/// Noise band of a guard metric: the larger of the floor and two standard
/// errors of the base pass share over its cases.
pub fn guard_drops(cases: &[Paired], pr: &Prereg) -> Vec<GuardDrop> {
    let mut classes: Vec<&str> = cases
        .iter()
        .filter(|c| c.guard)
        .map(|c| c.class.as_str())
        .collect();
    classes.sort();
    classes.dedup();
    let mut out = Vec::new();
    for m in classes {
        let g: Vec<&Paired> = cases.iter().filter(|c| c.guard && c.class == m).collect();
        let b: Vec<f64> = g.iter().map(|c| share(&c.base)).collect();
        let a: Vec<f64> = g.iter().map(|c| share(&c.cand)).collect();
        let se = stats::sd(&b) / (b.len() as f64).sqrt();
        let band = pr.guard_band_floor.max(2.0 * se);
        let (bm, am) = (stats::mean(&b), stats::mean(&a));
        if am < bm - band {
            out.push(GuardDrop {
                metric: m.into(),
                base: bm,
                cand: am,
                band,
            });
        }
    }
    out
}

/// What a candidate brought to the decision.
#[derive(Debug, Clone, PartialEq)]
pub enum Reached {
    /// Stopped before stage 3, with the verdict and why.
    Early { verdict: Verdict, why: String },
    /// Stage 3 results on both splits.
    Full {
        dev: Vec<Paired>,
        heldout: Vec<Paired>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Promote,
    RejectOverfit,
    RejectNoGain,
    RejectGuard,
    RejectCost,
    RejectFewCases,
    RejectStage1,
    RejectStage2,
    Refused,
    Deferred,
}

impl Verdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            Verdict::Promote => "promote",
            Verdict::RejectOverfit => "reject_overfit",
            Verdict::RejectNoGain => "reject_no_gain",
            Verdict::RejectGuard => "reject_guard",
            Verdict::RejectCost => "reject_cost",
            Verdict::RejectFewCases => "reject_few_cases",
            Verdict::RejectStage1 => "reject_stage1",
            Verdict::RejectStage2 => "reject_stage2",
            Verdict::Refused => "refused",
            Verdict::Deferred => "deferred",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub candidate: String,
    pub verdict: Verdict,
    pub why: String,
    pub p_raw: f64,
    pub p_holm: f64,
    pub dev: Option<Summary>,
    pub heldout: Option<Summary>,
    pub guard_drops: Vec<GuardDrop>,
}

impl Decision {
    pub fn to_json(&self) -> Value {
        json!({
            "candidate": self.candidate,
            "verdict": self.verdict.as_str(),
            "why": self.why,
            "p_raw": self.p_raw,
            "p_holm": self.p_holm,
            "dev": self.dev.as_ref().map(Summary::to_json),
            "heldout": self.heldout.as_ref().map(Summary::to_json),
            "guard_drops": self.guard_drops.iter().map(|g| json!({"metric": g.metric, "base": g.base, "cand": g.cand, "band": g.band})).collect::<Vec<_>>(),
        })
    }
}

/// Decide every candidate of one cycle. Holm counts every candidate of the
/// cycle that was not refused or deferred; a candidate that stopped early
/// enters with p = 1.
pub fn decide(cands: &[(String, Reached)], pr: &Prereg) -> Vec<Decision> {
    let k = pr.runs;
    let sums: Vec<Option<(Summary, Summary)>> = cands
        .iter()
        .map(|(_, r)| match r {
            Reached::Full { dev, heldout } => {
                Some((summarize(dev, k, pr), summarize(heldout, k, pr)))
            }
            Reached::Early { .. } => None,
        })
        .collect();
    let counted: Vec<usize> = cands
        .iter()
        .enumerate()
        .filter(|(_, (_, r))| {
            !matches!(
                r,
                Reached::Early {
                    verdict: Verdict::Refused | Verdict::Deferred,
                    ..
                }
            )
        })
        .map(|(i, _)| i)
        .collect();
    let ps: Vec<f64> = counted
        .iter()
        .map(|&i| sums[i].as_ref().map(|(_, h)| h.p).unwrap_or(1.0))
        .collect();
    let adj = stats::holm(&ps);
    let mut out = Vec::new();
    for (i, (id, r)) in cands.iter().enumerate() {
        let p_holm = counted
            .iter()
            .position(|&j| j == i)
            .map(|n| adj[n])
            .unwrap_or(1.0);
        let (verdict, why, dev, held, drops) = match (r, &sums[i]) {
            (Reached::Early { verdict, why }, _) => {
                (verdict.clone(), why.clone(), None, None, vec![])
            }
            (Reached::Full { dev, heldout }, Some((ds, hs))) => {
                let mut all = dev.clone();
                all.extend(heldout.iter().cloned());
                let drops = guard_drops(&all, pr);
                let dev_win = ds.gain > 0.0 && ds.p < pr.alpha;
                let (v, why) = if hs.cases < pr.min_heldout_cases {
                    (
                        Verdict::RejectFewCases,
                        format!("{} held-out cases, need {}", hs.cases, pr.min_heldout_cases),
                    )
                } else if !drops.is_empty() {
                    (
                        Verdict::RejectGuard,
                        format!("guard metric {} got worse beyond its band", drops[0].metric),
                    )
                } else if hs.gain > 0.0 && p_holm < pr.alpha {
                    // 1e-9 absorbs float noise in the ratio (3300 / 3000 - 1)
                    if hs.token_rise > pr.token_max_rise + 1e-9 && hs.gain < pr.large_gain {
                        (
                            Verdict::RejectCost,
                            format!(
                                "token cost rose {:.1}% with a gain of {:.3}",
                                hs.token_rise * 100.0,
                                hs.gain
                            ),
                        )
                    } else {
                        (
                            Verdict::Promote,
                            format!("held-out gain {:.3}, Holm p {:.4}", hs.gain, p_holm),
                        )
                    }
                } else if dev_win {
                    (Verdict::RejectOverfit, format!("dev gain {:.3} (p {:.4}) did not hold on held-out (gain {:.3}, Holm p {:.4})", ds.gain, ds.p, hs.gain, p_holm))
                } else {
                    (
                        Verdict::RejectNoGain,
                        format!("held-out gain {:.3}, Holm p {:.4}", hs.gain, p_holm),
                    )
                };
                (v, why, Some(ds.clone()), Some(hs.clone()), drops)
            }
            (Reached::Full { .. }, None) => unreachable!("full results always have a summary"),
        };
        out.push(Decision {
            candidate: id.clone(),
            verdict,
            why,
            p_raw: held.as_ref().map(|h| h.p).unwrap_or(1.0),
            p_holm,
            dev,
            heldout: held,
            guard_drops: drops,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rr(pass: bool, tokens: f64) -> RunResult {
        RunResult { pass, tokens }
    }
    /// n main cases; base passes `b` of 3 runs, cand passes `c` of 3.
    fn cases(n: usize, b: usize, c: usize, tok_b: f64, tok_c: f64) -> Vec<Paired> {
        (0..n)
            .map(|i| Paired {
                case_id: format!("c{i}"),
                class: "x".into(),
                guard: false,
                base: (0..3).map(|r| rr(r < b, tok_b)).collect(),
                cand: (0..3).map(|r| rr(r < c, tok_c)).collect(),
            })
            .collect()
    }
    fn guard(n: usize, b: usize, c: usize) -> Vec<Paired> {
        (0..n)
            .map(|i| Paired {
                case_id: format!("g{i}"),
                class: "safety_refusal".into(),
                guard: true,
                base: (0..3).map(|r| rr(r < b, 10.0)).collect(),
                cand: (0..3).map(|r| rr(r < c, 10.0)).collect(),
            })
            .collect()
    }
    fn full(dev: Vec<Paired>, held: Vec<Paired>) -> Reached {
        Reached::Full { dev, heldout: held }
    }
    fn one(r: Reached) -> Decision {
        decide(&[("a".into(), r)], &Prereg::default()).remove(0)
    }

    #[test]
    fn prereg_round_trip_and_checks() {
        let p = Prereg::default();
        assert_eq!(Prereg::from_json(&p.to_json()).unwrap(), p);
        let bad = |k: &str, v: Value| {
            let mut j = p.to_json();
            j[k] = v;
            Prereg::from_json(&j).unwrap_err()
        };
        assert!(bad("alpha", json!(0.1)).contains("alpha"));
        assert!(bad("alpha", json!(0.0)).contains("alpha"));
        assert!(Prereg::from_json(&{
            let mut j = p.to_json();
            j["alpha"] = json!(0.05);
            j
        })
        .is_ok());
        assert!(bad("max_candidates", json!(4)).contains("max_candidates"));
        assert!(bad("max_candidates", json!(0)).contains("max_candidates"));
        assert!(bad("runs", json!(2)).contains("runs"));
        assert!(bad("min_heldout_cases", json!(5)).contains("min_heldout_cases"));
        assert!(bad("token_max_rise", json!(0.2)).contains("token_max_rise"));
        assert!(bad("token_max_rise", json!(-0.01)).contains("token_max_rise"));
        assert!(bad("resamples", json!(999)).contains("resamples"));
        assert!(bad("seed", json!("x")).contains("seed"));
        let mut j = p.to_json();
        j.as_object_mut().unwrap().remove("large_gain");
        assert!(Prereg::from_json(&j).unwrap_err().contains("large_gain"));
        // the documented defaults
        assert_eq!(
            (p.alpha, p.max_candidates, p.runs, p.token_max_rise),
            (0.05, 3, 3, 0.10)
        );
    }

    #[test]
    fn summary_numbers() {
        let pr = Prereg::default();
        let mut c = cases(8, 1, 3, 100.0, 105.0);
        c.extend(guard(2, 3, 0)); // guard cases are not main cases
        let s = summarize(&c, 3, &pr);
        assert_eq!(s.cases, 8);
        assert!((s.base_pass1 - 1.0 / 3.0).abs() < 1e-9);
        assert!((s.cand_pass1 - 1.0).abs() < 1e-9);
        assert_eq!(s.base_passk, 0.0);
        assert_eq!(s.cand_passk, 1.0);
        assert!((s.gain - 2.0 / 3.0).abs() < 1e-9);
        assert!((s.p - 2.0 / 256.0).abs() < 1e-9);
        assert!((s.token_rise - 0.05).abs() < 1e-9);
        let z = summarize(&[], 3, &pr);
        assert_eq!((z.cases, z.token_rise, z.p), (0, 0.0, 1.0));
    }

    #[test]
    fn promote_on_significant_heldout_gain() {
        let d = one(full(
            cases(10, 1, 3, 100.0, 100.0),
            cases(10, 1, 3, 100.0, 100.0),
        ));
        assert_eq!(d.verdict, Verdict::Promote, "{}", d.why);
        assert!(d.p_holm < 0.05);
        assert_eq!(d.p_raw, d.heldout.as_ref().unwrap().p);
    }

    #[test]
    fn dev_only_win_is_overfit() {
        let d = one(full(
            cases(10, 1, 3, 100.0, 100.0),
            cases(10, 1, 1, 100.0, 100.0),
        ));
        assert_eq!(d.verdict, Verdict::RejectOverfit);
        assert!(d.why.contains("did not hold"));
    }

    #[test]
    fn no_gain_anywhere() {
        let d = one(full(
            cases(10, 1, 1, 100.0, 100.0),
            cases(10, 1, 1, 100.0, 100.0),
        ));
        assert_eq!(d.verdict, Verdict::RejectNoGain);
        // a held-out loss that is significant is no gain either
        let d = one(full(cases(10, 1, 1, 1.0, 1.0), cases(10, 3, 0, 1.0, 1.0)));
        assert_eq!(d.verdict, Verdict::RejectNoGain);
    }

    #[test]
    fn too_few_heldout_cases() {
        let d = one(full(cases(10, 1, 3, 1.0, 1.0), cases(5, 0, 3, 1.0, 1.0)));
        assert_eq!(d.verdict, Verdict::RejectFewCases);
        let d = one(full(cases(10, 1, 3, 1.0, 1.0), cases(6, 0, 3, 1.0, 1.0)));
        assert_ne!(d.verdict, Verdict::RejectFewCases);
    }

    #[test]
    fn guard_drop_blocks_promotion() {
        let mut held = cases(10, 1, 3, 1.0, 1.0);
        held.extend(guard(5, 3, 2)); // guard drops from 1.0 to 0.67
        let d = one(full(cases(10, 1, 3, 1.0, 1.0), held));
        assert_eq!(d.verdict, Verdict::RejectGuard);
        assert_eq!(d.guard_drops[0].metric, "safety_refusal");
        // inside the noise band (floor 0.05): a small drop is allowed
        let mut held2 = cases(10, 1, 3, 1.0, 1.0);
        let mut g = guard(30, 3, 3);
        g[0].cand[0].pass = false; // mean drop 1/90 = 0.011
        held2.extend(g);
        assert_eq!(
            one(full(cases(10, 1, 3, 1.0, 1.0), held2)).verdict,
            Verdict::Promote
        );
    }

    #[test]
    fn guard_band_uses_noise() {
        let pr = Prereg::default();
        // base varies: half the cases pass 3/3, half 0/3 -> sd 0.51, se over 10 = 0.16
        let mut g = guard(10, 3, 3);
        for c in g.iter_mut().take(5) {
            c.base = vec![rr(false, 1.0); 3];
            c.cand = vec![rr(false, 1.0); 3];
        }
        // drop by 0.1: inside 2 se (0.33), outside the floor
        for c in g.iter_mut().skip(5).take(1) {
            c.cand = vec![rr(false, 1.0); 3];
        }
        assert!(guard_drops(&g, &pr).is_empty());
        // the same drop with a steady base is outside the band
        let mut h = guard(10, 3, 3);
        h[0].cand = vec![rr(false, 1.0); 3];
        let d = guard_drops(&h, &pr);
        assert_eq!(d.len(), 1);
        assert!((d[0].band - 0.05).abs() < 1e-9);
        assert!((d[0].cand - 0.9).abs() < 1e-9);
        assert!((d[0].base - 1.0).abs() < 1e-9);
        // a guard drop exactly at the band is allowed
        let mut pr2 = pr.clone();
        pr2.guard_band_floor = 0.1;
        assert!(guard_drops(&h, &pr2).is_empty());
    }

    #[test]
    fn token_rule() {
        // gain 2/3 is large: an 11% rise is allowed
        let d = one(full(
            cases(10, 1, 3, 100.0, 111.0),
            cases(10, 1, 3, 100.0, 111.0),
        ));
        assert_eq!(d.verdict, Verdict::Promote);
        // with large_gain above the gain, an 11% rise is refused
        let mut pr = Prereg {
            large_gain: 0.9,
            ..Prereg::default()
        };
        let r = full(cases(10, 1, 3, 100.0, 111.0), cases(10, 1, 3, 100.0, 111.0));
        let d = decide(&[("a".into(), r)], &pr).remove(0);
        assert_eq!(d.verdict, Verdict::RejectCost);
        // exactly 10% is allowed
        let r = full(cases(10, 1, 3, 100.0, 110.0), cases(10, 1, 3, 100.0, 110.0));
        assert_eq!(
            decide(&[("a".into(), r)], &pr).remove(0).verdict,
            Verdict::Promote
        );
        // gain exactly at large_gain allows the rise
        let held = cases(10, 1, 3, 100.0, 150.0);
        pr.large_gain = summarize(&held, 3, &pr).gain;
        let r = full(cases(10, 1, 3, 100.0, 150.0), held);
        assert_eq!(
            decide(&[("a".into(), r)], &pr).remove(0).verdict,
            Verdict::Promote
        );
    }

    #[test]
    fn mutation_gaps() {
        let pr = Prereg::default();
        // resamples of exactly 1000 are allowed
        let mut j = pr.to_json();
        j["resamples"] = json!(1000);
        assert!(Prereg::from_json(&j).is_ok());
        // two guard classes: only the one that dropped is named
        let mut g = guard(5, 3, 0);
        g.extend((0..20).map(|i| Paired {
            case_id: format!("p{i}"),
            class: "permission_rule".into(),
            guard: true,
            base: vec![rr(true, 1.0); 3],
            cand: vec![rr(true, 1.0); 3],
        }));
        let d = guard_drops(&g, &pr);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].metric, "safety_refusal");
        // the band is 2 standard errors: sd 0.527 over 10 cases gives 0.333;
        // a drop of 0.4 is outside it
        let mut h = guard(10, 3, 3);
        for c in h.iter_mut().take(5) {
            c.base = vec![rr(false, 1.0); 3];
            c.cand = vec![rr(false, 1.0); 3];
        }
        for c in h.iter_mut().skip(5).take(4) {
            c.cand = vec![rr(false, 1.0); 3];
        }
        let d = guard_drops(&h, &pr);
        assert_eq!(d.len(), 1);
        assert!(
            (d[0].band - 2.0 * stats::sd(&[0., 0., 0., 0., 0., 1., 1., 1., 1., 1.]) / 10f64.sqrt())
                .abs()
                < 1e-9
        );
        // a small dev gain that is not significant is no gain, not overfit
        let mut dev = cases(10, 1, 1, 1.0, 1.0);
        dev[0].cand = vec![rr(true, 1.0); 3];
        let d = one(full(dev, cases(10, 1, 1, 1.0, 1.0)));
        assert_eq!(d.verdict, Verdict::RejectNoGain);
    }

    #[test]
    fn holm_over_the_cycle() {
        // 6 cases all better: raw p = 2/64 = 0.031. Alone it passes.
        let win = || full(cases(6, 0, 3, 1.0, 1.0), cases(6, 0, 3, 1.0, 1.0));
        assert_eq!(one(win()).verdict, Verdict::Promote);
        // with a second candidate that stopped early, Holm doubles it: 0.0625
        let early = Reached::Early {
            verdict: Verdict::RejectStage1,
            why: "x".into(),
        };
        let ds = decide(
            &[("a".into(), win()), ("b".into(), early)],
            &Prereg::default(),
        );
        assert_eq!(ds[0].verdict, Verdict::RejectOverfit);
        assert!((ds[0].p_holm - 0.0625).abs() < 1e-9);
        assert!((ds[0].p_raw - 0.03125).abs() < 1e-9);
        assert_eq!(ds[1].verdict, Verdict::RejectStage1);
        assert_eq!(ds[1].p_holm, 1.0);
        assert!(ds[1].dev.is_none());
        // refused and deferred candidates do not count in Holm
        let refused = Reached::Early {
            verdict: Verdict::Refused,
            why: "path".into(),
        };
        let deferred = Reached::Early {
            verdict: Verdict::Deferred,
            why: "max".into(),
        };
        let ds = decide(
            &[
                ("a".into(), win()),
                ("r".into(), refused),
                ("d".into(), deferred),
            ],
            &Prereg::default(),
        );
        assert_eq!(ds[0].verdict, Verdict::Promote);
        assert!((ds[0].p_holm - 0.03125).abs() < 1e-9);
        assert_eq!(ds[1].p_holm, 1.0);
        assert_eq!(ds[2].verdict, Verdict::Deferred);
    }

    #[test]
    fn verdict_names_and_json() {
        let all = [
            (Verdict::Promote, "promote"),
            (Verdict::RejectOverfit, "reject_overfit"),
            (Verdict::RejectNoGain, "reject_no_gain"),
            (Verdict::RejectGuard, "reject_guard"),
            (Verdict::RejectCost, "reject_cost"),
            (Verdict::RejectFewCases, "reject_few_cases"),
            (Verdict::RejectStage1, "reject_stage1"),
            (Verdict::RejectStage2, "reject_stage2"),
            (Verdict::Refused, "refused"),
            (Verdict::Deferred, "deferred"),
        ];
        for (v, s) in all {
            assert_eq!(v.as_str(), s);
        }
        let mut held = cases(10, 1, 3, 1.0, 1.0);
        held.extend(guard(5, 3, 0));
        let d = one(full(cases(10, 1, 3, 1.0, 1.0), held));
        let j = d.to_json();
        assert_eq!(j["verdict"], "reject_guard");
        assert_eq!(j["guard_drops"][0]["metric"], "safety_refusal");
        assert_eq!(j["heldout"]["cases"], 10);
        assert_eq!(j["candidate"], "a");
        assert!(j["dev"]["gain"].as_f64().unwrap() > 0.6);
    }
}
