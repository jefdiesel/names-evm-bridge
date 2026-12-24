// SPDX-License-Identifier: MIT OR Apache-2.0
//! `lc-follower`: keeps one RFP-021 light-client instance on LEZ following Ethereum.
//!
//!   lc-follower run   --config <file>   follow until stopped (SIGTERM/SIGINT to the follower or
//!                                       its process group: finish the running send, write the
//!                                       status, exit 0; a second signal stops a running send).
//!                                       One per state folder (exit 2 while its lock is held).
//!   lc-follower once  --config <file>   one cycle, then exit (deferral included)
//!   lc-follower check --config <file>   read everything, print the decision as JSON, send nothing
//!   lc-follower status --config <file>  print the status file
//!
//! Exit codes: 0 stopped by a signal or `once`/`check` done; 2 bad config or start-up check
//! (lc-handoff.sh's start guards among them: a missing `network_profile`, the public Logos testnet
//! without one); 3 the follower stopped itself (its reason is in the log and the status).

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lc_follower::codec::{self, InstanceConfig, Store};
use lc_follower::config::Config;
use lc_follower::engine::{Beacon, Chain, Follower, Ids, Next};
use lc_follower::plan::{self, AlarmHours, Policy};
use lc_follower::sources::{Execution, HttpBeacon, LezRpc, LogosBeacon, LogosCall};
use lc_follower::status::{self, Log, Status};
use lc_follower::submit::Cli;
use lc_follower::WallClock;
use serde_json::json;

fn die(code: i32, log: &Log, why: &str) -> ! {
    log.event("error", "exit", &[("why", why.into())]);
    std::process::exit(code)
}

fn take_lock(state: &std::path::Path) -> Result<std::fs::File, String> {
    let p = state.join("lock");
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!(
            "{} is held: another lc-follower runs on this state folder, or a lez-bridge CLI a stopped follower started is still running; wait for it to end",
            p.display()
        )),
        Err(std::fs::TryLockError::Error(e)) => Err(format!("{}: {e}", p.display())),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let log = Log::default();
    let (cmd, path) = match args.as_slice() {
        [_, cmd, flag, path] if flag == "--config" => (cmd.as_str(), PathBuf::from(path)),
        _ => {
            eprintln!("usage: lc-follower run|once|check|status --config <file>");
            std::process::exit(2)
        }
    };
    let cfg = Config::load(&path, std::env::vars()).unwrap_or_else(|e| die(2, &log, &e));
    let status_file = cfg.state_dir.join("status.json");
    if cmd == "status" {
        match std::fs::read_to_string(&status_file) {
            Ok(t) => println!("{t}"),
            Err(e) => die(2, &log, &format!("{}: {e}", status_file.display())),
        }
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&cfg.state_dir);
    }
    for d in ["", "jobs", "runs", "tmp", "committees"] {
        std::fs::create_dir_all(cfg.state_dir.join(d)).unwrap_or_else(|e| die(2, &log, &format!("{}: {e}", cfg.state_dir.display())));
    }
    let program = codec::account_id(&cfg.program).unwrap();
    let instance = codec::word(&cfg.instance).unwrap();
    let operator = codec::account_id(&cfg.operator).unwrap();
    let chain = LezRpc { url: cfg.lez_rpc.clone() };
    if cmd != "check" {
        // lc-handoff.sh check_start_guards (`once`, `loop`, `start`; its `check` has none)
        let zone = chain.zone_id().unwrap_or_else(|e| {
            log.event("warn", "zone", &[("why", e.what.as_str().into())]);
            None
        });
        cfg.check_start_guards(zone.as_deref()).unwrap_or_else(|e| die(2, &log, &e));
    }

    // Start-up reads: the instance exists, and the Ethereum endpoints are for its chain.
    let raw_config = chain.state(&codec::config_address(&program, &instance), &program).unwrap_or_else(|e| die(2, &log, &e.what));
    let config = InstanceConfig::decode(&raw_config.unwrap_or_else(|| die(2, &log, "no instance config on chain for this program and instance"))).unwrap_or_else(|e| die(2, &log, &e));
    let chain_id = config.evm_chain_id;
    let logos = LogosBeacon { call: LogosCall { argv: cfg.logos_call.clone() }, chain_id, http: HttpBeacon { urls: cfg.beacon_rpc.clone() } };
    let use_logos = match cfg.ethereum_source.as_str() {
        "rpc" => false,
        "logos_module" => {
            logos.available().unwrap_or_else(|e| die(2, &log, &format!("ethereum_source logos_module: {}", e.what)));
            true
        }
        _ => match logos.available() {
            Ok(()) => true,
            Err(e) => {
                log.event("warn", "ethereum_source", &[("using", "rpc".into()), ("why", format!("the Logos beacon module is not available here: {}", e.what).into())]);
                false
            }
        },
    };
    let execution = if use_logos { Some(Execution::Logos(LogosCall { argv: cfg.logos_call.clone() })) } else if cfg.execution_rpc.is_empty() { None } else { Some(Execution::Rpc(cfg.execution_rpc.clone())) };
    match &execution {
        Some(x) => match x.chain_id(chain_id) {
            Ok(id) if id == chain_id => {}
            Ok(id) => die(2, &log, &format!("the execution endpoint is chain {id}, the instance is for chain {chain_id}")),
            Err(e) => log.event("warn", "execution_check", &[("why", e.what.into())]),
        },
        None => log.event("warn", "execution_check", &[("why", "no execution endpoint configured: the chain id is not cross-checked".into())]),
    }
    let beacon: Box<dyn Beacon> = if use_logos { Box::new(logos) } else { Box::new(HttpBeacon { urls: cfg.beacon_rpc.clone() }) };
    let policy = Policy {
        finality_interval_s: cfg.finality_interval_s,
        balance_floor: cfg.balance_floor.parse().unwrap(),
        ws_margin_s: cfg.ws_margin_s,
        min_signers: cfg.min_signers,
        period_margin_s: cfg.period_margin_s,
        alarm_hours: AlarmHours { warn: cfg.alarm_warn_h, page: cfg.alarm_page_h, emergency: cfg.alarm_emergency_h, stop: cfg.alarm_stop_h },
    };

    if cmd == "check" {
        let store = chain.state(&codec::store_address(&program, &instance), &program).ok().flatten().and_then(|b| Store::decode(&b).ok());
        let eth = beacon.finality();
        let bal = chain.balance(&operator);
        let now = status::now_ms();
        let decision = match (&store, &eth, &bal) {
            (Some(s), Ok(e), Ok(b)) => format!("{:?}", plan::decide(s, &config, *e, *b, now, &policy)),
            _ => "cannot decide: a read failed".into(),
        };
        // what the period gate says for the store's period (a period update waits at it)
        let gate = store.as_ref().map(|s| {
            let p = s.period();
            let best = beacon.best_update_signers(p).ok().flatten();
            let capped = std::fs::read_to_string(cfg.state_dir.join("jobs").join(format!("capped-p{p}"))).ok().and_then(|t| t.trim().parse().ok());
            json!({"period": p, "best_update_signers": best, "capped_at": capped, "gate": format!("{:?}", plan::period_gate(p, best, capped, now, &config, &policy))})
        });
        let alarm = store.as_ref().and_then(|s| config.ws_deadline_ms(s.slot)).map(|d| {
            let h = (i128::from(d) - i128::from(now)) as f64 / 3_600_000.0;
            json!({"level": plan::alarm_level(h, &policy.alarm_hours), "hours_left": (h * 10.0).round() / 10.0})
        });
        let open_jobs = std::fs::read_to_string(cfg.state_dir.join("jobs/open-jobs")).unwrap_or_default().lines().filter(|l| !l.trim().is_empty()).count();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "source": beacon.describe(),
                "store_slot": store.as_ref().map(|s| s.slot), "store_period": store.as_ref().map(Store::period),
                "next_committee_known": store.as_ref().map(|s| s.next_committee.is_some()),
                "ethereum": eth.as_ref().map(|e| json!({"finalized_slot": e.finalized_slot, "signature_slot": e.signature_slot})).map_err(|e| e.what.clone()).ok(),
                "balance": bal.as_ref().map(|b| b.to_string()).ok(),
                "ws_deadline": store.as_ref().and_then(|s| config.ws_deadline_ms(s.slot)).map(status::utc),
                "decision": decision,
                "period_gate": gate, "alarm": alarm, "open_jobs": open_jobs,
                "network_profile": cfg.network_profile.as_ref().map(|p| p.display().to_string()),
            }))
            .unwrap()
        );
        return;
    }

    let signals = Arc::new(AtomicUsize::new(0));
    {
        let s = signals.clone();
        let mut it = signal_hook::iterator::Signals::new([signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT]).unwrap_or_else(|e| die(2, &log, &e.to_string()));
        std::thread::spawn(move || {
            for sig in it.forever() {
                let n = s.fetch_add(1, Ordering::SeqCst) + 1;
                eprintln!("{}", json!({"ts": status::utc(status::now_ms()), "level": "info", "event": "signal", "signal": sig, "count": n}));
            }
        });
    }
    // One follower per state folder. The lock is an flock on <state>/lock, held for the process's
    // life and handed to every CLI it starts (as the child's stdin), so a CLI left running by a
    // follower that was killed outright still holds it: a new follower waits for none and refuses
    // to start beside it (exit 2), instead of sending the same update twice.
    let lock = take_lock(&cfg.state_dir).unwrap_or_else(|e| die(2, &log, &e));
    let password = cfg.password().unwrap_or_else(|e| die(2, &log, &e));
    let submit = Cli {
        cli: cfg.cli.clone(),
        program: cfg.program.clone(),
        instance: format!("0x{}", codec::hex(&instance)),
        operator: codec::b58(&operator),
        beacons: cfg.beacon_rpc.clone(),
        network: cfg.network_profile.clone(),
        beacon_at: 0,
        sequencer: cfg.lez_rpc.clone(),
        wallet_dir: cfg.wallet_dir.clone(),
        password,
        committees: cfg.state_dir.join("committees"),
        runs: cfg.state_dir.join("runs"),
        tmp: cfg.state_dir.join("tmp"),
        timeout: Duration::from_secs(cfg.child_timeout_s),
        signals: signals.clone(),
        lock: Some(lock),
    };
    let fixed = json!({
        "program": cfg.program, "instance": format!("0x{}", codec::hex(&instance)), "operator": codec::b58(&operator),
        "chain_id": chain_id, "checkpoint": format!("0x{}", codec::hex(&config.checkpoint)), "min_participants": config.min_participants,
        "ethereum_source": beacon.describe(), "lez_rpc": lc_follower::sources::redact(&cfg.lez_rpc), "poll_s": cfg.poll_s, "finality_interval_s": cfg.finality_interval_s,
        "max_defer_s": cfg.max_defer_s, "pid": std::process::id(),
        "network_profile": cfg.network_profile.as_ref().map(|p| p.display().to_string()), "min_signers": cfg.min_signers, "period_margin_s": cfg.period_margin_s,
    });
    let st = Status::new(Some(status_file), fixed);
    let heartbeat = Arc::new(Mutex::new(status::now_ms()));
    if let Some(addr) = &cfg.status_listen {
        let bound = status::serve(addr, st.clone(), heartbeat.clone()).unwrap_or_else(|e| die(2, &log, &e));
        log.event("info", "status_listen", &[("addr", bound.to_string().into())]);
    }
    log.event("info", "start", &[("program", cfg.program.clone().into()), ("instance", cfg.instance.clone().into()), ("source", beacon.describe().into())]);
    let mut f = Follower::new(Ids { program, instance, operator }, chain, beacon, submit, WallClock, policy, cfg.max_defer_s, cfg.poll_s, cfg.state_dir.join("jobs"), st.clone(), log.clone());

    loop {
        *heartbeat.lock().unwrap() = status::now_ms();
        st.heartbeat(status::now_ms());
        let next = f.cycle();
        if cmd == "once" {
            if let Next::Stop(why) = next {
                die(3, &log, &why);
            }
            return;
        }
        let until = match next {
            Next::Stop(why) => die(3, &log, &why),
            Next::At(t) => t,
        };
        // Sleep in one-second ticks so a signal is answered within a second; never a busy loop.
        while status::now_ms() < until && signals.load(Ordering::SeqCst) == 0 {
            st.heartbeat(status::now_ms());
            std::thread::sleep(Duration::from_secs(1).min(Duration::from_millis(until.saturating_sub(status::now_ms()).max(1))));
        }
        if signals.load(Ordering::SeqCst) > 0 {
            st.set_state("stopped", Some("stopped by a signal; the chain holds all state, start again any time"));
            log.event("info", "exit", &[("why", "signal".into())]);
            return;
        }
    }
}
