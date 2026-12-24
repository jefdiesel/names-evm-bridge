//! The relay's chain reads. Accounts (nonces, the payer's balance, the nullifier's PDA) and the height go through
//! `lez_core` ([`LezCore`]: the operator's `Deps` in the module); whether a transaction is in a block
//! (`getTransaction`) and the chain's identity (`getChannelId`, `getBlock [1]`) go to the sequencer's JSON-RPC,
//! which `lez_core` 0.8.1 answers only for an in-process sequencer (known limit).
//!
//! `lez_core` answers the empty string for an absent account and for any failure alike, so an empty read counts as
//! "absent" only when the payer's own account, read after it, is not empty (the positive control).

use super::core::RelayChain;
use super::crypto::{b58_decode32, hex, nullifier_pda, unhex32};
use crate::outbound::http;
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// The `lez_core` calls the relay makes. Each is a module call with its own timeout.
pub trait LezCore: Send + Sync {
    fn open(&self, config_path: &str, storage_path: &str, password: &str) -> Result<i64, String>;
    fn account(&self, id_hex: &str) -> Result<String, String>;
    /// `get_balance(id, is_public = true)`: decimal, "" on any failure.
    fn balance(&self, id_hex: &str) -> Result<String, String>;
    fn height(&self) -> Result<i64, String>;
    fn sequencer_addr(&self) -> Result<String, String>;
}

/// A JSON-RPC call's whole budget (`relayer.py`: `urlopen(timeout=10)`).
pub const RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// One JSON-RPC call to the sequencer (`http://` only): its `result`.
pub fn rpc(url: &str, method: &str, params: Value, stop: &AtomicBool) -> Result<Value, String> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    let b = http::post(url, body.as_bytes(), stop, RPC_TIMEOUT)?;
    let v: Value = serde_json::from_slice(&b).map_err(|e| format!("{method}: not JSON ({e})"))?;
    if !v.get("error").is_none_or(Value::is_null) {
        return Err(format!("{method} refused"));
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

/// A public account as `get_account_public` gives it: its nonce and its actor states (program hex → data hex).
#[derive(Debug, PartialEq)]
pub struct Account {
    pub nonce: u64,
    pub states: Vec<(String, String)>,
}

/// Parses a non-empty `get_account_public` answer (a JSON object, or a JSON string holding one).
pub fn parse_account(reply: &str) -> Result<Account, String> {
    let mut v: Value = serde_json::from_str(reply).map_err(|e| format!("get_account_public: not JSON ({e})"))?;
    if let Value::String(s) = &v {
        v = serde_json::from_str(s).map_err(|e| format!("get_account_public: not JSON ({e})"))?;
    }
    let nonce = match &v["nonce"] {
        Value::String(s) => s.parse::<u64>().map_err(|_| "get_account_public: nonce is not a number")?,
        Value::Number(n) => n.as_u64().ok_or("get_account_public: nonce is not a number")?,
        _ => return Err("get_account_public: no nonce".into()),
    };
    let list = v["actor_states"].as_array().ok_or("get_account_public: no actor_states list")?;
    let mut states = Vec::new();
    for s in list {
        let program = s["program"].as_str().ok_or("get_account_public: an actor state without a program")?;
        let data = s["data"].as_str().ok_or("get_account_public: actor state data is not hex text")?;
        states.push((program.to_lowercase(), data.to_lowercase()));
    }
    Ok(Account { nonce, states })
}

/// The relay's reads on one chain.
pub struct LezChain<'a> {
    pub lez: &'a dyn LezCore,
    /// The sequencer's JSON-RPC (`http://`).
    pub rpc: &'a str,
    pub payer: &'a str,
    pub bridge: [u8; 32],
    pub stop: &'a AtomicBool,
}

impl LezChain<'_> {
    fn read(&self, id: &[u8; 32]) -> Result<String, String> {
        self.lez.account(&hex(id))
    }

    /// The positive control: the payer's account reads (it holds the fee balance, so it exists).
    pub fn payer_account(&self) -> Result<Account, String> {
        let r = self.read(&b58_decode32(self.payer)?)?;
        if r.trim().is_empty() {
            return Err("lez_core answered nothing for the payer's account (no wallet open, or the sequencer is unreachable)".into());
        }
        parse_account(&r)
    }

    /// The payer's native balance (`get_balance`), `None` when it does not read.
    pub fn payer_balance(&self) -> Option<u128> {
        let id = b58_decode32(self.payer).ok()?;
        self.lez.balance(&hex(&id)).ok()?.trim().parse().ok()
    }

    /// An account that may not exist yet: `None` for absent, after the positive control.
    fn account_or_absent(&self, id: &[u8; 32]) -> Result<Option<Account>, String> {
        let r = self.read(id)?;
        if !r.trim().is_empty() {
            return parse_account(&r).map(Some);
        }
        self.payer_account().map(|_| None)
    }

    /// `getChannelId` and the genesis block's header hash.
    pub fn identity(&self) -> Result<(String, Option<String>), String> {
        let channel = match rpc(self.rpc, "getChannelId", json!([]), self.stop)? {
            Value::String(s) => s,
            other => other.to_string(),
        };
        let genesis = super::core::genesis_hash(&rpc(self.rpc, "getBlock", json!([1]), self.stop)?);
        Ok((channel, genesis))
    }
}

impl RelayChain for LezChain<'_> {
    fn nonce(&self, account: &str) -> Result<u64, String> {
        let id = b58_decode32(account)?;
        Ok(self.account_or_absent(&id)?.map_or(0, |a| a.nonce))
    }

    fn tx_block(&self, hash: &str) -> Result<Option<u64>, String> {
        match rpc(self.rpc, "getTransaction", json!([hash]), self.stop)? {
            Value::Null => Ok(None),
            Value::Array(a) if a.len() == 2 => a[1].as_u64().map(Some).ok_or_else(|| "getTransaction: no block id".into()),
            _ => Err("getTransaction: an answer of another shape".into()),
        }
    }

    fn height(&self) -> Result<u64, String> {
        match self.lez.height()? {
            h if h > 0 => Ok(h as u64),
            _ => Err("lez_core answered block height 0: no wallet open (or the sequencer is unreachable)".into()),
        }
    }

    fn nullifier_spent(&self, nullifier: &str) -> Result<bool, String> {
        let nf = unhex32(nullifier).map_err(|_| format!("{nullifier:?} is not a 32-byte nullifier"))?;
        let bridge_hex = hex(&self.bridge);
        Ok(self
            .account_or_absent(&nullifier_pda(&self.bridge, &nf))?
            .is_some_and(|a| a.states.iter().any(|(p, d)| *p == bridge_hex && !d.is_empty())))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// `lez_core` as a map of account hex → answer ("" for anything missing, as the real one).
    #[derive(Default)]
    pub struct FakeLez {
        pub accounts: Mutex<BTreeMap<String, String>>,
        pub height: Mutex<i64>,
        pub balances: Mutex<BTreeMap<String, String>>,
        pub calls: Mutex<Vec<String>>,
    }

    impl LezCore for FakeLez {
        fn open(&self, _c: &str, _s: &str, _p: &str) -> Result<i64, String> {
            self.calls.lock().unwrap().push("open".into());
            *self.height.lock().unwrap() = 500;
            Ok(0)
        }
        fn account(&self, id_hex: &str) -> Result<String, String> {
            self.calls.lock().unwrap().push(format!("account {id_hex}"));
            Ok(self.accounts.lock().unwrap().get(id_hex).cloned().unwrap_or_default())
        }
        fn balance(&self, id_hex: &str) -> Result<String, String> {
            Ok(self.balances.lock().unwrap().get(id_hex).cloned().unwrap_or_default())
        }
        fn height(&self) -> Result<i64, String> {
            Ok(*self.height.lock().unwrap())
        }
        fn sequencer_addr(&self) -> Result<String, String> {
            Ok("http://127.0.0.1:1/".into())
        }
    }

    pub fn account_json(nonce: u64, states: &[(&str, &str)]) -> String {
        let s: Vec<Value> = states.iter().map(|(p, d)| json!({"program": p, "data": d})).collect();
        json!({"nonce": nonce.to_string(), "actor_states": s}).to_string()
    }

    const PAYER: &str = "AQYyUrwix4BxvfDPz9x1CzjTeirqcdKc7k3D5mBAjxYJ";

    #[test]
    fn nonces_balance_and_the_positive_control() {
        let lez = FakeLez::default();
        let stop = AtomicBool::new(false);
        let chain = LezChain { lez: &lez, rpc: "http://127.0.0.1:1", payer: PAYER, bridge: [9; 32], stop: &stop };
        let payer_hex = hex(&b58_decode32(PAYER).unwrap());
        let claimer = super::super::crypto::b58_encode(&[5; 32]);
        // nothing reads: neither "absent" nor nonce 0
        assert!(chain.nonce(&claimer).is_err());
        assert!(chain.nullifier_spent(&format!("0x{}", "22".repeat(32))).is_err());
        lez.accounts.lock().unwrap().insert(payer_hex.clone(), account_json(4, &[]));
        assert_eq!(chain.nonce(PAYER).unwrap(), 4);
        assert_eq!(chain.payer_balance(), None, "no answer is no balance");
        lez.balances.lock().unwrap().insert(payer_hex.clone(), "100000000".into());
        assert_eq!(chain.payer_balance(), Some(100_000_000));
        assert_eq!(chain.nonce(&claimer).unwrap(), 0, "absent after the control");
        assert!(!chain.nullifier_spent(&format!("0x{}", "22".repeat(32))).unwrap());
        // the PDA with the bridge's state: spent; with another program's only: not
        let pda = hex(&nullifier_pda(&[9; 32], &[0x22; 32]));
        lez.accounts.lock().unwrap().insert(pda.clone(), account_json(0, &[(&"07".repeat(32), "01")]));
        assert!(!chain.nullifier_spent(&format!("0x{}", "22".repeat(32))).unwrap());
        lez.accounts.lock().unwrap().insert(pda, account_json(0, &[(&"09".repeat(32), "01")]));
        assert!(chain.nullifier_spent(&format!("0x{}", "22".repeat(32))).unwrap());
        // the control is read AFTER the empty read
        let calls = lez.calls.lock().unwrap().clone();
        let i = calls.iter().rposition(|c| c.contains(&hex(&[5; 32]))).unwrap();
        assert_eq!(calls[i + 1], format!("account {payer_hex}"));
        // height 0 is an error
        assert!(chain.height().is_err());
        *lez.height.lock().unwrap() = 7;
        assert_eq!(chain.height().unwrap(), 7);
    }

    #[test]
    fn an_account_answer_as_a_json_string_and_bad_answers() {
        let inner = account_json(2, &[]);
        assert_eq!(parse_account(&serde_json::to_string(&inner).unwrap()).unwrap().nonce, 2);
        assert!(parse_account("{}").is_err() && parse_account("nope").is_err());
    }

    /// A one-shot JSON-RPC answerer on loopback: replies `answers` in turn, records the requests.
    pub fn rpc_server(answers: Vec<Value>) -> (String, std::thread::JoinHandle<Vec<Value>>) {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for a in answers {
                let (mut s, _) = l.accept().unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let n = s.read(&mut tmp).unwrap();
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                            .unwrap_or(0);
                        if buf.len() >= i + 4 + len {
                            seen.push(serde_json::from_slice(&buf[i + 4..i + 4 + len]).unwrap());
                            break;
                        }
                    }
                }
                let body = json!({"jsonrpc": "2.0", "id": 1, "result": a}).to_string();
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}", body.len());
            }
            seen
        });
        (url, h)
    }

    #[test]
    fn inclusion_and_identity_over_json_rpc() {
        let lez = FakeLez::default();
        let stop = AtomicBool::new(false);
        let mut hdr = 1u64.to_le_bytes().to_vec();
        hdr.extend([0u8; 32]);
        hdr.extend([0x5a; 32]);
        hdr.extend([0u8; 16]);
        let b64 = {
            const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            hdr.chunks(3)
                .flat_map(|c| {
                    let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
                    (0..4).map(move |i| if i <= c.len() { A[((n >> (18 - 6 * i)) & 63) as usize] as char } else { '=' })
                })
                .collect::<String>()
        };
        let (url, h) = rpc_server(vec![Value::Null, json!([{"Public": {}}, 77]), json!("chan-A"), json!(b64)]);
        let chain = LezChain { lez: &lez, rpc: &url, payer: PAYER, bridge: [9; 32], stop: &stop };
        assert_eq!(chain.tx_block("aa").unwrap(), None);
        assert_eq!(chain.tx_block("bb").unwrap(), Some(77));
        assert_eq!(chain.identity().unwrap(), ("chan-A".into(), Some("5a".repeat(32))));
        let seen = h.join().unwrap();
        assert_eq!(seen[0], json!({"jsonrpc": "2.0", "id": 1, "method": "getTransaction", "params": ["aa"]}));
        assert_eq!((seen[2]["method"].clone(), seen[3]["params"].clone()), (json!("getChannelId"), json!([1])));
    }
}
