// SPDX-License-Identifier: MIT OR Apache-2.0
//! Writes go through the operator's `lez-bridge` CLI as background jobs (the module never waits on
//! a send and never holds a key: the CLI signs with its own wallet folder). Each job's output is
//! kept in `<data>/jobs/<id>.log`; its argv holds only public values (program, instance, account
//! ids, URLs). A job is read back by `job(id)` until it ends.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

pub struct Jobs {
    pub dir: PathBuf,
    running: HashMap<String, Child>,
    next: u64,
}

impl Jobs {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, running: HashMap::new(), next: 0 }
    }

    pub fn start(&mut self, what: &str, cli: &Path, args: &[String], env: &[(&str, String)]) -> Result<Value, String> {
        self.start_with(what, cli, args, env, Value::Null)
    }

    /// `extra`: fields kept in the job's record and returned by `status` (e.g. the anchor check).
    pub fn start_with(&mut self, what: &str, cli: &Path, args: &[String], env: &[(&str, String)], extra: Value) -> Result<Value, String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        self.next += 1;
        let id = format!("{}-{}-{}", what, std::process::id(), self.next);
        let log = self.dir.join(format!("{id}.log"));
        let out = std::fs::File::create(&log).map_err(|e| format!("{}: {e}", log.display()))?;
        let mut cmd = Command::new(cli);
        cmd.args(args).stdin(Stdio::null()).stdout(out.try_clone().map_err(|e| e.to_string())?).stderr(out);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = cmd.spawn().map_err(|e| format!("{}: {e}", cli.display()))?;
        // The pid with its start time and command, so a later load of the module (after Basecamp
        // restarted the module host) can tell that this very process is still alive, and stop it,
        // without ever signalling a reused pid.
        let started = process_identity(child.id());
        let mut rec = json!({"id": id, "what": what, "argv": redact_args(args), "pid": child.id(), "started": started, "binary": cli.display().to_string()});
        if let Some(o) = extra.as_object() {
            for (k, v) in o {
                rec[k] = v.clone();
            }
        }
        std::fs::write(self.dir.join(format!("{id}.json")), rec.to_string()).map_err(|e| e.to_string())?;
        self.running.insert(id.clone(), child);
        Ok(json!({"job": id, "state": "running", "what": what}))
    }

    fn record(&self, id: &str) -> Result<Value, String> {
        if id.is_empty() || id.contains('/') || id.contains("..") {
            return Err("not a job id".into());
        }
        std::fs::read_to_string(self.dir.join(format!("{id}.json"))).ok().and_then(|t| serde_json::from_str(&t).ok()).ok_or_else(|| format!("no job {id}"))
    }

    /// Whether the process a job record names is alive and is still that process (same start time).
    fn alive(rec: &Value) -> bool {
        let Some(pid) = rec["pid"].as_u64() else { return false };
        match (rec["started"].as_str(), process_identity(pid as u32)) {
            (Some(was), Some(now)) => was == now,
            _ => false,
        }
    }

    /// SIGTERM to a job: one this load started, or one an earlier load started whose process is
    /// verifiably the same (pid and start time).
    pub fn terminate(&mut self, id: &str) -> Result<Value, String> {
        let rec = self.record(id)?;
        let pid = match self.running.get(id) {
            Some(c) => c.id(),
            None if Self::alive(&rec) => rec["pid"].as_u64().unwrap_or(0) as u32,
            None => return Err(format!("job {id} is not running")),
        };
        let ok = Command::new("kill").arg("-TERM").arg(pid.to_string()).status().map_err(|e| e.to_string())?.success();
        if !ok {
            return Err(format!("could not signal job {id}"));
        }
        Ok(json!({"job": id, "signalled": "TERM", "pid": pid}))
    }

    /// Follower jobs whose process is still alive, whichever load started them.
    pub fn live_followers(&mut self) -> Vec<String> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return vec![] };
        let mut out = vec![];
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".json").filter(|n| n.starts_with("follower-")) else { continue };
            let id = id.to_owned();
            let live = match self.running.get_mut(&id) {
                Some(c) => matches!(c.try_wait(), Ok(None)),
                None => self.record(&id).is_ok_and(|r| Self::alive(&r)),
            };
            if live {
                out.push(id);
            }
        }
        out.sort();
        out
    }

    pub fn status(&mut self, id: &str) -> Result<Value, String> {
        let rec = self.record(id)?;
        let text = std::fs::read_to_string(self.dir.join(format!("{id}.log"))).unwrap_or_default();
        let (state, exit) = match self.running.get_mut(id) {
            Some(c) => match c.try_wait() {
                Ok(Some(s)) => {
                    self.running.remove(id);
                    ("done", s.code())
                }
                Ok(None) => ("running", None),
                Err(e) => return Err(e.to_string()),
            },
            // Started by an earlier load of this module (the host restarted): alive only if the
            // recorded process is verifiably the same one; its exit code cannot be known.
            None if Self::alive(&rec) => ("running", None),
            None => ("ended", None),
        };
        let mut v = read_output(&text);
        v["job"] = id.into();
        v["what"] = rec["what"].clone();
        v["state"] = state.into();
        v["exit"] = exit.map_or(Value::Null, Into::into);
        if rec.get("anchor").is_some() {
            // RFP-021 U1 "verifying one": the native check AND an anchor this instance recorded.
            // Both the module's own read (before the job started) and the CLI's line must say so.
            let cli_says = v["anchor_recorded"].as_bool();
            let recorded = rec["anchor_recorded"].as_bool() == Some(true) && cli_says != Some(false);
            v["anchor"] = rec["anchor"].clone();
            v["anchor_recorded"] = recorded.into();
            v["verified"] = (exit == Some(0) && v["checked_natively"] == true && recorded && v["statement_id"].is_string()).into();
        }
        Ok(v)
    }
}

/// `ps -o stat= -o lstart= -p <pid>`: the process's start time, or None when it is gone.
/// A process that has exited but is not reaped yet (zombie) counts as gone.
pub fn process_identity(pid: u32) -> Option<String> {
    let out = Command::new("ps").args(["-o", "stat=", "-o", "lstart=", "-p", &pid.to_string()]).output().ok()?;
    let t = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let (stat, start) = t.split_once(char::is_whitespace)?;
    (out.status.success() && !stat.starts_with('Z')).then(|| start.trim().to_owned())
}

/// An argv as kept in a job record: any URL reduced to scheme://host[:port] (finding 6: a
/// provider URL often carries an API key in its path or query).
pub fn redact_args(args: &[String]) -> Vec<String> {
    args.iter().map(|a| if a.starts_with("http://") || a.starts_with("https://") { crate::chain::redact(a) } else { a.clone() }).collect()
}

/// What a CLI run said: applied (block, tx), a dry run, a natively checked statement, or a
/// refusal with its `RFP021-Enn` code.
pub fn read_output(text: &str) -> Value {
    let last = |p: &str| text.lines().rev().find_map(|l| l.strip_prefix(p).map(|r| r.trim().to_owned()));
    let code = text.find("RFP021-E").map(|i| text[i..(i + 10).min(text.len())].to_owned());
    let error = text.lines().rev().find(|l| l.contains("RFP021-E") || l.starts_with("Error")).map(|l| l.trim().chars().take(300).collect::<String>());
    json!({
        "applied_block": last("applied in block").and_then(|b| b.split_whitespace().next().and_then(|n| n.parse::<u64>().ok())),
        "tx": last("tx "),
        "dry_run": text.contains("dry run: simulated"),
        "checked_natively": text.contains("verified natively") || text.contains("checked natively") || text.contains("holds:"),
        "statement_id": last("STATEMENT_ID="),
        "anchor_recorded": last("ANCHOR_RECORDED=").map(|r| r.starts_with("true")),
        "code": code,
        "error": error,
        "tail": text.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n"),
    })
}
