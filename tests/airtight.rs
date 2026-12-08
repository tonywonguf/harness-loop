//! Airtight rules that a code check can prove.

use std::fs;
use std::path::Path;

fn src(name: &str) -> String {
    fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(name)).unwrap()
}

/// Transcripts hold private text: no network crate may enter the build.
#[test]
fn no_network_crate_in_the_build() {
    let lock =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.lock")).unwrap();
    let names: Vec<&str> = lock
        .lines()
        .filter_map(|l| l.strip_prefix("name = \""))
        .map(|l| l.trim_end_matches('"'))
        .collect();
    assert!(names.contains(&"serde_json"), "Cargo.lock was not parsed");
    for bad in [
        "reqwest",
        "hyper",
        "ureq",
        "curl",
        "isahc",
        "surf",
        "tokio",
        "native-tls",
        "rustls",
        "openssl",
        "attohttpc",
        "minreq",
        "h2",
        "http",
        "socket2",
        "mio",
        "async-std",
    ] {
        assert!(
            !names.contains(&bad),
            "network crate {bad} is in Cargo.lock"
        );
    }
}

#[test]
fn no_socket_code() {
    for f in fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("src"))
        .unwrap()
        .flatten()
    {
        let text = fs::read_to_string(f.path()).unwrap();
        for bad in ["std::net", "TcpStream", "UdpSocket", "UnixStream"] {
            assert!(!text.contains(bad), "{} uses {bad}", f.path().display());
        }
    }
}

/// Capture is read only: the modules that read sources have no write call.
#[test]
fn capture_modules_have_no_write_call() {
    for name in ["capture.rs", "transcript.rs", "sources.rs", "classify.rs"] {
        let text = src(name);
        let code = text.split("#[cfg(test)]").next().unwrap();
        for bad in [
            "OpenOptions",
            "fs::write",
            "File::create",
            "remove_file",
            "rename(",
            "set_permissions",
            "create_dir",
        ] {
            assert!(!code.contains(bad), "{name} has {bad} outside its tests");
        }
    }
}

/// The fast lane writes only inside the candidates folder and never runs
/// a fix: no call that runs fix.sh or applies a patch.
#[test]
fn fast_lane_never_applies() {
    let text = src("fastlane.rs");
    let code = text.split("#[cfg(test)]").next().unwrap();
    for bad in ["\"patch\"", "\"git\"", "apply", "fix.sh\")"] {
        assert!(
            !code.contains(&format!("Command::new({bad}")),
            "fastlane.rs runs {bad}"
        );
    }
    assert!(!code.contains("Command::new(\"sudo\")"));
    // every fs::write in the fast lane goes through `dir` (the candidate folder)
    for l in code.lines().filter(|l| l.contains("fs::write(")) {
        assert!(
            l.contains("dir.join") || l.contains("meta_path"),
            "write outside the candidate folder: {l}"
        );
    }
}

fn code_of(name: &str) -> String {
    src(name).split("#[cfg(test)]").next().unwrap().to_string()
}

/// The gate modules write only where they must: the bench files in
/// `bench::build`, `pins.json` in `pins::freeze`, dummy candidates in
/// `cycle::write_dummies`. The gate rule and the statistics write nothing.
#[test]
fn gate_modules_write_only_known_files() {
    for name in ["gate.rs", "stats.rs"] {
        let code = code_of(name);
        for bad in [
            "fs::write",
            "OpenOptions",
            "File::create",
            "set_permissions",
            "remove_file",
            "rename(",
        ] {
            assert!(!code.contains(bad), "{name} has {bad}");
        }
    }
    let allowed: &[(&str, &[&str])] = &[
        (
            "bench.rs",
            &["dev_path(dir)", "heldout_path(dir)", "suites_path(dir)"],
        ),
        ("pins.rs", &["pins_path"]),
        ("cycle.rs", &["d.join("]),
    ];
    for (name, ok) in allowed {
        let code = code_of(name);
        let lines: Vec<&str> = code.lines().collect();
        for (i, l) in lines.iter().enumerate() {
            if l.contains("fs::write(") {
                // rustfmt may put the target on the next line
                let both = format!("{l}{}", lines.get(i + 1).unwrap_or(&""));
                assert!(
                    ok.iter().any(|o| both.contains(o)),
                    "{name}: write outside its files: {l}"
                );
            }
        }
        for bad in ["OpenOptions", "File::create", "remove_file", "rename("] {
            assert!(!code.contains(bad), "{name} has {bad}");
        }
    }
}

/// The only mode the gate code sets is 0o444 (read only).
#[test]
fn gate_code_sets_only_read_only_modes() {
    for name in ["bench.rs", "cycle.rs", "gate.rs", "pins.rs", "stats.rs"] {
        let code = code_of(name);
        for (i, _) in code.match_indices("from_mode(") {
            let arg = &code[i + "from_mode(".len()..i + "from_mode(".len() + 5];
            assert_eq!(arg, "0o444", "{name} sets mode {arg}");
        }
    }
}

/// The claude runner checks its flag before it runs anything, and the
/// command line builds it only behind --allow-claude.
#[test]
fn claude_runs_only_behind_the_flag() {
    let code = code_of("cycle.rs");
    let run = code.split("impl Runner for ClaudeRunner").nth(1).unwrap();
    let check = run.find("if !self.allowed").expect("flag check");
    let spawn = run.find("Command::new").expect("spawn");
    assert!(check < spawn, "the flag check must come before the spawn");
    let main = src("main.rs");
    assert!(main.contains("\"claude\" if allow =>"));
    assert_eq!(main.matches("ClaudeRunner {").count(), 1);
}

/// The held-out file is read in one place only: the gate loader.
#[test]
fn heldout_is_read_only_by_the_gate_loader() {
    let code = code_of("bench.rs");
    let uses: Vec<_> = code.match_indices("heldout_path(dir)").collect();
    // build (exists check + write) and load_for_gate
    assert_eq!(uses.len(), 3, "heldout_path(dir) uses: {}", uses.len());
    let view = code
        .split("pub fn proposer_view")
        .nth(1)
        .unwrap()
        .split("\n}\n")
        .next()
        .unwrap();
    assert!(
        !view.contains("heldout"),
        "proposer_view touches the held-out split"
    );
    for name in ["cycle.rs", "main.rs"] {
        let c = code_of(name);
        assert!(
            !c.contains("heldout_path"),
            "{name} opens the held-out file"
        );
    }
}

/// The proposer never touches the held-out split: no held-out path, no
/// gate loader, no held-out split value, in the proposer or its command.
#[test]
fn proposer_never_reads_the_heldout_split() {
    // the dry runner knob `effect_heldout` is a number the proposer writes,
    // not a read of the split
    let code = code_of("propose.rs").replace("effect_heldout", "");
    for bad in ["heldout", "load_for_gate", "Split::Heldout", "Bench {"] {
        assert!(!code.contains(bad), "propose.rs uses {bad}");
    }
    let main = src("main.rs");
    let prop = main
        .split("fn run_propose")
        .nth(1)
        .unwrap()
        .split("\n}\n")
        .next()
        .unwrap();
    assert!(prop.contains("bench::proposer_view"));
    assert!(!prop.contains("load_for_gate") && !prop.contains("heldout"));
}

/// The proposer never applies a patch: it runs no patch, git or shell
/// program, sets no file mode, deletes nothing, and writes only inside the
/// candidate folder (`d.join`).
#[test]
fn proposer_never_applies() {
    let code = code_of("propose.rs");
    for bad in [
        "Command::new(\"patch\"",
        "Command::new(\"git\"",
        "Command::new(\"sh\"",
        "Command::new(\"bash\"",
        "Command::new(\"sudo\"",
        "set_permissions",
        "remove_file",
        "remove_dir",
        "rename(",
        "OpenOptions",
        "File::create",
    ] {
        assert!(!code.contains(bad), "propose.rs has {bad}");
    }
    assert_eq!(
        code.matches("Command::new(").count(),
        1,
        "only the claude model spawns"
    );
    for l in code.lines().filter(|l| l.contains("fs::write(")) {
        assert!(
            l.contains("fs::write(d.join("),
            "write outside the candidate folder: {l}"
        );
    }
    // the denylist check comes before the first write in `place`
    let place = code.split("pub fn place(").nth(1).unwrap();
    let check = place.find("denylist::check_patch").expect("denylist check");
    let write = place.find("fs::create_dir_all").expect("write");
    assert!(check < write);
    // the command line never runs the queued patch: it only hands it to murmel
    let main = src("main.rs");
    assert!(!main.contains("Command::new(\"patch\""));
    assert!(main.contains("(true, Some(cmd)) = (p.queue, &oc.command)"));
}

/// The claude model checks its flag before it spawns, and the command line
/// builds it only behind --allow-claude.
#[test]
fn claude_model_runs_only_behind_the_flag() {
    let code = code_of("propose.rs");
    let run = code.split("impl Model for ClaudeModel").nth(1).unwrap();
    let check = run.find("if !self.allowed").expect("flag check");
    let spawn = run.find("Command::new").expect("spawn");
    assert!(check < spawn);
    let args = code.split("pub fn args(").nth(1).unwrap();
    assert!(args.contains("\"--strict-mcp-config\"") && args.contains("\"--tools\""));
    let main = src("main.rs");
    assert!(main.contains("\"claude\" if allow => Box::new(propose::ClaudeModel {"));
    assert_eq!(main.matches("propose::ClaudeModel {").count(), 1);
}

/// The ship module never uses sudo, never accepts or approves a Murmel
/// task, never pushes, and never sends: commands for Tony go to the queue.
#[test]
fn ship_module_has_no_sudo_send_or_approval() {
    for name in ["ship.rs", "watch.rs"] {
        let text = src(name);
        let code = text.split("#[cfg(test)]").next().unwrap();
        for bad in [
            "sudo",
            "\"approve\"",
            "\"accept\"",
            "\"push\"",
            "\"send\"",
            "curl",
            "remove_file",
        ] {
            assert!(!code.contains(bad), "{name} has {bad}");
        }
    }
    // the switch of a candidate with side effects and every CLAUDE.md or
    // settings change goes through the command queue
    let ship = src("ship.rs");
    assert!(ship.contains("[\"cmd\", \"add\", cmd, \"--why\", why]"));
}

/// The meta check is read only on Murmel, the bench and the gate, and it
/// never refreshes the bench: meta.rs has no write call and runs no
/// program; `cmd_meta` writes only one ledger record and runs only
/// `task export` (read only) and one `murmel add` for the approval task.
#[test]
fn meta_check_is_read_only_and_never_refreshes_the_bench() {
    let code = code_of("meta.rs");
    for bad in [
        "OpenOptions",
        "fs::write",
        "File::create",
        "remove_",
        "rename(",
        "set_permissions",
        "create_dir",
        "Command::new",
        "ledger::append",
        "bench::build",
        "freeze",
    ] {
        assert!(!code.contains(bad), "meta.rs has {bad}");
    }
    let main = src("main.rs");
    let body = main
        .split("fn cmd_meta(")
        .nth(1)
        .unwrap()
        .split("\nfn ")
        .next()
        .unwrap();
    for bad in [
        "fs::write",
        "File::create",
        "OpenOptions",
        "remove_",
        "set_permissions",
        "create_dir",
        "bench::build",
        "pins::freeze",
        "\"modify\"",
        "\"done\"",
        "\"approve\"",
        "\"accept\"",
    ] {
        assert!(!body.contains(bad), "cmd_meta has {bad}");
    }
    assert_eq!(body.matches("Command::new(").count(), 1);
    assert!(body.contains("Command::new(&murmel_bin).args(&args)"));
    assert!(body.contains("meta::approval_task_args("));
    assert_eq!(body.matches("ledger::append(").count(), 1);
    assert!(body.contains("\"export\""));
}

/// The shadow probe only reads: no write call, no program run.
#[test]
fn probe_only_reads() {
    let code = code_of("probe.rs");
    for bad in [
        "OpenOptions",
        "fs::",
        "File::create",
        "Command::new",
        "set_permissions",
        "ledger::",
    ] {
        assert!(!code.contains(bad), "probe.rs has {bad}");
    }
}
