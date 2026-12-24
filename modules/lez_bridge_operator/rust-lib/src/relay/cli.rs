//! `lez-bridge relay-cosign` and `relay-payer-key` as child processes, the way `relayer.py` runs them: fixed
//! arguments (no shell), the transaction in a mode-600 file deleted at once, the wallet as `LEE_WALLET_HOME_DIR`,
//! the password as `LEE_WALLET_PASSWORD` in the child's environment only (never in argv, a file of ours or a log),
//! stdin closed, the child in its own process group (a stop or the timeout kills the group), polled every 50 ms.
//! The child gets the daemon's environment with every `LEE_WALLET_*` and `LEZ_BRIDGE_*` variable replaced by ours.

use super::core::{Cosign, Kind};
use super::text::scrub;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(50);
/// `relay-payer-key`'s timeout (`relayer.py`: 15 s).
pub const PAYER_KEY_TIMEOUT: Duration = Duration::from_secs(15);
static SEQ: AtomicU64 = AtomicU64::new(0);

/// How one relay CLI is run.
pub struct ProcessCosign<'a> {
    pub cli: &'a Path,
    /// `LEE_WALLET_HOME_DIR`: `wallet_config.json` and `storage.json` (the job's links to the configured files).
    pub home: &'a Path,
    pub password_file: Option<&'a Path>,
    pub sequencer: &'a str,
    pub network: Option<&'a Path>,
    /// The job's folder: the transaction and output files live here for the child's run only.
    pub dir: &'a Path,
    pub bridge: &'a str,
    pub token_program: &'a str,
    pub payer: &'a str,
    pub max_gas: u64,
    pub max_fee: u64,
    pub timeout: Duration,
    pub stop: &'a AtomicBool,
}

/// What became of one child.
pub enum Ended {
    Exited { stdout: String, stderr: String, code: i32 },
    TimedOut,
    Stopped,
}

/// A new file of ours, mode 600, that must not exist yet.
fn new_600(path: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// Removes a job's leftover child files (`tx-*`, `out-*`, `err-*`) of a run that was killed.
pub fn sweep(dir: &Path) -> usize {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if ["tx-", "out-", "err-"].iter().any(|p| name.starts_with(p)) && std::fs::remove_file(e.path()).is_ok() {
                n += 1;
            }
        }
    }
    n
}

/// Reads the wallet password: the file checked as every password file is ([`crate::secret`]), its last line break
/// dropped.
pub fn read_password(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut f = crate::secret::open_password_file(path)?;
    let mut t = String::new();
    f.read_to_string(&mut t).map_err(|e| format!("password_file {}: {}", path.display(), e.kind()))?;
    Ok(t.trim_end_matches(['\r', '\n']).to_owned())
}

/// `text` with `secret` taken out (an error that might echo it).
pub fn without(text: &str, secret: &str) -> String {
    if secret.is_empty() { text.to_owned() } else { text.replace(secret, "<password>") }
}

impl ProcessCosign<'_> {
    /// One child with our environment; its stdout and stderr through mode-600 files deleted after.
    pub fn run_child(&self, args: &[String], timeout: Duration) -> Result<Ended, String> {
        if self.stop.load(Ordering::SeqCst) {
            return Err("stopped before the CLI started".into());
        }
        let password = match self.password_file {
            Some(p) => read_password(p)?,
            None => String::new(),
        };
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let tag = format!("{}-{n}", std::process::id());
        let (out_p, err_p) = (self.dir.join(format!("out-{tag}")), self.dir.join(format!("err-{tag}")));
        let r = self.spawn_wait(args, timeout, &password, &out_p, &err_p);
        let _ = std::fs::remove_file(&out_p);
        let _ = std::fs::remove_file(&err_p);
        r.map(|e| match e {
            Ended::Exited { stdout, stderr, code } => {
                Ended::Exited { stdout: without(&stdout, &password), stderr: without(&stderr, &password), code }
            }
            other => other,
        })
        .map_err(|e| without(&e, &password))
    }

    fn spawn_wait(&self, args: &[String], timeout: Duration, password: &str, out_p: &Path, err_p: &Path) -> Result<Ended, String> {
        let out = new_600(out_p).map_err(|e| format!("output file: {e}"))?;
        let err = new_600(err_p).map_err(|e| format!("output file: {e}"))?;
        let mut cmd = std::process::Command::new(self.cli);
        cmd.args(args).stdin(std::process::Stdio::null()).stdout(out).stderr(err).current_dir(self.dir);
        for (k, _) in std::env::vars_os() {
            let k = k.to_string_lossy();
            if k.starts_with("LEE_WALLET_") || k.starts_with("LEZ_BRIDGE_") {
                cmd.env_remove(&*k);
            }
        }
        cmd.env("LEE_WALLET_HOME_DIR", self.home).env("LEE_WALLET_PASSWORD", password).env("LEZ_BRIDGE_SEQUENCER", self.sequencer);
        if let Some(net) = self.network {
            cmd.env("LEZ_BRIDGE_NETWORK", net);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| format!("the CLI did not start: {e}"))?;
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) => {}
                Err(e) => {
                    crate::outbound::prep::kill_group(&mut child);
                    return Err(e.to_string());
                }
            }
            if self.stop.load(Ordering::SeqCst) {
                crate::outbound::prep::kill_group(&mut child);
                return Ok(Ended::Stopped);
            }
            if Instant::now() >= deadline {
                crate::outbound::prep::kill_group(&mut child);
                return Ok(Ended::TimedOut);
            }
            std::thread::sleep(POLL);
        };
        let read = |p: &Path| std::fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        Ok(Ended::Exited { stdout: read(out_p), stderr: read(err_p), code: status.code().unwrap_or(-1) })
    }

    /// `relay-payer-key`'s `PAYER_NEXT_KEY` and `ZONE_ID` (LEZ v0.4.1); empty on any failure.
    pub fn payer_key_info(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let args = ["relay-payer-key", "--payer", self.payer].map(str::to_owned);
        if let Ok(Ended::Exited { stdout, .. }) = self.run_child(&args, PAYER_KEY_TIMEOUT) {
            for line in stdout.lines() {
                for k in ["PAYER_NEXT_KEY", "ZONE_ID"] {
                    if let Some(v) = line.strip_prefix(k).and_then(|r| r.strip_prefix('=')) {
                        out.insert(k.to_owned(), v.trim().to_owned());
                    }
                }
            }
        }
        out
    }

    fn tx_file(&self, tx: &str) -> Result<PathBuf, String> {
        let p = self.dir.join(format!("tx-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst)));
        let mut f = new_600(&p).map_err(|e| format!("transaction file: {e}"))?;
        f.write_all(tx.as_bytes()).map_err(|e| format!("transaction file: {e}"))?;
        Ok(p)
    }
}

/// The answer of a run that never started a child: nothing was sent, so a refusal (not `cli_failed`).
fn not_started(e: &str) -> Value {
    json!({"ok": false, "reason": format!("relay error: {e}"), "retry": true})
}

impl Cosign for ProcessCosign<'_> {
    fn run(&self, tx: &str, submit: bool, kind: Kind) -> Value {
        let path = match self.tx_file(tx) {
            Ok(p) => p,
            Err(e) => return not_started(&e),
        };
        let mut args: Vec<String> = vec![
            "relay-cosign".into(),
            "--tx-file".into(),
            path.to_string_lossy().into_owned(),
            "--bridge".into(),
            self.bridge.into(),
            "--token-program".into(),
            self.token_program.into(),
            "--payer".into(),
            self.payer.into(),
            "--max-gas".into(),
            self.max_gas.to_string(),
            "--max-fee".into(),
            self.max_fee.to_string(),
        ];
        if submit {
            args.push("--submit".into());
        }
        if kind == Kind::Burn {
            args.extend(["--kind".to_owned(), "burn".to_owned()]);
        }
        let r = self.run_child(&args, self.timeout);
        let _ = std::fs::remove_file(&path);
        match r {
            Err(e) => not_started(&e),
            Ok(Ended::TimedOut) => json!({"ok": false, "reason": "relay error: timed out", "retry": true, "cli_failed": true, "timeout": true}),
            Ok(Ended::Stopped) => json!({"ok": false, "reason": "relay error: stopped", "retry": true, "cli_failed": true, "stopped": true}),
            Ok(Ended::Exited { stdout, stderr, code }) => {
                for line in stdout.lines() {
                    if let Some(j) = line.strip_prefix("RELAY ") {
                        if let Ok(v) = serde_json::from_str::<Value>(j) {
                            if v.is_object() {
                                return v;
                            }
                        }
                    }
                }
                let tail = stderr.trim().lines().last().unwrap_or("").to_owned();
                let detail = if tail.is_empty() { format!("exit {code}") } else { scrub(&tail) };
                json!({"ok": false, "reason": "relay error: no answer from the CLI", "detail": detail, "retry": true, "cli_failed": true})
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn dir(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lez_op_relaycli_{label}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A stand-in `lez-bridge`: a shell script.
    fn script(d: &Path, body: &str) -> PathBuf {
        let p = d.join("lez-bridge");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn pw(d: &Path, text: &str) -> PathBuf {
        let p = d.join("pw");
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        p
    }

    fn cosign<'a>(cli: &'a Path, d: &'a Path, pwf: Option<&'a Path>, stop: &'a AtomicBool, timeout: Duration) -> ProcessCosign<'a> {
        ProcessCosign {
            cli,
            home: d,
            password_file: pwf,
            sequencer: "http://127.0.0.1:9/",
            network: None,
            dir: d,
            bridge: "BRIDGE",
            token_program: "TOKEN",
            payer: "PAYER",
            max_gas: 250000,
            max_fee: 2500000,
            timeout,
            stop,
        }
    }

    #[test]
    fn the_relay_line_the_arguments_and_the_environment() {
        let d = dir("line");
        // the child records its argv and environment, checks the tx file's mode, then answers
        let cli = script(
            &d,
            r#"echo "$@" > args.txt
for f in tx-*; do stat -f %Lp "$f" 2>/dev/null || stat -c %a "$f"; cat "$f"; echo; done > txfile.txt
env | grep -E '^(LEE_WALLET|LEZ_BRIDGE)_' | sort > env.txt
read x && echo "stdin was open" >> env.txt
echo "noise"
echo 'RELAY {"ok": true, "nullifier": "0x11", "tx_hash": "ee"}'"#,
        );
        let pwf = pw(&d, "s3cret-pw\n");
        let stop = AtomicBool::new(false);
        let c = cosign(&cli, &d, Some(&pwf), &stop, Duration::from_secs(20));
        let out = c.run("abcd", true, Kind::Burn);
        assert_eq!(out, json!({"ok": true, "nullifier": "0x11", "tx_hash": "ee"}));
        let args = std::fs::read_to_string(d.join("args.txt")).unwrap();
        assert!(args.starts_with("relay-cosign --tx-file ") && args.contains(" --bridge BRIDGE --token-program TOKEN --payer PAYER --max-gas 250000 --max-fee 2500000 --submit --kind burn"), "{args}");
        assert!(!args.contains("s3cret"), "never in argv");
        assert_eq!(std::fs::read_to_string(d.join("txfile.txt")).unwrap(), "600\nabcd\n");
        let env = std::fs::read_to_string(d.join("env.txt")).unwrap();
        assert_eq!(
            env,
            format!("LEE_WALLET_HOME_DIR={}\nLEE_WALLET_PASSWORD=s3cret-pw\nLEZ_BRIDGE_SEQUENCER=http://127.0.0.1:9/\n", d.display()),
            "ours only, and stdin closed"
        );
        let left: Vec<_> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("tx-") || n.starts_with("out-") || n.starts_with("err-")).collect();
        assert!(left.is_empty(), "{left:?}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn no_line_a_timeout_and_a_stop_are_failures_that_may_have_posted() {
        let d = dir("fail");
        let cli = script(&d, "echo 'oops s3cret-pw' >&2; exit 3");
        let pwf = pw(&d, "s3cret-pw");
        let stop = AtomicBool::new(false);
        let out = cosign(&cli, &d, Some(&pwf), &stop, Duration::from_secs(20)).run("ab", true, Kind::Claim);
        assert_eq!(out["cli_failed"], json!(true));
        assert_eq!(out["detail"], json!("oops <password>"), "the password never comes back");
        let slow = script(&d, "sleep 30");
        let t = Instant::now();
        let out = cosign(&slow, &d, None, &stop, Duration::from_millis(300)).run("ab", true, Kind::Claim);
        assert_eq!((out["timeout"].clone(), out["cli_failed"].clone()), (json!(true), json!(true)));
        assert!(t.elapsed() < Duration::from_secs(5));
        let stop2 = std::sync::Arc::new(AtomicBool::new(false));
        let s2 = std::sync::Arc::clone(&stop2);
        let flip = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            s2.store(true, Ordering::SeqCst);
        });
        let t = Instant::now();
        let out = cosign(&slow, &d, None, &stop2, Duration::from_secs(60)).run("ab", false, Kind::Claim);
        flip.join().unwrap();
        assert_eq!(out["stopped"], json!(true));
        assert!(t.elapsed() < Duration::from_secs(2), "a stop ends the child within a second");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_bad_password_file_or_binary_starts_nothing_and_is_a_plain_refusal() {
        let d = dir("refuse");
        let cli = script(&d, "touch ran.txt");
        let loose = d.join("loose");
        std::fs::write(&loose, "x").unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
        let stop = AtomicBool::new(false);
        let out = cosign(&cli, &d, Some(&loose), &stop, Duration::from_secs(5)).run("ab", true, Kind::Claim);
        assert_eq!(out["ok"], json!(false));
        assert!(out.get("cli_failed").is_none() && out["reason"].as_str().unwrap().contains("mode 0644"), "{out}");
        assert!(!d.join("ran.txt").exists());
        let missing = d.join("nope");
        let out = cosign(&missing, &d, None, &stop, Duration::from_secs(5)).run("ab", true, Kind::Claim);
        assert!(out.get("cli_failed").is_none() && out["reason"].as_str().unwrap().contains("did not start"), "{out}");
        assert_eq!(sweep(&d), 0);
        // a stop before the child: nothing starts, and it is a plain refusal (nothing can have been sent)
        let stopped = AtomicBool::new(true);
        let out = cosign(&cli, &d, None, &stopped, Duration::from_secs(5)).run("ab", true, Kind::Claim);
        assert!(out.get("cli_failed").is_none() && out["reason"].as_str().unwrap().contains("stopped before the CLI started"), "{out}");
        assert!(!d.join("ran.txt").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_payer_key_lines() {
        let d = dir("key");
        let cli = script(&d, "echo \"$@\" > args.txt; echo PAYER_NEXT_KEY=02ab; echo ZONE_ID=671f; echo OTHER=1");
        let stop = AtomicBool::new(false);
        let info = cosign(&cli, &d, None, &stop, Duration::from_secs(5)).payer_key_info();
        assert_eq!(info, BTreeMap::from([("PAYER_NEXT_KEY".to_owned(), "02ab".to_owned()), ("ZONE_ID".to_owned(), "671f".to_owned())]));
        assert_eq!(std::fs::read_to_string(d.join("args.txt")).unwrap(), "relay-payer-key --payer PAYER\n");
        std::fs::write(d.join("tx-old"), "x").unwrap();
        assert_eq!(sweep(&d), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
