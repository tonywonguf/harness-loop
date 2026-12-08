//! Fast lane: deterministic failure classes become candidates.
//!
//! A candidate is a folder in the candidates folder with:
//! - `repro.sh`: a test that exits non-zero now (the failure is reproduced)
//!   and exits 0 after the fix;
//! - `patch.diff` (a change to a file) or `fix.sh` (a change to a machine,
//!   for example a missing program); the fast lane never runs or applies it;
//! - `candidate.json`: class, fixer, target, evidence links, task id.
//!
//! The fast lane writes only inside the candidates folder. Every target
//! passes the path denylist first. Each new candidate opens one Murmel task;
//! a candidate folder that exists already is a duplicate and opens nothing.

use crate::denylist;
use crate::ledger::hex;
use crate::redact::redact;
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// Tells whether a program is on PATH on a host (`None` = this machine),
/// and whether it sits in a user folder that is not on PATH.
pub trait Probe {
    fn has_program(&self, host: Option<&str>, prog: &str) -> bool;
    /// Path of `prog` in ~/.cargo/bin or ~/.local/bin on the host, if any.
    fn user_bin(&self, host: Option<&str>, prog: &str) -> Option<String>;
}

/// The real probe: `command -v` here, or over ssh with BatchMode.
/// `home` sets HOME for local checks (tests); None keeps the real HOME.
#[derive(Default)]
pub struct ShellProbe {
    pub home: Option<std::path::PathBuf>,
}

impl ShellProbe {
    fn local(&self, script: &str) -> Command {
        let mut c = Command::new("sh");
        c.args(["-c", script]);
        if let Some(h) = &self.home {
            c.env("HOME", h);
        }
        c
    }
}

fn run_ok(cmd: &mut Command) -> Option<String> {
    let out = cmd.output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

fn remote(host: &str, script: &str) -> Command {
    let mut c = Command::new("ssh");
    c.args([
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=8",
        host,
        script,
    ]);
    c
}

impl Probe for ShellProbe {
    fn has_program(&self, host: Option<&str>, prog: &str) -> bool {
        let script = format!("command -v {prog} >/dev/null");
        match host {
            None => run_ok(&mut self.local(&script)).is_some(),
            Some(h) => run_ok(&mut remote(h, &script)).is_some(),
        }
    }
    fn user_bin(&self, host: Option<&str>, prog: &str) -> Option<String> {
        let script = format!("for d in \"$HOME/.cargo/bin\" \"$HOME/.local/bin\"; do [ -x \"$d/{prog}\" ] && echo \"$d/{prog}\" && exit 0; done; exit 1");
        match host {
            None => run_ok(&mut self.local(&script)),
            Some(h) => run_ok(&mut remote(h, &script)),
        }
        .filter(|s| !s.is_empty())
    }
}

/// One planned candidate before it is written.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub fixer: &'static str,
    pub class: String,
    /// Host for machine fixes (`local` or an ssh host); empty for file fixes.
    pub host: String,
    /// The file or `host:program` that the fix changes.
    pub target: String,
    pub title: String,
    pub repro: String,
    /// `patch.diff` or `fix.sh`, and its text.
    pub fix_name: &'static str,
    pub fix: String,
    pub evidence: Vec<String>,
    /// For machine fixes: each program and its user-folder path, if any.
    pub progs: Vec<(String, Option<String>)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Skip {
    NoFixer(String),
    Ephemeral(String),
    FixedSince(String),
}

fn is_prog_name(s: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._+\-]*$").unwrap())
        .is_match(s)
}

/// Builtins of bash that zsh lacks: the fix is "run it with bash", a
/// behavior change, so the fast lane leaves them to the bench lane.
const OTHER_SHELL_BUILTINS: &[&str] = &["mapfile", "readarray", "shopt", "compgen", "complete"];

/// ssh hosts named in a shell command (`ssh [opts] host ...`).
pub fn ssh_hosts(cmd: &str) -> Vec<String> {
    let words: Vec<&str> = cmd.split_whitespace().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let w = words[i].trim_start_matches(['(', '\'', '"']);
        if w == "ssh" {
            let mut j = i + 1;
            while j < words.len() && words[j].starts_with('-') {
                let flag = words[j];
                let takes = matches!(
                    flag,
                    "-o" | "-p"
                        | "-i"
                        | "-l"
                        | "-F"
                        | "-J"
                        | "-L"
                        | "-R"
                        | "-D"
                        | "-E"
                        | "-c"
                        | "-m"
                        | "-b"
                        | "-S"
                        | "-W"
                        | "-O"
                        | "-Q"
                        | "-B"
                        | "-e"
                        | "-w"
                );
                j += if takes { 2 } else { 1 };
            }
            if let Some(h) = words.get(j) {
                let h = h
                    .rsplit('@')
                    .next()
                    .unwrap_or(h)
                    .trim_matches(['\'', '"', ';']);
                if is_prog_name(h) && !out.iter().any(|x: &String| x == h) {
                    out.push(h.to_string());
                }
            }
            i = j;
        }
        i += 1;
    }
    out
}

/// Package that holds a program, per system. `None`: no known package.
pub fn package_for(system: &str, prog: &str) -> Option<&'static str> {
    let arch = [
        ("rsync", "rsync"),
        ("bc", "bc"),
        ("hostname", "inetutils"),
        ("file", "file"),
        ("column", "util-linux"),
        ("rg", "ripgrep"),
        ("fd", "fd"),
        ("sd", "sd"),
        ("jq", "jq"),
        ("pdfinfo", "poppler"),
        ("adb", "android-tools"),
        ("docker", "docker"),
        ("node", "nodejs"),
        ("pip", "python-pip"),
        ("uv", "uv"),
    ];
    let debian = [
        ("rsync", "rsync"),
        ("bc", "bc"),
        ("hostname", "hostname"),
        ("file", "file"),
        ("column", "bsdextrautils"),
        ("rg", "ripgrep"),
        ("fd", "fd-find"),
        ("sd", "sd"),
        ("jq", "jq"),
        ("pdfinfo", "poppler-utils"),
        ("node", "nodejs"),
        ("pip", "python3-pip"),
    ];
    let table: &[(&str, &str)] = if system == "arch" { &arch } else { &debian };
    table.iter().find(|(p, _)| *p == prog).map(|(_, k)| *k)
}

pub fn repro_missing_program(host: &str, prog: &str, class: &str) -> String {
    repro_missing_programs(host, &[prog], class)
}

/// Exit 1 while any of `progs` is missing on `host`; exit 0 when all are there.
pub fn repro_missing_programs(host: &str, progs: &[&str], class: &str) -> String {
    let list = progs.join(" ");
    format!(
        "#!/bin/sh\n\
# Reproduces '{class}' on host '{host}'.\n\
# Exit 1 now (a program is missing); exit 0 after the fix.\n\
HOST='{host}'; PROGS='{list}'; miss=0\n\
for p in $PROGS; do\n\
  if [ \"$HOST\" = local ]; then\n    command -v \"$p\" >/dev/null 2>&1 || {{ echo \"missing: $p\"; miss=1; }}\n\
  else\n    ssh -o BatchMode=yes -o ConnectTimeout=8 \"$HOST\" \"command -v $p\" >/dev/null 2>&1 || {{ echo \"missing on $HOST: $p\"; miss=1; }}\n\
  fi\n\
done\n\
exit $miss\n"
    )
}

pub fn fix_missing_program(host: &str, prog: &str, user_bin: Option<&str>) -> Option<String> {
    fix_missing_programs(host, &[(prog.to_string(), user_bin.map(String::from))])
}

/// One fix for several programs on one host. Either every program sits in a
/// user folder (a PATH line fixes them all) or none does (one install
/// command with every package). `None` when a package is unknown.
pub fn fix_missing_programs(host: &str, progs: &[(String, Option<String>)]) -> Option<String> {
    let names: Vec<&str> = progs.iter().map(|(p, _)| p.as_str()).collect();
    let names = names.join(", ");
    let head = format!(
        "#!/bin/sh\n# Candidate fix for: {names} missing on {host}. The loop never runs this file.\n"
    );
    if !progs.is_empty() && progs.iter().all(|(_, u)| u.is_some()) {
        // The programs exist in a user folder that a non-interactive shell
        // does not have on PATH. A PATH line at the top of ~/.bashrc fixes it
        // (Debian's ~/.bashrc returns early for non-interactive shells).
        let mut dirs: Vec<String> = Vec::new();
        for (_, u) in progs {
            let d = Path::new(u.as_deref()?).parent()?.display().to_string();
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        }
        let line = format!(
            "export PATH=\"{}:$PATH\"  # harness-loop fast lane",
            dirs.join(":")
        );
        let apply =
            format!("grep -qF 'harness-loop fast lane' ~/.bashrc || sed -i '1i {line}' ~/.bashrc");
        let undo = "sed -i '/harness-loop fast lane/d' ~/.bashrc";
        return Some(if host == "local" {
            format!("{head}{apply}\n# undo: {undo}\n")
        } else {
            // Inside local double quotes: escape quotes and $ so that the
            // remote shell, not this one, expands $PATH.
            let remote = apply.replace('"', "\\\"").replace('$', "\\$");
            format!("{head}ssh {host} \"{remote}\"\n# undo: ssh {host} \"{undo}\"\n")
        });
    }
    if progs.is_empty() || progs.iter().any(|(_, u)| u.is_some()) {
        return None;
    }
    let system = if host == "local" { "arch" } else { "debian" };
    let mut pkgs: Vec<&str> = Vec::new();
    for (p, _) in progs {
        let k = package_for(system, p)?;
        if !pkgs.contains(&k) {
            pkgs.push(k);
        }
    }
    let pkgs = pkgs.join(" ");
    Some(if host == "local" {
        format!(
            "{head}# Needs root: queue it, do not run it from a session.\n\
murmel sudo add 'pacman -S --needed --noconfirm {pkgs}' --why 'harness-loop fast lane: {names} missing'\n\
# undo: murmel sudo add 'pacman -Rns --noconfirm {pkgs}'\n"
        )
    } else {
        format!(
            "{head}# Needs root on {host}: queue it for Tony.\n\
murmel cmd add \"ssh -t {host} 'sudo apt-get install -y {pkgs}'\" --why 'harness-loop fast lane: {names} missing on {host}'\n\
# undo: ssh -t {host} 'sudo apt-get remove -y {pkgs}'\n"
        )
    })
}

/// Decide the host of a `command not found` event.
pub fn host_of(error: &str, input: &str, prog: &str, probe: &dyn Probe) -> String {
    if error.contains("zsh:") || error.contains("(eval)") {
        return "local".into();
    }
    let hosts = ssh_hosts(input);
    if error.contains("bash: line") {
        if let Some(h) = hosts.first() {
            return h.clone();
        }
    }
    if !probe.has_program(None, prog) {
        return "local".into();
    }
    hosts
        .into_iter()
        .find(|h| !probe.has_program(Some(h), prog))
        .unwrap_or_else(|| "local".into())
}

fn issue_evidence(issue: &Value) -> Vec<&Value> {
    issue["evidence"]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

/// Fixer 1: a program is missing on a host.
pub fn plan_missing_program(issue: &Value, probe: &dyn Probe) -> Vec<Result<Plan, Skip>> {
    let class = issue["class"].as_str().unwrap_or("");
    let prog = match class.strip_prefix("command_not_found: ") {
        Some(p) => p.trim(),
        None => return vec![Err(Skip::NoFixer(format!("{class}: no program name")))],
    };
    if !is_prog_name(prog) {
        return vec![Err(Skip::NoFixer(format!("{class}: not a program name")))];
    }
    if OTHER_SHELL_BUILTINS.contains(&prog) {
        return vec![Err(Skip::NoFixer(format!(
            "{prog} is a bash builtin; run the script with bash"
        )))];
    }
    let mut by_host: Vec<(String, Vec<String>)> = Vec::new();
    for e in issue_evidence(issue) {
        let host = host_of(
            e["error"].as_str().unwrap_or(""),
            e["input"].as_str().unwrap_or(""),
            prog,
            probe,
        );
        let link = e["link"].as_str().unwrap_or("").to_string();
        match by_host.iter_mut().find(|(h, _)| *h == host) {
            Some((_, links)) => links.push(link),
            None => by_host.push((host, vec![link])),
        }
    }
    by_host
        .into_iter()
        .map(|(host, evidence)| {
            let h = if host == "local" {
                None
            } else {
                Some(host.as_str())
            };
            if probe.has_program(h, prog) {
                return Err(Skip::FixedSince(format!("{prog} is on PATH on {host} now")));
            }
            let ub = probe.user_bin(h, prog);
            let fix = fix_missing_program(&host, prog, ub.as_deref())
                .ok_or_else(|| Skip::NoFixer(format!("no known package for {prog} on {host}")))?;
            Ok(Plan {
                fixer: "missing_program",
                class: class.to_string(),
                target: format!("{host}:{prog}"),
                title: if ub.is_some() {
                    format!("put {prog} on PATH for non-interactive shells on {host}")
                } else {
                    format!("install {prog} on {host}")
                },
                repro: repro_missing_program(&host, prog, class),
                fix_name: "fix.sh",
                fix,
                evidence,
                progs: vec![(prog.to_string(), ub.clone())],
                host,
            })
        })
        .collect()
}

/// Python standard modules that the import fixer may add.
const STDLIB: &[&str] = &[
    "os",
    "sys",
    "re",
    "json",
    "math",
    "time",
    "datetime",
    "random",
    "itertools",
    "functools",
    "collections",
    "subprocess",
    "pathlib",
    "shutil",
    "glob",
    "hashlib",
    "statistics",
    "csv",
    "io",
    "tempfile",
    "argparse",
    "typing",
    "dataclasses",
    "textwrap",
    "string",
    "struct",
    "copy",
    "heapq",
    "bisect",
    "operator",
    "uuid",
    "base64",
    "gzip",
    "zlib",
    "pickle",
    "sqlite3",
];

/// Find `(file, name)` for a missing standard import in an error text.
pub fn missing_import(error: &str) -> Option<(String, String)> {
    static NAME: OnceLock<Regex> = OnceLock::new();
    static FILE: OnceLock<Regex> = OnceLock::new();
    static RUFF: OnceLock<Regex> = OnceLock::new();
    let name_re =
        NAME.get_or_init(|| Regex::new(r"NameError: name '(\w+)' is not defined").unwrap());
    let file_re = FILE.get_or_init(|| Regex::new(r#"File "([^"<>]+\.py)", line \d+"#).unwrap());
    let ruff_re = RUFF
        .get_or_init(|| Regex::new(r"Undefined name `(\w+)`\s*-->\s*([^\s:]+\.py):\d+").unwrap());
    if let Some(c) = ruff_re.captures(error) {
        return Some((c[2].to_string(), c[1].to_string()))
            .filter(|(_, n)| STDLIB.contains(&n.as_str()));
    }
    let name = name_re.captures(error)?[1].to_string();
    if !STDLIB.contains(&name.as_str()) {
        return None;
    }
    // The last file of the traceback is where the name is used.
    let file = file_re.captures_iter(error).last()?[1].to_string();
    Some((file, name))
}

/// A unified diff that inserts `new_line` before line index `at` (0-based).
pub fn insert_diff(shown: &str, lines: &[&str], at: usize, new_line: &str) -> String {
    let start = at.saturating_sub(3);
    let end = (at + 3).min(lines.len());
    let before = &lines[start..at];
    let after = &lines[at..end];
    let old_len = before.len() + after.len();
    let old_start = if old_len == 0 { 0 } else { start + 1 };
    let mut d = format!(
        "--- {shown}\n+++ {shown}\n@@ -{old_start},{old_len} +{},{} @@\n",
        start + 1,
        old_len + 1
    );
    for l in before {
        d.push_str(&format!(" {l}\n"));
    }
    d.push_str(&format!("+{new_line}\n"));
    for l in after {
        d.push_str(&format!(" {l}\n"));
    }
    d
}

/// Line index where a new top-level import goes: after the last top-level
/// import, else after a shebang, encoding line or module docstring.
pub fn import_slot(lines: &[&str]) -> usize {
    if let Some(i) = lines
        .iter()
        .rposition(|l| l.starts_with("import ") || l.starts_with("from "))
    {
        return i + 1;
    }
    let mut i = 0;
    while i < lines.len() && (lines[i].starts_with("#!") || lines[i].starts_with("# -*-")) {
        i += 1;
    }
    if i < lines.len() && (lines[i].starts_with("\"\"\"") || lines[i].starts_with("'''")) {
        let q = &lines[i][..3];
        if lines[i].len() >= 6 && lines[i].trim_end().ends_with(q) {
            return i + 1;
        }
        let mut j = i + 1;
        while j < lines.len() && !lines[j].contains(q) {
            j += 1;
        }
        return (j + 1).min(lines.len());
    }
    i
}

pub fn repro_python_import(file: &str, name: &str) -> String {
    // Plain lines joined with newlines: Python needs its indentation kept.
    [
        "#!/bin/sh".to_string(),
        format!("# Reproduces: NameError '{name}' in {file} (a module is used but not imported)."),
        "# Exit 1 now; exit 0 after the fix. Reads the file; never runs it.".to_string(),
        format!("python3 -I - \"${{1:-{file}}}\" <<'EOF'"),
        "import ast, sys".to_string(),
        "tree = ast.parse(open(sys.argv[1]).read())".to_string(),
        "bound = set()".to_string(),
        "for node in tree.body:".to_string(),
        "    if isinstance(node, ast.Import):".to_string(),
        "        bound |= {(a.asname or a.name).split('.')[0] for a in node.names}".to_string(),
        "    elif isinstance(node, ast.ImportFrom):".to_string(),
        "        bound |= {a.asname or a.name for a in node.names}".to_string(),
        format!("used = any(isinstance(n, ast.Name) and n.id == '{name}' for n in ast.walk(tree))"),
        format!("sys.exit(1 if used and '{name}' not in bound else 0)"),
        "EOF".to_string(),
    ]
    .join("\n")
        + "\n"
}

/// Folders of throwaway files (agent scratch folders): not worth a fix.
pub fn scratch_roots(home: &Path) -> Vec<PathBuf> {
    vec![
        PathBuf::from("/tmp"),
        home.join(".claude/jobs"),
        home.join(".cache"),
    ]
}

pub fn ephemeral(path: &Path, scratch: &[PathBuf]) -> bool {
    scratch.iter().any(|r| path.starts_with(r))
}

/// Fixer 2: a Python script uses a standard module that it does not import.
pub fn plan_python_import(
    issue: &Value,
    home: &Path,
    scratch: &[PathBuf],
) -> Vec<Result<Plan, Skip>> {
    let class = issue["class"].as_str().unwrap_or("").to_string();
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for e in issue_evidence(issue) {
        let Some((file, name)) = missing_import(e["error"].as_str().unwrap_or("")) else {
            continue;
        };
        let p = denylist::expand(&file, home, Path::new("/"));
        let key = format!("{}:{name}", p.display());
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        if ephemeral(&p, scratch) {
            out.push(Err(Skip::Ephemeral(p.display().to_string())));
            continue;
        }
        let text = match fs::read_to_string(&p) {
            Ok(t) => t,
            Err(_) => {
                out.push(Err(Skip::FixedSince(format!("{} is gone", p.display()))));
                continue;
            }
        };
        let lines: Vec<&str> = text.lines().collect();
        let import_line = format!("import {name}");
        if lines.iter().any(|l| l.trim() == import_line) {
            out.push(Err(Skip::FixedSince(format!(
                "{} imports {name} now",
                p.display()
            ))));
            continue;
        }
        let shown = p.display().to_string();
        out.push(Ok(Plan {
            fixer: "python_import",
            class: class.clone(),
            host: String::new(),
            target: shown.clone(),
            title: format!(
                "add 'import {name}' to {}",
                p.file_name().and_then(|s| s.to_str()).unwrap_or("")
            ),
            repro: repro_python_import(&shown, &name),
            fix_name: "patch.diff",
            fix: insert_diff(&shown, &lines, import_slot(&lines), &import_line),
            evidence: vec![e["link"].as_str().unwrap_or("").to_string()],
            progs: vec![],
        }));
    }
    out
}

/// All plans for one ledger issue.
pub fn plans_for(
    issue: &Value,
    probe: &dyn Probe,
    home: &Path,
    scratch: &[PathBuf],
) -> Vec<Result<Plan, Skip>> {
    if issue["lane"] != "deterministic" {
        return Vec::new();
    }
    let class = issue["class"].as_str().unwrap_or("");
    if class.starts_with("command_not_found") {
        return plan_missing_program(issue, probe);
    }
    if class == "script_error" || class == "lint_failure" {
        let r = plan_python_import(issue, home, scratch);
        if r.is_empty() {
            return vec![Err(Skip::NoFixer(format!(
                "{class}: no missing standard import in the evidence"
            )))];
        }
        return r;
    }
    vec![Err(Skip::NoFixer(class.to_string()))]
}

/// Merge missing-program plans of one host and one kind (install or PATH)
/// into one plan, so that one task and one command fix them all. Other
/// plans and skips pass through in their order.
pub fn merge_missing(plans: Vec<Result<Plan, Skip>>) -> Vec<Result<Plan, Skip>> {
    let mut out: Vec<Result<Plan, Skip>> = Vec::new();
    for r in plans {
        let p = match r {
            Ok(p) if p.fixer == "missing_program" => p,
            other => {
                out.push(other);
                continue;
            }
        };
        let path_kind = p.progs.iter().all(|(_, u)| u.is_some());
        let slot = out.iter_mut().find_map(|x| match x {
            Ok(q)
                if q.fixer == "missing_program"
                    && q.host == p.host
                    && q.progs.iter().all(|(_, u)| u.is_some()) == path_kind =>
            {
                Some(q)
            }
            _ => None,
        });
        match slot {
            None => out.push(Ok(p)),
            Some(q) => {
                let mut progs = q.progs.clone();
                progs.extend(p.progs.iter().cloned());
                let Some(fix) = fix_missing_programs(&q.host, &progs) else {
                    out.push(Ok(p));
                    continue;
                };
                let names: Vec<&str> = progs.iter().map(|(n, _)| n.as_str()).collect();
                q.class = format!("command_not_found: {}", names.join(", "));
                q.target = format!("{}:{}", q.host, names.join(","));
                q.title = if path_kind {
                    format!(
                        "put {} on PATH for non-interactive shells on {}",
                        names.join(", "),
                        q.host
                    )
                } else {
                    format!("install {} on {}", names.join(", "), q.host)
                };
                q.repro = repro_missing_programs(&q.host, &names, &q.class);
                q.fix = fix;
                q.evidence.extend(p.evidence.iter().cloned());
                q.progs = progs;
            }
        }
    }
    out
}

pub fn candidate_id(p: &Plan) -> String {
    let mut h = Sha256::new();
    h.update(format!("{}\u{1f}{}\u{1f}{}", p.fixer, p.target, p.class).as_bytes());
    hex(&h.finalize())[..12].to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    New { id: String, dir: PathBuf },
    Duplicate { id: String },
    Denied { rule: &'static str, target: String },
}

/// Check the targets against the denylist and write the candidate folder.
/// Writes nothing outside `candidates`.
pub fn write_candidate(p: &Plan, candidates: &Path, home: &Path) -> std::io::Result<Outcome> {
    let deny = if p.fix_name == "patch.diff" {
        denylist::check_patch(&p.fix, home, Path::new("/")).err()
    } else {
        // Machine fixes may touch ~/.bashrc on the host; check that path too.
        let touches = if p.fix.contains("~/.bashrc") {
            "~/.bashrc"
        } else {
            ""
        };
        if touches.is_empty() {
            None
        } else {
            denylist::check(touches, home, home).err()
        }
    };
    if let Some(d) = deny {
        return Ok(Outcome::Denied {
            rule: d.rule,
            target: d.path.display().to_string(),
        });
    }
    let id = candidate_id(p);
    let dir = candidates.join(&id);
    if dir.exists() {
        return Ok(Outcome::Duplicate { id });
    }
    fs::create_dir_all(&dir)?;
    let w = |name: &str, text: &str| fs::write(dir.join(name), redact(text));
    w("repro.sh", &p.repro)?;
    w(p.fix_name, &p.fix)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.join("repro.sh"), fs::Permissions::from_mode(0o755))?;
    }
    let meta = json!({
        "id": id,
        "fixer": p.fixer,
        "class": p.class,
        "host": p.host,
        "target": p.target,
        "title": p.title,
        "repro": dir.join("repro.sh"),
        "fix": dir.join(p.fix_name),
        "evidence": p.evidence,
        "applied": false,
    });
    w(
        "candidate.json",
        &serde_json::to_string_pretty(&meta).unwrap(),
    )?;
    Ok(Outcome::New { id, dir })
}

pub const MAX_SUMMARY: usize = 300;

/// At most `max` characters, with "…" as the last one when cut.
pub fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

/// The `murmel add` arguments for a new candidate.
pub fn task_args(p: &Plan, dir: &Path, project: &str) -> Vec<String> {
    let repro = dir.join("repro.sh").display().to_string();
    let fix = dir.join(p.fix_name).display().to_string();
    vec![
        "add".into(),
        "--json".into(),
        "-p".into(),
        project.into(),
        "-t".into(),
        "harness-loop".into(),
        "--priority".into(),
        "L".into(),
        "-g".into(),
        format!("Fix '{}' so that its reproduction test passes.", p.class),
        "-S".into(),
        // Murmel refuses a summary over 300 characters; the paths are in
        // the criteria and the note too, so a cut summary loses nothing.
        cut(
            &format!(
                "Fast lane candidate: {}. Test: {repro}. Fix: {fix}. The loop did not apply it.",
                p.title
            ),
            MAX_SUMMARY,
        ),
        "-c".into(),
        format!("{repro} exits 1 before the fix (failure reproduced)"),
        "-c".into(),
        format!("After the fix is applied by an agent or Tony, {repro} exits 0"),
        "-c".into(),
        "The undo command in the fix file is noted on the task".into(),
        format!("Fast lane: {}", p.title),
    ]
}

/// First task id (UUID or 8 hex) in `murmel add --json` output.
pub fn parse_task_id(out: &str) -> Option<String> {
    if let Ok(v) = serde_json::from_str::<Value>(out) {
        for k in ["uuid", "id"] {
            if let Some(s) = v.get(k).and_then(Value::as_str) {
                return Some(s.to_string());
            }
        }
    }
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| {
        Regex::new(r"[0-9a-f]{8}(?:-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})?").unwrap()
    });
    r.find(out).map(|m| m.as_str().to_string())
}

/// Open the Murmel task and store its id in candidate.json.
pub fn open_task(p: &Plan, dir: &Path, project: &str, murmel: &str) -> Result<String, String> {
    let out = Command::new(murmel)
        .args(task_args(p, dir, project))
        .output()
        .map_err(|e| format!("cannot run {murmel}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "murmel add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let id = parse_task_id(&text).ok_or("no task id in murmel output")?;
    let note = format!(
        "Fast lane candidate {}. Reproduction test: {}. Fix file: {}. Evidence: {}. Run the test first: it must exit 1 now.",
        dir.file_name().and_then(|s| s.to_str()).unwrap_or(""),
        dir.join("repro.sh").display(),
        dir.join(p.fix_name).display(),
        p.evidence.join(", ")
    );
    let _ = Command::new(murmel)
        .args(["note", &id, &redact(&note)])
        .output();
    let meta_path = dir.join("candidate.json");
    if let Ok(t) = fs::read_to_string(&meta_path) {
        if let Ok(mut v) = serde_json::from_str::<Value>(&t) {
            v["task"] = json!(id);
            let _ = fs::write(&meta_path, serde_json::to_string_pretty(&v).unwrap());
        }
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A probe with a fixed answer table.
    struct Fake {
        present: Vec<(Option<String>, String)>,
        user: HashMap<(Option<String>, String), String>,
    }
    impl Fake {
        fn new(present: &[(Option<&str>, &str)]) -> Self {
            Fake {
                present: present
                    .iter()
                    .map(|(h, p)| (h.map(String::from), p.to_string()))
                    .collect(),
                user: HashMap::new(),
            }
        }
    }
    impl Probe for Fake {
        fn has_program(&self, host: Option<&str>, prog: &str) -> bool {
            self.present
                .iter()
                .any(|(h, p)| h.as_deref() == host && p == prog)
        }
        fn user_bin(&self, host: Option<&str>, prog: &str) -> Option<String> {
            self.user
                .get(&(host.map(String::from), prog.to_string()))
                .cloned()
        }
    }

    fn issue(class: &str, ev: &[(&str, &str)]) -> Value {
        let evidence: Vec<Value> = ev
            .iter()
            .enumerate()
            .map(|(i, (input, error))| json!({"link": format!("/t/s.jsonl:{i}"), "input": input, "error": error}))
            .collect();
        json!({"kind":"issue","class":class,"lane":"deterministic","evidence":evidence})
    }

    #[test]
    fn hosts_from_commands() {
        assert_eq!(
            ssh_hosts("ssh -o BatchMode=yes -o ConnectTimeout=8 gpu-node 'ls'"),
            ["gpu-node"]
        );
        assert_eq!(
            ssh_hosts("timeout 60 ssh -t me@box 'x'; ssh gpu-node y"),
            ["box", "gpu-node"]
        );
        assert_eq!(ssh_hosts("(ssh -p 22 h1 ls)"), ["h1"]);
        assert!(ssh_hosts("echo ssh").is_empty());
        assert!(ssh_hosts("no remote here").is_empty());
        // one host named twice is listed once
        assert_eq!(ssh_hosts("ssh gpu-node a; ssh gpu-node b"), ["gpu-node"]);
    }

    #[test]
    fn shell_probe_on_this_machine() {
        let d = tempfile::tempdir().unwrap();
        let p = ShellProbe {
            home: Some(d.path().to_path_buf()),
        };
        assert!(p.has_program(None, "sh"));
        assert!(!p.has_program(None, "no-such-program-4f2a"));
        assert_eq!(p.user_bin(None, "mytool"), None);
        let bin = d.path().join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("mytool"), "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(bin.join("mytool"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            p.user_bin(None, "mytool"),
            Some(format!("{}/mytool", bin.display()))
        );
    }

    #[test]
    fn host_decision() {
        let probe = Fake::new(&[(None, "rg")]);
        assert_eq!(
            host_of(
                "Exit code 127 zsh: command not found: rsync",
                "ssh gpu-node x",
                "rsync",
                &probe
            ),
            "local"
        );
        assert_eq!(
            host_of(
                "Exit code 1 (eval):1: command not found: x",
                "",
                "x",
                &probe
            ),
            "local"
        );
        assert_eq!(
            host_of(
                "bash: line 1: rg: command not found",
                "ssh gpu-node 'rg x'",
                "rg",
                &probe
            ),
            "gpu-node"
        );
        // no shell hint: the host where the program is missing now
        assert_eq!(
            host_of(
                "timeout: failed to run command ‘rg’",
                "ssh -o A=b gpu-node 'rg'",
                "rg",
                &probe
            ),
            "gpu-node"
        );
        assert_eq!(
            host_of(
                "timeout: failed to run command ‘zz’",
                "ssh gpu-node 'zz'",
                "zz",
                &probe
            ),
            "local"
        );
        // an (eval) error is local, also when the command names a host
        let probe_x = Fake::new(&[(None, "x")]);
        assert_eq!(
            host_of(
                "Exit code 1 (eval):1: command not found: x",
                "ssh gpu-node x",
                "x",
                &probe_x
            ),
            "local"
        );
        let probe2 = Fake::new(&[(None, "rg"), (Some("gpu-node"), "rg")]);
        assert_eq!(host_of("odd", "ssh gpu-node 'rg'", "rg", &probe2), "local");
        assert_eq!(
            host_of(
                "bash: line 1: rg: command not found",
                "no ssh",
                "rg",
                &probe2
            ),
            "local"
        );
    }

    #[test]
    fn missing_program_plans() {
        let probe = Fake::new(&[(None, "rg"), (Some("gpu-node"), "rsync")]);
        let is = issue(
            "command_not_found: rg",
            &[
                (
                    "ssh gpu-node 'ls | rg x'",
                    "Exit code 1 bash: line 1: rg: command not found",
                ),
                ("ssh gpu-node 'rg y'", "bash: line 1: rg: command not found"),
            ],
        );
        let plans = plan_missing_program(&is, &probe);
        assert_eq!(plans.len(), 1);
        let p = plans[0].clone().unwrap();
        assert_eq!(p.target, "gpu-node:rg");
        assert_eq!(p.host, "gpu-node");
        assert_eq!(p.evidence.len(), 2);
        assert_eq!(p.fix_name, "fix.sh");
        assert!(p.fix.contains("sudo apt-get install -y ripgrep"));
        assert!(p.fix.contains("murmel cmd add"));
        assert!(p.fix.contains("# undo:"));
        assert!(p.repro.contains("HOST='gpu-node'; PROGS='rg'"));
        assert_eq!(p.title, "install rg on gpu-node");

        let local = issue(
            "command_not_found: rsync",
            &[("rsync -a x gpu-node:y", "zsh: command not found: rsync")],
        );
        let p = plan_missing_program(&local, &probe)[0].clone().unwrap();
        assert_eq!(p.target, "local:rsync");
        assert!(p
            .fix
            .contains("murmel sudo add 'pacman -S --needed --noconfirm rsync'"));
    }

    #[test]
    fn missing_program_skips() {
        let probe = Fake::new(&[(None, "rsync")]);
        let fixed = issue(
            "command_not_found: rsync",
            &[("rsync a b", "zsh: command not found: rsync")],
        );
        assert!(matches!(
            plan_missing_program(&fixed, &probe)[0],
            Err(Skip::FixedSince(_))
        ));
        let builtin = issue(
            "command_not_found: mapfile",
            &[("mapfile -t C", "zsh: command not found: mapfile")],
        );
        assert!(matches!(
            plan_missing_program(&builtin, &probe)[0],
            Err(Skip::NoFixer(_))
        ));
        let spaced = issue("command_not_found: trendwatch deep read", &[]);
        assert!(matches!(
            plan_missing_program(&spaced, &probe)[0],
            Err(Skip::NoFixer(_))
        ));
        let unknown = issue(
            "command_not_found: weirdtool",
            &[("weirdtool", "zsh: command not found: weirdtool")],
        );
        assert!(matches!(
            plan_missing_program(&unknown, &probe)[0],
            Err(Skip::NoFixer(_))
        ));
        assert!(matches!(
            plan_missing_program(&issue("bad_path", &[]), &probe)[0],
            Err(Skip::NoFixer(_))
        ));
    }

    #[test]
    fn user_bin_gives_path_fix() {
        let mut probe = Fake::new(&[]);
        probe.user.insert(
            (Some("gpu-node".into()), "cargo".into()),
            "/home/claude/.cargo/bin/cargo".into(),
        );
        let is = issue(
            "command_not_found: cargo",
            &[(
                "ssh gpu-node 'cargo x'",
                "bash: line 1: cargo: command not found",
            )],
        );
        let p = plan_missing_program(&is, &probe)[0].clone().unwrap();
        assert!(
            p.fix.contains("/home/claude/.cargo/bin:\\$PATH"),
            "{}",
            p.fix
        );
        assert!(p.fix.contains("ssh gpu-node"));
        assert!(p.fix.contains("# undo: ssh gpu-node"));
        assert_eq!(
            p.title,
            "put cargo on PATH for non-interactive shells on gpu-node"
        );
        let local = fix_missing_program("local", "uv", Some("/h/.local/bin/uv")).unwrap();
        assert!(local.contains("sed -i '1i export PATH=\"/h/.local/bin:$PATH\""));
        assert!(!local.contains("ssh"));
    }

    #[test]
    fn merge_groups_by_host_and_kind() {
        let mut probe = Fake::new(&[]);
        probe.user.insert(
            (Some("g".into()), "cargo".into()),
            "/h/.cargo/bin/cargo".into(),
        );
        probe
            .user
            .insert((Some("g".into()), "uv".into()), "/h/.local/bin/uv".into());
        let mk = |prog: &str, err: &str, input: &str| {
            issue(&format!("command_not_found: {prog}"), &[(input, err)])
        };
        let mut plans = Vec::new();
        plans.extend(plan_missing_program(
            &mk("rg", "bash: line 1: rg: command not found", "ssh g 'rg'"),
            &probe,
        ));
        plans.push(Err(Skip::NoFixer("x".into())));
        plans.extend(plan_missing_program(
            &mk(
                "file",
                "bash: line 1: file: command not found",
                "ssh g 'file'",
            ),
            &probe,
        ));
        plans.extend(plan_missing_program(
            &mk(
                "cargo",
                "bash: line 1: cargo: command not found",
                "ssh g 'cargo'",
            ),
            &probe,
        ));
        plans.extend(plan_missing_program(
            &mk("uv", "bash: line 1: uv: command not found", "ssh g 'uv'"),
            &probe,
        ));
        plans.extend(plan_missing_program(
            &mk("bc", "zsh: command not found: bc", "bc"),
            &probe,
        ));
        plans.extend(plan_missing_program(
            &mk(
                "column",
                "bash: line 1: column: command not found",
                "ssh g 'column'",
            ),
            &probe,
        ));
        let m = merge_missing(plans);
        assert_eq!(m.len(), 4, "{m:?}");
        let install = m[0].clone().unwrap();
        assert_eq!(install.target, "g:rg,file,column");
        assert_eq!(install.class, "command_not_found: rg, file, column");
        assert_eq!(install.title, "install rg, file, column on g");
        assert!(
            install
                .fix
                .contains("sudo apt-get install -y ripgrep file bsdextrautils"),
            "{}",
            install.fix
        );
        assert!(install.repro.contains("PROGS='rg file column'"));
        assert_eq!(install.evidence.len(), 3);
        assert!(matches!(m[1], Err(Skip::NoFixer(_))));
        let path = m[2].clone().unwrap();
        assert_eq!(path.target, "g:cargo,uv");
        assert!(
            path.fix.contains("/h/.cargo/bin:/h/.local/bin:\\$PATH"),
            "{}",
            path.fix
        );
        assert_eq!(
            path.title,
            "put cargo, uv on PATH for non-interactive shells on g"
        );
        assert_eq!(m[3].clone().unwrap().target, "local:bc");
    }

    #[test]
    fn multi_fix_edges() {
        assert!(fix_missing_programs("g", &[]).is_none());
        let mixed = [
            ("a".to_string(), Some("/x/a".to_string())),
            ("rg".to_string(), None),
        ];
        assert!(fix_missing_programs("g", &mixed).is_none());
        let dup = [("fd".to_string(), None), ("fd".to_string(), None)];
        let f = fix_missing_programs("local", &dup).unwrap();
        assert!(f.contains("pacman -S --needed --noconfirm fd'"), "{f}");
        let same_dir = [
            ("a".to_string(), Some("/x/a".to_string())),
            ("b".to_string(), Some("/x/b".to_string())),
        ];
        assert!(fix_missing_programs("local", &same_dir)
            .unwrap()
            .contains("export PATH=\"/x:$PATH\""));
    }

    #[test]
    fn multi_repro_with_fake_path() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let script = d.path().join("repro.sh");
        fs::write(
            &script,
            repro_missing_programs("local", &["zzone", "zztwo"], "c"),
        )
        .unwrap();
        let path_env = format!("{}:/usr/bin:/bin", bin.display());
        use std::os::unix::fs::PermissionsExt;
        let add = |n: &str| {
            let t = bin.join(n);
            fs::write(&t, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&t, fs::Permissions::from_mode(0o755)).unwrap();
        };
        assert_eq!(sh(&script, Path::new(""), &path_env), 1);
        add("zzone");
        assert_eq!(
            sh(&script, Path::new(""), &path_env),
            1,
            "one still missing"
        );
        add("zztwo");
        assert_eq!(sh(&script, Path::new(""), &path_env), 0);
    }

    #[test]
    fn packages() {
        assert_eq!(package_for("arch", "hostname"), Some("inetutils"));
        assert_eq!(package_for("debian", "column"), Some("bsdextrautils"));
        assert_eq!(package_for("debian", "fd"), Some("fd-find"));
        assert_eq!(package_for("arch", "nope"), None);
        assert!(fix_missing_program("local", "nope", None).is_none());
        assert!(fix_missing_program("box", "nope", None).is_none());
    }

    #[test]
    fn import_detection() {
        let tb = "Traceback (most recent call last):\n  File \"/x/run.py\", line 9, in <module>\n    main()\n  File \"/x/lib.py\", line 3, in main\n    itertools.chain()\nNameError: name 'itertools' is not defined";
        assert_eq!(
            missing_import(tb),
            Some(("/x/lib.py".into(), "itertools".into()))
        );
        assert_eq!(
            missing_import("F821 Undefined name `json` --> gpu/a.py:12:5"),
            Some(("gpu/a.py".into(), "json".into()))
        );
        assert_eq!(
            missing_import("F821 Undefined name `foo` --> gpu/a.py:12:5"),
            None
        );
        assert_eq!(
            missing_import("NameError: name 'foo' is not defined File \"/x.py\", line 1"),
            None
        );
        assert_eq!(missing_import("NameError: name 'os' is not defined"), None);
    }

    #[test]
    fn slots_and_diff() {
        assert_eq!(
            import_slot(&[
                "#!/usr/bin/env python3",
                "import sys",
                "from x import y",
                "",
                "def f(): pass"
            ]),
            3
        );
        assert_eq!(
            import_slot(&["#!/usr/bin/env python3", "# -*- coding: utf-8 -*-", "x = 1"]),
            2
        );
        assert_eq!(import_slot(&["\"\"\"Doc.\"\"\"", "x = 1"]), 1);
        assert_eq!(import_slot(&["\"\"\"Doc", "more", "\"\"\"", "x = 1"]), 3);
        assert_eq!(import_slot(&["'''", "x"]), 2);
        assert_eq!(import_slot(&[]), 0);
        let d = insert_diff(
            "/f.py",
            &["a", "b", "c", "d", "e", "f", "g"],
            4,
            "import os",
        );
        assert_eq!(
            d,
            "--- /f.py\n+++ /f.py\n@@ -2,6 +2,7 @@\n b\n c\n d\n+import os\n e\n f\n g\n"
        );
        // near the top: 1 line before, 3 lines after
        let d1 = insert_diff(
            "/f.py",
            &["a", "b", "c", "d", "e", "f", "g"],
            1,
            "import os",
        );
        assert_eq!(
            d1,
            "--- /f.py\n+++ /f.py\n@@ -1,4 +1,5 @@\n a\n+import os\n b\n c\n d\n"
        );
        let d0 = insert_diff("/f.py", &[], 0, "import os");
        assert_eq!(d0, "--- /f.py\n+++ /f.py\n@@ -0,0 +1,1 @@\n+import os\n");
    }

    fn sh(script: &Path, arg: &Path, path_env: &str) -> i32 {
        Command::new("sh")
            .arg(script)
            .arg(arg)
            .env("PATH", path_env)
            .status()
            .unwrap()
            .code()
            .unwrap()
    }

    #[test]
    fn python_candidate_fails_before_and_passes_after() {
        // Not under /tmp: the fast lane skips /tmp files as throwaway.
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
        fs::create_dir_all(&base).unwrap();
        let d = tempfile::tempdir_in(&base).unwrap();
        let home = d.path().join("home");
        let proj = home.join("proj");
        fs::create_dir_all(&proj).unwrap();
        let target = proj.join("tool.py");
        let src =
            "#!/usr/bin/env python3\nimport sys\n\ndef main():\n    return itertools.chain([1])\n";
        fs::write(&target, src).unwrap();
        let before = fs::read(&target).unwrap();
        let err = format!("Traceback (most recent call last):\n  File \"{}\", line 5, in main\nNameError: name 'itertools' is not defined", target.display());
        let is = json!({"class":"script_error","lane":"deterministic","evidence":[{"link":"/t:1","error":err}]});
        let plans = plans_for(&is, &Fake::new(&[]), &home, &[]);
        let p = plans[0].clone().unwrap();
        let cands = d.path().join("cands");
        let Outcome::New { dir, .. } = write_candidate(&p, &cands, &home).unwrap() else {
            panic!()
        };
        // the live file is untouched
        assert_eq!(fs::read(&target).unwrap(), before);
        let path_env = std::env::var("PATH").unwrap();
        assert_eq!(
            sh(&dir.join("repro.sh"), &target, &path_env),
            1,
            "repro must fail before the fix"
        );
        // apply the patch to a copy, as a reviewer would, and rerun the test
        let copy = d.path().join("copy.py");
        fs::copy(&target, &copy).unwrap();
        let st = Command::new("patch")
            .arg("-s")
            .arg(&copy)
            .arg(dir.join("patch.diff"))
            .status()
            .unwrap();
        assert!(st.success());
        assert!(fs::read_to_string(&copy)
            .unwrap()
            .contains("import sys\nimport itertools\n"));
        assert_eq!(
            sh(&dir.join("repro.sh"), &copy, &path_env),
            0,
            "repro must pass after the fix"
        );
        // second run: duplicate, nothing new
        assert!(matches!(
            write_candidate(&p, &cands, &home).unwrap(),
            Outcome::Duplicate { .. }
        ));
        let meta: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("candidate.json")).unwrap()).unwrap();
        assert_eq!(meta["applied"], false);
        assert_eq!(meta["fixer"], "python_import");
    }

    #[test]
    fn python_plan_skips() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
        fs::create_dir_all(&base).unwrap();
        let d = tempfile::tempdir_in(&base).unwrap();
        let home = d.path();
        let eph = format!(
            "NameError: name 'json' is not defined File \"{}/.claude/jobs/x/tmp/a.py\", line 2",
            home.display()
        );
        let is = json!({"class":"script_error","lane":"deterministic","evidence":[{"error": eph}]});
        assert!(matches!(
            plan_python_import(&is, home, &scratch_roots(home))[0],
            Err(Skip::Ephemeral(_))
        ));
        let gone = "File \"/nonexistent/z.py\", line 2\nNameError: name 'json' is not defined";
        let is =
            json!({"class":"script_error","lane":"deterministic","evidence":[{"error": gone}]});
        assert!(matches!(
            plan_python_import(&is, home, &[])[0],
            Err(Skip::FixedSince(_))
        ));
        let f = home.join("ok.py");
        fs::write(&f, "import json\nx = json\n").unwrap();
        let e = format!(
            "File \"{}\", line 2\nNameError: name 'json' is not defined",
            f.display()
        );
        let is = json!({"class":"script_error","lane":"deterministic","evidence":[{"error": e.clone()},{"error": e}]});
        let r = plan_python_import(&is, home, &[]);
        assert_eq!(r.len(), 1);
        assert!(matches!(r[0], Err(Skip::FixedSince(_))));
        let h = Path::new("/home/u");
        let roots = scratch_roots(h);
        assert!(ephemeral(Path::new("/tmp/x"), &roots));
        assert!(ephemeral(&h.join(".cache/x"), &roots));
        assert!(ephemeral(&h.join(".claude/jobs/a/b.py"), &roots));
        assert!(!ephemeral(&h.join("github/x"), &roots));
        assert!(!ephemeral(Path::new("/tmp/x"), &[]));
    }

    #[test]
    fn missing_program_repro_with_fake_path() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let script = d.path().join("repro.sh");
        fs::write(
            &script,
            repro_missing_program("local", "zzfaketool", "command_not_found: zzfaketool"),
        )
        .unwrap();
        let path_env = format!("{}:/usr/bin:/bin", bin.display());
        assert_eq!(sh(&script, Path::new(""), &path_env), 1);
        let tool = bin.join("zzfaketool");
        fs::write(&tool, "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(sh(&script, Path::new(""), &path_env), 0);
    }

    #[test]
    fn denied_targets_write_nothing() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        fs::create_dir_all(home.join(".claude")).unwrap();
        let cands = d.path().join("cands");
        let settings = home.join(".claude/settings.json").display().to_string();
        let p = Plan {
            fixer: "python_import",
            class: "script_error".into(),
            host: String::new(),
            target: settings.clone(),
            title: "t".into(),
            repro: "#!/bin/sh\n".into(),
            fix_name: "patch.diff",
            fix: format!("--- {settings}\n+++ {settings}\n@@ -1 +1 @@\n-a\n+b\n"),
            evidence: vec![],
            progs: vec![],
        };
        let o = write_candidate(&p, &cands, &home).unwrap();
        assert_eq!(
            o,
            Outcome::Denied {
                rule: "claude_settings",
                target: settings
            }
        );
        assert!(!cands.exists());
        let mut m = p.clone();
        m.fix_name = "fix.sh";
        m.fix = "sed -i x ~/.bashrc".into();
        assert!(matches!(
            write_candidate(&m, &cands, &home).unwrap(),
            Outcome::New { .. }
        ));
        m.target = "box:rg".into();
        m.fix = "echo".into();
        assert!(matches!(
            write_candidate(&m, &cands, &home).unwrap(),
            Outcome::New { .. }
        ));
    }

    #[test]
    fn candidate_files_are_redacted() {
        let d = tempfile::tempdir().unwrap();
        let p = Plan {
            fixer: "missing_program",
            class: "command_not_found: rg".into(),
            host: "box".into(),
            target: "box:rg".into(),
            title: "t".into(),
            repro: "#!/bin/sh\n# GH_TOKEN=abc123secret\n".into(),
            fix_name: "fix.sh",
            fix: "password=hunter22\n".into(),
            evidence: vec![],
            progs: vec![],
        };
        let Outcome::New { dir, id } = write_candidate(&p, &d.path().join("c"), d.path()).unwrap()
        else {
            panic!()
        };
        assert_eq!(id.len(), 12);
        assert_eq!(id, candidate_id(&p));
        let all = fs::read_to_string(dir.join("repro.sh")).unwrap()
            + &fs::read_to_string(dir.join("fix.sh")).unwrap();
        assert!(!all.contains("abc123secret") && !all.contains("hunter22"));
        let mode = fs::metadata(dir.join("repro.sh")).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(mode.mode() & 0o777, 0o755);
    }

    #[test]
    fn summary_is_cut_to_the_murmel_limit() {
        assert_eq!(cut("abc", 3), "abc");
        assert_eq!(cut("abcd", 3), "ab…");
        let p = Plan {
            fixer: "missing_program",
            class: "c".into(),
            host: "h".into(),
            target: "h:x".into(),
            title: "t".repeat(400),
            repro: String::new(),
            fix_name: "fix.sh",
            fix: String::new(),
            evidence: vec![],
            progs: vec![],
        };
        let a = task_args(&p, Path::new("/c/abc"), "p");
        let i = a.iter().position(|x| x == "-S").unwrap();
        assert_eq!(a[i + 1].chars().count(), MAX_SUMMARY);
    }

    #[test]
    fn task_args_and_ids() {
        let p = Plan {
            fixer: "missing_program",
            class: "command_not_found: rg".into(),
            host: "h".into(),
            target: "h:rg".into(),
            title: "install rg on h".into(),
            repro: String::new(),
            fix_name: "fix.sh",
            fix: String::new(),
            evidence: vec![],
            progs: vec![],
        };
        let a = task_args(&p, Path::new("/c/abc"), "claude.setup");
        assert_eq!(a[0], "add");
        assert!(a.contains(&"claude.setup".to_string()));
        assert!(a.contains(&"harness-loop".to_string()));
        assert_eq!(a.last().unwrap(), "Fast lane: install rg on h");
        assert!(a.iter().any(|x| x.contains("/c/abc/repro.sh exits 1")));
        assert!(a.iter().any(|x| x.contains("/c/abc/fix.sh")));
        assert_eq!(parse_task_id("{\"uuid\":\"u-1\"}"), Some("u-1".into()));
        assert_eq!(parse_task_id("{\"id\":\"i-1\"}"), Some("i-1".into()));
        assert_eq!(
            parse_task_id("added task 1a2b3c4d in x"),
            Some("1a2b3c4d".into())
        );
        assert_eq!(
            parse_task_id("created 759622b0-23cd-4c8f-ac3f-8812126555ed"),
            Some("759622b0-23cd-4c8f-ac3f-8812126555ed".into())
        );
        assert_eq!(parse_task_id("nothing"), None);
    }

    #[test]
    fn open_task_with_stub_murmel() {
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("calls.log");
        let stub = d.path().join("murmel");
        fs::write(&stub, format!("#!/bin/sh\necho \"$@\" >> {}\n[ \"$1\" = add ] && echo '{{\"uuid\":\"aaaa1111-2222-3333-4444-555566667777\"}}'\nexit 0\n", log.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let p = Plan {
            fixer: "missing_program",
            class: "command_not_found: rg".into(),
            host: "h".into(),
            target: "h:rg".into(),
            title: "install rg on h".into(),
            repro: "#!/bin/sh\n".into(),
            fix_name: "fix.sh",
            fix: "echo\n".into(),
            evidence: vec!["/t:1".into()],
            progs: vec![],
        };
        let Outcome::New { dir, .. } = write_candidate(&p, &d.path().join("c"), d.path()).unwrap()
        else {
            panic!()
        };
        let id = open_task(&p, &dir, "claude.setup", stub.to_str().unwrap()).unwrap();
        assert_eq!(id, "aaaa1111-2222-3333-4444-555566667777");
        let calls = fs::read_to_string(&log).unwrap();
        assert!(calls
            .lines()
            .next()
            .unwrap()
            .starts_with("add --json -p claude.setup"));
        assert!(calls
            .lines()
            .nth(1)
            .unwrap()
            .starts_with("note aaaa1111-2222-3333-4444-555566667777 Fast lane candidate"));
        let meta: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("candidate.json")).unwrap()).unwrap();
        assert_eq!(meta["task"], id);
        // a failing murmel is an error, not a panic
        let bad = d.path().join("bad");
        fs::write(&bad, "#!/bin/sh\necho no >&2\nexit 2\n").unwrap();
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(open_task(&p, &dir, "x", bad.to_str().unwrap())
            .unwrap_err()
            .contains("murmel add failed"));
        assert!(open_task(&p, &dir, "x", "/nonexistent/murmel").is_err());
    }

    #[test]
    fn non_deterministic_issues_get_no_plan() {
        let probe = Fake::new(&[]);
        let is = json!({"class":"worktree_guard","lane":"behavioral","evidence":[]});
        assert!(plans_for(&is, &probe, Path::new("/h"), &[]).is_empty());
        let is = json!({"class":"script_error","lane":"deterministic","evidence":[{"error":"Traceback x"}]});
        assert!(matches!(
            plans_for(&is, &probe, Path::new("/h"), &[])[0],
            Err(Skip::NoFixer(_))
        ));
        let is = json!({"class":"jq_error","lane":"deterministic","evidence":[]});
        assert!(matches!(
            plans_for(&is, &probe, Path::new("/h"), &[])[0],
            Err(Skip::NoFixer(_))
        ));
    }
}
