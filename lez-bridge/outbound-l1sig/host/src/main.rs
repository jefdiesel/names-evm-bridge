// SPDX-License-Identifier: MIT OR Apache-2.0
//! `l1sig`: the accredited-checkpoint guests in RISC Zero's executor (branch `seqsig-accredited`). Executes
//! by default; proves only with `--prove` (owner-started, on a GPU runtime: see `colab-prove.sh`; the
//! in-process prover only, under outbound_host's `prove_gate`). Inputs are borsh files made by
//! `l1sig-witness borsh` (lez-bridge/l1sig, pure Rust) from the witness JSON `tools/l1sig-fetch.py` writes.
//!
//! ```text
//! l1sig ids
//! l1sig genesis --dir BLOCKS --block N --bridge ID [--out STATE.bin]
//! l1sig aux     --input AUX.bin [--po2 N] [--expect-refusal] [--elf E] [--image-id H] [--prove --out DIR]
//! l1sig update  --state STATE.bin --dir BLOCKS --to N --witness W.bin [--po2 N] [--expect-refusal] [--out DIR]
//!               [--elf E] [--image-id H] [--prove]
//! l1sig verify  --receipt receipt.bin --image-id H [--journal journal.hex]
//! ```
//!
//! `--image-id H` pins the guest (the id the gate and vault store): the embedded guest, or `--elf E` (the
//! reproducible build's ELF), runs only if its computed id is H. `--prove` needs the pin and `--out DIR`;
//! it executes first (all the checks below), then proves the same inputs to a succinct receipt, checks it
//! natively, and writes DIR/receipt.bin, proof.json, journal.hex. The Groth16 seal the gate's verifier
//! takes is `outbound_wrap wrap --receipt DIR/receipt.bin --image-id H` (x86-64 Linux, GPU or Docker).
//!
//! `aux` runs the aux guest (rotation, equivocation or checkpoint) and requires its journal to equal
//! `l1sig_core::aux_journal`. `update` prepares the G2-lite input natively from the cached LEZ blocks
//! (outbound_host `Store`, `--dir` holding `block-<id>.bin`; nothing is fetched), runs the update guest,
//! requires its journal to be the native vault journal followed by `l1sig_core::update_tail` anchored at
//! block N, runs the failsafe guest (TrustedTip, V2 journal) on the same batch, and prints both cycle counts.
//! With `--out DIR` it also writes what `L1SigGate.submit` / `finalize` take: journal.hex, run.txt (the
//! RunPost[] tuples), vault-journal.hex, and anchor-msg.hex (the checkpoint the update moves the gate to).

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use l1sig_core::{Anchor, AuxInput, EndorseWitness};
use outbound_host::{Guest, HostState, Store, check_receipt, digest_bytes, h0x, load_receipt, parse_hex, prepare, prove_env, save_receipt, sha256};
use risc0_zkvm::{
    ExecutorEnv, ExecutorImpl, ExitCode, MaybePruned, Receipt, ReceiptClaim,
    sha::{Digest, Digestible as _},
};
use std::{collections::HashMap, path::Path};

include!(concat!(env!("OUT_DIR"), "/methods.rs"));

const LABEL: &str = "EXECUTOR ONLY: no proof, no chain";
const PROVED_LABEL: &str = "PROVED (succinct, in-process prover): a real receipt, checked natively; no chain";

struct GuestRun {
    journal: Vec<u8>,
    user_cycles: u64,
    total_cycles: u64,
    segments: usize,
    stdout: Vec<u8>,
}

fn run_guest(elf: &[u8], image: [u8; 32], blobs: &[&[u8]], po2: Option<u32>) -> Result<GuestRun> {
    run_guest_with_assumptions(elf, image, blobs, po2, &[])
}

/// The guest's environment: each blob length-prefixed, the private receipts as assumptions, the guest's
/// stdout (its cycle profile) into `stdout`. Execution and proving build it the same way.
fn guest_env<'a>(blobs: &[&[u8]], po2: Option<u32>, assumptions: &[Receipt], stdout: &'a mut Vec<u8>) -> Result<ExecutorEnv<'a>> {
    let mut b = ExecutorEnv::builder();
    if let Some(n) = po2 {
        ensure!((15..=22).contains(&n), "segment po2 {n} outside 15..=22");
        b.segment_limit_po2(n);
    }
    for r in assumptions {
        b.add_assumption(r.clone());
    }
    for x in blobs {
        b.write_slice(&(x.len() as u32).to_le_bytes());
        b.write_slice(x);
    }
    b.stdout(stdout);
    b.build()
}

fn run_guest_with_assumptions(
    elf: &[u8],
    image: [u8; 32],
    blobs: &[&[u8]],
    po2: Option<u32>,
    assumptions: &[Receipt],
) -> Result<GuestRun> {
    let mut stdout = Vec::new();
    let s = {
        let env = guest_env(blobs, po2, assumptions, &mut stdout)?;
        ExecutorImpl::from_elf(env, elf)?.run()?
    };
    ensure!(s.exit_code == ExitCode::Halted(0), "exit {:?}", s.exit_code);
    let journal = s.journal.as_ref().context("no journal")?.bytes.clone();
    if assumptions.is_empty() {
        let want = ReceiptClaim::ok(Digest::from_bytes(image), MaybePruned::Pruned(Digest::from(sha256(&journal))));
        ensure!(s.claim()?.digest() == want.digest(), "claim does not commit to sha256(journal)");
    }
    Ok(GuestRun { journal, user_cycles: s.user_cycles, total_cycles: s.total_cycles, segments: s.segments.len(), stdout })
}

fn args() -> (String, HashMap<String, String>) {
    let v: Vec<String> = std::env::args().skip(1).collect();
    let cmd = v.first().cloned().unwrap_or_default();
    let mut m = HashMap::new();
    let mut i = 1;
    while i < v.len() {
        let k = v[i].trim_start_matches("--").to_string();
        if i + 1 < v.len() && !v[i + 1].starts_with("--") {
            m.insert(k, v[i + 1].clone());
            i += 2;
        } else {
            m.insert(k, String::new());
            i += 1;
        }
    }
    (cmd, m)
}

fn unhex(s: &str) -> Result<Vec<u8>> {
    let s = s.trim_start_matches("0x");
    ensure!(s.len() % 2 == 0 && s.bytes().all(|c| c.is_ascii_hexdigit()), "not hex");
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(Into::into)).collect()
}

fn get<'a>(m: &'a HashMap<String, String>, k: &str) -> Result<&'a str> {
    m.get(k).map(String::as_str).ok_or_else(|| anyhow!("--{k} is required"))
}

fn po2(m: &HashMap<String, String>) -> Result<Option<u32>> {
    m.get("po2").map(|s| s.parse().context("--po2")).transpose()
}

/// The guest to run: the embedded one, or `--elf F` (a canonical, reproducibly built ELF). `--image-id H`
/// pins it (the id the gate/vault stores): a guest whose computed id differs does not run. `--prove`
/// needs the pin and `--out DIR`. Checked before any input is read.
fn guest(m: &HashMap<String, String>, embedded: Guest) -> Result<Guest> {
    let pin = m.get("image-id").map(|h| parse_hex::<32>(h)).transpose()?;
    if m.contains_key("prove") {
        ensure!(pin.is_some(), "--prove needs --image-id (the id the gate and vault store)");
        ensure!(m.get("out").is_some_and(|d| !d.is_empty()), "--prove needs --out DIR");
        ensure!(!m.contains_key("expect-refusal"), "--prove proves an accepted run: drop --expect-refusal");
    }
    match m.get("elf") {
        Some(f) => Guest::from_file(Path::new(f), pin.ok_or_else(|| anyhow!("--elf needs --image-id"))?),
        None => Guest::embedded_pinned(embedded, pin),
    }
}

/// OWNER-STARTED (`--prove`): proves the run just executed, with the same inputs, to a succinct receipt
/// (the Groth16 wrap is `outbound_wrap wrap`, a separate step), checks it natively and that its journal is
/// the executed one, and writes DIR/receipt.bin, DIR/proof.json and DIR/journal.hex.
fn prove_run(g: &Guest, blobs: &[&[u8]], po2: Option<u32>, assumptions: &[Receipt], journal: &[u8], dir: &Path) -> Result<()> {
    println!("PROVING (in-process prover, succinct) {} from {}", h0x(&g.image), g.source);
    let mut stdout = Vec::new();
    let pr = prove_env(guest_env(blobs, po2, assumptions, &mut stdout)?, g)?;
    ensure!(pr.receipt.journal.bytes == journal, "the proved journal differs from the executed one");
    std::fs::create_dir_all(dir)?;
    save_receipt(&pr.receipt, &dir.join("receipt.bin"))?;
    std::fs::write(dir.join("proof.json"), serde_json::to_string_pretty(&pr.report(g))?)?;
    std::fs::write(dir.join("journal.hex"), h0x(journal))?;
    println!("{PROVED_LABEL}");
    println!(
        "PROVED: {} receipt, {} user cycles, {} total, {} segments, {:.1} s; verified natively; {}",
        pr.kind,
        pr.user_cycles,
        pr.total_cycles,
        pr.segments,
        pr.secs,
        dir.join("receipt.bin").display()
    );
    Ok(())
}

fn main() -> Result<()> {
    let (cmd, m) = args();
    let update_id = digest_bytes(OUTBOUND_GUEST_L1SIG_ID);
    let aux_id = digest_bytes(L1SIG_AUX_GUEST_ID);
    let embedded = |elf: &[u8], image: [u8; 32]| Guest { elf: elf.to_vec(), image, source: "embedded".into() };
    match cmd.as_str() {
        "ids" => {
            println!("UPDATE_IMAGE_ID={}", h0x(&update_id));
            println!("AUX_IMAGE_ID={}", h0x(&aux_id));
            println!("UPDATE_ELF_SHA256={}", h0x(&sha256(OUTBOUND_GUEST_L1SIG_ELF)));
            println!("AUX_ELF_SHA256={}", h0x(&sha256(L1SIG_AUX_GUEST_ELF)));
        }
        "genesis" => {
            let store = Store::new(get(&m, "dir")?, None)?;
            let block: u64 = get(&m, "block")?.parse()?;
            let tip = store.block_ref(block)?;
            let st = HostState::genesis(outbound_host::parse_account(get(&m, "bridge")?)?, tip);
            if let Some(out) = m.get("out") {
                st.save(Path::new(out))?;
            }
            println!("G2_STATE={}", h0x(&st.g2.commitment()));
            println!("tip {} {}", tip.id, h0x(&tip.hash));
        }
        "aux" => {
            let g = guest(&m, embedded(L1SIG_AUX_GUEST_ELF, aux_id))?;
            let bytes = std::fs::read(get(&m, "input")?)?;
            let input: AuxInput = borsh::from_slice(&bytes).context("aux input does not decode")?;
            let native = l1sig_core::aux_journal(&input);
            let res = run_guest(&g.elf, g.image, &[&bytes], po2(&m)?);
            if m.contains_key("expect-refusal") {
                ensure!(res.is_err(), "the aux guest produced a journal; a refusal was expected");
                ensure!(native.is_err(), "native accepted but the guest refused");
                println!("REFUSED by the aux guest and natively ({:?}) [{LABEL}]", native.err());
                return Ok(());
            }
            let run = res.context("the aux guest refused")?;
            let j = native.map_err(|e| anyhow!("native refused ({e}) but the guest accepted"))?;
            ensure!(run.journal == j, "aux journal differs from l1sig_core::aux_journal");
            let check_cycles = u64::from_le_bytes(run.stdout.get(..8).and_then(|b| b.try_into().ok()).unwrap_or_default());
            println!("aux kind {}: {} user cycles ({} total, {} segments), of which the check {} [{LABEL}]", j[31], run.user_cycles, run.total_cycles, run.segments, check_cycles);
            println!("JOURNAL={}", h0x(&run.journal));
            println!("JOURNAL_DIGEST={}", h0x(&sha256(&run.journal)));
            if m.contains_key("prove") {
                prove_run(&g, &[&bytes], po2(&m)?, &[], &run.journal, Path::new(get(&m, "out")?))?;
            }
        }
        "update" => {
            let g = guest(&m, embedded(OUTBOUND_GUEST_L1SIG_ELF, update_id))?;
            let state = HostState::load(Path::new(get(&m, "state")?))?;
            let store = Store::new(get(&m, "dir")?, None)?;
            let to: u64 = get(&m, "to")?.parse()?;
            let from = state.g2.tip.id + 1;
            ensure!(to >= from, "--to {to} is not after the state's tip {}", state.g2.tip.id);
            let wbytes = std::fs::read(get(&m, "witness")?)?;
            let mut w: EndorseWitness = borsh::from_slice(&wbytes).context("witness does not decode")?;
            // as the guest: the run's start block is the state's tip, not the witness's
            w.start.tip = Anchor { block_id: state.g2.tip.id, block_hash: state.g2.tip.hash };
            let p = prepare(&state, store.range(from, to)?)?;
            ensure!(
                outbound_core::journal::UpdateJournal::abi_decode_v2(&p.journal).is_some(),
                "native vault journal is not V2"
            );
            let tip = store.block_ref(to)?;
            let anchor = Anchor { block_id: tip.id, block_hash: tip.hash };
            let native = l1sig_core::check_endorsement(&w, &anchor);
            let g2 = outbound_core::update::encode_input(&p.header, &p.blocks);
            let seg_po2 = po2(&m)?;
            let res = run_guest_with_assumptions(&g.elf, g.image, &[&g2, &wbytes], seg_po2, &p.receipts);
            if m.contains_key("expect-refusal") {
                ensure!(res.is_err(), "the update guest produced a journal; a refusal was expected");
                ensure!(native.is_err(), "native accepted but the guest refused");
                println!("REFUSED by the update guest and natively ({:?}) [{LABEL}]", native.err());
                return Ok(());
            }
            let run = res.context("the update guest refused")?;
            let e = native.map_err(|e| anyhow!("native refused ({e}) but the guest accepted"))?;
            let n = run.journal.len();
            let t = l1sig_core::TAIL_LEN;
            ensure!(n > t && run.journal[..n - t] == p.journal[..], "the guest's journal does not start with the native vault journal");
            ensure!(run.journal[n - t..] == l1sig_core::update_tail(&e), "journal tail");
            // the failsafe guest on the same batch, for the cycle comparison (absent in a RISC0_SKIP_BUILD
            // build, as on the GPU runtime, which proves an --elf: then the comparison is left out)
            let failsafe = outbound_host::Guest::failsafe();
            let compare = if failsafe.elf.is_empty() {
                "the failsafe guest is not in this build (RISC0_SKIP_BUILD): no comparison".to_string()
            } else {
                let tt = outbound_host::execute_guest(&failsafe, &p, seg_po2)?;
                format!(
                    "the failsafe guest (TrustedTip, V2 journal) on the same batch {} user cycles ({} segments); difference {} cycles ({} segments)",
                    tt.user_cycles,
                    tt.segments,
                    run.user_cycles as i64 - tt.user_cycles as i64,
                    run.segments as isize - tt.segments as isize
                )
            };
            let (check_cycles, posts, signers, bytes): (u64, u32, u32, u64) = borsh::from_slice(&run.stdout).unwrap_or_default();
            println!(
                "l1sig update guest: {} user cycles ({} segments); {compare}; endorsement check {} cycles for {posts} posts ({bytes} transaction bytes), {signers} endorsers; vault journal V2 {} bytes, total {} bytes, private tx {} [{LABEL}]",
                run.user_cycles,
                run.segments,
                check_cycles,
                p.journal.len(),
                n,
                p.out.stats.private_verified
            );
            println!("JOURNAL_DIGEST={}", h0x(&sha256(&run.journal)));
            if let Some(dir) = m.get("out") {
                // What L1SigGate.submit and finalize take: the whole journal, the run it publishes
                // (RunPost[] as cast writes tuples: (signer | counted << 16, MsgId)), the vault part.
                let dir = Path::new(dir);
                std::fs::create_dir_all(dir)?;
                std::fs::write(dir.join("journal.hex"), h0x(&run.journal))?;
                std::fs::write(dir.join("vault-journal.hex"), h0x(&run.journal[..n - t]))?;
                let posts: Vec<String> =
                    e.run.iter().map(|(s, c, mid)| format!("({},{})", l1sig_core::run_entry(*s, *c), h0x(mid))).collect();
                std::fs::write(dir.join("run.txt"), format!("[{}]", posts.join(",")))?;
                std::fs::write(dir.join("anchor-msg.hex"), h0x(&e.anchor_msg))?;
                println!("OUT={} (journal.hex, vault-journal.hex, run.txt, anchor-msg.hex)", dir.display());
            }
            if m.contains_key("prove") {
                prove_run(&g, &[&g2, &wbytes], seg_po2, &p.receipts, &run.journal, Path::new(get(&m, "out")?))?;
            }
        }
        "verify" => {
            // natively, as a verifier of the gate's kind would: any receipt kind but a fake, claim
            // ok(image, sha256(journal)) with no assumption left, the journal the expected one if given
            let r = load_receipt(Path::new(get(&m, "receipt")?))?;
            let image = parse_hex::<32>(get(&m, "image-id")?)?;
            let want = m
                .get("journal")
                .map(|f| -> Result<Vec<u8>> { unhex(std::fs::read_to_string(f)?.trim()) })
                .transpose()?;
            let kind = check_receipt(&r, image, want.as_deref())?;
            println!("VERIFIED: {kind} receipt for image {}; claim ok(image, sha256(journal)), no assumptions", h0x(&image));
            println!("JOURNAL_DIGEST={}", h0x(&sha256(&r.journal.bytes)));
        }
        "" | "help" | "--help" => println!(
            "l1sig ids | genesis --dir D --block N --bridge ID [--out F] | aux --input F | update --state F --dir D --to N --witness F [--out DIR] | verify --receipt F --image-id H [--journal F]\n  aux/update: [--elf E] [--image-id H] [--prove (needs --image-id, --out)]  [{LABEL}]"
        ),
        c => bail!("unknown command {c}"),
    }
    Ok(())
}
