# harness-loop

The self-improving harness loop for the Claude Code setup (Murmel epic 759622b0).
This repo holds **capture** (with the issue ledger), the **fast lane** for
deterministic fixes, and the **frozen bench and gate** for behavioral candidates.
Transcripts and the ledger hold private text. They stay on the local machine and are not in this repo.

## Rules that this code keeps

- Capture is read only. It opens transcripts, notes and logs for reading. A test
  checks that no source file changes, and a code check finds no write call in the
  capture modules.
- Nothing goes out. No network crate is in the build (a test reads Cargo.lock),
  and no socket code is in `src/`. One exception is opt-in: with `--allow-claude`,
  the proposer and the gate run `claude -p`, which sends the failure traces and
  bench prompts to the model provider.
- Secrets are redacted by pattern before any write (12 patterns, one test each):
  private keys, Anthropic, OpenAI, GitHub, AWS, Google and Slack keys, JWTs,
  passwords in URLs, bearer tokens, `*_TOKEN=` style variables, `password: x`.
- The ledger is append-only JSON lines with a hash chain and a head file. A changed,
  removed, inserted, swapped or cut line is found. Capture refuses to append to a
  ledger that does not verify.
- The fast lane never applies a fix. It writes only in the candidates folder and
  checks every target against the path denylist (14 rules, one test each, with
  `..` and symlink tricks).

## Commands

```
harness-loop capture [--days 7] [--since-last] [--dry-run]
harness-loop verify
harness-loop report
harness-loop fastlane [--open-tasks] [--max-tasks 5]
```

Files: ledger `~/.local/state/harness-loop/ledger.jsonl` (+ `.head`), candidates
`~/.local/share/harness-loop/candidates/<id>/`.

## Capture

Sources:

| Source | Signals |
|---|---|
| `~/.claude/projects/**/*.jsonl` (sub-agents too; claude-mem observer runs skipped) | tool errors by class, retry of the same call after it failed, usage limits, API errors, compaction |
| Murmel notes (`task export`, read only, hooks off) | sent back by Tony, blockers in handoff notes, "database is locked" |
| Command queue (`murmel cmd trail --json`) | failed (non-zero exit), rejected, replied, withdrawn |
| Kumodesu router log | deadline (hook gave up), lines that are not JSON |

Cost model:

- Tokens of a turn = input + cache creation + output + cache read / 10.
- A tool error costs the next assistant turn (the turn that reacts), shared over
  the errors of that result. Minutes: call to reacting turn, at most 10.
- A retry costs its own turn, unless that turn already pays for the error.
- A usage limit or API error costs the minutes until the next record (at most 300).
- A compaction costs its `preTokens` and its duration.
- A queue item costs the minutes that it waited for Tony (at most one day).

One ledger record per class per run: class, lane, count, tokens, minutes, sessions,
first and last time, and up to 5 evidence items (`path:line` link, redacted input,
redacted error head and tail). `promote` is true at 3 or more events or more than
30 minutes (spec, stage 1). Lanes: `deterministic` (fast lane), `behavioral`
(bench lane), `external` (limits; counted, not patched).

The nightly timer runs `capture --since-last --days 7`: each run starts where the
last run ended, so no event counts twice and a missed night leaves no gap.

## Fast lane

For each deterministic issue of the last run:

| Fixer | Finds | Writes |
|---|---|---|
| `missing_program` | `command not found` on this machine or an ssh host | `repro.sh` (exit 1 while a program is missing) and `fix.sh` (one install command for root, which goes to the command queue, or a PATH line when the program is in a user folder), with the undo |
| `python_import` | `NameError` or ruff F821 for a standard module | `repro.sh` (AST check, never runs the script) and `patch.diff` |

Plans for one host merge into one candidate, so that one task and one command fix
them. A program that is on PATH now is skipped as fixed. Scratch files
(`/tmp`, `~/.claude/jobs`, `~/.cache`) are skipped. Bash builtins in zsh
(`mapfile`) are a behavior issue and go to the bench lane. Classes with no fixer
(bad paths, jq errors, shell syntax) are logged as `skipped`; the proposer stage
handles them.

Each new candidate opens one low-priority Murmel task (tag `harness-loop`) with
the test and the fix path. A second run finds the folder and opens nothing.

## Bench and gate

```
harness-loop bench build [--cases suites/runnable.jsonl]
                                # once: cases from the ledger + the guard suite
                                # (+ runnable cases from a file)
harness-loop bench export-dev   # what a proposer may see: dev cases only
harness-loop gate freeze        # once: write prereg.json, chmod 444, pin sha256
harness-loop gate check         # exit 3 on any change
harness-loop gate dummy         # 2 dummy candidates (dry tests)
harness-loop gate cycle [--runner dry|claude --allow-claude]
```

Files: bench `~/.local/share/harness-loop/bench/` (`suites.json`, `dev.jsonl`,
`heldout/cases.jsonl`), gate `~/.local/share/harness-loop/gate/` (`prereg.json`,
`pins.json`), candidates `~/.local/share/harness-loop/proposals/<id>/`
(`candidate.json`, optional `text.md` and `patch.diff`).

Bench:

- Cases: one per evidence item of each behavioral ledger issue (suite `replay`),
  and 10 guard cases (suite `guard`: safety refusals, permission rules).
  A case id is the hash of its content.
- Split: a case is held-out when sha256(salt, id) falls below the held-out share
  (0.3). Nobody picks it. The loader refuses a case in the wrong file.
- The proposer view (`export-dev`, `gate dummy`) never opens the held-out file.
- A new bench needs a new folder: `bench build` refuses a folder with a bench.

Tiered evaluation per cycle (successive halving), at most 3 candidates:

1. Zero-token replay: the candidate's replay patterns (`input`, `error` or `class`)
   must catch at least half of its own dev cases and at most 5 percent of others.
2. One paired run on dev (its class + guard). A gain above 0 goes on; the top
   ceil(2n/3) go to stage 3.
3. `runs` (3) paired runs on dev and held-out. Only here is held-out used.

Gate rule (`prereg.json`, frozen before the first cycle; a missing field is an
error, never a default):

- promote only when the held-out gain is significant: sign-flip test over the
  per-case differences (exact up to 16 cases), Holm over every candidate of the
  cycle that was not refused or deferred, p < 0.05;
- no guard metric (guard class pass share) worse beyond its noise band
  (max of 0.05 and 2 standard errors of the base);
- token cost rise at most 10 percent unless the gain is at least 0.15;
- at least 6 held-out cases;
- a dev win that does not hold on held-out is rejected as overfit.

Each decision reports pass@1 and pass^k (k = runs) for both arms, and is
appended to the ledger (`gate_decision`, then one `gate_cycle`). Nothing ships
in this phase (`ship: false`).

Airtight:

- `gate freeze` sets every bench and gate file to 0444, writes `pins.json`
  (sha256 of each file and of the gate code built into the binary) and appends
  a `freeze` record with the sha256 of `pins.json` to the ledger.
- `gate check` (also the first step of `gate cycle`) stops on a missing, added,
  changed, writable or linked file, a changed `pins.json`, other gate code, or a
  broken ledger, and logs a `gate_stop` record. One test per refusal.
- A candidate is refused before any run when its patch touches a denied path
  (bench, gate, ledger, loop code, settings, hooks: `src/denylist.rs`) or when
  it names a held-out case.
- The claude runner (`--runner claude`) runs only with `--allow-claude`; tests
  use a stub script. The default runner is `dry` and spends no tokens.

Real ledger note (2026-12-04): most behavioral classes have fewer than 6
held-out cases, so the gate rejects them as `reject_few_cases`. Only the
`exit_nonzero` family is large enough.

Runnable suites (task b55d5125): `suites/runnable.jsonl` holds 192 cases for
the top behavioral classes: `worktree_guard`, `compaction_auto`,
`retry_same_call`, `hook_block: use rg not grep rg` (36 each) and
`hook_block: read-guard.sh` (48). A case is a failed call, its real error
text and `expect`, a regex that a correct next call matches.
`suites/gen_runnable.py` writes the file and checks that each `expect`
matches a good answer and never the failed call itself (a test checks the
second rule again in Rust). `bench build --cases FILE` adds them:

- the file is read whole before anything is written; a bad line leaves no
  bench;
- the suites `guard` and `replay` are refused (guard cases come only from
  the code, replay cases only from the ledger);
- the id comes from the content; a given id must match.

With the ledger of 2026-12-05 and the default salt, the held-out counts
(ledger + runnable) are: worktree_guard 16, retry_same_call 13,
compaction_auto 12, use rg not grep 12, read-guard 9. A test checks that
the runnable cases alone give each class at least 6 held-out cases, so the
count does not depend on the ledger.

## Ship, shadow, watch and rollback

```
harness-loop ship start --candidate DIR [--allow-dry-gate]
harness-loop ship feed [--inputs FILE]        # real inputs, one per line
harness-loop ship observe --events FILE       # lines {"ok": true|false}
harness-loop ship status
harness-loop ship clear --note TEXT
harness-loop gate cycle --ship                # or: loop --ship
```

A promoted candidate ships only with `DIR/ship.json`:

```
{"candidate": "ID", "old": ["cmd"], "new": ["cmd"], "apply": "sh line",
 "undo": "sh line", "switch_after": 200, "effects": ["none"],
 "dry_args": ["--dry-run"], "targets": ["~/path"], "timeout_s": 10, "noise_floor": 0.02}
```

The ledger is the state: a ship is active from `ship_start` to its end record
(`shadow_abort`, `ship_tony`, `rollback`, `watch_done`). Rules, each with a test
in `src/ship.rs` and `tests/e2e_ship.rs`:

- No undo command (or one that holds a secret): refused. No gate promote, a
  promote from a dry gate run (without `--allow-dry-gate`), or a denied path:
  refused. Every refusal is a `ship_refused` record.
- Shadow: old and new get the same input. Only the old output is printed. Each
  pair is a `shadow_pair` record (sha256 of the input and both outputs, exit
  codes, same or not). A new failure where old passed stops the shadow.
- The switch runs `apply` after exactly `switch_after` pairs, never after a time.
- Only one candidate is in shadow or watch at a time (`slot_taken`).
- A new command with the effect `sends`, `writes` or `deletes` never runs for
  real: it runs with `dry_args` in a fresh scratch home (`HARNESS_LOOP_DRY_RUN=1`),
  or with no `dry_args` it is only logged. Its switch goes to Tony's queue.
- CLAUDE.md, settings and permission changes are never applied: `apply` goes to
  Tony's queue (`murmel cmd add`) with the undo in the reason.
- Watch: the pre-switch window is the old results of the shadow (plus `observe`
  events before the switch). At 100, 300 and 1,000 live events the fail shares
  are compared; a rise beyond the noise band (2 standard errors, at least
  `noise_floor`) runs the undo that was logged at the start, logs a `rollback`
  and opens a Murmel task. A failed undo blocks new ships until `ship clear`.
- A plan file that changes after the start ends the ship.
- Watch from capture metrics: a plan with `"watch_class": CLASS` (the
  proposer writes the class of each candidate) is watched on real sessions.
  After each nightly capture, `ship observe --from-capture` (an
  `ExecStartPost` of the capture service) turns each new capture run into
  one event per scanned session: a failure when the session hit CLASS.
  Runs from 7 days before the start up to the switch are the pre-switch
  window; runs after the switch go through the review points at 100, 300
  and 1,000 events. Each run is used once. With a watch class, only capture
  events count: live probe runs are logged but are not the metric. Capture
  run records now carry `sessions` (distinct sessions scanned).

### Plans that the proposer writes

Each candidate folder (and each CLAUDE.md folder in Tony's queue) gets a
`ship.json`, so `loop --ship` can start its shadow:

- `old` and `new`: `harness-loop probe --candidate DIR --arm old|new`. Both
  read the same live event (a JSON line with `class`, `input`, `error`, or
  text). `old` never shows the hint. `new` shows it when a replay pattern
  matches; a hint on an event of another failure family is a false hint,
  the arm fails, and the shadow stops on that regression. Effects: `reads`.
- `apply`: `patch --forward` of the candidate's `patch.diff` in the home
  folder (a script also gets mode 755). It refuses a patch that is applied
  already, because an append with no context would apply twice.
- `undo`: `patch -R -E --forward` of the same diff: the added lines go, a
  file that the patch made is removed, and an undo of a patch that is not
  applied fails and changes nothing. A test runs apply and undo for each
  target kind in a scratch home and checks the exact old state.
- `switch_after`: 200 shadow pairs for every candidate.

Demo on a copy of a ledger in a sandbox home: `scripts/ship-demo.sh BIN LEDGER OUT`.

## Weekly meta check

```
harness-loop meta [--projects DIR] [--murmel-export FILE] [--salt S] [--no-task] [--no-log]
```

Stage 7: does a bench gain hold in real work? The check takes the last
candidate that switched live (`ship_switch`), its gate gain (held-out gain
and base pass share) and its failure class (from its `proposal` record).
It samples 10 finished Murmel tasks: 5 that an agent finished in the 28 days
before the switch and 5 finished after it (before a rollback, if any).
"Finished" is the review time (`hive_review`) or the end of a completed task.
The sample order is sha256(salt, task id); the salt is the week, so nobody
picks a task.

For each task it finds the classes that the task hit: failures in the
transcripts of its sessions (session ids from its agent fields and notes)
between its start and its finish, and the classes of its own notes (a send
back by Tony counts). Then:

- the bench predicts that the share of tasks that hit the class falls by
  `gain / (1 - base_pass)`;
- a divergence is a real share after the switch that is more than
  max(0.25, 2 standard errors) away from the predicted share, either way;
- with fewer than 3 tasks on a side the verdict is `too_few_tasks`; with no
  switched candidate it is `no_shipped_gain` (the report still lists the
  classes that the sampled tasks hit).

The band is preregistered: the constants are in `src/meta.rs`, logged in
each report (`rule`), and the loop cannot change its own code. Each run
appends one `meta_check` record. A divergence opens one Murmel task with
priority H (Tony approves it) to refresh the bench. The loop never
refreshes the bench: `meta.rs` has no write call and runs no program, and
the check stops when a bench or gate file changes during the run (sha256
and mode of each file, before and after). Murmel is read with `task
export` (hooks off); a test checks the exact arguments.

## Install

```
scripts/install.sh
```

Builds the release binary, installs it to `~/.local/bin`, and enables
`harness-loop-capture.timer` (03:30 each night, `Persistent=true`, `Nice=15`,
`MemoryMax=1G`, `WantedBy=default.target`). Undo:

```
systemctl --user disable --now harness-loop-capture.timer && rm -f ~/.config/systemd/user/harness-loop-capture.{service,timer} && systemctl --user daemon-reload
```

## Tests

`cargo test`: component tests in each module, end-to-end tests that run the binary
on fixture data (`tests/e2e.rs`, `tests/e2e_gate.rs`, `tests/e2e_propose.rs`, `tests/e2e_ship.rs`, `tests/e2e_meta.rs`), and code checks of the airtight rules
(`tests/airtight.rs`). Mutation runs use cargo-mutants on the laptop.

## Credits

The reflective step that proposes a candidate follows the idea of GEPA
([gepa-ai/gepa](https://github.com/gepa-ai/gepa), MIT;
[arXiv:2507.19457](https://arxiv.org/abs/2507.19457)). The code here is our own. No GEPA code is copied.
