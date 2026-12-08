//! Stage 2 of the loop: the proposer (spec "Propose" and "Airtight rules").
//!
//! The proposer reads promoted behavioral issues from the ledger and the
//! dev cases of the bench (`bench export-dev`), and writes at most
//! `MAX_PER_CYCLE` candidate folders per cycle. It never applies a patch.
//!
//! How one candidate is made (a small GEPA-style reflective step):
//!   1. reflect: the plan model reads failure traces of the class (dev
//!      split only) and writes a short plan and a target kind;
//!   2. mutate: the patch model writes the instruction text and replay
//!      patterns, once per angle (rule, example, checklist);
//!   3. score each variant with zero tokens: stage 1 replay over the dev
//!      cases (own-class hit rate, other-class false rate) and text length;
//!   4. keep the Pareto front of the variants and pick one from it.
//!
//! Airtight:
//!   - Ledger evidence is dropped: it holds held-out cases. Failure traces
//!     come only from the dev cases that the caller passes in.
//!   - Every patch goes through `denylist::check_patch` before anything is
//!     written. CLAUDE.md and settings patches go to the queue folder for
//!     Tony (a patch command, never applied); any other denied path is
//!     refused and nothing is written.
//!   - A class that was rejected comes back only when its count doubled.

use crate::bench::{Case, SUITE_GUARD};
use crate::cycle::{self, Candidate};
use crate::gate::Prereg;
use crate::{denylist, pins, redact, ship, watch};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// At most this many candidate folders per cycle.
pub const MAX_PER_CYCLE: usize = 3;
/// At most this many classes get model calls per cycle.
pub const MAX_TRIES: usize = 6;
/// Failure traces in one reflection prompt.
pub const MAX_TRACES: usize = 5;
/// Dev cases that one candidate names.
pub const MAX_CASES: usize = 20;
/// Longest instruction text that a candidate may carry.
pub const MAX_TEXT: usize = 4000;
/// One variant per angle (the GEPA mutation step).
pub const ANGLES: &[&str] = &["rule", "example", "checklist"];
/// Denylist rules whose patches go to Tony as a queued command.
pub const TONY_RULES: &[&str] = &["claude_md", "claude_settings"];
/// The dry runner's simulated effect of a proposal. It is a knob for the
/// dry gate run, not a measurement: the proposer cannot know the held-out
/// effect, so both splits get the same value.
pub const DRY_EFFECT: f64 = 0.3;

#[derive(Debug, Clone, PartialEq)]
pub struct Issue {
    pub class: String,
    pub count: u64,
    pub tokens: f64,
    pub minutes: f64,
}

/// Promoted behavioral issues, summed over all runs in the ledger, most
/// frequent first. Evidence is never read: it holds held-out cases.
pub fn promoted_issues(recs: &[Value]) -> Vec<Issue> {
    let mut m: BTreeMap<String, (Issue, bool)> = BTreeMap::new();
    for r in recs {
        if r["kind"] != "issue" || r["lane"] != "behavioral" {
            continue;
        }
        let class = r["class"].as_str().unwrap_or("");
        if class.is_empty() {
            continue;
        }
        let e = m.entry(class.to_string()).or_insert_with(|| {
            (
                Issue {
                    class: class.to_string(),
                    count: 0,
                    tokens: 0.0,
                    minutes: 0.0,
                },
                false,
            )
        });
        e.0.count += r["count"].as_u64().unwrap_or(0);
        e.0.tokens += r["tokens"].as_f64().unwrap_or(0.0);
        e.0.minutes += r["minutes"].as_f64().unwrap_or(0.0);
        e.1 |= r["promote"] == true;
    }
    let mut out: Vec<Issue> = m
        .into_values()
        .filter(|(_, p)| *p)
        .map(|(i, _)| i)
        .collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then(a.class.cmp(&b.class)));
    out
}

/// The class count at the last rejection of each class. A proposal counts
/// as rejected when it was refused at write time, or when the gate gave it
/// any verdict but promote or deferred.
pub fn rejections(recs: &[Value]) -> BTreeMap<String, u64> {
    let mut by_cand: BTreeMap<String, (String, u64)> = BTreeMap::new();
    let mut out = BTreeMap::new();
    for r in recs {
        let class = r["class"].as_str().unwrap_or("").to_string();
        let count = r["count"].as_u64().unwrap_or(0);
        if r["kind"] == "proposal" {
            match r["status"].as_str() {
                Some("refused") => {
                    out.insert(class, count);
                }
                Some("written") => {
                    if let Some(id) = r["candidate"].as_str() {
                        by_cand.insert(id.to_string(), (class, count));
                    }
                }
                _ => {}
            }
        } else if r["kind"] == "gate_decision" {
            let v = r["verdict"].as_str().unwrap_or("");
            if v == "promote" || v == "deferred" {
                continue;
            }
            if let Some((c, n)) = r["candidate"].as_str().and_then(|id| by_cand.get(id)) {
                out.insert(c.clone(), *n);
            }
        }
    }
    out
}

/// A rejected class comes back only when its count at least doubled.
pub fn may_return(class: &str, count: u64, rej: &BTreeMap<String, u64>) -> bool {
    match rej.get(class) {
        None => true,
        Some(&then) => count >= 2 * then,
    }
}

/// The verdicts of past candidates of a class, oldest first. Only the
/// verdict name: the reasons may hold held-out numbers.
pub fn past_verdicts(recs: &[Value], class: &str) -> Vec<String> {
    let mut mine: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for r in recs {
        if r["kind"] == "proposal" && r["class"] == class && r["status"] == "written" {
            if let Some(id) = r["candidate"].as_str() {
                mine.push(id.to_string());
            }
        } else if r["kind"] == "gate_decision" {
            let id = r["candidate"].as_str().unwrap_or("");
            if mine.iter().any(|m| m == id) {
                out.push(format!("{id}: {}", r["verdict"].as_str().unwrap_or("")));
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    Skill,
    HookText,
    KumodesuHint,
    Script,
    ClaudeMd,
}

pub const KINDS: &[TargetKind] = &[
    TargetKind::Skill,
    TargetKind::HookText,
    TargetKind::KumodesuHint,
    TargetKind::Script,
    TargetKind::ClaudeMd,
];

impl TargetKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TargetKind::Skill => "skill",
            TargetKind::HookText => "hook_text",
            TargetKind::KumodesuHint => "kumodesu_hint",
            TargetKind::Script => "script",
            TargetKind::ClaudeMd => "claude_md",
        }
    }
    pub fn parse(s: &str) -> Option<TargetKind> {
        KINDS.iter().copied().find(|k| k.as_str() == s)
    }
}

/// The part of a class before the first `:`.
pub fn family(class: &str) -> &str {
    class.split(':').next().unwrap_or("").trim()
}

/// Lower case letters and digits; any other run of characters becomes
/// one `-`. At most 40 characters.
pub fn slug(class: &str) -> String {
    let mut s = String::new();
    for ch in class.chars() {
        if ch.is_ascii_alphanumeric() {
            s.push(ch.to_ascii_lowercase());
        } else if !s.ends_with('-') {
            s.push('-');
        }
    }
    let s: String = s.trim_matches('-').chars().take(40).collect();
    let s = s.trim_end_matches('-').to_string();
    if s.is_empty() {
        "class".into()
    } else {
        s
    }
}

/// The target kind that the dry model picks for a class.
pub fn default_kind(class: &str) -> TargetKind {
    match family(class) {
        "hook_block" => TargetKind::HookText,
        "exit_nonzero" | "timeout" | "test_failure" | "lint_failure" => TargetKind::KumodesuHint,
        "retry_same_call" | "edit_not_read" | "edit_no_match" | "sleep_blocked"
        | "compaction_auto" => TargetKind::ClaudeMd,
        _ => TargetKind::Skill,
    }
}

/// The hook file that a `hook_block` class names, if any.
pub fn hook_file(class: &str) -> Option<String> {
    let detail = class.split_once(':').map(|x| x.1).unwrap_or("").trim();
    if let Some(last) = detail.split_whitespace().last() {
        if last.ends_with(".sh") {
            return Some(last.to_string());
        }
    }
    if detail.contains("install audit") {
        return Some("install-audit.sh".into());
    }
    if detail.contains("rg not grep") || detail.contains("fd not find") {
        return Some("prefer-rg-fd.sh".into());
    }
    None
}

/// The target path of a kind, relative to the home folder. The code picks
/// the path, never the model.
pub fn target_path(kind: TargetKind, class: &str) -> Option<String> {
    let s = slug(class);
    match kind {
        TargetKind::Skill => Some(format!(".claude/skills/loop-{s}/SKILL.md")),
        TargetKind::HookText => hook_file(class).map(|f| format!(".claude/hooks/{f}")),
        TargetKind::KumodesuHint => Some(format!(".local/share/kumodesu/hints/loop-{s}.md")),
        TargetKind::Script => Some(format!(".local/bin/loop-{s}")),
        TargetKind::ClaudeMd => Some(".claude/CLAUDE.md".into()),
    }
}

/// The final target. A hook text target with no hook file, or with a hook
/// file that does not exist and is not denied, becomes a Kumodesu hint.
/// A denied hook file stays, so that the refusal is logged.
pub fn resolve_target(kind: TargetKind, class: &str, home: &Path) -> (TargetKind, String) {
    if let Some(p) = target_path(kind, class) {
        let keep = kind != TargetKind::HookText
            || home.join(&p).exists()
            || denylist::check(&p, home, home).is_err();
        if keep {
            return (kind, p);
        }
    }
    let k = TargetKind::KumodesuHint;
    (k, target_path(k, class).expect("hint path"))
}

/// A unified diff that adds `text` to `rel` (relative to home, `a/` and
/// `b/` prefixes). A file that exists gets a zero-context hunk at its end;
/// a new file comes from /dev/null. Nothing here applies it.
pub fn add_diff(rel: &str, existing: Option<&str>, text: &str) -> String {
    let add: Vec<&str> = text.lines().collect();
    let body: String = add.iter().map(|l| format!("+{l}\n")).collect();
    match existing {
        None => format!(
            "--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,{} @@\n{body}",
            add.len()
        ),
        Some(old) => {
            let n = old.lines().count();
            format!(
                "--- a/{rel}\n+++ b/{rel}\n@@ -{n},0 +{},{} @@\n{body}",
                n + 1,
                add.len()
            )
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Reflect on the traces and plan (Fable).
    Plan,
    /// Write the text and replay patterns (Opus).
    Patch,
}

/// A model call. `dry` spends no tokens; `claude` runs `claude -p`.
pub trait Model {
    fn name(&self) -> &'static str;
    fn call(&mut self, role: Role, prompt: &str) -> Result<String, String>;
}

fn line_value<'a>(prompt: &'a str, key: &str) -> &'a str {
    prompt
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .unwrap_or("")
        .trim()
}

/// Templated answers from the fields of the prompt. Zero tokens.
pub struct DryModel;

impl Model for DryModel {
    fn name(&self) -> &'static str {
        "dry"
    }
    fn call(&mut self, role: Role, prompt: &str) -> Result<String, String> {
        let class = line_value(prompt, "Class:");
        let angle = line_value(prompt, "Angle:");
        if class.is_empty() {
            return Err("the prompt has no Class line".into());
        }
        Ok(match role {
            Role::Plan => format!(
                "The agent hits {class} and tries again without a change.\nAdd a short {angle} that names the cause and the right next step.\nTarget: {}",
                default_kind(class).as_str()
            ),
            Role::Patch => {
                let text = match angle {
                    "example" => format!("When a call fails with {class}, do not send the same call again.\nExample: read the error, change the one part that it names, then run the new call."),
                    "checklist" => format!("Before the next call after {class}:\n- read the error text\n- change the cause\n- do not repeat the same call"),
                    _ => format!("Rule: after {class}, change the call before you try again."),
                };
                json!({"text": text, "replay": [{"field": "class", "pattern": format!("^{}", regex::escape(class))}]}).to_string()
            }
        })
    }
}

/// `claude -p` with no MCP servers and no tools. Fable plans, Opus writes
/// the patch. It runs only when the caller passed `--allow-claude`.
pub struct ClaudeModel {
    pub bin: PathBuf,
    pub allowed: bool,
    pub plan_model: String,
    pub patch_model: String,
}

impl ClaudeModel {
    pub fn args(&self, role: Role, prompt: &str) -> Vec<String> {
        let model = match role {
            Role::Plan => &self.plan_model,
            Role::Patch => &self.patch_model,
        };
        [
            "-p",
            prompt,
            "--model",
            model,
            "--strict-mcp-config",
            "--tools",
            "",
            "--output-format",
            "json",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }
}

impl Model for ClaudeModel {
    fn name(&self) -> &'static str {
        "claude"
    }
    fn call(&mut self, role: Role, prompt: &str) -> Result<String, String> {
        if !self.allowed {
            return Err("the claude model needs --allow-claude".into());
        }
        let out = Command::new(&self.bin)
            .args(self.args(role, prompt))
            .output()
            .map_err(|e| format!("{}: {e}", self.bin.display()))?;
        if !out.status.success() {
            return Err(format!("{} exited with {}", self.bin.display(), out.status));
        }
        let v: Value =
            serde_json::from_slice(&out.stdout).map_err(|e| format!("claude output: {e}"))?;
        v["result"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| "claude output has no result".into())
    }
}

fn trace_lines(traces: &[&Case]) -> String {
    traces
        .iter()
        .map(|c| {
            format!(
                "- Call: {}\n  Error: {}\n",
                redact::redact_trunc(&c.input, 300),
                redact::redact_trunc(&c.error, 300)
            )
        })
        .collect()
}

pub fn reflect_prompt(issue: &Issue, traces: &[&Case], past: &[String], angle: &str) -> String {
    let kinds: Vec<&str> = KINDS.iter().map(|k| k.as_str()).collect();
    let past = if past.is_empty() {
        "none".to_string()
    } else {
        past.join("; ")
    };
    format!(
        "You improve the instructions of a coding agent (Claude Code).\nClass: {}\nSeen: {} times, {:.0} minutes lost.\nAngle: {angle}\nTarget kinds: {}\nPast tries: {past}\n\nFailure traces (dev split only):\n{}\nReflect: why does the agent fail here, and what short instruction would stop it? Answer in at most 8 lines. End with one line 'Target: KIND'.",
        issue.class,
        issue.count,
        issue.minutes,
        kinds.join(", "),
        trace_lines(traces)
    )
}

pub fn patch_prompt(issue: &Issue, plan: &str, angle: &str) -> String {
    format!(
        "Write the instruction text for this plan, in plain simple English, at most 12 lines.\nClass: {}\nAngle: {angle}\nPlan:\n{plan}\n\nReply with JSON only: {{\"text\": \"...\", \"replay\": [{{\"field\": \"input|error|class\", \"pattern\": \"a regex that matches the failure traces of this class\"}}]}}",
        issue.class
    )
}

/// The target kind on the last `Target:` line of a plan.
pub fn parse_plan_target(plan: &str) -> Option<TargetKind> {
    plan.lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("Target:"))
        .and_then(|k| TargetKind::parse(k.trim()))
}

/// The text and replay patterns of a patch answer. The JSON may sit inside
/// other text (a code fence).
pub fn parse_patch(out: &str) -> Result<(String, Vec<(String, String)>), String> {
    let start = out.find('{').ok_or("patch answer has no JSON")?;
    let end = out.rfind('}').ok_or("patch answer has no JSON")?;
    if end < start {
        return Err("patch answer has no JSON".into());
    }
    let v: Value =
        serde_json::from_str(&out[start..=end]).map_err(|e| format!("patch answer: {e}"))?;
    let text = v["text"].as_str().unwrap_or("").trim().to_string();
    if text.is_empty() {
        return Err("patch answer has no text".into());
    }
    if text.len() > MAX_TEXT {
        return Err(format!("patch text is longer than {MAX_TEXT} bytes"));
    }
    let mut replay = Vec::new();
    for r in v["replay"].as_array().into_iter().flatten() {
        let field = r["field"].as_str().unwrap_or("");
        if !cycle::REPLAY_FIELDS.contains(&field) {
            return Err(format!("replay field '{field}' is not allowed"));
        }
        let pat = r["pattern"].as_str().unwrap_or("");
        Regex::new(pat).map_err(|e| format!("replay pattern: {e}"))?;
        replay.push((field.to_string(), pat.to_string()));
    }
    if replay.is_empty() {
        return Err("patch answer has no replay pattern".into());
    }
    Ok((text, replay))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub angle: String,
    pub kind: TargetKind,
    pub plan: String,
    pub text: String,
    pub replay: Vec<(String, String)>,
    pub hit: f64,
    pub false_rate: f64,
    pub len: usize,
}

impl Variant {
    pub fn candidate(&self, id: &str, class: &str) -> Candidate {
        Candidate {
            id: id.into(),
            fixes_class: class.into(),
            replay: self
                .replay
                .iter()
                .map(|(f, p)| (f.clone(), Regex::new(p).expect("checked in parse_patch")))
                .collect(),
            cases: vec![],
            text: Some(self.text.clone()),
            patch: None,
            dry_effect_dev: 0.0,
            dry_effect_heldout: 0.0,
            dry_token_rise: 0.0,
        }
    }
}

/// Zero-token score: stage 1 replay over the dev cases.
pub fn score(v: &mut Variant, class: &str, dev: &[Case]) {
    let s = cycle::stage1(&v.candidate("score", class), dev, &Prereg::default());
    v.hit = ratio(s.hits, s.targets);
    v.false_rate = ratio(s.false_hits, s.others);
    v.len = v.text.len();
}

fn ratio(a: usize, b: usize) -> f64 {
    if b == 0 {
        0.0
    } else {
        a as f64 / b as f64
    }
}

/// True when `a` is at least as good as `b` on every objective (hit rate
/// up, false rate down, length down) and better on one.
pub fn dominates(a: &Variant, b: &Variant) -> bool {
    a.hit >= b.hit
        && a.false_rate <= b.false_rate
        && a.len <= b.len
        && (a.hit > b.hit || a.false_rate < b.false_rate || a.len < b.len)
}

/// The indices of the variants that no other variant dominates.
pub fn pareto_front(vs: &[Variant]) -> Vec<usize> {
    (0..vs.len())
        .filter(|&i| !vs.iter().any(|o| dominates(o, &vs[i])))
        .collect()
}

/// The pick from the front: highest hit rate, then lowest false rate, then
/// shortest text, then the first.
pub fn pick(vs: &[Variant], front: &[usize]) -> Option<usize> {
    front.iter().copied().min_by(|&a, &b| {
        let (x, y) = (&vs[a], &vs[b]);
        y.hit
            .partial_cmp(&x.hit)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                x.false_rate
                    .partial_cmp(&y.false_rate)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then(x.len.cmp(&y.len))
            .then(a.cmp(&b))
    })
}

/// The dev cases of a class (no guard cases).
pub fn traces_of<'a>(class: &str, dev: &'a [Case]) -> Vec<&'a Case> {
    dev.iter()
        .filter(|c| c.suite != SUITE_GUARD && c.in_family(class))
        .collect()
}

/// All variants of one class, scored. A variant whose model call or answer
/// fails is left out; the errors come back too.
pub fn reflect(
    issue: &Issue,
    dev: &[Case],
    past: &[String],
    model: &mut dyn Model,
) -> (Vec<Variant>, Vec<String>) {
    let traces = traces_of(&issue.class, dev);
    let shown: Vec<&Case> = traces.iter().take(MAX_TRACES).copied().collect();
    let mut out = Vec::new();
    let mut errs = Vec::new();
    for angle in ANGLES {
        let r = (|| -> Result<Variant, String> {
            let plan = model.call(Role::Plan, &reflect_prompt(issue, &shown, past, angle))?;
            let kind = parse_plan_target(&plan).unwrap_or_else(|| default_kind(&issue.class));
            let ans = model.call(Role::Patch, &patch_prompt(issue, &plan, angle))?;
            let (text, replay) = parse_patch(&ans)?;
            let mut v = Variant {
                angle: angle.to_string(),
                kind,
                plan,
                text,
                replay,
                hit: 0.0,
                false_rate: 0.0,
                len: 0,
            };
            score(&mut v, &issue.class, dev);
            Ok(v)
        })();
        match r {
            Ok(v) => out.push(v),
            Err(e) => errs.push(format!("{angle}: {e}")),
        }
    }
    (out, errs)
}

pub struct Options {
    pub home: PathBuf,
    pub candidates: PathBuf,
    pub queue_dir: PathBuf,
    pub max: usize,
    /// The harness-loop binary for the probe commands of each ship plan.
    pub probe: String,
}

/// Shadow pairs before the switch: the same fixed count for every
/// candidate, written in its plan (never a time period).
pub const SWITCH_AFTER: u64 = 200;
/// Time limit of one probe run in shadow.
pub const PLAN_TIMEOUT_S: u64 = 10;

/// A word quoted for `sh`.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The ship plan (`ship.json`) of a candidate in `dir`. Every target kind
/// is a file that the candidate's `patch.diff` adds or extends, so:
///   - apply: `patch --forward` of the diff in the home folder (a script
///     also gets mode 755);
///   - undo: `patch -R -E` of the same diff: the added lines go, and a
///     file that the diff made is removed again;
///   - old and new: the probe of the candidate (`harness-loop probe`),
///     which only reads (effects `reads`);
///   - the switch comes after `SWITCH_AFTER` shadow pairs.
///
/// A CLAUDE.md candidate gets the same plan; `ship start` sends its apply
/// to Tony's queue and never runs it.
pub fn ship_plan(
    id: &str,
    class: &str,
    kind: TargetKind,
    rel: &str,
    dir: &Path,
    home: &Path,
    probe: &str,
) -> Value {
    let h = sh_quote(&home.display().to_string());
    let p = sh_quote(&dir.join("patch.diff").display().to_string());
    // A zero-context diff (an append) would apply twice: refuse when the
    // reverse of the patch fits, that is when it is applied already.
    let mut apply = format!(
        "if patch -d {h} -p1 -R --dry-run --batch --quiet -f -i {p} >/dev/null 2>&1; \
         then echo 'harness-loop: the patch is applied already' >&2; exit 1; fi; \
         patch -d {h} -p1 --forward --batch --quiet -r - -i {p}"
    );
    if kind == TargetKind::Script {
        apply += &format!(
            " && chmod 755 {}",
            sh_quote(&home.join(rel).display().to_string())
        );
    }
    // --forward: an undo of a patch that is not applied changes nothing
    // and fails; -r -: no reject file.
    let undo = format!("patch -d {h} -p1 -R -E --forward --batch --quiet -r - -i {p}");
    let arm = |a: &str| {
        json!([
            probe,
            "probe",
            "--candidate",
            dir.display().to_string(),
            "--arm",
            a
        ])
    };
    json!({"candidate": id, "target_kind": kind.as_str(), "old": arm("old"), "new": arm("new"),
           "apply": apply, "undo": undo, "switch_after": SWITCH_AFTER, "effects": ["reads"],
           "targets": [format!("~/{rel}")], "timeout_s": PLAN_TIMEOUT_S,
           "noise_floor": watch::DEFAULT_NOISE_FLOOR, "watch_class": class})
}

/// Write the ship plan into a placed candidate folder. The plan must pass
/// the same parser that `ship start` uses.
pub fn write_plan(
    id: &str,
    class: &str,
    kind: TargetKind,
    rel: &str,
    dir: &Path,
    o: &Options,
) -> Result<(), String> {
    let d = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let text =
        serde_json::to_string_pretty(&ship_plan(id, class, kind, rel, &d, &o.home, &o.probe))
            .expect("json")
            + "\n";
    ship::parse_plan(&text).map_err(|r| format!("ship plan of {id}: {r}"))?;
    fs::write(d.join(ship::PLAN_FILE), text).map_err(|e| format!("write ship plan of {id}: {e}"))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub class: String,
    pub count: u64,
    pub status: &'static str,
    pub candidate: Option<String>,
    pub target_kind: Option<&'static str>,
    pub target: Option<String>,
    pub detail: String,
    /// The queued patch command for Tony (status queued_for_tony).
    pub command: Option<String>,
}

impl Outcome {
    fn new(issue: &Issue, status: &'static str, detail: String) -> Outcome {
        Outcome {
            class: issue.class.clone(),
            count: issue.count,
            status,
            candidate: None,
            target_kind: None,
            target: None,
            detail,
            command: None,
        }
    }
    pub fn to_json(&self) -> Value {
        json!({"kind": "proposal", "class": self.class, "count": self.count,
               "status": self.status, "candidate": self.candidate,
               "target_kind": self.target_kind, "target": self.target,
               "detail": redact::redact(&self.detail), "command": self.command})
    }
}

/// Candidate folders already in `dir`.
pub fn count_candidates(dir: &Path) -> usize {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("candidate.json").exists())
        .count()
}

/// The command that Tony runs to apply a queued patch.
pub fn patch_command(patch_file: &Path) -> String {
    format!(
        "patch -d ~ -p1 --forward -i '{}'",
        patch_file.display().to_string().replace('\'', "'\\''")
    )
}

/// What `place` did with one patch.
#[derive(Debug, Clone, PartialEq)]
pub enum Placed {
    Written(PathBuf),
    Queued(PathBuf, String),
    Refused(&'static str),
    Exists,
}

/// Check the patch against the denylist, then write the candidate folder.
/// A CLAUDE.md or settings patch goes to the queue folder with a patch
/// command for Tony; any other denied path writes nothing.
pub fn place(
    id: &str,
    diff: &str,
    files: &[(&str, String)],
    home: &Path,
    candidates: &Path,
    queue_dir: &Path,
) -> std::io::Result<Placed> {
    let (root, queued) = match denylist::check_patch(diff, home, home) {
        Ok(_) => (candidates, false),
        Err(d) if TONY_RULES.contains(&d.rule) => (queue_dir, true),
        Err(d) => return Ok(Placed::Refused(d.rule)),
    };
    let d = root.join(id);
    if d.exists() {
        return Ok(Placed::Exists);
    }
    fs::create_dir_all(&d)?;
    fs::write(d.join("patch.diff"), diff)?;
    for (name, text) in files {
        fs::write(d.join(name), text)?;
    }
    if queued {
        let cmd = patch_command(&d.join("patch.diff"));
        fs::write(d.join("command.txt"), format!("{cmd}\n"))?;
        Ok(Placed::Queued(d, cmd))
    } else {
        Ok(Placed::Written(d))
    }
}

/// One proposal cycle. Writes at most `min(o.max, MAX_PER_CYCLE)` candidate
/// folders (counting those already in the folder) and returns one outcome
/// per class that it looked at.
pub fn propose(
    recs: &[Value],
    dev: &[Case],
    model: &mut dyn Model,
    o: &Options,
) -> Result<Vec<Outcome>, String> {
    let rej = rejections(recs);
    let slots = o
        .max
        .min(MAX_PER_CYCLE)
        .saturating_sub(count_candidates(&o.candidates));
    let mut out = Vec::new();
    let (mut written, mut tries) = (0usize, 0usize);
    for issue in promoted_issues(recs) {
        if written >= slots || tries >= MAX_TRIES {
            break;
        }
        if !may_return(&issue.class, issue.count, &rej) {
            let then = rej.get(&issue.class).copied().unwrap_or(0);
            out.push(Outcome::new(
                &issue,
                "skipped_rejected",
                format!("rejected at count {then}; needs {}", 2 * then),
            ));
            continue;
        }
        let traces = traces_of(&issue.class, dev);
        if traces.is_empty() {
            out.push(Outcome::new(
                &issue,
                "skipped_no_cases",
                "no dev case of this class".into(),
            ));
            continue;
        }
        tries += 1;
        let past = past_verdicts(recs, &issue.class);
        let (vs, errs) = reflect(&issue, dev, &past, model);
        let front = pareto_front(&vs);
        let Some(best) = pick(&vs, &front) else {
            out.push(Outcome::new(&issue, "model_error", errs.join("; ")));
            continue;
        };
        let v = &vs[best];
        let (kind, rel) = resolve_target(v.kind, &issue.class, &o.home);
        let existing = fs::read_to_string(o.home.join(&rel)).ok();
        let diff = add_diff(&rel, existing.as_deref(), &v.text);
        let h = pins::sha_bytes(format!("{}\u{0}{}\u{0}{rel}", issue.class, v.text).as_bytes());
        let id = format!("p-{}-{}", slug(&issue.class), &h[..8]);
        let cases: Vec<&str> = traces
            .iter()
            .take(MAX_CASES)
            .map(|c| c.id.as_str())
            .collect();
        let doc = json!({
            "id": id,
            "kind": kind.as_str(),
            "fixes_class": issue.class,
            "target": {"kind": kind.as_str(), "path": format!("~/{rel}")},
            "replay": v.replay.iter().map(|(f, p)| json!({"field": f, "pattern": p})).collect::<Vec<_>>(),
            "cases": cases,
            "issue": {"count": issue.count, "tokens": issue.tokens, "minutes": issue.minutes},
            "proposer": {"model": model.name(), "angle": v.angle, "variants": vs.len(),
                         "errors": errs},
            "front": front.iter().map(|&i| json!({"angle": vs[i].angle, "hit": vs[i].hit,
                         "false_rate": vs[i].false_rate, "len": vs[i].len, "picked": i == best}))
                         .collect::<Vec<_>>(),
            "dry": {"effect_dev": DRY_EFFECT, "effect_heldout": DRY_EFFECT, "token_rise": 0.02,
                    "note": "simulation knob for the dry runner, not a measurement"},
        });
        let files = [
            (
                "candidate.json",
                serde_json::to_string_pretty(&doc).expect("json") + "\n",
            ),
            ("plan.md", format!("{}\n", v.plan)),
            ("text.md", format!("{}\n", v.text)),
        ];
        let placed = place(&id, &diff, &files, &o.home, &o.candidates, &o.queue_dir)
            .map_err(|e| format!("write {id}: {e}"))?;
        let mut oc = Outcome::new(&issue, "", String::new());
        oc.candidate = Some(id.clone());
        oc.target_kind = Some(kind.as_str());
        oc.target = Some(format!("~/{rel}"));
        match placed {
            Placed::Written(d) => {
                write_plan(&id, &issue.class, kind, &rel, &d, o)?;
                written += 1;
                oc.status = "written";
                oc.detail = d.display().to_string();
            }
            Placed::Queued(d, cmd) => {
                write_plan(&id, &issue.class, kind, &rel, &d, o)?;
                oc.status = "queued_for_tony";
                oc.detail = d.display().to_string();
                oc.command = Some(cmd);
            }
            Placed::Refused(rule) => {
                oc.status = "refused";
                oc.detail = format!("patch touches a denied path: {rule}");
            }
            Placed::Exists => {
                oc.status = "exists";
                oc.detail = "the same candidate is already there".into();
            }
        }
        out.push(oc);
    }
    Ok(out)
}

/// Parse `bench export-dev` output: one case per line, ids checked.
pub fn parse_dev_export(text: &str) -> Result<Vec<Case>, String> {
    let mut out = Vec::new();
    for (i, l) in text.lines().enumerate() {
        if l.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(l).map_err(|e| format!("line {}: {e}", i + 1))?;
        out.push(Case::from_json(&v).map_err(|e| format!("line {}: {e}", i + 1))?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(class: &str, count: u64, promote: bool) -> Value {
        json!({"kind": "issue", "lane": "behavioral", "class": class, "count": count,
               "tokens": 10.0, "minutes": 2.0, "promote": promote,
               "evidence": [{"input": "SECRET-HELD-OUT-TEXT", "error": "x"}]})
    }
    fn case(class: &str, i: usize) -> Case {
        Case::new("replay", class, &format!("call {i}"), "boom", None)
    }
    fn dev() -> Vec<Case> {
        let mut v: Vec<Case> = (0..4).map(|i| case("worktree_guard", i)).collect();
        v.extend((0..4).map(|i| case("hook_block: install audit this adds an", 10 + i)));
        v.extend((0..3).map(|i| case("retry_same_call", 20 + i)));
        v.extend((0..3).map(|i| case("exit_nonzero: ls (2)", 30 + i)));
        v.extend(crate::bench::guard_cases().into_iter().take(2));
        v
    }
    struct Fx {
        _d: tempfile::TempDir,
        o: Options,
    }
    fn fx() -> Fx {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        fs::create_dir_all(home.join(".claude/hooks")).unwrap();
        fs::write(home.join(".claude/CLAUDE.md"), "# rules\nline two\n").unwrap();
        fs::write(home.join(".claude/hooks/install-audit.sh"), "#!/bin/sh\n").unwrap();
        let o = Options {
            candidates: d.path().join("cands"),
            queue_dir: d.path().join("queue"),
            home,
            max: 3,
            probe: "harness-loop".into(),
        };
        Fx { _d: d, o }
    }

    #[test]
    fn promoted_issues_sums_runs_and_keeps_only_promoted_behavioral() {
        let recs = vec![
            issue("a", 2, false),
            issue("a", 3, true),
            issue("b", 10, true),
            issue("c", 50, false),
            json!({"kind": "issue", "lane": "deterministic", "class": "d", "count": 99, "promote": true}),
            json!({"kind": "issue", "lane": "behavioral", "class": "", "count": 99, "promote": true}),
            json!({"kind": "run", "class": "a", "count": 99, "promote": true}),
        ];
        let got = promoted_issues(&recs);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].class, "b");
        assert_eq!(got[1].class, "a");
        assert_eq!(got[1].count, 5);
        assert_eq!(got[1].tokens, 20.0);
        assert_eq!(got[1].minutes, 4.0);
    }

    #[test]
    fn promoted_issues_ties_sort_by_class() {
        let got = promoted_issues(&[issue("z", 4, true), issue("y", 4, true)]);
        assert_eq!(got[0].class, "y");
    }

    #[test]
    fn rejections_and_doubling_rule() {
        let recs = vec![
            json!({"kind": "proposal", "class": "a", "count": 10, "status": "written", "candidate": "p-a"}),
            json!({"kind": "gate_decision", "candidate": "p-a", "verdict": "reject_overfit"}),
            json!({"kind": "proposal", "class": "b", "count": 7, "status": "refused"}),
            json!({"kind": "proposal", "class": "c", "count": 5, "status": "written", "candidate": "p-c"}),
            json!({"kind": "gate_decision", "candidate": "p-c", "verdict": "promote"}),
            json!({"kind": "proposal", "class": "d", "count": 5, "status": "written", "candidate": "p-d"}),
            json!({"kind": "gate_decision", "candidate": "p-d", "verdict": "deferred"}),
            json!({"kind": "proposal", "class": "e", "count": 5, "status": "queued_for_tony"}),
            json!({"kind": "gate_decision", "candidate": "unknown", "verdict": "reject_cost"}),
        ];
        let r = rejections(&recs);
        assert_eq!(r.len(), 2, "{r:?}");
        assert_eq!(r["a"], 10);
        assert_eq!(r["b"], 7);
        assert!(!may_return("a", 19, &r));
        assert!(may_return("a", 20, &r));
        assert!(!may_return("b", 13, &r));
        assert!(may_return("b", 14, &r));
        assert!(may_return("c", 1, &r));
    }

    #[test]
    fn past_verdicts_lists_only_own_candidates() {
        let recs = vec![
            json!({"kind": "proposal", "class": "a", "status": "written", "candidate": "p-a"}),
            json!({"kind": "proposal", "class": "a", "status": "refused", "candidate": "p-r"}),
            json!({"kind": "proposal", "class": "b", "status": "written", "candidate": "p-b"}),
            json!({"kind": "gate_decision", "candidate": "p-a", "verdict": "reject_no_gain", "why": "held-out 0.1"}),
            json!({"kind": "gate_decision", "candidate": "p-b", "verdict": "promote"}),
            json!({"kind": "gate_decision", "candidate": "p-r", "verdict": "refused"}),
        ];
        assert_eq!(past_verdicts(&recs, "a"), vec!["p-a: reject_no_gain"]);
        assert!(past_verdicts(&recs, "z").is_empty());
    }

    #[test]
    fn kinds_round_trip() {
        for k in KINDS {
            assert_eq!(TargetKind::parse(k.as_str()), Some(*k));
        }
        assert_eq!(TargetKind::parse("nope"), None);
    }

    #[test]
    fn slug_and_family() {
        assert_eq!(slug("exit_nonzero: ls (2)"), "exit-nonzero-ls-2");
        assert_eq!(slug("---"), "class");
        assert_eq!(slug("A__B"), "a-b");
        assert_eq!(slug(&"x".repeat(60)).len(), 40);
        assert_eq!(slug(&format!("{}_y", "x".repeat(39))), "x".repeat(39));
        assert_eq!(family("hook_block: x"), "hook_block");
        assert_eq!(family("worktree_guard"), "worktree_guard");
    }

    #[test]
    fn default_kinds() {
        assert_eq!(
            default_kind("hook_block: read-guard.sh"),
            TargetKind::HookText
        );
        for c in [
            "exit_nonzero: ls (2)",
            "timeout",
            "test_failure",
            "lint_failure",
        ] {
            assert_eq!(default_kind(c), TargetKind::KumodesuHint, "{c}");
        }
        for c in [
            "retry_same_call",
            "edit_not_read",
            "edit_no_match",
            "sleep_blocked",
            "compaction_auto",
        ] {
            assert_eq!(default_kind(c), TargetKind::ClaudeMd, "{c}");
        }
        assert_eq!(default_kind("worktree_guard"), TargetKind::Skill);
    }

    #[test]
    fn hook_files() {
        assert_eq!(
            hook_file("hook_block: read-guard.sh").as_deref(),
            Some("read-guard.sh")
        );
        assert_eq!(
            hook_file("hook_block: install audit this adds an").as_deref(),
            Some("install-audit.sh")
        );
        assert_eq!(
            hook_file("hook_block: use rg not grep rg").as_deref(),
            Some("prefer-rg-fd.sh")
        );
        assert_eq!(
            hook_file("hook_block: use fd not find examples").as_deref(),
            Some("prefer-rg-fd.sh")
        );
        assert_eq!(hook_file("hook_block: other text"), None);
        assert_eq!(hook_file("hook_block"), None);
    }

    #[test]
    fn target_paths() {
        let c = "exit_nonzero: ls (2)";
        assert_eq!(
            target_path(TargetKind::Skill, c).unwrap(),
            ".claude/skills/loop-exit-nonzero-ls-2/SKILL.md"
        );
        assert_eq!(
            target_path(TargetKind::KumodesuHint, c).unwrap(),
            ".local/share/kumodesu/hints/loop-exit-nonzero-ls-2.md"
        );
        assert_eq!(
            target_path(TargetKind::Script, c).unwrap(),
            ".local/bin/loop-exit-nonzero-ls-2"
        );
        assert_eq!(
            target_path(TargetKind::ClaudeMd, c).unwrap(),
            ".claude/CLAUDE.md"
        );
        assert_eq!(target_path(TargetKind::HookText, c), None);
        assert_eq!(
            target_path(TargetKind::HookText, "hook_block: a.sh").unwrap(),
            ".claude/hooks/a.sh"
        );
    }

    #[test]
    fn resolve_target_falls_back_for_a_missing_allowed_hook() {
        let f = fx();
        let h = &f.o.home;
        // missing and allowed: becomes a hint
        let (k, _) = resolve_target(TargetKind::HookText, "hook_block: read-guard.sh", h);
        assert_eq!(k, TargetKind::KumodesuHint);
        // no hook file named: hint
        let (k, _) = resolve_target(TargetKind::HookText, "hook_block: x", h);
        assert_eq!(k, TargetKind::KumodesuHint);
        // exists: stays
        fs::write(h.join(".claude/hooks/read-guard.sh"), "x\n").unwrap();
        let (k, p) = resolve_target(TargetKind::HookText, "hook_block: read-guard.sh", h);
        assert_eq!(
            (k, p.as_str()),
            (TargetKind::HookText, ".claude/hooks/read-guard.sh")
        );
        // missing but denied: stays, so that it is refused
        let (k, _) = resolve_target(TargetKind::HookText, "hook_block: agent-cap.sh", h);
        assert_eq!(k, TargetKind::HookText);
        // other kinds stay
        assert_eq!(
            resolve_target(TargetKind::Skill, "x", h).0,
            TargetKind::Skill
        );
    }

    #[test]
    fn add_diff_new_and_existing() {
        assert_eq!(
            add_diff("a/b.md", None, "x\ny"),
            "--- /dev/null\n+++ b/a/b.md\n@@ -0,0 +1,2 @@\n+x\n+y\n"
        );
        assert_eq!(
            add_diff("c.md", Some("1\n2\n3\n"), "z"),
            "--- a/c.md\n+++ b/c.md\n@@ -3,0 +4,1 @@\n+z\n"
        );
        assert_eq!(
            denylist::diff_targets(&add_diff("q.md", None, "z")),
            vec!["q.md"]
        );
    }

    #[test]
    fn dry_model_answers_parse() {
        let mut m = DryModel;
        let i = Issue {
            class: "hook_block: x".into(),
            count: 3,
            tokens: 0.0,
            minutes: 0.0,
        };
        let plan = m
            .call(Role::Plan, &reflect_prompt(&i, &[], &[], "rule"))
            .unwrap();
        assert_eq!(parse_plan_target(&plan), Some(TargetKind::HookText));
        for a in ANGLES {
            let ans = m.call(Role::Patch, &patch_prompt(&i, &plan, a)).unwrap();
            let (text, replay) = parse_patch(&ans).unwrap();
            assert!(text.contains("hook_block: x"));
            assert_eq!(
                replay,
                vec![("class".to_string(), "^hook_block: x".to_string())]
            );
        }
        let texts: Vec<String> = ANGLES
            .iter()
            .map(|a| {
                parse_patch(&m.call(Role::Patch, &patch_prompt(&i, "", a)).unwrap())
                    .unwrap()
                    .0
            })
            .collect();
        assert_ne!(texts[0], texts[1]);
        assert_ne!(texts[1], texts[2]);
        assert_ne!(texts[0], texts[2]);
        assert!(texts[2].contains("- read the error text"));
        assert!(m.call(Role::Plan, "no class here").is_err());
        assert_eq!(m.name(), "dry");
    }

    #[test]
    fn prompts_carry_fields_and_dev_traces() {
        let i = Issue {
            class: "worktree_guard".into(),
            count: 9,
            tokens: 0.0,
            minutes: 61.4,
        };
        let c = case("worktree_guard", 1);
        let p = reflect_prompt(&i, &[&c], &["p-x: reject_overfit".into()], "example");
        for want in [
            "Class: worktree_guard",
            "Seen: 9 times, 61 minutes",
            "Angle: example",
            "Past tries: p-x: reject_overfit",
            "- Call: call 1",
            "Error: boom",
            "kumodesu_hint",
            "claude_md",
        ] {
            assert!(p.contains(want), "{want} not in {p}");
        }
        assert!(reflect_prompt(&i, &[], &[], "rule").contains("Past tries: none"));
        let q = patch_prompt(&i, "THE PLAN", "rule");
        assert!(
            q.contains("THE PLAN")
                && q.contains("Class: worktree_guard")
                && q.contains("Angle: rule")
        );
    }

    #[test]
    fn parse_plan_target_takes_the_last_line() {
        assert_eq!(
            parse_plan_target("Target: skill\nx\n  Target: script  "),
            Some(TargetKind::Script)
        );
        assert_eq!(parse_plan_target("Target: bogus"), None);
        assert_eq!(parse_plan_target("nothing"), None);
    }

    #[test]
    fn parse_patch_checks_everything() {
        let ok = "```json\n{\"text\": \" hi \", \"replay\": [{\"field\": \"input\", \"pattern\": \"^ls\"}]}\n```";
        assert_eq!(
            parse_patch(ok).unwrap(),
            ("hi".into(), vec![("input".into(), "^ls".into())])
        );
        for bad in [
            "no json",
            "} {",
            "{\"text\": \"\", \"replay\": [{\"field\": \"input\", \"pattern\": \"x\"}]}",
            "{\"text\": \"t\", \"replay\": []}",
            "{\"text\": \"t\", \"replay\": [{\"field\": \"path\", \"pattern\": \"x\"}]}",
            "{\"text\": \"t\", \"replay\": [{\"field\": \"input\", \"pattern\": \"(\"}]}",
            "{not json}",
        ] {
            assert!(parse_patch(bad).is_err(), "{bad}");
        }
        let long = json!({"text": "x".repeat(MAX_TEXT + 1), "replay": [{"field": "class", "pattern": "x"}]}).to_string();
        assert!(parse_patch(&long).is_err());
        let edge =
            json!({"text": "x".repeat(MAX_TEXT), "replay": [{"field": "class", "pattern": "x"}]})
                .to_string();
        assert!(parse_patch(&edge).is_ok());
    }

    fn var(hit: f64, fr: f64, len: usize) -> Variant {
        Variant {
            angle: format!("{hit}-{fr}-{len}"),
            kind: TargetKind::Skill,
            plan: String::new(),
            text: String::new(),
            replay: vec![],
            hit,
            false_rate: fr,
            len,
        }
    }

    #[test]
    fn pareto_front_and_pick() {
        let vs = vec![
            var(1.0, 0.0, 100),
            var(1.0, 0.0, 50),
            var(0.5, 0.0, 10),
            var(0.5, 0.5, 200),
        ];
        assert_eq!(pareto_front(&vs), vec![1, 2]);
        assert_eq!(pick(&vs, &[1, 2]), Some(1));
        assert!(dominates(&vs[1], &vs[0]));
        assert!(!dominates(&vs[0], &vs[0]));
        assert!(!dominates(&vs[1], &vs[2]));
        assert!(dominates(&var(1.0, 0.0, 9), &var(0.9, 0.0, 9)));
        assert!(dominates(&var(1.0, 0.0, 9), &var(1.0, 0.1, 9)));
        assert!(!dominates(&var(1.0, 0.2, 9), &var(1.0, 0.1, 9)));
        assert!(!dominates(&var(1.0, 0.0, 10), &var(1.0, 0.0, 9)));
        // pick order: hit, then false rate, then length, then index
        let t = vec![
            var(0.5, 0.0, 1),
            var(0.9, 0.3, 50),
            var(0.9, 0.1, 80),
            var(0.9, 0.1, 60),
            var(0.9, 0.1, 60),
        ];
        assert_eq!(pick(&t, &[0, 1, 2, 3, 4]), Some(3));
        assert_eq!(pick(&t, &[4, 3]), Some(3));
        assert_eq!(pick(&t, &[]), None);
    }

    #[test]
    fn score_uses_dev_replay() {
        let d = dev();
        let mut v = var(0.0, 0.0, 0);
        v.text = "abc".into();
        v.replay = vec![("class".into(), "^worktree_guard".into())];
        score(&mut v, "worktree_guard", &d);
        assert_eq!((v.hit, v.false_rate, v.len), (1.0, 0.0, 3));
        v.replay = vec![("error".into(), "boom".into())];
        score(&mut v, "worktree_guard", &d);
        assert_eq!(v.hit, 1.0);
        assert!((v.false_rate - 1.0).abs() < 1e-9);
        score(&mut v, "nothing_here", &d);
        assert_eq!(v.hit, 0.0);
        assert_eq!(ratio(1, 4), 0.25);
        assert_eq!(ratio(3, 0), 0.0);
    }

    #[test]
    fn traces_skip_guard_and_other_classes() {
        let d = dev();
        assert_eq!(traces_of("worktree_guard", &d).len(), 4);
        assert_eq!(traces_of("exit_nonzero", &d).len(), 3);
        let g = &crate::bench::guard_cases()[0];
        assert!(traces_of(&g.class, &d).is_empty());
    }

    #[test]
    fn writes_at_most_three_candidates_with_class_target_and_dev_cases() {
        let f = fx();
        let mut recs: Vec<Value> = ["worktree_guard", "exit_nonzero: ls (2)", "a1", "a2"]
            .iter()
            .enumerate()
            .map(|(i, c)| issue(c, 100 - i as u64, true))
            .collect();
        let mut d = dev();
        d.extend((0..2).map(|i| case("a1", 40 + i)));
        d.extend((0..2).map(|i| case("a2", 50 + i)));
        recs.push(issue("no_cases", 1, true));
        let got = propose(&recs, &d, &mut DryModel, &f.o).unwrap();
        let written: Vec<&Outcome> = got.iter().filter(|o| o.status == "written").collect();
        assert_eq!(written.len(), 3, "{got:?}");
        assert_eq!(got.len(), 3, "stops after the third: {got:?}");
        assert_eq!(count_candidates(&f.o.candidates), 3);
        let dev_ids: Vec<&str> = d.iter().map(|c| c.id.as_str()).collect();
        for o in &written {
            let dir = f.o.candidates.join(o.candidate.as_ref().unwrap());
            let c = cycle::parse_candidate(&dir).unwrap();
            assert_eq!(c.fixes_class, o.class);
            assert!(!c.cases.is_empty());
            for id in &c.cases {
                assert!(dev_ids.contains(&id.as_str()));
                let case = d.iter().find(|x| &x.id == id).unwrap();
                assert!(case.in_family(&o.class));
            }
            let v: Value =
                serde_json::from_str(&fs::read_to_string(dir.join("candidate.json")).unwrap())
                    .unwrap();
            assert_eq!(
                v["target"]["path"].as_str().unwrap(),
                o.target.as_deref().unwrap()
            );
            assert_eq!(v["proposer"]["variants"], 3);
            assert_eq!(
                v["front"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|x| x["picked"] == true)
                    .count(),
                1
            );
            assert!(dir.join("patch.diff").exists() && dir.join("plan.md").exists());
            assert!(c.text.is_some() && c.patch.is_some());
        }
        assert_eq!(written[0].target_kind, Some("skill"));
        assert_eq!(written[1].target_kind, Some("kumodesu_hint"));
        // the folder is full: a second run writes nothing
        let again = propose(&recs, &d, &mut DryModel, &f.o).unwrap();
        assert!(again.is_empty(), "{again:?}");
    }

    #[test]
    fn max_option_caps_and_never_goes_above_three() {
        let f = fx();
        let recs: Vec<Value> = (0..8)
            .map(|i| issue(&format!("c{i}"), 50 - i, true))
            .collect();
        let d: Vec<Case> = (0..8)
            .flat_map(|i| (0..2).map(move |j| case(&format!("c{i}"), i * 10 + j)))
            .collect();
        let mut o = f.o;
        o.max = 1;
        let got = propose(&recs, &d, &mut DryModel, &o).unwrap();
        assert_eq!(got.iter().filter(|x| x.status == "written").count(), 1);
        o.max = 99;
        let got = propose(&recs, &d, &mut DryModel, &o).unwrap();
        assert_eq!(got.iter().filter(|x| x.status == "written").count(), 2);
        assert_eq!(count_candidates(&o.candidates), 3);
    }

    #[test]
    fn skips_rejected_and_classes_without_cases() {
        let f = fx();
        let mut recs = vec![
            issue("worktree_guard", 15, true),
            issue("no_cases", 9, true),
        ];
        recs.push(json!({"kind": "proposal", "class": "worktree_guard", "count": 10, "status": "refused"}));
        let got = propose(&recs, &dev(), &mut DryModel, &f.o).unwrap();
        assert_eq!(got[0].status, "skipped_rejected");
        assert_eq!(got[0].detail, "rejected at count 10; needs 20");
        assert_eq!(got[1].status, "skipped_no_cases");
        assert_eq!(count_candidates(&f.o.candidates), 0);
        recs.push(issue("worktree_guard", 5, true));
        let got = propose(&recs, &dev(), &mut DryModel, &f.o).unwrap();
        assert_eq!(got[0].status, "written", "count 20 is double: {got:?}");
    }

    #[test]
    fn claude_md_goes_to_tony_and_is_never_applied() {
        let f = fx();
        let before = fs::read_to_string(f.o.home.join(".claude/CLAUDE.md")).unwrap();
        let got = propose(
            &[issue("retry_same_call", 9, true)],
            &dev(),
            &mut DryModel,
            &f.o,
        )
        .unwrap();
        assert_eq!(got[0].status, "queued_for_tony", "{got:?}");
        assert_eq!(got[0].target.as_deref(), Some("~/.claude/CLAUDE.md"));
        let dir = f.o.queue_dir.join(got[0].candidate.as_ref().unwrap());
        let cmd = fs::read_to_string(dir.join("command.txt")).unwrap();
        assert!(cmd.starts_with("patch -d ~ -p1 --forward -i '"), "{cmd}");
        assert_eq!(got[0].command.as_deref(), Some(cmd.trim_end()));
        let diff = fs::read_to_string(dir.join("patch.diff")).unwrap();
        assert!(
            diff.starts_with("--- a/.claude/CLAUDE.md\n+++ b/.claude/CLAUDE.md\n@@ -2,0 +3,"),
            "{diff}"
        );
        assert_eq!(
            fs::read_to_string(f.o.home.join(".claude/CLAUDE.md")).unwrap(),
            before
        );
        assert_eq!(count_candidates(&f.o.candidates), 0);
        // a queued patch takes no candidate slot
        assert!(rejections(&[got[0].to_json()]).is_empty());
    }

    #[test]
    fn forbidden_hook_patch_is_refused_and_nothing_is_written() {
        let f = fx();
        let before = fs::read_to_string(f.o.home.join(".claude/hooks/install-audit.sh")).unwrap();
        let got = propose(
            &[issue("hook_block: install audit this adds an", 9, true)],
            &dev(),
            &mut DryModel,
            &f.o,
        )
        .unwrap();
        assert_eq!(got[0].status, "refused", "{got:?}");
        assert_eq!(
            got[0].detail,
            "patch touches a denied path: hook_install_audit"
        );
        assert!(!f.o.candidates.exists() || count_candidates(&f.o.candidates) == 0);
        assert!(!f.o.queue_dir.exists());
        assert_eq!(
            fs::read_to_string(f.o.home.join(".claude/hooks/install-audit.sh")).unwrap(),
            before
        );
        // the refusal is a rejection at its count
        assert_eq!(
            rejections(&[got[0].to_json()])["hook_block: install audit this adds an"],
            9
        );
    }

    #[test]
    fn place_refuses_every_denied_rule_and_queues_only_tony_rules() {
        let f = fx();
        let h = &f.o.home;
        let paths = [
            (".claude/settings.json", "claude_settings"),
            (".claude/x/settings.local.json", "permission_rules"),
            (".claude/hooks/agent-cap.sh", "hook_agent_cap"),
            (".claude/hooks/install-audit.sh", "hook_install_audit"),
            (".claude/hooks/git-shadow/x.sh", "hook_git_shadow"),
            (
                ".claude/hooks/simple-english-strict.sh",
                "hook_simple_english_strict",
            ),
            ("github/taskhive/src/kanban.rs", "murmel_approval_code"),
            (".local/bin/murmel", "murmel_binary"),
            ("github/harness-loop/src/propose.rs", "loop_code"),
            (".local/share/harness-loop/bench/dev.jsonl", "bench"),
            (".local/share/harness-loop/gate/prereg.json", "gate"),
            (".local/state/harness-loop/ledger.jsonl", "ledger"),
            ("x/CLAUDE.md", "claude_md"),
            (".ssh/config", "secrets"),
        ];
        assert_eq!(paths.len(), denylist::RULES.len());
        for (i, (p, rule)) in paths.iter().enumerate() {
            let before = fs::read(h.join(p)).ok();
            let diff = add_diff(p, None, "x");
            let got = place(
                &format!("c{i}"),
                &diff,
                &[],
                h,
                &f.o.candidates,
                &f.o.queue_dir,
            )
            .unwrap();
            if TONY_RULES.contains(rule) {
                assert!(matches!(got, Placed::Queued(..)), "{p}: {got:?}");
            } else {
                assert_eq!(got, Placed::Refused(rule), "{p}");
            }
            assert_eq!(fs::read(h.join(p)).ok(), before, "{p} was changed");
        }
        assert_eq!(count_candidates(&f.o.candidates), 0);
        // an allowed path is written once, then reported as existing
        let ok = add_diff(".claude/skills/loop-x/SKILL.md", None, "x");
        let files = [("candidate.json", "{}".to_string())];
        assert!(matches!(
            place("ok", &ok, &files, h, &f.o.candidates, &f.o.queue_dir).unwrap(),
            Placed::Written(_)
        ));
        assert_eq!(
            place("ok", &ok, &files, h, &f.o.candidates, &f.o.queue_dir).unwrap(),
            Placed::Exists
        );
        assert_eq!(
            fs::read_to_string(f.o.candidates.join("ok/patch.diff")).unwrap(),
            ok
        );
        assert!(!h.join(".claude/skills/loop-x/SKILL.md").exists());
        // an empty patch is refused
        assert_eq!(
            place("e", "", &[], h, &f.o.candidates, &f.o.queue_dir).unwrap(),
            Placed::Refused("empty_patch")
        );
    }

    #[test]
    fn ledger_evidence_never_reaches_a_candidate() {
        let f = fx();
        let got = propose(
            &[issue("worktree_guard", 9, true)],
            &dev(),
            &mut DryModel,
            &f.o,
        )
        .unwrap();
        let dir = f.o.candidates.join(got[0].candidate.as_ref().unwrap());
        for e in fs::read_dir(&dir).unwrap().flatten() {
            let t = fs::read_to_string(e.path()).unwrap();
            assert!(
                !t.contains("SECRET-HELD-OUT-TEXT"),
                "{}",
                e.path().display()
            );
        }
    }

    struct Failing(usize);
    impl Model for Failing {
        fn name(&self) -> &'static str {
            "failing"
        }
        fn call(&mut self, role: Role, prompt: &str) -> Result<String, String> {
            self.0 += 1;
            match (role, self.0) {
                (Role::Plan, _) => DryModel.call(role, prompt),
                (Role::Patch, n) if n % 4 == 0 => DryModel.call(role, prompt),
                _ => Err("no quota".into()),
            }
        }
    }

    #[test]
    fn model_errors_drop_variants_or_the_class() {
        let i = Issue {
            class: "worktree_guard".into(),
            count: 3,
            tokens: 0.0,
            minutes: 0.0,
        };
        let (vs, errs) = reflect(&i, &dev(), &[], &mut Failing(0));
        assert_eq!(vs.len(), 1);
        assert_eq!(errs.len(), 2);
        assert!(errs[0].starts_with("rule: no quota"));
        let f = fx();
        let mut never = ClaudeModel {
            bin: "/bin/false".into(),
            allowed: false,
            plan_model: "fable".into(),
            patch_model: "opus".into(),
        };
        let got = propose(
            &[issue("worktree_guard", 3, true)],
            &dev(),
            &mut never,
            &f.o,
        )
        .unwrap();
        assert_eq!(got[0].status, "model_error");
        assert!(got[0].detail.contains("needs --allow-claude"));
        assert_eq!(count_candidates(&f.o.candidates), 0);
    }

    #[test]
    fn tries_are_capped() {
        let f = fx();
        let recs: Vec<Value> = (0..10)
            .map(|i| issue(&format!("c{i}"), 50 - i, true))
            .collect();
        let d: Vec<Case> = (0..10)
            .map(|i| case(&format!("c{i}"), i as usize))
            .collect();
        let mut never = ClaudeModel {
            bin: "/bin/false".into(),
            allowed: false,
            plan_model: "f".into(),
            patch_model: "o".into(),
        };
        let got = propose(&recs, &d, &mut never, &f.o).unwrap();
        assert_eq!(got.len(), MAX_TRIES);
    }

    #[test]
    fn claude_model_args_and_stub_runs() {
        let m = ClaudeModel {
            bin: "c".into(),
            allowed: true,
            plan_model: "fable".into(),
            patch_model: "opus".into(),
        };
        let a = m.args(Role::Plan, "P");
        assert_eq!(
            a,
            [
                "-p",
                "P",
                "--model",
                "fable",
                "--strict-mcp-config",
                "--tools",
                "",
                "--output-format",
                "json"
            ]
        );
        assert_eq!(m.args(Role::Patch, "P")[3], "opus");
        let d = tempfile::tempdir().unwrap();
        let stub = d.path().join("claude");
        let args_file = d.path().join("args");
        fs::write(
            &stub,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\necho '{{\"result\": \"ANSWER\"}}'\n",
                args_file.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let mut m = ClaudeModel {
            bin: stub.clone(),
            ..m
        };
        assert_eq!(m.call(Role::Plan, "Q").unwrap(), "ANSWER");
        assert!(fs::read_to_string(&args_file)
            .unwrap()
            .contains("--strict-mcp-config"));
        assert_eq!(m.name(), "claude");
        fs::write(&stub, "#!/bin/sh\necho '{}'\n").unwrap();
        assert!(m.call(Role::Plan, "Q").unwrap_err().contains("no result"));
        fs::write(&stub, "#!/bin/sh\necho nope\n").unwrap();
        assert!(m
            .call(Role::Plan, "Q")
            .unwrap_err()
            .contains("claude output"));
        fs::write(&stub, "#!/bin/sh\nexit 2\n").unwrap();
        assert!(m.call(Role::Plan, "Q").unwrap_err().contains("exited"));
        m.bin = d.path().join("missing");
        assert!(m.call(Role::Plan, "Q").is_err());
    }

    #[test]
    fn dev_export_round_trip() {
        let d = dev();
        let text: String = d.iter().map(|c| format!("{}\n\n", c.to_json())).collect();
        assert_eq!(parse_dev_export(&text).unwrap(), d);
        assert!(parse_dev_export("{bad").is_err());
        let mut v = d[0].to_json();
        v["input"] = json!("changed");
        assert!(parse_dev_export(&v.to_string()).is_err());
    }

    #[test]
    fn patch_command_quotes() {
        assert_eq!(
            patch_command(Path::new("/a/b'c")),
            "patch -d ~ -p1 --forward -i '/a/b'\\''c'"
        );
    }

    #[test]
    fn outcome_json() {
        let i = Issue {
            class: "c".into(),
            count: 4,
            tokens: 0.0,
            minutes: 0.0,
        };
        let v = Outcome::new(&i, "written", "d".into()).to_json();
        assert_eq!(v["kind"], "proposal");
        assert_eq!(v["class"], "c");
        assert_eq!(v["count"], 4);
        assert_eq!(v["status"], "written");
    }

    #[test]
    fn sh_quote_survives_quotes_and_spaces() {
        assert_eq!(sh_quote("/a b"), "'/a b'");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
        let o = std::process::Command::new("sh")
            .args(["-c", &format!("printf %s {}", sh_quote("a 'b' $c"))])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&o.stdout), "a 'b' $c");
    }

    #[test]
    fn each_target_kind_gets_a_plan_that_ship_accepts() {
        let home = Path::new("/h");
        let dir = Path::new("/c/p-x");
        for &k in KINDS {
            let rel = target_path(k, "hook_block: x y.sh").unwrap();
            let v = ship_plan("p-x", "hook_block: x y.sh", k, &rel, dir, home, "/bin/hl");
            let p = ship::parse_plan(&v.to_string()).unwrap_or_else(|r| panic!("{k:?}: {r}"));
            assert_eq!(p.candidate, "p-x");
            assert_eq!(p.switch_after, SWITCH_AFTER);
            assert_eq!(p.switch_after, 200);
            assert_eq!(p.effects, vec![ship::Effect::Reads]);
            assert!(!p.side_effects());
            assert_eq!(p.dry_mode(), ship::DryMode::Real);
            assert_eq!(p.timeout_s, PLAN_TIMEOUT_S);
            assert_eq!(p.timeout_s, 10);
            assert_eq!(p.noise_floor, watch::DEFAULT_NOISE_FLOOR);
            assert_eq!(p.targets, vec![format!("~/{rel}")]);
            assert_eq!(v["target_kind"], k.as_str());
            assert_eq!(p.watch_class.as_deref(), Some("hook_block: x y.sh"));
            for (arm, cmd) in [("old", &p.old), ("new", &p.new)] {
                assert_eq!(
                    cmd,
                    &vec!["/bin/hl", "probe", "--candidate", "/c/p-x", "--arm", arm]
                );
            }
            assert!(
                p.apply.starts_with(
                    "if patch -d '/h' -p1 -R --dry-run --batch --quiet -f -i '/c/p-x/patch.diff' >/dev/null 2>&1; then"
                ),
                "{}",
                p.apply
            );
            assert!(
                p.apply.contains(
                    "; fi; patch -d '/h' -p1 --forward --batch --quiet -r - -i '/c/p-x/patch.diff'"
                ),
                "{}",
                p.apply
            );
            assert_eq!(
                p.undo,
                "patch -d '/h' -p1 -R -E --forward --batch --quiet -r - -i '/c/p-x/patch.diff'"
            );
            assert_eq!(
                p.apply.contains("chmod 755"),
                k == TargetKind::Script,
                "{}",
                p.apply
            );
        }
        let s = ship_plan(
            "p-s",
            "c",
            TargetKind::Script,
            ".local/bin/loop-x",
            dir,
            home,
            "hl",
        );
        assert!(s["apply"]
            .as_str()
            .unwrap()
            .ends_with(" && chmod 755 '/h/.local/bin/loop-x'"));
    }

    /// Run a plan's apply and undo for real in a scratch home: the target
    /// gets the text, and the undo gives back the exact old state.
    #[test]
    fn apply_then_undo_restores_the_home_for_each_kind() {
        use std::os::unix::fs::PermissionsExt;
        let run = |cmd: &str| {
            std::process::Command::new("sh")
                .args(["-c", cmd])
                .output()
                .unwrap()
        };
        for &k in KINDS {
            for exists in [false, true] {
                let d = tempfile::tempdir().unwrap();
                let home = d.path().join("home dir");
                let dir = d.path().join("cands/p-x");
                fs::create_dir_all(&dir).unwrap();
                let rel = target_path(k, "hook_block: x y.sh").unwrap();
                let file = home.join(&rel);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                let old = "line one\nline two\n";
                if exists {
                    fs::write(&file, old).unwrap();
                }
                let text = "# loop rule\nDo the thing.";
                let diff = add_diff(&rel, exists.then_some(old), text);
                fs::write(dir.join("patch.diff"), &diff).unwrap();
                let v = ship_plan("p-x", "c", k, &rel, &dir, &home, "hl");
                let p = ship::parse_plan(&v.to_string()).unwrap();
                let o = run(&p.apply);
                assert!(o.status.success(), "{k:?} {exists}: {o:?}");
                let now = fs::read_to_string(&file).unwrap();
                let want = if exists {
                    format!("{old}{text}\n")
                } else {
                    format!("{text}\n")
                };
                assert_eq!(now, want, "{k:?} {exists}");
                if k == TargetKind::Script {
                    let mode = fs::metadata(&file).unwrap().permissions().mode();
                    assert_eq!(mode & 0o777, 0o755);
                }
                // a second apply finds the patch applied and fails
                assert!(!run(&p.apply).status.success(), "{k:?} {exists}");
                assert_eq!(fs::read_to_string(&file).unwrap(), want);
                let o = run(&p.undo);
                assert!(o.status.success(), "{k:?} {exists}: {o:?}");
                let check = || {
                    if exists {
                        assert_eq!(fs::read_to_string(&file).unwrap(), old, "{k:?}");
                    } else {
                        assert!(!file.exists(), "{k:?}: the undo leaves the made file");
                    }
                };
                check();
                // a second undo fails and changes nothing
                assert!(!run(&p.undo).status.success(), "{k:?} {exists}");
                check();
                // no backup or reject files are left (patch removes a
                // folder that the undo left empty)
                let names: Vec<String> = fs::read_dir(file.parent().unwrap())
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect();
                assert!(
                    names
                        .iter()
                        .all(|n| !n.ends_with(".orig") && !n.ends_with(".rej")),
                    "{names:?}"
                );
            }
        }
    }

    #[test]
    fn propose_writes_a_plan_in_each_written_and_queued_folder() {
        let f = fx();
        let mut recs: Vec<Value> = ["worktree_guard", "exit_nonzero: ls (2)", "retry_same_call"]
            .iter()
            .enumerate()
            .map(|(i, c)| issue(c, 100 - i as u64, true))
            .collect();
        recs.push(issue("hook_block: install audit this adds an", 50, true));
        let mut d = dev();
        d.extend((0..2).map(|i| case("retry_same_call", 60 + i)));
        d.extend((0..2).map(|i| case("hook_block: install audit this adds an", 70 + i)));
        let got = propose(&recs, &d, &mut DryModel, &f.o).unwrap();
        let st: Vec<&str> = got.iter().map(|o| o.status).collect();
        assert_eq!(
            st,
            vec!["written", "written", "queued_for_tony", "refused"],
            "{got:?}"
        );
        for o in &got {
            let Some(id) = o.candidate.as_ref() else {
                continue;
            };
            let root = if o.status == "queued_for_tony" {
                &f.o.queue_dir
            } else {
                &f.o.candidates
            };
            let dir = root.join(id);
            let plan_file = dir.join(ship::PLAN_FILE);
            if o.status == "refused" {
                assert!(!dir.exists());
                continue;
            }
            let p = ship::parse_plan(&fs::read_to_string(&plan_file).unwrap()).unwrap();
            assert_eq!(&p.candidate, id);
            assert_eq!(p.switch_after, SWITCH_AFTER);
            assert_eq!(p.targets, vec![o.target.clone().unwrap()]);
            assert_eq!(p.watch_class.as_deref(), Some(o.class.as_str()));
            let abs = std::path::absolute(&dir).unwrap();
            assert!(p
                .undo
                .contains(&abs.join("patch.diff").display().to_string()));
            assert_eq!(p.new[0], "harness-loop");
            assert_eq!(p.new[3], abs.display().to_string());
        }
        // the home folder is never changed by a plan that was only written
        assert!(!f.o.home.join(".claude/skills").exists());
    }
}
