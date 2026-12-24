//! The L1SigGate's reads through the `eth_rpc_module` (`raw_rpc(chain_id, method, params_json)`), every one at
//! the same block: the finality block, resolved once when the [`Gate`] opens (`finalized`, or N blocks below
//! `latest`). `deploy/l1sig-watch.py` reads at `latest`; reading at a final block means a submit is seen once it
//! is final, and the five tick reads see one state.

use super::abi::{self, bare, quantity, Dispute, Pending};
use super::Fail;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// `raw_rpc` timeout for `eth_getLogs` (a log search answers slower than a call).
pub const LOGS_TIMEOUT: Duration = Duration::from_secs(20);
/// `raw_rpc` timeout for everything else.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// Pause between two calls (the Python's `Rpc(pause=0.25)`), so a public endpoint is not hammered.
pub const CALL_PAUSE: Duration = Duration::from_millis(250);
/// The log search's span (the Python's `find_submit(span=1000)`); endpoints refuse wide ranges
/// (`rpc error -32701: exceed maximum block range: 50000`).
pub const LOG_SPAN: u64 = 1000;

/// One JSON-RPC call on the job's chain, as `eth_rpc_module.raw_rpc_with_timeout` makes it: the reply is the
/// module's envelope, `{"ok":true,"result":…}` or `{"ok":false,"code":…,"error":…}`.
pub trait GateRpc {
    fn raw_rpc(&self, method: &str, params_json: &str, timeout: Duration) -> Result<String, String>;
}

/// Which Ethereum block the gate is read at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Finality {
    /// The `finalized` block (default).
    #[default]
    Finalized,
    /// N blocks below `latest`.
    BelowLatest(u64),
}

impl Finality {
    pub fn to_json(self) -> Value {
        match self {
            Finality::Finalized => json!("finalized"),
            Finality::BelowLatest(n) => json!({ "below_latest": n }),
        }
    }
}

/// The module's reply -> the JSON-RPC result, or why there is none.
pub fn envelope(method: &str, raw: &str) -> Result<Value, Fail> {
    let v: Value = serde_json::from_str(raw).map_err(|e| {
        Fail::error(
            "RpcError",
            format!(
                "{method}: the eth_rpc_module reply is not JSON ({e}): {}",
                clip(raw, 200)
            ),
        )
    })?;
    match v.get("ok").and_then(Value::as_bool) {
        Some(true) => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
        Some(false) => {
            let err = match v.get("error") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => "no error given".to_string(),
            };
            let code = v.get("code").and_then(Value::as_str).unwrap_or("");
            let msg = if code.is_empty() || code == "rpc" {
                format!("{method}: {err}")
            } else {
                format!("{method}: {err} ({code})")
            };
            Err(Fail::error("RpcError", clip(&msg, 300)))
        }
        None => Err(Fail::error(
            "RpcError",
            format!("{method}: not an eth_rpc_module envelope: {}", clip(raw, 200)),
        )),
    }
}

pub fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// The gate at one block (a final one, re-read by [`Gate::refresh`] after a long node read).
pub struct Gate<'a> {
    rpc: &'a dyn GateRpc,
    stop: &'a AtomicBool,
    pause: Duration,
    calls: Cell<u64>,
    last: Cell<Option<Instant>>,
    finality: Finality,
    /// The gate's address, bare.
    pub address: String,
    block: Cell<u64>,
}

impl<'a> Gate<'a> {
    /// Resolves the finality block (one call) and returns the gate read at it.
    pub fn open(
        rpc: &'a dyn GateRpc,
        address: &str,
        finality: Finality,
        pause: Duration,
        stop: &'a AtomicBool,
    ) -> Result<Self, Fail> {
        let g = Gate {
            rpc,
            stop,
            pause,
            calls: Cell::new(0),
            last: Cell::new(None),
            finality,
            address: bare(address),
            block: Cell::new(0),
        };
        g.refresh()?;
        Ok(g)
    }

    /// The block every read is made at.
    pub fn block(&self) -> u64 {
        self.block.get()
    }

    /// Resolves the finality block again (one call). The check calls it after the node read, which takes minutes:
    /// the reads after it (`ejected`, `epoch`, `alarmEpoch`, `dispute`) then stay within the state an endpoint
    /// without archive keeps (about 128 blocks), as the Python's reads at `latest` do.
    pub fn refresh(&self) -> Result<(), Fail> {
        let block = match self.finality {
            Finality::Finalized => {
                let b = self.rpc_call("eth_getBlockByNumber", json!(["finalized", false]), CALL_TIMEOUT)?;
                let n = b
                    .get("number")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Fail::error("RpcError", "eth_getBlockByNumber: no finalized block"))?;
                quantity(n)?
            }
            Finality::BelowLatest(n) => {
                let head = self.rpc_call("eth_blockNumber", json!([]), CALL_TIMEOUT)?;
                let head = quantity(head.as_str().unwrap_or(""))?;
                head.saturating_sub(n)
            }
        };
        self.block.set(block);
        Ok(())
    }

    /// How many calls this gate has made (the finality block's included).
    pub fn calls(&self) -> u64 {
        self.calls.get()
    }

    fn pace(&self) -> Result<(), Fail> {
        if let Some(last) = self.last.get() {
            let until = last + self.pause;
            loop {
                if self.stop.load(Ordering::SeqCst) {
                    return Err(Fail::Stopped);
                }
                let now = Instant::now();
                if now >= until {
                    break;
                }
                std::thread::sleep((until - now).min(Duration::from_millis(50)));
            }
        }
        if self.stop.load(Ordering::SeqCst) {
            return Err(Fail::Stopped);
        }
        Ok(())
    }

    /// One JSON-RPC call through the module.
    pub fn rpc_call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, Fail> {
        self.pace()?;
        self.calls.set(self.calls.get() + 1);
        let r = self.rpc.raw_rpc(method, &params.to_string(), timeout);
        self.last.set(Some(Instant::now()));
        if self.stop.load(Ordering::SeqCst) {
            return Err(Fail::Stopped);
        }
        match r {
            Ok(raw) => envelope(method, &raw),
            Err(e) => Err(Fail::error(
                "RpcError",
                clip(&format!("{method}: eth_rpc_module: {e}"), 300),
            )),
        }
    }

    /// `eth_call` of `selector || arg` at the gate's block -> the returned hex (the Python's `call`).
    pub fn call(&self, selector: &str, arg: &str) -> Result<String, Fail> {
        self.call_to(&self.address.clone(), selector, arg)
    }

    /// [`Gate::call`] to another contract (the gate's vault), at the same block.
    pub fn call_to(&self, address: &str, selector: &str, arg: &str) -> Result<String, Fail> {
        let data = format!("0x{selector}{}", bare(arg));
        let r = self.rpc_call(
            "eth_call",
            json!([{ "to": format!("0x{}", bare(address)), "data": data }, format!("{:#x}", self.block.get())]),
            CALL_TIMEOUT,
        )?;
        match r {
            Value::String(s) => Ok(s),
            other => Err(Fail::error(
                "RpcError",
                format!("eth_call: a result that is not hex: {}", clip(&other.to_string(), 100)),
            )),
        }
    }

    pub fn uint(&self, selector: &str, arg: &str) -> Result<u64, Fail> {
        quantity(&self.call(selector, arg)?)
    }

    pub fn pending(&self) -> Result<Pending, Fail> {
        abi::decode_pending(&self.call(abi::SEL_PENDING, "")?)
    }

    pub fn contest_window(&self) -> Result<u64, Fail> {
        self.uint(abi::SEL_CONTEST_WINDOW, "")
    }

    pub fn checkpoint_tip(&self) -> Result<u64, Fail> {
        self.uint(abi::SEL_TIP, "")
    }

    pub fn halted(&self) -> Result<u64, Fail> {
        self.uint(abi::SEL_HALTED, "")
    }

    pub fn dispute(&self) -> Result<Dispute, Fail> {
        abi::decode_dispute(&self.call(abi::SEL_DISPUTE, "")?)
    }

    pub fn committee_keys(&self) -> Result<Vec<String>, Fail> {
        abi::decode_bytes32_array(&self.call(abi::SEL_KEYS, "")?)
    }

    /// The first word of a call's answer (`CHANNEL_ID()`, `era()`).
    pub fn word(&self, selector: &str) -> Result<String, Fail> {
        self.word_of(&self.address.clone(), selector)
    }

    /// [`Gate::word`] of another contract (the vault's `g2State()`), at the same block.
    pub fn word_of(&self, address: &str, selector: &str) -> Result<String, Fail> {
        abi::words(&self.call_to(address, selector, "")?)?
            .into_iter()
            .next()
            .ok_or_else(|| Fail::error("IndexError", "list index out of range"))
    }

    /// The transaction whose UpdateAccepted carries `digest`, searched back from the gate's block in spans of
    /// [`LOG_SPAN`] (the Python's `find_submit`).
    pub fn find_submit(&self, digest: &str, lookback: u64) -> Result<String, Fail> {
        let head = i128::from(self.block.get());
        let lookback = i128::from(lookback);
        let span = i128::from(LOG_SPAN);
        let mut hi = head;
        while hi > head - lookback && hi >= 0 {
            let lo = (hi - span + 1).max(head - lookback + 1).max(0);
            let logs = self.rpc_call(
                "eth_getLogs",
                json!([{
                    "address": format!("0x{}", self.address),
                    "topics": [format!("0x{}", abi::TOPIC_ACCEPTED)],
                    "fromBlock": format!("{lo:#x}"),
                    "toBlock": format!("{hi:#x}"),
                }]),
                LOGS_TIMEOUT,
            )?;
            let logs = logs
                .as_array()
                .ok_or_else(|| Fail::error("RpcError", "eth_getLogs: the result is not a list"))?;
            for lg in logs.iter().rev() {
                let data = lg.get("data").and_then(Value::as_str).unwrap_or("");
                let first = abi::words(data)?.into_iter().next();
                if first.as_deref() == Some(bare(digest).as_str()) {
                    return lg
                        .get("transactionHash")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .ok_or_else(|| Fail::error("RpcError", "eth_getLogs: a log without its transactionHash"));
                }
            }
            hi = lo - 1;
        }
        Err(Fail::error(
            "RuntimeError",
            format!(
                "no UpdateAccepted with journal digest 0x{} in the last {lookback} blocks below block {} (give a \
                 larger lookback_blocks)",
                bare(digest),
                self.block.get()
            ),
        ))
    }

    /// `eth_getTransactionByHash` (no block: a transaction is where it is).
    pub fn transaction(&self, hash: &str) -> Result<Value, Fail> {
        self.rpc_call("eth_getTransactionByHash", json!([hash]), CALL_TIMEOUT)
    }
}
