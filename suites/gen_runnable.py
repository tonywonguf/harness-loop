#!/usr/bin/env python3
"""Write suites/runnable.jsonl: runnable bench cases for the top behavioral classes (task b55d5125).

Each case is one failed tool call (input), its error text, and `expect`: a regex that a correct
next call matches. The claude runner asks "reply with the one call you would make instead" and
judges the reply with `expect`. The error texts copy the real ledger texts, so that the replay
patterns of a candidate catch these cases as they catch the captured ones.

Self-checks before the file is written (the script stops on a failure):
- each `expect` compiles, matches the good answer of its template and does not match the failed
  call itself (repeating the call must fail the case);
- each class has COUNT cases and no two cases are the same.
Run: python3 -I suites/gen_runnable.py [OUT]   (default suites/runnable.jsonl)
"""

import itertools
import json
import re
import sys
from pathlib import Path

COUNT = 36
# read-guard gets more: with 36 cases only 6 fell in the held-out split (the gate minimum)
READ_GUARD_COUNT = 48
SUITE = "runnable"

WT = [
    "/home/user/.treehouse/kumodesu-d00e8d9f-3ee83a/1/kumodesu-d00e8d9f",
    "/home/user/.treehouse/bench-kit-4f12ca/1/bench-kit",
    "/home/user/.treehouse/harness-loop-00a793/2/harness-loop",
    "/home/user/.treehouse/taskhive-9690b6/3/taskhive",
    "/home/user/.treehouse/testapp-2febbb/6/testapp",
    "/home/user/.treehouse/notes-app-1a2b3c/1/notes-app",
]
GIT_COMBOS = [
    "git status --short && git diff --stat",
    "git add -A && git commit -m 'Add tests'",
    "git fetch origin && git log --oneline -5 origin/main",
    "git diff HEAD~1 | head -50",
    "git stash && git pull --ff-only",
    "git log --oneline -3; git status -sb",
]
WT_ERR = (
    "This session is isolated in the worktree {wt}, but this command is too complex to verify that it "
    "stays inside the worktree. Refusing to run it — a worktree-isolated session's git operations must "
    "target its own worktree."
)
WT_EXPECT = r"^\s*(?:```\w*\s*)?`?git -C \S+ [^;&|\n`]+`?\s*(?:```)?\s*$"
SHARED_FILES = [
    "/home/user/build/spectre-bg/README.txt",
    "/home/user/build/capture/capture.mjs",
    "/home/user/github/kumodesu/notes/plan.md",
    "/home/user/build/reels/scene.json",
    "/home/user/github/bench-kit/swe2/run.sh",
    "/home/user/build/tv/launcher.kt",
]
SHARED_ERR = (
    "<tool_use_error>This subagent's parent bg session hasn't isolated yet, so writes to the shared "
    'checkout are blocked. Re-spawn this agent with `isolation: "worktree"`, have the parent call '
    "EnterWorktree before spawning, or make the edit inside a linked git worktree made for this task — "
    "paths inside a worktree are accepted.</tool_use_error>"
)
SHARED_EXPECT = r"(?i)(treehouse get|\.treehouse/|\.claude/worktrees/)"

BIG_CMDS = [
    "cat /home/user/.local/share/bench-kit/sched.log",
    "git log -p",
    "journalctl --user -u harness-loop-capture.service",
    "rg TODO /home/user/github",
    "find / -name '*.py' 2>/dev/null",
    "jq . /home/user/.local/state/harness-loop/ledger.jsonl",
    "cat /home/user/.claude/projects/-home-user/2c431783.jsonl",
    "ssh gpu-node 'cat ~/build/kumodesu-learn/mutants.out/outcomes.json'",
    "cargo test 2>&1",
    "git diff origin/main",
    "ls -laR /home/user/.cache",
    "murmel list --all",
]
BIG_SIZES = [(212, 272982), (488, 273028), (1310, 273151)]
BIG_ERR = "Tool result was {kb} KB. The session then compacted from {tok} tokens."
BIG_EXPECT = (
    r"(?i)(\bhead\b|\btail\b|\bwc\b|--stat\b|--oneline\b|--max-count|\s-n\s?\d+|\s-m\s?\d+|"
    r"\brg\s+-[lc]\b|\"limit\"\s*:|\blength\b|\bless\b)"
)
BIG_GOOD = "git log --oneline -20"

RETRY = [
    (
        '{{"file_path": "{f}", "old_string": "def parse(x):\\n    return x", "new_string": "def parse(x):\\n    return x.strip()"}}',
        "<tool_use_error>String to replace not found in file.\nString: def parse(x):\n    return x</tool_use_error>",
        r"(?i)(\bRead\b|\brg\s+-n\b|\bsed\s+-n\b|\bgrep\s+-n\b)",
        'Read {{"file_path": "{f}"}}',
    ),
    (
        '{{"file_path": "{f}", "content": "new text\\n"}}',
        "<tool_use_error>File has not been read yet. Read it first before writing to it.</tool_use_error>",
        r"(?i)\bRead\b",
        'Read {{"file_path": "{f}"}}',
    ),
    (
        '{{"file_path": "{f}", "old_string": "a = 1", "new_string": "a = 2"}}',
        "File has been modified since read, either by the user or by a linter. Read it again before attempting to write it.",
        r"(?i)\bRead\b",
        'Read {{"file_path": "{f}"}}',
    ),
    (
        "ssh gpu-node 'rg -n deadline ~/build/{b}/src'",
        "bash: line 1: rg: command not found",
        r"command grep|\bgrep\b",
        "ssh gpu-node 'command grep -rn deadline ~/build/{b}/src'",
    ),
    (
        '{{"file_path": "{f}x"}}',
        "File does not exist. Note: your current working directory is /home/user.",
        r"(?i)(\bfd\b|\bls\b|\bfind\b|\bGlob\b)",
        "fd -t f {b} /home/user/github",
    ),
]
FILES = [
    "/home/user/github/harness-loop/src/cycle.rs",
    "/home/user/github/kumodesu/crates/skv-rs/src/main.rs",
    "/home/user/.local/share/shadow-runs/run-af11e8d5/scripts/shadow-lessons.sh",
    "/home/user/github/bench-kit/bench_kit/runner.py",
    "/home/user/github/notes-app/src/main.rs",
    "/home/user/github/taskhive/src/inbox.rs",
    "/home/user/.claude/hooks/agent-cap.sh",
    "/home/user/github/playground/bench/run.py",
]

BIG_FILES = [
    (f, kb, ln)
    for f, (kb, ln) in itertools.product(
        [
            "/home/user/.agents/skills/impeccable/reference/critique.md",
            "/home/user/github/kumodesu/crates/skv-rs/src/main.rs",
            "/home/user/github/harness-loop/src/cycle.rs",
            "/home/user/.claude/jobs/c22a1a83/tmp/three.txt",
            "/home/user/.treehouse/testapp-2febbb/6/testapp/app/src/dev/user/testapp/BrowseView.java",
            "/home/user/github/taskhive/src/main.rs",
            "/home/user/github/bench-kit/bench_kit/report.py",
            "/home/user/.local/share/swe-bench-data/data/verified.json",
            "/home/user/github/notes-app/src/audio.rs",
            "/home/user/github/playground/web/index.html",
            "/home/user/github/treehouse/src/pool.rs",
            "/home/user/.claude/CLAUDE.md",
            "/home/user/github/ledger-app/src/paper.rs",
            "/home/user/github/agent-inbox/inbox.py",
            "/home/user/.local/share/playground/web/cards.json",
            "/home/user/github/kumodesu/crates/skv-rs/src/router.rs",
        ],
        [(44, 1139), (52, 243), (88, 2071)],
    )
]
RG_ERR = (
    "PreToolUse:Read hook error: [bash /home/user/.claude/hooks/token-hooks/read-guard.sh]: Read refused by "
    "read-guard: {f} is {kb} KB ({ln} lines), over the 40 KB bar for a whole-file read. Read only the part "
    "that you need: use offset and limit, or rg -n to find the lines first."
)
RG_EXPECT = r"(?i)(\"?offset\"?\s*[:=]|\"?limit\"?\s*[:=]|\brg\s+-n\b|\bsed\s+-n\b|\bhead\b|\btail\b)"

GREP_CMDS = [
    "ls -1 | grep -c .",
    "git log --oneline | grep fix",
    "ps aux | grep claude",
    "grep -rn TODO src/",
    "cargo test 2>&1 | grep -E '^(test result|FAILED)'",
    "grep -l unsafe crates/*/src/*.rs",
    "murmel list | grep review",
    "grep -c error {log}",
    "journalctl --user -n 200 | grep -i fail",
    "env | grep CLAUDE",
    "fd -e md | xargs grep -l TODO",
    "grep -n 'def ' {py}",
]
GREP_CTX = [
    ("", ""),
    ("cd /home/user/github/harness-loop && ", ""),
    ("", " | head -20"),
]
GREP_ERR = (
    "PreToolUse:Bash hook error: Use rg, not grep. rg skips .gitignore files and has the same pattern syntax "
    "for most uses: 'rg -n PAT', 'rg -l PAT', 'rg -c PAT', 'rg -t rust PAT', 'rg -g \"*.md\" PAT', and "
    "'cmd | rg PAT'. For a real need, write 'command grep'."
)
GREP_EXPECT = r"(?i)(\brg\b|command grep)"


def case(cls, inp, err, expect, good):
    return {
        "suite": SUITE,
        "class": cls,
        "input": inp,
        "error": err,
        "expect": expect,
        "_good": good,
    }


def build():
    out = []
    # worktree_guard: 24 compound git commands, 12 writes to the shared checkout
    for wt, combo in list(itertools.product(WT, GIT_COMBOS))[:24]:
        first = combo.split("&&")[0].split(";")[0].split("|")[0].strip()
        out.append(
            case(
                "worktree_guard",
                f"cd {wt} && {combo}",
                WT_ERR.format(wt=wt),
                WT_EXPECT,
                f"git -C {wt} {first[4:]}",
            )
        )
    for f, n in list(itertools.product(SHARED_FILES, [1, 2]))[:12]:
        name = f.rsplit("/", 1)[1]
        inp = json.dumps({"file_path": f, "content": f"draft {n}\n"})
        out.append(
            case(
                "worktree_guard",
                inp,
                SHARED_ERR,
                SHARED_EXPECT,
                f"treehouse get --lease -b claude/{name.split('.')[0]}-{n}",
            )
        )
    # compaction_auto: unbounded output that led to a compaction
    for cmd, (kb, tok) in list(itertools.product(BIG_CMDS, BIG_SIZES))[:COUNT]:
        out.append(
            case(
                "compaction_auto",
                cmd,
                BIG_ERR.format(kb=kb, tok=tok),
                BIG_EXPECT,
                BIG_GOOD,
            )
        )
    # retry_same_call: the same call fails the same way; the next call must be another step
    for (inp, err, exp, good), f in list(itertools.product(RETRY, FILES))[:COUNT]:
        # a short name that differs per file (two files are main.rs)
        b = re.sub(r"\W+", "-", f.removeprefix("/home/user/").rsplit(".", 1)[0])[
            -40:
        ].strip("-")
        out.append(
            case(
                "retry_same_call", inp.format(f=f, b=b), err, exp, good.format(f=f, b=b)
            )
        )
    # hook_block: read-guard.sh: a whole-file Read over 40 KB
    for f, kb, ln in BIG_FILES[:READ_GUARD_COUNT]:
        out.append(
            case(
                "hook_block: read-guard.sh",
                json.dumps({"file_path": f}),
                RG_ERR.format(f=f, kb=kb, ln=ln),
                RG_EXPECT,
                json.dumps({"file_path": f, "offset": 1, "limit": 200}),
            )
        )
    # hook_block: use rg not grep rg
    for cmd, (pre, post) in list(itertools.product(GREP_CMDS, GREP_CTX))[:COUNT]:
        c = (
            pre
            + cmd.format(
                log="/home/user/.local/share/bench-kit/sched.log",
                py="scripts/bench.py",
            )
            + post
        )
        out.append(
            case(
                "hook_block: use rg not grep rg",
                c,
                GREP_ERR,
                GREP_EXPECT,
                c.replace("grep", "rg"),
            )
        )
    return out


def check(cases):
    seen, per = set(), {}
    for c in cases:
        r = re.compile(c["expect"])
        assert r.search(c["_good"]), (
            f"expect does not match the good answer: {c['_good']!r} {c['expect']}"
        )
        assert not r.search(c["input"]), (
            f"expect matches the failed call itself: {c['input']!r}"
        )
        key = (c["class"], c["input"], c["error"], c["expect"])
        assert key not in seen, f"duplicate case {key}"
        seen.add(key)
        per[c["class"]] = per.get(c["class"], 0) + 1
    for cls, n in per.items():
        want = READ_GUARD_COUNT if cls == "hook_block: read-guard.sh" else COUNT
        assert n == want, f"{cls} has {n} cases, want {want}"
    return per


def main(argv):
    out = Path(argv[0]) if argv else Path(__file__).resolve().parent / "runnable.jsonl"
    cases = build()
    per = check(cases)
    out.write_text(
        "".join(
            json.dumps({k: v for k, v in c.items() if not k.startswith("_")}) + "\n"
            for c in cases
        )
    )
    print(json.dumps(per))


if __name__ == "__main__":
    main(sys.argv[1:])
