//! `eth_rpc_module` seeds no chains by itself: each consumer calls its `init_defaults()` on start (the module's
//! README, "Working with no configuration at all"). The call is idempotent across restarts and `applied: false` is
//! not an error; without it a fresh install answers every `raw_rpc` with code `unknown_chain`.
//!
//! [`EthInit`] makes that call once per process, before the first `eth_rpc_module` call of any job, and again
//! after the module was found not loaded (a module loaded again starts empty). It holds no lock across the call
//! and never waits for another thread's call: a caller that finds one in flight goes on with its own read. A
//! failed `init_defaults` does not stop the read: the read runs and reports its own error, and the next call
//! tries `init_defaults` again.

use crate::jobs::Deps;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

const NEEDED: u8 = 0;
const RUNNING: u8 = 1;
const DONE: u8 = 2;

/// Whether an `eth_rpc_module` call failed because the module is not loaded (the host's text: "Module
/// 'eth_rpc_module' is not loaded", code `MODULE_NOT_LOADED`).
pub fn is_not_loaded(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    e.contains("not loaded") || e.contains("not_loaded")
}

/// `init_defaults`' answer: an error, or an envelope with `"ok": false`, is a failure; `applied: false` is not.
pub fn init_ok(r: &Result<String, String>) -> bool {
    match r {
        Err(_) => false,
        Ok(raw) => serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|v| v.get("ok").and_then(Value::as_bool))
            .unwrap_or(true),
    }
}

/// The once-per-process `init_defaults` call (one per operator: one per loaded module).
#[derive(Default)]
pub struct EthInit {
    state: AtomicU8,
    /// A call or the init itself found the module not loaded since the last init that worked.
    not_loaded: AtomicBool,
}

impl EthInit {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `init_defaults` has answered OK since the last time the module was found not loaded.
    pub fn done(&self) -> bool {
        self.state.load(Ordering::SeqCst) == DONE
    }

    /// Calls `init_defaults` if it is needed and no other thread is calling it; returns its answer if it called.
    fn try_init(&self, deps: &dyn Deps) -> Option<Result<String, String>> {
        if self
            .state
            .compare_exchange(NEEDED, RUNNING, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return None;
        }
        let r = deps.eth_init_defaults();
        if init_ok(&r) {
            self.not_loaded.store(false, Ordering::SeqCst);
            self.state.store(DONE, Ordering::SeqCst);
        } else {
            if r.as_ref().err().is_some_and(|e| is_not_loaded(e)) {
                self.not_loaded.store(true, Ordering::SeqCst);
            }
            self.state.store(NEEDED, Ordering::SeqCst);
        }
        Some(r)
    }

    /// One `eth_rpc_module` call made through `f`, with `init_defaults` before it when needed, and again right after
    /// it when the module had been found not loaded and this call worked. `log` sees every `init_defaults` answer.
    pub fn call<T>(
        &self,
        deps: &dyn Deps,
        log: &dyn Fn(&Result<String, String>),
        f: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        if let Some(r) = self.try_init(deps) {
            log(&r);
        }
        let out = f();
        match &out {
            Err(e) if is_not_loaded(e) => {
                self.not_loaded.store(true, Ordering::SeqCst);
                let _ = self
                    .state
                    .compare_exchange(DONE, NEEDED, Ordering::SeqCst, Ordering::SeqCst);
            }
            Ok(_) if self.not_loaded.load(Ordering::SeqCst) => {
                if let Some(r) = self.try_init(deps) {
                    log(&r);
                }
            }
            _ => {}
        }
        out
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// A recording transport: every eth_rpc_module call in order, with scripted answers.
    #[derive(Default)]
    pub(crate) struct Recording {
        pub calls: Mutex<Vec<String>>,
        pub init: Mutex<Vec<Result<String, String>>>,
        pub eth: Mutex<Vec<Result<String, String>>>,
        pub init_gate: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl Recording {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn next(q: &Mutex<Vec<Result<String, String>>>, default: &str) -> Result<String, String> {
            let mut q = q.lock().unwrap();
            if q.is_empty() {
                Ok(default.to_string())
            } else {
                q.remove(0)
            }
        }
    }

    impl Deps for Recording {
        fn eth_block(&self, _chain_id: i64) -> Result<String, String> {
            self.calls.lock().unwrap().push("block_number".into());
            Self::next(&self.eth, r#"{"ok":true,"result":"0x10","route":"direct"}"#)
        }

        fn lez_height(&self) -> Result<i64, String> {
            self.calls.lock().unwrap().push("lez_height".into());
            Ok(7)
        }

        fn eth_init_defaults(&self) -> Result<String, String> {
            self.calls.lock().unwrap().push("init_defaults".into());
            let gate = self.init_gate.lock().unwrap().take();
            if let Some(rx) = gate {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            Self::next(&self.init, r#"{"ok":true,"applied":true,"seeded":{"11155111":["*"]}}"#)
        }
    }

    const NOT_LOADED: &str = "PluginCallFailed: Module 'eth_rpc_module' is not loaded";

    fn read(e: &EthInit, d: &Recording) -> Result<String, String> {
        e.call(d, &|_| {}, || d.eth_block(11155111))
    }

    #[test]
    fn init_defaults_once_before_the_first_call() {
        let (e, d) = (EthInit::new(), Recording::default());
        read(&e, &d).unwrap();
        read(&e, &d).unwrap();
        assert_eq!(d.calls(), ["init_defaults", "block_number", "block_number"]);
        assert!(e.done());
        // applied: false is not an error
        let (e, d) = (EthInit::new(), Recording::default());
        d.init.lock().unwrap().push(Ok(r#"{"ok":true,"applied":false,"seeded":{}}"#.into()));
        read(&e, &d).unwrap();
        read(&e, &d).unwrap();
        assert_eq!(d.calls(), ["init_defaults", "block_number", "block_number"]);
    }

    #[test]
    fn a_failed_init_lets_the_read_report_its_own_error_and_is_tried_again() {
        let (e, d) = (EthInit::new(), Recording::default());
        d.init.lock().unwrap().push(Ok(r#"{"ok":false,"error":"disk full"}"#.into()));
        d.eth.lock().unwrap().push(Ok(r#"{"code":"unknown_chain","error":"no configuration for chain 11155111","ok":false}"#.into()));
        let r = read(&e, &d).unwrap();
        assert!(r.contains("unknown_chain"), "the read's own answer: {r}");
        assert!(!e.done());
        read(&e, &d).unwrap();
        assert_eq!(d.calls(), ["init_defaults", "block_number", "init_defaults", "block_number"]);
        assert!(e.done());
    }

    #[test]
    fn a_module_found_not_loaded_is_initialised_again() {
        let (e, d) = (EthInit::new(), Recording::default());
        read(&e, &d).unwrap();
        d.eth.lock().unwrap().push(Err(NOT_LOADED.into()));
        assert_eq!(read(&e, &d).unwrap_err(), NOT_LOADED);
        assert!(!e.done());
        read(&e, &d).unwrap(); // loaded again: init_defaults first
        assert_eq!(d.calls(), ["init_defaults", "block_number", "block_number", "init_defaults", "block_number"]);
        // the init itself finds it not loaded, then the read works: init_defaults again right after the read
        let (e, d) = (EthInit::new(), Recording::default());
        d.init.lock().unwrap().push(Err(NOT_LOADED.into()));
        read(&e, &d).unwrap();
        read(&e, &d).unwrap();
        assert_eq!(d.calls(), ["init_defaults", "block_number", "init_defaults", "block_number"]);
        assert!(e.done());
    }

    #[test]
    fn a_caller_never_waits_for_another_threads_init() {
        let e = Arc::new(EthInit::new());
        let d = Arc::new(Recording::default());
        let (tx, rx) = mpsc::channel();
        *d.init_gate.lock().unwrap() = Some(rx);
        let (e2, d2) = (e.clone(), d.clone());
        let t = std::thread::spawn(move || read(&e2, &d2));
        let until = Instant::now() + Duration::from_secs(2);
        while !d.calls().contains(&"init_defaults".to_string()) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let t0 = Instant::now();
        read(&e, &d).unwrap(); // the other thread is inside init_defaults: this read goes on at once
        assert!(t0.elapsed() < Duration::from_millis(500));
        tx.send(()).unwrap();
        t.join().unwrap().unwrap();
        let calls = d.calls();
        assert_eq!(calls.iter().filter(|c| *c == "init_defaults").count(), 1, "{calls:?}");
    }
}
