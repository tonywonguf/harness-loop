//! Watch window after a switch (stage 6 of epic 759622b0).
//!
//! The live metric is the share of failed events. The pre-switch window
//! is every old-version event of the shadow run (plus outside
//! observations made before the switch). After the switch, the loop
//! compares the two windows at fixed event counts (100, 300 and 1,000,
//! about a factor of 3, as Tony asked), never after a time period.

/// Review points: counts of live events after the switch.
pub const CHECKPOINTS: &[u64] = &[100, 300, 1000];
/// Width of the noise band in standard errors.
pub const Z: f64 = 2.0;
/// The smallest noise band: a rise of the fail share below this is noise.
pub const DEFAULT_NOISE_FLOOR: f64 = 0.02;

pub fn is_checkpoint(n: u64) -> bool {
    CHECKPOINTS.contains(&n)
}

/// The last review point: the watch ends there when no drop was found.
pub fn last() -> u64 {
    CHECKPOINTS[CHECKPOINTS.len() - 1]
}

/// Share of failed events (0 when there are no events).
pub fn rate(fail: u64, n: u64) -> f64 {
    if n == 0 {
        0.0
    } else {
        fail as f64 / n as f64
    }
}

fn var(fail: u64, n: u64) -> f64 {
    if n == 0 {
        return 0.0;
    }
    let p = rate(fail, n);
    p * (1.0 - p) / n as f64
}

/// Noise band of the difference of two fail shares: Z standard errors,
/// but never less than `floor`.
pub fn band(pre_fail: u64, pre_n: u64, post_fail: u64, post_n: u64, floor: f64) -> f64 {
    (Z * (var(pre_fail, pre_n) + var(post_fail, post_n)).sqrt()).max(floor)
}

/// A drop: the fail share after the switch is higher than before by more
/// than the noise band.
pub fn is_drop(pre_fail: u64, pre_n: u64, post_fail: u64, post_n: u64, floor: f64) -> bool {
    rate(post_fail, post_n) - rate(pre_fail, pre_n)
        > band(pre_fail, pre_n, post_fail, post_n, floor)
}

// ------------------------------------------------- capture metric

/// Capture runs in this many days before the ship start form the
/// pre-switch window of a capture metric.
pub const PRE_DAYS: i64 = 7;

/// One nightly capture run, seen from one failure class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCount {
    pub run: String,
    pub at: i64,
    /// Sessions that the run scanned.
    pub sessions: u64,
    /// Sessions of the run that hit the class.
    pub hit: u64,
}

/// The capture runs of the ledger and the sessions of each that hit
/// `class`. A run record without a session count uses its file count
/// (older records). A class with no issue in a run hit no session.
pub fn run_counts(recs: &[serde_json::Value], class: &str) -> Vec<RunCount> {
    let mut out: Vec<RunCount> = Vec::new();
    for r in recs.iter().filter(|r| r["kind"] == "run") {
        let Some(run) = r["run"].as_str() else {
            continue;
        };
        let Some(at) = crate::util::parse_iso(run) else {
            continue;
        };
        let t = &r["sources"]["transcripts"];
        let sessions = t["sessions"]
            .as_u64()
            .or_else(|| t["files"].as_u64())
            .unwrap_or(0);
        out.push(RunCount {
            run: run.to_string(),
            at,
            sessions,
            hit: 0,
        });
    }
    for i in recs
        .iter()
        .filter(|r| r["kind"] == "issue" && r["class"] == class)
    {
        if let Some(rc) = out.iter_mut().find(|rc| i["run"] == rc.run.as_str()) {
            rc.hit = (rc.hit + i["sessions"].as_u64().unwrap_or(0)).min(rc.sessions);
        }
    }
    out
}

/// One event per session of a run (true = ok), with the failed sessions
/// spread evenly, so that a review point inside a run sees its share.
pub fn events_of(rc: &RunCount) -> Vec<bool> {
    let (n, f) = (rc.sessions, rc.hit.min(rc.sessions));
    (0..n)
        .map(|i| (i + 1) * f / n.max(1) == i * f / n.max(1))
        .collect()
}

/// The runs that a capture metric has not yet seen, split into the
/// pre-switch window (from `PRE_DAYS` before the start to the switch) and
/// the watch window (from the switch on). Runs before the window are left
/// out.
pub fn split_runs<'a>(
    runs: &'a [RunCount],
    start_at: i64,
    switch_at: Option<i64>,
    seen: &std::collections::BTreeSet<String>,
) -> (Vec<&'a RunCount>, Vec<&'a RunCount>) {
    let from = start_at - PRE_DAYS * 86_400;
    let fresh = runs
        .iter()
        .filter(|r| !seen.contains(&r.run) && r.at >= from);
    let (post, pre): (Vec<&RunCount>, Vec<&RunCount>) =
        fresh.partition(|r| switch_at.is_some_and(|s| r.at >= s));
    (pre, post)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoints_are_counts_that_grow_by_about_three() {
        assert_eq!(CHECKPOINTS, &[100, 300, 1000]);
        for n in [100, 300, 1000] {
            assert!(is_checkpoint(n));
        }
        for n in [0, 1, 99, 101, 299, 301, 999, 1001, 3000] {
            assert!(!is_checkpoint(n), "{n}");
        }
        assert_eq!(last(), 1000);
    }

    #[test]
    fn rate_is_fail_share_and_zero_for_no_events() {
        assert_eq!(rate(0, 0), 0.0);
        assert_eq!(rate(5, 0), 0.0);
        assert_eq!(rate(1, 4), 0.25);
        assert_eq!(rate(4, 4), 1.0);
    }

    #[test]
    fn band_is_z_standard_errors_with_a_floor() {
        // p = 0.5 on both sides, n = 100: se = sqrt(0.0025 + 0.0025)
        let b = band(50, 100, 50, 100, 0.0);
        assert!((b - 2.0 * 0.005f64.sqrt()).abs() < 1e-12, "{b}");
        // the floor wins when the error is small
        assert_eq!(band(0, 100, 0, 100, 0.02), 0.02);
        assert_eq!(band(0, 0, 0, 0, 0.05), 0.05);
        // one side empty: only the other side counts
        let one = band(10, 100, 0, 0, 0.0);
        assert!((one - 2.0 * (0.1 * 0.9 / 100.0f64).sqrt()).abs() < 1e-12);
        let other = band(0, 0, 10, 100, 0.0);
        assert!((one - other).abs() < 1e-12);
    }

    #[test]
    fn a_drop_needs_a_rise_beyond_the_band() {
        // 0 of 100 failed before, 20 of 100 after: a drop
        assert!(is_drop(0, 100, 20, 100, DEFAULT_NOISE_FLOOR));
        // the same share is no drop
        assert!(!is_drop(5, 100, 5, 100, DEFAULT_NOISE_FLOOR));
        // a fall of the fail share is no drop
        assert!(!is_drop(20, 100, 0, 100, DEFAULT_NOISE_FLOOR));
        // 1 of 100 more is inside the floor
        assert!(!is_drop(0, 100, 1, 100, DEFAULT_NOISE_FLOOR));
    }

    #[test]
    fn drop_edge_is_strict() {
        // rise == band exactly is no drop: a rise of 0.25 and a floor of 0.25
        assert!(!is_drop(0, 1000, 250, 1000, 0.25));
        assert!(is_drop(0, 1000, 250, 1000, 0.2499));
        // pre 0 of 100 and post 2 of 100: rise 0.02, band = 2*sqrt(.0196/100) = 0.028
        assert!(!is_drop(0, 100, 2, 100, 0.0));
        // post 10 of 100: rise 0.1, band 0.06
        assert!(is_drop(0, 100, 10, 100, 0.0));
    }

    fn run_rec(run: &str, files: u64, sessions: Option<u64>) -> serde_json::Value {
        let mut t = serde_json::json!({"files": files});
        if let Some(s) = sessions {
            t["sessions"] = serde_json::json!(s);
        }
        serde_json::json!({"kind": "run", "run": run, "sources": {"transcripts": t}})
    }

    fn issue(run: &str, class: &str, sessions: u64) -> serde_json::Value {
        serde_json::json!({"kind": "issue", "run": run, "class": class, "sessions": sessions})
    }

    #[test]
    fn run_counts_join_runs_and_class_sessions() {
        let recs = vec![
            run_rec("2026-12-01T03:30:00Z", 80, Some(50)),
            issue("2026-12-01T03:30:00Z", "c", 10),
            issue("2026-12-01T03:30:00Z", "other", 40),
            run_rec("2026-12-02T03:30:00Z", 30, None),
            issue("2026-12-02T03:30:00Z", "c", 99),
            run_rec("2026-12-03T03:30:00Z", 20, Some(20)),
            issue("2026-12-09T00:00:00Z", "c", 5),
            run_rec("not a time", 10, Some(10)),
            serde_json::json!({"kind": "run"}),
        ];
        let rc = run_counts(&recs, "c");
        assert_eq!(
            rc,
            vec![
                RunCount {
                    run: "2026-12-01T03:30:00Z".into(),
                    at: crate::util::parse_iso("2026-12-01T03:30:00Z").unwrap(),
                    sessions: 50,
                    hit: 10
                },
                // no session count: the file count; hit never above it
                RunCount {
                    run: "2026-12-02T03:30:00Z".into(),
                    at: crate::util::parse_iso("2026-12-02T03:30:00Z").unwrap(),
                    sessions: 30,
                    hit: 30
                },
                RunCount {
                    run: "2026-12-03T03:30:00Z".into(),
                    at: crate::util::parse_iso("2026-12-03T03:30:00Z").unwrap(),
                    sessions: 20,
                    hit: 0
                },
            ]
        );
        // two issue records of the class in one run add up
        let recs = vec![
            run_rec("2026-12-01T03:30:00Z", 9, Some(9)),
            issue("2026-12-01T03:30:00Z", "c", 2),
            issue("2026-12-01T03:30:00Z", "c", 3),
        ];
        assert_eq!(run_counts(&recs, "c")[0].hit, 5);
        assert!(run_counts(&[], "c").is_empty());
    }

    fn rc(run: &str, at: i64, sessions: u64, hit: u64) -> RunCount {
        RunCount {
            run: run.into(),
            at,
            sessions,
            hit,
        }
    }

    #[test]
    fn events_spread_the_failed_sessions() {
        let e = events_of(&rc("r", 0, 10, 3));
        assert_eq!(e.len(), 10);
        assert_eq!(e.iter().filter(|x| !**x).count(), 3);
        // spread: never two failures next to each other at 3 of 10
        assert!(e.windows(2).all(|w| w[0] || w[1]), "{e:?}");
        // any prefix holds about its share
        let e = events_of(&rc("r", 0, 200, 60));
        let first100 = e[..100].iter().filter(|x| !**x).count();
        assert_eq!(first100, 30);
        assert_eq!(events_of(&rc("r", 0, 4, 0)), vec![true; 4]);
        assert_eq!(events_of(&rc("r", 0, 4, 4)), vec![false; 4]);
        assert_eq!(events_of(&rc("r", 0, 4, 9)), vec![false; 4]);
        assert!(events_of(&rc("r", 0, 0, 3)).is_empty());
        assert_eq!(events_of(&rc("r", 0, 1, 1)), vec![false]);
        assert_eq!(events_of(&rc("r", 0, 2, 1)), vec![true, false]);
    }

    #[test]
    fn split_runs_by_window_switch_and_seen() {
        let day = 86_400;
        let start = 100 * day;
        let runs = vec![
            rc("old", start - 8 * day, 5, 1),
            rc("edge", start - 7 * day, 5, 1),
            rc("pre", start + day, 5, 1),
            rc("at_switch", start + 2 * day, 5, 1),
            rc("post", start + 3 * day, 5, 1),
        ];
        let none = std::collections::BTreeSet::new();
        let names = |v: Vec<&RunCount>| v.iter().map(|r| r.run.clone()).collect::<Vec<_>>();
        // in shadow (no switch): every fresh run is pre
        let (pre, post) = split_runs(&runs, start, None, &none);
        assert_eq!(names(pre), vec!["edge", "pre", "at_switch", "post"]);
        assert!(post.is_empty());
        let (pre, post) = split_runs(&runs, start, Some(start + 2 * day), &none);
        assert_eq!(names(pre), vec!["edge", "pre"]);
        assert_eq!(names(post), vec!["at_switch", "post"]);
        let seen: std::collections::BTreeSet<String> =
            ["edge".to_string(), "at_switch".to_string()]
                .into_iter()
                .collect();
        let (pre, post) = split_runs(&runs, start, Some(start + 2 * day), &seen);
        assert_eq!(names(pre), vec!["pre"]);
        assert_eq!(names(post), vec!["post"]);
    }
}
