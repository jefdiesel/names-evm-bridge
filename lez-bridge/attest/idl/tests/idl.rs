// SPDX-License-Identifier: MIT OR Apache-2.0
//! The committed IDL is what the source generates, and it describes the program's bytes: real
//! values of every message variant, account state and statement, Borsh-encoded by
//! `eth_attest_core` itself, decode through the IDL alone to the last byte and encode back to the
//! same bytes. Real store bytes from the public demo chain decode too.

use std::path::Path;

use borsh::to_vec;
use eth_attest_core::inclusion::{AccountField, AccountStatement, Log, LogStatement, Predicate, StatementContext, StorageStatement};
use eth_attest_core::*;
use serde_json::{json, Value};

fn idl() -> Value {
    serde_json::from_str(include_str!("../../artifacts/eth_attest-idl.json")).unwrap()
}

fn def<'a>(idl: &'a Value, name: &str) -> &'a Value {
    idl["types"].as_array().unwrap().iter().find(|t| t["name"] == name).unwrap_or_else(|| panic!("type {name} not in the IDL"))
}

fn take<'a>(b: &'a [u8], at: &mut usize, n: usize) -> &'a [u8] {
    assert!(*at + n <= b.len(), "short input at byte {at}");
    let s = &b[*at..*at + n];
    *at += n;
    s
}

/// Decode `ty` (an IDL field type) from `b` at `at`, into JSON.
fn decode(idl: &Value, ty: &Value, b: &[u8], at: &mut usize) -> Value {
    if let Some(p) = ty.as_str() {
        let n = match p {
            "u8" | "i8" | "bool" => 1,
            "u16" | "i16" => 2,
            "u32" | "i32" => 4,
            "u64" | "i64" => 8,
            "u128" | "i128" => 16,
            "account_id" | "program_id" => 32,
            "string" => {
                let len = u32::from_le_bytes(take(b, at, 4).try_into().unwrap()) as usize;
                return Value::from(String::from_utf8(take(b, at, len).to_vec()).unwrap());
            }
            other => panic!("unknown primitive {other}"),
        };
        return json!({ p: hex(take(b, at, n)) });
    }
    if let Some(t) = ty.get("vec") {
        let len = u32::from_le_bytes(take(b, at, 4).try_into().unwrap()) as usize;
        return Value::Array((0..len).map(|_| decode(idl, t, b, at)).collect());
    }
    if let Some(t) = ty.get("option") {
        return match take(b, at, 1)[0] {
            0 => Value::Null,
            1 => json!({ "some": decode(idl, t, b, at) }),
            x => panic!("bad option tag {x}"),
        };
    }
    if let Some(a) = ty.get("array") {
        let n = a[1].as_u64().unwrap() as usize;
        return Value::Array((0..n).map(|_| decode(idl, &a[0], b, at)).collect());
    }
    let name = ty["defined"].as_str().unwrap();
    let d = def(idl, name);
    match d["kind"].as_str().unwrap() {
        "struct" => Value::Object(fields(idl, &d["fields"], b, at)),
        "enum" => {
            let tag = take(b, at, 1)[0] as usize;
            let v = &d["variants"].as_array().unwrap()[tag];
            json!({ "variant": v["name"], "tag": tag, "fields": fields(idl, &v["fields"], b, at) })
        }
        k => panic!("kind {k}"),
    }
}

fn fields(idl: &Value, fs: &Value, b: &[u8], at: &mut usize) -> serde_json::Map<String, Value> {
    fs.as_array().map_or(&vec![], |v| v).iter().map(|f| (f["name"].as_str().unwrap().to_owned(), decode(idl, &f["type"], b, at))).collect()
}

/// Encode the JSON `decode` made back to bytes, from the IDL alone.
fn encode(idl: &Value, ty: &Value, v: &Value, out: &mut Vec<u8>) {
    if let Some(p) = ty.as_str() {
        if p == "string" {
            let s = v.as_str().unwrap();
            out.extend((s.len() as u32).to_le_bytes());
            out.extend(s.as_bytes());
        } else {
            out.extend(unhex(v[p].as_str().unwrap()));
        }
        return;
    }
    if let Some(t) = ty.get("vec") {
        let a = v.as_array().unwrap();
        out.extend((a.len() as u32).to_le_bytes());
        a.iter().for_each(|x| encode(idl, t, x, out));
        return;
    }
    if let Some(t) = ty.get("option") {
        match v.get("some") {
            None => out.push(0),
            Some(x) => {
                out.push(1);
                encode(idl, t, x, out);
            }
        }
        return;
    }
    if let Some(a) = ty.get("array") {
        v.as_array().unwrap().iter().for_each(|x| encode(idl, &a[0], x, out));
        return;
    }
    let d = def(idl, ty["defined"].as_str().unwrap());
    let (fs, vals) = if d["kind"] == "enum" {
        out.push(v["tag"].as_u64().unwrap() as u8);
        (&d["variants"][v["tag"].as_u64().unwrap() as usize]["fields"], &v["fields"])
    } else {
        (&d["fields"], v)
    };
    for f in fs.as_array().map_or(&vec![], |a| a) {
        encode(idl, &f["type"], &vals[f["name"].as_str().unwrap()], out);
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
fn unhex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

fn spel() -> spel_framework_core::idl::SpelIdl {
    spel_framework_core::idl::SpelIdl::from_json(include_str!("../../artifacts/eth_attest-idl.json")).expect("SPEL reads the artifact")
}

/// Decodes `bytes` as `ty` through the IDL, to the last byte, and encodes it back; SPEL's own
/// decoder takes the same bytes as the same type.
fn round_trip(ty: Value, bytes: &[u8]) -> Value {
    let idl = idl();
    let mut at = 0;
    let v = decode(&idl, &ty, bytes, &mut at);
    assert_eq!(at, bytes.len(), "{ty}: {} bytes left after decoding through the IDL", bytes.len() - at);
    let mut again = Vec::new();
    encode(&idl, &ty, &v, &mut again);
    assert_eq!(again, bytes, "{ty}: the IDL re-encodes other bytes");
    let name = ty["defined"].as_str().expect("a named type");
    spel_framework_core::decode::decode_named(bytes, name, &spel()).unwrap_or_else(|e| panic!("SPEL's decoder refuses {name}: {e}"));
    v
}

/// A whole message: the tag byte names the IDL message, then its fields.
fn message_round_trip(m: &Message) -> Value {
    let idl = idl();
    let bytes = to_vec(m).unwrap();
    let msg = &idl["messages"].as_array().unwrap()[bytes[0] as usize];
    let mut at = 1;
    let v = fields(&idl, &msg["fields"], &bytes, &mut at);
    assert_eq!(at, bytes.len(), "{}: bytes left", msg["name"]);
    let mut again = vec![bytes[0]];
    for f in msg["fields"].as_array().unwrap() {
        encode(&idl, &f["type"], &v[f["name"].as_str().unwrap()], &mut again);
    }
    assert_eq!(again, bytes);
    let (name, _) = spel_framework_core::decode::decode_message(&bytes, &spel()).unwrap_or_else(|e| panic!("SPEL's decoder refuses the message: {e}"));
    assert_eq!(Value::from(name), msg["name"]);
    json!({ "message": msg["name"], "fields": v })
}

fn config() -> InstanceConfig {
    InstanceConfig {
        evm_chain_id: 11_155_111,
        genesis_validators_root: [1; 32],
        genesis_time: 1_655_733_600,
        seconds_per_slot: 12,
        forks: core::array::from_fn(|i| Fork { epoch: i as u64 * 7, version: [0x90, 0, 0, i as u8] }),
        checkpoint: [2; 32],
        min_participants: 342,
        salt: [3; 32],
    }
}

fn summary(next: bool) -> LcSummary {
    LcSummary {
        instance_id: [4; 32],
        evm_chain_id: 11_155_111,
        finalized: Finalized {
            beacon: BeaconHeader { slot: 11_608_064, proposer_index: 9, parent_root: [5; 32], state_root: [6; 32], body_root: [7; 32] },
            beacon_root: [8; 32],
            execution: ExecutionAnchor { block_hash: [9; 32], state_root: Some([10; 32]), block_number: Some(12_158_083) },
        },
        current_committee: [11; 32],
        next_committee: next.then_some([12; 32]),
        updates: 55,
    }
}

fn keys() -> KeyWitnesses {
    KeyWitnesses { aggregate: [13; 96], absent: vec![(3, [14; 96]), (511, [15; 96])] }
}

fn job(miller: bool) -> PeriodJob {
    PeriodJob {
        prev: summary(false),
        next: summary(true),
        update_digest: [16; 32],
        signing_root: [17; 32],
        signature: [18; 96],
        bits: [0xF7; 64],
        committee: [19; 32],
        not_before_ms: 1_795_000_000_000,
        deadline_ms: 1_796_000_000_000,
        miller: miller.then(|| vec![20; 576]),
    }
}

#[test]
fn the_committed_idl_is_what_the_source_generates() {
    let attest = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let scratch = std::env::temp_dir().join(format!("eth-attest-idl-test-{}", std::process::id()));
    let text = eth_attest_idl::generate(&attest, &scratch).unwrap();
    let _ = std::fs::remove_dir_all(&scratch);
    assert_eq!(text, include_str!("../../artifacts/eth_attest-idl.json"), "run `cargo run --release -- --write ../artifacts/eth_attest-idl.json`");
    // and SPEL's own reader takes it
    let parsed = spel_framework_core::idl::SpelIdl::from_json(&text).unwrap();
    assert_eq!(parsed.name, "rfp021_attest");
    assert_eq!(parsed.messages.iter().map(|m| (m.name.as_str(), m.tag)).collect::<Vec<_>>(), [("Instruction", 0), ("Effect", 1), ("Query", 2)]);
    assert_eq!(parsed.state_types, eth_attest_idl::STATE_TYPES, "the four account states, in actor order");
    let x = idl();
    let actors: Vec<&str> = x["x-rfp021"]["actors"].as_array().unwrap().iter().map(|a| a["state"]["defined"].as_str().unwrap()).collect();
    assert_eq!(actors, eth_attest_idl::STATE_TYPES);
}

#[test]
fn the_generator_is_spel_v0_8_1_on_lez_v0_4_1() {
    let lock = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.lock")).unwrap();
    let spel = format!("source = \"git+https://github.com/logos-co/spel.git?tag={}#{}\"", eth_attest_idl::SPEL_TAG, eth_attest_idl::SPEL_COMMIT);
    assert!(lock.contains(&spel), "Cargo.lock pins {spel}");
    assert!(lock.contains("logos-execution-zone.git?tag=v0.4.1#347821138182b9daf09b5a8472ef003d959f51b2"), "LEZ v0.4.1");
    assert!(!lock.contains("tag=v0.4.0-rc") && !lock.contains("tag=v0.4.0#"), "no other LEZ release in the lock");
    assert!(idl()["x-rfp021"]["generated_by"].as_str().unwrap().contains(eth_attest_idl::SPEL_COMMIT));
}

/// The PDA rule and seeds the IDL describes (and lc-follower and lez_light_client compute by hand)
/// are lee_core v0.4.1's `AccountId::for_public_pda` over attest/core's seeds: the addresses
/// recorded from the rc3 public demo chain come out the same, and the job id is SHA-256 over the
/// store's Borsh bytes as the follower hashes them.
#[test]
fn the_pda_rule_on_lez_v0_4_1_gives_the_recorded_addresses() {
    use lee_core::account::AccountId;
    let v: Value = serde_json::from_str(include_str!("../../follower/tests/data/instance.json")).unwrap();
    let program: AccountId = v["program"].as_str().unwrap().parse().unwrap();
    let id: [u8; 32] = unhex(v["instance"].as_str().unwrap().trim_start_matches("0x")).try_into().unwrap();
    let config: InstanceConfig = borsh::from_slice(&unhex(v["config_hex"].as_str().unwrap())).unwrap();
    assert_eq!(instance_id(&program, &config), id);
    assert_eq!(config_address(&program, &id).to_string(), v["config_pda"].as_str().unwrap());
    assert_eq!(store_address(&program, &id).to_string(), v["store_pda"].as_str().unwrap());
    let bh: [u8; 32] = unhex(v["anchor_block_hash"].as_str().unwrap().trim_start_matches("0x")).try_into().unwrap();
    assert_eq!(anchor_address(&program, &id, &Anchor::BlockHash(bh)).to_string(), v["anchor_pda"].as_str().unwrap());
    // the rule as x-rfp021 writes it
    let pda = |seed: [u8; 32]| AccountId::new(sha256(&[b"/LEE/v0.2/AccountId/PDA/", &[0; 8], program.value(), &seed]));
    assert_eq!(store_address(&program, &id), pda(sha256(&[b"/RFP021/attest/store/v1", &id])));
    let prev: LcSummary = borsh::from_slice(&unhex(v["store_hex"].as_str().unwrap())).unwrap();
    let digest = [0x5a; 32];
    let jid = job_id(&prev, &digest);
    assert_eq!(jid, sha256(&[b"RFP021/job/v1", &unhex(v["store_hex"].as_str().unwrap()), &digest]));
    assert_eq!(job_address(&program, &jid), pda(sha256(&[b"/RFP021/attest/job/v1", &jid])));
    assert!(idl()["x-rfp021"]["pda"].as_str().unwrap().contains("lee_core v0.4.1"));
}

#[test]
fn variant_docs_carry_the_program_s_own_comments() {
    let idl = idl();
    let docs = idl["x-rfp021"]["variant_docs"].as_object().unwrap();
    assert!(docs["Instruction::CloseJob"].as_str().unwrap().starts_with("Close a job whose `prev` is no longer the store's state"));
    assert!(docs["Effect::JobClose"].as_str().unwrap().contains("the job closes if the store has moved"));
    for (k, _) in docs {
        let (e, var) = k.split_once("::").unwrap();
        assert!(def(&idl, e)["variants"].as_array().unwrap().iter().any(|x| x["name"] == var), "{k} is a variant of the IDL");
    }
    // format 2 itself carries no variant docs
    for e in eth_attest_idl::DOCUMENTED_ENUMS {
        assert!(def(&idl, e)["variants"].as_array().unwrap().iter().all(|x| x.get("docs").is_none()));
    }
}

#[test]
fn every_instruction_round_trips() {
    let all = vec![
        Instruction::Init { config: config(), bootstrap: vec![1, 2, 3] },
        Instruction::Update { config: config(), prev: summary(true), current_committee: vec![4; 10], next_committee: Some(vec![5; 3]), update: LcUpdate::Period(vec![6; 7]) },
        Instruction::Update { config: config(), prev: summary(false), current_committee: vec![], next_committee: None, update: LcUpdate::Finality(vec![1]) },
        Instruction::UpdatePublic { config: config(), prev: summary(true), committee: vec![7; 24_624], keys: keys(), update: vec![8; 900] },
        Instruction::PeriodBegin { config: config(), prev: summary(false), update: vec![9; 50] },
        Instruction::PeriodFinish { job: job(false), committee: vec![10; 5], keys: keys() },
        Instruction::CloseJob { job_id: [11; 32] },
        Instruction::FinalityBegin { config: config(), prev: summary(true), committee: vec![12; 4], keys: keys(), update: vec![13; 4] },
        Instruction::FinalityFinish { job_id: [14; 32] },
        Instruction::InitSynthetic { config: config(), genesis: summary(true) },
    ];
    let mut seen = std::collections::BTreeSet::new();
    for i in all {
        let v = message_round_trip(&Message::Instruction(i));
        assert_eq!(v["message"], "Instruction");
        seen.insert(v["fields"]["0"]["variant"].as_str().unwrap().to_owned());
    }
    let idl = idl();
    let declared: std::collections::BTreeSet<String> = def(&idl, "Instruction")["variants"].as_array().unwrap().iter().map(|v| v["name"].as_str().unwrap().to_owned()).collect();
    assert_eq!(seen, declared, "every Instruction variant the IDL declares was exercised");
    // the tuple the IDL calls AbsentKey: index then key
    let v = message_round_trip(&Message::Instruction(Instruction::PeriodFinish { job: job(true), committee: vec![], keys: keys() }));
    assert_eq!(v["fields"]["0"]["fields"]["keys"]["absent"][1]["index"]["u16"], "ff01");
}

#[test]
fn every_effect_and_query_round_trips() {
    let rec = AnchorRecord { instance_id: [1; 32], evm_chain_id: 1, anchor: Anchor::StateRoot([2; 32]), beacon_slot: 3, beacon_root: [4; 32], block_number: Some(5) };
    let effects = vec![
        Effect::Create { config: config(), genesis: summary(false) },
        Effect::Open { genesis: summary(false) },
        Effect::Advance { prev: summary(false), next: summary(true) },
        Effect::RecordAnchor(rec),
        Effect::JobOpen(job(false)),
        Effect::JobFinish { job: job(true), committee: vec![1, 2], keys: keys() },
        Effect::JobClose { job_id: [5; 32] },
        Effect::AssertStale { prev: summary(true) },
        Effect::JobFinalize { job_id: [6; 32] },
        Effect::AssertCurrent { prev: summary(false) },
    ];
    let n = effects.len();
    for e in effects {
        message_round_trip(&Message::Effect(e));
    }
    assert_eq!(def(&idl(), "Effect")["variants"].as_array().unwrap().len(), n);
    for q in [Query::AssertAnchor { instance_id: [7; 32], evm_chain_id: 11_155_111, anchor: Anchor::BlockHash([8; 32]) }, Query::AssertInstance { instance_id: [9; 32], evm_chain_id: 1 }] {
        message_round_trip(&Message::Query(q));
    }
}

#[test]
fn account_states_and_statements_round_trip() {
    round_trip(json!({"defined": "InstanceConfig"}), &to_vec(&config()).unwrap());
    round_trip(json!({"defined": "LcSummary"}), &to_vec(&summary(true)).unwrap());
    round_trip(json!({"defined": "AnchorRecord"}), &to_vec(&AnchorRecord { instance_id: [1; 32], evm_chain_id: 1, anchor: Anchor::BlockHash([2; 32]), beacon_slot: 3, beacon_root: [4; 32], block_number: None }).unwrap());
    round_trip(json!({"defined": "JobState"}), &to_vec(&JobState::Open(job(true))).unwrap());
    round_trip(json!({"defined": "JobState"}), &to_vec(&JobState::Done).unwrap());
    round_trip(json!({"defined": "Advanced"}), &to_vec(&Advanced { instance_id: [1; 32], beacon_slot: 2, block_hash: [3; 32], next_committee_known: true }).unwrap());
    let ctx = StatementContext { evm_chain_id: 11_155_111, instance_id: [5; 32] };
    round_trip(json!({"defined": "StorageStatement"}), &to_vec(&StorageStatement { context: ctx, address: [6; 20], slot: [7; 32], predicate: Predicate::Ne([0; 32]), anchor: Anchor::BlockHash([8; 32]) }).unwrap());
    round_trip(json!({"defined": "AccountStatement"}), &to_vec(&AccountStatement { context: ctx, address: [6; 20], field: AccountField::CodeHash, predicate: Predicate::Eq([1; 32]), anchor: Anchor::StateRoot([8; 32]) }).unwrap());
    round_trip(json!({"defined": "LogStatement"}), &to_vec(&LogStatement { context: ctx, anchor: Anchor::BlockHash([9; 32]), tx_index: 4, log_index: 1, log: Log { address: [1; 20], topics: vec![[2; 32], [3; 32]], data: vec![4; 70] } }).unwrap());
    // every account kind and statement the extension names is a type of the IDL
    let idl = idl();
    for a in idl["x-rfp021"]["actors"].as_array().unwrap() {
        def(&idl, a["state"]["defined"].as_str().unwrap());
    }
}

#[test]
fn real_stores_from_the_public_demo_chain_decode_through_the_idl() {
    let v: Value = serde_json::from_str(include_str!("../../follower/tests/data/stores.json")).unwrap();
    for s in v["stores"].as_array().unwrap() {
        let bytes = unhex(s["state_hex"].as_str().unwrap());
        let d = round_trip(json!({"defined": "LcSummary"}), &bytes);
        let typed: LcSummary = borsh::from_slice(&bytes).unwrap();
        assert_eq!(d["finalized"]["beacon"]["slot"]["u64"], hex(&typed.finalized.beacon.slot.to_le_bytes()));
        assert_eq!(format!("0x{}", hex(&typed.instance_id)), s["instance"].as_str().unwrap());
    }
}

#[test]
fn the_real_instance_s_config_and_anchor_decode_through_the_idl() {
    let v: Value = serde_json::from_str(include_str!("../../follower/tests/data/instance.json")).unwrap();
    let c = round_trip(json!({"defined": "InstanceConfig"}), &unhex(v["config_hex"].as_str().unwrap()));
    assert_eq!(c["evm_chain_id"]["u64"], hex(&11_155_111u64.to_le_bytes()));
    let typed: InstanceConfig = borsh::from_slice(&unhex(v["config_hex"].as_str().unwrap())).unwrap();
    assert_eq!(typed.forks[7].epoch, 353_024);
    let a = round_trip(json!({"defined": "AnchorRecord"}), &unhex(v["anchor_hex"].as_str().unwrap()));
    assert_eq!(a["anchor"]["variant"], "BlockHash");
}

#[test]
fn the_event_selector_is_the_program_s() {
    let idl = idl();
    let e = &idl["events"][0];
    assert_eq!(e["name"], "Advanced");
    // attest/program/src/lib.rs: sha256(&[b"rfp021_attest::", name])[..8]
    assert_eq!(e["selector"], hex(&sha256(&[b"rfp021_attest::", b"Advanced"])[..8]));
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.path().is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()));
        } else {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

/// Each rewrite is guarded: a program changed where a rewrite reads it makes generation fail
/// instead of producing a wrong IDL. Each case changes one thing in a temporary copy of
/// `attest/core` and `attest/program`.
#[test]
fn the_rewrites_refuse_a_changed_program() {
    let attest = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.."));
    type Edit = fn(&std::path::Path);
    let cases: [(&str, Edit, &str); 5] = [
        ("the tuple field changed", |d| edit(&d.join("core/src/lib.rs"), "pub absent: Vec<(u16, G1Uncompressed)>,", "pub absent: Vec<(u32, G1Uncompressed)>,"), "exactly once"),
        ("a path dependency", |d| edit(&d.join("core/Cargo.toml"), "[dependencies]", "[dependencies]\nextra = { path = \"../extra\" }"), "path dependency"),
        ("an event without its struct", |d| edit(&d.join("program/src/lib.rs"), "\"Advanced\",", "\"Moved\","), "not a struct"),
        ("an event named by a variable", |d| edit(&d.join("program/src/lib.rs"), "\"Advanced\",", "NAME,"), "string literal"),
        ("another namespace literal shape", |d| edit(&d.join("program/src/lib.rs"), "b\"rfp021_attest::\"", "NAMESPACE"), "namespace literal"),
    ];
    for (what, change, want) in cases {
        let dir = std::env::temp_dir().join(format!("attest-idl-guard-{}-{}", std::process::id(), what.replace(' ', "-")));
        let _ = std::fs::remove_dir_all(&dir);
        for part in ["core/src", "program/src"] {
            copy_dir(&attest.join(part), &dir.join(part));
        }
        std::fs::copy(attest.join("core/Cargo.toml"), dir.join("core/Cargo.toml")).unwrap();
        assert!(eth_attest_idl::generate(&dir, &dir.join("scratch")).is_ok(), "{what}: the unchanged copy generates");
        change(&dir);
        let err = eth_attest_idl::generate(&dir, &dir.join("scratch")).expect_err(what);
        assert!(err.contains(want), "{what}: {err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

fn edit(f: &std::path::Path, from: &str, to: &str) {
    let text = std::fs::read_to_string(f).unwrap();
    assert!(text.contains(from), "{}: no `{from}`", f.display());
    std::fs::write(f, text.replacen(from, to, 1)).unwrap();
}
