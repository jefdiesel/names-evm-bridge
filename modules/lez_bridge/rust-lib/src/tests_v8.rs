//! Unit tests for a v8-shaped bridge (committee-route `L1SigGate` + RFP-021 light client on
//! Logos LEZ v0.4.1 testnet), loaded from `testdata/deployment-v8-fixture.json` via
//! `use_deployment`'s JSON-object form.

use super::*;
use crate::eth::{word_address, word_u64};
use crate::lez::{LezRpc, Problem};
use crate::util::selector;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const V8_FIXTURE: &str = include_str!("../testdata/deployment-v8-fixture.json");
const ANCHOR_HASH: &str = "0x5e81a69dd5b2dfd18a00c0021f7954b7971421221897b3ec752a4002561ddd7d";
const DEPOSIT_COMMITMENT: &str = "0x188c6f3a5a409e9ac4a5c69fb55213593b4b1774eadca84ede91ec44e300bacd";
const DEPOSIT_ROOT: &str = "0xbe1e080d85207b6b7832392daf38ce65347cabe7902bed16e3251ee03a21d3e8";

fn parsed(text: &str) -> Value {
    serde_json::from_str(text).expect("module answers JSON")
}

fn ok(text: &str) -> Value {
    let v = parsed(text);
    assert_eq!(v["success"], true, "{v}");
    v["value"].clone()
}

fn err(text: &str) -> String {
    let v = parsed(text);
    assert_eq!(v["success"], false, "{v}");
    v["error"].as_str().unwrap().to_owned()
}

#[derive(Clone)]
struct GateMock {
    /// `dead()`; `None`: the gate doesn't answer it.
    dead: Option<bool>,
    contest_window_s: Option<u64>,
    checkpoint_tip_id: u64,
    halted: bool,
    usable: bool,
    pending_block_id: u64,
    pending_accepted_at: u64,
    dispute_at: u64,
    dispute_block_id: u64,
    /// `VERSION()` of the proof verifier behind the gate; `None`: unreadable.
    verifier_version: Option<&'static str>,
    anchor_age_s: u64,
}

/// Where `mint_frozen` sits in the mock's bridge config (after cfg_id, vault, chain id, LEZ chain
/// id, zone, token program, admin, no pending admin, freezer, attestor).
const MINT_FROZEN_AT: usize = 32 + 20 + 8 + 32 + 32 + 32 + 32 + 1 + 32 + 32;
/// The mock's proof verifier behind the gate.
const V8_VERIFIER: [u8; 20] = [0x5e; 20];

impl Default for GateMock {
    fn default() -> Self {
        GateMock {
            dead: Some(false),
            contest_window_s: Some(86_400),
            checkpoint_tip_id: 4_900,
            halted: false,
            usable: true,
            pending_block_id: 0,
            pending_accepted_at: 0,
            dispute_at: 0,
            dispute_block_id: 0,
            verifier_version: Some("3.2.0"),
            anchor_age_s: 7_200,
        }
    }
}

struct V8MockEth {
    vault: [u8; 20],
    gate: [u8; 20],
    v5_vault: [u8; 20],
    v5_gate: [u8; 20],
    cfg_id: [u8; 32],
    update_image: [u8; 32],
    state: Arc<Mutex<GateMock>>,
    anchor_block: Arc<Mutex<u64>>,
    finalized_block: u64,
    latest_block: u64,
    deposit_block: u64,
    eth_token: [u8; 20],
    contest_window_calls: Arc<AtomicUsize>,
    gate_state_calls: Arc<AtomicUsize>,
}

impl V8MockEth {
    fn new(v8: &Deployment) -> Self {
        let v5 = config::builtin("bridge-test-network-v5").unwrap();
        let gate = util::eth_address(v8.bridge["gate"].as_str().unwrap()).unwrap();
        let v5_gate = util::eth_address(v5.bridge["gate"].as_str().unwrap()).unwrap();
        let cfg_id = util::hex32(&v8.cfg_id).unwrap();
        let update_image = util::hex32(v8.bridge["update_image"].as_str().unwrap()).unwrap();
        V8MockEth {
            vault: v8.vault,
            gate,
            v5_vault: v5.vault,
            v5_gate,
            cfg_id,
            update_image,
            state: Arc::new(Mutex::new(GateMock::default())),
            anchor_block: Arc::new(Mutex::new(12_200_200)),
            finalized_block: 12_200_600,
            latest_block: 12_200_650,
            deposit_block: 12_200_500,
            eth_token: v8.tokens[1].eth_token,
            contest_window_calls: Arc::new(AtomicUsize::new(0)),
            gate_state_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn encode_pending(g: &GateMock) -> Vec<u8> {
        let mut out = Vec::with_capacity(14 * 32);
        for i in 0..14 {
            match i {
                6 => out.extend_from_slice(&word_u64(g.pending_block_id)),
                7 => out.extend_from_slice(&word_u64(g.pending_accepted_at)),
                _ => out.extend_from_slice(&[0u8; 32]),
            }
        }
        out
    }

    fn encode_dispute(g: &GateMock) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 * 32);
        out.extend_from_slice(&word_u64(g.dispute_at));
        out.extend_from_slice(&word_u64(g.dispute_block_id));
        out.extend_from_slice(&[0u8; 32]);
        out.extend_from_slice(&word_u64(if g.dispute_at != 0 { 1 } else { 0 }));
        out
    }

    fn encode_token_config() -> Vec<u8> {
        // registered, depositsFrozen, releasesFrozen, decimals, releaseDelay, off(denoms), off(depFees), off(wdFees), accruedFees
        let mut out = Vec::new();
        out.extend_from_slice(&word_u64(1)); // registered
        out.extend_from_slice(&word_u64(0)); // deposits_frozen
        out.extend_from_slice(&word_u64(0)); // releases_frozen
        out.extend_from_slice(&word_u64(6)); // decimals
        out.extend_from_slice(&word_u64(0)); // release_delay_s
        out.extend_from_slice(&word_u64(9 * 32)); // denoms offset
        out.extend_from_slice(&word_u64(13 * 32)); // deposit_fees offset
        out.extend_from_slice(&word_u64(17 * 32)); // withdraw_fees offset
        out.extend_from_slice(&word_u64(0)); // accrued_fees
        // denoms (3 items)
        out.extend_from_slice(&word_u64(3));
        out.extend_from_slice(&word_u64(100_000_000));
        out.extend_from_slice(&word_u64(1_000_000_000));
        out.extend_from_slice(&word_u64(10_000_000_000));
        // deposit_fees (3 items)
        out.extend_from_slice(&word_u64(3));
        for _ in 0..3 {
            out.extend_from_slice(&word_u64(0));
        }
        // withdraw_fees (3 items)
        out.extend_from_slice(&word_u64(3));
        for _ in 0..3 {
            out.extend_from_slice(&word_u64(0));
        }
        out
    }

    fn encode_empty_u256_array() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&word_u64(32));
        out.extend_from_slice(&word_u64(0));
        out
    }
}

impl EthSource for V8MockEth {
    fn describe(&self) -> String {
        "mock v8 Sepolia".into()
    }

    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        let sel = &data[..4];
        if *to == self.v5_vault && sel == selector("verifier()") {
            return Ok(word_address(&self.v5_gate).to_vec());
        }
        if *to == self.v5_gate {
            if sel == selector("CONTEST_WINDOW()") {
                self.contest_window_calls.fetch_add(1, Ordering::SeqCst);
                return Err("execution reverted".into());
            }
            return Err("unexpected v5 gate call".into());
        }
        if *to == self.gate {
            let g = self.state.lock().unwrap().clone();
            if sel == selector("CONTEST_WINDOW()") {
                self.contest_window_calls.fetch_add(1, Ordering::SeqCst);
                return match g.contest_window_s {
                    Some(w) => Ok(word_u64(w).to_vec()),
                    None => Err("execution reverted".into()),
                };
            }
            if sel == selector("checkpointTipId()") {
                self.gate_state_calls.fetch_add(1, Ordering::SeqCst);
                return Ok(word_u64(g.checkpoint_tip_id).to_vec());
            }
            if sel == selector("halted()") {
                return Ok(word_u64(u64::from(g.halted)).to_vec());
            }
            if sel == selector("dead()") {
                return g.dead.map(|d| word_u64(u64::from(d)).to_vec()).ok_or_else(|| "execution reverted".into());
            }
            if sel == selector("usable()") {
                return Ok(word_u64(u64::from(g.usable)).to_vec());
            }
            if sel == selector("pending()") {
                return Ok(Self::encode_pending(&g));
            }
            if sel == selector("dispute()") {
                return Ok(Self::encode_dispute(&g));
            }
            if sel == selector("UPDATE_IMAGE_ID()") {
                return Ok(self.update_image.to_vec());
            }
            if sel == selector("VERIFIER()") {
                return Ok(word_address(&V8_VERIFIER).to_vec());
            }
            return Err(format!("unexpected gate selector {}", hex0x(sel)));
        }
        if *to == V8_VERIFIER && sel == selector("VERSION()") {
            let v = self.state.lock().unwrap().verifier_version.ok_or("execution reverted")?;
            let mut out = [word_u64(32), word_u64(v.len() as u64), [0u8; 32]].concat();
            out[64..64 + v.len()].copy_from_slice(v.as_bytes());
            return Ok(out);
        }
        if *to == self.vault {
            if sel == selector("verifier()") {
                return Ok(word_address(&self.gate).to_vec());
            }
            if sel == selector("depositCount()") {
                return Ok(word_u64(1).to_vec());
            }
            if sel == selector("depositRoot()") {
                return Ok(util::hex32(DEPOSIT_ROOT).unwrap().to_vec());
            }
            if sel == selector("exitCount()")
                || sel == selector("globalDepositsFrozen()")
                || sel == selector("globalReleasesFrozen()")
                || sel == selector("minReleaseDelay()")
                || sel == selector("admin()")
                || sel == selector("freezer()")
                || sel == selector("feeRecipient()")
                || sel == selector("pendingAdmin()")
                || sel == selector("capWeight(address)")
                || sel == selector("isExitRecorded(bytes32)")
                || sel == selector("isNullifierUsed(bytes32)")
                || sel == selector("exitRecordedAt(bytes32)")
            {
                return Ok(word_u64(0).to_vec());
            }
            if sel == selector("cfgId()") {
                return Ok(self.cfg_id.to_vec());
            }
            if sel == selector("updateImageId()") {
                return Ok(self.update_image.to_vec());
            }
            if sel == selector("globalCapState()") || sel == selector("capState(address)") {
                let mut out = Vec::with_capacity(5 * 32);
                out.extend_from_slice(&word_u64(86_400));
                for _ in 0..4 {
                    out.extend_from_slice(&word_u64(0));
                }
                return Ok(out);
            }
            if sel == selector("releaseDelayState(address)") {
                return Ok(vec![0u8; 3 * 32]);
            }
            if sel == selector("counters(address,uint256)") {
                return Ok(vec![0u8; 4 * 32]);
            }
            if sel == selector("tokenConfig(address)") {
                return Ok(Self::encode_token_config());
            }
            if sel == selector("relayFeeMenu(address,uint32)") {
                return Ok(Self::encode_empty_u256_array());
            }
            return Err(format!("unexpected vault selector {}", hex0x(sel)));
        }
        Err(format!("unexpected eth call to {}", eth::addr_hex(to)))
    }

    fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
        let num = match tag {
            "finalized" => self.finalized_block,
            "latest" => self.latest_block,
            h if h.starts_with("0x") => u64::from_str_radix(h.trim_start_matches("0x"), 16).unwrap_or(self.deposit_block),
            _ => self.deposit_block,
        };
        Ok(eth::BlockInfo {
            number: num,
            hash: format!("0x{:064x}", num),
            timestamp: now_ms() / 1000 - 3_600,
        })
    }

    fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
        if hash.eq_ignore_ascii_case(ANCHOR_HASH) {
            let num = *self.anchor_block.lock().unwrap();
            return Ok(Some(eth::BlockInfo {
                number: num,
                hash: ANCHOR_HASH.to_owned(),
                timestamp: (now_ms() / 1000).wrapping_sub(self.state.lock().unwrap().anchor_age_s),
            }));
        }
        Ok(None)
    }

    fn logs(&self, to: &[u8; 20], _topic0: &[u8; 32], from: u64, to_blk: u64) -> Result<Vec<Value>, String> {
        if *to != self.vault || !(from..=to_blk).contains(&self.deposit_block) {
            return Ok(Vec::new());
        }
        let mut data = Vec::with_capacity(4 * 32);
        data.extend_from_slice(&word_u64(0)); // denom_index
        data.extend_from_slice(&util::hex32(DEPOSIT_COMMITMENT).unwrap()); // commitment
        data.extend_from_slice(&word_u64(0)); // leaf_index
        data.extend_from_slice(&util::hex32(DEPOSIT_ROOT).unwrap()); // root
        Ok(vec![json!({
            "blockNumber": format!("0x{:x}", self.deposit_block),
            "transactionHash": "0x5ca7529743269c4ce77fe9d1f2777d6f47a96030fed4113091853be8a925598e",
            "topics": [
                hex0x(&eth::deposit_topic()),
                hex0x(&word_address(&self.eth_token)),
            ],
            "data": hex0x(&data),
        })])
    }

    fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> {
        Ok(256)
    }

    fn chain_id(&self) -> Result<u64, String> {
        Ok(11_155_111)
    }
}

/// Minimal LEZ RPC mock answering bridge config, RFP-021 light-client store/anchor PDAs, and
/// empty nullifier PDAs for v8 fixture tests.
struct V8MockLez {
    bridge_program: String,
    config_account: String,
    config_bytes: Vec<u8>,
    attest_program: String,
    store_account: String,
    store_bytes: Vec<u8>,
    anchor_account: String,
    anchor_bytes: Vec<u8>,
    anchor_recorded: Arc<Mutex<bool>>,
    store_present: Arc<Mutex<bool>>,
    chain_channel_id: Option<[u8; 32]>,
}

impl V8MockLez {
    fn new(v8: &Deployment) -> Self {
        let bp = util::lez_account(&v8.bridge_program).unwrap();
        let config_account = lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED));
        // Encode BridgeConfig matching lez::decode_config with root_source = 1 (RFP-021 light client).
        let mut b = Vec::new();
        b.extend_from_slice(&util::hex32(&v8.cfg_id).unwrap()); // cfg_id
        b.extend_from_slice(&v8.vault); // vault
        b.extend_from_slice(&v8.chain_id.to_le_bytes()); // evm_chain_id
        b.extend_from_slice(&util::hex32(v8.bridge["lez_chain_id"].as_str().unwrap()).unwrap()); // lez_chain_id
        b.extend_from_slice(&util::hex32(&v8.lez_zone_id).unwrap()); // zone_id
        b.extend_from_slice(&util::lez_account(&v8.token_program).unwrap()); // token_program
        b.extend_from_slice(&[1u8; 32]); // admin
        b.push(0); // pending_admin = None
        b.extend_from_slice(&[2u8; 32]); // freezer
        b.extend_from_slice(&[3u8; 32]); // attestor
        b.push(0); // mint_frozen
        b.push(0); // burn_frozen
        b.extend_from_slice(&(v8.tokens.len() as u32).to_le_bytes());
        for t in &v8.tokens {
            b.extend_from_slice(&t.eth_token);
            b.extend_from_slice(&util::lez_account(&t.definition).unwrap());
            b.push(t.decimals);
            b.extend_from_slice(&(t.denoms.len() as u32).to_le_bytes());
            for d in &t.denoms {
                b.extend_from_slice(&d.to_le_bytes());
            }
            b.extend_from_slice(&(t.denoms.len() as u32).to_le_bytes());
            for _ in &t.denoms {
                b.extend_from_slice(&0u64.to_le_bytes());
            }
            b.extend_from_slice(&(t.denoms.len() as u32).to_le_bytes());
            for _ in &t.denoms {
                b.extend_from_slice(&0u64.to_le_bytes());
            }
            b.extend_from_slice(&0u128.to_le_bytes()); // claimed_value
            b.extend_from_slice(&0u128.to_le_bytes()); // burned_value
            b.push(1); // registered
            b.push(0); // token_frozen
            b.push(0); // token_burn_frozen
        }
        b.push(1); // root_source = RFP-021 light client
        let attest_prog_bytes = util::lez_account(&v8.attest_program).unwrap();
        let attest_inst_bytes = util::hex32(&v8.attest_instance).unwrap();
        b.extend_from_slice(&attest_prog_bytes);
        b.extend_from_slice(&attest_inst_bytes);
        b.extend_from_slice(&83u64.to_le_bytes()); // mapping slot
        b.extend_from_slice(&20_000_000u128.to_le_bytes()); // sponsor_amount

        // Encode RFP-021 LcSummary (291 bytes) + AnchorRecord (114 bytes) for ANCHOR_HASH.
        let anchor_hash = util::hex32(ANCHOR_HASH).unwrap();
        let store_account = lez::b58(&lez::attest_store_pda(&attest_prog_bytes, &attest_inst_bytes));
        let anchor_account = lez::b58(&lez::attest_anchor_pda(
            &attest_prog_bytes,
            &attest_inst_bytes,
            lez::ANCHOR_KIND_BLOCK_HASH,
            &anchor_hash,
        ));
        let mut store_bytes = Vec::with_capacity(291);
        store_bytes.extend_from_slice(&attest_inst_bytes); // instance_id
        store_bytes.extend_from_slice(&v8.chain_id.to_le_bytes()); // evm_chain_id
        store_bytes.extend_from_slice(&11_858_080u64.to_le_bytes()); // beacon.slot
        store_bytes.extend_from_slice(&2_064u64.to_le_bytes()); // beacon.proposer_index
        store_bytes.extend_from_slice(&[0x11u8; 32]); // beacon.parent_root
        store_bytes.extend_from_slice(&[0x22u8; 32]); // beacon.state_root
        store_bytes.extend_from_slice(&[0x33u8; 32]); // beacon.body_root
        store_bytes.extend_from_slice(&[0x44u8; 32]); // beacon_root
        store_bytes.extend_from_slice(&anchor_hash); // execution.block_hash
        store_bytes.push(0); // execution.state_root = None (Gloas)
        store_bytes.push(0); // execution.block_number = None (Gloas)
        store_bytes.extend_from_slice(&[0x55u8; 32]); // current_committee
        store_bytes.push(1); // next_committee = Some(...)
        store_bytes.extend_from_slice(&[0x66u8; 32]);
        store_bytes.extend_from_slice(&180u64.to_le_bytes()); // updates

        let mut anchor_bytes = Vec::with_capacity(114);
        anchor_bytes.extend_from_slice(&attest_inst_bytes); // instance_id
        anchor_bytes.extend_from_slice(&v8.chain_id.to_le_bytes()); // evm_chain_id
        anchor_bytes.push(0); // LcAnchor::BlockHash
        anchor_bytes.extend_from_slice(&anchor_hash);
        anchor_bytes.extend_from_slice(&11_858_080u64.to_le_bytes()); // beacon_slot
        anchor_bytes.extend_from_slice(&[0x44u8; 32]); // beacon_root
        anchor_bytes.push(0); // block_number = None

        V8MockLez {
            bridge_program: v8.bridge_program.clone(),
            config_account,
            config_bytes: b,
            attest_program: v8.attest_program.clone(),
            store_account,
            store_bytes,
            anchor_account,
            anchor_bytes,
            anchor_recorded: Arc::new(Mutex::new(true)),
            store_present: Arc::new(Mutex::new(true)),
            chain_channel_id: v8.bridge["lez_chain_id"].as_str().and_then(|s| util::hex32(s).ok()),
        }
    }
}

fn sequencer_stake_account_reply(channel_id: Option<[u8; 32]>) -> (String, Value) {
    let prog = lez::system_program_id(b"sequencer_stake");
    let prog_b58 = lez::b58(&prog);
    let pda = lez::b58(&lez::pda(&prog, b"/LEZ/v0.3/MinSequencerStake/0000"));
    let Some(ch) = channel_id else {
        return (pda, Value::Null);
    };
    let mut raw = vec![0u8, 1u8]; // ChannelParams = None, channel_id = Some(ch)
    raw.extend_from_slice(&ch);
    (pda, json!({ "data": { "actor_states": { prog_b58: raw } } }))
}

impl LezRpc for V8MockLez {
    fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
        if method == "getAccount" {
            let id = params.get(0).and_then(Value::as_str).unwrap_or("");
            let (stake_pda, stake_val) = sequencer_stake_account_reply(self.chain_channel_id);
            if id == stake_pda {
                return Ok(stake_val);
            }
            if id == self.config_account {
                return Ok(json!({
                    "data": {
                        "actor_states": {
                            &self.bridge_program: self.config_bytes,
                            lez::NATIVE: 80_000_000u128.to_le_bytes().to_vec(),
                        }
                    }
                }));
            }
            if id == self.store_account && *self.store_present.lock().unwrap() {
                return Ok(json!({
                    "data": {
                        "actor_states": {
                            &self.attest_program: self.store_bytes,
                        }
                    }
                }));
            }
            if id == self.anchor_account && *self.anchor_recorded.lock().unwrap() {
                return Ok(json!({
                    "data": {
                        "actor_states": {
                            &self.attest_program: self.anchor_bytes,
                        }
                    }
                }));
            }
            return Ok(Value::Null);
        }
        Err(Problem::new("refused", format!("unexpected lez call {method}")))
    }

    fn describe(&self) -> String {
        "mock v8 LEZ".into()
    }
}

/// Puts a block that holds `pda` (a claim) among the LEZ blocks `b` keeps for `d`.
pub(crate) fn keep_claim_block(b: &Bridge, d: &Deployment, pda: &[u8; 32]) {
    let config_pda = lez::pda(&util::lez_account(&d.bridge_program).unwrap(), &lez::CONFIG_SEED);
    let first = crate::lez_blocks::genesis_block(d);
    let path = crate::lez_blocks::cache_path(&b.data, &d.name, &config_pda);
    let mut kept = crate::lez_blocks::BlockCache::empty(&d.name, config_pda, first);
    kept.blocks.push(crate::lez_blocks::CachedBlock { block: first + 3, bytes: [&[7u8; 9][..], pda, &[8u8; 5]].concat() });
    kept.next_block = first + 10;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    kept.save(&path).unwrap();
}

fn fresh_bridge(name: &str) -> (Bridge, PathBuf) {
    let root = std::env::temp_dir().join(format!("lez-bridge-v8-{name}-{}-{}", std::process::id(), now_ms()));
    let _ = std::fs::remove_dir_all(&root);
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let b = Bridge {
        data,
        cfg: Config::default(),
        fixtures: None,
        registry_cache: None,
        eth_override: None,
        relayed: Default::default(),
    };
    (b, root)
}

fn install_fake_cli(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let wallet = root.join("wallet");
    std::fs::create_dir_all(&wallet).unwrap();
    std::fs::write(wallet.join("storage.json"), "{}").unwrap();
    let log = root.join("cli-argv.log");
    let td = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/cli");
    let script = format!(
        r#"#!/bin/sh
echo "$*" >> "{log}"
while [ "$1" = "--sequencer" ] || [ "$1" = "--dry-run" ]; do
  if [ "$1" = "--sequencer" ]; then shift 2; else shift; fi
done
case "$1" in
  --help) echo "Usage: lez-bridge";;
  attest)
    if [ "$2" = "prove-slot" ]; then
      save=""
      prev=""
      for arg in "$@"; do
        if [ "$prev" = "--save-dir" ]; then save="$arg"; fi
        prev="$arg"
      done
      mkdir -p "$save"
      echo '{{}}' > "$save/eth_getProof.json"
      echo '0x00' > "$save/header.rlp.hex"
      echo "statement verified natively"
    else
      cat "{td}/attest-show.txt"
    fi
    ;;
  *) echo "Error: unexpected cli cmd $1"; exit 2;;
esac
"#,
        log = log.display(),
        td = td
    );
    let prog = root.join("lez-bridge");
    std::fs::write(&prog, script).unwrap();
    std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
    (prog, wallet, log)
}

#[test]
fn v8_fixture_loads_via_use_deployment_and_the_default_is_v9() {
    assert_eq!(config::default_deployment().name, "sepolia-v9");
    assert!(!config::builtin_names().iter().any(|n| n.contains("v8")), "deployments.json must not contain v8");

    let (mut b, root) = fresh_bridge("load");
    let loaded = ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    assert_eq!(loaded["name"], "v8-fixture-testnet");
    assert_eq!(loaded["lez_rpc"], "https://testnet.lez.logos.co");
    assert_eq!(loaded["lez_protocol"], "v0.4.1");
    assert!(loaded["lez_zone_id"].as_str().unwrap().starts_with("0x52a0e231"));
    assert!(loaded["lez_zone_id"].as_str().unwrap().ends_with("1bcb"));
    assert!(!loaded["attest_program"].as_str().unwrap().is_empty());
    assert!(!loaded["attest_instance"].as_str().unwrap().is_empty());
    assert!(loaded["notes"].as_array().unwrap().iter().any(|n| n.as_str().unwrap_or("").contains("fake")));

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn v8_gate_detection_is_cached_and_v5_is_not_committee() {
    let (mut b, root) = fresh_bridge("gate");
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();
    let v5 = config::builtin("bridge-test-network-v5").unwrap();
    let mock = V8MockEth::new(&v8);
    let cw_calls = mock.contest_window_calls.clone();
    b.eth_override = Some(Box::new(mock));

    let g1 = b.committee_gate(&v8).unwrap().expect("v8 gate detected from CONTEST_WINDOW()");
    assert_eq!(g1.contest_window_s, 86_400);
    assert_eq!(cw_calls.load(Ordering::SeqCst), 1);
    let g2 = b.committee_gate(&v8).unwrap().expect("v8 gate served from cache");
    assert_eq!(g2, g1);
    assert_eq!(cw_calls.load(Ordering::SeqCst), 1, "gate detection must be cached per deployment");

    // v5's gate reverts on CONTEST_WINDOW() and is cached as None.
    assert_eq!(b.committee_gate(&v5).unwrap(), None);
    assert_eq!(cw_calls.load(Ordering::SeqCst), 2);
    assert_eq!(b.committee_gate(&v5).unwrap(), None);
    assert_eq!(cw_calls.load(Ordering::SeqCst), 2, "negative probe must also be cached");

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn v8_withdrawal_stages_cover_all_gate_states_and_v5_exits_stay_unchanged() {
    let (mut b, root) = fresh_bridge("withdraw");
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();
    let mock = V8MockEth::new(&v8);
    let gate_state = mock.state.clone();
    b.eth_override = Some(Box::new(mock));

    // Seed a burned exit at LEZ block 5000.
    let mut store_data = b.store().load().unwrap();
    store_data["redeems"] = json!([{
        "id": "rdm-v8-1",
        "symbol": "dUSDC",
        "eth_to": "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F",
        "exits_possible": true,
        "pieces": [{
            "denom_text": "100",
            "receive_text": "99.5",
            "relay_fee_text": "0.5",
            "exit_commitment": "0x6266d24f2203520fbab20f347080067dd45e84adb35a911f399139b38a05432a",
            "burned": true,
            "burn_block": 5000
        }]
    }]);
    b.store().save(&store_data).unwrap();

    let clear_state_cache = |b: &Bridge| {
        b.relayed.gate_state_cache.lock().unwrap().clear();
    };
    let now_s = now_ms() / 1000;

    // 1. No pending update (checkpointTipId = 4900 < 5000, acceptedAt = 0).
    let ex = ok(&b.exits());
    assert_eq!(ex["gate"]["committee"], true);
    assert_eq!(ex["gate"]["contest_window_text"], "24 h");
    assert_eq!(ex["gate"]["notice"], Value::Null);
    let row = &ex["exits"][0];
    assert_eq!(row["update_status"]["stage"], "waiting");
    assert_eq!(row["update_status"]["text"], "Waiting for the next bridge update. Updates have no fixed times yet. After it comes a planned 24 h check.");

    // 2. Pending update NOT covering burn block (pending.blockId = 4999 < 5000).
    {
        let mut g = gate_state.lock().unwrap();
        g.pending_accepted_at = now_s - 3_600;
        g.pending_block_id = 4_999;
    }
    clear_state_cache(&b);
    let ex = ok(&b.exits());
    assert_eq!(ex["exits"][0]["update_status"]["stage"], "waiting");
    assert!(ex["exits"][0]["update_status"]["text"].as_str().unwrap().contains("Waiting for the next bridge update"));

    // 3. Pending update covering burn block (pending.blockId = 5050 >= 5000), within contest window.
    {
        let mut g = gate_state.lock().unwrap();
        g.pending_accepted_at = now_s - 3_600;
        g.pending_block_id = 5_050;
    }
    clear_state_cache(&b);
    let ex = ok(&b.exits());
    let u = &ex["exits"][0]["update_status"];
    assert_eq!(u["stage"], "pending");
    assert_eq!(u["can_finalize"], false);
    assert!(u["text"].as_str().unwrap().starts_with("In a bridge update; final on Ethereum in "), "{u}");

    // 4. Pending update past contest window (acceptedAt + 86400 <= now): wait is over.
    {
        let mut g = gate_state.lock().unwrap();
        g.pending_accepted_at = now_s - 90_000;
        g.pending_block_id = 5_050;
    }
    clear_state_cache(&b);
    let ex = ok(&b.exits());
    let u = &ex["exits"][0]["update_status"];
    assert_eq!(u["stage"], "finalizable");
    assert_eq!(u["can_finalize"], true);
    assert_eq!(
        u["text"],
        "In a bridge update; its wait is over, and it applies when the bridge operator finalizes it on Ethereum."
    );

    // 5. Vault already has it (checkpointTipId = 5000 >= 5000): keeps existing release logic.
    {
        let mut g = gate_state.lock().unwrap();
        g.checkpoint_tip_id = 5_000;
        g.pending_accepted_at = 0;
        g.pending_block_id = 0;
    }
    clear_state_cache(&b);
    let ex = ok(&b.exits());
    assert_eq!(ex["exits"][0]["update_status"]["stage"], "recorded");
    assert_eq!(ex["exits"][0]["update_status"]["text"], Value::Null);

    // 6. Dispute active (dispute.at != 0): plain notice whatever the stage, never an error.
    {
        let mut g = gate_state.lock().unwrap();
        g.checkpoint_tip_id = 4_900;
        g.pending_accepted_at = now_s - 3_600;
        g.pending_block_id = 5_050;
        g.dispute_at = now_s - 600;
        g.dispute_block_id = 5_050;
    }
    clear_state_cache(&b);
    let ex = ok(&b.exits());
    assert_eq!(ex["gate"]["notice"], "Bridge updates are paused while a dispute is checked.");
    assert_eq!(ex["exits"][0]["gate_notice"], "Bridge updates are paused while a dispute is checked.");
    assert!(ex.get("error").is_none());

    // 7. Halted (halted() == true): plain notice whatever the stage, never an error.
    {
        let mut g = gate_state.lock().unwrap();
        g.halted = true;
        g.dispute_at = 0;
        g.checkpoint_tip_id = 5_000; // even when recorded!
    }
    clear_state_cache(&b);
    let ex = ok(&b.exits());
    assert_eq!(ex["gate"]["notice"], "Bridge updates have stopped on Ethereum.");
    assert_eq!(ex["exits"][0]["gate_notice"], "Bridge updates have stopped on Ethereum.");
    assert_eq!(ex["exits"][0]["update_status"]["stage"], "recorded");

    // 8. Exits on v5 look exactly as today (no gate / update_status / gate_notice).
    ok(&b.use_deployment("bridge-test-network-v5".to_owned()));
    let ex_v5 = ok(&b.exits());
    assert!(ex_v5.get("gate").is_none(), "v5 exits must not carry gate: {ex_v5}");
    assert!(ex_v5["exits"][0].get("update_status").is_none());
    assert!(ex_v5["exits"][0].get("gate_notice").is_none());

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn v8_deposit_light_client_stages_on_stock_install_and_with_cli() {
    let (mut b, root) = fresh_bridge("lc-deposit");
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();
    let mock = V8MockEth::new(&v8);
    let anchor_block = mock.anchor_block.clone();
    b.eth_override = Some(Box::new(mock));
    let mock_lez = V8MockLez::new(&v8);
    let anchor_recorded = mock_lez.anchor_recorded.clone();
    let store_present = mock_lez.store_present.clone();
    b.relayed.rpc_override = Some(Arc::new(mock_lez));

    // Seed a stored deposit whose commitment matches the mock Sepolia Deposit event at block 12_200_500.
    let mut dep = store::new_deposit(
        &eth::addr_hex(&v8.tokens[1].eth_token),
        "dUSDC",
        0,
        100_000_000,
        "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
        "private",
        DEPOSIT_COMMITMENT,
        "0x1111111111111111111111111111111111111111111111111111111111111111",
        "wallet",
    );
    dep["chain_id"] = json!(v8.chain_id);
    dep["vault"] = json!(eth::addr_hex(&v8.vault));
    dep["deployment"] = json!(v8.name);
    dep["nullifier"] = json!("0x2222222222222222222222222222222222222222222222222222222222222222");
    dep["nullifier_pre_fix"] = json!("0x3333333333333333333333333333333333333333333333333333333333333333");
    let dep_id = dep["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(dep).unwrap();

    // A. Stock install (no lez-bridge CLI configured): reads light client natively from LEZ!
    // Light client behind deposit block (12_200_200 < 12_200_500).
    let reg_stock = ok(&b.registry());
    assert_eq!(reg_stock["attestation"]["anchor_block"], 12_200_200);
    assert_eq!(reg_stock["attestation"]["finalized_slot"], 11_858_080);
    assert_eq!(reg_stock["attestation"]["updates"], 180);
    assert_eq!(reg_stock["attestation"]["anchor_recorded"], true);
    assert_eq!(reg_stock["attestation_status"]["checked"], true);
    assert_eq!(reg_stock["attestation_status"]["cli_missing"], false);

    let deps_stock = ok(&b.deposits());
    assert_eq!(deps_stock["light_client"]["checked"], true);
    assert_eq!(deps_stock["light_client"]["anchor_block"], 12_200_200);
    let row_stock = &deps_stock["deposits"][0];
    assert_eq!(row_stock["stage"], "finalized");
    let st = row_stock["stage_text"].as_str().unwrap();
    assert!(st.contains("waiting for the light client to pass Ethereum block 12200500"), "{st}");
    assert!(st.contains("now at block 12200200"), "{st}");
    assert!(st.contains("about every 4 h"), "{st}");
    assert!(!st.contains("can't check"), "{st}");

    let recv_stock = ok(&b.receive_status(dep_id.clone()));
    assert_eq!(recv_stock["stage"], "final");
    assert_eq!(recv_stock["light_client"]["checked"], true);
    assert_eq!(recv_stock["light_client"]["anchor_block"], 12_200_200);
    assert_eq!(recv_stock["light_client"]["beacon_slot"], 11_858_080);
    assert_eq!(recv_stock["light_client"]["updates"], 180);
    assert_eq!(recv_stock["light_client"]["anchor_recorded"], true);
    // 1 bridge_config + 2 light-client accounts (store + anchor).
    assert_eq!(recv_stock["reads"]["lez"], 3, "the claim number is not asked about");
    let rt = recv_stock["text"].as_str().unwrap();
    assert!(rt.contains("waiting for the light client to pass Ethereum block 12200500"), "{rt}");
    assert!(rt.contains("now at block 12200200"), "{rt}");
    assert!(!rt.contains("can't check"), "{rt}");

    // B. Stock install, light client past deposit block (12_200_550 >= 12_200_500): claimable!
    *anchor_block.lock().unwrap() = 12_200_550;
    b.registry_cache = None;

    let deps_stock_past = ok(&b.deposits());
    let row_stock_past = &deps_stock_past["deposits"][0];
    assert_eq!(row_stock_past["stage"], "waiting", "{row_stock_past}");
    assert_eq!(row_stock_past["light_client"]["anchor_block"], 12_200_550);
    assert_eq!(row_stock_past["light_client"]["waiting_for_block"], Value::Null);

    let recv_stock_past = ok(&b.receive_status(dep_id.clone()));
    assert_eq!(recv_stock_past["stage"], "waiting", "{recv_stock_past}");
    assert!(recv_stock_past["text"].as_str().unwrap().contains("Waiting (privacy), ready at"), "{recv_stock_past}");
    assert!(!recv_stock_past["text"].as_str().unwrap().contains("Arrived:"), "{recv_stock_past}");
    assert_eq!(recv_stock_past["light_client"]["anchor_block"], 12_200_550);
    // pre_fix cached: 2 light-client accounts, never the claim number.
    assert_eq!(recv_stock_past["reads"]["lez"], 2);

    // C. Stock install when anchor account is absent (not recorded): stays "final", not claimable.
    *anchor_recorded.lock().unwrap() = false;
    let recv_unrecorded = ok(&b.receive_status(dep_id.clone()));
    assert_eq!(recv_unrecorded["stage"], "final");
    assert_eq!(recv_unrecorded["light_client"]["anchor_recorded"], false);
    assert_eq!(recv_unrecorded["reads"]["lez"], 2);
    *anchor_recorded.lock().unwrap() = true;

    // D. Stock install when store account is missing on LEZ: plain error, 1 light-client read counted.
    *store_present.lock().unwrap() = false;
    let recv_missing = ok(&b.receive_status(dep_id.clone()));
    assert_eq!(recv_missing["stage"], "final");
    assert_eq!(recv_missing["light_client"]["checked"], false);
    assert_eq!(recv_missing["reads"]["lez"], 1); // 1 store read
    assert!(recv_missing["light_client"]["reason"].as_str().unwrap().contains("no light-client store"));
    *store_present.lock().unwrap() = true;

    // E. With CLI configured, CLI path (`attest show`) stays intact!
    *anchor_block.lock().unwrap() = 12_200_200;
    let (prog, wallet_dir, log) = install_fake_cli(&root);
    ok(&b.set_cli(prog.display().to_string(), wallet_dir.display().to_string()));
    b.registry_cache = None;

    let reg_cli = ok(&b.registry());
    assert_eq!(reg_cli["attestation"]["anchor_block"], 12_200_200);
    assert!(reg_cli["attestation"]["updater"].as_str().unwrap().contains("about every 4 h"));

    let deps_behind = ok(&b.deposits());
    let row_behind = &deps_behind["deposits"][0];
    assert_eq!(row_behind["stage"], "finalized");
    assert_eq!(row_behind["light_client"]["checked"], true);
    assert_eq!(row_behind["light_client"]["anchor_block"], 12_200_200);
    assert_eq!(row_behind["light_client"]["waiting_for_block"], 12_200_500);
    let st_b = row_behind["stage_text"].as_str().unwrap();
    assert!(st_b.contains("waiting for the light client to pass Ethereum block 12200500"), "{st_b}");
    assert!(st_b.contains("now at block 12200200"), "{st_b}");
    assert!(st_b.contains("about every 4 h"), "{st_b}");

    let recv_behind = ok(&b.receive_status(dep_id.clone()));
    assert_eq!(recv_behind["stage"], "final");
    assert_eq!(recv_behind["light_client"]["anchor_block"], 12_200_200);
    assert_eq!(recv_behind["reads"]["lez"], 0); // the CLI read attest; the claim number is asked of nobody
    assert!(recv_behind["text"].as_str().unwrap().contains("now at block 12200200"));
    let cli_log = std::fs::read_to_string(&log).unwrap();
    assert!(cli_log.contains("attest show"), "CLI path must still call attest show:\n{cli_log}");

    // F. With CLI configured, light client past deposit block (12_200_550 >= 12_200_500).
    *anchor_block.lock().unwrap() = 12_200_550;
    b.registry_cache = None;

    let deps_past = ok(&b.deposits());
    let row_past = &deps_past["deposits"][0];
    assert_eq!(row_past["stage"], "waiting", "{row_past}");
    assert_eq!(row_past["light_client"]["anchor_block"], 12_200_550);
    assert_eq!(row_past["light_client"]["waiting_for_block"], Value::Null);

    let recv_past = ok(&b.receive_status(dep_id));
    assert_eq!(recv_past["stage"], "waiting", "{recv_past}");
    assert_eq!(recv_past["light_client"]["anchor_block"], 12_200_550);

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn v8_proof_rpc_defaults_to_thirdweb_never_publicnode_and_passes_it_to_claim_material() {
    let mut cfg = Config::default();
    assert_eq!(cfg.proof_rpc_for(11_155_111), Some(config::DEFAULT_SEPOLIA_PROOF_RPC));
    assert_eq!(config::DEFAULT_SEPOLIA_PROOF_RPC, "https://sepolia.rpc.thirdweb.com");

    // Even if eth_proof_rpc has no Sepolia entry (or holds publicnode from an older file),
    // proof_rpc_for(11155111) never falls back to publicnode.
    cfg.eth_proof_rpc.clear();
    assert_eq!(cfg.proof_rpc_for(11_155_111), Some("https://sepolia.rpc.thirdweb.com"));
    cfg.eth_proof_rpc = vec![(11_155_111, "https://ethereum-sepolia-rpc.publicnode.com".into())];
    assert_eq!(cfg.proof_rpc_for(11_155_111), Some("https://sepolia.rpc.thirdweb.com"));

    // Setting publicnode as Sepolia proof RPC is refused; a custom archive RPC is accepted.
    let (mut b, root) = fresh_bridge("proof-rpc");
    let refused = err(&b.set_eth_proof_rpc("11155111".into(), "https://ethereum-sepolia-rpc.publicnode.com".into()));
    assert!(refused.to_ascii_lowercase().contains("publicnode"), "{refused}");

    ok(&b.set_eth_proof_rpc("11155111".into(), "https://sepolia.rpc.thirdweb.com".into()));
    assert_eq!(b.cfg.proof_rpc_for(11_155_111), Some("https://sepolia.rpc.thirdweb.com"));

    // Verify claim_material invokes fetch_material with thirdweb (not publicnode).
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();
    let mock = V8MockEth::new(&v8);
    *mock.anchor_block.lock().unwrap() = 12_200_550;
    b.eth_override = Some(Box::new(mock));
    b.relayed.rpc_override = Some(Arc::new(V8MockLez::new(&v8)));
    let (prog, wallet_dir, log) = install_fake_cli(&root);
    ok(&b.set_cli(prog.display().to_string(), wallet_dir.display().to_string()));
    b.registry_cache = None;

    let dep = store::new_deposit(
        &eth::addr_hex(&v8.tokens[1].eth_token),
        "dUSDC",
        0,
        100_000_000,
        "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
        "private",
        DEPOSIT_COMMITMENT,
        "0x1111111111111111111111111111111111111111111111111111111111111111",
        "wallet",
    );
    match b.claim_material(&dep).unwrap() {
        ClaimMaterial::Ready { .. } => {}
        ClaimMaterial::Reading(_) => panic!("expected Ready"),
    }
    let argv = std::fs::read_to_string(&log).unwrap();
    assert!(argv.contains("--eth-rpc https://sepolia.rpc.thirdweb.com"), "expected thirdweb proof RPC in argv:\n{argv}");
    assert!(!argv.contains("publicnode"), "must never send eth_getProof to publicnode:\n{argv}");

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn v8_claim_material_fetches_header_and_proof_natively_without_cli_and_caches() {
    let vec: Value = serde_json::from_str(include_str!("../testdata/attested-claim-v1.json")).unwrap();
    let header_doc: Value = serde_json::from_str(include_str!("../testdata/eth/attested/header.json")).unwrap();
    let proof_doc: Value = serde_json::from_str(include_str!("../testdata/eth/attested/proof.json")).unwrap();
    let deposits_logs: Vec<Value> = serde_json::from_str(include_str!("../testdata/eth/attested/deposits.json")).unwrap();
    let inp = &vec["inputs"];
    let exp = &vec["expected"];

    let mut v8_val: Value = serde_json::from_str(V8_FIXTURE).unwrap();
    v8_val["vault"] = inp["vault"].clone();
    v8_val["vault_create_block"] = json!(12_143_640);
    v8_val["cfg_id"] = inp["cfg_id"].clone();
    v8_val["bridge_program"] = inp["bridge_program"].clone();
    v8_val["token_program"] = inp["token_program"].clone();
    v8_val["attest_program"] = inp["attest_program"].clone();
    v8_val["attest_instance"] = inp["attest_instance"].clone();
    v8_val["tokens"] = json!([{
        "eth_token": inp["eth_token"],
        "symbol": "ETH",
        "decimals": 18,
        "definition": inp["definition"],
        "denoms": ["10000000000000000", "100000000000000000", "1000000000000000000"]
    }]);

    struct RealVectorEth {
        vault: [u8; 20],
        cfg_id: [u8; 32],
        header: Value,
        proof: Value,
        logs: Vec<Value>,
        fail_proof_window: Arc<Mutex<bool>>,
        header_calls: Arc<AtomicUsize>,
        proof_calls: Arc<AtomicUsize>,
    }

    impl EthSource for RealVectorEth {
        fn describe(&self) -> String {
            "real-vector-sepolia".into()
        }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            let sel = &data[..4];
            if *to == self.vault {
                if sel == selector("depositCount()") {
                    return Ok(word_u64(self.logs.len() as u64).to_vec());
                }
                if sel == selector("cfgId()") {
                    return Ok(self.cfg_id.to_vec());
                }
                if sel == selector("tokenConfig(address)") {
                    let mut out = Vec::new();
                    out.extend_from_slice(&word_u64(1)); // registered
                    out.extend_from_slice(&word_u64(0)); // deposits_frozen
                    out.extend_from_slice(&word_u64(0)); // releases_frozen
                    out.extend_from_slice(&word_u64(18)); // decimals
                    out.extend_from_slice(&word_u64(0)); // release_delay_s
                    out.extend_from_slice(&word_u64(9 * 32)); // denoms offset
                    out.extend_from_slice(&word_u64(13 * 32)); // deposit_fees offset
                    out.extend_from_slice(&word_u64(17 * 32)); // withdraw_fees offset
                    out.extend_from_slice(&word_u64(0)); // accrued_fees
                    out.extend_from_slice(&word_u64(3));
                    for d in [10_000_000_000_000_000u128, 100_000_000_000_000_000, 1_000_000_000_000_000_000] {
                        let mut w = [0u8; 32];
                        w[16..].copy_from_slice(&d.to_be_bytes());
                        out.extend_from_slice(&w);
                    }
                    out.extend_from_slice(&word_u64(3));
                    for _ in 0..3 { out.extend_from_slice(&word_u64(0)); }
                    out.extend_from_slice(&word_u64(3));
                    for _ in 0..3 { out.extend_from_slice(&word_u64(0)); }
                    return Ok(out);
                }
                if sel == selector("relayFeeMenu(address,uint32)") {
                    let mut out = Vec::new();
                    out.extend_from_slice(&word_u64(32));
                    out.extend_from_slice(&word_u64(0));
                    return Ok(out);
                }
                if sel == selector("globalCapState()") || sel == selector("capState(address)") {
                    let mut out = Vec::with_capacity(5 * 32);
                    out.extend_from_slice(&word_u64(86_400));
                    for _ in 0..4 { out.extend_from_slice(&word_u64(0)); }
                    return Ok(out);
                }
                if sel == selector("releaseDelayState(address)") {
                    return Ok(vec![0u8; 3 * 32]);
                }
                if sel == selector("counters(address,uint256)") {
                    return Ok(vec![0u8; 4 * 32]);
                }
                if sel == selector("verifier()") {
                    return Ok(vec![0u8; 32]);
                }
                return Ok(word_u64(0).to_vec());
            }
            Err("unexpected eth_call".into())
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            let num = match tag {
                "finalized" => 12_396_400,
                "latest" => 12_396_450,
                _ => 12_396_357,
            };
            Ok(eth::BlockInfo { number: num, hash: format!("0x{num:064x}"), timestamp: now_ms() / 1000 - 300 })
        }
        fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
            if hash.eq_ignore_ascii_case(self.header["hash"].as_str().unwrap()) {
                return Ok(Some(eth::BlockInfo {
                    number: 12_396_357,
                    hash: self.header["hash"].as_str().unwrap().to_owned(),
                    timestamp: 0x6b2bc4d4,
                }));
            }
            Ok(None)
        }
        fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> {
            self.header_calls.fetch_add(1, Ordering::SeqCst);
            if hash.eq_ignore_ascii_case(self.header["hash"].as_str().unwrap()) {
                return Ok(Some(self.header.clone()));
            }
            Ok(None)
        }
        fn get_proof(&self, _address: &[u8; 20], _keys: &[[u8; 32]], _block_number: u64) -> Result<Value, String> {
            self.proof_calls.fetch_add(1, Ordering::SeqCst);
            if *self.fail_proof_window.lock().unwrap() {
                return Err("distance to target block exceeds maximum proof window".into());
            }
            Ok(self.proof.clone())
        }
        fn logs(&self, to: &[u8; 20], _topic0: &[u8; 32], from: u64, to_blk: u64) -> Result<Vec<Value>, String> {
            if *to != self.vault {
                return Ok(Vec::new());
            }
            Ok(self
                .logs
                .iter()
                .filter(|l| {
                    let n = u64::from_str_radix(l["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                    (from..=to_blk).contains(&n)
                })
                .cloned()
                .collect())
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    let (mut b, root) = fresh_bridge("native-mat");
    ok(&b.use_deployment(v8_val.to_string()));
    let v8 = b.deployment().clone();
    assert!(b.cfg.cli.is_none(), "stock install has no CLI");

    // Mock LEZ with soak store + anchor + v8 config.
    let mut mock_lez = V8MockLez::new(&v8);
    let store_rpc: Value = serde_json::from_str(include_str!("../testdata/lc-soak/store-4xX3vd.json")).unwrap();
    let anchor_rpc: Value = serde_json::from_str(include_str!("../testdata/lc-soak/anchor-6K7iWr.json")).unwrap();
    let attest_prog_bytes = util::lez_account(&v8.attest_program).unwrap();
    let attest_inst_bytes = util::hex32(&v8.attest_instance).unwrap();
    let anchor_hash_bytes = util::hex32(inp["anchor_block_hash"].as_str().unwrap()).unwrap();
    mock_lez.store_account = lez::b58(&lez::attest_store_pda(&attest_prog_bytes, &attest_inst_bytes));
    mock_lez.store_bytes = lez::actor_state(&store_rpc["result"], &v8.attest_program).unwrap();
    mock_lez.anchor_account = lez::b58(&lez::attest_anchor_pda(&attest_prog_bytes, &attest_inst_bytes, lez::ANCHOR_KIND_BLOCK_HASH, &anchor_hash_bytes));
    mock_lez.anchor_bytes = lez::actor_state(&anchor_rpc["result"], &v8.attest_program).unwrap();
    b.relayed.rpc_override = Some(Arc::new(mock_lez));

    let header_calls = Arc::new(AtomicUsize::new(0));
    let proof_calls = Arc::new(AtomicUsize::new(0));
    let fail_proof_window = Arc::new(Mutex::new(true));
    b.eth_override = Some(Box::new(RealVectorEth {
        vault: v8.vault,
        cfg_id: util::hex32(&v8.cfg_id).unwrap(),
        header: header_doc["result"].clone(),
        proof: proof_doc["result"].clone(),
        logs: deposits_logs,
        fail_proof_window: fail_proof_window.clone(),
        header_calls: header_calls.clone(),
        proof_calls: proof_calls.clone(),
    }));

    let dep = store::new_deposit(
        inp["eth_token"].as_str().unwrap(),
        "ETH",
        1,
        100_000_000_000_000_000,
        inp["claimer"].as_str().unwrap(),
        "private",
        exp["commitment_in_vault"].as_str().unwrap(),
        inp["secret"].as_str().unwrap(),
        "wallet",
    );

    // Proof window refusal preserves existing helpful error text.
    let e = b.claim_material(&dep).err().expect("proof window must fail");
    assert!(e.contains("proof window"), "{e}");
    assert!(e.contains("Public endpoints often serve only recent blocks"), "{e}");
    assert_eq!(header_calls.load(Ordering::SeqCst), 1);
    assert_eq!(proof_calls.load(Ordering::SeqCst), 1);

    // Clear proof window error: header is already cached in memory; proof fetches once.
    *fail_proof_window.lock().unwrap() = false;
    let (dir, eth_reads) = match b.claim_material(&dep).unwrap() {
        ClaimMaterial::Ready { dir, eth_reads, root: r, anchor: a, leaf_index, .. } => {
            assert_eq!(r, exp["root"].as_str().unwrap());
            assert_eq!(a, inp["anchor_block_hash"].as_str().unwrap());
            assert_eq!(leaf_index, 6);
            (dir, eth_reads)
        }
        ClaimMaterial::Reading(_) => panic!("expected Ready"),
    };
    assert_eq!(eth_reads, 1, "header served from in-memory cache; only proof fetched");
    assert_eq!(header_calls.load(Ordering::SeqCst), 1);
    assert_eq!(proof_calls.load(Ordering::SeqCst), 2);
    assert_eq!(std::fs::read_to_string(dir.join("header.rlp.hex")).unwrap().trim(), format!("0x{}", exp["header_rlp"].as_str().unwrap()));
    let saved_proof: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("eth_getProof.json")).unwrap()).unwrap();
    assert_eq!(saved_proof["result"]["storageProof"][0]["key"], exp["slot"]);

    // Second call hits disk cache: 0 Ethereum RPC reads.
    match b.claim_material(&dep).unwrap() {
        ClaimMaterial::Ready { eth_reads, .. } => assert_eq!(eth_reads, 0),
        ClaimMaterial::Reading(_) => panic!("expected Ready"),
    }
    assert_eq!(header_calls.load(Ordering::SeqCst), 1);
    assert_eq!(proof_calls.load(Ordering::SeqCst), 2);

    // Removing material files and clearing memory caches triggers fresh 2-read fetch.
    std::fs::remove_dir_all(&dir).unwrap();
    b.relayed.header_rlp_cache.lock().unwrap().clear();
    b.relayed.proof_cache.lock().unwrap().clear();
    match b.claim_material(&dep).unwrap() {
        ClaimMaterial::Ready { eth_reads, .. } => assert_eq!(eth_reads, 2),
        ClaimMaterial::Reading(_) => panic!("expected Ready"),
    }
    assert_eq!(header_calls.load(Ordering::SeqCst), 2);
    assert_eq!(proof_calls.load(Ordering::SeqCst), 3);

    let _ = std::fs::remove_dir_all(root);
}

fn setup_stand_in_wallet(claimer: &str, token_program: &str) {
    use crate::wallet::stand_in;
    stand_in::reset();
    stand_in::answer(
        "granted_accounts",
        json!({
            "connected": true,
            "accounts": [{ "account": format!("Private/{claimer}"), "account_kind": "private" }],
        }),
    );
    stand_in::answer(
        "token_sources",
        json!([{ "token_program": token_program }]),
    );
    stand_in::handle("propose_private_call", |_| {
        json!({
            "success": true,
            "value": { "request": "pc-v8-1", "state": "pending", "check": "running" },
            "error": null,
        })
    });
    stand_in::answer(
        "request_status",
        json!({ "request": "pc-v8-1", "state": "pending", "check": "ready", "phase": "approve" }),
    );
}

#[allow(clippy::too_many_arguments)]
fn encode_v8_bridge_config(
    v8: &Deployment,
    mint_frozen: bool,
    token_mint_frozen: bool,
    deposit_root_slot: u64,
    sponsor_amount: u128,
) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&util::hex32(&v8.cfg_id).unwrap());
    b.extend_from_slice(&v8.vault);
    b.extend_from_slice(&v8.chain_id.to_le_bytes());
    let lez_chain_id = v8.bridge["lez_chain_id"]
        .as_str()
        .and_then(|s| util::hex32(s).ok())
        .unwrap_or([0x42u8; 32]);
    b.extend_from_slice(&lez_chain_id);
    let zone_id = util::hex32(&v8.lez_zone_id).unwrap_or([0x55u8; 32]);
    b.extend_from_slice(&zone_id);
    b.extend_from_slice(&util::lez_account(&v8.token_program).unwrap());
    b.extend_from_slice(&[1u8; 32]); // admin
    b.push(0); // pending_admin = None
    b.extend_from_slice(&[2u8; 32]); // freezer
    b.extend_from_slice(&[3u8; 32]); // attestor
    b.push(u8::from(mint_frozen));
    b.push(0); // burn_frozen
    b.extend_from_slice(&(v8.tokens.len() as u32).to_le_bytes());
    for t in &v8.tokens {
        b.extend_from_slice(&t.eth_token);
        b.extend_from_slice(&util::lez_account(&t.definition).unwrap());
        b.push(t.decimals);
        b.extend_from_slice(&(t.denoms.len() as u32).to_le_bytes());
        for d in &t.denoms {
            b.extend_from_slice(&d.to_le_bytes());
        }
        b.extend_from_slice(&(t.denoms.len() as u32).to_le_bytes());
        for _ in &t.denoms {
            b.extend_from_slice(&0u64.to_le_bytes());
        }
        b.extend_from_slice(&(t.denoms.len() as u32).to_le_bytes());
        for _ in &t.denoms {
            b.extend_from_slice(&0u64.to_le_bytes());
        }
        b.extend_from_slice(&0u128.to_le_bytes()); // claimed_value
        b.extend_from_slice(&0u128.to_le_bytes()); // burned_value
        b.push(1); // registered
        b.push(u8::from(token_mint_frozen));
        b.push(0); // token_burn_frozen
    }
    b.push(1); // root_source = RFP-021 attestation
    b.extend_from_slice(&util::lez_account(&v8.attest_program).unwrap());
    b.extend_from_slice(&util::hex32(&v8.attest_instance).unwrap());
    b.extend_from_slice(&deposit_root_slot.to_le_bytes());
    b.extend_from_slice(&sponsor_amount.to_le_bytes());
    b
}

#[test]
fn v8_whole_plan_and_claim_native_without_cli_matches_attested_builder() {
    let (mut b, root) = fresh_bridge("whole-plan");
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();
    assert!(b.cfg.cli.is_none());

    let claimer_str = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let claimer = util::lez_account(claimer_str).unwrap();
    let secret = util::sha256(&[b"v8-whole-plan/test-secret"]);
    let cfg_id = util::hex32(&v8.cfg_id).unwrap();
    let tok = &v8.tokens[1]; // dUSDC, 6 decimals, denom 0 = 100_000_000
    let eth_token = tok.eth_token;
    let denom_index = 0u32;
    let denom = tok.denoms[0];
    let deposit_root_slot = 83u64;
    let sponsor_amount = 1_500_000u128;

    // 1. Build 3 synthetic deposits; index 1 belongs to (secret, claimer).
    let c0 = util::sha256(&[b"v8-whole-plan/other-0"]);
    let c1 = attested::commitment(&secret, &claimer, &eth_token, denom, &cfg_id);
    let c2 = util::sha256(&[b"v8-whole-plan/other-2"]);
    let comms = [c0, c1, c2];
    let blocks = [12_200_100u64, 12_200_110u64, 12_200_120u64];
    let leaves: Vec<[u8; 32]> = comms.iter().map(|c| store::deposit_leaf(&cfg_id, &eth_token, denom, c)).collect();
    let mut deposit_logs = Vec::new();
    let mut final_root = [0u8; 32];
    for i in 0..3usize {
        let p = relayed::merkle_path(&leaves[..=i], i);
        let r = relayed::merkle_root(&leaves[i], i as u64, &p);
        final_root = r;
        let mut data = Vec::with_capacity(4 * 32);
        data.extend_from_slice(&word_u64(u64::from(denom_index)));
        data.extend_from_slice(&comms[i]);
        data.extend_from_slice(&word_u64(i as u64));
        data.extend_from_slice(&r);
        deposit_logs.push(json!({
            "address": eth::addr_hex(&v8.vault),
            "blockNumber": format!("0x{:x}", blocks[i]),
            "transactionHash": format!("0x{:064x}", i + 100),
            "topics": [hex0x(&eth::deposit_topic()), hex0x(&word_address(&eth_token))],
            "data": hex0x(&data),
        }));
    }
    let path_for_1 = relayed::merkle_path(&leaves, 1);
    assert_eq!(relayed::merkle_root(&leaves[1], 1, &path_for_1), final_root);

    // 2. Build a valid synthetic MPT account + storage proof for (vault, slot, value = 1),
    //    and put its exact stateRoot into the synthetic Ethereum execution header.
    let slot = attested::deposit_root_slot_key(&final_root, deposit_root_slot);
    let (state_root, proof_json) = attested::synthetic_valid_proof_json(&v8.vault, &slot, 1);

    let anchor_number = 12_200_200u64;
    let mut header_json = json!({
        "parentHash": format!("0x{}", "11".repeat(32)),
        "sha3Uncles": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
        "miner": "0x8f614cdb61e37b6f18d9705942c93fa86b04d711",
        "stateRoot": hex0x(&state_root),
        "transactionsRoot": format!("0x{}", "33".repeat(32)),
        "receiptsRoot": format!("0x{}", "44".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0",
        "number": format!("0x{anchor_number:x}"),
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x5208",
        "timestamp": "0x6b2bc4d4",
        "extraData": "0x73796e746865746963",
        "mixHash": format!("0x{}", "55".repeat(32)),
        "nonce": "0x0000000000000000",
        "baseFeePerGas": "0x27",
        "withdrawalsRoot": format!("0x{}", "66".repeat(32)),
        "blobGasUsed": "0x0",
        "excessBlobGas": "0x0",
        "parentBeaconBlockRoot": format!("0x{}", "77".repeat(32)),
        "requestsHash": "0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    });
    let header_rlp = attested::encode_header_rlp(&header_json).unwrap();
    let anchor_hash = util::keccak(&header_rlp);
    let anchor_hex = hex0x(&anchor_hash);
    header_json["hash"] = json!(anchor_hex);

    // 4. Synthetic Ethereum RPC mock.
    struct SyntheticEth {
        vault: [u8; 20],
        cfg_id: [u8; 32],
        header: Arc<Mutex<Value>>,
        proof: Arc<Mutex<Value>>,
        logs: Vec<Value>,
        finalized: u64,
        latest: u64,
    }
    impl EthSource for SyntheticEth {
        fn describe(&self) -> String { "synthetic-v8-sepolia".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            let sel = &data[..4];
            if *to == self.vault {
                if sel == selector("depositCount()") {
                    return Ok(word_u64(self.logs.len() as u64).to_vec());
                }
                if sel == selector("cfgId()") {
                    return Ok(self.cfg_id.to_vec());
                }
                if sel == selector("tokenConfig(address)") {
                    return Ok(V8MockEth::encode_token_config());
                }
                if sel == selector("relayFeeMenu(address,uint32)") {
                    return Ok(V8MockEth::encode_empty_u256_array());
                }
                if sel == selector("globalCapState()") || sel == selector("capState(address)") {
                    let mut out = Vec::with_capacity(5 * 32);
                    out.extend_from_slice(&word_u64(86_400));
                    for _ in 0..4 { out.extend_from_slice(&word_u64(0)); }
                    return Ok(out);
                }
                if sel == selector("releaseDelayState(address)") {
                    return Ok(vec![0u8; 3 * 32]);
                }
                if sel == selector("counters(address,uint256)") {
                    return Ok(vec![0u8; 4 * 32]);
                }
                return Ok(word_u64(0).to_vec());
            }
            Err("unexpected eth_call".into())
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            let num = match tag {
                "finalized" => self.finalized,
                "latest" => self.latest,
                h if h.starts_with("0x") => u64::from_str_radix(h.trim_start_matches("0x"), 16).unwrap_or(self.finalized),
                _ => self.finalized,
            };
            Ok(eth::BlockInfo { number: num, hash: format!("0x{num:064x}"), timestamp: now_ms() / 1000 - 3_600 })
        }
        fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
            let h = self.header.lock().unwrap();
            if hash.eq_ignore_ascii_case(h["hash"].as_str().unwrap()) {
                let num = u64::from_str_radix(h["number"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                return Ok(Some(eth::BlockInfo { number: num, hash: hash.to_owned(), timestamp: 0x6b2bc4d4 }));
            }
            Ok(None)
        }
        fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> {
            let h = self.header.lock().unwrap();
            if hash.eq_ignore_ascii_case(h["hash"].as_str().unwrap()) {
                return Ok(Some(h.clone()));
            }
            Ok(None)
        }
        fn get_proof(&self, _: &[u8; 20], _: &[[u8; 32]], _: u64) -> Result<Value, String> {
            Ok(self.proof.lock().unwrap().clone())
        }
        fn logs(&self, to: &[u8; 20], _: &[u8; 32], from: u64, to_blk: u64) -> Result<Vec<Value>, String> {
            if *to != self.vault { return Ok(Vec::new()); }
            Ok(self.logs.iter().filter(|l| {
                let n = u64::from_str_radix(l["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                (from..=to_blk).contains(&n)
            }).cloned().collect())
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    // 5. Synthetic LEZ RPC mock (mutable knobs for every check in section 7).
    #[derive(Clone)]
    struct SyntheticLezState {
        config_bytes: Vec<u8>,
        float: u128,
        anchor_recorded: bool,
        nullifier_spent: bool,
        store_bytes: Vec<u8>,
        anchor_bytes: Vec<u8>,
        anchor_account: String,
        chain_channel_id: Option<[u8; 32]>,
        asked: Vec<String>,
    }
    struct SyntheticLez {
        bridge_program: String,
        config_account: String,
        attest_program: String,
        store_account: String,
        nullifier_account: String,
        state: Arc<Mutex<SyntheticLezState>>,
    }
    impl LezRpc for SyntheticLez {
        fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
            if method != "getAccount" {
                return Err(Problem::new("refused", format!("unexpected lez call {method}")));
            }
            let id = params.get(0).and_then(Value::as_str).unwrap_or("");
            let mut st = self.state.lock().unwrap();
            st.asked.push(id.to_owned());
            let (stake_pda, stake_val) = sequencer_stake_account_reply(st.chain_channel_id);
            if id == stake_pda {
                return Ok(stake_val);
            }
            if id == self.config_account {
                return Ok(json!({
                    "data": {
                        "actor_states": {
                            &self.bridge_program: st.config_bytes,
                            lez::NATIVE: st.float.to_le_bytes().to_vec(),
                        }
                    }
                }));
            }
            if id == self.store_account {
                return Ok(json!({ "data": { "actor_states": { &self.attest_program: st.store_bytes } } }));
            }
            if id == st.anchor_account && st.anchor_recorded {
                return Ok(json!({ "data": { "actor_states": { &self.attest_program: st.anchor_bytes } } }));
            }
            if id == self.nullifier_account && st.nullifier_spent {
                return Ok(json!({ "data": { "actor_states": { &self.bridge_program: [1u8] } } }));
            }
            Ok(Value::Null)
        }
        fn describe(&self) -> String { "synthetic-v8-lez".into() }
    }

    let make_lc_bytes = |ah: [u8; 32], blk_opt: Option<u64>| -> (Vec<u8>, Vec<u8>, String) {
        let ap = util::lez_account(&v8.attest_program).unwrap();
        let ai = util::hex32(&v8.attest_instance).unwrap();
        let mut s = Vec::new();
        s.extend_from_slice(&ai);
        s.extend_from_slice(&v8.chain_id.to_le_bytes());
        s.extend_from_slice(&11_858_080u64.to_le_bytes());
        s.extend_from_slice(&2_064u64.to_le_bytes());
        s.extend_from_slice(&[0x11; 32]);
        s.extend_from_slice(&[0x22; 32]);
        s.extend_from_slice(&[0x33; 32]);
        s.extend_from_slice(&[0x44; 32]);
        s.extend_from_slice(&ah);
        s.push(0); // state_root = None
        match blk_opt {
            Some(n) => { s.push(1); s.extend_from_slice(&n.to_le_bytes()); }
            None => s.push(0),
        }
        s.extend_from_slice(&[0x55; 32]);
        s.push(0); // next_committee = None
        s.extend_from_slice(&180u64.to_le_bytes());

        let mut a = Vec::new();
        a.extend_from_slice(&ai);
        a.extend_from_slice(&v8.chain_id.to_le_bytes());
        a.push(0); // BlockHash
        a.extend_from_slice(&ah);
        a.extend_from_slice(&11_858_080u64.to_le_bytes());
        a.extend_from_slice(&[0x44; 32]);
        a.push(0);

        let anchor_acct = lez::b58(&lez::attest_anchor_pda(&ap, &ai, lez::ANCHOR_KIND_BLOCK_HASH, &ah));
        (s, a, anchor_acct)
    };

    let (store_bytes, anchor_bytes, anchor_account) = make_lc_bytes(anchor_hash, None);
    let bp = util::lez_account(&v8.bridge_program).unwrap();
    let ap = util::lez_account(&v8.attest_program).unwrap();
    let ai = util::hex32(&v8.attest_instance).unwrap();
    let nf = attested::nullifier(&secret, &claimer, &eth_token, denom);
    let default_chain_id = v8.bridge["lez_chain_id"].as_str().and_then(|s| util::hex32(s).ok());
    let lez_state = Arc::new(Mutex::new(SyntheticLezState {
        config_bytes: encode_v8_bridge_config(&v8, false, false, deposit_root_slot, sponsor_amount),
        float: 50_000_000,
        anchor_recorded: true,
        nullifier_spent: false,
        store_bytes,
        anchor_bytes,
        anchor_account,
        chain_channel_id: default_chain_id,
        asked: Vec::new(),
    }));
    b.relayed.rpc_override = Some(Arc::new(SyntheticLez {
        bridge_program: v8.bridge_program.clone(),
        config_account: lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        attest_program: v8.attest_program.clone(),
        store_account: lez::b58(&lez::attest_store_pda(&ap, &ai)),
        nullifier_account: lez::b58(&lez::pda(&bp, &lez::nullifier_seed(&nf))),
        state: lez_state.clone(),
    }));
    let header_cell = Arc::new(Mutex::new(header_json.clone()));
    let proof_cell = Arc::new(Mutex::new(proof_json.clone()));
    b.eth_override = Some(Box::new(SyntheticEth {
        vault: v8.vault,
        cfg_id,
        header: header_cell.clone(),
        proof: proof_cell.clone(),
        logs: deposit_logs,
        finalized: 12_200_300,
        latest: 12_200_350,
    }));

    setup_stand_in_wallet(claimer_str, &v8.token_program);

    // Store deposit 1 (belongs to secret & claimer).
    let mut dep = store::new_deposit(
        &eth::addr_hex(&eth_token),
        "dUSDC",
        denom_index,
        denom,
        claimer_str,
        "private",
        &hex0x(&c1),
        &hex0x(&secret),
        "imported",
    );
    dep["chain_id"] = json!(v8.chain_id);
    dep["vault"] = json!(eth::addr_hex(&v8.vault));
    dep["deployment"] = json!(v8.name);
    let dep_id = dep["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(dep).unwrap();

    // A. Whole plan succeeds natively with NO CLI!
    let expected_opening = attested::recipient_opening(&secret);
    let expected_one_time = lez::b58(&attested::recipient_one_time(&claimer, &expected_opening));
    let plan = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!(plan["ok"], true, "{plan}");
    assert_eq!(plan["wallet"], "names");
    assert_eq!(plan["sponsored"], true);
    assert_eq!(plan["sponsor"], sponsor_amount.to_string());
    assert_eq!(plan["recipient_kind"], "one_time");
    assert_eq!(plan["recipient"], expected_one_time);
    assert_ne!(plan["recipient"], claimer_str);
    assert_eq!(plan["root"], hex0x(&final_root));
    assert_eq!(plan["call"]["accounts"], 7);
    assert_eq!(plan["call"]["fee_payer"], "account");
    assert_eq!(plan["reads"]["eth"], 2, "cold fetch: 1 header + 1 proof");
    let secret_hex = util::to_hex(&secret);
    assert!(!plan.to_string().contains(&secret_hex), "secret must never appear in claim_plan");
    assert!(!plan.to_string().to_lowercase().contains("lez-bridge"), "must not ask for CLI: {plan}");
    assert!(wallet::stand_in::asked().iter().all(|(m, _)| m != "propose_private_call"), "claim_plan proposes nothing");

    // Check native result and plan directly for both one-time and reveal-recipient claims.
    let stored_dep = b.store().deposit(&dep_id).unwrap();
    let emitted_one_time = b.names_claim_call_native(&stored_dep, &secret, false).unwrap().unwrap();
    assert_eq!(emitted_one_time.result["recipient_kind"], "one_time");
    assert_eq!(emitted_one_time.result["recipient"], expected_one_time);
    assert_eq!(emitted_one_time.plan["recipient_kind"], "one_time");
    assert_eq!(emitted_one_time.plan["recipient"], expected_one_time);

    let emitted_reveal = b.names_claim_call_native(&stored_dep, &secret, true).unwrap().unwrap();
    assert_eq!(emitted_reveal.result["recipient_kind"], "by_name");
    assert_eq!(emitted_reveal.result["recipient"], claimer_str);
    assert_eq!(emitted_reveal.plan["recipient_kind"], "by_name");
    assert_eq!(emitted_reveal.plan["recipient"], claimer_str);

    // B. Calling `claim` proposes the EXACT call built by Task 1's pure `attested::build_attested_claim_call`.
    let job = ok(&b.claim(dep_id.clone(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert_eq!(job["state"], "running");
    assert_eq!(job["phase"], "approve");
    assert!(!job.to_string().contains(&secret_hex), "secret must never appear in job output");

    let proposed_calls: Vec<Value> = wallet::stand_in::asked()
        .into_iter()
        .filter(|(m, _)| m == "propose_private_call")
        .map(|(_, a)| serde_json::from_str::<Value>(a[1].as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(proposed_calls.len(), 1);

    let parsed_proof = attested::parse_and_check_storage_proof(&proof_json, &v8.vault, &slot).unwrap();
    let expected_built = attested::build_attested_claim_call(&attested::AttestedCallInput {
        bridge_program: &bp,
        token_program: &util::lez_account(&v8.token_program).unwrap(),
        definition: &util::lez_account(&tok.definition).unwrap(),
        claimer: &claimer,
        eth_token: &eth_token,
        denom_index,
        denom,
        root: &final_root,
        leaf_index: 1,
        path: &path_for_1,
        secret: &secret,
        cfg_id: &cfg_id,
        source: &lez::AttestSource { attest_program: ap, attest_instance: ai, deposit_root_slot },
        vault: &v8.vault,
        evm_chain_id: v8.chain_id,
        anchor_block_hash: &anchor_hash,
        header_rlp: &header_rlp,
        proof: &parsed_proof,
        reveal_recipient: false,
        sponsor_amount,
        float: 50_000_000,
    })
    .unwrap();
    assert_eq!(proposed_calls[0], expected_built.call, "native claim must emit exact Task 1 call");

    // Secret never leaked into wallet.json or temp files.
    assert!(!std::fs::read_to_string(b.data.join("wallet.json")).unwrap().contains(&secret_hex));
    assert!(!b.data.join("tmp").exists(), "native path writes no temp secret/call files");

    // C. Check 7 refusals on the same synthetic set:
    // C1. Float below sponsor amount -> float_empty.
    lez_state.lock().unwrap().float = sponsor_amount - 1;
    let p_float = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!((p_float["ok"].as_bool(), p_float["error"]["code"].as_str()), (Some(false), Some("float_empty")), "{p_float}");
    lez_state.lock().unwrap().float = 50_000_000;

    // C2. Anchor not recorded -> anchor_not_finalized.
    lez_state.lock().unwrap().anchor_recorded = false;
    let p_unrec = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!((p_unrec["ok"].as_bool(), p_unrec["error"]["code"].as_str()), (Some(false), Some("anchor_not_finalized")), "{p_unrec}");
    lez_state.lock().unwrap().anchor_recorded = true;

    // C3. Global mint_frozen -> minting_frozen.
    lez_state.lock().unwrap().config_bytes = encode_v8_bridge_config(&v8, true, false, deposit_root_slot, sponsor_amount);
    let p_gfreeze = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!((p_gfreeze["ok"].as_bool(), p_gfreeze["error"]["code"].as_str()), (Some(false), Some("minting_frozen")), "{p_gfreeze}");

    // C4. Per-token mint_frozen -> minting_frozen_token.
    lez_state.lock().unwrap().config_bytes = encode_v8_bridge_config(&v8, false, true, deposit_root_slot, sponsor_amount);
    let p_tfreeze = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!((p_tfreeze["ok"].as_bool(), p_tfreeze["error"]["code"].as_str()), (Some(false), Some("minting_frozen_token")), "{p_tfreeze}");
    lez_state.lock().unwrap().config_bytes = encode_v8_bridge_config(&v8, false, false, deposit_root_slot, sponsor_amount);

    // C5. Deposit block > anchor block -> existing "insufficient finality" text.
    let mut earlier_hdr = header_json.clone();
    earlier_hdr["number"] = json!(format!("0x{:x}", blocks[1] - 1));
    let earlier_rlp = attested::encode_header_rlp(&earlier_hdr).unwrap();
    let earlier_hash = util::keccak(&earlier_rlp);
    earlier_hdr["hash"] = json!(hex0x(&earlier_hash));
    *header_cell.lock().unwrap() = earlier_hdr;
    let (es, ea, eacct) = make_lc_bytes(earlier_hash, Some(blocks[1] - 1));
    {
        let mut st = lez_state.lock().unwrap();
        st.store_bytes = es;
        st.anchor_bytes = ea;
        st.anchor_account = eacct;
    }
    let p_early = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!(p_early["ok"], false, "{p_early}");
    assert_eq!(p_early["error"]["code"], "anchor_not_finalized");
    assert!(p_early["error"]["message"].as_str().unwrap().contains("insufficient finality"), "{p_early}");
    // Restore valid anchor.
    *header_cell.lock().unwrap() = header_json.clone();
    let (rs, ra, racct) = make_lc_bytes(anchor_hash, None);
    {
        let mut st = lez_state.lock().unwrap();
        st.store_bytes = rs;
        st.anchor_bytes = ra;
        st.anchor_account = racct;
    }

    // C5a. M2: header JSON with a wrong `number` and a nested `result` is refused;
    //      light client `anchor_block_number` that disagrees with the verified header is refused.
    b.relayed.header_rlp_cache.lock().unwrap().clear();
    *header_cell.lock().unwrap() = json!({
        "number": "0x0",
        "hash": anchor_hex,
        "result": header_json,
    });
    let p_nested = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!((p_nested["ok"].as_bool(), p_nested["error"]["code"].as_str()), (Some(false), Some("proof_invalid")), "{p_nested}");
    *header_cell.lock().unwrap() = header_json.clone();
    b.relayed.header_rlp_cache.lock().unwrap().clear();

    let (ds, da, dacct) = make_lc_bytes(anchor_hash, Some(anchor_number + 1));
    {
        let mut st = lez_state.lock().unwrap();
        st.store_bytes = ds;
        st.anchor_bytes = da;
        st.anchor_account = dacct;
    }
    let p_disagree = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!((p_disagree["ok"].as_bool(), p_disagree["error"]["code"].as_str()), (Some(false), Some("proof_invalid")), "{p_disagree}");
    assert!(p_disagree["error"]["message"].as_str().unwrap().contains("disagrees"), "{p_disagree}");
    // Restore valid anchor.
    let (rs2, ra2, racct2) = make_lc_bytes(anchor_hash, None);
    {
        let mut st = lez_state.lock().unwrap();
        st.store_bytes = rs2;
        st.anchor_bytes = ra2;
        st.anchor_account = racct2;
    }

    // C5b. Tampered proof from proof RPC -> proof_invalid, names RPC & Settings, proposes nothing.
    let mat_dir = b.data.join("material").join(format!("{}-{}", &anchor_hex[2..14], &hex0x(&final_root)[2..14]));
    let _ = std::fs::remove_file(mat_dir.join("eth_getProof.json"));
    b.relayed.proof_cache.lock().unwrap().clear();
    let mut bad_proof = proof_json.clone();
    let mut node_bytes = util::hex_bytes(bad_proof["storageProof"][0]["proof"][0].as_str().unwrap()).unwrap();
    let last = node_bytes.len() - 1;
    node_bytes[last] ^= 0x01;
    bad_proof["storageProof"][0]["proof"][0] = json!(hex0x(&node_bytes));
    *proof_cell.lock().unwrap() = bad_proof;
    let asked_before_bad = wallet::stand_in::asked().len();
    let p_bad_proof = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!((p_bad_proof["ok"].as_bool(), p_bad_proof["error"]["code"].as_str()), (Some(false), Some("proof_invalid")), "{p_bad_proof}");
    let bad_msg = p_bad_proof["error"]["message"].as_str().unwrap();
    assert!(bad_msg.contains("https://sepolia.rpc.thirdweb.com"), "{bad_msg}");
    assert!(bad_msg.contains("Settings"), "{bad_msg}");
    assert!(bad_msg.contains("Nothing was proposed"), "{bad_msg}");
    assert!(bad_msg.to_lowercase().contains("storage proof"), "{bad_msg}");
    assert!(!mat_dir.join("eth_getProof.json").exists(), "bad proof must not be saved");
    // Cancel the earlier running job so `claim` actually re-runs names_claim_call and refuses before proposing.
    let mut wst = b.wstate().unwrap();
    wst["jobs"] = json!([]);
    b.put_wstate(&wst).unwrap();
    let claim_bad_err = err(&b.claim(dep_id.clone(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert!(claim_bad_err.contains("Nothing was proposed"), "{claim_bad_err}");
    assert!(
        wallet::stand_in::asked()[asked_before_bad..].iter().all(|(m, _)| m != "propose_private_call"),
        "tampered proof must never propose a private call"
    );
    *proof_cell.lock().unwrap() = proof_json;

    // C5c. M5: wrong chain_channel_id, pre_fix config, mismatched pinned token definition,
    //      and stored deposit deployment/vault/chain_id mismatches are all refused.
    // 1) LEZ RPC serves a different chain channel id -> wrong_chain.
    lez_state.lock().unwrap().chain_channel_id = Some([0xeeu8; 32]);
    let p_wrong_chain = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!((p_wrong_chain["ok"].as_bool(), p_wrong_chain["error"]["code"].as_str()), (Some(false), Some("wrong_chain")), "{p_wrong_chain}");
    // Missing channel id on LEZ RPC -> wrong_chain.
    lez_state.lock().unwrap().chain_channel_id = None;
    let p_no_chain = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!((p_no_chain["ok"].as_bool(), p_no_chain["error"]["code"].as_str()), (Some(false), Some("wrong_chain")), "{p_no_chain}");
    lez_state.lock().unwrap().chain_channel_id = default_chain_id;

    // 2) Pre-fix config (zero lez_chain_id) -> refused for v8 (cfg_mismatch).
    let saved_cfg_bytes = lez_state.lock().unwrap().config_bytes.clone();
    let mut pre_fix_bytes = saved_cfg_bytes.clone();
    // lez_chain_id sits at offset 32 (cfg_id) + 20 (vault) + 8 (evm_chain_id) = 60..92.
    pre_fix_bytes[60..92].fill(0);
    lez_state.lock().unwrap().config_bytes = pre_fix_bytes;
    let p_prefix = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!((p_prefix["ok"].as_bool(), p_prefix["error"]["code"].as_str()), (Some(false), Some("cfg_mismatch")), "{p_prefix}");

    // 3) Config token definition differs from deployment's pinned token definition -> cfg_mismatch.
    let mut v8_wrong_tok = v8.clone();
    v8_wrong_tok.tokens[1].definition = "11111111111111111111111111111119".to_owned();
    lez_state.lock().unwrap().config_bytes = encode_v8_bridge_config(&v8_wrong_tok, false, false, deposit_root_slot, sponsor_amount);
    let p_wrong_def = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!((p_wrong_def["ok"].as_bool(), p_wrong_def["error"]["code"].as_str()), (Some(false), Some("cfg_mismatch")), "{p_wrong_def}");
    assert!(p_wrong_def["error"]["message"].as_str().unwrap().contains("pinned token"), "{p_wrong_def}");
    lez_state.lock().unwrap().config_bytes = saved_cfg_bytes;

    // 4) Stored deposit with wrong vault, wrong chain_id, or different deployment -> refused.
    let orig_dep = b.store().deposit(&dep_id).unwrap();
    let mut bad_vault_dep = orig_dep.clone();
    bad_vault_dep["vault"] = json!("0x1111111111111111111111111111111111111111");
    b.store().put_deposit(bad_vault_dep).unwrap();
    let p_bad_vault = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!((p_bad_vault["ok"].as_bool(), p_bad_vault["error"]["code"].as_str()), (Some(false), Some("unknown_deployment")), "{p_bad_vault}");

    let mut bad_chain_dep = orig_dep.clone();
    bad_chain_dep["chain_id"] = json!(1);
    b.store().put_deposit(bad_chain_dep).unwrap();
    let p_bad_chain = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!((p_bad_chain["ok"].as_bool(), p_bad_chain["error"]["code"].as_str()), (Some(false), Some("unknown_deployment")), "{p_bad_chain}");

    let mut other_dep = orig_dep.clone();
    let v5 = b.known_deployments().into_iter().find(|d| d.name == "bridge-test-network-v5").unwrap();
    other_dep["deployment"] = json!(v5.name);
    other_dep["vault"] = json!(eth::addr_hex(&v5.vault));
    other_dep["chain_id"] = json!(v5.chain_id);
    b.store().put_deposit(other_dep).unwrap();
    let p_other_dep = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!((p_other_dep["ok"].as_bool(), p_other_dep["error"]["code"].as_str()), (Some(false), Some("cfg_mismatch")), "{p_other_dep}");

    // Restore original deposit before C6.
    b.store().put_deposit(orig_dep).unwrap();

    // C6. Between "final" and the claim, no request names the claim number: not planning, not
    //     status, not the list. The claim itself asks once, just before the wallet, and is refused.
    let claim_no = lez::b58(&lez::pda(&bp, &lez::nullifier_seed(&nf)));
    lez_state.lock().unwrap().asked.clear();
    lez_state.lock().unwrap().nullifier_spent = true;
    assert_eq!(ok(&b.claim_plan(dep_id.clone()))["ok"], true);
    assert_eq!(ok(&b.receive_status(dep_id.clone()))["stage"], "claimable");
    ok(&b.deposits());
    ok(&b.receives());
    {
        let st = lez_state.lock().unwrap();
        assert!(st.asked.len() > 3, "the reads were recorded");
        assert!(!st.asked.contains(&claim_no), "a server was told the claim number before the claim: {:?}", st.asked);
    }
    let again = json!({ "claim_early": true, "confirm_weaker": true, "after_uncertain": true }).to_string();
    let mut wst = b.wstate().unwrap();
    wst["jobs"] = json!([]);
    b.put_wstate(&wst).unwrap();
    let refused: Value = serde_json::from_str(&b.claim(dep_id.clone(), again)).unwrap();
    assert_eq!(refused["success"], false, "{refused}");
    assert!(refused["error"].as_str().unwrap().contains("claimed already"), "{refused}");
    assert_eq!(lez_state.lock().unwrap().asked.iter().filter(|a| **a == claim_no).count(), 1, "asked once, at the claim");
    assert_eq!(b.store().deposit(&dep_id).unwrap()["claimed"], true);

    // C6b. M6: a false `already_claimed` from that read is cleared by an honest receive_status()
    //      or recover() read, unless a local claim job confirmed the claim.
    lez_state.lock().unwrap().nullifier_spent = false;
    let st_honest = ok(&b.receive_status(dep_id.clone()));
    assert_eq!(st_honest["stage"], "claimable", "{st_honest}");
    assert_eq!(b.store().deposit(&dep_id).unwrap()["claimed"], false, "honest receive_status must clear false claimed flag");
    // Claim planning succeeds again once cleared.
    let p_again = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!(p_again["ok"], true, "{p_again}");

    // The same false flag once more: `recover()` clears it on an honest read.
    let mut marked = b.store().deposit(&dep_id).unwrap();
    marked["claimed"] = json!(true);
    b.store().put_deposit(marked).unwrap();
    lez_state.lock().unwrap().nullifier_spent = false;
    let secret_for_recover = secret;
    let dusdc_ctx = util::to_hex(&wallet::deposit_context(&cfg_id, &eth_token, denom));
    wallet::stand_in::handle("app_secret", move |args| {
        let (account, scope, ctx, tag, first, count) = (
            args[0].as_str().unwrap(),
            args[1].as_str().unwrap(),
            args[2].as_str().unwrap(),
            args[3].as_str().unwrap(),
            args[4].as_u64().unwrap(),
            args[5].as_u64().unwrap(),
        );
        let values: Vec<String> = (first..first + count)
            .map(|i| {
                if ctx == dusdc_ctx && i == 0 {
                    util::to_hex(&secret_for_recover)
                } else {
                    util::to_hex(&util::sha256(&[b"m6-recover-other", ctx.as_bytes(), &i.to_le_bytes()]))
                }
            })
            .collect();
        json!({ "success": true, "value": { "granted": true, "account": account, "scope": scope, "tag": tag, "first": first, "values": values } })
    });
    let rec_out = ok(&b.recover(format!("Private/{claimer_str}"), "20".into()));
    let found_rec = rec_out["found"].as_array().unwrap();
    assert_eq!(found_rec.len(), 1, "{rec_out}");
    assert_eq!(found_rec[0]["id"], dep_id);
    assert_ne!(found_rec[0]["stage"], "claimed", "{rec_out}");
    assert_eq!(b.store().deposit(&dep_id).unwrap()["claimed"], false, "honest recover() must clear false claimed flag");

    // When a local claim job of this install confirmed the claim, an empty nullifier read does NOT clear `claimed`.
    let mut d_local = b.store().deposit(&dep_id).unwrap();
    d_local["claimed"] = json!(true);
    b.store().put_deposit(d_local).unwrap();
    let mut wst = b.wstate().unwrap();
    wst["jobs"] = json!([{
        "id": "wr-local-confirmed",
        "kind": "claim",
        "subject": dep_id,
        "state": "done",
        "phase": "done",
        "started": 1,
        "finished": 2
    }]);
    b.put_wstate(&wst).unwrap();
    let _ = ok(&b.receive_status(dep_id.clone()));
    assert_eq!(b.store().deposit(&dep_id).unwrap()["claimed"], true, "locally confirmed claim must stay claimed after receive_status");
    let rec_confirmed = ok(&b.recover(format!("Private/{claimer_str}"), "20".into()));
    assert_eq!(rec_confirmed["found"][0]["stage"], "claimed", "{rec_confirmed}");
    assert_eq!(b.store().deposit(&dep_id).unwrap()["claimed"], true, "locally confirmed claim must stay claimed after recover");

    wallet::stand_in::reset();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn v8_real_vector_files_with_synthetic_secret_refuse_at_commitment_check() {
    let vec: Value = serde_json::from_str(include_str!("../testdata/attested-claim-v1.json")).unwrap();
    let header_doc: Value = serde_json::from_str(include_str!("../testdata/eth/attested/header.json")).unwrap();
    let proof_doc: Value = serde_json::from_str(include_str!("../testdata/eth/attested/proof.json")).unwrap();
    let deposits_logs: Vec<Value> = serde_json::from_str(include_str!("../testdata/eth/attested/deposits.json")).unwrap();
    let inp = &vec["inputs"];
    let exp = &vec["expected"];

    let mut v8_val: Value = serde_json::from_str(V8_FIXTURE).unwrap();
    v8_val["vault"] = inp["vault"].clone();
    v8_val["vault_create_block"] = json!(12_143_640);
    v8_val["cfg_id"] = inp["cfg_id"].clone();
    v8_val["bridge_program"] = inp["bridge_program"].clone();
    v8_val["token_program"] = inp["token_program"].clone();
    v8_val["attest_program"] = inp["attest_program"].clone();
    v8_val["attest_instance"] = inp["attest_instance"].clone();
    v8_val["tokens"] = json!([{
        "eth_token": inp["eth_token"],
        "symbol": "ETH",
        "decimals": 18,
        "definition": inp["definition"],
        "denoms": ["10000000000000000", "100000000000000000", "1000000000000000000"]
    }]);

    let (mut b, root) = fresh_bridge("real-vec-refuse");
    ok(&b.use_deployment(v8_val.to_string()));
    let v8 = b.deployment().clone();
    assert!(b.cfg.cli.is_none());

    let mut mock_lez = V8MockLez::new(&v8);
    let store_rpc: Value = serde_json::from_str(include_str!("../testdata/lc-soak/store-4xX3vd.json")).unwrap();
    let anchor_rpc: Value = serde_json::from_str(include_str!("../testdata/lc-soak/anchor-6K7iWr.json")).unwrap();
    let ap = util::lez_account(&v8.attest_program).unwrap();
    let ai = util::hex32(&v8.attest_instance).unwrap();
    let ah = util::hex32(inp["anchor_block_hash"].as_str().unwrap()).unwrap();
    mock_lez.store_account = lez::b58(&lez::attest_store_pda(&ap, &ai));
    mock_lez.store_bytes = lez::actor_state(&store_rpc["result"], &v8.attest_program).unwrap();
    mock_lez.anchor_account = lez::b58(&lez::attest_anchor_pda(&ap, &ai, lez::ANCHOR_KIND_BLOCK_HASH, &ah));
    mock_lez.anchor_bytes = lez::actor_state(&anchor_rpc["result"], &v8.attest_program).unwrap();
    b.relayed.rpc_override = Some(Arc::new(mock_lez));

    struct RealEth {
        vault: [u8; 20],
        cfg_id: [u8; 32],
        header: Value,
        proof: Value,
        logs: Vec<Value>,
    }
    impl EthSource for RealEth {
        fn describe(&self) -> String { "real-sepolia".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            let sel = &data[..4];
            if *to == self.vault {
                if sel == selector("depositCount()") {
                    return Ok(word_u64(self.logs.len() as u64).to_vec());
                }
                if sel == selector("cfgId()") {
                    return Ok(self.cfg_id.to_vec());
                }
                if sel == selector("tokenConfig(address)") {
                    let mut out = Vec::new();
                    out.extend_from_slice(&word_u64(1));
                    out.extend_from_slice(&word_u64(0));
                    out.extend_from_slice(&word_u64(0));
                    out.extend_from_slice(&word_u64(18));
                    out.extend_from_slice(&word_u64(0));
                    out.extend_from_slice(&word_u64(9 * 32));
                    out.extend_from_slice(&word_u64(13 * 32));
                    out.extend_from_slice(&word_u64(17 * 32));
                    out.extend_from_slice(&word_u64(0));
                    out.extend_from_slice(&word_u64(3));
                    for d in [10_000_000_000_000_000u128, 100_000_000_000_000_000, 1_000_000_000_000_000_000] {
                        let mut w = [0u8; 32];
                        w[16..].copy_from_slice(&d.to_be_bytes());
                        out.extend_from_slice(&w);
                    }
                    out.extend_from_slice(&word_u64(3));
                    for _ in 0..3 { out.extend_from_slice(&word_u64(0)); }
                    out.extend_from_slice(&word_u64(3));
                    for _ in 0..3 { out.extend_from_slice(&word_u64(0)); }
                    return Ok(out);
                }
                if sel == selector("relayFeeMenu(address,uint32)") {
                    return Ok(V8MockEth::encode_empty_u256_array());
                }
                if sel == selector("globalCapState()") || sel == selector("capState(address)") {
                    let mut out = Vec::with_capacity(5 * 32);
                    out.extend_from_slice(&word_u64(86_400));
                    for _ in 0..4 { out.extend_from_slice(&word_u64(0)); }
                    return Ok(out);
                }
                if sel == selector("releaseDelayState(address)") { return Ok(vec![0u8; 3 * 32]); }
                if sel == selector("counters(address,uint256)") { return Ok(vec![0u8; 4 * 32]); }
                return Ok(word_u64(0).to_vec());
            }
            Err("unexpected eth_call".into())
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            let num = match tag {
                "finalized" => 12_396_400,
                "latest" => 12_396_450,
                _ => 12_396_357,
            };
            Ok(eth::BlockInfo { number: num, hash: format!("0x{num:064x}"), timestamp: now_ms() / 1000 - 300 })
        }
        fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
            if hash.eq_ignore_ascii_case(self.header["hash"].as_str().unwrap()) {
                return Ok(Some(eth::BlockInfo { number: 12_396_357, hash: hash.to_owned(), timestamp: 0x6b2bc4d4 }));
            }
            Ok(None)
        }
        fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> {
            if hash.eq_ignore_ascii_case(self.header["hash"].as_str().unwrap()) {
                return Ok(Some(self.header.clone()));
            }
            Ok(None)
        }
        fn get_proof(&self, _: &[u8; 20], _: &[[u8; 32]], _: u64) -> Result<Value, String> {
            Ok(self.proof.clone())
        }
        fn logs(&self, to: &[u8; 20], _: &[u8; 32], from: u64, to_blk: u64) -> Result<Vec<Value>, String> {
            if *to != self.vault { return Ok(Vec::new()); }
            Ok(self.logs.iter().filter(|l| {
                let n = u64::from_str_radix(l["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                (from..=to_blk).contains(&n)
            }).cloned().collect())
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    b.eth_override = Some(Box::new(RealEth {
        vault: v8.vault,
        cfg_id: util::hex32(&v8.cfg_id).unwrap(),
        header: header_doc["result"].clone(),
        proof: proof_doc["result"].clone(),
        logs: deposits_logs,
    }));

    setup_stand_in_wallet(inp["claimer"].as_str().unwrap(), &v8.token_program);

    let mut dep = store::new_deposit(
        inp["eth_token"].as_str().unwrap(),
        "ETH",
        1,
        100_000_000_000_000_000,
        inp["claimer"].as_str().unwrap(),
        "private",
        exp["commitment_in_vault"].as_str().unwrap(),
        inp["secret"].as_str().unwrap(),
        "imported",
    );
    dep["chain_id"] = json!(v8.chain_id);
    dep["vault"] = json!(eth::addr_hex(&v8.vault));
    dep["deployment"] = json!(v8.name);
    let dep_id = dep["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(dep).unwrap();

    // Real Sepolia files + synthetic secret must refuse plainly at the commitment check.
    let plan = ok(&b.claim_plan(dep_id));
    assert_eq!(plan["ok"], false, "{plan}");
    assert_eq!(plan["error"]["code"], "wrong_leaf", "{plan}");
    let msg = plan["error"]["message"].as_str().unwrap();
    assert!(msg.contains("commitment"), "expected plain commitment refusal: {msg}");
    assert!(!msg.contains(inp["secret"].as_str().unwrap().trim_start_matches("0x")), "secret must not leak in error");

    wallet::stand_in::reset();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn v8_proof_trie_failure_refuses_fresh_cached_and_refetches_corrupted_saved_file() {
    let negatives: Value =
        serde_json::from_str(include_str!("../testdata/eth/attested/proof-negatives-v1.json")).unwrap();
    let vec: Value = serde_json::from_str(include_str!("../testdata/attested-claim-v1.json")).unwrap();
    let header_doc: Value = serde_json::from_str(include_str!("../testdata/eth/attested/header.json")).unwrap();
    let deposits_logs: Vec<Value> = serde_json::from_str(include_str!("../testdata/eth/attested/deposits.json")).unwrap();
    let inp = &vec["inputs"];
    let exp = &vec["expected"];

    let cases = negatives["cases"].as_array().unwrap();
    let good_proof = cases.iter().find(|c| c["name"] == "original").unwrap()["proof"].clone();
    let bad_storage_proof = cases.iter().find(|c| c["name"] == "storage_leaf_byte_flipped").unwrap()["proof"].clone();
    let bad_account_proof = cases.iter().find(|c| c["name"] == "account_middle_node_byte_flipped").unwrap()["proof"].clone();

    let mut v8_val: Value = serde_json::from_str(V8_FIXTURE).unwrap();
    v8_val["vault"] = inp["vault"].clone();
    v8_val["vault_create_block"] = json!(12_143_640);
    v8_val["cfg_id"] = inp["cfg_id"].clone();
    v8_val["bridge_program"] = inp["bridge_program"].clone();
    v8_val["token_program"] = inp["token_program"].clone();
    v8_val["attest_program"] = inp["attest_program"].clone();
    v8_val["attest_instance"] = inp["attest_instance"].clone();
    v8_val["tokens"] = json!([{
        "eth_token": inp["eth_token"],
        "symbol": "ETH",
        "decimals": 18,
        "definition": inp["definition"],
        "denoms": ["10000000000000000", "100000000000000000", "1000000000000000000"]
    }]);

    struct SwitchableProofEth {
        vault: [u8; 20],
        cfg_id: [u8; 32],
        header: Value,
        proof: Arc<Mutex<Value>>,
        logs: Vec<Value>,
        proof_calls: Arc<AtomicUsize>,
    }
    impl EthSource for SwitchableProofEth {
        fn describe(&self) -> String { "switchable-sepolia".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            let sel = &data[..4];
            if *to == self.vault {
                if sel == selector("depositCount()") { return Ok(word_u64(self.logs.len() as u64).to_vec()); }
                if sel == selector("cfgId()") { return Ok(self.cfg_id.to_vec()); }
                if sel == selector("tokenConfig(address)") {
                    let mut out = Vec::new();
                    out.extend_from_slice(&word_u64(1));
                    out.extend_from_slice(&word_u64(0));
                    out.extend_from_slice(&word_u64(0));
                    out.extend_from_slice(&word_u64(18));
                    out.extend_from_slice(&word_u64(0));
                    out.extend_from_slice(&word_u64(9 * 32));
                    out.extend_from_slice(&word_u64(13 * 32));
                    out.extend_from_slice(&word_u64(17 * 32));
                    out.extend_from_slice(&word_u64(0));
                    out.extend_from_slice(&word_u64(3));
                    for d in [10_000_000_000_000_000u128, 100_000_000_000_000_000, 1_000_000_000_000_000_000] {
                        let mut w = [0u8; 32];
                        w[16..].copy_from_slice(&d.to_be_bytes());
                        out.extend_from_slice(&w);
                    }
                    out.extend_from_slice(&word_u64(3));
                    for _ in 0..3 { out.extend_from_slice(&word_u64(0)); }
                    out.extend_from_slice(&word_u64(3));
                    for _ in 0..3 { out.extend_from_slice(&word_u64(0)); }
                    return Ok(out);
                }
                if sel == selector("relayFeeMenu(address,uint32)") {
                    return Ok(V8MockEth::encode_empty_u256_array());
                }
                if sel == selector("globalCapState()") || sel == selector("capState(address)") {
                    let mut out = Vec::with_capacity(5 * 32);
                    out.extend_from_slice(&word_u64(86_400));
                    for _ in 0..4 { out.extend_from_slice(&word_u64(0)); }
                    return Ok(out);
                }
                if sel == selector("releaseDelayState(address)") { return Ok(vec![0u8; 3 * 32]); }
                if sel == selector("counters(address,uint256)") { return Ok(vec![0u8; 4 * 32]); }
                return Ok(word_u64(0).to_vec());
            }
            Err("unexpected eth_call".into())
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            let num = match tag { "finalized" => 12_396_400, "latest" => 12_396_450, _ => 12_396_357 };
            Ok(eth::BlockInfo { number: num, hash: format!("0x{num:064x}"), timestamp: now_ms() / 1000 - 300 })
        }
        fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
            if hash.eq_ignore_ascii_case(self.header["hash"].as_str().unwrap()) {
                return Ok(Some(eth::BlockInfo { number: 12_396_357, hash: hash.to_owned(), timestamp: 0x6b2bc4d4 }));
            }
            Ok(None)
        }
        fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> {
            if hash.eq_ignore_ascii_case(self.header["hash"].as_str().unwrap()) {
                return Ok(Some(self.header.clone()));
            }
            Ok(None)
        }
        fn get_proof(&self, _: &[u8; 20], _: &[[u8; 32]], _: u64) -> Result<Value, String> {
            self.proof_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.proof.lock().unwrap().clone())
        }
        fn logs(&self, to: &[u8; 20], _: &[u8; 32], from: u64, to_blk: u64) -> Result<Vec<Value>, String> {
            if *to != self.vault { return Ok(Vec::new()); }
            Ok(self.logs.iter().filter(|l| {
                let n = u64::from_str_radix(l["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                (from..=to_blk).contains(&n)
            }).cloned().collect())
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    let (mut b, root) = fresh_bridge("trie-guards");
    ok(&b.use_deployment(v8_val.to_string()));
    let v8 = b.deployment().clone();

    let mut mock_lez = V8MockLez::new(&v8);
    let store_rpc: Value = serde_json::from_str(include_str!("../testdata/lc-soak/store-4xX3vd.json")).unwrap();
    let anchor_rpc: Value = serde_json::from_str(include_str!("../testdata/lc-soak/anchor-6K7iWr.json")).unwrap();
    let ap = util::lez_account(&v8.attest_program).unwrap();
    let ai = util::hex32(&v8.attest_instance).unwrap();
    let ah = util::hex32(inp["anchor_block_hash"].as_str().unwrap()).unwrap();
    mock_lez.store_account = lez::b58(&lez::attest_store_pda(&ap, &ai));
    mock_lez.store_bytes = lez::actor_state(&store_rpc["result"], &v8.attest_program).unwrap();
    mock_lez.anchor_account = lez::b58(&lez::attest_anchor_pda(&ap, &ai, lez::ANCHOR_KIND_BLOCK_HASH, &ah));
    mock_lez.anchor_bytes = lez::actor_state(&anchor_rpc["result"], &v8.attest_program).unwrap();
    b.relayed.rpc_override = Some(Arc::new(mock_lez));

    let current_proof = Arc::new(Mutex::new(bad_storage_proof.clone()));
    let proof_calls = Arc::new(AtomicUsize::new(0));
    b.eth_override = Some(Box::new(SwitchableProofEth {
        vault: v8.vault,
        cfg_id: util::hex32(&v8.cfg_id).unwrap(),
        header: header_doc["result"].clone(),
        proof: current_proof.clone(),
        logs: deposits_logs,
        proof_calls: proof_calls.clone(),
    }));

    let dep = store::new_deposit(
        inp["eth_token"].as_str().unwrap(),
        "ETH",
        1,
        100_000_000_000_000_000,
        inp["claimer"].as_str().unwrap(),
        "private",
        exp["commitment_in_vault"].as_str().unwrap(),
        inp["secret"].as_str().unwrap(),
        "wallet",
    );

    let anchor_hex = inp["anchor_block_hash"].as_str().unwrap();
    let root_hex = exp["root"].as_str().unwrap();
    let mat_dir = b.data.join("material").join(format!("{}-{}", &anchor_hex[2..14], &root_hex[2..14]));

    // 1. Freshly fetched tampered proof: refused before caching or writing; message names RPC, Settings, and nothing proposed.
    let e = b.claim_material(&dep).err().expect("tampered proof from RPC must fail");
    assert!(e.contains("https://sepolia.rpc.thirdweb.com"), "must name proof RPC: {e}");
    assert!(e.contains("Settings"), "must suggest another proof RPC in Settings: {e}");
    assert!(e.contains("Nothing was proposed"), "must say nothing was proposed: {e}");
    assert!(e.to_lowercase().contains("storage proof"), "must name storage proof part: {e}");
    assert!(!mat_dir.join("eth_getProof.json").exists(), "bad proof must never be written to disk");
    assert!(b.relayed.proof_cache.lock().unwrap().is_empty(), "bad proof must never be cached");
    assert_eq!(proof_calls.load(Ordering::SeqCst), 1);

    // 2. Switch RPC to valid proof -> fetches, verifies, caches, and writes to disk.
    *current_proof.lock().unwrap() = good_proof.clone();
    match b.claim_material(&dep).unwrap() {
        ClaimMaterial::Ready { eth_reads, .. } => assert_eq!(eth_reads, 1),
        ClaimMaterial::Reading(_) => panic!("expected Ready"),
    }
    assert!(mat_dir.join("eth_getProof.json").exists());
    assert_eq!(proof_calls.load(Ordering::SeqCst), 2);

    // 3. Corrupted saved file on disk while RPC returns a good proof -> deleted and re-fetched once, succeeds.
    let bad_envelope = json!({ "jsonrpc": "2.0", "id": 1, "result": bad_account_proof });
    std::fs::write(mat_dir.join("eth_getProof.json"), bad_envelope.to_string()).unwrap();
    match b.claim_material(&dep).unwrap() {
        ClaimMaterial::Ready { eth_reads, .. } => assert_eq!(eth_reads, 1, "corrupted saved file must re-fetch once"),
        ClaimMaterial::Reading(_) => panic!("expected Ready"),
    }
    assert_eq!(proof_calls.load(Ordering::SeqCst), 3);

    // 4. Corrupted saved file on disk while RPC ALSO returns a bad proof -> deleted, fetched once, refused, stays deleted.
    std::fs::write(mat_dir.join("eth_getProof.json"), bad_envelope.to_string()).unwrap();
    *current_proof.lock().unwrap() = bad_account_proof.clone();
    let e2 = b.claim_material(&dep).err().expect("corrupted saved + bad RPC must refuse");
    assert!(e2.to_lowercase().contains("account proof"), "must name account proof part: {e2}");
    assert!(e2.contains("https://sepolia.rpc.thirdweb.com"), "{e2}");
    assert!(!mat_dir.join("eth_getProof.json").exists(), "bad saved proof file must stay deleted");
    assert!(b.relayed.proof_cache.lock().unwrap().is_empty(), "proof cache must stay empty");
    assert_eq!(proof_calls.load(Ordering::SeqCst), 4, "must re-fetch only once");

    // 5. Poisoned in-memory proof_cache (with no file on disk) -> rejected, evicted, re-fetched once.
    let slot = util::hex32(exp["slot"].as_str().unwrap()).unwrap();
    b.relayed
        .proof_cache
        .lock()
        .unwrap()
        .insert((v8.chain_id, v8.vault, ah, slot), bad_storage_proof);
    *current_proof.lock().unwrap() = good_proof;
    match b.claim_material(&dep).unwrap() {
        ClaimMaterial::Ready { eth_reads, .. } => assert_eq!(eth_reads, 1, "poisoned cache must be evicted and re-fetched"),
        ClaimMaterial::Reading(_) => panic!("expected Ready"),
    }
    assert_eq!(proof_calls.load(Ordering::SeqCst), 5);

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn v8_whole_plan_refuses_when_vault_logged_root_disagrees_with_rebuilt_tree() {
    let (mut b, root) = fresh_bridge("root-mismatch");
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();
    assert!(b.cfg.cli.is_none());

    let claimer_str = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let claimer = util::lez_account(claimer_str).unwrap();
    let secret = util::sha256(&[b"v8-root-mismatch/test-secret"]);
    let cfg_id = util::hex32(&v8.cfg_id).unwrap();
    let tok = &v8.tokens[1];
    let eth_token = tok.eth_token;
    let denom_index = 0u32;
    let denom = tok.denoms[0];
    let deposit_root_slot = 83u64;
    let sponsor_amount = 1_500_000u128;

    // 3 contiguous deposits under the anchor; index 1 matches (secret, claimer).
    // Everything else is valid (including header & storage proof for the rebuilt root),
    // EXCEPT the last deposit log carries a different logged root than the rebuilt tree.
    let c0 = util::sha256(&[b"v8-root-mismatch/other-0"]);
    let c1 = attested::commitment(&secret, &claimer, &eth_token, denom, &cfg_id);
    let c2 = util::sha256(&[b"v8-root-mismatch/other-2"]);
    let comms = [c0, c1, c2];
    let blocks = [12_200_100u64, 12_200_110u64, 12_200_120u64];
    let leaves: Vec<[u8; 32]> = comms.iter().map(|c| store::deposit_leaf(&cfg_id, &eth_token, denom, c)).collect();
    let mut deposit_logs = Vec::new();
    let mut rebuilt_root = [0u8; 32];
    for i in 0..3usize {
        let p = relayed::merkle_path(&leaves[..=i], i);
        let mut logged_r = relayed::merkle_root(&leaves[i], i as u64, &p);
        rebuilt_root = logged_r;
        if i == 2 {
            // Corrupt the vault's logged root at the anchor so it disagrees with the rebuilt tree.
            logged_r[0] ^= 0xff;
        }
        let mut data = Vec::with_capacity(4 * 32);
        data.extend_from_slice(&word_u64(u64::from(denom_index)));
        data.extend_from_slice(&comms[i]);
        data.extend_from_slice(&word_u64(i as u64));
        data.extend_from_slice(&logged_r);
        deposit_logs.push(json!({
            "address": eth::addr_hex(&v8.vault),
            "blockNumber": format!("0x{:x}", blocks[i]),
            "transactionHash": format!("0x{:064x}", i + 200),
            "topics": [hex0x(&eth::deposit_topic()), hex0x(&word_address(&eth_token))],
            "data": hex0x(&data),
        }));
    }

    // Build a valid header & proof for `rebuilt_root` so that disabling the root-consistency
    // check in names_claim_call_native would cause this test to fail immediately.
    let slot = attested::deposit_root_slot_key(&rebuilt_root, deposit_root_slot);
    let (state_root, proof_json) = attested::synthetic_valid_proof_json(&v8.vault, &slot, 1);
    let anchor_number = 12_200_200u64;
    let mut header_json = json!({
        "parentHash": format!("0x{}", "11".repeat(32)),
        "sha3Uncles": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
        "miner": "0x8f614cdb61e37b6f18d9705942c93fa86b04d711",
        "stateRoot": hex0x(&state_root),
        "transactionsRoot": format!("0x{}", "33".repeat(32)),
        "receiptsRoot": format!("0x{}", "44".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0",
        "number": format!("0x{anchor_number:x}"),
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x5208",
        "timestamp": "0x6b2bc4d4",
        "extraData": "0x73796e746865746963",
        "mixHash": format!("0x{}", "55".repeat(32)),
        "nonce": "0x0000000000000000",
        "baseFeePerGas": "0x27",
        "withdrawalsRoot": format!("0x{}", "66".repeat(32)),
        "blobGasUsed": "0x0",
        "excessBlobGas": "0x0",
        "parentBeaconBlockRoot": format!("0x{}", "77".repeat(32)),
        "requestsHash": "0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    });
    let header_rlp = attested::encode_header_rlp(&header_json).unwrap();
    let anchor_hash = util::keccak(&header_rlp);
    header_json["hash"] = json!(hex0x(&anchor_hash));

    struct MismatchEth {
        vault: [u8; 20],
        cfg_id: [u8; 32],
        header: Value,
        proof: Value,
        logs: Vec<Value>,
    }
    impl EthSource for MismatchEth {
        fn describe(&self) -> String { "root-mismatch-sepolia".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            let sel = &data[..4];
            if *to == self.vault {
                if sel == selector("depositCount()") { return Ok(word_u64(self.logs.len() as u64).to_vec()); }
                if sel == selector("cfgId()") { return Ok(self.cfg_id.to_vec()); }
                if sel == selector("tokenConfig(address)") { return Ok(V8MockEth::encode_token_config()); }
                if sel == selector("relayFeeMenu(address,uint32)") { return Ok(V8MockEth::encode_empty_u256_array()); }
                if sel == selector("globalCapState()") || sel == selector("capState(address)") {
                    let mut out = Vec::with_capacity(5 * 32);
                    out.extend_from_slice(&word_u64(86_400));
                    for _ in 0..4 { out.extend_from_slice(&word_u64(0)); }
                    return Ok(out);
                }
                if sel == selector("releaseDelayState(address)") { return Ok(vec![0u8; 3 * 32]); }
                if sel == selector("counters(address,uint256)") { return Ok(vec![0u8; 4 * 32]); }
                return Ok(word_u64(0).to_vec());
            }
            Err("unexpected eth_call".into())
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            let num = match tag { "finalized" => 12_200_300, "latest" => 12_200_350, _ => 12_200_200 };
            Ok(eth::BlockInfo { number: num, hash: format!("0x{num:064x}"), timestamp: now_ms() / 1000 - 3_600 })
        }
        fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
            if hash.eq_ignore_ascii_case(self.header["hash"].as_str().unwrap()) {
                return Ok(Some(eth::BlockInfo { number: 12_200_200, hash: hash.to_owned(), timestamp: 0x6b2bc4d4 }));
            }
            Ok(None)
        }
        fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> {
            if hash.eq_ignore_ascii_case(self.header["hash"].as_str().unwrap()) {
                return Ok(Some(self.header.clone()));
            }
            Ok(None)
        }
        fn get_proof(&self, _: &[u8; 20], _: &[[u8; 32]], _: u64) -> Result<Value, String> {
            Ok(self.proof.clone())
        }
        fn logs(&self, to: &[u8; 20], _: &[u8; 32], from: u64, to_blk: u64) -> Result<Vec<Value>, String> {
            if *to != self.vault { return Ok(Vec::new()); }
            Ok(self.logs.iter().filter(|l| {
                let n = u64::from_str_radix(l["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                (from..=to_blk).contains(&n)
            }).cloned().collect())
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    let mut mock_lez = V8MockLez::new(&v8);
    mock_lez.config_bytes = encode_v8_bridge_config(&v8, false, false, deposit_root_slot, sponsor_amount);
    let ap = util::lez_account(&v8.attest_program).unwrap();
    let ai = util::hex32(&v8.attest_instance).unwrap();
    let mut store_bytes = Vec::new();
    store_bytes.extend_from_slice(&ai);
    store_bytes.extend_from_slice(&v8.chain_id.to_le_bytes());
    store_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    store_bytes.extend_from_slice(&2_064u64.to_le_bytes());
    store_bytes.extend_from_slice(&[0x11; 32]);
    store_bytes.extend_from_slice(&[0x22; 32]);
    store_bytes.extend_from_slice(&[0x33; 32]);
    store_bytes.extend_from_slice(&[0x44; 32]);
    store_bytes.extend_from_slice(&anchor_hash);
    store_bytes.push(0); // state_root = None
    store_bytes.push(1);
    store_bytes.extend_from_slice(&anchor_number.to_le_bytes());
    store_bytes.extend_from_slice(&[0x55; 32]);
    store_bytes.push(0); // next_committee = None
    store_bytes.extend_from_slice(&180u64.to_le_bytes());
    let mut anchor_bytes = Vec::new();
    anchor_bytes.extend_from_slice(&ai);
    anchor_bytes.extend_from_slice(&v8.chain_id.to_le_bytes());
    anchor_bytes.push(0); // BlockHash
    anchor_bytes.extend_from_slice(&anchor_hash);
    anchor_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    anchor_bytes.extend_from_slice(&[0x44; 32]);
    anchor_bytes.push(0);
    mock_lez.store_account = lez::b58(&lez::attest_store_pda(&ap, &ai));
    mock_lez.store_bytes = store_bytes;
    mock_lez.anchor_account = lez::b58(&lez::attest_anchor_pda(&ap, &ai, lez::ANCHOR_KIND_BLOCK_HASH, &anchor_hash));
    mock_lez.anchor_bytes = anchor_bytes;
    b.relayed.rpc_override = Some(Arc::new(mock_lez));
    b.eth_override = Some(Box::new(MismatchEth {
        vault: v8.vault,
        cfg_id,
        header: header_json,
        proof: proof_json,
        logs: deposit_logs,
    }));

    setup_stand_in_wallet(claimer_str, &v8.token_program);

    let mut dep = store::new_deposit(
        &eth::addr_hex(&eth_token),
        "dUSDC",
        denom_index,
        denom,
        claimer_str,
        "private",
        &hex0x(&c1),
        &hex0x(&secret),
        "imported",
    );
    dep["chain_id"] = json!(v8.chain_id);
    dep["vault"] = json!(eth::addr_hex(&v8.vault));
    dep["deployment"] = json!(v8.name);
    let dep_id = dep["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(dep).unwrap();

    // claim_plan must refuse with leaves_mismatch and propose nothing.
    let plan = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!(plan["ok"], false, "{plan}");
    assert_eq!(plan["error"]["code"], "leaves_mismatch", "{plan}");
    let plan_msg = plan["error"]["message"].as_str().unwrap();
    assert!(plan_msg.contains("vault's own root"), "{plan_msg}");
    assert!(
        wallet::stand_in::asked().iter().all(|(m, _)| m != "propose_private_call"),
        "claim_plan with root mismatch must propose nothing"
    );

    // claim must refuse and propose nothing.
    let claim_err = err(&b.claim(dep_id, json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert!(claim_err.contains("vault's own root"), "{claim_err}");
    assert!(
        wallet::stand_in::asked().iter().all(|(m, _)| m != "propose_private_call"),
        "claim with root mismatch must propose nothing"
    );

    wallet::stand_in::reset();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn waiting_deposit_past_anchor_never_counts_under_the_anchor_and_matches_v8_fixtures() {
    let usdc = util::eth_address("0x8888888888888888888888888888888888888804").unwrap();
    let eth_zero = [0u8; 20];
    let e_usdc = eth::DepositEvent {
        token: usdc,
        denom_index: 0,
        commitment: util::hex32("0x188c6f3a5a409e9ac4a5c69fb55213593b4b1774eadca84ede91ec44e300bacd").unwrap(),
        leaf_index: 1,
        root: [0x11; 32],
        block: 12_200_500,
        tx: "0x5ca7529743269c4ce77fe9d1f2777d6f47a96030fed4113091853be8a925598e".into(),
    };
    let e_eth = eth::DepositEvent {
        token: eth_zero,
        denom_index: 1,
        commitment: util::hex32("0xa50e0f44940eca30735460fa9b657d6ab948fc422b29b1293be0f7e5d6b7ad2e").unwrap(),
        leaf_index: 2,
        root: [0x22; 32],
        block: 12_200_501,
        tx: "0x6db863085437ad5df88ff0e2f3888e7f58ba7141ffe52241a2964cf9ba366a9f".into(),
    };
    let e_usdc_later = eth::DepositEvent {
        token: usdc,
        denom_index: 0,
        commitment: [0x33; 32],
        leaf_index: 3,
        root: [0x44; 32],
        block: 12_200_505,
        tx: "0x00".into(),
    };
    let events = vec![e_usdc.clone(), e_eth.clone(), e_usdc_later];
    let own = std::collections::HashSet::from([e_usdc.commitment, e_eth.commitment]);

    let mut d_usdc = store::new_deposit(
        "0x8888888888888888888888888888888888888804",
        "dUSDC",
        0,
        100_000_000,
        "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
        "private",
        "0x188c6f3a5a409e9ac4a5c69fb55213593b4b1774eadca84ede91ec44e300bacd",
        "",
        "wallet",
    );
    d_usdc["deposit_time"] = json!(1_794_576_000u64);
    let mut d_eth = store::new_deposit(
        "0x0000000000000000000000000000000000000000",
        "ETH",
        1,
        100_000_000_000_000_000,
        "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
        "private",
        "0xa50e0f44940eca30735460fa9b657d6ab948fc422b29b1293be0f7e5d6b7ad2e",
        "",
        "wallet",
    );
    d_eth["deposit_time"] = json!(1_794_576_012u64);

    let suggested_detail = |row: &Value| -> String {
        row["timeline"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["step"] == "suggested")
            .unwrap()["detail"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    // 1. Waiting deposits past light-client anchor (12200500/12200501 vs anchor 12200200).
    let row_usdc = deposit_status(&d_usdc, Some(&e_usdc), &events, &own, 0, 12_200_600, Some(12_200_200), true, None, true, true, "v8-fixture-testnet", &[], 1_794_576_622);
    let row_eth = deposit_status(&d_eth, Some(&e_eth), &events, &own, 0, 12_200_600, Some(12_200_200), true, None, true, true, "v8-fixture-testnet", &[], 1_794_576_622);
    assert_eq!(row_usdc["anonymity_set"], 0);
    assert_eq!(row_usdc["deposits_after"], 1);
    assert_eq!(
        suggested_detail(&row_usdc),
        "not under the anchor yet (2 deposits of this amount finalized on Ethereum; 1 arrived after yours)"
    );
    assert_eq!(row_eth["anonymity_set"], 0);
    assert_eq!(row_eth["deposits_after"], 0);
    assert_eq!(
        suggested_detail(&row_eth),
        "not under the anchor yet (1 deposit of this amount finalized on Ethereum; 0 arrived after yours)"
    );

    // 2. Waiting deposit with no light-client store yet (anchor = None).
    let row_no_store = deposit_status(
        &d_eth,
        Some(&e_eth),
        &events,
        &own,
        0,
        12_200_600,
        None,
        false,
        Some("there is no light-client store on this network yet"),
        true,
        true,
        "v8-fixture-testnet",
        &[],
        1_794_576_622,
    );
    assert_eq!(row_no_store["anonymity_set"], 0);
    assert_eq!(
        suggested_detail(&row_no_store),
        "not under the anchor yet (1 deposit of this amount finalized on Ethereum; 0 arrived after yours)"
    );

    // 3. Anchor covers block but is not recorded on LEZ yet: still not under the anchor yet.
    let row_unrec = deposit_status(&d_usdc, Some(&e_usdc), &events, &own, 0, 12_200_600, Some(12_200_550), false, None, true, true, "v8-fixture-testnet", &[], 1_794_576_622);
    assert!(suggested_detail(&row_unrec).starts_with("not under the anchor yet ("), "{row_unrec}");

    // 4. Deposit not yet finalized on Ethereum: waits for finality and the anchor.
    let row_unfin = deposit_status(&d_usdc, Some(&e_usdc), &events, &own, 0, 12_200_400, Some(12_200_200), true, None, true, true, "v8-fixture-testnet", &[], 1_794_576_622);
    assert_eq!(suggested_detail(&row_unfin), "waiting for finality on Ethereum and the anchor on Logos");

    // 5. Once anchor passes and is recorded: counts deposits under the anchor as before.
    let row_anchored = deposit_status(&d_usdc, Some(&e_usdc), &events, &own, 0, 12_200_600, Some(12_200_550), true, None, true, true, "v8-fixture-testnet", &[], 1_794_576_622);
    // Only other people's deposits count: never our own, and one fewer once someone claimed one.
    assert_eq!(row_anchored["anonymity_set"], 1);
    assert_eq!(suggested_detail(&row_anchored), "1 other deposit of this amount under the anchor; 1 arrived after yours");
    let row_claimed = deposit_status(&d_usdc, Some(&e_usdc), &events, &own, 1, 12_200_600, Some(12_200_550), true, None, true, true, "v8-fixture-testnet", &[], 1_794_576_622);
    assert_eq!(row_claimed["anonymity_set"], 0);
    let all_mine = events.iter().map(|e| e.commitment).collect();
    let row_mine = deposit_status(&d_usdc, Some(&e_usdc), &events, &all_mine, 0, 12_200_600, Some(12_200_550), true, None, true, true, "v8-fixture-testnet", &[], 1_794_576_622);
    assert_eq!(row_mine["anonymity_set"], 0, "a crowd of my own deposits hides nothing");

    // 6. The tracked v8 render fixtures say the exact same stage_text and Suggested claim time detail.
    let fx_lc: Value = serde_json::from_str(include_str!("../../../fixtures/v2-demo/deposits__v8_lc.json")).unwrap();
    let fx_no_store: Value = serde_json::from_str(include_str!("../../../fixtures/v2-demo/deposits__v8_no_store.json")).unwrap();
    assert_eq!(fx_lc["value"]["deposits"][0]["stage_text"], row_usdc["stage_text"]);
    assert_eq!(suggested_detail(&fx_lc["value"]["deposits"][0]), suggested_detail(&row_usdc));
    assert_eq!(fx_lc["value"]["deposits"][1]["stage_text"], row_eth["stage_text"]);
    assert_eq!(suggested_detail(&fx_lc["value"]["deposits"][1]), suggested_detail(&row_eth));
    assert_eq!(fx_no_store["value"]["deposits"][0]["stage_text"], row_no_store["stage_text"]);
    assert_eq!(suggested_detail(&fx_no_store["value"]["deposits"][0]), suggested_detail(&row_no_store));
}

#[test]
fn registry_marks_problems_transient_on_530_and_recovers_on_next_read() {
    use std::collections::VecDeque;

    struct ScriptedLez {
        inner: V8MockLez,
        script: Arc<Mutex<VecDeque<Result<(), lez::Problem>>>>,
    }

    impl lez::LezRpc for ScriptedLez {
        fn describe(&self) -> String {
            self.inner.describe()
        }
        fn call(&self, method: &str, params: Value) -> Result<Value, lez::Problem> {
            if let Some(next) = self.script.lock().unwrap().pop_front() {
                next?;
            }
            self.inner.call(method, params)
        }
    }

    let (mut b, root) = fresh_bridge("reg-530");
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();
    b.eth_override = Some(Box::new(V8MockEth::new(&v8)));
    let mock_lez = V8MockLez::new(&v8);
    let store_present = mock_lez.store_present.clone();
    let script: Arc<Mutex<VecDeque<Result<(), lez::Problem>>>> = Arc::new(Mutex::new(VecDeque::new()));
    b.relayed.rpc_override = Some(Arc::new(ScriptedLez { inner: mock_lez, script: script.clone() }));

    let url = "https://lez.nameswallet.app/";

    // 1. LEZ RPC answers HTTP 530 once (on bridge Config getAccount): partial + problems_transient = true.
    script.lock().unwrap().push_back(Err(lez::http_status_problem(url, "getAccount", 530, None, "")));
    let reg_530 = ok(&b.registry());
    assert_eq!(reg_530["partial"], true, "{reg_530}");
    assert_eq!(reg_530["problems_transient"], true, "{reg_530}");
    assert!(reg_530["lez"].is_null());
    assert!(reg_530["vault"].is_object());
    let probs = reg_530["problems"].as_array().unwrap();
    assert_eq!(probs.len(), 1, "{probs:?}");
    assert!(probs[0].as_str().unwrap().contains("answered HTTP 530 to getAccount"), "{probs:?}");

    // The transient partial read is not stuck in the 30 s cache: the next read clears by itself.
    let reg_ok = ok(&b.registry());
    assert_eq!(reg_ok["partial"], false, "{reg_ok}");
    assert_eq!(reg_ok["problems_transient"], false, "{reg_ok}");
    assert_eq!(reg_ok["problems"].as_array().unwrap().len(), 0);
    assert!(reg_ok["lez"].is_object());
    assert!(reg_ok["attestation"].is_object());

    // 2. Both Config and light-client store get HTTP 530: still problems_transient = true.
    b.registry_cache = None;
    {
        let mut q = script.lock().unwrap();
        q.push_back(Err(lez::http_status_problem(url, "getAccount", 530, None, "")));
        q.push_back(Err(lez::http_status_problem(url, "getAccount", 530, None, "")));
    }
    let reg_both_530 = ok(&b.registry());
    assert_eq!(reg_both_530["partial"], true);
    assert_eq!(reg_both_530["problems"].as_array().unwrap().len(), 2);
    assert_eq!(reg_both_530["problems_transient"], true);

    // 3. Mixed: transient 530 on Config + permanent missing light-client store -> problems_transient = false.
    b.registry_cache = None;
    *store_present.lock().unwrap() = false;
    script.lock().unwrap().push_back(Err(lez::http_status_problem(url, "getAccount", 530, None, "")));
    let reg_mixed = ok(&b.registry());
    assert_eq!(reg_mixed["partial"], true);
    assert_eq!(reg_mixed["problems"].as_array().unwrap().len(), 2);
    assert_eq!(reg_mixed["problems_transient"], false);
    *store_present.lock().unwrap() = true;

    // 4. Rate limit (HTTP 429 exhausting Patient budget) -> problems_transient = true.
    crate::wallet::stand_in::reset();
    b.registry_cache = None;
    {
        let mut q = script.lock().unwrap();
        // Patient waits 10 s per retry (Retry-After: 10) up to 20 s budget: 3 calls exhaust it.
        for _ in 0..3 {
            q.push_back(Err(lez::http_status_problem(url, "getAccount", 429, Some(10), r#"{"error":{"message":"slow down"}}"#)));
        }
    }
    let reg_429 = ok(&b.registry());
    assert_eq!(reg_429["partial"], true, "{reg_429}");
    assert_eq!(reg_429["problems_transient"], true, "{reg_429}");

    // 5. Non-transient HTTP 400 -> problems_transient = false.
    b.registry_cache = None;
    script.lock().unwrap().push_back(Err(lez::http_status_problem(url, "getAccount", 400, None, "")));
    let reg_400 = ok(&b.registry());
    assert_eq!(reg_400["partial"], true, "{reg_400}");
    assert_eq!(reg_400["problems_transient"], false, "{reg_400}");

    let _ = std::fs::remove_dir_all(root);
}

/// Ethereum-side registry problems use the app's existing Ethereum classifier
/// (`vault::is_transient_rpc_error`): a timeout is transient (the Overview reads again by itself),
/// a refusal is not. (Review addition for round 19.)
#[test]
fn registry_marks_ethereum_timeouts_transient_and_refusals_not() {
    struct FlakyEth {
        inner: V8MockEth,
        finalized_error: Arc<Mutex<Option<String>>>,
    }
    impl EthSource for FlakyEth {
        fn describe(&self) -> String { self.inner.describe() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> { self.inner.call(to, data) }
        fn calls(&self, to: &[u8; 20], data: &[Vec<u8>]) -> Result<Vec<Result<Vec<u8>, String>>, String> { self.inner.calls(to, data) }
        fn block(&self, tag: &str) -> Result<crate::eth::BlockInfo, String> {
            if tag == "finalized" {
                if let Some(e) = self.finalized_error.lock().unwrap().clone() {
                    return Err(e);
                }
            }
            self.inner.block(tag)
        }
        fn block_by_hash(&self, hash: &str) -> Result<Option<crate::eth::BlockInfo>, String> { self.inner.block_by_hash(hash) }
        fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> { self.inner.block_json_by_hash(hash) }
        fn get_proof(&self, a: &[u8; 20], k: &[[u8; 32]], n: u64) -> Result<Value, String> { self.inner.get_proof(a, k, n) }
        fn logs(&self, address: &[u8; 20], topic0: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> { self.inner.logs(address, topic0, from, to) }
        fn code_len(&self, address: &[u8; 20]) -> Result<usize, String> { self.inner.code_len(address) }
        fn chain_id(&self) -> Result<u64, String> { self.inner.chain_id() }
        fn history(&self, address: &[u8; 20]) -> Result<(u64, u128), String> { self.inner.history(address) }
    }

    let (mut b, root) = fresh_bridge("reg-eth-transient");
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();
    let finalized_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    b.eth_override = Some(Box::new(FlakyEth { inner: V8MockEth::new(&v8), finalized_error: finalized_error.clone() }));
    b.relayed.rpc_override = Some(Arc::new(V8MockLez::new(&v8)));

    *finalized_error.lock().unwrap() = Some(
        "the Ethereum RPC https://sepolia.example/ did not answer in time; try again, or choose another in Settings".to_owned(),
    );
    b.registry_cache = None;
    let reg = ok(&b.registry());
    assert_eq!(reg["partial"], true, "{reg}");
    assert_eq!(reg["problems_transient"], true, "{reg}");

    *finalized_error.lock().unwrap() =
        Some("https://sepolia.example/ refused eth_getBlockByNumber: invalid argument 0".to_owned());
    b.registry_cache = None;
    let reg = ok(&b.registry());
    assert_eq!(reg["partial"], true, "{reg}");
    assert_eq!(reg["problems_transient"], false, "{reg}");

    *finalized_error.lock().unwrap() = None;
    b.registry_cache = None;
    let reg = ok(&b.registry());
    assert_eq!(reg["partial"], false, "{reg}");
    assert_eq!(reg["problems_transient"], false, "{reg}");

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn v8_claim_discards_poisoned_vault_cache_and_succeeds_with_fresh_logs() {
    let (mut b, root) = fresh_bridge("m7-poisoned-cache");
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();

    let claimer_str = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let claimer = util::lez_account(claimer_str).unwrap();
    let secret = util::sha256(&[b"m7-poisoned-cache/test-secret"]);
    let cfg_id = util::hex32(&v8.cfg_id).unwrap();
    let tok = &v8.tokens[1];
    let eth_token = tok.eth_token;
    let denom_index = 0u32;
    let denom = tok.denoms[0];
    let deposit_root_slot = 83u64;
    let sponsor_amount = 1_500_000u128;

    let c0 = util::sha256(&[b"m7-poisoned-cache/other-0"]);
    let c1 = attested::commitment(&secret, &claimer, &eth_token, denom, &cfg_id);
    let comms = [c0, c1];
    let blocks = [12_200_100u64, 12_200_110u64];
    let leaves: Vec<[u8; 32]> = comms.iter().map(|c| store::deposit_leaf(&cfg_id, &eth_token, denom, c)).collect();
    let mut deposit_logs = Vec::new();
    let mut roots = Vec::new();
    for i in 0..2usize {
        let p = relayed::merkle_path(&leaves[..=i], i);
        let r = relayed::merkle_root(&leaves[i], i as u64, &p);
        roots.push(r);
        let mut data = Vec::with_capacity(4 * 32);
        data.extend_from_slice(&word_u64(u64::from(denom_index)));
        data.extend_from_slice(&comms[i]);
        data.extend_from_slice(&word_u64(i as u64));
        data.extend_from_slice(&r);
        deposit_logs.push(json!({
            "address": eth::addr_hex(&v8.vault),
            "blockNumber": format!("0x{:x}", blocks[i]),
            "transactionHash": format!("0x{:064x}", i + 300),
            "topics": [hex0x(&eth::deposit_topic()), hex0x(&word_address(&eth_token))],
            "data": hex0x(&data),
        }));
    }
    let final_root = roots[1];
    let slot = attested::deposit_root_slot_key(&final_root, deposit_root_slot);
    let (state_root, proof_json) = attested::synthetic_valid_proof_json(&v8.vault, &slot, 1);
    let anchor_number = 12_200_200u64;
    let finalized_number = 12_200_300u64;
    let mut header_json = json!({
        "parentHash": format!("0x{}", "11".repeat(32)),
        "sha3Uncles": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
        "miner": "0x8f614cdb61e37b6f18d9705942c93fa86b04d711",
        "stateRoot": hex0x(&state_root),
        "transactionsRoot": format!("0x{}", "33".repeat(32)),
        "receiptsRoot": format!("0x{}", "44".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0",
        "number": format!("0x{anchor_number:x}"),
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x5208",
        "timestamp": "0x6b2bc4d4",
        "extraData": "0x73796e746865746963",
        "mixHash": format!("0x{}", "55".repeat(32)),
        "nonce": "0x0000000000000000",
        "baseFeePerGas": "0x27",
        "withdrawalsRoot": format!("0x{}", "66".repeat(32)),
        "blobGasUsed": "0x0",
        "excessBlobGas": "0x0",
        "parentBeaconBlockRoot": format!("0x{}", "77".repeat(32)),
        "requestsHash": "0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    });
    let header_rlp = attested::encode_header_rlp(&header_json).unwrap();
    let anchor_hash = util::keccak(&header_rlp);
    header_json["hash"] = json!(hex0x(&anchor_hash));

    struct FreshLogsEth {
        vault: [u8; 20],
        cfg_id: [u8; 32],
        header: Value,
        proof: Value,
        logs: Vec<Value>,
        log_calls: Arc<AtomicUsize>,
    }
    impl EthSource for FreshLogsEth {
        fn describe(&self) -> String { "m7-fresh-sepolia".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            let sel = &data[..4];
            if *to == self.vault {
                if sel == selector("depositCount()") { return Ok(word_u64(self.logs.len() as u64).to_vec()); }
                if sel == selector("cfgId()") { return Ok(self.cfg_id.to_vec()); }
                if sel == selector("tokenConfig(address)") { return Ok(V8MockEth::encode_token_config()); }
                if sel == selector("relayFeeMenu(address,uint32)") { return Ok(V8MockEth::encode_empty_u256_array()); }
                if sel == selector("globalCapState()") || sel == selector("capState(address)") {
                    let mut out = Vec::with_capacity(5 * 32);
                    out.extend_from_slice(&word_u64(86_400));
                    for _ in 0..4 { out.extend_from_slice(&word_u64(0)); }
                    return Ok(out);
                }
                if sel == selector("releaseDelayState(address)") { return Ok(vec![0u8; 3 * 32]); }
                if sel == selector("counters(address,uint256)") { return Ok(vec![0u8; 4 * 32]); }
                return Ok(word_u64(0).to_vec());
            }
            Err("unexpected eth_call".into())
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            let num = match tag { "finalized" => 12_200_300, "latest" => 12_200_350, _ => 12_200_200 };
            Ok(eth::BlockInfo { number: num, hash: format!("0x{num:064x}"), timestamp: now_ms() / 1000 - 3_600 })
        }
        fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
            if hash.eq_ignore_ascii_case(self.header["hash"].as_str().unwrap()) {
                return Ok(Some(eth::BlockInfo { number: 12_200_200, hash: hash.to_owned(), timestamp: 0x6b2bc4d4 }));
            }
            Ok(None)
        }
        fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> {
            if hash.eq_ignore_ascii_case(self.header["hash"].as_str().unwrap()) {
                return Ok(Some(self.header.clone()));
            }
            Ok(None)
        }
        fn get_proof(&self, _: &[u8; 20], _: &[[u8; 32]], _: u64) -> Result<Value, String> {
            Ok(self.proof.clone())
        }
        fn logs(&self, to: &[u8; 20], _: &[u8; 32], from: u64, to_blk: u64) -> Result<Vec<Value>, String> {
            self.log_calls.fetch_add(1, Ordering::SeqCst);
            if *to != self.vault { return Ok(Vec::new()); }
            Ok(self.logs.iter().filter(|l| {
                let n = u64::from_str_radix(l["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                (from..=to_blk).contains(&n)
            }).cloned().collect())
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    let mut mock_lez = V8MockLez::new(&v8);
    mock_lez.config_bytes = encode_v8_bridge_config(&v8, false, false, deposit_root_slot, sponsor_amount);
    let ap = util::lez_account(&v8.attest_program).unwrap();
    let ai = util::hex32(&v8.attest_instance).unwrap();
    let mut store_bytes = Vec::new();
    store_bytes.extend_from_slice(&ai);
    store_bytes.extend_from_slice(&v8.chain_id.to_le_bytes());
    store_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    store_bytes.extend_from_slice(&2_064u64.to_le_bytes());
    store_bytes.extend_from_slice(&[0x11; 32]);
    store_bytes.extend_from_slice(&[0x22; 32]);
    store_bytes.extend_from_slice(&[0x33; 32]);
    store_bytes.extend_from_slice(&[0x44; 32]);
    store_bytes.extend_from_slice(&anchor_hash);
    store_bytes.push(0);
    store_bytes.push(1);
    store_bytes.extend_from_slice(&anchor_number.to_le_bytes());
    store_bytes.extend_from_slice(&[0x55; 32]);
    store_bytes.push(0);
    store_bytes.extend_from_slice(&180u64.to_le_bytes());
    let mut anchor_bytes = Vec::new();
    anchor_bytes.extend_from_slice(&ai);
    anchor_bytes.extend_from_slice(&v8.chain_id.to_le_bytes());
    anchor_bytes.push(0);
    anchor_bytes.extend_from_slice(&anchor_hash);
    anchor_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    anchor_bytes.extend_from_slice(&[0x44; 32]);
    anchor_bytes.push(0);
    mock_lez.store_account = lez::b58(&lez::attest_store_pda(&ap, &ai));
    mock_lez.store_bytes = store_bytes;
    mock_lez.anchor_account = lez::b58(&lez::attest_anchor_pda(&ap, &ai, lez::ANCHOR_KIND_BLOCK_HASH, &anchor_hash));
    mock_lez.anchor_bytes = anchor_bytes;

    let log_calls = Arc::new(AtomicUsize::new(0));
    b.relayed.rpc_override = Some(Arc::new(mock_lez));
    b.eth_override = Some(Box::new(FreshLogsEth {
        vault: v8.vault,
        cfg_id,
        header: header_json,
        proof: proof_json,
        logs: deposit_logs,
        log_calls: log_calls.clone(),
    }));

    setup_stand_in_wallet(claimer_str, &v8.token_program);

    let mut dep = store::new_deposit(
        &eth::addr_hex(&eth_token),
        "dUSDC",
        denom_index,
        denom,
        claimer_str,
        "private",
        &hex0x(&c1),
        &hex0x(&secret),
        "imported",
    );
    dep["chain_id"] = json!(v8.chain_id);
    dep["vault"] = json!(eth::addr_hex(&v8.vault));
    dep["deployment"] = json!(v8.name);
    let dep_id = dep["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(dep).unwrap();

    // Write a poisoned vault-logs cache with leaf 0's commitment altered (so rebuilt root != logged root).
    let cache_path = eth::vault_cache_path(&b.data, v8.chain_id, &v8.vault);
    let mut poisoned_c0 = c0;
    poisoned_c0[0] ^= 0xff;
    let write_poisoned_cache = || {
        let doc = json!({
            "version": 1,
            "chain_id": v8.chain_id,
            "vault": eth::addr_hex(&v8.vault),
            "from_block": v8.vault_create_block,
            "last_block": finalized_number,
            "events": [
                {
                    "token": eth::addr_hex(&eth_token),
                    "denom_index": denom_index,
                    "commitment": hex0x(&poisoned_c0),
                    "leaf_index": 0,
                    "root": hex0x(&roots[0]),
                    "block": blocks[0],
                    "tx": format!("0x{:064x}", 300),
                },
                {
                    "token": eth::addr_hex(&eth_token),
                    "denom_index": denom_index,
                    "commitment": hex0x(&c1),
                    "leaf_index": 1,
                    "root": hex0x(&roots[1]),
                    "block": blocks[1],
                    "tx": format!("0x{:064x}", 301),
                },
            ],
        });
        util::write_private(&cache_path, doc.to_string().as_bytes()).unwrap();
    };

    // Case A: deployment has static denoms -> load_vault_cache rejects and deletes poisoned file,
    // reads fresh logs from RPC, and claim_plan succeeds.
    write_poisoned_cache();
    let plan = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!(plan["ok"], true, "poisoned cache must be thrown away and refreshed: {plan}");
    assert!(log_calls.load(Ordering::SeqCst) > 0, "must have fetched fresh logs");
    let refreshed = util::read_json(&cache_path).expect("fresh cache written");
    assert_eq!(refreshed["events"][0]["commitment"], hex0x(&c0), "cache must now hold fresh commitment");

    // Case B: deployment without static denoms -> load_vault_cache cannot check denoms itself,
    // so names_claim_call_native catches leaves_mismatch, deletes the cache file, re-reads once, and succeeds.
    for t in &mut b.cfg.deployment.tokens {
        t.denoms.clear();
    }
    write_poisoned_cache();
    log_calls.store(0, Ordering::SeqCst);
    let plan2 = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!(plan2["ok"], true, "names_claim_call_native must delete poisoned cache and retry once: {plan2}");
    assert!(log_calls.load(Ordering::SeqCst) > 0, "must have re-read fresh logs on retry");
    let claim_out = ok(&b.claim(dep_id, json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert_eq!(claim_out["state"], "running", "{claim_out}");
    assert_eq!(claim_out["request"], "pc-v8-1", "{claim_out}");
    let refreshed2 = util::read_json(&cache_path).expect("fresh cache written after retry");
    assert_eq!(refreshed2["events"][0]["commitment"], hex0x(&c0));

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn h4_rejects_implausible_deposit_timestamps_and_keeps_claim_early_warning() {
    let (mut b, root) = fresh_bridge("h4-deposit-time");
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();

    let claimer_str = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let claimer = util::lez_account(claimer_str).unwrap();
    let secret = util::sha256(&[b"h4-deposit-time/test-secret"]);
    let cfg_id = util::hex32(&v8.cfg_id).unwrap();
    let tok = &v8.tokens[1];
    let eth_token = tok.eth_token;
    let denom_index = 0u32;
    let denom = tok.denoms[0];
    let deposit_root_slot = 83u64;
    let sponsor_amount = 1_500_000u128;

    let c0 = util::sha256(&[b"h4-deposit-time/first-0"]);
    let c1 = attested::commitment(&secret, &claimer, &eth_token, denom, &cfg_id);
    let comms = [c0, c1];
    let first_block = 12_200_100u64;
    let dep_block = 12_200_110u64;
    let blocks = [first_block, dep_block];
    let leaves: Vec<[u8; 32]> = comms.iter().map(|c| store::deposit_leaf(&cfg_id, &eth_token, denom, c)).collect();
    let mut deposit_logs = Vec::new();
    let mut final_root = [0u8; 32];
    for i in 0..2usize {
        let p = relayed::merkle_path(&leaves[..=i], i);
        let r = relayed::merkle_root(&leaves[i], i as u64, &p);
        final_root = r;
        let mut data = Vec::with_capacity(4 * 32);
        data.extend_from_slice(&word_u64(u64::from(denom_index)));
        data.extend_from_slice(&comms[i]);
        data.extend_from_slice(&word_u64(i as u64));
        data.extend_from_slice(&r);
        deposit_logs.push(json!({
            "address": eth::addr_hex(&v8.vault),
            "blockNumber": format!("0x{:x}", blocks[i]),
            "transactionHash": format!("0x{:064x}", i + 400),
            "topics": [hex0x(&eth::deposit_topic()), hex0x(&word_address(&eth_token))],
            "data": hex0x(&data),
        }));
    }
    let slot = attested::deposit_root_slot_key(&final_root, deposit_root_slot);
    let (state_root, proof_json) = attested::synthetic_valid_proof_json(&v8.vault, &slot, 1);
    let anchor_number = 12_200_200u64;
    let mut header_json = json!({
        "parentHash": format!("0x{}", "11".repeat(32)),
        "sha3Uncles": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
        "miner": "0x8f614cdb61e37b6f18d9705942c93fa86b04d711",
        "stateRoot": hex0x(&state_root),
        "transactionsRoot": format!("0x{}", "33".repeat(32)),
        "receiptsRoot": format!("0x{}", "44".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0",
        "number": format!("0x{anchor_number:x}"),
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x5208",
        "timestamp": "0x6b2bc4d4",
        "extraData": "0x73796e746865746963",
        "mixHash": format!("0x{}", "55".repeat(32)),
        "nonce": "0x0000000000000000",
        "baseFeePerGas": "0x27",
        "withdrawalsRoot": format!("0x{}", "66".repeat(32)),
        "blobGasUsed": "0x0",
        "excessBlobGas": "0x0",
        "parentBeaconBlockRoot": format!("0x{}", "77".repeat(32)),
        "requestsHash": "0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    });
    let header_rlp = attested::encode_header_rlp(&header_json).unwrap();
    let anchor_hash = util::keccak(&header_rlp);
    header_json["hash"] = json!(hex0x(&anchor_hash));

    let now_s = util::now_ms() / 1000;
    let first_block_ts = now_s - 72 * 3_600; // 72 hours ago
    let dep_block_ts = Arc::new(Mutex::new(0u64));

    struct TimestampEth {
        vault: [u8; 20],
        cfg_id: [u8; 32],
        header: Value,
        proof: Value,
        logs: Vec<Value>,
        first_block: u64,
        first_block_ts: u64,
        dep_block: u64,
        dep_block_ts: Arc<Mutex<u64>>,
    }
    impl EthSource for TimestampEth {
        fn describe(&self) -> String { "h4-ts-sepolia".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            let sel = &data[..4];
            if *to == self.vault {
                if sel == selector("depositCount()") { return Ok(word_u64(self.logs.len() as u64).to_vec()); }
                if sel == selector("cfgId()") { return Ok(self.cfg_id.to_vec()); }
                if sel == selector("tokenConfig(address)") { return Ok(V8MockEth::encode_token_config()); }
                if sel == selector("relayFeeMenu(address,uint32)") { return Ok(V8MockEth::encode_empty_u256_array()); }
                if sel == selector("globalCapState()") || sel == selector("capState(address)") {
                    let mut out = Vec::with_capacity(5 * 32);
                    out.extend_from_slice(&word_u64(86_400));
                    for _ in 0..4 { out.extend_from_slice(&word_u64(0)); }
                    return Ok(out);
                }
                if sel == selector("releaseDelayState(address)") { return Ok(vec![0u8; 3 * 32]); }
                if sel == selector("counters(address,uint256)") { return Ok(vec![0u8; 4 * 32]); }
                return Ok(word_u64(0).to_vec());
            }
            Err("unexpected eth_call".into())
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            let (num, ts) = match tag {
                "finalized" => (12_200_300, util::now_ms() / 1000 - 1_200),
                "latest" => (12_200_350, util::now_ms() / 1000),
                h if h.starts_with("0x") => {
                    let n = u64::from_str_radix(h.trim_start_matches("0x"), 16).unwrap_or(0);
                    if n == self.first_block {
                        (n, self.first_block_ts)
                    } else if n == self.dep_block {
                        (n, *self.dep_block_ts.lock().unwrap())
                    } else {
                        (n, util::now_ms() / 1000 - 3_600)
                    }
                }
                _ => (12_200_200, util::now_ms() / 1000 - 3_600),
            };
            Ok(eth::BlockInfo { number: num, hash: format!("0x{num:064x}"), timestamp: ts })
        }
        fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
            if hash.eq_ignore_ascii_case(self.header["hash"].as_str().unwrap()) {
                return Ok(Some(eth::BlockInfo { number: 12_200_200, hash: hash.to_owned(), timestamp: 0x6b2bc4d4 }));
            }
            Ok(None)
        }
        fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> {
            if hash.eq_ignore_ascii_case(self.header["hash"].as_str().unwrap()) {
                return Ok(Some(self.header.clone()));
            }
            Ok(None)
        }
        fn get_proof(&self, _: &[u8; 20], _: &[[u8; 32]], _: u64) -> Result<Value, String> {
            Ok(self.proof.clone())
        }
        fn logs(&self, to: &[u8; 20], _: &[u8; 32], from: u64, to_blk: u64) -> Result<Vec<Value>, String> {
            if *to != self.vault { return Ok(Vec::new()); }
            Ok(self.logs.iter().filter(|l| {
                let n = u64::from_str_radix(l["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                (from..=to_blk).contains(&n)
            }).cloned().collect())
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    let mut mock_lez = V8MockLez::new(&v8);
    mock_lez.config_bytes = encode_v8_bridge_config(&v8, false, false, deposit_root_slot, sponsor_amount);
    let ap = util::lez_account(&v8.attest_program).unwrap();
    let ai = util::hex32(&v8.attest_instance).unwrap();
    let mut store_bytes = Vec::new();
    store_bytes.extend_from_slice(&ai);
    store_bytes.extend_from_slice(&v8.chain_id.to_le_bytes());
    store_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    store_bytes.extend_from_slice(&2_064u64.to_le_bytes());
    store_bytes.extend_from_slice(&[0x11; 32]);
    store_bytes.extend_from_slice(&[0x22; 32]);
    store_bytes.extend_from_slice(&[0x33; 32]);
    store_bytes.extend_from_slice(&[0x44; 32]);
    store_bytes.extend_from_slice(&anchor_hash);
    store_bytes.push(0);
    store_bytes.push(1);
    store_bytes.extend_from_slice(&anchor_number.to_le_bytes());
    store_bytes.extend_from_slice(&[0x55; 32]);
    store_bytes.push(0);
    store_bytes.extend_from_slice(&180u64.to_le_bytes());
    let mut anchor_bytes = Vec::new();
    anchor_bytes.extend_from_slice(&ai);
    anchor_bytes.extend_from_slice(&v8.chain_id.to_le_bytes());
    anchor_bytes.push(0);
    anchor_bytes.extend_from_slice(&anchor_hash);
    anchor_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    anchor_bytes.extend_from_slice(&[0x44; 32]);
    anchor_bytes.push(0);
    mock_lez.store_account = lez::b58(&lez::attest_store_pda(&ap, &ai));
    mock_lez.store_bytes = store_bytes;
    mock_lez.anchor_account = lez::b58(&lez::attest_anchor_pda(&ap, &ai, lez::ANCHOR_KIND_BLOCK_HASH, &anchor_hash));
    mock_lez.anchor_bytes = anchor_bytes;

    b.relayed.rpc_override = Some(Arc::new(mock_lez));
    b.eth_override = Some(Box::new(TimestampEth {
        vault: v8.vault,
        cfg_id,
        header: header_json,
        proof: proof_json,
        logs: deposit_logs,
        first_block,
        first_block_ts,
        dep_block,
        dep_block_ts: dep_block_ts.clone(),
    }));
    setup_stand_in_wallet(claimer_str, &v8.token_program);

    let mut dep = store::new_deposit(
        &eth::addr_hex(&eth_token),
        "dUSDC",
        denom_index,
        denom,
        claimer_str,
        "private",
        &hex0x(&c1),
        &hex0x(&secret),
        "imported",
    );
    dep["chain_id"] = json!(v8.chain_id);
    dep["vault"] = json!(eth::addr_hex(&v8.vault));
    dep["deployment"] = json!(v8.name);
    let dep_id = dep["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(dep).unwrap();

    // 1. Timestamp = 0 -> deposit_time not saved; random privacy delay is drawn in [now+1h, now+24h], keeping claim_early = true.
    *dep_block_ts.lock().unwrap() = 0;
    let plan0 = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!(plan0["ok"], true, "{plan0}");
    assert_eq!(plan0["claim_early"], true, "timestamp 0 must keep claim_early waiting: {plan0}");
    let drawn_after = plan0["deposit"]["claim_after"].as_u64().expect("random claim_after drawn on first claimable read");
    assert!(b.store().deposit(&dep_id).unwrap()["deposit_time"].is_null(), "timestamp 0 must not be saved");
    assert_eq!(plan0["privacy"]["privacy_delay"]["active"], true, "delay is on by default: {plan0}");

    // 2. Timestamp earlier than the vault's first deposit block -> deposit_time not saved, same drawn claim_after kept.
    *dep_block_ts.lock().unwrap() = first_block_ts - 1;
    let plan_old = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!(plan_old["claim_early"], true, "timestamp earlier than first deposit block must keep claim_early waiting: {plan_old}");
    assert_eq!(plan_old["deposit"]["claim_after"], json!(drawn_after), "drawn claim_after must not be re-drawn");
    assert!(b.store().deposit(&dep_id).unwrap()["deposit_time"].is_null(), "pre-vault timestamp must not be saved");

    // 3. Timestamp later than now + 1 hour -> deposit_time not saved, same drawn claim_after kept.
    *dep_block_ts.lock().unwrap() = util::now_ms() / 1000 + 3_700;
    let plan_future = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!(plan_future["claim_early"], true, "timestamp > now+1h must keep claim_early waiting: {plan_future}");
    assert_eq!(plan_future["deposit"]["claim_after"], json!(drawn_after));
    assert!(b.store().deposit(&dep_id).unwrap()["deposit_time"].is_null(), "future >1h timestamp must not be saved");

    // 4. Valid timestamp (>= first_block_ts, <= now + 1h) -> deposit_time saved; claim_after stays the drawn future time (never past).
    let valid_ts = first_block_ts + 600;
    *dep_block_ts.lock().unwrap() = valid_ts;
    let plan_ok = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!(plan_ok["ok"], true, "{plan_ok}");
    assert_eq!(b.store().deposit(&dep_id).unwrap()["deposit_time"], json!(valid_ts));
    assert_eq!(plan_ok["deposit"]["claim_after"], json!(drawn_after), "existing position keeps its future drawn claim_after");
    assert_eq!(plan_ok["claim_early"], true, "existing position does not allow instant claim before drawn claim_after");

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn r39_item3_recover_marks_previously_claimed_deposit_in_both_wallet_modes() {
    let (mut b, root) = fresh_bridge("r39-recover-claimed");
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();

    let claimer_str = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let claimer = util::lez_account(claimer_str).unwrap();
    let secret = util::sha256(&[b"r39-item3/secret-0"]);
    let cfg_id = util::hex32(&v8.cfg_id).unwrap();
    let tok = &v8.tokens[1]; // dUSDC, denom 0 = 100_000_000
    let eth_token = tok.eth_token;
    let denom_index = 0u32;
    let denom = tok.denoms[0];
    let c0 = attested::commitment(&secret, &claimer, &eth_token, denom, &cfg_id);
    let leaf0 = store::deposit_leaf(&cfg_id, &eth_token, denom, &c0);
    let root0 = crate::relayed::merkle_root(&leaf0, 0, &crate::relayed::merkle_path(&[leaf0], 0));
    let deposit_block = 12_200_110u64;
    let anchor_number = 12_200_200u64;

    let mut data = Vec::new();
    data.extend_from_slice(&word_u64(u64::from(denom_index)));
    data.extend_from_slice(&c0);
    data.extend_from_slice(&word_u64(0));
    data.extend_from_slice(&root0);
    let deposit_log = json!({
        "address": eth::addr_hex(&v8.vault),
        "blockNumber": format!("0x{deposit_block:x}"),
        "transactionHash": format!("0x{}", "77".repeat(32)),
        "topics": [
            hex0x(&eth::deposit_topic()),
            format!("0x{:0>64}", util::to_hex(&eth_token)),
        ],
        "data": hex0x(&data),
        "removed": false,
    });

    let mut header_json = json!({
        "parentHash": format!("0x{}", "11".repeat(32)),
        "sha3Uncles": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
        "miner": "0x0000000000000000000000000000000000000000",
        "stateRoot": format!("0x{}", "22".repeat(32)),
        "transactionsRoot": "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421",
        "receiptsRoot": "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421",
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0",
        "number": format!("0x{anchor_number:x}"),
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x0",
        "timestamp": "0x6b2bc4d4",
        "extraData": "0x",
        "mixHash": format!("0x{}", "33".repeat(32)),
        "nonce": "0x0000000000000000",
        "baseFeePerGas": "0x7",
        "withdrawalsRoot": "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421",
        "blobGasUsed": "0x0",
        "excessBlobGas": "0x0",
        "parentBeaconBlockRoot": format!("0x{}", "44".repeat(32)),
    });
    let header_rlp = attested::encode_header_rlp(&header_json).unwrap();
    let anchor_hash = util::keccak(&header_rlp);
    let anchor_hex = hex0x(&anchor_hash);
    header_json["hash"] = json!(anchor_hex);

    struct RecoverEth {
        vault: [u8; 20],
        cfg_id: [u8; 32],
        header: Value,
        logs: Vec<Value>,
        finalized: u64,
        latest: u64,
    }
    impl EthSource for RecoverEth {
        fn describe(&self) -> String { "r39-recover-eth".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            let sel = &data[..4];
            if *to == self.vault {
                if sel == selector("depositCount()") {
                    return Ok(word_u64(self.logs.len() as u64).to_vec());
                }
                if sel == selector("cfgId()") {
                    return Ok(self.cfg_id.to_vec());
                }
                if sel == selector("tokenConfig(address)") {
                    return Ok(V8MockEth::encode_token_config());
                }
                if sel == selector("relayFeeMenu(address,uint32)") {
                    return Ok(V8MockEth::encode_empty_u256_array());
                }
                if sel == selector("globalCapState()") || sel == selector("capState(address)") {
                    let mut out = Vec::with_capacity(5 * 32);
                    out.extend_from_slice(&word_u64(86_400));
                    for _ in 0..4 { out.extend_from_slice(&word_u64(0)); }
                    return Ok(out);
                }
                if sel == selector("releaseDelayState(address)") {
                    return Ok(vec![0u8; 3 * 32]);
                }
                if sel == selector("counters(address,uint256)") {
                    return Ok(vec![0u8; 4 * 32]);
                }
                return Ok(word_u64(0).to_vec());
            }
            Err("unexpected eth_call".into())
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            let num = match tag {
                "finalized" => self.finalized,
                "latest" => self.latest,
                h if h.starts_with("0x") => u64::from_str_radix(h.trim_start_matches("0x"), 16).unwrap_or(self.finalized),
                _ => self.finalized,
            };
            Ok(eth::BlockInfo { number: num, hash: format!("0x{num:064x}"), timestamp: now_ms() / 1000 - 3_600 })
        }
        fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
            if hash.eq_ignore_ascii_case(self.header["hash"].as_str().unwrap()) {
                let num = u64::from_str_radix(self.header["number"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                return Ok(Some(eth::BlockInfo { number: num, hash: hash.to_owned(), timestamp: 0x6b2bc4d4 }));
            }
            Ok(None)
        }
        fn logs(&self, to: &[u8; 20], _: &[u8; 32], from: u64, to_blk: u64) -> Result<Vec<Value>, String> {
            if *to != self.vault { return Ok(Vec::new()); }
            Ok(self.logs.iter().filter(|l| {
                let n = u64::from_str_radix(l["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                (from..=to_blk).contains(&n)
            }).cloned().collect())
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    let bp = util::lez_account(&v8.bridge_program).unwrap();
    let ap = util::lez_account(&v8.attest_program).unwrap();
    let ai = util::hex32(&v8.attest_instance).unwrap();
    let nf = attested::nullifier(&secret, &claimer, &eth_token, denom);
    let nf_pda = lez::b58(&lez::pda(&bp, &lez::nullifier_seed(&nf)));
    let cfg_pda = lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED));
    let store_pda = lez::b58(&lez::attest_store_pda(&ap, &ai));
    let anchor_pda = lez::b58(&lez::attest_anchor_pda(&ap, &ai, lez::ANCHOR_KIND_BLOCK_HASH, &anchor_hash));
    let mut store_bytes = Vec::new();
    store_bytes.extend_from_slice(&ai);
    store_bytes.extend_from_slice(&v8.chain_id.to_le_bytes());
    store_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    store_bytes.extend_from_slice(&2_064u64.to_le_bytes());
    store_bytes.extend_from_slice(&[0x11; 32]);
    store_bytes.extend_from_slice(&[0x22; 32]);
    store_bytes.extend_from_slice(&[0x33; 32]);
    store_bytes.extend_from_slice(&[0x44; 32]);
    store_bytes.extend_from_slice(&anchor_hash);
    store_bytes.push(0); // state_root = None
    store_bytes.push(1); // anchor_block_number = Some(anchor_number)
    store_bytes.extend_from_slice(&anchor_number.to_le_bytes());
    store_bytes.extend_from_slice(&[0x55; 32]);
    store_bytes.push(0);
    store_bytes.extend_from_slice(&180u64.to_le_bytes());
    let mut anchor_bytes = Vec::new();
    anchor_bytes.extend_from_slice(&ai);
    anchor_bytes.extend_from_slice(&v8.chain_id.to_le_bytes());
    anchor_bytes.push(0);
    anchor_bytes.extend_from_slice(&anchor_hash);
    anchor_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    anchor_bytes.extend_from_slice(&[0x44; 32]);
    anchor_bytes.push(0);

    struct RecoverLez {
        bridge_program: String,
        attest_program: String,
        config_account: String,
        store_account: String,
        anchor_account: String,
        nullifier_account: String,
        config_bytes: Vec<u8>,
        store_bytes: Vec<u8>,
        anchor_bytes: Vec<u8>,
        nullifier_spent: Arc<Mutex<bool>>,
    }
    impl LezRpc for RecoverLez {
        fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
            if method != "getAccount" {
                return Err(Problem::new("refused", format!("unexpected lez call {method}")));
            }
            let id = params.get(0).and_then(Value::as_str).unwrap_or("");
            if id == self.config_account {
                return Ok(json!({
                    "data": {
                        "actor_states": {
                            &self.bridge_program: self.config_bytes,
                            lez::NATIVE: 50_000_000u128.to_le_bytes().to_vec(),
                        }
                    }
                }));
            }
            if id == self.store_account {
                return Ok(json!({ "data": { "actor_states": { &self.attest_program: self.store_bytes } } }));
            }
            if id == self.anchor_account {
                return Ok(json!({ "data": { "actor_states": { &self.attest_program: self.anchor_bytes } } }));
            }
            if id == self.nullifier_account && *self.nullifier_spent.lock().unwrap() {
                return Ok(json!({ "data": { "actor_states": { &self.bridge_program: [1u8] } } }));
            }
            Ok(Value::Null)
        }
        fn describe(&self) -> String { "r39-recover-lez".into() }
    }

    keep_claim_block(&b, &v8, &lez::pda(&bp, &lez::nullifier_seed(&nf)));
    let spent_flag = Arc::new(Mutex::new(true));
    let lez_rpc: Arc<dyn LezRpc + Send + Sync> = Arc::new(RecoverLez {
        bridge_program: v8.bridge_program.clone(),
        attest_program: v8.attest_program.clone(),
        config_account: cfg_pda,
        store_account: store_pda,
        anchor_account: anchor_pda,
        nullifier_account: nf_pda,
        config_bytes: encode_v8_bridge_config(&v8, false, false, 83, 1_500_000),
        store_bytes,
        anchor_bytes,
        nullifier_spent: spent_flag.clone(),
    });

    // 1. Names Wallet mode: fresh empty positions.json (restore), deposit already claimed on LEZ.
    b.eth_override = Some(Box::new(RecoverEth {
        vault: v8.vault,
        cfg_id,
        header: header_json.clone(),
        logs: vec![deposit_log.clone()],
        finalized: 12_200_250,
        latest: 12_200_260,
    }));
    b.relayed.rpc_override = Some(lez_rpc.clone());
    setup_stand_in_wallet(claimer_str, &v8.token_program);
    let dusdc_ctx = util::to_hex(&wallet::deposit_context(&cfg_id, &eth_token, denom));
    wallet::stand_in::handle("app_secret", move |args| {
        let (account, scope, ctx, tag, first, count) = (
            args[0].as_str().unwrap(),
            args[1].as_str().unwrap(),
            args[2].as_str().unwrap(),
            args[3].as_str().unwrap(),
            args[4].as_u64().unwrap(),
            args[5].as_u64().unwrap(),
        );
        let values: Vec<String> = (first..first + count)
            .map(|i| {
                if ctx == dusdc_ctx && i == 0 {
                    util::to_hex(&secret)
                } else {
                    util::to_hex(&util::sha256(&[b"r39-recover-other", ctx.as_bytes(), &i.to_le_bytes()]))
                }
            })
            .collect();
        json!({ "success": true, "value": { "granted": true, "account": account, "scope": scope, "tag": tag, "first": first, "values": values } })
    });

    let dep_id = store::deposit_id(&hex0x(&c0));
    assert!(b.store().find_deposit(&dep_id).unwrap().is_none(), "fresh restore has no stored deposit");
    let rec_names = ok(&b.recover(format!("Private/{claimer_str}"), "20".into()));
    let found_names = rec_names["found"].as_array().unwrap();
    assert_eq!(found_names.len(), 1, "{rec_names}");
    assert_eq!(found_names[0]["id"], dep_id);
    assert_eq!(found_names[0]["claimed"], true, "Names-mode recover must mark spent deposit claimed: {rec_names}");
    assert_eq!(found_names[0]["stage"], "claimed", "Names-mode recover must report stage claimed: {rec_names}");
    assert_eq!(b.store().deposit(&dep_id).unwrap()["claimed"], true, "stored deposit must be marked claimed");
    let recvs = ok(&b.receives());
    assert_eq!(recvs["receives"][0]["stage"], "claimed", "{recvs}");

    // 2. CLI mode: restored positions.json has deposit with claimed=false (and secret, no nullifier field),
    //    nullifier is spent on LEZ -> CLI-mode recover checks LEZ nullifier and marks it claimed.
    let (mut b_cli, root_cli) = fresh_bridge("r39-recover-claimed-cli");
    ok(&b_cli.use_deployment(V8_FIXTURE.to_owned()));
    b_cli.cfg.wallet = "cli".into();
    keep_claim_block(&b_cli, &v8, &lez::pda(&bp, &lez::nullifier_seed(&nf)));
    b_cli.eth_override = Some(Box::new(RecoverEth {
        vault: v8.vault,
        cfg_id,
        header: header_json,
        logs: vec![deposit_log],
        finalized: 12_200_250,
        latest: 12_200_260,
    }));
    b_cli.relayed.rpc_override = Some(lez_rpc);
    let mut cli_dep = store::new_deposit(
        &eth::addr_hex(&eth_token),
        "dUSDC",
        denom_index,
        denom,
        claimer_str,
        "private",
        &hex0x(&c0),
        &hex0x(&secret),
        "imported",
    );
    cli_dep["chain_id"] = json!(v8.chain_id);
    cli_dep["vault"] = json!(eth::addr_hex(&v8.vault));
    cli_dep["deployment"] = json!(v8.name);
    b_cli.store().put_deposit(cli_dep).unwrap();
    assert_eq!(b_cli.store().deposit(&dep_id).unwrap()["claimed"], false);

    let rec_cli = ok(&b_cli.recover(claimer_str.into(), "20".into()));
    let found_cli = rec_cli["found_on_this_computer"].as_array().unwrap();
    assert_eq!(found_cli.len(), 1, "{rec_cli}");
    assert_eq!(found_cli[0]["id"], dep_id);
    assert_eq!(found_cli[0]["claimed"], true, "CLI-mode recover must mark spent deposit claimed: {rec_cli}");
    assert_eq!(found_cli[0]["stage"], "claimed", "CLI-mode recover must report stage claimed: {rec_cli}");
    assert_eq!(b_cli.store().deposit(&dep_id).unwrap()["claimed"], true, "CLI stored deposit must be marked claimed");

    wallet::stand_in::reset();
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(root_cli);
}

// ── Round 52: real RFP-021 light client on public Logos testnet (LEZ v0.4.1, 2026-12-24) ──────────

const REAL_LC_STORE_JSON: &str = include_str!("../testdata/lez041-lc-store-20261224.json");
const REAL_LC_ANCHOR_JSON: &str = include_str!("../testdata/lez041-lc-anchor-20261224.json");
const REAL_LC_MISSING_JSON: &str = include_str!("../testdata/lez041-missing-account-20261224.json");
const REAL_LC_PROGRAM: &str = "HmzVnCcry6iRVsZKV6EJJJ8GKTmErmSg9d4WgPgvKFS4";
const REAL_LC_INSTANCE: &str = "0xf55aff0b2e22008dced7f4b1953fe6fd124f39a63d25005556292f929fc32b25";
const REAL_LC_CHAIN_ID: u64 = 11_155_111;
const REAL_LC_STORE_ID: &str = "D5K6KC8BtHtg1CdHLqVN6EE6pgRc4tDZAEtwroDz5rJe";
const REAL_LC_ANCHOR_ID: &str = "HaGh66kEiKiRFXPvoPkFa8r345pHGSmU2Mw4KvtmnPTo";
const REAL_LC_BEACON_SLOT: u64 = 11_864_864;
const REAL_LC_BEACON_ROOT: &str = "0xaae3152cc13e39ffec79539887e725b19ff6c214f2b9642d4ff7f8296fba0a49";
const REAL_LC_ANCHOR_HASH: &str = "0x3d994ccbbd421e7027b09537bd7e9f40a8cbf3d28876b9bff613445da2231454";
const REAL_LC_ANCHOR_BLOCK: u64 = 12_402_678;
const REAL_LC_ANCHOR_TIMESTAMP: u64 = 1_798_111_944;
const REAL_LC_UPDATES: u64 = 2;

fn real_testnet_v8_deployment_value() -> Value {
    let mut v: Value = serde_json::from_str(V8_FIXTURE).unwrap();
    v["attest_program"] = json!(REAL_LC_PROGRAM);
    v["attest_instance"] = json!(REAL_LC_INSTANCE);
    v["chain_id"] = json!(REAL_LC_CHAIN_ID);
    v
}

fn real_testnet_v8_deployment() -> Deployment {
    Deployment::from_json(&real_testnet_v8_deployment_value()).unwrap()
}

struct RealLcAccountRpc {
    accounts: std::collections::HashMap<String, Value>,
    requested_ids: Arc<Mutex<Vec<String>>>,
}

impl RealLcAccountRpc {
    fn new(entries: impl IntoIterator<Item = (&'static str, Value)>) -> Self {
        let mut accounts = std::collections::HashMap::new();
        for (id, result) in entries {
            accounts.insert(id.to_owned(), result);
        }
        Self {
            accounts,
            requested_ids: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl LezRpc for RealLcAccountRpc {
    fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
        assert_eq!(method, "getAccount", "unexpected Logos RPC method {method}");
        let id = params.get(0).and_then(Value::as_str).unwrap_or("").to_owned();
        self.requested_ids.lock().unwrap().push(id.clone());
        Ok(self.accounts.get(&id).cloned().unwrap_or(Value::Null))
    }

    fn describe(&self) -> String {
        "real-lc-testnet-20261224".into()
    }
}

#[test]
fn r52_real_testnet_light_client_read_pins_ids_and_fields() {
    let store_rpc: Value = serde_json::from_str(REAL_LC_STORE_JSON).unwrap();
    let anchor_rpc: Value = serde_json::from_str(REAL_LC_ANCHOR_JSON).unwrap();
    let store_result = store_rpc["result"].clone();
    let anchor_result = anchor_rpc["result"].clone();

    let store_bytes = lez::actor_state(&store_result, REAL_LC_PROGRAM).unwrap();
    let anchor_bytes = lez::actor_state(&anchor_result, REAL_LC_PROGRAM).unwrap();
    assert_eq!(store_bytes.len(), 291, "recorded store state must be 291 bytes");
    assert_eq!(anchor_bytes.len(), 114, "recorded anchor state must be 114 bytes");

    let dep = real_testnet_v8_deployment();
    let prog = util::lez_account(&dep.attest_program).unwrap();
    let inst = util::hex32(&dep.attest_instance).unwrap();
    let anchor_hash = util::hex32(REAL_LC_ANCHOR_HASH).unwrap();
    assert_eq!(lez::b58(&lez::attest_store_pda(&prog, &inst)), REAL_LC_STORE_ID);
    assert_eq!(
        lez::b58(&lez::attest_anchor_pda(&prog, &inst, lez::ANCHOR_KIND_BLOCK_HASH, &anchor_hash)),
        REAL_LC_ANCHOR_ID
    );

    let rpc = RealLcAccountRpc::new([
        (REAL_LC_STORE_ID, store_result),
        (REAL_LC_ANCHOR_ID, anchor_result),
    ]);
    let mut reads = 0u32;
    let head = lez::read_light_client_counted_detailed(&rpc, &dep, &mut reads).unwrap();

    assert_eq!(reads, 2, "must perform exactly two getAccount reads (store + anchor)");
    assert_eq!(
        *rpc.requested_ids.lock().unwrap(),
        vec![REAL_LC_STORE_ID.to_owned(), REAL_LC_ANCHOR_ID.to_owned()],
        "module must derive and query the exact testnet store and anchor PDAs"
    );
    assert_eq!(head.program, REAL_LC_PROGRAM);
    assert_eq!(lez::hex32_text(&head.instance), REAL_LC_INSTANCE);
    assert_eq!(head.evm_chain_id, REAL_LC_CHAIN_ID);
    assert_eq!(head.beacon_slot, REAL_LC_BEACON_SLOT);
    assert_eq!(lez::hex32_text(&head.beacon_root), REAL_LC_BEACON_ROOT);
    assert!(lez::hex32_text(&head.beacon_root).starts_with("0xaae3152cc13e39ffec79"));
    assert_eq!(lez::hex32_text(&head.anchor_block_hash), REAL_LC_ANCHOR_HASH);
    assert_eq!(head.updates, REAL_LC_UPDATES);
    assert!(head.anchor_recorded);
    assert_eq!(head.anchor_block_number, None);

    // Cross-check decoded store and anchor records agree on beacon_root and absent block_number.
    let summary = lez::decode_lc_summary(&store_bytes).unwrap();
    let rec = lez::decode_anchor_record(&anchor_bytes).unwrap();
    assert_eq!(lez::hex32_text(&summary.finalized.beacon_root), REAL_LC_BEACON_ROOT);
    assert_eq!(rec.beacon_root, summary.finalized.beacon_root);
    assert_eq!(summary.finalized.execution.block_number, None);
    assert_eq!(rec.block_number, None);
}

#[test]
fn r52_deposit_light_client_stage_resolves_real_anchor_block_number_from_sepolia() {
    let store_rpc: Value = serde_json::from_str(REAL_LC_STORE_JSON).unwrap();
    let anchor_rpc: Value = serde_json::from_str(REAL_LC_ANCHOR_JSON).unwrap();
    let store_result = store_rpc["result"].clone();
    let anchor_result = anchor_rpc["result"].clone();

    struct RealLcStageEth {
        inner: V8MockEth,
        block_by_hash_queries: Arc<Mutex<Vec<String>>>,
    }

    impl EthSource for RealLcStageEth {
        fn describe(&self) -> String {
            "mock Sepolia (real testnet anchor 12402678)".into()
        }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            self.inner.call(to, data)
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            self.inner.block(tag)
        }
        fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
            self.block_by_hash_queries.lock().unwrap().push(hash.to_owned());
            if hash.eq_ignore_ascii_case(REAL_LC_ANCHOR_HASH) {
                return Ok(Some(eth::BlockInfo {
                    number: REAL_LC_ANCHOR_BLOCK,
                    hash: REAL_LC_ANCHOR_HASH.to_owned(),
                    timestamp: REAL_LC_ANCHOR_TIMESTAMP,
                }));
            }
            Ok(None)
        }
        fn logs(&self, to: &[u8; 20], topic0: &[u8; 32], from: u64, to_blk: u64) -> Result<Vec<Value>, String> {
            self.inner.logs(to, topic0, from, to_blk)
        }
        fn code_len(&self, to: &[u8; 20]) -> Result<usize, String> {
            self.inner.code_len(to)
        }
        fn chain_id(&self) -> Result<u64, String> {
            self.inner.chain_id()
        }
    }

    struct RealLcStageLez {
        inner: V8MockLez,
        store_result: Value,
        anchor_result: Value,
    }

    impl LezRpc for RealLcStageLez {
        fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
            if method == "getAccount" {
                let id = params.get(0).and_then(Value::as_str).unwrap_or("");
                if id == REAL_LC_STORE_ID {
                    return Ok(self.store_result.clone());
                }
                if id == REAL_LC_ANCHOR_ID {
                    return Ok(self.anchor_result.clone());
                }
            }
            self.inner.call(method, params)
        }
        fn describe(&self) -> String {
            "mock v8 LEZ (real testnet lc answers)".into()
        }
    }

    let seed_deposit = |b: &mut Bridge, v8: &Deployment| -> String {
        let mut dep = store::new_deposit(
            &eth::addr_hex(&v8.tokens[1].eth_token),
            "dUSDC",
            0,
            100_000_000,
            "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
            "private",
            DEPOSIT_COMMITMENT,
            "0x1111111111111111111111111111111111111111111111111111111111111111",
            "wallet",
        );
        dep["chain_id"] = json!(v8.chain_id);
        dep["vault"] = json!(eth::addr_hex(&v8.vault));
        dep["deployment"] = json!(v8.name);
        dep["nullifier"] = json!("0x2222222222222222222222222222222222222222222222222222222222222222");
        dep["nullifier_pre_fix"] = json!("0x3333333333333333333333333333333333333333333333333333333333333333");
        let dep_id = dep["id"].as_str().unwrap().to_owned();
        b.store().put_deposit(dep).unwrap();
        dep_id
    };

    // A. Deposit after the real anchor block (12_402_700 > 12_402_678): waits for light client,
    //    resolving 12_402_678 from Sepolia via block_by_hash(0x3d99...1454).
    let (mut b, root) = fresh_bridge("r52-lc-stage-behind");
    ok(&b.use_deployment(real_testnet_v8_deployment_value().to_string()));
    let v8 = b.deployment().clone();
    assert!(b.cfg.cli.is_none(), "stock install uses native light-client read");

    let mut eth_inner = V8MockEth::new(&v8);
    eth_inner.deposit_block = 12_402_700;
    eth_inner.finalized_block = 12_402_800;
    eth_inner.latest_block = 12_402_850;
    let queries = Arc::new(Mutex::new(Vec::new()));
    b.eth_override = Some(Box::new(RealLcStageEth {
        inner: eth_inner,
        block_by_hash_queries: queries.clone(),
    }));
    b.relayed.rpc_override = Some(Arc::new(RealLcStageLez {
        inner: V8MockLez::new(&v8),
        store_result: store_result.clone(),
        anchor_result: anchor_result.clone(),
    }));
    let dep_id = seed_deposit(&mut b, &v8);

    let reg = ok(&b.registry());
    assert_eq!(reg["attestation"]["anchor_block"], REAL_LC_ANCHOR_BLOCK);
    assert_eq!(reg["attestation"]["finalized_slot"], REAL_LC_BEACON_SLOT);
    assert_eq!(reg["attestation"]["updates"], REAL_LC_UPDATES);
    assert_eq!(reg["attestation"]["anchor_recorded"], true);
    assert_eq!(reg["attestation_status"]["checked"], true);
    assert_eq!(reg["attestation_status"]["cli_missing"], false);

    let deps = ok(&b.deposits());
    assert_eq!(deps["light_client"]["checked"], true);
    assert_eq!(deps["light_client"]["anchor_block"], REAL_LC_ANCHOR_BLOCK);
    let row = &deps["deposits"][0];
    assert_eq!(row["stage"], "finalized", "{row}");
    assert_eq!(row["light_client"]["anchor_block"], REAL_LC_ANCHOR_BLOCK);
    assert_eq!(row["light_client"]["waiting_for_block"], 12_402_700);
    let st = row["stage_text"].as_str().unwrap();
    assert!(st.contains("waiting for the light client to pass Ethereum block 12402700"), "{st}");
    assert!(st.contains("now at block 12402678"), "{st}");

    let recv = ok(&b.receive_status(dep_id));
    assert_eq!(recv["stage"], "final", "{recv}");
    assert_eq!(recv["light_client"]["checked"], true);
    assert_eq!(recv["light_client"]["anchor_block"], REAL_LC_ANCHOR_BLOCK);
    assert_eq!(recv["light_client"]["beacon_slot"], REAL_LC_BEACON_SLOT);
    assert_eq!(recv["light_client"]["updates"], REAL_LC_UPDATES);
    assert_eq!(recv["light_client"]["anchor_recorded"], true);
    assert_eq!(recv["reads"]["lez"], 3); // 1 bridge_config + 2 light-client accounts, never the claim number
    let rt = recv["text"].as_str().unwrap();
    assert!(rt.contains("waiting for the light client to pass Ethereum block 12402700"), "{rt}");
    assert!(rt.contains("now at block 12402678"), "{rt}");

    let asked = queries.lock().unwrap().clone();
    assert!(
        asked.len() >= 2 && asked.iter().all(|h| h.eq_ignore_ascii_case(REAL_LC_ANCHOR_HASH)),
        "registry() and receive_status() must resolve the real anchor hash via block_by_hash: {asked:?}"
    );

    // B. Deposit at or before the real anchor block (12_402_600 <= 12_402_678): light client has
    //    passed it, so stage advances to privacy delay ("waiting") with anchor_block 12_402_678.
    let (mut b2, root2) = fresh_bridge("r52-lc-stage-passed");
    ok(&b2.use_deployment(real_testnet_v8_deployment_value().to_string()));
    let v8_2 = b2.deployment().clone();

    let mut eth_inner2 = V8MockEth::new(&v8_2);
    eth_inner2.deposit_block = 12_402_600;
    eth_inner2.finalized_block = 12_402_800;
    eth_inner2.latest_block = 12_402_850;
    let queries2 = Arc::new(Mutex::new(Vec::new()));
    b2.eth_override = Some(Box::new(RealLcStageEth {
        inner: eth_inner2,
        block_by_hash_queries: queries2,
    }));
    b2.relayed.rpc_override = Some(Arc::new(RealLcStageLez {
        inner: V8MockLez::new(&v8_2),
        store_result,
        anchor_result,
    }));
    let dep_id2 = seed_deposit(&mut b2, &v8_2);

    let deps2 = ok(&b2.deposits());
    let row2 = &deps2["deposits"][0];
    assert_eq!(row2["stage"], "waiting", "{row2}");
    assert_eq!(row2["light_client"]["anchor_block"], REAL_LC_ANCHOR_BLOCK);
    assert_eq!(row2["light_client"]["waiting_for_block"], Value::Null);

    let recv2 = ok(&b2.receive_status(dep_id2));
    assert_eq!(recv2["stage"], "waiting", "{recv2}");
    assert_eq!(recv2["light_client"]["anchor_block"], REAL_LC_ANCHOR_BLOCK);

    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(root2);
}

#[test]
fn r52_real_testnet_light_client_refusals_on_real_bytes() {
    let store_rpc: Value = serde_json::from_str(REAL_LC_STORE_JSON).unwrap();
    let anchor_rpc: Value = serde_json::from_str(REAL_LC_ANCHOR_JSON).unwrap();
    let missing_doc: Value = serde_json::from_str(REAL_LC_MISSING_JSON).unwrap();
    assert_eq!(missing_doc["id"], "3RoWdfa9HWJXZnedrK3JoaAVbB9D7V7XYZnSYoFQiJ9G");
    let missing_result = missing_doc["answer"]["result"].clone();
    assert!(missing_result.is_null(), "recorded missing-account answer must have result: null");

    let store_result = store_rpc["result"].clone();
    let anchor_result = anchor_rpc["result"].clone();
    let store_bytes = lez::actor_state(&store_result, REAL_LC_PROGRAM).unwrap();
    assert_eq!(store_bytes.len(), 291);
    let dep = real_testnet_v8_deployment();

    // 1. One byte of the instance id changed in the store state -> instance refusal.
    let mut bad_inst_bytes = store_bytes.clone();
    bad_inst_bytes[0] ^= 0x01;
    let mut bad_inst_store = store_result.clone();
    bad_inst_store["data"]["actor_states"][REAL_LC_PROGRAM] = json!(bad_inst_bytes);
    let rpc1 = RealLcAccountRpc::new([
        (REAL_LC_STORE_ID, bad_inst_store),
        (REAL_LC_ANCHOR_ID, anchor_result.clone()),
    ]);
    let mut reads1 = 0u32;
    let err1 = lez::read_light_client_counted_detailed(&rpc1, &dep, &mut reads1).unwrap_err();
    assert_eq!(reads1, 1);
    assert!(!err1.transient, "{err1:?}");
    assert!(
        err1.message.contains("the light client's store belongs to instance"),
        "expected instance refusal: {}",
        err1.message
    );
    assert!(
        err1.message.contains(&format!("not this bridge's {REAL_LC_INSTANCE}")),
        "expected expected-instance text in refusal: {}",
        err1.message
    );

    // 2. One extra byte appended to the store state -> "can't read; it may be a newer program" refusal.
    let mut long_bytes = store_bytes.clone();
    long_bytes.push(0);
    let mut long_store = store_result.clone();
    long_store["data"]["actor_states"][REAL_LC_PROGRAM] = json!(long_bytes);
    let rpc2 = RealLcAccountRpc::new([
        (REAL_LC_STORE_ID, long_store),
        (REAL_LC_ANCHOR_ID, anchor_result.clone()),
    ]);
    let mut reads2 = 0u32;
    let err2 = lez::read_light_client_counted_detailed(&rpc2, &dep, &mut reads2).unwrap_err();
    assert_eq!(reads2, 1);
    assert!(!err2.transient, "{err2:?}");
    assert!(
        err2.message.contains("can't read; it may be a newer program"),
        "expected newer-program refusal: {}",
        err2.message
    );
    assert_eq!(
        err2.message,
        "the light client's state has 1 bytes this module can't read; it may be a newer program"
    );

    // 3. Anchor answer replaced by the recorded missing-account answer -> no error, anchor_recorded false.
    let rpc3 = RealLcAccountRpc::new([
        (REAL_LC_STORE_ID, store_result.clone()),
        (REAL_LC_ANCHOR_ID, missing_result.clone()),
    ]);
    let mut reads3 = 0u32;
    let head3 = lez::read_light_client_counted_detailed(&rpc3, &dep, &mut reads3).unwrap();
    assert_eq!(reads3, 2);
    assert!(!head3.anchor_recorded);
    assert_eq!(head3.anchor_block_number, None);
    assert_eq!(head3.beacon_slot, REAL_LC_BEACON_SLOT);
    assert_eq!(lez::hex32_text(&head3.beacon_root), REAL_LC_BEACON_ROOT);
    assert_eq!(lez::hex32_text(&head3.anchor_block_hash), REAL_LC_ANCHOR_HASH);
    assert_eq!(head3.updates, REAL_LC_UPDATES);

    // 4. Store answer replaced by the recorded missing-account answer -> "there is no light-client store on this network yet".
    let rpc4 = RealLcAccountRpc::new([
        (REAL_LC_STORE_ID, missing_result),
        (REAL_LC_ANCHOR_ID, anchor_result.clone()),
    ]);
    let mut reads4 = 0u32;
    let err4 = lez::read_light_client_counted_detailed(&rpc4, &dep, &mut reads4).unwrap_err();
    assert_eq!(reads4, 1);
    assert!(!err4.transient, "{err4:?}");
    assert_eq!(err4.message, "there is no light-client store on this network yet");

    // 5a. Store's state moved under another program's key -> refused (absent entry for REAL_LC_PROGRAM
    //     yields empty bytes in actor_state, so read_light_client refuses with "has no state yet").
    let mut other_prog_store = store_result.clone();
    other_prog_store["data"]["actor_states"] = json!({
        "11111111111111111111111111111116": store_bytes,
    });
    let rpc5a = RealLcAccountRpc::new([
        (REAL_LC_STORE_ID, other_prog_store),
        (REAL_LC_ANCHOR_ID, anchor_result.clone()),
    ]);
    let mut reads5a = 0u32;
    let err5a = lez::read_light_client_counted_detailed(&rpc5a, &dep, &mut reads5a).unwrap_err();
    assert_eq!(reads5a, 1);
    assert!(!err5a.transient, "{err5a:?}");
    assert_eq!(err5a.message, "the light client's store has no state yet");

    // 5b. Unreadable (non-bytes) state under the light-client program's key -> "isn't readable" refusal.
    let mut unreadable_store = store_result;
    unreadable_store["data"]["actor_states"][REAL_LC_PROGRAM] = json!({
        "11111111111111111111111111111116": store_bytes,
    });
    let rpc5b = RealLcAccountRpc::new([
        (REAL_LC_STORE_ID, unreadable_store),
        (REAL_LC_ANCHOR_ID, anchor_result),
    ]);
    let mut reads5b = 0u32;
    let err5b = lez::read_light_client_counted_detailed(&rpc5b, &dep, &mut reads5b).unwrap_err();
    assert_eq!(reads5b, 1);
    assert!(!err5b.transient, "{err5b:?}");
    assert!(err5b.message.contains("isn't readable"), "{}", err5b.message);
    assert_eq!(err5b.message, "the light client's store state isn't readable");
}

/// Idea 1 of 2026-12-26: a deposit that could not arrive on LEZ (or come back) never gets a request,
/// a plan says why, and an unread state counts as a refusal. A healthy bridge does go on.
#[test]
fn a_deposit_that_could_not_arrive_is_refused_before_anything_is_sent() {
    type Break = fn(&mut GateMock, &mut V8MockLez, &mut V8MockEth);
    let cases: Vec<(&str, Break, Option<&str>)> = vec![
        ("healthy", |_, _, _| {}, None),
        ("7h", |g, _, _| g.anchor_age_s = 7 * 3600, None),
        ("9h", |g, _, _| g.anchor_age_s = 9 * 3600, Some("Logos last heard from Ethereum 9 h")),
        ("lc-gone", |_, l, _| *l.store_present.lock().unwrap() = false, Some("view of Ethereum can't be read")),
        ("anchor-not-recorded", |_, l, _| *l.anchor_recorded.lock().unwrap() = false, Some("view of Ethereum can't be read")),
        ("no-bridge-there", |_, l, _| l.config_account = "nobody".into(), Some("isn't on the Logos network")),
        ("mint-frozen", |_, l, _| l.config_bytes[MINT_FROZEN_AT] = 1, Some("Claims are paused on Logos")),
        ("halted", |g, _, _| g.halted = true, Some("updates have stopped")),
        ("unusable", |g, _, _| g.usable = false, Some("updates have stopped")),
        ("dead", |g, _, _| g.dead = Some(true), Some("updates have stopped")),
        ("dead-unread", |g, _, _| g.dead = None, Some("can't tell if a deposit would arrive")),
        ("from-the-future", |g, _, _| g.anchor_age_s = 0u64.wrapping_sub(3600), Some("can't tell if a deposit would arrive")),
        ("wound-down", |_, l, _| l.config_bytes.push(1), Some("winding down")),
        ("verifier-3.3.0", |g, _, _| g.verifier_version = Some("3.3.0"), Some("RISC Zero 3.3.0")),
        ("disputed", |g, _, _| g.dispute_at = 1, Some("while a dispute is checked")),
        ("verifier-3.1.0", |g, _, _| g.verifier_version = Some("3.1.0"), Some("RISC Zero 3.1.0")),
        ("verifier-odd", |g, _, _| g.verifier_version = Some("latest"), Some("RISC Zero latest")),
        ("verifier-unread", |g, _, _| g.verifier_version = None, Some("proof checker can't be read")),
        ("wrong-pair", |_, _, e| e.cfg_id = [9; 32], Some("don't belong together")),
    ];
    for (name, change, want) in cases {
        let (mut b, root) = fresh_bridge(&format!("guard-{name}"));
        ok(&b.use_deployment(V8_FIXTURE.to_owned()));
        let v8 = b.deployment().clone();
        let mut eth = V8MockEth::new(&v8);
        let mut lez = V8MockLez::new(&v8);
        let state = eth.state.clone();
        change(&mut state.lock().unwrap(), &mut lez, &mut eth);
        b.eth_override = Some(Box::new(eth));
        b.relayed.rpc_override = Some(Arc::new(lez));
        let open = ok(&b.registry())["deposits_open"].clone();
        let plan = ok(&b.plan_deposit("dUSDC".into(), "100".into()));
        let asked = b.make_deposit_request("dUSDC".into(), "0".into(), "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC".into());
        match want {
            None => {
                assert_eq!(open["ok"], true, "{name}: {open}");
                assert!(plan["blocked"].is_null(), "{name}: {plan}");
                assert!(!err(&asked).contains("deposit"), "{name} went past the gate to the wallet: {asked}");
            }
            Some(text) => {
                assert_eq!(open["ok"], false, "{name}: {open}");
                assert!(open["text"].as_str().unwrap().contains(text), "{name}: {open}");
                assert!(plan["blocked"].as_str().unwrap().contains(text), "{name}: {plan}");
                assert!(err(&asked).contains(text), "{name}: {asked}");
            }
        }
        assert_eq!(ok(&b.deposits())["deposits"].as_array().unwrap().len(), 0, "{name}: nothing stored");
        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn a_closed_bridge_and_a_missing_status_are_refused() {
    let mut v: Value = serde_json::from_str(V8_FIXTURE).unwrap();
    v["closed"] = json!("its Logos network was shut down.");
    let d = Deployment::from_json(&v).unwrap();
    assert_eq!(Deployment::from_json(&d.to_json()).unwrap().closed, d.closed, "kept in the settings file");
    let shut = crate::guard::deposits_open(&d, &json!({}), &Ok("3.2.0".into()));
    assert!(shut["text"].as_str().unwrap().contains("closed: its Logos network was shut down."), "{shut}");
    let open = Deployment::from_json(&serde_json::from_str(V8_FIXTURE).unwrap()).unwrap();
    assert_eq!(crate::guard::deposits_open(&open, &json!({}), &Ok("3.2.0".into()))["ok"], false, "an empty status is a refusal");
    assert!(crate::guard::refusal(&Value::Null, &json!({ "symbol": "ETH" })).is_some(), "no status at all is a refusal");
    // Of the built-in bridges only v9 is open, and only with the safe proof verifier.
    for n in config::builtin_names() {
        assert_eq!(config::builtin(&n).unwrap().closed.is_empty(), n == "sepolia-v9", "{n}");
    }
    let v9 = config::builtin("sepolia-v9").unwrap();
    assert_eq!(crate::guard::deposits_open(&v9, &json!({}), &Ok("3.1.0".into()))["ok"], false);
}

/// "Check again" must look again: a pressed button never gets the answer kept from before.
#[test]
fn a_pressed_refresh_reads_the_bridge_again() {
    let (mut b, root) = fresh_bridge("refresh");
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();
    let eth = V8MockEth::new(&v8);
    let state = eth.state.clone();
    b.relayed.rpc_override = Some(Arc::new(V8MockLez::new(&v8)));
    b.eth_override = Some(Box::new(eth));
    assert_eq!(ok(&b.registry())["deposits_open"]["ok"], true);
    state.lock().unwrap().halted = true;
    if let Some((at, _)) = b.registry_cache.as_mut() {
        *at -= 3_000;
    }
    assert_eq!(ok(&b.registry())["deposits_open"]["ok"], true, "a screen may show the kept answer");
    assert_eq!(ok(&b.registry_refresh())["deposits_open"]["code"], "gate_stopped");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn deposit_rows_carry_guess_only_when_recent_others_is_known() {
    struct DownEth;
    impl EthSource for DownEth {
        fn describe(&self) -> String { "down mock".into() }
        fn call(&self, _: &[u8; 20], _: &[u8]) -> Result<Vec<u8>, String> { Err("connection refused".into()) }
        fn block(&self, _: &str) -> Result<eth::BlockInfo, String> { Err("connection refused".into()) }
        fn block_by_hash(&self, _: &str) -> Result<Option<eth::BlockInfo>, String> { Err("connection refused".into()) }
        fn logs(&self, _: &[u8; 20], _: &[u8; 32], _: u64, _: u64) -> Result<Vec<Value>, String> { Err("connection refused".into()) }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Err("connection refused".into()) }
        fn chain_id(&self) -> Result<u64, String> { Err("connection refused".into()) }
    }

    let usdc = util::eth_address("0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e").unwrap();
    let mine = util::hex32("0x188c6f3a5a409e9ac4a5c69fb55213593b4b1774eadca84ede91ec44e300bacd").unwrap();
    let other1 = util::hex32("0x1111111111111111111111111111111111111111111111111111111111111111").unwrap();
    let other2 = util::hex32("0x2222222222222222222222222222222222222222222222222222222222222222").unwrap();
    let other3 = util::hex32("0x3333333333333333333333333333333333333333333333333333333333333333").unwrap();
    let other4 = util::hex32("0x4444444444444444444444444444444444444444444444444444444444444444").unwrap();
    let old_other = util::hex32("0x5555555555555555555555555555555555555555555555555555555555555555").unwrap();
    let ev = |c: [u8; 32], leaf: u64, block: u64| eth::DepositEvent {
        token: usdc,
        denom_index: 0,
        commitment: c,
        leaf_index: leaf,
        root: [leaf as u8; 32],
        block,
        tx: format!("0x{:064x}", leaf + 1),
    };
    let e_mine = ev(mine, 0, 12_200_500);
    // 4 other deposits within 48 h (14,400 blocks) before finalized 12_200_600, plus 1 older outside window.
    let events = vec![
        ev(old_other, 0, 12_180_000),
        e_mine.clone(),
        ev(other1, 2, 12_200_510),
        ev(other2, 3, 12_200_520),
        ev(other3, 4, 12_200_530),
        ev(other4, 5, 12_200_540),
    ];
    let own: std::collections::HashSet<[u8; 32]> = [mine].into_iter().collect();
    let d = store::new_deposit(
        "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e",
        "dUSDC",
        0,
        100_000_000,
        "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
        "private",
        "0x188c6f3a5a409e9ac4a5c69fb55213593b4b1774eadca84ede91ec44e300bacd",
        "",
        "wallet",
    );

    // Known count: guess matches privacy::guess(4).
    let row = deposit_status(&d, Some(&e_mine), &events, &own, 0, 12_200_600, Some(12_200_550), true, None, true, true, "v8-fixture-testnet", &[], 1_794_576_622);
    assert_eq!(row["recent_others"], 4);
    assert_eq!(row["guess"], privacy::guess(4));
    assert_eq!(row["guess"]["now_pct"], 96);
    assert_eq!(row["guess"]["wait_pct"], 25);

    // Deposit not on chain yet (no deposit time/event): guess is null.
    let req_row = deposit_status(&d, None, &events, &own, 0, 12_200_600, Some(12_200_550), true, None, true, true, "v8-fixture-testnet", &[], 1_794_576_622);
    assert!(req_row["recent_others"].is_null());
    assert!(req_row["guess"].is_null());

    // Finalized block missing (deposit times missing): guess is null.
    let no_fin = deposit_status(&d, Some(&e_mine), &events, &own, 0, 0, None, false, None, true, true, "v8-fixture-testnet", &[], 1_794_576_622);
    assert!(no_fin["recent_others"].is_null());
    assert!(no_fin["guess"].is_null());

    // Chain not read (outage) and still reading (zero scan budget): guess is null.
    let (mut b, root) = fresh_bridge("guess-unknown");
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();
    let mut stored = d.clone();
    stored["deployment"] = json!(v8.name);
    b.store().put_deposit(stored).unwrap();

    // Outage: eth unreachable -> guess is null.
    b.eth_override = Some(Box::new(DownEth));
    let out_down = ok(&b.deposits());
    let row_down = &out_down["deposits"][0];
    assert!(row_down["recent_others"].is_null(), "{row_down}");
    assert!(row_down["guess"].is_null(), "{row_down}");

    // Still reading (0 budget): guess is null.
    let (mut b2, root2) = fresh_bridge("guess-reading");
    ok(&b2.use_deployment(V8_FIXTURE.to_owned()));
    let v8_2 = b2.deployment().clone();
    let mut stored2 = d.clone();
    stored2["deployment"] = json!(v8_2.name);
    b2.store().put_deposit(stored2).unwrap();
    let mut eth_read = V8MockEth::new(&v8_2);
    // Force a multi-span scan that pauses immediately on a 0 ms budget.
    eth_read.latest_block = v8_2.vault_create_block + 500_000;
    b2.eth_override = Some(Box::new(eth_read));
    b2.relayed.log_reader.budget_override = Some(std::time::Duration::ZERO);
    let out_read = ok(&b2.deposits());
    let row_read = &out_read["deposits"][0];
    assert_eq!(row_read["reading"], true, "{row_read}");
    assert!(row_read["recent_others"].is_null(), "{row_read}");
    assert!(row_read["guess"].is_null(), "{row_read}");

    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(root2);
}
