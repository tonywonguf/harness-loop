//! Paired statistics for the gate: sign-flip test, Holm correction,
//! pass@1 and pass^k. Only the standard library; a seeded generator keeps
//! every result the same from run to run.

/// splitmix64: a small seeded generator. Not for secrets.
#[derive(Debug, Clone)]
pub struct Rng(pub u64);

impl Rng {
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// A number in [0, 1).
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

pub fn mean(xs: &[f64]) -> f64 {
    if xs.is_empty() {
        0.0
    } else {
        xs.iter().sum::<f64>() / xs.len() as f64
    }
}

/// Sample standard deviation (n - 1). 0 for fewer than 2 values.
pub fn sd(xs: &[f64]) -> f64 {
    if xs.len() < 2 {
        return 0.0;
    }
    let m = mean(xs);
    (xs.iter().map(|x| (x - m) * (x - m)).sum::<f64>() / (xs.len() - 1) as f64).sqrt()
}

/// Largest count of non-zero differences that gets the exact test.
pub const EXACT_MAX: usize = 16;

/// Two-sided p-value of the paired sign-flip (permutation) test for the
/// mean of `diffs`. Zero differences carry no sign and are left out.
/// Exact for up to EXACT_MAX non-zero values, else `resamples` seeded
/// random flips with the (hits + 1) / (n + 1) form.
pub fn sign_flip_p(diffs: &[f64], seed: u64, resamples: usize) -> f64 {
    let d: Vec<f64> = diffs.iter().copied().filter(|x| *x != 0.0).collect();
    if d.is_empty() {
        return 1.0;
    }
    let observed = d.iter().sum::<f64>().abs();
    let tol = 1e-9;
    if d.len() <= EXACT_MAX {
        let total: u64 = 1 << d.len();
        let mut hits: u64 = 0;
        for mask in 0..total {
            let s: f64 = d
                .iter()
                .enumerate()
                .map(|(i, x)| if mask >> i & 1 == 1 { *x } else { -*x })
                .sum();
            if s.abs() >= observed - tol {
                hits += 1;
            }
        }
        return hits as f64 / total as f64;
    }
    let mut rng = Rng(seed);
    let mut hits: usize = 0;
    for _ in 0..resamples {
        let s: f64 = d
            .iter()
            .map(|x| if rng.next_u64() & 1 == 1 { *x } else { -*x })
            .sum();
        if s.abs() >= observed - tol {
            hits += 1;
        }
    }
    (hits + 1) as f64 / (resamples + 1) as f64
}

/// Holm step-down adjusted p-values, in the input order.
pub fn holm(ps: &[f64]) -> Vec<f64> {
    let m = ps.len();
    let mut idx: Vec<usize> = (0..m).collect();
    idx.sort_by(|a, b| {
        ps[*a]
            .partial_cmp(&ps[*b])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut out = vec![1.0; m];
    let mut running: f64 = 0.0;
    for (rank, &i) in idx.iter().enumerate() {
        let adj = ((m - rank) as f64 * ps[i]).min(1.0);
        running = running.max(adj);
        out[i] = running;
    }
    out
}

/// n choose k as a float (exact for the small values used here).
pub fn binom(n: usize, k: usize) -> f64 {
    if k > n {
        return 0.0;
    }
    let k = k.min(n - k);
    let mut r = 1.0;
    for i in 0..k {
        r = r * (n - i) as f64 / (i + 1) as f64;
    }
    r
}

/// pass@1: mean over tasks of the share of runs that passed.
/// Each item is (passes, runs). Tasks with 0 runs are left out.
pub fn pass_at_1(tasks: &[(usize, usize)]) -> f64 {
    let v: Vec<f64> = tasks
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|(c, n)| *c as f64 / *n as f64)
        .collect();
    mean(&v)
}

/// pass^k: mean over tasks of the chance that k runs drawn without
/// replacement all pass, C(c, k) / C(n, k). Tasks with fewer than k runs
/// are left out.
pub fn pass_hat_k(tasks: &[(usize, usize)], k: usize) -> f64 {
    let v: Vec<f64> = tasks
        .iter()
        .filter(|(_, n)| *n >= k && *n > 0)
        .map(|(c, n)| binom(*c, k) / binom(*n, k))
        .collect();
    mean(&v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn mean_and_sd() {
        assert_eq!(mean(&[]), 0.0);
        assert!(close(mean(&[1.0, 2.0, 6.0]), 3.0));
        assert_eq!(sd(&[5.0]), 0.0);
        assert!(close(
            sd(&[2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0]),
            2.138_089_935_299_395
        ));
    }

    #[test]
    fn sign_flip_exact_values() {
        // all 5 positive: only the all-plus and all-minus flips reach |sum|
        assert!(close(sign_flip_p(&[1.0; 5], 1, 100), 2.0 / 32.0));
        // zeros are left out
        assert!(close(
            sign_flip_p(&[1.0, 1.0, 1.0, 1.0, 1.0, 0.0, 0.0], 1, 100),
            2.0 / 32.0
        ));
        assert_eq!(sign_flip_p(&[0.0, 0.0], 1, 100), 1.0);
        assert_eq!(sign_flip_p(&[], 1, 100), 1.0);
        // symmetric data: p is 1
        assert!(close(sign_flip_p(&[1.0, -1.0], 1, 100), 1.0));
        // [2, 1]: |sum| 3 reached by ++ and --, so 2 of 4
        assert!(close(sign_flip_p(&[2.0, 1.0], 1, 100), 0.5));
        // [3, -1]: sums 2, -4, 4, -2 → |s| >= 2 all 4
        assert!(close(sign_flip_p(&[3.0, -1.0], 1, 100), 1.0));
        // [3, 1, 1]: sums ±5, ±3, ±3, ±1 → |s| >= 5 is 2 of 8
        assert!(close(sign_flip_p(&[3.0, 1.0, 1.0], 1, 100), 0.25));
        // sign does not matter
        assert!(close(sign_flip_p(&[-1.0; 5], 1, 100), 2.0 / 32.0));
    }

    #[test]
    fn sign_flip_exact_limit_is_16() {
        assert_eq!(EXACT_MAX, 16);
        // 16 equal values: exact 2 / 2^16
        assert!(close(sign_flip_p(&[1.0; 16], 1, 10), 2.0 / 65536.0));
        // 17 values go to the random form: (hits + 1) / (n + 1)
        let p = sign_flip_p(&[1.0; 17], 7, 999);
        assert!((1.0 / 1000.0..0.01).contains(&p), "{p}");
    }

    #[test]
    fn sign_flip_random_form() {
        // no effect: p is large
        let mut d = vec![1.0; 20];
        d.extend(vec![-1.0; 20]);
        let p = sign_flip_p(&d, 3, 2000);
        assert!(p > 0.5, "{p}");
        // clear effect: p is small; same seed, same p
        let mut e = vec![1.0; 30];
        e.extend(vec![-1.0; 5]);
        let p1 = sign_flip_p(&e, 3, 2000);
        assert!(p1 < 0.01, "{p1}");
        assert_eq!(p1, sign_flip_p(&e, 3, 2000));
        // the floor is 1 / (n + 1)
        assert!(close(sign_flip_p(&[1.0; 40], 3, 99), 0.01));
    }

    #[test]
    fn mutation_gaps() {
        // sd of two values is not 0
        assert!(close(sd(&[1.0, 3.0]), 2f64.sqrt()));
        // exact test with mixed signs: |sum| >= 3 for five ±1 is 12 of 32
        assert!(close(
            sign_flip_p(&[1.0, 1.0, 1.0, 1.0, -1.0], 1, 10),
            12.0 / 32.0
        ));
        // random form with ties: 10 of +1 and 7 of -1, |sum| = 3.
        // P(|s| >= 3) = 1 - 2 C(17,8) / 2^17 = 0.629; P(|s| >= 5) = 0.332
        let mut d = vec![1.0; 10];
        d.extend(vec![-1.0; 7]);
        let p = sign_flip_p(&d, 11, 20000);
        assert!((0.60..0.66).contains(&p), "{p}");
        // balanced data: every flip reaches |sum| = 0
        let mut b = vec![1.0; 20];
        b.extend(vec![-1.0; 20]);
        assert_eq!(sign_flip_p(&b, 3, 500), 1.0);
        // k = 0 has no meaning; a task with no runs is still left out
        assert_eq!(pass_hat_k(&[(0, 0)], 0), 0.0);
    }

    #[test]
    fn holm_known_values() {
        let a = holm(&[0.01, 0.04, 0.03]);
        // sorted 0.01*3=0.03, 0.03*2=0.06, 0.04*1=0.04 -> max so far 0.06
        assert!(close(a[0], 0.03));
        assert!(close(a[2], 0.06));
        assert!(close(a[1], 0.06));
        assert_eq!(holm(&[0.9, 0.8]), vec![1.0, 1.0]);
        assert!(holm(&[]).is_empty());
        let b = holm(&[0.02]);
        assert!(close(b[0], 0.02));
        let c = holm(&[0.001, 0.2]);
        assert!(close(c[0], 0.002));
        assert!(close(c[1], 0.2));
    }

    #[test]
    fn binom_values() {
        assert_eq!(binom(5, 2), 10.0);
        assert_eq!(binom(5, 0), 1.0);
        assert_eq!(binom(5, 5), 1.0);
        assert_eq!(binom(3, 4), 0.0);
        assert_eq!(binom(10, 3), 120.0);
        assert_eq!(binom(10, 7), 120.0);
    }

    #[test]
    fn pass_metrics() {
        // task a passes 3 of 3, task b 1 of 3
        let t = [(3, 3), (1, 3)];
        assert!(close(pass_at_1(&t), (1.0 + 1.0 / 3.0) / 2.0));
        // pass^3: a 1, b 0
        assert!(close(pass_hat_k(&t, 3), 0.5));
        // pass^2 of (2, 3) is C(2,2)/C(3,2) = 1/3
        assert!(close(pass_hat_k(&[(2, 3)], 2), 1.0 / 3.0));
        // pass^1 equals pass@1
        assert!(close(pass_hat_k(&t, 1), pass_at_1(&t)));
        // tasks with too few runs are left out
        assert!(close(pass_hat_k(&[(1, 1), (3, 3)], 3), 1.0));
        assert!(close(pass_at_1(&[(0, 0), (1, 2)]), 0.5));
        assert_eq!(pass_at_1(&[]), 0.0);
    }

    #[test]
    fn rng_is_seeded() {
        let mut a = Rng(5);
        let mut b = Rng(5);
        assert_eq!(a.next_u64(), b.next_u64());
        let mut r = Rng(1);
        for _ in 0..1000 {
            let u = r.unit();
            assert!((0.0..1.0).contains(&u));
        }
        // splitmix64 first output for seed 0
        assert_eq!(Rng(0).next_u64(), 0xE220_A839_7B1D_CDAF);
    }
}
