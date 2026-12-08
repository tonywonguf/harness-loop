//! Sort a tool error text into a failure class.
//!
//! The first rule that matches wins. Each class has a lane:
//! - `deterministic`: a script, path or flag error that a test can reproduce
//!   (fast lane, no bench).
//! - `behavioral`: the agent or a rule text must change (bench lane).
//! - `external`: limits and outside events; counted, not fixed by a patch.

use regex::Regex;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Deterministic,
    Behavioral,
    External,
}

impl Lane {
    pub fn as_str(self) -> &'static str {
        match self {
            Lane::Deterministic => "deterministic",
            Lane::Behavioral => "behavioral",
            Lane::External => "external",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Class {
    /// Class key, for example `command_not_found: rsync`.
    pub key: String,
    pub lane: Lane,
}

struct Rule {
    name: &'static str,
    re: Regex,
    lane: Lane,
    /// Add the first capture group to the key (`name: group`).
    sub: bool,
}

fn rules() -> &'static [Rule] {
    static R: OnceLock<Vec<Rule>> = OnceLock::new();
    R.get_or_init(|| {
        use Lane::*;
        let r = |name, pat: &str, lane, sub| Rule {
            name,
            re: Regex::new(pat).expect("class pattern"),
            lane,
            sub,
        };
        vec![
            r("worktree_create_failed", r"WorktreeCreate hook failed", Deterministic, false),
            r(
                "agent_cap_refusal",
                r"MB of available memory, and the limit is|Memory pressure is [\d.]+ percent|MB of free swap",
                External,
                false,
            ),
            r("sleep_blocked", r"Blocked: sleep \d+", Behavioral, false),
            r(
                "worktree_guard",
                r"session is isolated in the worktree|hasn't isolated|Could not verify worktree state|cannot create a worktree from a subagent",
                Behavioral,
                false,
            ),
            r(
                "hook_block",
                r"^(?:PreToolUse|PostToolUse|UserPromptSubmit|Stop|SubagentStop)(?::\w+)? hook (?:error|blocking error)[^:]*: (?:\[[^\]]*?([\w.\-]+\.(?:sh|py))[^\]]*\])?",
                Behavioral,
                true,
            ),
            r(
                "permission_denied_classifier",
                r"denied by the Claude Code auto mode classifier",
                Behavioral,
                false,
            ),
            r(
                "permission_denied_user",
                r"doesn't want to proceed|was rejected by the user|Permission to use \S+ has been denied|user denied",
                Behavioral,
                false,
            ),
            r("edit_not_read", r"has not been read yet|modified since (?:it was )?read", Behavioral, false),
            r("edit_no_match", r"String to replace not found", Behavioral, false),
            r("edit_many_matches", r"Found \d+ matches of the string", Behavioral, false),
            r("tool_input_invalid", r"InputValidationError|Invalid tool parameters", Behavioral, false),
            r("file_too_large", r"exceeds maximum allowed|too large to read|exceeds the token limit", Behavioral, false),
            r(
                "timeout",
                r"(?i)did not complete within|timed out|\btimeout\b.*\bexpired",
                Behavioral,
                false,
            ),
            r(
                "command_not_found",
                r"(?:command not found: ([\w.\-]+)|([\w.\-]+): command not found(?:$|[^:])|exec: \x22?([\w.\-]+)\x22?: executable file not found|failed to run command ['‘]([\w.\-]+)['’])",
                Deterministic,
                true,
            ),
            r(
                "bad_flag",
                r"(?i)unknown option|unrecognized option|invalid option|unexpected argument|cannot be used with|unknown flag|unknown shorthand flag|illegal option|unrecognized arguments",
                Deterministic,
                false,
            ),
            r(
                "script_error",
                r"(?m)Traceback \(most recent call last\)|panicked at|^\s*(?:SyntaxError|NameError|ModuleNotFoundError|ImportError|ReferenceError|TypeError|ValueError|KeyError|AttributeError|IndexError|ZeroDivisionError)\b",
                Deterministic,
                false,
            ),
            r(
                "shell_syntax",
                r"unmatched [\x22'`]|syntax error near|parse error near|unexpected EOF|bad substitution|unbound variable",
                Deterministic,
                false,
            ),
            r("jq_error", r"jq: error|jq: \d+ compile error", Deterministic, false),
            r(
                "bad_path",
                r"(?i)no such file or directory|cannot access|cannot stat|does not exist|not a directory|ENOENT",
                Deterministic,
                false,
            ),
            r("test_failure", r"test result: FAILED|\b\d+ failed\b|AssertionError|FAILED ", Behavioral, false),
            r("lint_failure", r"warning: |error\[E\d+\]|\bclippy\b|\bruff\b|F\d{3} ", Behavioral, false),
            r("exit_nonzero", r"^Exit code (\d+)", Behavioral, true),
        ]
    })
}

/// Words of a text, lower case, digits and hex ids replaced, at most `n`.
pub fn shape(s: &str, n: usize) -> String {
    static NUM: OnceLock<Regex> = OnceLock::new();
    let num = NUM.get_or_init(|| Regex::new(r"[0-9a-f]{8,}|\d+").unwrap());
    let low = s.to_lowercase();
    let cleaned = num.replace_all(&low, "N");
    cleaned
        .split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .filter(|w| !w.is_empty())
        .take(n)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The program whose exit code a shell command returns: the first word of
/// the last command of the line (after `|`, `;`, `&&`, `||` or a newline),
/// past `cd`, `VAR=value`, and wrappers such as `nice`, `timeout N` or `env`.
pub fn program_of(cmd: &str) -> String {
    static SPLIT: OnceLock<Regex> = OnceLock::new();
    let split = SPLIT.get_or_init(|| Regex::new(r"\|\||&&|[|;\n]").unwrap());
    let segments: Vec<&str> = split
        .split(cmd)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    // `a && echo ok` fails in `a`: a trailing echo, printf or true cannot be
    // the program that failed, so look further back.
    let mut fallback = String::new();
    for seg in segments.iter().rev() {
        let p = first_program(seg);
        if matches!(p.as_str(), "echo" | "printf" | "true" | ":") {
            if fallback.is_empty() {
                fallback = p;
            }
            continue;
        }
        if !p.is_empty() {
            return p;
        }
    }
    fallback
}

fn first_program(segment: &str) -> String {
    let mut words = segment.split_whitespace();
    while let Some(w) = words.next() {
        // shell words that close a block run nothing: look further back
        if matches!(w, "fi" | "done" | "esac" | "}") {
            return String::new();
        }
        let wrapper = matches!(
            w,
            "nice"
                | "env"
                | "time"
                | "command"
                | "exec"
                | "nohup"
                | "stdbuf"
                | "if"
                | "then"
                | "else"
                | "elif"
                | "do"
                | "while"
                | "until"
                | "!"
                | "{"
        );
        if w.contains('=') && !w.starts_with('-') && !w.starts_with('/') {
            continue;
        }
        if wrapper || w.starts_with('-') || w.parse::<f64>().is_ok() {
            continue;
        }
        if w == "timeout" {
            words.next(); // the duration
            continue;
        }
        let base = w.rsplit('/').next().unwrap_or(w);
        return base
            .trim_matches(|c| c == '(' || c == ')' || c == '\'' || c == '"')
            .to_string();
    }
    String::new()
}

/// Class of a failed call: the error text plus, for a plain non-zero exit,
/// the program that returned it (`exit_nonzero: rg (1)`).
pub fn classify_call(text: &str, tool: &str, input: &str) -> Class {
    let c = classify_tool_error(text);
    if tool == "Bash" {
        if let Some(code) = c.key.strip_prefix("exit_nonzero: ") {
            let prog = program_of(input);
            if !prog.is_empty() {
                return Class {
                    key: format!("exit_nonzero: {prog} ({code})"),
                    lane: c.lane,
                };
            }
        }
    }
    c
}

/// Class of a tool error text.
pub fn classify_tool_error(text: &str) -> Class {
    let t = text.trim_start_matches("<tool_use_error>");
    for rule in rules() {
        if let Some(c) = rule.re.captures(t) {
            let mut key = rule.name.to_string();
            if rule.sub {
                let g = (1..c.len())
                    .find_map(|i| c.get(i))
                    .map(|m| m.as_str().to_string());
                let sub = match g {
                    Some(g) => g,
                    None if rule.name == "hook_block" => shape(&t[c.get(0).unwrap().end()..], 5),
                    None => String::new(),
                };
                if !sub.is_empty() {
                    key = format!("{key}: {sub}");
                }
            }
            return Class {
                key,
                lane: rule.lane,
            };
        }
    }
    Class {
        key: "tool_error_other".into(),
        lane: Lane::Behavioral,
    }
}

/// Lane of a class key made by any source. Unknown keys are behavioral.
pub fn lane_of(key: &str) -> Lane {
    let base = key.split(':').next().unwrap_or(key);
    if let Some(r) = rules().iter().find(|r| r.name == base) {
        return r.lane;
    }
    match base {
        "usage_limit" | "api_error" | "router_deadline" | "cmd_rejected" | "cmd_replied"
        | "cmd_withdrawn" | "murmel_blocker" => Lane::External,
        "router_log_bad_line" | "murmel_db_locked" | "cmd_failed" => Lane::Deterministic,
        _ => Lane::Behavioral,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(s: &str) -> String {
        classify_tool_error(s).key
    }

    #[test]
    fn harness_classes() {
        assert_eq!(
            k("This session is isolated in the worktree /x, but"),
            "worktree_guard"
        );
        assert_eq!(
            k("<tool_use_error>This background session hasn't isolated its changes yet."),
            "worktree_guard"
        );
        assert_eq!(
            k("WorktreeCreate hook failed: bash x.sh create: not a git repo"),
            "worktree_create_failed"
        );
        assert_eq!(
            classify_tool_error("WorktreeCreate hook failed").lane,
            Lane::Deterministic
        );
        assert_eq!(
            k("PreToolUse:Read hook error: [bash /home/t/.claude/hooks/token-hooks/read-guard.sh]: Read is"),
            "hook_block: read-guard.sh"
        );
        assert_eq!(
            k("PreToolUse:Bash hook error: Use rg, not grep. rg skips .gitignore files"),
            "hook_block: use rg not grep rg"
        );
        assert_eq!(k("Permission for this action was denied by the Claude Code auto mode classifier. Reason: x"), "permission_denied_classifier");
        assert_eq!(
            k("The user doesn't want to proceed with this tool use."),
            "permission_denied_user"
        );
    }

    #[test]
    fn edit_classes() {
        assert_eq!(
            k("<tool_use_error>File has not been read yet. Read it first"),
            "edit_not_read"
        );
        assert_eq!(
            k("<tool_use_error>String to replace not found in file."),
            "edit_no_match"
        );
        assert_eq!(
            k("Found 3 matches of the string to replace"),
            "edit_many_matches"
        );
        assert_eq!(k("InputValidationError: x"), "tool_input_invalid");
        assert_eq!(
            k("File content (300KB) exceeds maximum allowed size"),
            "file_too_large"
        );
        assert_eq!(
            k("Command did not complete within its 120s timeout"),
            "timeout"
        );
    }

    #[test]
    fn deterministic_classes() {
        assert_eq!(
            k("Exit code 127 zsh: command not found: rsync"),
            "command_not_found: rsync"
        );
        assert_eq!(
            k("Exit code 127 bash: line 1: rg: command not found"),
            "command_not_found: rg"
        );
        assert_eq!(
            k("exec: \"foo\": executable file not found in $PATH"),
            "command_not_found: foo"
        );
        assert_eq!(
            k("Exit code 2 jq: Unknown option --slurp=false"),
            "bad_flag"
        );
        assert_eq!(
            k("error: the argument '[path]...' cannot be used with '--search-path'"),
            "bad_flag"
        );
        assert_eq!(
            k("Exit code 1 Traceback (most recent call last): File x"),
            "script_error"
        );
        assert_eq!(k("Exit code 1 (eval):1: unmatched '"), "shell_syntax");
        assert_eq!(k("jq: error (at <stdin>:0): Cannot index"), "jq_error");
        assert_eq!(
            k("Exit code 1 cat: /x/y: No such file or directory"),
            "bad_path"
        );
        assert_eq!(
            k("Exit code 1 cat: /x/y: No such file or directory").len(),
            8
        );
        for s in [
            "Exit code 1 rg: command not found",
            "unknown option",
            "Traceback (most recent call last)",
            "unexpected EOF",
            "jq: error",
            "ENOENT",
        ] {
            assert_eq!(classify_tool_error(s).lane, Lane::Deterministic, "{s}");
        }
    }

    #[test]
    fn other_classes() {
        assert_eq!(
            k("Exit code 101 test result: FAILED. 1 passed; 2 failed"),
            "test_failure"
        );
        assert_eq!(
            k("Exit code 1 warning: this `if` statement can be collapsed"),
            "lint_failure"
        );
        assert_eq!(k("Exit code 3 something odd"), "exit_nonzero: 3");
        assert_eq!(
            classify_call("Exit code 1 ", "Bash", "murmel --help | rg -n x").key,
            "exit_nonzero: rg (1)"
        );
        assert_eq!(
            classify_call("Exit code 1 ", "Bash", "").key,
            "exit_nonzero: 1"
        );
        assert_eq!(
            classify_call("Exit code 1 ", "Read", "rg").key,
            "exit_nonzero: 1"
        );
        assert_eq!(
            classify_call(
                "Exit code 127 zsh: command not found: rsync",
                "Bash",
                "rsync a b"
            )
            .key,
            "command_not_found: rsync"
        );
        assert_eq!(k("Exit code 1 The computer has 2405 MB of available memory, and the limit is 3500 MB."), "agent_cap_refusal");
        assert_eq!(k("PreToolUse:Agent hook error: The computer has 2405 MB of available memory, and the limit is 3500"), "agent_cap_refusal");
        assert_eq!(
            k("Memory pressure is 10.56 percent (programs waited"),
            "agent_cap_refusal"
        );
        assert_eq!(
            classify_tool_error("Memory pressure is 10.56 percent").lane,
            Lane::External
        );
        assert_eq!(
            k("<tool_use_error>Blocked: sleep 100 followed by: cd x"),
            "sleep_blocked"
        );
        assert_eq!(
            k("<tool_use_error>EnterWorktree cannot create a worktree from a subagent with a cwd"),
            "worktree_guard"
        );
        assert_eq!(
            k("timeout: failed to run command ‘rsync’: No such file or directory"),
            "command_not_found: rsync"
        );
        assert_eq!(k("Exit code 1 ResourceWarning: Enable tracemalloc to get the object allocation traceback"), "exit_nonzero: 1");
        assert_eq!(k("Exit code 1 x\nValueError: bad shapes"), "script_error");
        assert_eq!(
            k("Exit code 1 (eval):1: no such file or directory: /x/y"),
            "bad_path"
        );
        assert_eq!(k("weird"), "tool_error_other");
        assert_eq!(classify_tool_error("weird").lane, Lane::Behavioral);
    }

    #[test]
    fn lanes() {
        assert_eq!(lane_of("command_not_found: rg"), Lane::Deterministic);
        assert_eq!(lane_of("usage_limit"), Lane::External);
        assert_eq!(lane_of("api_error: overloaded"), Lane::External);
        assert_eq!(lane_of("router_log_bad_line"), Lane::Deterministic);
        assert_eq!(lane_of("cmd_failed"), Lane::Deterministic);
        assert_eq!(lane_of("murmel_db_locked"), Lane::Deterministic);
        assert_eq!(lane_of("murmel_blocker"), Lane::External);
        assert_eq!(lane_of("cmd_rejected"), Lane::External);
        assert_eq!(lane_of("router_deadline"), Lane::External);
        assert_eq!(lane_of("compaction_auto"), Lane::Behavioral);
        assert_eq!(lane_of("retry_same_call"), Lane::Behavioral);
        assert_eq!(lane_of("worktree_guard"), Lane::Behavioral);
        assert_eq!(Lane::External.as_str(), "external");
        assert_eq!(Lane::Deterministic.as_str(), "deterministic");
        assert_eq!(Lane::Behavioral.as_str(), "behavioral");
    }

    #[test]
    fn program_of_cases() {
        assert_eq!(program_of("murmel --help 2>&1 | rg -n x"), "rg");
        assert_eq!(
            program_of("cd /x && FOO=1 nice -n 5 timeout 60 /usr/bin/cargo test"),
            "cargo"
        );
        assert_eq!(program_of("git status; ls"), "ls");
        assert_eq!(program_of("a || b"), "b");
        assert_eq!(program_of("a\n  env X=1 python3 s.py\n"), "python3");
        assert_eq!(program_of("(ssh gpu-node 'ls')"), "ssh");
        assert_eq!(
            program_of("time exec stdbuf -oL nohup command mytool"),
            "mytool"
        );
        assert_eq!(program_of("--flag"), "");
        assert_eq!(program_of(""), "");
        assert_eq!(program_of("x |  "), "x");
        assert_eq!(program_of("make test && echo ok"), "make");
        // shell block words are not programs
        assert_eq!(program_of("if [ -f x ]; then cat x; fi"), "cat");
        assert_eq!(program_of("for f in *; do wc -l $f; done"), "wc");
        assert_eq!(program_of("if ! rg -q x f"), "rg");
        assert_eq!(program_of("while true; do sleep 1; done"), "sleep");
        assert_eq!(program_of("{ ls; }"), "ls");
        // quotes and brackets around the program name are removed
        for q in ["(rg x", "rg) x", "'rg' x", "\"rg\" x"] {
            assert_eq!(program_of(q), "rg", "{q}");
        }
        assert_eq!(program_of("printf x; true"), "true");
        assert_eq!(program_of("FOO=1"), "");
    }

    #[test]
    fn shape_words() {
        assert_eq!(
            shape("Use RG, not grep 123 abcdef0123", 10),
            "use rg not grep N N"
        );
        assert_eq!(shape("a b c d", 2), "a b");
    }
}
