// SPDX-License-Identifier: MIT OR Apache-2.0
//! The built binary on real command lines: every subcommand's `--help`, and `attest init`/`attest id`
//! with the LEZ network profile given as `--network FILE` (before the subcommand) and as
//! `LEZ_BRIDGE_NETWORK`, beside attest's own `--network sepolia|mainnet`. clap used to panic on these
//! ("Mismatch between definition and access of `network`") when the profile flag was global. Nothing
//! here reaches a chain: the profile does not exist, or the wallet home is empty.

use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_lez-bridge");
const A: &str = "E4ZJuR5AA7Zf1exBDA6zmdrAoBCw2jX7gSUR696LSpNv";

fn scratch(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("lez-bridge-cli-args-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn run(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut c = Command::new(BIN);
    c.args(args).env_remove("LEZ_BRIDGE_NETWORK").env_remove("LEZ_BRIDGE_SEQUENCER").env("LEE_WALLET_PASSWORD", "");
    for (k, v) in envs {
        c.env(k, v);
    }
    c.output().unwrap()
}

fn no_panic(o: &Output, what: &str) -> String {
    let err = String::from_utf8_lossy(&o.stderr).into_owned();
    assert!(!err.contains("panicked") && !err.contains("Mismatch between definition and access"), "{what}: {err}");
    assert_ne!(o.status.code(), Some(101), "{what}: exit 101 (a panic): {err}");
    err
}

fn subcommands(help: &str) -> Vec<String> {
    help.lines()
        .skip_while(|l| !l.starts_with("Commands:"))
        .skip(1)
        .take_while(|l| l.starts_with("  "))
        .filter_map(|l| l.split_whitespace().next().map(str::to_owned))
        .filter(|s| s != "help")
        .collect()
}

#[test]
fn every_subcommands_help_runs() {
    let top = run(&["--help"], &[]);
    assert!(top.status.success());
    let subs = subcommands(&String::from_utf8_lossy(&top.stdout));
    assert!(subs.iter().any(|s| s == "attest") && subs.len() > 20, "{subs:?}");
    for s in &subs {
        if s == "wallet" {
            continue; // passes everything to the LEZ wallet's own parser
        }
        let o = run(&[s, "--help"], &[]);
        no_panic(&o, s);
        assert!(o.status.success(), "{s} --help");
    }
    let o = run(&["attest", "--help"], &[]);
    for s in subcommands(&String::from_utf8_lossy(&o.stdout)) {
        let o = run(&["attest", &s, "--help"], &[]);
        no_panic(&o, &format!("attest {s}"));
        assert!(o.status.success(), "attest {s} --help");
    }
}

#[test]
fn attest_with_both_networks_reaches_the_program() {
    let d = scratch("attest");
    let missing = d.join("no-such-profile.json");
    let missing = missing.to_str().unwrap();
    let init = ["attest", "init", "--program", A, "--from", A, "--network", "sepolia", "--checkpoint", "finalized"];
    let id = ["attest", "id", "--program", A, "--network", "sepolia", "--checkpoint", "finalized"];
    for argv in [&init[..], &id[..]] {
        // the profile as an env var and as the top-level flag: parsed, then the missing file is the error
        let e = no_panic(&run(argv, &[("LEZ_BRIDGE_NETWORK", missing), ("LEE_WALLET_HOME_DIR", d.to_str().unwrap())]), "env profile");
        assert!(e.contains("no-such-profile.json"), "{e}");
        let mut v = vec!["--network", missing];
        v.extend_from_slice(argv);
        let e = no_panic(&run(&v, &[("LEE_WALLET_HOME_DIR", d.to_str().unwrap())]), "--network profile");
        assert!(e.contains("no-such-profile.json"), "{e}");
    }
    // no profile, an empty wallet home: past the parser, stopped for want of a wallet
    let o = run(&init, &[("LEE_WALLET_HOME_DIR", d.to_str().unwrap())]);
    no_panic(&o, "attest init, no profile");
    assert!(!o.status.success());
    let _ = std::fs::remove_dir_all(&d);
}
