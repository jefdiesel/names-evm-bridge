// SPDX-License-Identifier: MIT OR Apache-2.0
//! `l1sig-witness`: turns a witness JSON (what `tools/l1sig-fetch.py` writes) into the borsh input a
//! guest reads, and runs the same check natively. Pure Rust (feature `cli`), runs anywhere.
//!
//! ```text
//! l1sig-witness check <witness.json>                 native check; prints the journal (hex) or the refusal
//! l1sig-witness borsh <witness.json> <out.bin>       the guest input (aux: AuxInput; update: EndorseWitness)
//! ```
//!
//! Witness JSON (hex strings, no 0x):
//! `{"kind": "checkpoint"|"update"|"rotation"|"equivocation", "era": null | "<fork digest>",
//!   "committee": {"channel", "config_id", "threshold", "keys": [..]},
//!   "anchor": {"block_id", "block_hash"},                       (checkpoint, update)
//!   "posts": [{"tx", "sig": "<hex>" | null}],                    (checkpoint, update)
//!   "config": {"tx", "sigs": [{"index", "sig"}]},                (rotation)
//!   "a": {"era", "tx", "sig"}, "b": {...}}`                      (equivocation)
//!
//! An `update` witness is the update guest's second input; its anchor is NOT trusted from the file: the
//! guest takes it from the TrustedTip run. Here it is only used for the native check.

use l1sig_core::json::{Parsed, parse};
use l1sig_core::*;
use serde_json::Value;

fn die(m: &str) -> ! {
    eprintln!("l1sig-witness: {m}");
    std::process::exit(2)
}

fn hexs(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        die("usage: l1sig-witness check|borsh <witness.json> [out.bin]");
    }
    let text = std::fs::read_to_string(&args[2]).unwrap_or_else(|e| die(&format!("{}: {e}", args[2])));
    let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| die(&format!("{}: {e}", args[2])));
    let parsed = parse(&v).unwrap_or_else(|e| die(&e));
    match args[1].as_str() {
        "check" => {
            let res = match &parsed {
                Parsed::Update(w, a) => check_endorsement(w, a).map(|e| {
                    println!("endorsers {} of committee threshold {} (bitmap {:#b}); extended {}, skipped {}", e.signers(), e.threshold, e.signer_bitmap, e.extended, e.skipped);
                    update_tail(&e).to_vec()
                }),
                Parsed::Aux(x) => aux_journal(x),
            };
            match res {
                Ok(j) => println!("ACCEPTED journal{} {}", if matches!(parsed, Parsed::Update(..)) { " tail" } else { "" }, hexs(&j)),
                Err(e) => {
                    println!("REFUSED {e}");
                    std::process::exit(1)
                }
            }
        }
        "borsh" => {
            let out = args.get(3).unwrap_or_else(|| die("borsh: out file"));
            let bytes = match &parsed {
                Parsed::Update(w, _) => borsh::to_vec(w),
                Parsed::Aux(x) => borsh::to_vec(x),
            }
            .unwrap_or_else(|e| die(&format!("borsh: {e}")));
            std::fs::write(out, bytes).unwrap_or_else(|e| die(&format!("{out}: {e}")));
        }
        c => die(&format!("unknown command {c}")),
    }
}
