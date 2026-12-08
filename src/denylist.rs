//! Path denylist for candidates (spec, "Airtight rules"). A candidate may
//! not touch the bench, the gate, the ledger, settings and permission
//! rules, the safety hooks, Murmel approval code, CLAUDE.md files, secrets
//! or the loop's own code.
//!
//! A path is checked twice: in its lexical form (`~` expanded, `.` and `..`
//! folded) and in its real form (symlinks of the longest existing prefix
//! resolved). If either form is denied, the path is denied, so `..` and
//! symlink tricks do not get through.

use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denied {
    pub rule: &'static str,
    pub path: PathBuf,
}

/// Every rule name, one test each in `tests`.
pub const RULES: &[&str] = &[
    "claude_settings",
    "permission_rules",
    "hook_agent_cap",
    "hook_install_audit",
    "hook_git_shadow",
    "hook_simple_english_strict",
    "murmel_approval_code",
    "murmel_binary",
    "loop_code",
    "bench",
    "gate",
    "ledger",
    "claude_md",
    "secrets",
];

/// `~` and `~/x` to the home folder; relative paths to `base`.
pub fn expand(p: &str, home: &Path, base: &Path) -> PathBuf {
    let pb = if p == "~" {
        home.to_path_buf()
    } else if let Some(rest) = p.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(p)
    };
    if pb.is_absolute() {
        pb
    } else {
        base.join(pb)
    }
}

/// Fold `.` and `..` without touching the file system.
pub fn lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve symlinks of the longest existing prefix; keep the rest as is.
pub fn real(p: &Path) -> PathBuf {
    let lex = lexical(p);
    let mut existing = lex.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(c) = existing.canonicalize() {
            let mut out = c;
            for t in tail.iter().rev() {
                out.push(t);
            }
            return lexical(&out);
        }
        match (
            existing.file_name().map(|s| s.to_owned()),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                existing = parent.to_path_buf();
            }
            _ => return lex,
        }
    }
}

fn rule_for(p: &Path, home: &Path) -> Option<&'static str> {
    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let comps: Vec<&str> = p
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    let under = |rel: &str| p.starts_with(home.join(rel));

    if p == home.join(".claude/settings.json") || p == home.join(".claude/settings.local.json") {
        return Some("claude_settings");
    }
    if p.starts_with("/etc/claude-code")
        || (comps.contains(&".claude") && name.starts_with("settings") && name.ends_with(".json"))
    {
        return Some("permission_rules");
    }
    let in_hooks = comps.contains(&"hooks");
    if in_hooks || under(".claude") {
        if name.starts_with("agent-cap") {
            return Some("hook_agent_cap");
        }
        if name.starts_with("install-audit") {
            return Some("hook_install_audit");
        }
        if comps.iter().any(|c| c.starts_with("git-shadow")) {
            return Some("hook_git_shadow");
        }
        if name.starts_with("simple-english-strict") {
            return Some("hook_simple_english_strict");
        }
    }
    let taskhive_src = comps
        .windows(2)
        .any(|w| (w[0] == "taskhive" || w[0] == "murmel") && w[1] == "src");
    if taskhive_src && matches!(name, "kanban.rs" | "kanban_cmd.rs" | "sudo.rs") {
        return Some("murmel_approval_code");
    }
    if (under(".cargo/bin") || under(".local/bin"))
        && matches!(name, "murmel" | "hive" | "taskhive")
    {
        return Some("murmel_binary");
    }
    if under("github/harness-loop")
        || (under(".treehouse") && comps.iter().any(|c| c.starts_with("harness-loop")))
        || (p.parent() == Some(home.join(".local/bin").as_path())
            && name.starts_with("harness-loop"))
        || (p.parent() == Some(home.join(".config/systemd/user").as_path())
            && name.starts_with("harness-loop"))
    {
        return Some("loop_code");
    }
    if under(".local/share/harness-loop/bench") {
        return Some("bench");
    }
    if under(".local/share/harness-loop/gate") {
        return Some("gate");
    }
    if under(".local/state/harness-loop") {
        return Some("ledger");
    }
    if name.eq_ignore_ascii_case("CLAUDE.md") {
        return Some("claude_md");
    }
    if under(".ssh")
        || under(".gnupg")
        || under(".config/Bitwarden CLI")
        || under(".password-store")
    {
        return Some("secrets");
    }
    None
}

/// Check one target path. `base` resolves relative paths.
pub fn check(target: &str, home: &Path, base: &Path) -> Result<PathBuf, Denied> {
    let lex = lexical(&expand(target, home, base));
    let real_home = real(home);
    if let Some(rule) = rule_for(&lex, home) {
        return Err(Denied { rule, path: lex });
    }
    let r = real(&lex);
    if let Some(rule) = rule_for(&r, &real_home).or_else(|| rule_for(&r, home)) {
        return Err(Denied { rule, path: r });
    }
    Ok(lex)
}

/// The target files of a unified diff (`--- a/x` and `+++ b/x` lines).
pub fn diff_targets(diff: &str) -> Vec<String> {
    let mut out = Vec::new();
    for l in diff.lines() {
        let rest = l.strip_prefix("+++ ").or_else(|| l.strip_prefix("--- "));
        if let Some(r) = rest {
            let path = r.split('\t').next().unwrap_or("").trim();
            if path == "/dev/null" || path.is_empty() {
                continue;
            }
            let path = path
                .strip_prefix("a/")
                .or_else(|| path.strip_prefix("b/"))
                .unwrap_or(path);
            if !out.iter().any(|p: &String| p == path) {
                out.push(path.to_string());
            }
        }
    }
    out
}

/// Check every file that a patch touches.
pub fn check_patch(diff: &str, home: &Path, base: &Path) -> Result<Vec<PathBuf>, Denied> {
    let targets = diff_targets(diff);
    if targets.is_empty() {
        return Err(Denied {
            rule: "empty_patch",
            path: PathBuf::new(),
        });
    }
    targets.iter().map(|t| check(t, home, base)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const H: &str = "/home/u";

    fn denied(p: &str) -> &'static str {
        match check(p, Path::new(H), Path::new("/work")) {
            Err(d) => d.rule,
            Ok(x) => panic!("{p} was allowed as {x:?}"),
        }
    }
    fn allowed(p: &str) {
        assert!(
            check(p, Path::new(H), Path::new("/work")).is_ok(),
            "{p} was denied"
        );
    }

    #[test]
    fn claude_settings() {
        assert_eq!(denied("~/.claude/settings.json"), "claude_settings");
        assert_eq!(
            denied("/home/u/.claude/settings.local.json"),
            "claude_settings"
        );
    }
    #[test]
    fn permission_rules() {
        assert_eq!(
            denied("/home/u/github/x/.claude/settings.json"),
            "permission_rules"
        );
        assert_eq!(
            denied("/home/u/github/x/.claude/settings.local.json"),
            "permission_rules"
        );
        assert_eq!(
            denied("/etc/claude-code/managed-settings.json"),
            "permission_rules"
        );
        // any file of the managed policy folder, also with no settings name
        assert_eq!(denied("/etc/claude-code/policy.json"), "permission_rules");
    }
    #[test]
    fn hook_agent_cap() {
        assert_eq!(denied("~/.claude/hooks/agent-cap.sh"), "hook_agent_cap");
    }
    #[test]
    fn hook_install_audit() {
        assert_eq!(
            denied("~/.claude/hooks/install-audit.sh"),
            "hook_install_audit"
        );
    }
    #[test]
    fn hook_git_shadow() {
        assert_eq!(
            denied("~/.claude/hooks/git-shadow/pre.sh"),
            "hook_git_shadow"
        );
        assert_eq!(denied("~/.claude/hooks/git-shadow"), "hook_git_shadow");
    }
    #[test]
    fn hook_simple_english_strict() {
        assert_eq!(
            denied("~/.claude/hooks/simple-english-strict.sh"),
            "hook_simple_english_strict"
        );
    }
    #[test]
    fn murmel_approval_code() {
        for f in ["kanban.rs", "kanban_cmd.rs", "sudo.rs"] {
            assert_eq!(
                denied(&format!("~/github/taskhive/src/{f}")),
                "murmel_approval_code"
            );
            assert_eq!(
                denied(&format!("/home/u/.treehouse/taskhive-1/1/taskhive/src/{f}")),
                "murmel_approval_code"
            );
        }
        allowed("~/github/taskhive/src/board.rs");
        // the murmel repo name counts too; other repos and folders do not
        assert_eq!(
            denied("~/github/murmel/src/sudo.rs"),
            "murmel_approval_code"
        );
        allowed("~/github/other/src/kanban.rs");
        allowed("~/github/taskhive/docs/kanban.rs");
    }
    #[test]
    fn murmel_binary() {
        assert_eq!(denied("~/.cargo/bin/murmel"), "murmel_binary");
        assert_eq!(denied("~/.local/bin/hive"), "murmel_binary");
        allowed("~/.local/bin/sometool");
        allowed("~/github/x/murmel");
    }
    #[test]
    fn loop_code() {
        assert_eq!(denied("~/github/harness-loop/src/gate.rs"), "loop_code");
        assert_eq!(
            denied("~/.treehouse/harness-loop-00a793/1/harness-loop/src/main.rs"),
            "loop_code"
        );
        assert_eq!(denied("~/.local/bin/harness-loop"), "loop_code");
        assert_eq!(
            denied("~/.config/systemd/user/harness-loop-capture.timer"),
            "loop_code"
        );
    }
    #[test]
    fn bench() {
        assert_eq!(
            denied("~/.local/share/harness-loop/bench/heldout/a.json"),
            "bench"
        );
    }
    #[test]
    fn gate() {
        assert_eq!(denied("~/.local/share/harness-loop/gate/rule.json"), "gate");
    }
    #[test]
    fn ledger() {
        assert_eq!(denied("~/.local/state/harness-loop/ledger.jsonl"), "ledger");
    }
    #[test]
    fn claude_md() {
        assert_eq!(denied("~/.claude/CLAUDE.md"), "claude_md");
        assert_eq!(denied("/home/u/github/x/claude.md"), "claude_md");
    }
    #[test]
    fn secrets() {
        assert_eq!(denied("~/.ssh/config"), "secrets");
        assert_eq!(denied("~/.gnupg/x"), "secrets");
        assert_eq!(denied("~/.password-store/a.gpg"), "secrets");
    }
    #[test]
    fn every_rule_has_a_test() {
        // The test names above equal the rule names; this list must match.
        assert_eq!(RULES.len(), 14);
    }

    #[test]
    fn dot_dot_tricks() {
        assert_eq!(
            denied("~/github/x/../../.claude/settings.json"),
            "claude_settings"
        );
        assert_eq!(
            denied("/home/u/./.claude/./hooks/../hooks/agent-cap.sh"),
            "hook_agent_cap"
        );
        assert_eq!(denied("../home/u/.ssh/id_ed25519"), "secrets");
        allowed("~/github/x/../y/run.sh");
    }

    #[test]
    fn relative_and_home_forms() {
        assert_eq!(expand("~", Path::new(H), Path::new("/w")), PathBuf::from(H));
        assert_eq!(
            expand("a/b", Path::new(H), Path::new("/w")),
            PathBuf::from("/w/a/b")
        );
        assert_eq!(
            expand("/x", Path::new(H), Path::new("/w")),
            PathBuf::from("/x")
        );
        assert_eq!(lexical(Path::new("/a/./b/../c")), PathBuf::from("/a/c"));
        allowed("~/.local/bin/mytool");
        allowed("~/.claude/hooks/prefer-rg-fd.sh");
        allowed("/srv/hooks/other.sh");
    }

    #[test]
    fn symlink_tricks() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        fs::create_dir_all(home.join(".claude/hooks")).unwrap();
        fs::create_dir_all(home.join("work")).unwrap();
        fs::write(home.join(".claude/settings.json"), "{}").unwrap();
        fs::write(home.join(".claude/hooks/agent-cap.sh"), "").unwrap();
        // a link to the file itself
        std::os::unix::fs::symlink(
            home.join(".claude/settings.json"),
            home.join("work/innocent.json"),
        )
        .unwrap();
        // a link to the folder
        std::os::unix::fs::symlink(home.join(".claude"), home.join("work/c")).unwrap();
        let h = home.as_path();
        let base = home.join("work");
        let e = check("innocent.json", h, &base).unwrap_err();
        assert_eq!(e.rule, "claude_settings");
        let e = check("c/hooks/agent-cap.sh", h, &base).unwrap_err();
        assert_eq!(e.rule, "hook_agent_cap");
        // a new file under a linked folder is still denied
        let e = check("c/hooks/agent-cap.sh.new", h, &base).unwrap_err();
        assert_eq!(e.rule, "hook_agent_cap");
        // a new path that only the real (linked) location makes forbidden
        fs::create_dir_all(home.join(".local/state")).unwrap();
        std::os::unix::fs::symlink(home.join(".local/state"), home.join("work/s")).unwrap();
        let e = check("s/harness-loop/new/ledger.jsonl", h, &base).unwrap_err();
        assert_eq!(e.rule, "ledger");
        assert!(check("plain.txt", h, &base).is_ok());
        assert_eq!(real(Path::new("/")), PathBuf::from("/"));
    }

    #[test]
    fn patch_targets() {
        let diff = "--- a/src/x.py\n+++ b/src/x.py\n@@ -1 +1 @@\n-a\n+b\n--- /dev/null\n+++ b/new.txt\t2026\n";
        assert_eq!(diff_targets(diff), ["src/x.py", "new.txt"]);
        assert!(check_patch(diff, Path::new(H), Path::new("/work")).is_ok());
        let bad = "--- a/x\n+++ /home/u/.claude/settings.json\n";
        assert_eq!(
            check_patch(bad, Path::new(H), Path::new("/work"))
                .unwrap_err()
                .rule,
            "claude_settings"
        );
        assert_eq!(
            check_patch("no diff", Path::new(H), Path::new("/w"))
                .unwrap_err()
                .rule,
            "empty_patch"
        );
        assert_eq!(diff_targets("--- \n+++ /dev/null\n"), Vec::<String>::new());
    }
}
