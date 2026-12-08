//! Redaction of secrets by pattern. Every string that goes into the ledger,
//! a report or a candidate file passes through `redact` first.

use regex::Regex;
use std::sync::OnceLock;

pub const MARK: &str = "[REDACTED]";

struct Rule {
    name: &'static str,
    re: Regex,
    /// Replacement text. `${k}` keeps the key part where a rule has one.
    rep: &'static str,
}

fn rules() -> &'static [Rule] {
    static R: OnceLock<Vec<Rule>> = OnceLock::new();
    R.get_or_init(|| {
        let r = |name, pat: &str, rep| Rule {
            name,
            re: Regex::new(pat).expect("redaction pattern"),
            rep,
        };
        vec![
            r(
                "private_key",
                r"-----BEGIN [A-Z ]*PRIVATE KEY-----(?s:.*?)(?:-----END [A-Z ]*PRIVATE KEY-----|\z)",
                MARK,
            ),
            r("anthropic_key", r"sk-ant-[A-Za-z0-9_\-]{10,}", MARK),
            r("openai_key", r"\bsk-[A-Za-z0-9_\-]{20,}", MARK),
            r(
                "github_token",
                r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})",
                MARK,
            ),
            r("aws_key_id", r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b", MARK),
            r("google_api_key", r"\bAIza[0-9A-Za-z_\-]{35}", MARK),
            r("slack_token", r"\bxox[abprs]-[A-Za-z0-9\-]{10,}", MARK),
            r(
                "jwt",
                r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}",
                MARK,
            ),
            r(
                "url_credentials",
                r"(?P<k>[a-zA-Z][a-zA-Z0-9+.\-]*://)[^/\s:@]+:[^/\s@]+@",
                "${k}[REDACTED]@",
            ),
            r(
                "bearer",
                r"(?i)(?P<k>\b(?:bearer|authorization:\s*basic)\s+)[A-Za-z0-9._~+/\-]{12,}=*",
                "${k}[REDACTED]",
            ),
            r(
                "env_secret",
                r"(?P<k>\b[A-Z][A-Z0-9_]*(?:TOKEN|SECRET|PASSWORD|PASSWD|API_KEY|APIKEY|SESSION|PRIVATE_KEY)=)[^\s'\x22]+",
                "${k}[REDACTED]",
            ),
            r(
                "key_value_secret",
                r#"(?i)(?P<k>\b(?:password|passwd|pwd|passphrase|secret|api[_\-]?key|access[_\-]?token|auth[_\-]?token|refresh[_\-]?token|client[_\-]?secret)\b["']?\s*[:=]\s*["']?)[^\s"',;}\[]{4,}"#,
                "${k}[REDACTED]",
            ),
        ]
    })
}

/// Names of all rules, in the order they run.
pub fn rule_names() -> Vec<&'static str> {
    rules().iter().map(|r| r.name).collect()
}

/// Replace every secret that a rule finds. Idempotent.
pub fn redact(s: &str) -> String {
    let mut out = s.to_string();
    for rule in rules() {
        out = rule.re.replace_all(&out, rule.rep).into_owned();
    }
    out
}

/// Redact first, then fold white space, then cut to at most `max` characters.
/// The order matters: a cut first could split a key so that no rule sees it.
pub fn redact_trunc(s: &str, max: usize) -> String {
    let r = redact(s);
    let r = r.split_whitespace().collect::<Vec<_>>().join(" ");
    if r.chars().count() <= max {
        r
    } else {
        let mut t: String = r.chars().take(max).collect();
        t.push('…');
        t
    }
}

/// Redact, fold white space, and keep the head and the tail when the text
/// is long: the end of an error (for example the last line of a traceback)
/// often names the cause.
pub fn redact_head_tail(s: &str, max: usize) -> String {
    let r = redact(s);
    let r = r.split_whitespace().collect::<Vec<_>>().join(" ");
    let n = r.chars().count();
    if n <= max {
        return r;
    }
    let half = max / 2;
    let head: String = r.chars().take(half).collect();
    let tail: String = r.chars().skip(n - half).collect();
    format!("{head} … {tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gone(input: &str, secret: &str) {
        let out = redact(input);
        assert!(!out.contains(secret), "secret stays in: {out}");
        assert!(out.contains(MARK), "no mark in: {out}");
    }

    #[test]
    fn private_key_block() {
        let s = "x -----BEGIN OPENSSH PRIVATE KEY-----\nAAAAB3NzaC1yc2E\nzzz\n-----END OPENSSH PRIVATE KEY----- y";
        gone(s, "AAAAB3NzaC1yc2E");
        assert!(redact(s).ends_with(" y"));
    }
    #[test]
    fn private_key_block_cut_off() {
        gone(
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA",
            "MIIEpAIBAAKCAQEA",
        );
    }
    #[test]
    fn anthropic_key() {
        gone("key sk-ant-api03-AbCdEf123456_xyz-QQ", "AbCdEf123456");
    }
    #[test]
    fn openai_key() {
        gone("OPENAI sk-proj1234567890abcdefghijkl", "sk-proj1234567890");
    }
    #[test]
    fn github_tokens() {
        gone("ghp_0123456789abcdefghijABCDEFGHIJ", "ghp_0123456789");
        gone("gho_0123456789abcdefghijABCDEF", "gho_0123456789");
        gone("github_pat_11ABCDEFG0123456789_abcdefghij", "github_pat_11");
    }
    #[test]
    fn aws_key_id() {
        gone("aws AKIAIOSFODNN7EXAMPLE here", "AKIAIOSFODNN7EXAMPLE");
    }
    #[test]
    fn google_api_key() {
        gone("AIzaSyA1234567890abcdefghijklmnopqrstuv", "AIzaSyA12345");
    }
    #[test]
    fn slack_token() {
        gone("xoxb-1234567890-abcdefghij", "xoxb-1234567890");
    }
    #[test]
    fn jwt() {
        gone(
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
        );
    }
    #[test]
    fn url_credentials() {
        let out = redact("git clone https://tony:hunter2pass@github.com/x/y");
        assert!(!out.contains("hunter2pass"));
        assert!(out.contains("https://[REDACTED]@github.com"));
    }
    #[test]
    fn bearer() {
        let out = redact("curl -H 'Authorization: Bearer abcdef1234567890XYZ'");
        assert!(!out.contains("abcdef1234567890XYZ"));
        assert!(out.contains("Bearer [REDACTED]"));
    }
    #[test]
    fn env_secret() {
        let out = redact("export BW_SESSION=Zm9vYmFyYmF6cXV4 && GH_TOKEN=abc123def run");
        assert!(!out.contains("Zm9vYmFyYmF6cXV4"));
        assert!(!out.contains("abc123def"));
        assert!(out.contains("BW_SESSION=[REDACTED]"));
    }
    #[test]
    fn key_value_secret() {
        for (s, secret) in [
            ("password=hunter22", "hunter22"),
            ("Password: s3cr3tValue", "s3cr3tValue"),
            (r#"{"api_key": "abcd1234efgh"}"#, "abcd1234efgh"),
            ("client-secret = qwertyuiop", "qwertyuiop"),
        ] {
            gone(s, secret);
        }
    }
    #[test]
    fn plain_text_is_kept() {
        let s = "Exit code 1 zsh: command not found: rsync; the password field is empty";
        assert_eq!(redact(s), s);
    }
    #[test]
    fn idempotent() {
        let s = "password=hunter22 sk-ant-api03-AbCdEf123456 ghp_0123456789abcdefghijABCDEFGHIJ";
        let once = redact(s);
        assert_eq!(redact(&once), once);
    }
    #[test]
    fn rule_list_is_complete() {
        let names = rule_names();
        assert_eq!(names.len(), 12);
        assert_eq!(names[0], "private_key");
        assert_eq!(names[11], "key_value_secret");
    }
    #[test]
    fn head_and_tail() {
        let s = format!(
            "Traceback {} NameError: name 'json' is not defined password=hunter22",
            "x ".repeat(200)
        );
        let t = redact_head_tail(&s, 140);
        assert!(t.starts_with("Traceback x"));
        assert!(t.contains(" … "));
        assert!(t.ends_with("password=[REDACTED]"), "{t}");
        assert!(t.contains("NameError"), "{t}");
        assert_eq!(t.chars().count(), 140 + 3);
        assert_eq!(redact_head_tail("a  b", 10), "a b");
        assert_eq!(redact_head_tail("abcd", 4), "abcd");
    }

    #[test]
    fn trunc_after_redact() {
        let s = format!("{} sk-ant-api03-AbCdEf123456789", "a".repeat(10));
        let t = redact_trunc(&s, 15);
        assert!(!t.contains("sk-ant"));
        assert_eq!(t.chars().count(), 16);
        assert!(t.ends_with('…'));
        assert_eq!(redact_trunc("a  b\n c", 50), "a b c");
        assert_eq!(redact_trunc("abc", 3), "abc");
    }
}
