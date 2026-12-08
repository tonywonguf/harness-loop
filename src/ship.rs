//! Ship, shadow, watch and rollback (stages 5 and 6 of epic 759622b0).
//!
//! A candidate that the gate promoted ships only with a plan file
//! (`ship.json` in its candidate folder). The plan names the old and the
//! new command, the apply and the undo command, the fixed number of
//! shadow pairs before the switch, and the side effects of the new
//! command. Rules (each has a test):
//!
//! - No undo command: no start.
//! - Shadow: old and new get the same input. Only the old output is used
//!   (printed). Each pair is logged in the ledger and compared. A new
//!   failure where the old version passed is a regression: the shadow
//!   stops and nothing switches.
//! - The switch comes at the fixed count of the plan, never after a time.
//! - Only one candidate is in shadow or watch at a time. The ledger is the
//!   state: a ship is active from `ship_start` to its end record.
//! - A new command that sends, writes or deletes never runs for real: it
//!   runs with its dry-run arguments in a scratch home folder, or, with no
//!   dry-run arguments, it is only logged. Its switch is a command for Tony.
//! - CLAUDE.md, settings and permission changes are never applied: the
//!   apply command goes to Tony's command queue.
//! - Watch: after the switch the live fail share is compared with the
//!   pre-switch window at counts 100, 300 and 1,000. A drop beyond the
//!   noise band runs the undo, logs it and opens a Murmel task.
//! - A failed undo blocks every new ship until `ship clear`.

use crate::{denylist, ledger, propose, redact, util, watch};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const PLAN_FILE: &str = "ship.json";
pub const DEFAULT_TIMEOUT_S: u64 = 10;
pub const APPLY_TIMEOUT_S: u64 = 120;
/// Records that end a ship and free the slot.
pub const END_KINDS: &[&str] = &["shadow_abort", "watch_done", "rollback", "ship_tony"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    None,
    Reads,
    Sends,
    Writes,
    Deletes,
}

impl Effect {
    pub fn parse(s: &str) -> Option<Effect> {
        match s {
            "none" => Some(Effect::None),
            "reads" => Some(Effect::Reads),
            "sends" => Some(Effect::Sends),
            "writes" => Some(Effect::Writes),
            "deletes" => Some(Effect::Deletes),
            _ => None,
        }
    }
    pub fn side_effect(self) -> bool {
        matches!(self, Effect::Sends | Effect::Writes | Effect::Deletes)
    }
}

/// How the new command runs in shadow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DryMode {
    /// No side effects: it runs as it is.
    Real,
    /// Side effects: it runs with its dry-run arguments in a scratch home.
    DryArgs,
    /// Side effects and no dry-run arguments: it never runs, it is logged.
    LogOnly,
}

impl DryMode {
    pub fn as_str(self) -> &'static str {
        match self {
            DryMode::Real => "real",
            DryMode::DryArgs => "dry_args",
            DryMode::LogOnly => "log_only",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub candidate: String,
    pub old: Vec<String>,
    pub new: Vec<String>,
    pub apply: String,
    pub undo: String,
    pub switch_after: u64,
    pub effects: Vec<Effect>,
    pub dry_args: Option<Vec<String>>,
    pub targets: Vec<String>,
    pub timeout_s: u64,
    pub noise_floor: f64,
    /// The failure class whose nightly capture counts are the watch
    /// metric. Without it, the metric is the exit status of the live
    /// command and outside observations.
    pub watch_class: Option<String>,
}

impl Plan {
    pub fn side_effects(&self) -> bool {
        self.effects.iter().any(|e| e.side_effect())
    }
    pub fn dry_mode(&self) -> DryMode {
        match (self.side_effects(), &self.dry_args) {
            (false, _) => DryMode::Real,
            (true, Some(_)) => DryMode::DryArgs,
            (true, None) => DryMode::LogOnly,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub rule: &'static str,
    pub detail: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.rule, self.detail)
    }
}

fn refuse(rule: &'static str, detail: impl Into<String>) -> Refusal {
    Refusal {
        rule,
        detail: detail.into(),
    }
}

fn strings(v: &Value) -> Option<Vec<String>> {
    v.as_array()?
        .iter()
        .map(|x| x.as_str().map(String::from))
        .collect()
}

fn argv(v: &Value) -> Option<Vec<String>> {
    strings(v).filter(|a| !a.is_empty() && !a[0].is_empty())
}

pub fn parse_plan(text: &str) -> Result<Plan, Refusal> {
    let v: Value = serde_json::from_str(text).map_err(|e| refuse("bad_plan", e.to_string()))?;
    let s = |k: &str| {
        v[k].as_str()
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(String::from)
    };
    let undo = s("undo").ok_or_else(|| refuse("no_undo", "the plan has no undo command"))?;
    if redact::redact(&undo) != undo {
        return Err(refuse(
            "undo_has_secret",
            "the undo command holds a secret and cannot be logged",
        ));
    }
    let apply = s("apply").ok_or_else(|| refuse("no_apply", "the plan has no apply command"))?;
    let candidate =
        s("candidate").ok_or_else(|| refuse("bad_plan", "the plan names no candidate"))?;
    let switch_after = v["switch_after"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or_else(|| refuse("no_switch_count", "switch_after must be a count above 0"))?;
    let old = argv(&v["old"]).ok_or_else(|| refuse("bad_plan", "old needs a command list"))?;
    let new = argv(&v["new"]).ok_or_else(|| refuse("bad_plan", "new needs a command list"))?;
    let list = v["effects"]
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| refuse("no_effects", "the plan must list the effects of new"))?;
    let mut effects = Vec::new();
    for e in list {
        let name = e.as_str().unwrap_or("");
        effects.push(Effect::parse(name).ok_or_else(|| refuse("bad_effect", name))?);
    }
    let dry_args = if v["dry_args"].is_null() {
        None
    } else {
        Some(
            strings(&v["dry_args"])
                .ok_or_else(|| refuse("bad_plan", "dry_args must be a list of strings"))?,
        )
    };
    let targets = if v["targets"].is_null() {
        Vec::new()
    } else {
        strings(&v["targets"]).ok_or_else(|| refuse("bad_plan", "targets must be strings"))?
    };
    let timeout_s = v["timeout_s"].as_u64().unwrap_or(DEFAULT_TIMEOUT_S).max(1);
    let noise_floor = v["noise_floor"]
        .as_f64()
        .unwrap_or(watch::DEFAULT_NOISE_FLOOR);
    if !(0.0..1.0).contains(&noise_floor) {
        return Err(refuse("bad_plan", "noise_floor must be in 0..1"));
    }
    let watch_class = match &v["watch_class"] {
        Value::Null => None,
        Value::String(c) if !c.trim().is_empty() => Some(c.trim().to_string()),
        _ => {
            return Err(refuse(
                "bad_plan",
                "watch_class must be a failure class name",
            ))
        }
    };
    Ok(Plan {
        candidate,
        old,
        new,
        apply,
        undo,
        switch_after,
        effects,
        dry_args,
        targets,
        timeout_s,
        noise_floor,
        watch_class,
    })
}

pub fn sha(s: &str) -> String {
    ledger::hex(&Sha256::digest(s.as_bytes()))
}

// ---------------------------------------------------------------- state

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Shadow,
    Watch,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Active {
    pub ship: String,
    pub candidate: String,
    pub plan_path: PathBuf,
    pub plan_sha: String,
    pub undo: String,
    pub phase: Phase,
    pub pairs: u64,
    pub regressions: u64,
    pub pre_n: u64,
    pub pre_fail: u64,
    pub post_n: u64,
    pub post_fail: u64,
    /// Capture metric events (ship_obs with source "capture").
    pub cap_pre_n: u64,
    pub cap_pre_fail: u64,
    pub cap_post_n: u64,
    pub cap_post_fail: u64,
}

impl Active {
    /// The watch window (pre_n, pre_fail, post_n, post_fail) of the plan's
    /// metric: only capture events for a plan with a watch class, else
    /// every event.
    pub fn window(&self, plan: &Plan) -> (u64, u64, u64, u64) {
        if plan.watch_class.is_some() {
            (
                self.cap_pre_n,
                self.cap_pre_fail,
                self.cap_post_n,
                self.cap_post_fail,
            )
        } else {
            (self.pre_n, self.pre_fail, self.post_n, self.post_fail)
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Slot {
    Free,
    Busy(Active),
    /// A rollback whose undo failed: no new ship until `ship clear`.
    Blocked(String),
}

/// The ship slot, from the ledger records.
pub fn slot(recs: &[Value]) -> Slot {
    let mut active: Option<Active> = None;
    let mut blocked: Option<String> = None;
    for r in recs {
        let kind = r["kind"].as_str().unwrap_or("");
        if kind == "ship_clear" {
            blocked = None;
            continue;
        }
        if kind == "ship_start" {
            active = Some(Active {
                ship: r["ship"].as_str().unwrap_or("").into(),
                candidate: r["candidate"].as_str().unwrap_or("").into(),
                plan_path: PathBuf::from(r["plan_path"].as_str().unwrap_or("")),
                plan_sha: r["plan_sha"].as_str().unwrap_or("").into(),
                undo: r["undo"].as_str().unwrap_or("").into(),
                phase: Phase::Shadow,
                pairs: 0,
                regressions: 0,
                pre_n: 0,
                pre_fail: 0,
                post_n: 0,
                post_fail: 0,
                cap_pre_n: 0,
                cap_pre_fail: 0,
                cap_post_n: 0,
                cap_post_fail: 0,
            });
            continue;
        }
        let Some(a) = active.as_mut() else { continue };
        if r["ship"].as_str() != Some(a.ship.as_str()) {
            continue;
        }
        let failed = r["ok"] != true;
        let cap = r["source"] == "capture";
        match kind {
            "shadow_pair" => {
                a.pairs += 1;
                a.regressions += u64::from(r["regression"] == true);
                a.pre_n += 1;
                a.pre_fail += u64::from(r["old_ok"] != true);
            }
            "ship_obs" if r["phase"] == "pre" => {
                a.pre_n += 1;
                a.pre_fail += u64::from(failed);
                if cap {
                    a.cap_pre_n += 1;
                    a.cap_pre_fail += u64::from(failed);
                }
            }
            "ship_obs" => {
                a.post_n += 1;
                a.post_fail += u64::from(failed);
                if cap {
                    a.cap_post_n += 1;
                    a.cap_post_fail += u64::from(failed);
                }
            }
            "ship_switch" => a.phase = Phase::Watch,
            "rollback" => {
                if r["undo_ok"] != true {
                    blocked = Some(a.ship.clone());
                }
                active = None;
            }
            k if END_KINDS.contains(&k) => active = None,
            _ => {}
        }
    }
    match (blocked, active) {
        (Some(b), _) => Slot::Blocked(b),
        (None, Some(a)) => Slot::Busy(a),
        (None, None) => Slot::Free,
    }
}

/// The last gate decision for a candidate.
pub fn last_decision<'a>(recs: &'a [Value], candidate: &str) -> Option<&'a Value> {
    recs.iter()
        .rev()
        .find(|r| r["kind"] == "gate_decision" && r["candidate"] == candidate)
}

/// Denylist rules whose changes only Tony applies.
pub fn tony_rule(rule: &str) -> bool {
    propose::TONY_RULES.contains(&rule) || rule == "permission_rules"
}

/// Words of a shell command that look like paths.
pub fn command_paths(cmd: &str) -> Vec<String> {
    cmd.split(|c: char| c.is_whitespace() || ";|&<>()".contains(c))
        .map(|w| w.trim_matches(|c| "'\"`".contains(c)))
        .filter(|w| w.starts_with('/') || w.starts_with('~'))
        .map(String::from)
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartMode {
    Shadow,
    /// Only Tony applies it (the denylist rule that says so).
    Tony(&'static str),
}

/// Every check before a ship starts.
pub fn check_start(
    plan: &Plan,
    cand: &Value,
    recs: &[Value],
    home: &Path,
    allow_dry_gate: bool,
) -> Result<StartMode, Refusal> {
    match slot(recs) {
        Slot::Blocked(s) => {
            return Err(refuse(
                "blocked_after_failed_undo",
                format!("the undo of {s} failed; run 'ship clear' after a check"),
            ))
        }
        Slot::Busy(a) => {
            return Err(refuse(
                "slot_taken",
                format!("{} is in shadow or watch", a.ship),
            ))
        }
        Slot::Free => {}
    }
    if cand["id"].as_str() != Some(plan.candidate.as_str()) {
        return Err(refuse(
            "plan_mismatch",
            format!("the plan is for {}, not this candidate", plan.candidate),
        ));
    }
    let d = last_decision(recs, &plan.candidate)
        .ok_or_else(|| refuse("not_promoted", "no gate decision for this candidate"))?;
    if d["verdict"] != "promote" {
        return Err(refuse(
            "not_promoted",
            format!("the last gate verdict is {}", d["verdict"]),
        ));
    }
    if d["dry"] != false && !allow_dry_gate {
        return Err(refuse(
            "dry_gate",
            "the promote came from a dry gate run (no real bench result)",
        ));
    }
    let mut tony: Option<&'static str> = None;
    if cand["target"]["kind"] == "claude_md" {
        tony = Some("claude_md");
    }
    let mut paths = plan.targets.clone();
    if let Some(p) = cand["target"]["path"].as_str() {
        paths.push(p.into());
    }
    paths.extend(command_paths(&plan.apply));
    paths.extend(command_paths(&plan.undo));
    for p in &paths {
        if let Err(d) = denylist::check(p, home, home) {
            if tony_rule(d.rule) {
                tony.get_or_insert(d.rule);
            } else {
                return Err(refuse("denied", format!("{}: {p}", d.rule)));
            }
        }
    }
    Ok(tony.map(StartMode::Tony).unwrap_or(StartMode::Shadow))
}

pub fn regression(old_ok: bool, new_ok: Option<bool>) -> bool {
    old_ok && new_ok == Some(false)
}

pub fn should_switch(pairs: u64, switch_after: u64, regressions: u64) -> bool {
    regressions == 0 && pairs == switch_after
}

// ---------------------------------------------------------------- running

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunOut {
    pub code: Option<i32>,
    pub stdout: String,
    pub timed_out: bool,
}

impl RunOut {
    pub fn ok(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }
}

pub trait Exec {
    fn run(
        &mut self,
        argv: &[String],
        input: &str,
        env: &[(&str, String)],
        timeout: Duration,
    ) -> RunOut;
}

/// Runs real processes, with the input on stdin and a time limit.
pub struct ProcExec;

impl Exec for ProcExec {
    fn run(
        &mut self,
        argv: &[String],
        input: &str,
        env: &[(&str, String)],
        timeout: Duration,
    ) -> RunOut {
        let Some((prog, args)) = argv.split_first() else {
            return RunOut::default();
        };
        let mut cmd = Command::new(prog);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let Ok(mut child) = cmd.spawn() else {
            return RunOut::default();
        };
        let mut stdin = child.stdin.take();
        let data = input.as_bytes().to_vec();
        let writer = std::thread::spawn(move || {
            if let Some(s) = stdin.as_mut() {
                let _ = s.write_all(&data);
            }
        });
        let mut stdout = child.stdout.take();
        let reader = std::thread::spawn(move || {
            let mut b = Vec::new();
            if let Some(s) = stdout.as_mut() {
                let _ = s.read_to_end(&mut b);
            }
            b
        });
        let start = Instant::now();
        let mut timed_out = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) if start.elapsed() >= timeout => {
                    let _ = child.kill();
                    timed_out = true;
                    break child.wait().ok();
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(2)),
                Err(_) => break None,
            }
        };
        // After a kill, a grandchild can still hold the pipes open: do not
        // wait for the reader then (its thread ends with the grandchild).
        let out = if timed_out {
            Vec::new()
        } else {
            let _ = writer.join();
            reader.join().unwrap_or_default()
        };
        RunOut {
            code: status.and_then(|s| s.code()),
            stdout: String::from_utf8_lossy(&out).into_owned(),
            timed_out,
        }
    }
}

pub struct Ctx<'a> {
    pub ledger: PathBuf,
    pub exec: &'a mut dyn Exec,
    pub murmel: String,
    pub project: String,
    /// Home folder for the path denylist.
    pub home: PathBuf,
}

fn now() -> String {
    util::iso(util::now_epoch())
}

fn append(ctx: &Ctx, recs: &[Value]) -> Result<(), String> {
    ledger::append(&ctx.ledger, recs)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn sh(cmd: &str) -> Vec<String> {
    vec!["sh".into(), "-c".into(), cmd.into()]
}

/// Queue a command for Tony (`murmel cmd add`). Returns the queue id.
pub fn queue_for_tony(murmel: &str, cmd: &str, why: &str) -> Option<String> {
    let o = Command::new(murmel)
        .args(["cmd", "add", cmd, "--why", why])
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Open a Murmel task for a rollback. Returns murmel's answer.
pub fn open_task(ctx: &Ctx, a: &Active, why: &str, undo_ok: bool) -> Option<String> {
    let title = if undo_ok {
        format!("harness-loop rolled back {}", a.candidate)
    } else {
        format!(
            "harness-loop rollback of {} FAILED: undo did not work",
            a.candidate
        )
    };
    let summary = format!(
        "The loop shipped {} ({}) and undid it by itself. Reason: {why}. The ledger has every pair, watch event and check of this ship.",
        a.candidate, a.ship
    );
    let o = Command::new(&ctx.murmel)
        .args([
            "add",
            "-p",
            &ctx.project,
            "-g",
            "Find why the shipped candidate made the live metric worse, and fix or drop it.",
            "-S",
            &redact::redact(&summary),
            &title,
        ])
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| redact::redact_trunc(String::from_utf8_lossy(&o.stdout).trim(), 200))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Started {
    Shadow(String),
    Tony(Option<String>),
}

/// Start the ship of the candidate in `cand_dir`. A refusal is logged.
pub fn start(ctx: &mut Ctx, cand_dir: &Path, allow_dry_gate: bool) -> Result<Started, Refusal> {
    let recs = ledger::read(&ctx.ledger).map_err(|e| refuse("ledger", e.to_string()))?;
    let folder = cand_dir
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let cand: Value = fs::read_to_string(cand_dir.join("candidate.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    let cid = cand["id"].as_str().unwrap_or(&folder).to_string();
    let plan_path = cand_dir.join(PLAN_FILE);
    let res = if cand.is_null() {
        Err(refuse(
            "no_candidate",
            "candidate.json is missing or broken",
        ))
    } else {
        match fs::read_to_string(&plan_path) {
            Err(_) => Err(refuse("no_plan", format!("{PLAN_FILE} is missing"))),
            Ok(text) => parse_plan(&text).and_then(|p| {
                check_start(&p, &cand, &recs, &ctx.home, allow_dry_gate).map(|m| (p, m, text))
            }),
        }
    };
    let at = now();
    match res {
        Err(r) => {
            append(
                ctx,
                &[json!({"kind": "ship_refused", "at": at, "candidate": cid,
                         "rule": r.rule, "detail": redact::redact(&r.detail)})],
            )
            .map_err(|e| refuse("ledger", e))?;
            Err(r)
        }
        Ok((p, StartMode::Tony(rule), _)) => {
            let why = format!(
                "harness-loop: {cid} changes {rule}; the loop never applies it. Undo: {}",
                p.undo
            );
            let q = queue_for_tony(&ctx.murmel, &p.apply, &why);
            append(
                ctx,
                &[
                    json!({"kind": "ship_tony", "at": at, "candidate": cid, "stage": "start",
                         "rule": rule, "command": redact::redact(&p.apply), "undo": p.undo,
                         "queued_id": q}),
                ],
            )
            .map_err(|e| refuse("ledger", e))?;
            Ok(Started::Tony(q))
        }
        Ok((p, StartMode::Shadow, text)) => {
            let ship = format!("{cid}@{}", util::compact(util::now_epoch()));
            append(
                ctx,
                &[json!({"kind": "ship_start", "at": at, "ship": ship, "candidate": cid,
                         "plan_path": plan_path.display().to_string(), "plan_sha": sha(&text),
                         "switch_after": p.switch_after, "undo": p.undo,
                         "dry_mode": p.dry_mode().as_str(),
                         "effects": p.effects.iter().map(|e| format!("{e:?}").to_lowercase()).collect::<Vec<_>>(),
                         "checkpoints": watch::CHECKPOINTS})],
            )
            .map_err(|e| refuse("ledger", e))?;
            Ok(Started::Shadow(ship))
        }
    }
}

/// What a feed or observe call did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Fed {
    /// The outputs that were used: old in shadow, live in watch.
    pub used: Vec<String>,
    pub events: u64,
    /// The end record kind, when the ship ended in this call.
    pub ended: Option<String>,
}

/// The active ship and its plan. A changed plan file ends the ship
/// (abort in shadow, rollback in watch) and gives None.
fn load_active(ctx: &mut Ctx, fed: &mut Fed) -> Result<Option<(Active, Plan)>, String> {
    let recs = ledger::read(&ctx.ledger).map_err(|e| e.to_string())?;
    let a = match slot(&recs) {
        Slot::Busy(a) => a,
        Slot::Free => return Err("no candidate is in shadow or watch".into()),
        Slot::Blocked(s) => return Err(format!("blocked: the undo of {s} failed")),
    };
    let text = fs::read_to_string(&a.plan_path).unwrap_or_default();
    if sha(&text) != a.plan_sha {
        let why = "the plan file changed after the start";
        if a.phase == Phase::Shadow {
            append(
                ctx,
                &[
                    json!({"kind": "shadow_abort", "at": now(), "ship": a.ship, "n": a.pairs, "why": why}),
                ],
            )?;
            fed.ended = Some("shadow_abort".into());
        } else {
            rollback(ctx, &a, why)?;
            fed.ended = Some("rollback".into());
        }
        return Ok(None);
    }
    let plan = parse_plan(&text).map_err(|r| r.to_string())?;
    Ok(Some((a, plan)))
}

fn dry_home(ctx: &Ctx) -> Result<PathBuf, String> {
    let d = ctx
        .ledger
        .parent()
        .unwrap_or(Path::new("."))
        .join("ship-dry-home");
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    Ok(d)
}

/// Feed real inputs, one per item. In shadow, old and new both run on
/// each input; in watch, the live (new) command runs. Stops when the ship
/// ends.
pub fn feed(ctx: &mut Ctx, inputs: &[String]) -> Result<Fed, String> {
    let mut fed = Fed::default();
    for input in inputs {
        let Some((a, plan)) = load_active(ctx, &mut fed)? else {
            break;
        };
        match a.phase {
            Phase::Shadow => shadow_step(ctx, &a, &plan, input, &mut fed)?,
            Phase::Watch => {
                let live = ctx.exec.run(
                    &plan.new,
                    input,
                    &[("HARNESS_LOOP_SHADOW", "live".into())],
                    Duration::from_secs(plan.timeout_s),
                );
                fed.used.push(live.stdout.clone());
                post_event(ctx, &a, &plan, live.ok(), "live", &json!({}), &mut fed)?;
            }
        }
        fed.events += 1;
        if fed.ended.is_some() {
            break;
        }
    }
    Ok(fed)
}

/// Outside observations of the live metric (true = ok). Before the switch
/// they join the pre-switch window, after it the watch window.
pub fn observe(ctx: &mut Ctx, oks: &[bool]) -> Result<Fed, String> {
    let mut fed = Fed::default();
    for &ok in oks {
        let Some((a, plan)) = load_active(ctx, &mut fed)? else {
            break;
        };
        match a.phase {
            Phase::Shadow => append(
                ctx,
                &[
                    json!({"kind": "ship_obs", "at": now(), "ship": a.ship, "phase": "pre", "ok": ok, "source": "observe"}),
                ],
            )?,
            Phase::Watch => post_event(ctx, &a, &plan, ok, "observe", &json!({}), &mut fed)?,
        }
        fed.events += 1;
        if fed.ended.is_some() {
            break;
        }
    }
    Ok(fed)
}

/// What `observe_capture` did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Captured {
    /// Runs that became pre-switch events and watch events.
    pub pre_runs: Vec<String>,
    pub post_runs: Vec<String>,
    pub pre_events: u64,
    pub fed: Fed,
    /// Why nothing was observed (free slot, no watch class).
    pub skipped: Option<String>,
}

/// Feed the nightly capture counts of the active ship's failure class
/// into its watch: one event per scanned session (a failure when the
/// session hit the class). Runs from `watch::PRE_DAYS` before the start
/// up to the switch fill the pre-switch window; runs after the switch are
/// watch events and go through the review points (a drop runs the undo).
/// Each run is used once.
pub fn observe_capture(ctx: &mut Ctx) -> Result<Captured, String> {
    let mut c = Captured::default();
    let recs = ledger::read(&ctx.ledger).map_err(|e| e.to_string())?;
    if let Slot::Free = slot(&recs) {
        c.skipped = Some("free: no candidate in shadow or watch".into());
        return Ok(c);
    }
    let Some((a, plan)) = load_active(ctx, &mut c.fed)? else {
        return Ok(c);
    };
    let Some(class) = plan.watch_class.clone() else {
        c.skipped = Some(format!("{}: the plan has no watch_class", a.ship));
        return Ok(c);
    };
    let at_of = |kind: &str| {
        recs.iter()
            .rev()
            .find(|r| r["kind"] == kind && r["ship"] == a.ship.as_str())
            .and_then(|r| r["at"].as_str())
            .and_then(util::parse_iso)
    };
    let start_at = at_of("ship_start").unwrap_or(0);
    let switch_at = at_of("ship_switch");
    let seen: std::collections::BTreeSet<String> = recs
        .iter()
        .filter(|r| {
            r["kind"] == "ship_obs" && r["ship"] == a.ship.as_str() && r["source"] == "capture"
        })
        .filter_map(|r| r["run"].as_str().map(String::from))
        .collect();
    let runs = watch::run_counts(&recs, &class);
    let (pre, post) = watch::split_runs(&runs, start_at, switch_at, &seen);
    let mut batch = Vec::new();
    for r in &pre {
        let extra = json!({"run": r.run, "class": class});
        for ok in watch::events_of(r) {
            batch.push(obs_record(&a, "pre", ok, "capture", &extra));
        }
        c.pre_runs.push(r.run.clone());
    }
    c.pre_events = batch.len() as u64;
    append(ctx, &batch)?;
    'runs: for r in &post {
        let extra = json!({"run": r.run, "class": class});
        c.post_runs.push(r.run.clone());
        for ok in watch::events_of(r) {
            let Some((a, plan)) = load_active(ctx, &mut c.fed)? else {
                break 'runs;
            };
            post_event(ctx, &a, &plan, ok, "capture", &extra, &mut c.fed)?;
            c.fed.events += 1;
            if c.fed.ended.is_some() {
                break 'runs;
            }
        }
    }
    Ok(c)
}

fn shadow_step(
    ctx: &mut Ctx,
    a: &Active,
    plan: &Plan,
    input: &str,
    fed: &mut Fed,
) -> Result<(), String> {
    let to = Duration::from_secs(plan.timeout_s);
    let old = ctx.exec.run(
        &plan.old,
        input,
        &[("HARNESS_LOOP_SHADOW", "old".into())],
        to,
    );
    fed.used.push(old.stdout.clone());
    let mode = plan.dry_mode();
    let new = match mode {
        DryMode::Real => Some(ctx.exec.run(
            &plan.new,
            input,
            &[("HARNESS_LOOP_SHADOW", "new".into())],
            to,
        )),
        DryMode::DryArgs => {
            let mut argv = plan.new.clone();
            argv.extend(plan.dry_args.clone().unwrap_or_default());
            let home = dry_home(ctx)?.display().to_string();
            Some(ctx.exec.run(
                &argv,
                input,
                &[
                    ("HARNESS_LOOP_SHADOW", "new".into()),
                    ("HARNESS_LOOP_DRY_RUN", "1".into()),
                    ("HOME", home),
                ],
                to,
            ))
        }
        DryMode::LogOnly => None,
    };
    let n = a.pairs + 1;
    let old_sha = sha(&old.stdout);
    let new_ok = new.as_ref().map(RunOut::ok);
    let new_sha = new.as_ref().map(|r| sha(&r.stdout));
    let same = new_sha.as_deref() == Some(old_sha.as_str());
    let reg = regression(old.ok(), new_ok);
    let would = (mode == DryMode::LogOnly).then(|| redact::redact(&plan.new.join(" ")));
    let head = new
        .as_ref()
        .filter(|_| !same)
        .map(|r| redact::redact_trunc(&r.stdout, 120));
    let mut recs = vec![json!({
        "kind": "shadow_pair", "at": now(), "ship": a.ship, "n": n,
        "input_sha": sha(input), "old_ok": old.ok(), "old_code": old.code, "old_sha": old_sha,
        "new_mode": mode.as_str(), "new_ok": new_ok, "new_code": new.as_ref().and_then(|r| r.code),
        "new_sha": new_sha, "new_head": head, "would_run": would,
        "same": same, "regression": reg,
    })];
    if reg {
        recs.push(
            json!({"kind": "shadow_abort", "at": now(), "ship": a.ship, "n": n,
                         "why": "regression: new failed where old passed"}),
        );
        fed.ended = Some("shadow_abort".into());
        return append(ctx, &recs);
    }
    if !should_switch(n, plan.switch_after, a.regressions) {
        return append(ctx, &recs);
    }
    if plan.side_effects() {
        let why = format!(
            "harness-loop: {} passed {n} shadow pairs; it sends, writes or deletes, so only Tony switches it. Undo: {}",
            a.candidate, a.undo
        );
        let q = queue_for_tony(&ctx.murmel, &plan.apply, &why);
        recs.push(
            json!({"kind": "ship_tony", "at": now(), "ship": a.ship, "candidate": a.candidate,
                         "stage": "switch", "rule": "side_effects",
                         "command": redact::redact(&plan.apply), "undo": a.undo, "queued_id": q}),
        );
        fed.ended = Some("ship_tony".into());
        return append(ctx, &recs);
    }
    append(ctx, &recs)?;
    let ap = ctx.exec.run(
        &sh(&plan.apply),
        "",
        &[],
        Duration::from_secs(APPLY_TIMEOUT_S),
    );
    if ap.ok() {
        append(
            ctx,
            &[
                json!({"kind": "ship_switch", "at": now(), "ship": a.ship, "pairs": n, "apply_code": ap.code}),
            ],
        )
    } else {
        fed.ended = Some("rollback".into());
        rollback(
            ctx,
            a,
            &format!("the apply command failed (code {:?})", ap.code),
        )
    }
}

fn obs_record(a: &Active, phase: &str, ok: bool, source: &str, extra: &Value) -> Value {
    let mut r = json!({"kind": "ship_obs", "at": now(), "ship": a.ship,
                       "phase": phase, "ok": ok, "source": source});
    if let (Some(m), Some(x)) = (r.as_object_mut(), extra.as_object()) {
        for (k, v) in x {
            m.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    r
}

fn post_event(
    ctx: &mut Ctx,
    a: &Active,
    plan: &Plan,
    ok: bool,
    source: &str,
    extra: &Value,
    fed: &mut Fed,
) -> Result<(), String> {
    let mut recs = vec![obs_record(a, "post", ok, source, extra)];
    // With a capture metric, only capture events count toward the watch.
    if plan.watch_class.is_some() && source != "capture" {
        return append(ctx, &recs);
    }
    let (pre_n, pre_fail, n, f) = a.window(plan);
    let post_n = n + 1;
    let post_fail = f + u64::from(!ok);
    if !watch::is_checkpoint(post_n) {
        return append(ctx, &recs);
    }
    let band = watch::band(pre_fail, pre_n, post_fail, post_n, plan.noise_floor);
    let drop = watch::is_drop(pre_fail, pre_n, post_fail, post_n, plan.noise_floor);
    recs.push(json!({"kind": "watch_check", "at": now(), "ship": a.ship, "count": post_n,
                     "pre_n": pre_n, "pre_fail": pre_fail, "post_n": post_n, "post_fail": post_fail,
                     "pre_rate": watch::rate(pre_fail, pre_n), "post_rate": watch::rate(post_fail, post_n),
                     "band": band, "drop": drop, "metric": plan.watch_class.as_deref().unwrap_or("exit_status")}));
    append(ctx, &recs)?;
    if drop {
        fed.ended = Some("rollback".into());
        let why = format!(
            "drop at count {post_n}: fail share {:.3} after the switch, {:.3} before, band {:.3}",
            watch::rate(post_fail, post_n),
            watch::rate(pre_fail, pre_n),
            band
        );
        return rollback(ctx, a, &why);
    }
    if post_n == watch::last() {
        fed.ended = Some("watch_done".into());
        return append(
            ctx,
            &[json!({"kind": "watch_done", "at": now(), "ship": a.ship, "count": post_n})],
        );
    }
    Ok(())
}

/// Run the undo that was logged at the start, log it, open a task.
pub fn rollback(ctx: &mut Ctx, a: &Active, why: &str) -> Result<(), String> {
    let u = ctx
        .exec
        .run(&sh(&a.undo), "", &[], Duration::from_secs(APPLY_TIMEOUT_S));
    let task = open_task(ctx, a, why, u.ok());
    append(
        ctx,
        &[
            json!({"kind": "rollback", "at": now(), "ship": a.ship, "candidate": a.candidate,
                 "why": redact::redact(why), "undo": a.undo, "undo_ok": u.ok(),
                 "undo_code": u.code, "task": task}),
        ],
    )
}

/// Free a slot that a failed undo blocked (after a person checked it).
pub fn clear(ctx: &mut Ctx, note: &str) -> Result<String, String> {
    let recs = ledger::read(&ctx.ledger).map_err(|e| e.to_string())?;
    match slot(&recs) {
        Slot::Blocked(s) => {
            append(
                ctx,
                &[
                    json!({"kind": "ship_clear", "at": now(), "ship": s, "note": redact::redact(note)}),
                ],
            )?;
            Ok(s)
        }
        _ => Err("nothing is blocked".into()),
    }
}

/// One line for `ship status`.
pub fn status_line(recs: &[Value]) -> String {
    match slot(recs) {
        Slot::Free => "free: no candidate in shadow or watch".into(),
        Slot::Blocked(s) => format!("blocked: the undo of {s} failed; check it, then 'ship clear'"),
        Slot::Busy(a) => match a.phase {
            Phase::Shadow => format!(
                "shadow {}: {} pairs, {} regressions, pre window {} events ({} failed)",
                a.ship, a.pairs, a.regressions, a.pre_n, a.pre_fail
            ),
            Phase::Watch => format!(
                "watch {}: {} live events ({} failed), pre window {} ({} failed), next check at {}",
                a.ship,
                a.post_n,
                a.post_fail,
                a.pre_n,
                a.pre_fail,
                watch::CHECKPOINTS
                    .iter()
                    .find(|c| **c > a.post_n)
                    .copied()
                    .unwrap_or(watch::last())
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    type Rule = Box<dyn FnMut(&[String], &str) -> RunOut>;
    /// argv, input, env of one call.
    type Call = (Vec<String>, String, Vec<(String, String)>);

    /// Records each call; the rule gives the output.
    struct Fake {
        calls: Vec<Call>,
        rule: Rule,
    }

    impl Exec for Fake {
        fn run(
            &mut self,
            argv: &[String],
            input: &str,
            env: &[(&str, String)],
            _t: Duration,
        ) -> RunOut {
            self.calls.push((
                argv.to_vec(),
                input.to_string(),
                env.iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect(),
            ));
            (self.rule)(argv, input)
        }
    }

    fn out(code: i32, s: &str) -> RunOut {
        RunOut {
            code: Some(code),
            stdout: s.into(),
            timed_out: false,
        }
    }

    /// old prints "old:<input>"; new prints "new:<input>" and fails on
    /// inputs with "rare"; sh -c commands pass unless they hold "fail".
    fn default_rule() -> Rule {
        Box::new(|argv, input| match argv[0].as_str() {
            "old" => out(0, &format!("old:{input}")),
            "new" if input.contains("rare") => out(1, "boom"),
            "new" => out(0, &format!("new:{input}")),
            "sh" if argv[2].contains("fail") => out(1, ""),
            _ => out(0, ""),
        })
    }

    fn fake() -> Fake {
        Fake {
            calls: Vec::new(),
            rule: default_rule(),
        }
    }

    struct Fx {
        _d: tempfile::TempDir,
        root: PathBuf,
    }

    impl Fx {
        fn ledger(&self) -> PathBuf {
            self.root.join("state/ledger.jsonl")
        }
        fn home(&self) -> PathBuf {
            self.root.join("home")
        }
        fn cand(&self) -> PathBuf {
            self.root.join("cands/cand-1")
        }
        fn murmel_log(&self) -> PathBuf {
            self.root.join("murmel.log")
        }
        fn ctx<'a>(&self, exec: &'a mut dyn Exec) -> Ctx<'a> {
            Ctx {
                ledger: self.ledger(),
                exec,
                murmel: self.root.join("murmel").display().to_string(),
                project: "test.proj".into(),
                home: self.home(),
            }
        }
        fn recs(&self) -> Vec<Value> {
            ledger::read(&self.ledger()).unwrap()
        }
        fn kind(&self, k: &str) -> Vec<Value> {
            self.recs().into_iter().filter(|r| r["kind"] == k).collect()
        }
        fn write_plan(&self, plan: &Value) {
            fs::write(self.cand().join(PLAN_FILE), plan.to_string()).unwrap();
        }
        fn decide(&self, cand: &str, verdict: &str, dry: bool) {
            ledger::append(
                &self.ledger(),
                &[json!({"kind": "gate_decision", "candidate": cand, "verdict": verdict, "dry": dry})],
            )
            .unwrap();
        }
    }

    fn plan_json(n: u64) -> Value {
        json!({"candidate": "cand-1", "old": ["old"], "new": ["new"],
               "apply": "apply-it", "undo": "undo-it", "switch_after": n,
               "effects": ["none"]})
    }

    fn setup(n: u64) -> Fx {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().to_path_buf();
        let fx = Fx { _d: d, root };
        fs::create_dir_all(fx.home()).unwrap();
        fs::create_dir_all(fx.cand()).unwrap();
        fs::write(
            fx.cand().join("candidate.json"),
            json!({"id": "cand-1", "target": {"kind": "skill", "path": "~/.claude/skills/loop-x/SKILL.md"}}).to_string(),
        )
        .unwrap();
        fx.write_plan(&plan_json(n));
        let stub = fx.root.join("murmel");
        fs::write(
            &stub,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done >> '{}'\necho '--' >> '{}'\necho stub-42\n",
                fx.murmel_log().display(),
                fx.murmel_log().display()
            ),
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        fx.decide("cand-1", "promote", false);
        fx
    }

    fn inputs(n: usize, tag: &str) -> Vec<String> {
        (0..n).map(|i| format!("{tag}-{i}")).collect()
    }

    fn start_ok(fx: &Fx, ex: &mut Fake) -> String {
        match start(&mut fx.ctx(ex), &fx.cand(), false).unwrap() {
            Started::Shadow(s) => s,
            other => panic!("{other:?}"),
        }
    }

    // ---------------------------------------------------------- plan

    #[test]
    fn a_good_plan_parses_with_defaults() {
        let p = parse_plan(&plan_json(5).to_string()).unwrap();
        assert_eq!(p.candidate, "cand-1");
        assert_eq!(p.old, vec!["old"]);
        assert_eq!(p.new, vec!["new"]);
        assert_eq!(p.apply, "apply-it");
        assert_eq!(p.undo, "undo-it");
        assert_eq!(p.switch_after, 5);
        assert_eq!(p.effects, vec![Effect::None]);
        assert_eq!(p.dry_args, None);
        assert!(p.targets.is_empty());
        assert_eq!(p.timeout_s, DEFAULT_TIMEOUT_S);
        assert_eq!(p.noise_floor, watch::DEFAULT_NOISE_FLOOR);
        let mut v = plan_json(5);
        v["timeout_s"] = json!(0);
        v["noise_floor"] = json!(0.1);
        v["targets"] = json!(["~/x"]);
        v["dry_args"] = json!(["--dry-run"]);
        let p = parse_plan(&v.to_string()).unwrap();
        assert_eq!(p.timeout_s, 1);
        assert_eq!(p.noise_floor, 0.1);
        assert_eq!(p.targets, vec!["~/x"]);
        assert_eq!(p.dry_args, Some(vec!["--dry-run".to_string()]));
    }

    fn rule_of(f: impl FnOnce(&mut Value)) -> &'static str {
        let mut v = plan_json(5);
        f(&mut v);
        parse_plan(&v.to_string()).unwrap_err().rule
    }

    #[test]
    fn plan_refusals_one_per_rule() {
        assert_eq!(parse_plan("not json").unwrap_err().rule, "bad_plan");
        assert_eq!(
            rule_of(|v| v
                .as_object_mut()
                .unwrap()
                .remove("undo")
                .map(|_| ())
                .unwrap()),
            "no_undo"
        );
        assert_eq!(rule_of(|v| v["undo"] = json!("   ")), "no_undo");
        assert_eq!(rule_of(|v| v["undo"] = json!(7)), "no_undo");
        assert_eq!(
            rule_of(|v| v["undo"] =
                json!("curl -H 'Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123456789'")),
            "undo_has_secret"
        );
        assert_eq!(rule_of(|v| v["apply"] = json!("")), "no_apply");
        assert_eq!(rule_of(|v| v["candidate"] = json!("")), "bad_plan");
        assert_eq!(rule_of(|v| v["switch_after"] = json!(0)), "no_switch_count");
        assert_eq!(
            rule_of(|v| v["switch_after"] = json!("10")),
            "no_switch_count"
        );
        assert_eq!(
            rule_of(|v| v["switch_after"] = json!(-3)),
            "no_switch_count"
        );
        assert_eq!(rule_of(|v| v["old"] = json!([])), "bad_plan");
        assert_eq!(rule_of(|v| v["old"] = json!([""])), "bad_plan");
        assert_eq!(rule_of(|v| v["new"] = json!("new")), "bad_plan");
        assert_eq!(rule_of(|v| v["effects"] = json!([])), "no_effects");
        assert_eq!(rule_of(|v| v["effects"] = Value::Null), "no_effects");
        assert_eq!(
            rule_of(|v| v["effects"] = json!(["none", "posts"])),
            "bad_effect"
        );
        assert_eq!(rule_of(|v| v["dry_args"] = json!("--dry")), "bad_plan");
        assert_eq!(rule_of(|v| v["targets"] = json!([1])), "bad_plan");
        assert_eq!(rule_of(|v| v["noise_floor"] = json!(1.0)), "bad_plan");
        assert_eq!(rule_of(|v| v["noise_floor"] = json!(-0.1)), "bad_plan");
    }

    #[test]
    fn effects_and_dry_modes() {
        for (s, e, side) in [
            ("none", Effect::None, false),
            ("reads", Effect::Reads, false),
            ("sends", Effect::Sends, true),
            ("writes", Effect::Writes, true),
            ("deletes", Effect::Deletes, true),
        ] {
            assert_eq!(Effect::parse(s), Some(e));
            assert_eq!(e.side_effect(), side, "{s}");
        }
        assert_eq!(Effect::parse("posts"), None);
        let mut p = parse_plan(&plan_json(5).to_string()).unwrap();
        assert_eq!(p.dry_mode(), DryMode::Real);
        p.dry_args = Some(vec!["--dry".into()]);
        assert_eq!(p.dry_mode(), DryMode::Real);
        p.effects = vec![Effect::Reads, Effect::Writes];
        assert!(p.side_effects());
        assert_eq!(p.dry_mode(), DryMode::DryArgs);
        p.dry_args = None;
        assert_eq!(p.dry_mode(), DryMode::LogOnly);
        assert_eq!(DryMode::Real.as_str(), "real");
        assert_eq!(DryMode::DryArgs.as_str(), "dry_args");
        assert_eq!(DryMode::LogOnly.as_str(), "log_only");
    }

    #[test]
    fn small_rules() {
        assert!(regression(true, Some(false)));
        assert!(!regression(true, Some(true)));
        assert!(!regression(false, Some(false)));
        assert!(!regression(true, None));
        assert!(should_switch(5, 5, 0));
        assert!(!should_switch(4, 5, 0));
        assert!(!should_switch(6, 5, 0));
        assert!(!should_switch(5, 5, 1));
        assert_eq!(
            command_paths("cp '/a/b' ~/.claude/settings.json; rm x && cat \"~/y\"|tee /z"),
            vec!["/a/b", "~/.claude/settings.json", "~/y", "/z"]
        );
        assert!(command_paths("echo hi").is_empty());
        assert!(tony_rule("claude_md"));
        assert!(tony_rule("claude_settings"));
        assert!(tony_rule("permission_rules"));
        assert!(!tony_rule("bench"));
        assert_eq!(sha("a").len(), 64);
        assert_ne!(sha("a"), sha("b"));
        assert_eq!(refuse("x", "y").to_string(), "x: y");
    }

    // ---------------------------------------------------------- slot

    #[test]
    fn slot_follows_the_ledger() {
        let s = |k: &str, extra: Value| {
            let mut v = json!({"kind": k, "ship": "s1"});
            for (a, b) in extra.as_object().unwrap() {
                v[a] = b.clone();
            }
            v
        };
        assert_eq!(slot(&[]), Slot::Free);
        let mut recs = vec![
            s(
                "ship_start",
                json!({"candidate": "c", "plan_path": "/p", "plan_sha": "h", "undo": "u"}),
            ),
            s("shadow_pair", json!({"old_ok": true, "regression": false})),
            s("shadow_pair", json!({"old_ok": false, "regression": false})),
            s("ship_obs", json!({"phase": "pre", "ok": false})),
            s("ship_obs", json!({"phase": "pre", "ok": true})),
            json!({"kind": "shadow_pair", "ship": "other", "old_ok": false}),
        ];
        let Slot::Busy(a) = slot(&recs) else { panic!() };
        assert_eq!(
            (a.ship.as_str(), a.candidate.as_str(), a.undo.as_str()),
            ("s1", "c", "u")
        );
        assert_eq!(a.plan_path, PathBuf::from("/p"));
        assert_eq!(a.plan_sha, "h");
        assert_eq!(a.phase, Phase::Shadow);
        assert_eq!((a.pairs, a.regressions, a.pre_n, a.pre_fail), (2, 0, 4, 2));
        recs.push(s(
            "shadow_pair",
            json!({"old_ok": true, "regression": true}),
        ));
        recs.push(s("ship_switch", json!({})));
        recs.push(s("ship_obs", json!({"phase": "post", "ok": true})));
        recs.push(s("ship_obs", json!({"phase": "post", "ok": false})));
        recs.push(s("ship_obs", json!({"phase": "post"})));
        let Slot::Busy(a) = slot(&recs) else { panic!() };
        assert_eq!(a.phase, Phase::Watch);
        assert_eq!(
            (a.pairs, a.regressions, a.post_n, a.post_fail),
            (3, 1, 3, 2)
        );
        for end in END_KINDS {
            let mut r = recs.clone();
            r.push(s(end, json!({"undo_ok": true})));
            assert_eq!(slot(&r), Slot::Free, "{end}");
        }
        let mut r = recs.clone();
        r.push(s("rollback", json!({"undo_ok": false})));
        assert_eq!(slot(&r), Slot::Blocked("s1".into()));
        r.push(json!({"kind": "ship_clear"}));
        assert_eq!(slot(&r), Slot::Free);
        // an end record of another ship does not end this one
        let mut r = recs.clone();
        r.push(json!({"kind": "watch_done", "ship": "other"}));
        assert!(matches!(slot(&r), Slot::Busy(_)));
    }

    #[test]
    fn last_decision_takes_the_newest_for_the_candidate() {
        let recs = vec![
            json!({"kind": "gate_decision", "candidate": "a", "verdict": "promote"}),
            json!({"kind": "gate_decision", "candidate": "b", "verdict": "promote"}),
            json!({"kind": "gate_decision", "candidate": "a", "verdict": "reject_no_gain"}),
            json!({"kind": "proposal", "candidate": "a", "verdict": "promote"}),
        ];
        assert_eq!(
            last_decision(&recs, "a").unwrap()["verdict"],
            "reject_no_gain"
        );
        assert_eq!(last_decision(&recs, "b").unwrap()["verdict"], "promote");
        assert!(last_decision(&recs, "c").is_none());
    }

    // ---------------------------------------------------------- start

    fn check(fx: &Fx, plan: &Value, cand: &Value, allow: bool) -> Result<StartMode, Refusal> {
        let p = parse_plan(&plan.to_string()).unwrap();
        check_start(&p, cand, &fx.recs(), &fx.home(), allow)
    }

    fn cand_v() -> Value {
        json!({"id": "cand-1", "target": {"kind": "skill", "path": "~/.claude/skills/loop-x/SKILL.md"}})
    }

    #[test]
    fn start_refusals_and_the_tony_path() {
        let fx = setup(3);
        assert_eq!(
            check(&fx, &plan_json(3), &cand_v(), false),
            Ok(StartMode::Shadow)
        );
        let mut other = cand_v();
        other["id"] = json!("cand-2");
        assert_eq!(
            check(&fx, &plan_json(3), &other, false).unwrap_err().rule,
            "plan_mismatch"
        );
        let mut p2 = plan_json(3);
        p2["candidate"] = json!("cand-2");
        assert_eq!(
            check(&fx, &p2, &other, false).unwrap_err().rule,
            "not_promoted"
        );
        // denied path: the bench and the loop's ledger
        let mut p = plan_json(3);
        p["targets"] = json!(["~/.local/share/harness-loop/bench/dev.jsonl"]);
        let r = check(&fx, &p, &cand_v(), false).unwrap_err();
        assert_eq!(r.rule, "denied");
        assert!(r.detail.starts_with("bench:"), "{}", r.detail);
        let mut p = plan_json(3);
        p["undo"] = json!("rm ~/.local/state/harness-loop/ledger.jsonl");
        assert_eq!(check(&fx, &p, &cand_v(), false).unwrap_err().rule, "denied");
        // CLAUDE.md, settings and permission rules go to Tony
        let mut c = cand_v();
        c["target"]["kind"] = json!("claude_md");
        assert_eq!(
            check(&fx, &plan_json(3), &c, false),
            Ok(StartMode::Tony("claude_md"))
        );
        let mut c = cand_v();
        c["target"]["path"] = json!("~/.claude/CLAUDE.md");
        assert_eq!(
            check(&fx, &plan_json(3), &c, false),
            Ok(StartMode::Tony("claude_md"))
        );
        let mut p = plan_json(3);
        p["apply"] = json!("cp new.json ~/.claude/settings.json");
        assert_eq!(
            check(&fx, &p, &cand_v(), false),
            Ok(StartMode::Tony("claude_settings"))
        );
        let mut p = plan_json(3);
        p["targets"] = json!(["~/.claude/settings.json"]);
        assert_eq!(
            check(&fx, &p, &cand_v(), false),
            Ok(StartMode::Tony("claude_settings"))
        );
        // a later reject wins over an old promote
        fx.decide("cand-1", "reject_guard", false);
        let r = check(&fx, &plan_json(3), &cand_v(), false).unwrap_err();
        assert_eq!(r.rule, "not_promoted");
        assert!(r.detail.contains("reject_guard"));
        // a dry promote needs --allow-dry-gate
        fx.decide("cand-1", "promote", true);
        assert_eq!(
            check(&fx, &plan_json(3), &cand_v(), false)
                .unwrap_err()
                .rule,
            "dry_gate"
        );
        assert_eq!(
            check(&fx, &plan_json(3), &cand_v(), true),
            Ok(StartMode::Shadow)
        );
        ledger::append(
            &fx.ledger(),
            &[json!({"kind": "gate_decision", "candidate": "cand-1", "verdict": "promote"})],
        )
        .unwrap();
        assert_eq!(
            check(&fx, &plan_json(3), &cand_v(), false)
                .unwrap_err()
                .rule,
            "dry_gate"
        );
    }

    #[test]
    fn no_undo_means_no_start_and_the_refusal_is_logged() {
        let fx = setup(3);
        let mut p = plan_json(3);
        p.as_object_mut().unwrap().remove("undo");
        fx.write_plan(&p);
        let mut ex = fake();
        let r = start(&mut fx.ctx(&mut ex), &fx.cand(), false).unwrap_err();
        assert_eq!(r.rule, "no_undo");
        let refused = fx.kind("ship_refused");
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0]["rule"], "no_undo");
        assert_eq!(refused[0]["candidate"], "cand-1");
        assert!(fx.kind("ship_start").is_empty());
        assert!(ex.calls.is_empty(), "nothing ran");
        assert_eq!(slot(&fx.recs()), Slot::Free);
        // no plan file, no candidate file
        fs::remove_file(fx.cand().join(PLAN_FILE)).unwrap();
        assert_eq!(
            start(&mut fx.ctx(&mut ex), &fx.cand(), false)
                .unwrap_err()
                .rule,
            "no_plan"
        );
        let empty = fx.root.join("cands/empty");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(
            start(&mut fx.ctx(&mut ex), &empty, false).unwrap_err().rule,
            "no_candidate"
        );
        assert_eq!(fx.kind("ship_refused")[2]["candidate"], "empty");
    }

    #[test]
    fn claude_md_is_never_applied_it_is_queued_for_tony() {
        let fx = setup(3);
        let mut p = plan_json(3);
        p["targets"] = json!(["~/.claude/CLAUDE.md"]);
        fx.write_plan(&p);
        let mut ex = fake();
        let s = start(&mut fx.ctx(&mut ex), &fx.cand(), false).unwrap();
        assert_eq!(s, Started::Tony(Some("stub-42".into())));
        assert!(ex.calls.is_empty(), "nothing ran: {:?}", ex.calls);
        let t = fx.kind("ship_tony");
        assert_eq!(t.len(), 1);
        assert_eq!(t[0]["stage"], "start");
        assert_eq!(t[0]["rule"], "claude_md");
        assert_eq!(t[0]["command"], "apply-it");
        assert_eq!(t[0]["queued_id"], "stub-42");
        let log = fs::read_to_string(fx.murmel_log()).unwrap();
        assert!(log.starts_with("cmd\nadd\napply-it\n--why\n"), "{log}");
        assert!(log.contains("Undo: undo-it"), "{log}");
        assert!(fx.kind("ship_start").is_empty());
        assert_eq!(slot(&fx.recs()), Slot::Free);
    }

    // ---------------------------------------------------------- shadow

    #[test]
    fn shadow_feeds_same_inputs_uses_only_old_and_logs_each_pair() {
        let fx = setup(4);
        let mut ex = fake();
        let ship = start_ok(&fx, &mut ex);
        assert!(ship.starts_with("cand-1@"));
        let st = &fx.kind("ship_start")[0];
        assert_eq!(st["switch_after"], 4);
        assert_eq!(st["undo"], "undo-it");
        assert_eq!(st["dry_mode"], "real");
        let at = util::parse_iso(st["at"].as_str().unwrap()).expect("an ISO time");
        assert!((at - util::now_epoch()).abs() < 600);
        assert_eq!(st["effects"], json!(["none"]));
        assert_eq!(
            st["plan_sha"],
            sha(&fs::read_to_string(fx.cand().join(PLAN_FILE)).unwrap())
        );
        let ins = inputs(3, "in");
        let f = feed(&mut fx.ctx(&mut ex), &ins).unwrap();
        assert_eq!(f.events, 3);
        assert_eq!(f.ended, None);
        assert_eq!(f.used, vec!["old:in-0", "old:in-1", "old:in-2"]);
        assert_eq!(ex.calls.len(), 6);
        for (i, pair) in ex.calls.chunks(2).enumerate() {
            assert_eq!(pair[0].0, vec!["old"]);
            assert_eq!(pair[1].0, vec!["new"]);
            assert_eq!(pair[0].1, ins[i]);
            assert_eq!(pair[1].1, ins[i], "same input");
            assert_eq!(
                pair[0].2,
                vec![("HARNESS_LOOP_SHADOW".to_string(), "old".to_string())]
            );
            assert_eq!(
                pair[1].2,
                vec![("HARNESS_LOOP_SHADOW".to_string(), "new".to_string())]
            );
        }
        let pairs = fx.kind("shadow_pair");
        assert_eq!(pairs.len(), 3);
        for (i, p) in pairs.iter().enumerate() {
            assert_eq!(p["ship"], ship.as_str());
            assert_eq!(p["n"], i as u64 + 1);
            assert_eq!(p["input_sha"], sha(&ins[i]));
            assert_eq!(p["old_sha"], sha(&format!("old:{}", ins[i])));
            assert_eq!(p["new_sha"], sha(&format!("new:{}", ins[i])));
            assert_eq!(p["old_ok"], true);
            assert_eq!(p["new_ok"], true);
            assert_eq!(p["same"], false);
            assert_eq!(p["regression"], false);
            assert_eq!(p["new_mode"], "real");
            assert_eq!(p["new_head"], format!("new:{}", ins[i]));
            assert_eq!(p["would_run"], Value::Null);
        }
        assert!(
            fx.kind("ship_switch").is_empty(),
            "no switch before the count"
        );
    }

    #[test]
    fn switch_comes_at_the_fixed_count_and_runs_apply() {
        let fx = setup(4);
        let mut ex = fake();
        let ship = start_ok(&fx, &mut ex);
        feed(&mut fx.ctx(&mut ex), &inputs(3, "a")).unwrap();
        assert!(fx.kind("ship_switch").is_empty());
        assert!(!ex.calls.iter().any(|c| c.0[0] == "sh"), "no apply yet");
        let f = feed(&mut fx.ctx(&mut ex), &inputs(1, "b")).unwrap();
        assert_eq!(f.ended, None);
        let sw = fx.kind("ship_switch");
        assert_eq!(sw.len(), 1);
        assert_eq!(sw[0]["pairs"], 4);
        assert_eq!(sw[0]["ship"], ship.as_str());
        assert_eq!(ex.calls.last().unwrap().0, sh("apply-it"));
        let Slot::Busy(a) = slot(&fx.recs()) else {
            panic!()
        };
        assert_eq!(a.phase, Phase::Watch);
        // in watch only the live (new) command runs and its output is used
        let n = ex.calls.len();
        let f = feed(&mut fx.ctx(&mut ex), &inputs(2, "w")).unwrap();
        assert_eq!(f.used, vec!["new:w-0", "new:w-1"]);
        assert_eq!(ex.calls.len(), n + 2);
        assert_eq!(ex.calls[n].0, vec!["new"]);
        assert_eq!(
            ex.calls[n].2,
            vec![("HARNESS_LOOP_SHADOW".to_string(), "live".to_string())]
        );
        let obs = fx.kind("ship_obs");
        assert_eq!(obs.len(), 2);
        assert!(obs
            .iter()
            .all(|o| o["phase"] == "post" && o["source"] == "live" && o["ok"] == true));
    }

    #[test]
    fn same_output_is_marked_same_and_has_no_head() {
        let fx = setup(9);
        let mut ex = Fake {
            calls: Vec::new(),
            rule: Box::new(|argv, input| match argv[0].as_str() {
                "old" | "new" => out(0, input),
                _ => out(0, ""),
            }),
        };
        start_ok(&fx, &mut ex);
        feed(&mut fx.ctx(&mut ex), &inputs(1, "x")).unwrap();
        let p = &fx.kind("shadow_pair")[0];
        assert_eq!(p["same"], true);
        assert_eq!(p["new_head"], Value::Null);
    }

    #[test]
    fn a_regression_stops_the_shadow_and_nothing_switches() {
        let fx = setup(3);
        let mut ex = fake();
        start_ok(&fx, &mut ex);
        let ins = vec!["a".to_string(), "rare-b".to_string(), "c".to_string()];
        let f = feed(&mut fx.ctx(&mut ex), &ins).unwrap();
        assert_eq!(f.ended.as_deref(), Some("shadow_abort"));
        assert_eq!(f.events, 2, "stops after the regression");
        assert_eq!(f.used, vec!["old:a", "old:rare-b"]);
        let ab = fx.kind("shadow_abort");
        assert_eq!(ab.len(), 1);
        assert_eq!(ab[0]["n"], 2);
        assert_eq!(fx.kind("shadow_pair")[1]["regression"], true);
        assert!(fx.kind("ship_switch").is_empty());
        assert!(!ex.calls.iter().any(|c| c.0[0] == "sh"), "apply never ran");
        assert_eq!(slot(&fx.recs()), Slot::Free);
        assert!(feed(&mut fx.ctx(&mut ex), &ins).is_err(), "nothing to feed");
    }

    #[test]
    fn old_failure_is_no_regression_and_counts_in_the_pre_window() {
        let fx = setup(9);
        let mut ex = Fake {
            calls: Vec::new(),
            rule: Box::new(|argv, _| match argv[0].as_str() {
                "old" => out(2, ""),
                "new" => out(1, ""),
                _ => out(0, ""),
            }),
        };
        start_ok(&fx, &mut ex);
        let f = feed(&mut fx.ctx(&mut ex), &inputs(2, "x")).unwrap();
        assert_eq!(f.ended, None);
        let Slot::Busy(a) = slot(&fx.recs()) else {
            panic!()
        };
        assert_eq!((a.pairs, a.pre_n, a.pre_fail, a.regressions), (2, 2, 2, 0));
        assert_eq!(fx.kind("shadow_pair")[0]["old_code"], 2);
        assert_eq!(fx.kind("shadow_pair")[0]["new_code"], 1);
    }

    #[test]
    fn only_one_candidate_in_shadow_or_watch() {
        let fx = setup(2);
        let other = fx.root.join("cands/cand-2");
        fs::create_dir_all(&other).unwrap();
        fs::write(
            other.join("candidate.json"),
            json!({"id": "cand-2"}).to_string(),
        )
        .unwrap();
        let mut p2 = plan_json(2);
        p2["candidate"] = json!("cand-2");
        fs::write(other.join(PLAN_FILE), p2.to_string()).unwrap();
        fx.decide("cand-2", "promote", false);
        let mut ex = fake();
        start_ok(&fx, &mut ex);
        // in shadow
        assert_eq!(
            start(&mut fx.ctx(&mut ex), &other, false).unwrap_err().rule,
            "slot_taken"
        );
        assert_eq!(
            start(&mut fx.ctx(&mut ex), &fx.cand(), false)
                .unwrap_err()
                .rule,
            "slot_taken"
        );
        feed(&mut fx.ctx(&mut ex), &inputs(2, "a")).unwrap();
        // in watch
        assert!(matches!(
            slot(&fx.recs()),
            Slot::Busy(Active {
                phase: Phase::Watch,
                ..
            })
        ));
        assert_eq!(
            start(&mut fx.ctx(&mut ex), &other, false).unwrap_err().rule,
            "slot_taken"
        );
        assert_eq!(fx.kind("ship_refused").len(), 3);
        // after the watch ends, the slot is free
        let f = observe(&mut fx.ctx(&mut ex), &vec![true; 1000]).unwrap();
        assert_eq!(f.ended.as_deref(), Some("watch_done"));
        assert!(matches!(
            start(&mut fx.ctx(&mut ex), &other, false),
            Ok(Started::Shadow(_))
        ));
    }

    // ---------------------------------------------------------- side effects

    #[test]
    fn a_sending_candidate_with_no_dry_args_is_only_logged() {
        for eff in ["sends", "writes", "deletes"] {
            let fx = setup(2);
            let mut p = plan_json(2);
            p["effects"] = json!(["reads", eff]);
            fx.write_plan(&p);
            let mut ex = fake();
            start_ok(&fx, &mut ex);
            assert_eq!(fx.kind("ship_start")[0]["dry_mode"], "log_only");
            let f = feed(&mut fx.ctx(&mut ex), &inputs(2, "a")).unwrap();
            assert!(
                ex.calls.iter().all(|c| c.0 == vec!["old"]),
                "{eff}: new never ran: {:?}",
                ex.calls
            );
            assert_eq!(ex.calls.len(), 2);
            let pairs = fx.kind("shadow_pair");
            assert_eq!(pairs.len(), 2);
            for pr in &pairs {
                assert_eq!(pr["new_mode"], "log_only");
                assert_eq!(pr["would_run"], "new");
                assert_eq!(pr["new_ok"], Value::Null);
                assert_eq!(pr["new_sha"], Value::Null);
                assert_eq!(pr["regression"], false);
            }
            // the switch is a command for Tony; apply never runs
            assert_eq!(f.ended.as_deref(), Some("ship_tony"));
            let t = fx.kind("ship_tony");
            assert_eq!(t[0]["stage"], "switch");
            assert_eq!(t[0]["rule"], "side_effects");
            assert_eq!(t[0]["queued_id"], "stub-42");
            assert!(fx.kind("ship_switch").is_empty());
            assert_eq!(slot(&fx.recs()), Slot::Free);
        }
    }

    #[test]
    fn a_writing_candidate_with_dry_args_runs_dry_in_a_scratch_home() {
        let fx = setup(5);
        let mut p = plan_json(5);
        p["effects"] = json!(["writes"]);
        p["dry_args"] = json!(["--dry-run", "--log"]);
        fx.write_plan(&p);
        let mut ex = fake();
        start_ok(&fx, &mut ex);
        fs::create_dir_all(fx.root.join("state/ship-dry-home")).unwrap();
        fs::write(fx.root.join("state/ship-dry-home/left"), "x").unwrap();
        feed(&mut fx.ctx(&mut ex), &inputs(1, "a")).unwrap();
        let newc = &ex.calls[1];
        assert_eq!(newc.0, vec!["new", "--dry-run", "--log"]);
        let home = fx.root.join("state/ship-dry-home").display().to_string();
        assert_eq!(
            newc.2,
            vec![
                ("HARNESS_LOOP_SHADOW".to_string(), "new".to_string()),
                ("HARNESS_LOOP_DRY_RUN".to_string(), "1".to_string()),
                ("HOME".to_string(), home),
            ]
        );
        assert!(
            !fx.root.join("state/ship-dry-home/left").exists(),
            "fresh scratch home"
        );
        assert_eq!(fx.kind("shadow_pair")[0]["new_mode"], "dry_args");
        assert_eq!(fx.kind("shadow_pair")[0]["new_ok"], true);
    }

    // ---------------------------------------------------------- watch

    /// Start, then switch after `n` pairs with no failures.
    fn switched(n: u64) -> (Fx, Fake) {
        let fx = setup(n);
        let mut ex = fake();
        start_ok(&fx, &mut ex);
        feed(&mut fx.ctx(&mut ex), &inputs(n as usize, "s")).unwrap();
        assert_eq!(fx.kind("ship_switch").len(), 1);
        (fx, ex)
    }

    #[test]
    fn a_drop_at_count_100_runs_the_undo_logs_it_and_opens_a_task() {
        let (fx, mut ex) = switched(50);
        // 20 of 100 live inputs are a new rare kind that new fails on
        let ins: Vec<String> = (0..100)
            .map(|i| {
                if i % 5 == 0 {
                    format!("rare-{i}")
                } else {
                    format!("w-{i}")
                }
            })
            .collect();
        let f = feed(&mut fx.ctx(&mut ex), &ins[..99]).unwrap();
        assert_eq!(f.ended, None);
        assert!(fx.kind("watch_check").is_empty(), "no check before 100");
        let f = feed(&mut fx.ctx(&mut ex), &ins[99..]).unwrap();
        assert_eq!(f.ended.as_deref(), Some("rollback"));
        let c = &fx.kind("watch_check")[0];
        assert_eq!(c["count"], 100);
        assert_eq!(c["post_fail"], 20);
        assert_eq!(c["pre_n"], 50);
        assert_eq!(c["pre_fail"], 0);
        assert_eq!(c["drop"], true);
        assert_eq!(ex.calls.last().unwrap().0, sh("undo-it"));
        let rb = &fx.kind("rollback")[0];
        assert_eq!(rb["undo_ok"], true);
        assert_eq!(rb["undo"], "undo-it");
        assert_eq!(rb["task"], "stub-42");
        assert!(rb["why"].as_str().unwrap().starts_with("drop at count 100"));
        let log = fs::read_to_string(fx.murmel_log()).unwrap();
        assert!(log.starts_with("add\n-p\ntest.proj\n-g\n"), "{log}");
        assert!(log.contains("harness-loop rolled back cand-1"), "{log}");
        assert_eq!(slot(&fx.recs()), Slot::Free);
    }

    #[test]
    fn no_drop_checks_at_100_300_1000_then_the_watch_ends() {
        let (fx, mut ex) = switched(20);
        let f = observe(&mut fx.ctx(&mut ex), &vec![true; 1200]).unwrap();
        assert_eq!(f.events, 1000);
        assert_eq!(f.ended.as_deref(), Some("watch_done"));
        let counts: Vec<u64> = fx
            .kind("watch_check")
            .iter()
            .map(|c| c["count"].as_u64().unwrap())
            .collect();
        assert_eq!(counts, vec![100, 300, 1000]);
        assert!(fx.kind("watch_check").iter().all(|c| c["drop"] == false));
        assert_eq!(fx.kind("watch_done")[0]["count"], 1000);
        assert!(fx.kind("rollback").is_empty());
        assert!(!fs::read_to_string(fx.murmel_log())
            .unwrap_or_default()
            .contains("add"));
    }

    #[test]
    fn a_drop_at_300_is_found_when_100_was_fine() {
        let (fx, mut ex) = switched(100);
        observe(&mut fx.ctx(&mut ex), &[true; 100]).unwrap();
        assert_eq!(fx.kind("watch_check")[0]["drop"], false);
        let f = observe(&mut fx.ctx(&mut ex), &[false; 200]).unwrap();
        assert_eq!(f.ended.as_deref(), Some("rollback"));
        assert_eq!(fx.kind("watch_check")[1]["count"], 300);
    }

    #[test]
    fn pre_observations_join_the_pre_window() {
        let fx = setup(10);
        let mut ex = fake();
        start_ok(&fx, &mut ex);
        observe(&mut fx.ctx(&mut ex), &[true, false, false]).unwrap();
        let obs = fx.kind("ship_obs");
        assert!(obs
            .iter()
            .all(|o| o["phase"] == "pre" && o["source"] == "observe"));
        let Slot::Busy(a) = slot(&fx.recs()) else {
            panic!()
        };
        assert_eq!((a.pre_n, a.pre_fail, a.post_n), (3, 2, 0));
        assert!(status_line(&fx.recs()).starts_with("shadow cand-1@"));
    }

    #[test]
    fn a_failed_undo_blocks_new_ships_until_clear() {
        let fx = setup(1);
        let mut p = plan_json(1);
        p["undo"] = json!("undo-fail");
        fx.write_plan(&p);
        let mut ex = fake();
        start_ok(&fx, &mut ex);
        feed(&mut fx.ctx(&mut ex), &inputs(1, "s")).unwrap();
        let f = observe(&mut fx.ctx(&mut ex), &[false; 100]).unwrap();
        assert_eq!(f.ended.as_deref(), Some("rollback"));
        assert_eq!(fx.kind("rollback")[0]["undo_ok"], false);
        assert!(fs::read_to_string(fx.murmel_log())
            .unwrap()
            .contains("FAILED"));
        assert!(matches!(slot(&fx.recs()), Slot::Blocked(_)));
        assert!(status_line(&fx.recs()).starts_with("blocked"));
        assert_eq!(
            start(&mut fx.ctx(&mut ex), &fx.cand(), false)
                .unwrap_err()
                .rule,
            "blocked_after_failed_undo"
        );
        assert!(feed(&mut fx.ctx(&mut ex), &inputs(1, "x"))
            .unwrap_err()
            .starts_with("blocked"));
        let s = clear(&mut fx.ctx(&mut ex), "checked by hand").unwrap();
        assert!(s.starts_with("cand-1@"));
        assert_eq!(slot(&fx.recs()), Slot::Free);
        assert!(clear(&mut fx.ctx(&mut ex), "again").is_err());
    }

    #[test]
    fn a_failed_apply_rolls_back() {
        let fx = setup(1);
        let mut p = plan_json(1);
        p["apply"] = json!("apply-fail");
        fx.write_plan(&p);
        let mut ex = fake();
        start_ok(&fx, &mut ex);
        let f = feed(&mut fx.ctx(&mut ex), &inputs(3, "s")).unwrap();
        assert_eq!(f.ended.as_deref(), Some("rollback"));
        assert_eq!(f.events, 1);
        assert!(fx.kind("ship_switch").is_empty());
        let rb = &fx.kind("rollback")[0];
        assert!(rb["why"].as_str().unwrap().contains("apply command failed"));
        assert_eq!(ex.calls.last().unwrap().0, sh("undo-it"));
    }

    #[test]
    fn a_changed_plan_ends_the_ship() {
        // in shadow: abort, and the new count is never used
        let fx = setup(5);
        let mut ex = fake();
        start_ok(&fx, &mut ex);
        feed(&mut fx.ctx(&mut ex), &inputs(1, "a")).unwrap();
        fx.write_plan(&plan_json(2));
        let f = feed(&mut fx.ctx(&mut ex), &inputs(3, "b")).unwrap();
        assert_eq!(f.ended.as_deref(), Some("shadow_abort"));
        assert_eq!(f.events, 0);
        assert!(fx.kind("shadow_abort")[0]["why"]
            .as_str()
            .unwrap()
            .contains("plan file changed"));
        assert!(fx.kind("ship_switch").is_empty());
        // in watch: rollback with the undo logged at the start
        let (fx, mut ex) = switched(2);
        let mut p = plan_json(2);
        p["undo"] = json!("other-undo");
        fx.write_plan(&p);
        let f = observe(&mut fx.ctx(&mut ex), &[true]).unwrap();
        assert_eq!(f.ended.as_deref(), Some("rollback"));
        assert_eq!(ex.calls.last().unwrap().0, sh("undo-it"));
    }

    #[test]
    fn status_lines() {
        assert!(status_line(&[]).starts_with("free"));
        let (fx, mut ex) = switched(3);
        observe(&mut fx.ctx(&mut ex), &[true, false]).unwrap();
        let s = status_line(&fx.recs());
        assert!(s.starts_with("watch cand-1@"), "{s}");
        assert!(s.contains("2 live events (1 failed)"), "{s}");
        assert!(s.ends_with("next check at 100"), "{s}");
        observe(&mut fx.ctx(&mut ex), &[true; 98]).unwrap();
        assert!(status_line(&fx.recs()).ends_with("next check at 300"));
    }

    // ---------------------------------------------------------- processes

    #[test]
    fn proc_exec_passes_stdin_env_and_exit_code() {
        let mut e = ProcExec;
        let r = e.run(
            &sh("read x; echo \"$x-$HL_T\"; exit 3"),
            "hello\n",
            &[("HL_T", "t".into())],
            Duration::from_secs(5),
        );
        assert_eq!(r.stdout, "hello-t\n");
        assert_eq!(r.code, Some(3));
        assert!(!r.timed_out);
        assert!(!r.ok());
        assert!(e
            .run(&sh("cat >/dev/null"), "x", &[], Duration::from_secs(5))
            .ok());
        assert_eq!(
            e.run(&[], "", &[], Duration::from_secs(1)),
            RunOut::default()
        );
        assert_eq!(
            e.run(&["/no/such/bin".into()], "", &[], Duration::from_secs(1))
                .code,
            None
        );
    }

    #[test]
    fn proc_exec_kills_at_the_time_limit() {
        let mut e = ProcExec;
        let t = Instant::now();
        let r = e.run(&sh("sleep 5"), "", &[], Duration::from_millis(200));
        assert!(r.timed_out);
        assert!(!r.ok());
        assert!(t.elapsed() < Duration::from_secs(3));
    }

    // ------------------------------------------------ capture metric

    fn run_at(fx: &Fx, at: i64, sessions: u64, class_hits: &[(&str, u64)]) -> String {
        let run = util::iso(at);
        let mut recs = vec![json!({"kind": "run", "run": run,
            "sources": {"transcripts": {"files": sessions + 3, "sessions": sessions}}})];
        for (c, n) in class_hits {
            recs.push(json!({"kind": "issue", "run": run, "class": c, "sessions": n}));
        }
        ledger::append(&fx.ledger(), &recs).unwrap();
        run
    }

    /// A ship whose plan watches class "c", with one capture run of the
    /// day before (`pre_hit` of 100 sessions hit "c"), in shadow.
    fn cap_setup(n: u64, pre_hit: u64) -> (Fx, Fake) {
        let fx = setup(n);
        let mut p = plan_json(n);
        p["watch_class"] = json!("c");
        fx.write_plan(&p);
        run_at(
            &fx,
            util::now_epoch() - 86_400,
            100,
            &[("c", pre_hit), ("other", 90)],
        );
        let mut ex = fake();
        start_ok(&fx, &mut ex);
        (fx, ex)
    }

    fn cap_switched(n: u64, pre_hit: u64) -> (Fx, Fake) {
        let (fx, mut ex) = cap_setup(n, pre_hit);
        let c = observe_capture(&mut fx.ctx(&mut ex)).unwrap();
        assert_eq!(c.pre_events, 100);
        feed(&mut fx.ctx(&mut ex), &inputs(n as usize, "s")).unwrap();
        assert_eq!(fx.kind("ship_switch").len(), 1);
        (fx, ex)
    }

    #[test]
    fn watch_class_parses_and_bad_values_are_refused() {
        let mut p = plan_json(5);
        assert_eq!(parse_plan(&p.to_string()).unwrap().watch_class, None);
        p["watch_class"] = json!("  exit_nonzero: ls (2) ");
        assert_eq!(
            parse_plan(&p.to_string()).unwrap().watch_class.as_deref(),
            Some("exit_nonzero: ls (2)")
        );
        for bad in [json!(""), json!("  "), json!(3), json!(["c"])] {
            p["watch_class"] = bad.clone();
            assert_eq!(
                parse_plan(&p.to_string()).unwrap_err().rule,
                "bad_plan",
                "{bad}"
            );
        }
    }

    #[test]
    fn capture_runs_before_the_switch_fill_the_pre_window_once() {
        let (fx, mut ex) = cap_setup(5, 7);
        // a run older than PRE_DAYS before the start is left out
        run_at(&fx, util::now_epoch() - 9 * 86_400, 100, &[("c", 50)]);
        let c = observe_capture(&mut fx.ctx(&mut ex)).unwrap();
        assert_eq!(c.skipped, None);
        assert_eq!(c.pre_runs.len(), 1);
        assert_eq!(c.pre_events, 100);
        assert!(c.post_runs.is_empty());
        let Slot::Busy(a) = slot(&fx.recs()) else {
            panic!("busy")
        };
        assert_eq!((a.cap_pre_n, a.cap_pre_fail), (100, 7));
        assert_eq!((a.pre_n, a.pre_fail), (100, 7));
        let obs = fx.kind("ship_obs");
        assert!(obs.iter().all(|o| o["source"] == "capture"
            && o["phase"] == "pre"
            && o["class"] == "c"
            && o["run"] == c.pre_runs[0].as_str()));
        // a second call finds no new run
        let n0 = fx.recs().len();
        let c2 = observe_capture(&mut fx.ctx(&mut ex)).unwrap();
        assert_eq!((c2.pre_events, c2.post_runs.len()), (0, 0));
        assert_eq!(fx.recs().len(), n0);
        // the window uses only capture events with a watch class
        let mut plan = parse_plan(&plan_json(5).to_string()).unwrap();
        feed(&mut fx.ctx(&mut ex), &inputs(2, "s")).unwrap();
        let Slot::Busy(a) = slot(&fx.recs()) else {
            panic!("busy")
        };
        assert_eq!(a.window(&plan), (102, 7, 0, 0));
        plan.watch_class = Some("c".into());
        assert_eq!(a.window(&plan), (100, 7, 0, 0));
    }

    #[test]
    fn a_rise_of_the_class_after_the_switch_runs_the_undo() {
        let (fx, mut ex) = cap_switched(5, 5);
        // live runs of the probe do not count toward a capture watch
        feed(&mut fx.ctx(&mut ex), &inputs(150, "rare")).unwrap();
        assert!(fx.kind("watch_check").is_empty());
        assert!(fx.kind("rollback").is_empty());
        let post = run_at(&fx, util::now_epoch() + 60, 100, &[("c", 40)]);
        let c = observe_capture(&mut fx.ctx(&mut ex)).unwrap();
        assert_eq!(c.post_runs, vec![post.clone()]);
        assert_eq!(c.fed.events, 100);
        assert_eq!(c.fed.ended.as_deref(), Some("rollback"));
        let w = &fx.kind("watch_check")[0];
        assert_eq!(w["count"], 100);
        assert_eq!(
            (w["pre_n"].as_u64(), w["pre_fail"].as_u64()),
            (Some(100), Some(5))
        );
        assert_eq!(
            (w["post_n"].as_u64(), w["post_fail"].as_u64()),
            (Some(100), Some(40))
        );
        assert_eq!(w["drop"], true);
        assert_eq!(w["metric"], "c");
        assert_eq!(ex.calls.last().unwrap().0, sh("undo-it"));
        let rb = &fx.kind("rollback")[0];
        assert_eq!(rb["undo_ok"], true);
        assert_eq!(rb["task"], "stub-42");
        assert!(rb["why"]
            .as_str()
            .unwrap()
            .contains("0.400 after the switch, 0.050 before"));
        assert_eq!(slot(&fx.recs()), Slot::Free);
        // the slot is free: a later call does nothing
        let c = observe_capture(&mut fx.ctx(&mut ex)).unwrap();
        assert!(c.skipped.unwrap().starts_with("free"));
    }

    #[test]
    fn a_steady_class_passes_the_review_points() {
        let (fx, mut ex) = cap_switched(5, 10);
        let t = util::now_epoch() + 60;
        for i in 0..3 {
            run_at(&fx, t + i * 86_400, 100, &[("c", 11)]);
        }
        let c = observe_capture(&mut fx.ctx(&mut ex)).unwrap();
        assert_eq!(c.post_runs.len(), 3);
        assert_eq!(c.fed.events, 300);
        assert_eq!(c.fed.ended, None);
        let checks = fx.kind("watch_check");
        let counts: Vec<u64> = checks
            .iter()
            .map(|w| w["count"].as_u64().unwrap())
            .collect();
        assert_eq!(counts, vec![100, 300]);
        assert!(checks.iter().all(|w| w["drop"] == false));
        assert_eq!(checks[1]["post_fail"], 33);
        assert!(fx.kind("rollback").is_empty());
        assert!(matches!(slot(&fx.recs()), Slot::Busy(_)));
    }

    #[test]
    fn a_metric_with_no_live_command_events_ends_at_the_last_review_point() {
        let (fx, mut ex) = cap_switched(5, 10);
        run_at(&fx, util::now_epoch() + 60, 1200, &[("c", 120)]);
        let c = observe_capture(&mut fx.ctx(&mut ex)).unwrap();
        assert_eq!(c.fed.events, 1000);
        assert_eq!(c.fed.ended.as_deref(), Some("watch_done"));
        assert_eq!(fx.kind("watch_done").len(), 1);
        assert_eq!(slot(&fx.recs()), Slot::Free);
    }

    #[test]
    fn observe_capture_skips_a_free_slot_and_a_plan_with_no_class() {
        let fx = setup(5);
        let mut ex = fake();
        let n0 = fx.recs().len();
        let c = observe_capture(&mut fx.ctx(&mut ex)).unwrap();
        assert_eq!(
            c.skipped.as_deref(),
            Some("free: no candidate in shadow or watch")
        );
        start_ok(&fx, &mut ex);
        run_at(&fx, util::now_epoch() - 60, 100, &[("c", 5)]);
        let n1 = fx.recs().len();
        assert!(n1 > n0);
        let c = observe_capture(&mut fx.ctx(&mut ex)).unwrap();
        assert!(c.skipped.unwrap().ends_with("the plan has no watch_class"));
        assert_eq!(fx.recs().len(), n1, "nothing appended");
        assert!(fx.kind("ship_obs").is_empty());
    }

    #[test]
    fn a_blocked_slot_is_an_error_for_observe_capture() {
        let (fx, mut ex) = cap_switched(5, 5);
        let mut ex2 = Fake {
            calls: Vec::new(),
            rule: Box::new(|argv, _| match argv[0].as_str() {
                "sh" => out(1, ""),
                _ => out(0, ""),
            }),
        };
        run_at(&fx, util::now_epoch() + 60, 100, &[("c", 60)]);
        let c = observe_capture(&mut fx.ctx(&mut ex2)).unwrap();
        assert_eq!(c.fed.ended.as_deref(), Some("rollback"));
        assert!(matches!(slot(&fx.recs()), Slot::Blocked(_)));
        assert!(observe_capture(&mut fx.ctx(&mut ex)).is_err());
    }

    #[test]
    fn a_new_ship_sees_the_runs_that_an_old_ship_used() {
        let (fx, mut ex) = cap_switched(5, 5);
        run_at(&fx, util::now_epoch() + 60, 100, &[("c", 40)]);
        let c = observe_capture(&mut fx.ctx(&mut ex)).unwrap();
        assert_eq!(c.fed.ended.as_deref(), Some("rollback"));
        // the same candidate is promoted and shipped again
        fx.decide("cand-1", "promote", false);
        start_ok(&fx, &mut ex);
        let c = observe_capture(&mut fx.ctx(&mut ex)).unwrap();
        assert_eq!(c.pre_runs.len(), 2, "both runs are fresh for the new ship");
        assert_eq!(c.pre_events, 200);
        let Slot::Busy(a) = slot(&fx.recs()) else {
            panic!("busy")
        };
        assert_eq!((a.cap_pre_n, a.cap_pre_fail), (200, 45));
    }
}
