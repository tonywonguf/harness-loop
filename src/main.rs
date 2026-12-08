//! Command line of harness-loop. Run `harness-loop help`.

use harness_loop::{
    bench, capture, cycle, fastlane, ledger, meta, pins, propose, ship, sources, util,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, SystemTime};

const HELP: &str = "harness-loop: capture harness failures into a hash-chained ledger

Usage:
  harness-loop capture [options]   scan the last days and append issues to the ledger
  harness-loop verify  [--ledger FILE]
  harness-loop report  [--ledger FILE] [--top N]   issues of the last run
  harness-loop fastlane [options]  candidates for deterministic issues of the last run
  harness-loop bench build [options]       build the bench from the ledger (once)
  harness-loop bench export-dev [--bench DIR]   the dev cases only (proposer view)
  harness-loop gate freeze [options]       chmod 444 and pin bench, prereg, gate code
  harness-loop gate check  [options]       check every pin; exit 3 on any change
  harness-loop gate dummy  [options]       write 2 dummy candidates from dev cases
  harness-loop gate cycle  [options]       tiered evaluation and gate decisions
  harness-loop propose [options]   write at most 3 candidates for promoted behavioral issues
  harness-loop loop    [options]   propose into a fresh cycle folder, then gate cycle on it
  harness-loop ship start --candidate DIR    shadow a promoted candidate (needs DIR/ship.json)
  harness-loop ship feed  [--inputs FILE]    real inputs, one per line (default stdin)
  harness-loop ship observe --events FILE    live metric events, lines {\"ok\": true|false}
  harness-loop ship observe --from-capture   capture counts of the plan's watch_class (nightly)
  harness-loop ship status
  harness-loop ship clear --note TEXT        free the slot after a failed undo
  harness-loop probe --candidate DIR --arm old|new   shadow probe of a candidate (events on stdin)
  harness-loop meta [options]      weekly meta check: bench gains against real finished tasks
  harness-loop help

Capture options:
  --days N              window in days (default 7)
  --projects DIR        transcript folder (default ~/.claude/projects)
  --include-observers   also scan claude-mem observer sessions
  --murmel-export FILE  Taskwarrior export JSON (default: run 'task export', read only)
  --cmd-trail FILE      command queue trail JSON (default: run 'murmel cmd trail --json')
  --router-log FILE     Kumodesu router log (default ~/.local/state/kumodesu/hook.jsonl)
  --no-murmel --no-cmd --no-router   skip a source
  --ledger FILE         default ~/.local/state/harness-loop/ledger.jsonl
  --now EPOCH           pretend the time is EPOCH (tests)
  --since-last          start where the last run in the ledger ended (no gap,
                        no double count); --days caps the window
  --dry-run             print the table, write nothing
  --top N               rows in the printed table (default 15)

Fast lane options:
  --ledger FILE         ledger to read and to log decisions in
  --candidates DIR      default ~/.local/share/harness-loop/candidates
  --open-tasks          open one Murmel task per new candidate (default: no)
  --max-tasks N         at most N tasks per run (default 5)
  --project P           Murmel project (default claude.setup)
  --murmel-bin PATH     default murmel
  --no-log              do not append decisions to the ledger
  --scratch A,B         scratch folders whose files get no fix
                        (default /tmp, ~/.claude/jobs, ~/.cache)

Bench and gate options:
  --bench DIR           default ~/.local/share/harness-loop/bench
  --gate DIR            default ~/.local/share/harness-loop/gate
  --ledger FILE         default ~/.local/state/harness-loop/ledger.jsonl
  --candidates DIR      default ~/.local/share/harness-loop/proposals
  --salt S --share F    bench build: split salt and held-out share (default 0.3)
  --cases FILE          bench build: add runnable cases (JSON lines with suite,
                        class, input, error, expect; not the guard or replay suite)
  --runner dry|claude   gate cycle: dry (default, no tokens) or claude
  --allow-claude        needed for --runner claude (spends Claude quota)
  --claude-bin PATH     default claude
  --home DIR            home folder for the path denylist (default $HOME)

Propose options (also for loop; the proposer never applies a patch):
  --candidates DIR      default ~/.local/share/harness-loop/proposals
                        (loop writes into DIR/cycle-<time>)
  --dev-file FILE       dev cases from 'bench export-dev' (default: read the
                        dev file of --bench; the held-out file is never read)
  --queue-dir DIR       CLAUDE.md and settings patches for Tony
                        (default ~/.local/share/harness-loop/tony-queue)
  --queue               also queue each such patch with 'murmel cmd add'
  --murmel-bin PATH     default murmel
  --max N               at most N candidates (never more than 3)
  --model dry|claude    dry (default, no tokens) or claude -p
  --allow-claude        needed for --model claude (spends Claude quota)
  --plan-model M        default fable;  --patch-model M  default opus
  --no-log              do not append proposal records to the ledger

Ship options (gate cycle --ship and loop --ship start the first promoted
candidate that has a ship.json; only one candidate is in shadow or watch):
  --ship                after the gate cycle, start the shadow of a promoted candidate
  --allow-dry-gate      also ship a promote from a dry gate run (tests, demos)
  --ledger FILE         default ~/.local/state/harness-loop/ledger.jsonl
  --home DIR            home folder for the path denylist (default $HOME)
  --murmel-bin PATH     default murmel (rollback tasks, commands for Tony)
  --project P           Murmel project for rollback tasks (default claude.setup)

Meta check options (read only on Murmel, the bench and the gate):
  --projects DIR        transcript folder (default ~/.claude/projects)
  --murmel-export FILE  Taskwarrior export JSON (default: run 'task export', read only)
  --bench DIR --gate DIR   checked before and after: any change stops the check
  --salt S              sample salt (default: the week of --now)
  --now EPOCH           pretend the time is EPOCH
  --murmel-bin PATH     default murmel (the approval task on a divergence)
  --project P           project of the approval task (default claude.setup)
  --no-task             never open the approval task
  --no-log              do not append the meta_check record
  Sample: 5 tasks finished in the 28 days before the switch of the last
  shipped candidate and 5 after it. Divergence: the real share of tasks
  that hit its class is more than max(0.25, 2 standard errors) away from
  the share that the bench gain predicts. A divergence opens one priority
  H task (Tony approves it); the loop never refreshes the bench.

ship.json: {\"candidate\": ID, \"old\": [CMD...], \"new\": [CMD...], \"apply\": SH,
  \"undo\": SH, \"switch_after\": N, \"effects\": [\"none\"|\"reads\"|\"sends\"|\"writes\"|\"deletes\"],
  \"dry_args\": [ARG...], \"targets\": [PATH...], \"timeout_s\": 10, \"noise_floor\": 0.02}
  No undo: refused. Switch after exactly N shadow pairs with no regression.
  \"watch_class\": CLASS (optional): the watch metric is the share of
  sessions of each capture run that hit CLASS ('ship observe --from-capture'
  after each nightly capture); runs of the 7 days before the start are the
  pre-switch window. Without it: exit status of live runs and observe events.
  Watch checks at 100, 300 and 1,000 live events; a drop runs the undo.
";

struct Args {
    rest: Vec<String>,
}

impl Args {
    fn flag(&mut self, name: &str) -> bool {
        if let Some(i) = self.rest.iter().position(|a| a == name) {
            self.rest.remove(i);
            true
        } else {
            false
        }
    }
    fn value(&mut self, name: &str) -> Result<Option<String>, String> {
        match self.rest.iter().position(|a| a == name) {
            Some(i) if i + 1 < self.rest.len() => {
                let v = self.rest.remove(i + 1);
                self.rest.remove(i);
                Ok(Some(v))
            }
            Some(_) => Err(format!("{name} needs a value")),
            None => Ok(None),
        }
    }
    fn done(&self) -> Result<(), String> {
        match self.rest.first() {
            Some(a) => Err(format!("unknown argument: {a}")),
            None => Ok(()),
        }
    }
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()))
}

fn default_ledger() -> PathBuf {
    let base = std::env::var("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home().join(".local/state"));
    base.join("harness-loop/ledger.jsonl")
}

/// Run a read-only command and return its stdout, or None.
fn run_read_only(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    if out.status.success() {
        String::from_utf8(out.stdout).ok()
    } else {
        None
    }
}

fn read_or_run(
    file: Option<String>,
    skip: bool,
    cmd: &str,
    args: &[&str],
) -> (Option<String>, &'static str) {
    if skip {
        return (None, "skipped");
    }
    match file {
        Some(f) => match std::fs::read_to_string(&f) {
            Ok(t) => (Some(t), "file"),
            Err(_) => (None, "unreadable"),
        },
        None => match run_read_only(cmd, args) {
            Some(t) => (Some(t), "command"),
            None => (None, "unavailable"),
        },
    }
}

fn cmd_capture(mut a: Args) -> Result<ExitCode, String> {
    let days: f64 = a
        .value("--days")?
        .map(|d| d.parse().map_err(|_| "bad --days"))
        .transpose()?
        .unwrap_or(7.0);
    let projects = a
        .value("--projects")?
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".claude/projects"));
    let observers = a.flag("--include-observers");
    let murmel_file = a.value("--murmel-export")?;
    let cmd_file = a.value("--cmd-trail")?;
    let router_file = a.value("--router-log")?.unwrap_or_else(|| {
        home()
            .join(".local/state/kumodesu/hook.jsonl")
            .display()
            .to_string()
    });
    let no_murmel = a.flag("--no-murmel");
    let no_cmd = a.flag("--no-cmd");
    let no_router = a.flag("--no-router");
    let ledger_path = a
        .value("--ledger")?
        .map(PathBuf::from)
        .unwrap_or_else(default_ledger);
    let now: i64 = a
        .value("--now")?
        .map(|d| d.parse().map_err(|_| "bad --now"))
        .transpose()?
        .unwrap_or_else(util::now_epoch);
    let dry = a.flag("--dry-run");
    let since_last = a.flag("--since-last");
    let top: usize = a
        .value("--top")?
        .map(|d| d.parse().map_err(|_| "bad --top"))
        .transpose()?
        .unwrap_or(15);
    a.done()?;

    if !dry {
        // Refuse early: a broken ledger is never written to.
        ledger::verify(&ledger_path).map_err(|e| e.to_string())?;
    }
    let last = if since_last {
        ledger::read(&ledger_path)
            .ok()
            .and_then(|r| capture::last_run_epoch(&r))
    } else {
        None
    };
    let cutoff = capture::window_start(now, days, last);
    let cutoff_iso = util::iso(cutoff);
    let since = SystemTime::UNIX_EPOCH + Duration::from_secs(cutoff.max(0) as u64);
    let files = capture::find_transcripts(&projects, since, observers);
    let (mut events, unreadable) = capture::scan_all(&files, &cutoff_iso);
    let n_transcript = events.len();

    let (murmel, murmel_src) = read_or_run(
        murmel_file,
        no_murmel,
        "task",
        &[
            "rc.verbose=nothing",
            "rc.hooks=off",
            "rc.gc=off",
            "rc.confirmation=off",
            "export",
        ],
    );
    let m = murmel
        .map(|t| sources::murmel_events(&t, &cutoff_iso))
        .unwrap_or_default();
    let (trail, cmd_src) = read_or_run(cmd_file, no_cmd, "murmel", &["cmd", "trail", "--json"]);
    let c = trail
        .map(|t| sources::cmd_events(&t, cutoff))
        .unwrap_or_default();
    let (router, router_src) = if no_router {
        (None, "skipped")
    } else {
        match std::fs::read_to_string(&router_file) {
            Ok(t) => (Some(t), "file"),
            Err(_) => (None, "unreadable"),
        }
    };
    let r = router
        .map(|t| sources::router_events(&t, cutoff))
        .unwrap_or_default();
    let src = json!({
        "transcripts": {"files": files.len(), "sessions": capture::count_sessions(&files), "unreadable": unreadable, "events": n_transcript, "observers": observers},
        "murmel": {"from": murmel_src, "events": m.len()},
        "cmd_queue": {"from": cmd_src, "events": c.len()},
        "router_log": {"from": router_src, "events": r.len()},
        "cutoff": cutoff_iso,
    });
    events.extend(m);
    events.extend(c);
    events.extend(r);

    let issues = capture::group(events);
    print!("{}", capture::table(&issues, top));
    let run = util::iso(now);
    let recs = capture::run_records(&run, days, src.clone(), &issues);
    if dry {
        eprintln!(
            "dry run: {} issues, nothing written. sources: {src}",
            issues.len()
        );
        return Ok(ExitCode::SUCCESS);
    }
    let tip = ledger::append(&ledger_path, &recs).map_err(|e| e.to_string())?;
    eprintln!(
        "appended {} records to {} (next seq {}). sources: {src}",
        recs.len(),
        ledger_path.display(),
        tip.next_seq
    );
    Ok(ExitCode::SUCCESS)
}

fn cmd_verify(mut a: Args) -> Result<ExitCode, String> {
    let p = a
        .value("--ledger")?
        .map(PathBuf::from)
        .unwrap_or_else(default_ledger);
    a.done()?;
    match ledger::verify(&p) {
        Ok(t) => {
            println!("ok: {} records, last hash {}", t.next_seq, t.last_hash);
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => {
            println!("BROKEN: {e}");
            Ok(ExitCode::from(2))
        }
    }
}

/// Issue records of the last run in a ledger.
pub fn last_run_issues(recs: &[Value]) -> Vec<Value> {
    let last = recs
        .iter()
        .rev()
        .find(|r| r["kind"] == "run")
        .map(|r| r["run"].clone());
    match last {
        Some(run) => recs
            .iter()
            .filter(|r| r["kind"] == "issue" && r["run"] == run)
            .cloned()
            .collect(),
        None => Vec::new(),
    }
}

fn cmd_report(mut a: Args) -> Result<ExitCode, String> {
    let p = a
        .value("--ledger")?
        .map(PathBuf::from)
        .unwrap_or_else(default_ledger);
    let top: usize = a
        .value("--top")?
        .map(|d| d.parse().map_err(|_| "bad --top"))
        .transpose()?
        .unwrap_or(15);
    a.done()?;
    let recs = ledger::read(&p).map_err(|e| e.to_string())?;
    for r in last_run_issues(&recs).iter().take(top) {
        println!(
            "{:<46} {:>13} {:>6} {:>10} {:>8} {}",
            r["class"].as_str().unwrap_or(""),
            r["lane"].as_str().unwrap_or(""),
            r["count"],
            r["tokens"],
            r["minutes"],
            if r["promote"] == true { "promote" } else { "" }
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_fastlane(mut a: Args) -> Result<ExitCode, String> {
    let ledger_path = a
        .value("--ledger")?
        .map(PathBuf::from)
        .unwrap_or_else(default_ledger);
    let cands = a
        .value("--candidates")?
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/share/harness-loop/candidates"));
    let open = a.flag("--open-tasks");
    let max_tasks: usize = a
        .value("--max-tasks")?
        .map(|d| d.parse().map_err(|_| "bad --max-tasks"))
        .transpose()?
        .unwrap_or(5);
    let project = a
        .value("--project")?
        .unwrap_or_else(|| "claude.setup".into());
    let murmel = a.value("--murmel-bin")?.unwrap_or_else(|| "murmel".into());
    let no_log = a.flag("--no-log");
    let scratch_arg = a.value("--scratch")?;
    a.done()?;
    let recs = ledger::read(&ledger_path).map_err(|e| e.to_string())?;
    let issues = last_run_issues(&recs);
    let run = util::iso(util::now_epoch());
    let home = home();
    let scratch: Vec<PathBuf> = match scratch_arg {
        Some(list) => list
            .split(',')
            .filter(|x| !x.is_empty())
            .map(PathBuf::from)
            .collect(),
        None => fastlane::scratch_roots(&home),
    };
    let mut log: Vec<Value> = Vec::new();
    let mut opened = 0;
    let mut all: Vec<Result<fastlane::Plan, fastlane::Skip>> = Vec::new();
    let mut skip_class: Vec<String> = Vec::new();
    for issue in issues.iter().filter(|i| i["lane"] == "deterministic") {
        let class = issue["class"].as_str().unwrap_or("").to_string();
        for plan in fastlane::plans_for(issue, &fastlane::ShellProbe::default(), &home, &scratch) {
            if plan.is_err() {
                skip_class.push(class.clone());
            }
            all.push(plan);
        }
    }
    let mut skips = skip_class.into_iter();
    {
        for plan in fastlane::merge_missing(all) {
            let class = match &plan {
                Ok(p) => p.class.clone(),
                Err(_) => skips.next().unwrap_or_default(),
            };
            let (status, detail, task) = match plan {
                Err(skip) => ("skipped".to_string(), format!("{skip:?}"), None),
                Ok(p) => {
                    match fastlane::write_candidate(&p, &cands, &home).map_err(|e| e.to_string())? {
                        fastlane::Outcome::Denied { rule, target } => {
                            ("denied".into(), format!("{rule}: {target}"), None)
                        }
                        fastlane::Outcome::Duplicate { id } => ("duplicate".into(), id, None),
                        fastlane::Outcome::New { id, dir } => {
                            let task = if open && opened < max_tasks {
                                opened += 1;
                                match fastlane::open_task(&p, &dir, &project, &murmel) {
                                    Ok(t) => Some(t),
                                    Err(e) => {
                                        eprintln!("harness-loop: {e}");
                                        None
                                    }
                                }
                            } else {
                                None
                            };
                            (
                                "new".into(),
                                format!("{id} {}: {}", p.target, p.title),
                                task,
                            )
                        }
                    }
                }
            };
            println!(
                "{status:<9} {class:<32} {detail}{}",
                task.as_ref()
                    .map(|t| format!(" task {t}"))
                    .unwrap_or_default()
            );
            log.push(json!({"kind": "fastlane", "run": run, "class": class, "status": status, "detail": harness_loop::redact::redact(&detail), "task": task}));
        }
    }
    if !no_log && !log.is_empty() {
        ledger::append(&ledger_path, &log).map_err(|e| e.to_string())?;
    }
    Ok(ExitCode::SUCCESS)
}

fn data_dir() -> PathBuf {
    std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home().join(".local/share"))
        .join("harness-loop")
}

struct GatePaths {
    bench: PathBuf,
    gate: PathBuf,
    ledger: PathBuf,
}

fn gate_paths(a: &mut Args) -> Result<GatePaths, String> {
    Ok(GatePaths {
        bench: a
            .value("--bench")?
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir().join("bench")),
        gate: a
            .value("--gate")?
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir().join("gate")),
        ledger: a
            .value("--ledger")?
            .map(PathBuf::from)
            .unwrap_or_else(default_ledger),
    })
}

fn cmd_bench(mut a: Args) -> Result<ExitCode, String> {
    if a.rest.is_empty() {
        return Err("bench needs build or export-dev".into());
    }
    let sub = a.rest.remove(0);
    let gp = gate_paths(&mut a)?;
    match sub.as_str() {
        "build" => {
            let salt = a
                .value("--salt")?
                .unwrap_or_else(|| bench::DEFAULT_SALT.into());
            let share: f64 = a
                .value("--share")?
                .map(|d| d.parse().map_err(|_| "bad --share"))
                .transpose()?
                .unwrap_or(bench::DEFAULT_HELDOUT_SHARE);
            let extra = a.value("--cases")?;
            a.done()?;
            let recs = ledger::read(&gp.ledger).map_err(|e| e.to_string())?;
            let mut cases = bench::cases_from_ledger(&recs);
            cases.extend(bench::guard_cases());
            if let Some(f) = extra {
                // read the whole file before anything is written: a bad line leaves no bench
                cases.extend(bench::read_suite_file(Path::new(&f))?);
            }
            let (nd, nh) = bench::build(&gp.bench, &cases, &salt, share)?;
            println!(
                "bench {}: {nd} dev cases, {nh} held-out cases",
                gp.bench.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        "export-dev" => {
            a.done()?;
            for c in bench::proposer_view(&gp.bench)? {
                println!("{}", c.to_json());
            }
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!("unknown bench command: {other}")),
    }
}

fn stop(gp: &GatePaths, r: &pins::Refusal) -> ExitCode {
    eprintln!("harness-loop: gate stopped: {r}");
    // Log the stop when the ledger still verifies; a broken ledger is never written.
    let _ = ledger::append(
        &gp.ledger,
        &[
            json!({"kind": "gate_stop", "at": util::iso(util::now_epoch()), "rule": r.rule, "detail": harness_loop::redact::redact(&r.detail)}),
        ],
    );
    ExitCode::from(3)
}

fn cmd_gate(mut a: Args) -> Result<ExitCode, String> {
    if a.rest.is_empty() {
        return Err("gate needs freeze, check, dummy or cycle".into());
    }
    let sub = a.rest.remove(0);
    let gp = gate_paths(&mut a)?;
    let cands = a
        .value("--candidates")?
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir().join("proposals"));
    match sub.as_str() {
        "freeze" => {
            a.done()?;
            std::fs::create_dir_all(&gp.gate).map_err(|e| e.to_string())?;
            let prereg = gp.gate.join(pins::PREREG);
            if !prereg.exists() && !gp.gate.join(pins::PINS).exists() {
                let text =
                    serde_json::to_string_pretty(&harness_loop::gate::Prereg::default().to_json())
                        .expect("json");
                std::fs::write(&prereg, text + "\n").map_err(|e| e.to_string())?;
            }
            match pins::freeze(
                &gp.bench,
                &gp.gate,
                &gp.ledger,
                &pins::code_sha(),
                &util::iso(util::now_epoch()),
            ) {
                Ok(rec) => {
                    println!(
                        "frozen: {} files, pins sha {}",
                        rec["files"],
                        rec["pins_sha"].as_str().unwrap_or("")
                    );
                    Ok(ExitCode::SUCCESS)
                }
                Err(r) => {
                    eprintln!("harness-loop: freeze refused: {r}");
                    Ok(ExitCode::from(3))
                }
            }
        }
        "check" => {
            a.done()?;
            match pins::check(&gp.bench, &gp.gate, &gp.ledger, &pins::code_sha()) {
                Ok(sha) => {
                    println!("ok: pins sha {sha}");
                    Ok(ExitCode::SUCCESS)
                }
                Err(r) => Ok(stop(&gp, &r)),
            }
        }
        "dummy" => {
            a.done()?;
            let dev = bench::proposer_view(&gp.bench)?;
            for id in cycle::write_dummies(&dev, &cands)? {
                println!("{}", cands.join(id).display());
            }
            Ok(ExitCode::SUCCESS)
        }
        "cycle" => {
            let runner = gate_runner(&mut a)?;
            let deny_home = a.value("--home")?.map(PathBuf::from).unwrap_or_else(home);
            let murmel = a.value("--murmel-bin")?.unwrap_or_else(|| "murmel".into());
            let so = ship_opts(&mut a, murmel)?;
            a.done()?;
            gate_cycle(&gp, &cands, runner, &deny_home, so.as_ref())
        }
        other => Err(format!("unknown gate command: {other}")),
    }
}

fn gate_runner(a: &mut Args) -> Result<Box<dyn cycle::Runner>, String> {
    let runner_name = a.value("--runner")?.unwrap_or_else(|| "dry".into());
    let allow = a.flag("--allow-claude");
    let bin = a.value("--claude-bin")?.unwrap_or_else(|| "claude".into());
    match runner_name.as_str() {
        "dry" => Ok(Box::new(cycle::DryRunner)),
        "claude" if allow => Ok(Box::new(cycle::ClaudeRunner {
            bin: PathBuf::from(bin),
            allowed: true,
        })),
        "claude" => Err("--runner claude spends Claude quota and needs --allow-claude".into()),
        other => Err(format!("unknown runner: {other}")),
    }
}

fn gate_cycle(
    gp: &GatePaths,
    cands: &std::path::Path,
    mut runner: Box<dyn cycle::Runner>,
    deny_home: &std::path::Path,
    so: Option<&ShipOpts>,
) -> Result<ExitCode, String> {
    // Stop on any change before anything else is read.
    let pins_sha = match pins::check(&gp.bench, &gp.gate, &gp.ledger, &pins::code_sha()) {
        Ok(s) => s,
        Err(r) => return Ok(stop(gp, &r)),
    };
    let pr = pins::load_prereg(&gp.gate)?;
    let b = bench::load_for_gate(&gp.bench)?;
    let loaded = cycle::load_candidates(cands);
    let n = loaded.len();
    let res = cycle::run_cycle(loaded, &b, &pr, runner.as_mut(), deny_home)?;
    let at = util::iso(util::now_epoch());
    let dry = runner.name() == "dry";
    let mut recs = Vec::new();
    for d in &res.decisions {
        let mut r = d.to_json();
        r["kind"] = json!("gate_decision");
        r["cycle"] = json!(at);
        r["runner"] = json!(runner.name());
        r["dry"] = json!(dry);
        r["ship"] = json!(false);
        r["pins_sha"] = json!(pins_sha);
        r["stages"] = res.stages.get(&d.candidate).cloned().unwrap_or(Value::Null);
        r["why"] = json!(harness_loop::redact::redact(&d.why));
        println!("{:<16} {:<36} {}", d.verdict.as_str(), d.candidate, d.why);
        recs.push(r);
    }
    let promoted = res
        .decisions
        .iter()
        .filter(|d| d.verdict == harness_loop::gate::Verdict::Promote)
        .count();
    recs.push(
        json!({"kind": "gate_cycle", "cycle": at, "runner": runner.name(), "dry": dry,
                     "candidates": n, "promoted": promoted, "pins_sha": pins_sha}),
    );
    let tip = ledger::append(&gp.ledger, &recs).map_err(|e| e.to_string())?;
    eprintln!(
        "appended {} records (next seq {})",
        recs.len(),
        tip.next_seq
    );
    if let Some(so) = so {
        let ids: Vec<String> = res
            .decisions
            .iter()
            .filter(|d| d.verdict == harness_loop::gate::Verdict::Promote)
            .map(|d| d.candidate.clone())
            .collect();
        ship_promoted(so, &gp.ledger, cands, deny_home, &ids);
    }
    Ok(ExitCode::SUCCESS)
}

struct ShipOpts {
    allow_dry_gate: bool,
    murmel: String,
    project: String,
}

/// `--ship` and its options; None without `--ship`.
fn ship_opts(a: &mut Args, murmel: String) -> Result<Option<ShipOpts>, String> {
    let on = a.flag("--ship");
    let allow_dry_gate = a.flag("--allow-dry-gate");
    let project = a
        .value("--project")?
        .unwrap_or_else(|| "claude.setup".into());
    Ok(on.then_some(ShipOpts {
        allow_dry_gate,
        murmel,
        project,
    }))
}

/// The candidate folder whose candidate.json has this id.
fn candidate_dir(cands: &std::path::Path, id: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(cands)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs.into_iter().find(|d| {
        std::fs::read_to_string(d.join("candidate.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .is_some_and(|v| v["id"] == id)
    })
}

/// Try to ship each promoted candidate in turn. The first that starts
/// takes the slot; the others are refused (slot_taken) and logged.
fn ship_promoted(
    so: &ShipOpts,
    ledger_path: &std::path::Path,
    cands: &std::path::Path,
    deny_home: &std::path::Path,
    ids: &[String],
) {
    let mut exec = ship::ProcExec;
    let mut ctx = ship::Ctx {
        ledger: ledger_path.to_path_buf(),
        exec: &mut exec,
        murmel: so.murmel.clone(),
        project: so.project.clone(),
        home: deny_home.to_path_buf(),
    };
    for id in ids {
        let dir = candidate_dir(cands, id).unwrap_or_else(|| cands.join(id));
        match ship::start(&mut ctx, &dir, so.allow_dry_gate) {
            Ok(ship::Started::Shadow(s)) => println!("ship      {id:<36} shadow {s}"),
            Ok(ship::Started::Tony(q)) => println!(
                "ship      {id:<36} queued for Tony {}",
                q.unwrap_or_else(|| "(queue failed)".into())
            ),
            Err(r) => println!("ship      {id:<36} refused {r}"),
        }
    }
}

fn ship_ctx_args(a: &mut Args) -> Result<(PathBuf, String, String, PathBuf), String> {
    Ok((
        a.value("--ledger")?
            .map(PathBuf::from)
            .unwrap_or_else(default_ledger),
        a.value("--murmel-bin")?.unwrap_or_else(|| "murmel".into()),
        a.value("--project")?
            .unwrap_or_else(|| "claude.setup".into()),
        a.value("--home")?.map(PathBuf::from).unwrap_or_else(home),
    ))
}

fn read_lines(file: Option<String>) -> Result<Vec<String>, String> {
    let text = match file {
        Some(f) => std::fs::read_to_string(&f).map_err(|e| format!("{f}: {e}"))?,
        None => {
            let mut s = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)
                .map_err(|e| e.to_string())?;
            s
        }
    };
    Ok(text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(String::from)
        .collect())
}

fn print_fed(f: &ship::Fed) {
    eprintln!(
        "{} events{}",
        f.events,
        f.ended
            .as_ref()
            .map(|e| format!("; ship ended: {e}"))
            .unwrap_or_default()
    );
}

fn cmd_ship(mut a: Args) -> Result<ExitCode, String> {
    if a.rest.is_empty() {
        return Err("ship needs start, feed, observe, status or clear".into());
    }
    let sub = a.rest.remove(0);
    let (ledger_path, murmel, project, deny_home) = ship_ctx_args(&mut a)?;
    let mut exec = ship::ProcExec;
    let mut ctx = ship::Ctx {
        ledger: ledger_path.clone(),
        exec: &mut exec,
        murmel,
        project,
        home: deny_home,
    };
    match sub.as_str() {
        "start" => {
            let dir = a
                .value("--candidate")?
                .map(PathBuf::from)
                .ok_or("ship start needs --candidate DIR")?;
            let allow = a.flag("--allow-dry-gate");
            a.done()?;
            match ship::start(&mut ctx, &dir, allow) {
                Ok(ship::Started::Shadow(s)) => {
                    println!("shadow started: {s}");
                    Ok(ExitCode::SUCCESS)
                }
                Ok(ship::Started::Tony(q)) => {
                    println!(
                        "queued for Tony: {}",
                        q.unwrap_or_else(|| "(queue failed)".into())
                    );
                    Ok(ExitCode::SUCCESS)
                }
                Err(r) => {
                    eprintln!("harness-loop: ship refused: {r}");
                    Ok(ExitCode::from(3))
                }
            }
        }
        "feed" => {
            let inputs = read_lines(a.value("--inputs")?)?;
            a.done()?;
            let f = ship::feed(&mut ctx, &inputs)?;
            // Only the used output goes to stdout: old in shadow, live in watch.
            for o in &f.used {
                print!("{o}");
                if !o.ends_with('\n') {
                    println!();
                }
            }
            print_fed(&f);
            Ok(ExitCode::SUCCESS)
        }
        "observe" if a.flag("--from-capture") => {
            a.done()?;
            let c = ship::observe_capture(&mut ctx)?;
            if let Some(why) = &c.skipped {
                println!("{why}");
                return Ok(ExitCode::SUCCESS);
            }
            println!(
                "capture runs: {} pre-switch ({} events), {} watch",
                c.pre_runs.len(),
                c.pre_events,
                c.post_runs.len()
            );
            print_fed(&c.fed);
            Ok(ExitCode::SUCCESS)
        }
        "observe" => {
            let lines = read_lines(a.value("--events")?)?;
            a.done()?;
            let mut oks = Vec::new();
            for l in &lines {
                let v: Value = serde_json::from_str(l).map_err(|e| format!("event: {e}"))?;
                oks.push(
                    v["ok"]
                        .as_bool()
                        .ok_or("each event needs \"ok\": true or false")?,
                );
            }
            let f = ship::observe(&mut ctx, &oks)?;
            print_fed(&f);
            Ok(ExitCode::SUCCESS)
        }
        "status" => {
            a.done()?;
            let recs = ledger::read(&ledger_path).map_err(|e| e.to_string())?;
            println!("{}", ship::status_line(&recs));
            Ok(ExitCode::SUCCESS)
        }
        "clear" => {
            let note = a.value("--note")?.ok_or("ship clear needs --note TEXT")?;
            a.done()?;
            let s = ship::clear(&mut ctx, &note)?;
            println!("cleared: {s}");
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!("unknown ship command: {other}")),
    }
}

struct ProposeArgs {
    model: Box<dyn propose::Model>,
    dev_file: Option<PathBuf>,
    queue_dir: PathBuf,
    max: usize,
    deny_home: PathBuf,
    queue: bool,
    murmel: String,
    no_log: bool,
}

fn propose_args(a: &mut Args) -> Result<ProposeArgs, String> {
    let model_name = a.value("--model")?.unwrap_or_else(|| "dry".into());
    let allow = a.flag("--allow-claude");
    let bin = a.value("--claude-bin")?.unwrap_or_else(|| "claude".into());
    let plan_model = a.value("--plan-model")?.unwrap_or_else(|| "fable".into());
    let patch_model = a.value("--patch-model")?.unwrap_or_else(|| "opus".into());
    let model: Box<dyn propose::Model> = match model_name.as_str() {
        "dry" => Box::new(propose::DryModel),
        "claude" if allow => Box::new(propose::ClaudeModel {
            bin: PathBuf::from(bin),
            allowed: true,
            plan_model,
            patch_model,
        }),
        "claude" => {
            return Err("--model claude spends Claude quota and needs --allow-claude".into())
        }
        other => return Err(format!("unknown model: {other}")),
    };
    Ok(ProposeArgs {
        model,
        dev_file: a.value("--dev-file")?.map(PathBuf::from),
        queue_dir: a
            .value("--queue-dir")?
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir().join("tony-queue")),
        max: a
            .value("--max")?
            .map(|d| d.parse().map_err(|_| "bad --max"))
            .transpose()?
            .unwrap_or(propose::MAX_PER_CYCLE),
        deny_home: a.value("--home")?.map(PathBuf::from).unwrap_or_else(home),
        queue: a.flag("--queue"),
        murmel: a.value("--murmel-bin")?.unwrap_or_else(|| "murmel".into()),
        no_log: a.flag("--no-log"),
    })
}

/// Propose into `cands`. The dev cases come from `--dev-file` (the output
/// of `bench export-dev`) or from the same proposer view of the bench.
fn run_propose(gp: &GatePaths, cands: &std::path::Path, mut p: ProposeArgs) -> Result<(), String> {
    let dev = match &p.dev_file {
        Some(f) => propose::parse_dev_export(
            &std::fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display()))?,
        )?,
        None => bench::proposer_view(&gp.bench)?,
    };
    let recs = ledger::read(&gp.ledger).map_err(|e| e.to_string())?;
    let o = propose::Options {
        home: p.deny_home.clone(),
        candidates: cands.to_path_buf(),
        queue_dir: p.queue_dir.clone(),
        max: p.max,
        probe: std::env::current_exe()
            .map(|e| e.display().to_string())
            .unwrap_or_else(|_| "harness-loop".into()),
    };
    let outs = propose::propose(&recs, &dev, p.model.as_mut(), &o)?;
    let at = util::iso(util::now_epoch());
    let mut log = Vec::new();
    for oc in &outs {
        let mut task = None;
        if let (true, Some(cmd)) = (p.queue, &oc.command) {
            let why = format!(
                "harness-loop proposal {} for class {} (CLAUDE.md or settings: Tony applies it)",
                oc.candidate.as_deref().unwrap_or(""),
                oc.class
            );
            match Command::new(&p.murmel)
                .args(["cmd", "add", cmd, "--why", &why])
                .output()
            {
                Ok(o) if o.status.success() => {
                    task = Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
                }
                Ok(o) => eprintln!("harness-loop: murmel cmd add failed: {}", o.status),
                Err(e) => eprintln!("harness-loop: murmel cmd add: {e}"),
            }
        }
        println!(
            "{:<16} {:<36} {}",
            oc.status,
            oc.class,
            oc.target.as_deref().unwrap_or(&oc.detail)
        );
        let mut r = oc.to_json();
        r["cycle"] = json!(at);
        r["model"] = json!(p.model.name());
        r["queued_id"] = json!(task);
        log.push(r);
    }
    if !p.no_log && !log.is_empty() {
        ledger::append(&gp.ledger, &log).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn cmd_propose(mut a: Args) -> Result<ExitCode, String> {
    let gp = gate_paths(&mut a)?;
    let cands = a
        .value("--candidates")?
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir().join("proposals"));
    let p = propose_args(&mut a)?;
    a.done()?;
    run_propose(&gp, &cands, p)?;
    Ok(ExitCode::SUCCESS)
}

/// One loop cycle: propose into a fresh folder, then the gate cycle on it.
fn cmd_loop(mut a: Args) -> Result<ExitCode, String> {
    let gp = gate_paths(&mut a)?;
    let root = a
        .value("--candidates")?
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir().join("proposals"));
    let runner = gate_runner(&mut a)?;
    let p = propose_args(&mut a)?;
    let so = ship_opts(&mut a, p.murmel.clone())?;
    a.done()?;
    // Stop before any model call when a pin changed.
    if let Err(r) = pins::check(&gp.bench, &gp.gate, &gp.ledger, &pins::code_sha()) {
        return Ok(stop(&gp, &r));
    }
    let cands = root.join(format!("cycle-{}", util::compact(util::now_epoch())));
    let deny_home = p.deny_home.clone();
    run_propose(&gp, &cands, p)?;
    gate_cycle(&gp, &cands, runner, &deny_home, so.as_ref())
}

/// The weekly meta check (stage 7). Read only on Murmel, the bench and
/// the gate; it appends one `meta_check` record to the ledger and, on a
/// divergence, opens one task that needs Tony's approval. It never
/// refreshes the bench.
fn cmd_meta(mut a: Args) -> Result<ExitCode, String> {
    let gp = gate_paths(&mut a)?;
    let projects = a
        .value("--projects")?
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".claude/projects"));
    let murmel_file = a.value("--murmel-export")?;
    let murmel_bin = a.value("--murmel-bin")?.unwrap_or_else(|| "murmel".into());
    let project = a
        .value("--project")?
        .unwrap_or_else(|| "claude.setup".into());
    let now: i64 = a
        .value("--now")?
        .map(|d| d.parse().map_err(|_| "bad --now"))
        .transpose()?
        .unwrap_or_else(util::now_epoch);
    let salt = a.value("--salt")?.unwrap_or_else(|| meta::week_salt(now));
    let no_task = a.flag("--no-task");
    let no_log = a.flag("--no-log");
    a.done()?;

    let recs = ledger::read(&gp.ledger).map_err(|e| e.to_string())?;
    let fp_before = meta::fingerprint(&[&gp.bench, &gp.gate]);
    let (export, src) = read_or_run(
        murmel_file,
        false,
        "task",
        &[
            "rc.verbose=nothing",
            "rc.hooks=off",
            "rc.gc=off",
            "rc.confirmation=off",
            "export",
        ],
    );
    let export = export.ok_or(format!("no Murmel export ({src})"))?;
    let tasks = meta::finished_tasks(&export)?;
    let shipped = meta::last_shipped(&recs);
    let (before, after) = meta::sample(&tasks, &salt, shipped.as_ref().ok());

    let sessions: std::collections::BTreeSet<String> = before
        .iter()
        .chain(after.iter())
        .flat_map(|t| t.sessions.iter().cloned())
        .collect();
    let files: Vec<PathBuf> = capture::find_transcripts(&projects, SystemTime::UNIX_EPOCH, false)
        .into_iter()
        .filter(|p| meta::path_of_sessions(p, &sessions))
        .collect();
    let (events, unreadable) = capture::scan_all(&files, "");
    let classes_of = |ts: &[&meta::Task]| -> Vec<std::collections::BTreeSet<String>> {
        ts.iter().map(|t| meta::task_classes(t, &events)).collect()
    };
    let (cb, ca) = (classes_of(&before), classes_of(&after));
    let mut hits: std::collections::BTreeMap<&str, u64> = Default::default();
    for c in cb.iter().chain(ca.iter()).flatten() {
        *hits.entry(c.as_str()).or_default() += 1;
    }
    let short = |ts: &[&meta::Task]| -> Vec<String> {
        ts.iter()
            .map(|t| t.uuid.chars().take(8).collect())
            .collect()
    };
    let at = util::iso(now);
    let mut rec = json!({"kind": "meta_check", "at": at, "salt": salt, "rule": meta::rule(),
        "finished_tasks": tasks.len(), "sampled_before": short(&before),
        "sampled_after": short(&after), "transcripts": files.len(),
        "unreadable": unreadable, "class_hits": hits, "murmel_source": src,
        "bench_files": fp_before.len(),
        "bench_sha": pins::sha_bytes(serde_json::to_string(&fp_before).unwrap_or_default().as_bytes())});
    let (verdict, shipped_ok) = match &shipped {
        Err(why) => {
            rec["why"] = json!(why);
            (meta::Verdict::NoShippedGain, None)
        }
        Ok(s) => {
            let side = |c: &[std::collections::BTreeSet<String>]| -> Vec<bool> {
                c.iter().map(|x| x.contains(&s.class)).collect()
            };
            let (v, detail) = meta::judge(s, &side(&cb), &side(&ca));
            rec["candidate"] = json!(s.candidate);
            rec["ship"] = json!(s.ship);
            rec["class"] = json!(s.class);
            rec["dry_gate"] = json!(s.dry);
            rec["switch_at"] = json!(util::iso(s.switch_at));
            rec["compare"] = detail;
            (v, Some(s))
        }
    };
    rec["verdict"] = json!(verdict.as_str());
    // The meta check never changes the bench or the gate: check it.
    if meta::fingerprint(&[&gp.bench, &gp.gate]) != fp_before {
        return Err("the bench or the gate changed during the meta check; nothing logged".into());
    }
    if let (meta::Verdict::Diverge, Some(s), false) = (verdict, shipped_ok, no_task) {
        let args = meta::approval_task_args(&project, s, &rec["compare"], &at);
        rec["task"] = match Command::new(&murmel_bin).args(&args).output() {
            Ok(o) if o.status.success() => json!(harness_loop::redact::redact_trunc(
                String::from_utf8_lossy(&o.stdout).trim(),
                200
            )),
            Ok(o) => json!(format!("murmel add failed: {}", o.status)),
            Err(e) => json!(format!("murmel add: {e}")),
        };
    }
    println!(
        "meta check {at}: {} ({} finished tasks, sample {} before + {} after, {} transcripts)",
        verdict.as_str(),
        tasks.len(),
        before.len(),
        after.len(),
        files.len()
    );
    if let Some(c) = rec.get("compare") {
        println!("  {}", c);
    }
    if let Some(t) = rec.get("task") {
        println!("  approval task: {t}");
    }
    if !no_log {
        ledger::append(&gp.ledger, &[rec]).map_err(|e| e.to_string())?;
    }
    Ok(ExitCode::SUCCESS)
}

/// The shadow probe of a candidate: the old and new commands of the ship
/// plan that the proposer writes. Reads live events on stdin (JSON lines
/// with class, input and error, or text); exit 1 on a false hint.
fn cmd_probe(mut a: Args) -> Result<ExitCode, String> {
    let dir = a
        .value("--candidate")?
        .map(PathBuf::from)
        .ok_or("probe needs --candidate DIR")?;
    let arm_name = a.value("--arm")?.ok_or("probe needs --arm old|new")?;
    let arm = harness_loop::probe::Arm::parse(&arm_name).ok_or("--arm must be old or new")?;
    a.done()?;
    let c = cycle::parse_candidate(&dir)?;
    let text = read_lines(None)?.join("\n");
    let (out, ok) = harness_loop::probe::run(&c, arm, &text);
    for l in out {
        println!("{l}");
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn main() -> ExitCode {
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() {
        eprint!("{HELP}");
        return ExitCode::from(1);
    }
    let sub = argv.remove(0);
    let a = Args { rest: argv };
    let r = match sub.as_str() {
        "capture" => cmd_capture(a),
        "verify" => cmd_verify(a),
        "report" => cmd_report(a),
        "fastlane" => cmd_fastlane(a),
        "bench" => cmd_bench(a),
        "gate" => cmd_gate(a),
        "propose" => cmd_propose(a),
        "loop" => cmd_loop(a),
        "ship" => cmd_ship(a),
        "meta" => cmd_meta(a),
        "probe" => cmd_probe(a),
        "help" | "--help" | "-h" => {
            print!("{HELP}");
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!("unknown command: {other}")),
    };
    match r {
        Ok(c) => c,
        Err(e) => {
            eprintln!("harness-loop: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_run_issues_takes_only_the_last_run() {
        let recs = vec![
            json!({"kind": "run", "run": "r1"}),
            json!({"kind": "issue", "run": "r1", "class": "old"}),
            json!({"kind": "run", "run": "r2"}),
            json!({"kind": "issue", "run": "r2", "class": "new"}),
            json!({"kind": "fastlane", "run": "r2", "class": "x"}),
        ];
        let got = last_run_issues(&recs);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0]["class"], "new");
        assert!(last_run_issues(&recs[1..2]).is_empty());
    }
}
