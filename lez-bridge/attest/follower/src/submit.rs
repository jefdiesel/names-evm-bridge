// SPDX-License-Identifier: MIT OR Apache-2.0
//! Sends through the `lez-bridge` CLI of this branch (LEZ v0.4.1): `[--network F] attest
//! update-public …` and `attest close-job …`. The CLI fetches the update SSZ from `--beacon`,
//! verifies it natively with the program's own code, simulates the transaction and only then sends
//! it; a refusal carries the program's `RFP021-Enn` code, and a transaction over LEZ's cycle cap
//! ("exceeded its cycle budget") is refused by the simulation and not sent. The network profile
//! goes before the subcommand (the CLI's `--network` is not global); without one, a
//! `LEZ_BRIDGE_NETWORK` the follower inherited is cleared so the CLI never picks up a stray profile.
//! The wallet's password reaches the CLI through its environment, read from a mode-600 file or
//! inherited: never on any command line. Each run's output is kept in `<state>/runs/`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::engine::{Fail, Sent, Submitter};

pub struct Cli {
    pub cli: PathBuf,
    pub program: String,
    pub instance: String,
    pub operator: String,
    /// Beacon APIs, tried in order for each send (review finding 5); the one that last worked goes
    /// first. Passed as `--beacon` (this CLI has no environment variable for it), so the config
    /// refuses a URL that could carry a key (finding 6: it would show in `ps`).
    pub beacons: Vec<String>,
    /// The LEZ network profile, given to every CLI run as `--network F` before the subcommand.
    pub network: Option<PathBuf>,
    pub beacon_at: usize,
    pub sequencer: String,
    pub wallet_dir: PathBuf,
    /// The wallet password, if a file gave one (else the CLI inherits `LEE_WALLET_PASSWORD`).
    pub password: Option<String>,
    pub committees: PathBuf,
    pub runs: PathBuf,
    pub tmp: PathBuf,
    pub timeout: Duration,
    /// Signals received: a running send is left to finish on the first, killed on the second.
    pub signals: Arc<AtomicUsize>,
    /// The follower's lock file, given to each CLI as its stdin so the CLI holds the lock too.
    pub lock: Option<std::fs::File>,
}

/// What a CLI run's output says. `code`: the first `RFP021-Enn` tag in it.
pub fn read_output(text: &str, ok: bool) -> Result<Sent, Fail> {
    let signers = text.lines().rev().find_map(|l| l.split_once("/512 signers").and_then(|(n, _)| n.rsplit(' ').next()?.trim().parse::<u16>().ok()));
    let line_val = |prefix: &str| text.lines().rev().find_map(|l| l.strip_prefix(prefix).map(|r| r.trim().to_owned()));
    if let Some(block) = line_val("applied in block") {
        let block = block.split_whitespace().next().and_then(|b| b.parse().ok());
        let tx = text.lines().rev().find_map(|l| l.strip_prefix("tx ").filter(|h| h.len() == 64 && h.bytes().all(|c| c.is_ascii_hexdigit())).map(str::to_owned));
        let fee = text.lines().rev().find_map(|l| l.split("charged: fee ").nth(1).and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next()).and_then(|n| n.parse().ok()));
        return Ok(Sent::Applied { tx, block, fee });
    }
    if let Some(l) = text.lines().find(|l| l.contains("but reverted")) {
        let block = l.split("included in block ").nth(1).and_then(|r| r.split_whitespace().next()).and_then(|b| b.parse().ok());
        let tx = l.split_whitespace().find(|w| w.len() == 64 && w.bytes().all(|c| c.is_ascii_hexdigit())).map(str::to_owned);
        return Ok(Sent::Reverted { tx, block });
    }
    if let Some(l) = text.lines().rev().find(|l| l.contains("exceeded its cycle budget")) {
        // LEZ's per-transaction cycle cap (lee state_machine: "Execution exceeded its cycle budget of
        // N cycles"): the simulation refused it, nothing was sent.
        return Ok(Sent::OverCap { signers, why: crate::sources::redact_text(l.trim()).chars().take(300).collect() });
    }
    if let Some(l) = text.lines().rev().find(|l| l.contains("no job 0x") && l.contains("nothing sent")) {
        return Ok(Sent::Refused { code: None, why: format!("no job: {}", l.trim().chars().take(200).collect::<String>()) });
    }
    let code = text.find("RFP021-E").map(|i| text[i..i + 10.min(text.len() - i)].to_owned()).filter(|c| c.len() == 10);
    let why = crate::sources::redact_text(text.lines().rev().find(|l| l.contains("RFP021-E") || l.contains("Error") || l.contains("error")).unwrap_or("").trim()).chars().take(300).collect::<String>();
    if code.is_some() {
        return Ok(Sent::Refused { code, why });
    }
    if text.contains("not after the store") {
        return Ok(Sent::Refused { code: None, why: format!("not newer: {why}") });
    }
    if ok {
        return Err(Fail::new("the CLI finished without applying anything and without a refusal code"));
    }
    Err(Fail::new(format!("the CLI failed: {}", if why.is_empty() { "no error line (see its run log)" } else { &why })))
}

impl Cli {
    /// One send, trying each beacon API in turn while a run fails before it submitted anything
    /// (a transport or HTTP failure fetching the update); an answer about the update itself
    /// (applied, refused, reverted) is final.
    fn run(&mut self, name: &str, extra: &[&str]) -> Result<Sent, Fail> {
        let n = self.beacons.len().max(1);
        let mut last = Fail::new("no beacon API configured");
        for k in 0..n {
            let at = (self.beacon_at + k) % n;
            let (out, submitted) = self.run_once(name, extra, self.beacons.get(at).map_or("", String::as_str))?;
            match out {
                Err(f) if !submitted && self.signals.load(Ordering::SeqCst) == 0 => last = f,
                other => {
                    if other.is_ok() {
                        self.beacon_at = at;
                    }
                    return other;
                }
            }
        }
        Err(last)
    }

    /// `lez-bridge [--network F] attest update-public --program … --instance … --from … --beacon B
    /// --committees DIR <extra>`.
    fn update_args(&self, beacon: &str, extra: &[&str]) -> Vec<String> {
        let mut a: Vec<String> = ["attest", "update-public", "--program", &self.program, "--instance", &self.instance, "--from", &self.operator, "--beacon", beacon].iter().map(|s| (*s).to_owned()).collect();
        a.push("--committees".into());
        a.push(self.committees.display().to_string());
        a.extend(extra.iter().map(|s| (*s).to_owned()));
        a
    }

    /// Returns the outcome and whether the run got as far as submitting a transaction.
    fn run_once(&self, name: &str, extra: &[&str], beacon: &str) -> Result<(Result<Sent, Fail>, bool), Fail> {
        let args = self.update_args(beacon, extra);
        self.run_args(name, &args)
    }

    /// One CLI run with `args` after the global flags.
    fn run_args(&self, name: &str, args: &[String]) -> Result<(Result<Sent, Fail>, bool), Fail> {
        std::fs::create_dir_all(&self.runs).map_err(|e| Fail::new(e.to_string()))?;
        std::fs::create_dir_all(&self.tmp).map_err(|e| Fail::new(e.to_string()))?;
        let log = self.runs.join(format!("{}-{name}.log", crate::status::utc(crate::status::now_ms()).replace(':', "")));
        let out = private_file(&log).map_err(|e| Fail::new(format!("{}: {e}", log.display())))?;
        let mut cmd = Command::new(&self.cli);
        // the profile goes BEFORE the subcommand: the CLI's --network is not global
        match &self.network {
            Some(f) => {
                cmd.arg("--network").arg(f);
            }
            None => {
                cmd.env_remove("LEZ_BRIDGE_NETWORK");
            }
        }
        cmd.args(args)
            .env_remove("LEZ_BRIDGE_BEACON")
            .env("LEZ_BRIDGE_SEQUENCER", &self.sequencer)
            .env("LEE_WALLET_HOME_DIR", &self.wallet_dir)
            .env("TMPDIR", &self.tmp)
            .stdin(match &self.lock {
                Some(l) => Stdio::from(l.try_clone().map_err(|e| Fail::new(e.to_string()))?),
                None => Stdio::null(),
            })
            .stdout(out.try_clone().map_err(|e| Fail::new(e.to_string()))?)
            .stderr(out);
        if let Some(p) = &self.password {
            cmd.env("LEE_WALLET_PASSWORD", p);
        }
        // Its own process group: a Ctrl-C or a group-wide SIGTERM reaches the follower only, which
        // lets the running send finish (README, step 4 for systemd/launchd settings).
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd.spawn().map_err(|e| Fail::new(format!("{}: {e}", self.cli.display())))?;
        let start = Instant::now();
        let status = loop {
            if let Some(s) = child.try_wait().map_err(|e| Fail::new(e.to_string()))? {
                break s;
            }
            if self.signals.load(Ordering::SeqCst) >= 2 || start.elapsed() > self.timeout {
                // the CLI's whole group (it may have started helpers)
                let _ = Command::new("kill").args(["-KILL", "--", &format!("-{}", child.id())]).status();
                let _ = child.kill();
                let _ = child.wait();
                return Ok((Err(Fail::new(format!("{name}: stopped after {} s (second signal or timeout); look at {} and the store before sending again", start.elapsed().as_secs(), log.display()))), true));
            }
            std::thread::sleep(Duration::from_millis(500));
        };
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        prune(&self.runs, 400);
        let submitted = text.lines().any(|l| l.starts_with("tx ") || l.starts_with("submitted"));
        Ok((read_output(&text, status.success()), submitted))
    }
}

/// A new file only its owner can read (a CLI's output can echo a URL).
fn private_file(p: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(p)
}

fn prune(dir: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut names: Vec<_> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    if names.len() <= keep {
        return;
    }
    names.sort();
    for p in &names[..names.len() - keep] {
        let _ = std::fs::remove_file(p);
    }
}

impl Submitter for Cli {
    fn finality(&mut self) -> Result<Sent, Fail> {
        self.run("finality", &["--kind", "finality"])
    }
    fn period_begin(&mut self, dir: &Path) -> Result<Sent, Fail> {
        let d = dir.display().to_string();
        self.run("begin", &["--kind", "period", "--step", "begin", "--save-dir", &d])
    }
    fn period_finish(&mut self, dir: &Path) -> Result<Sent, Fail> {
        let d = dir.display().to_string();
        self.run("finish", &["--kind", "period", "--step", "finish", "--load-dir", &d])
    }
    fn close_job(&mut self, job_id: &[u8; 32]) -> Result<Sent, Fail> {
        let id = format!("0x{}", crate::codec::hex(job_id));
        let args: Vec<String> = ["attest", "close-job", "--program", &self.program, "--instance", &self.instance, "--job-id", &id, "--from", &self.operator].iter().map(|s| (*s).to_owned()).collect();
        self.run_args("close", &args)?.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_an_applied_send() {
        let t = "store now:\n  finalized beacon slot 1\ntx 47b265596e7f16673b29f1f5dc076dd9fb20a64ee49583665d33b1204f7152d4\ncharged: fee 9416729 (gas 9416729)\napplied in block 23263\n";
        assert_eq!(
            read_output(t, true).unwrap(),
            Sent::Applied { tx: Some("47b265596e7f16673b29f1f5dc076dd9fb20a64ee49583665d33b1204f7152d4".into()), block: Some(23263), fee: Some(9_416_729) }
        );
    }

    #[test]
    fn reads_refusals_and_failures() {
        let t = "Error: Failed to execute program: Guest panicked: RFP021-E09 stale or replayed: the store changed since this update was verified\n";
        match read_output(t, false).unwrap() {
            Sent::Refused { code, why } => {
                assert_eq!(code.as_deref(), Some("RFP021-E09"));
                assert!(why.contains("stale"));
            }
            s => panic!("{s:?}"),
        }
        let t = "Error: the beacon node's finality update finalizes slot 5, not after the store's 5: wait for the next epoch (6.4 min) and retry\n";
        assert!(matches!(read_output(t, false).unwrap(), Sent::Refused { code: None, .. }));
        let r = "tx 47b265596e7f16673b29f1f5dc076dd9fb20a64ee49583665d33b1204f7152d4\nError: 47b265596e7f16673b29f1f5dc076dd9fb20a64ee49583665d33b1204f7152d4 was included in block 77 but reverted\n";
        assert!(matches!(read_output(r, false).unwrap(), Sent::Reverted { block: Some(77), .. }));
        assert!(read_output("Error: error sending request for url (http://127.0.0.1:1/)\n", false).is_err());
    }

    /// The lines this branch's CLI prints (`attest.rs`: "N/512 signers, K key witnesses"; LEZ v0.4.1
    /// `lee/state_machine/src/error.rs`: "Execution exceeded its cycle budget of {budget} cycles";
    /// `attest close-job`: "no job 0x… (PDA …): nothing sent").
    #[test]
    fn reads_the_cycle_cap_and_a_closed_job() {
        let t = "period update for period 1420\n458/512 signers, 55 key witnesses\nverified natively (both steps); JOB_ID=0xab JOB_PDA=x\nError: Failed to simulate: Execution exceeded its cycle budget of 10000000 cycles\n";
        assert_eq!(read_output(t, false).unwrap(), Sent::OverCap { signers: Some(458), why: "Error: Failed to simulate: Execution exceeded its cycle budget of 10000000 cycles".into() });
        assert!(matches!(read_output("Error: Execution exceeded its cycle budget of 10000000 cycles\n", false).unwrap(), Sent::OverCap { signers: None, .. }));
        match read_output("Error: no job 0x0101 (PDA Abc): nothing sent\n", false).unwrap() {
            Sent::Refused { code: None, why } => assert!(why.starts_with("no job")),
            s => panic!("{s:?}"),
        }
    }

    #[test]
    fn the_profile_goes_before_the_subcommand_and_the_beacon_is_a_flag() {
        let c = Cli {
            cli: "/x".into(),
            program: "P".into(),
            instance: "0x01".into(),
            operator: "O".into(),
            beacons: vec!["https://b.example".into()],
            network: Some("/n/logos-testnet.json".into()),
            beacon_at: 0,
            sequencer: "http://127.0.0.1:3601".into(),
            wallet_dir: "/w".into(),
            password: None,
            committees: "/c".into(),
            runs: "/r".into(),
            tmp: "/t".into(),
            timeout: Duration::from_secs(1),
            signals: Arc::new(AtomicUsize::new(0)),
            lock: None,
        };
        let a = c.update_args("https://b.example", &["--kind", "period", "--step", "begin", "--save-dir", "/d"]);
        assert_eq!(a.join(" "), "attest update-public --program P --instance 0x01 --from O --beacon https://b.example --committees /c --kind period --step begin --save-dir /d");
    }
}
