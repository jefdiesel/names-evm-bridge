// SPDX-License-Identifier: MIT OR Apache-2.0
//! `l1sig --prove` / `verify` refusals that need no proof and no input files: the guest pin and the
//! output folder are checked before anything is read, and `verify` refuses a dev-mode (fake) receipt.

use risc0_zkvm::{FakeReceipt, InnerReceipt, MaybePruned, Receipt, ReceiptClaim, sha::Digest};
use std::process::Command;

fn l1sig(args: &[&str]) -> (bool, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_l1sig"))
        .args(args)
        .env_remove("RISC0_DEV_MODE")
        .output()
        .expect("run l1sig");
    (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}

fn ids() -> (String, String) {
    let (ok, out) = l1sig(&["ids"]);
    assert!(ok, "{out}");
    let get = |k: &str| out.lines().find_map(|l| l.strip_prefix(k)).map(str::to_string).expect(k);
    (get("UPDATE_IMAGE_ID="), get("AUX_IMAGE_ID="))
}

fn refused(args: &[&str], want: &str) {
    let (ok, out) = l1sig(args);
    assert!(!ok, "{args:?} was accepted: {out}");
    assert!(out.contains(want), "{args:?}: wanted {want:?} in {out}");
}

#[test]
fn prove_needs_a_pin_and_an_out_dir() {
    let (upd, aux) = ids();
    refused(&["aux", "--input", "/nonexistent", "--prove", "--out", "/tmp/x"], "--prove needs --image-id");
    refused(&["update", "--state", "/nonexistent", "--prove", "--out", "/tmp/x"], "--prove needs --image-id");
    refused(&["aux", "--input", "/nonexistent", "--prove", "--image-id", &aux], "--prove needs --out DIR");
    refused(&["update", "--state", "/nonexistent", "--prove", "--image-id", &upd], "--prove needs --out DIR");
    refused(&["aux", "--input", "/nonexistent", "--prove", "--image-id", &aux, "--out", "/tmp/x", "--expect-refusal"], "drop --expect-refusal");
}

#[test]
fn a_wrong_pin_stops_before_any_input_is_read() {
    let (upd, aux) = ids();
    // the update guest's id given to aux, and the reverse: each embedded guest refuses the other's id
    refused(&["aux", "--input", "/nonexistent", "--image-id", &upd], "is not the pinned");
    refused(&["update", "--state", "/nonexistent", "--image-id", &aux], "is not the pinned");
    refused(&["aux", "--input", "/nonexistent", "--prove", "--image-id", &upd, "--out", "/tmp/x"], "is not the pinned");
    // the right pin passes the guest check and fails only on the missing input
    let (ok, out) = l1sig(&["aux", "--input", "/nonexistent", "--image-id", &aux]);
    assert!(!ok && !out.contains("is not the pinned"), "{out}");
}

#[test]
fn an_elf_needs_a_pin_and_must_be_a_guest() {
    let dir = std::env::temp_dir().join(format!("l1sig-elf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("not-an-elf.bin");
    std::fs::write(&f, b"not an elf").unwrap();
    let f = f.to_str().unwrap();
    refused(&["aux", "--input", "/nonexistent", "--elf", f], "--elf needs --image-id");
    let (_, aux) = ids();
    refused(&["aux", "--input", "/nonexistent", "--elf", f, "--image-id", &aux], "not a guest ELF");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn verify_refuses_a_fake_receipt() {
    let (_, aux) = ids();
    let image = Digest::from_bytes(outbound_host::parse_hex::<32>(&aux).unwrap());
    let journal = b"journal".to_vec();
    // (the claim's journal digest does not matter: a fake receipt is refused before any claim check)
    let claim = ReceiptClaim::ok(image, MaybePruned::Pruned(Digest::ZERO));
    let r = Receipt::new(InnerReceipt::Fake(FakeReceipt::new(claim)), journal);
    let dir = std::env::temp_dir().join(format!("l1sig-fake-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("receipt.bin");
    std::fs::write(&f, borsh::to_vec(&r).unwrap()).unwrap();
    refused(&["verify", "--receipt", f.to_str().unwrap(), "--image-id", &aux], "a fake (dev-mode) receipt: refused");
    std::fs::write(&f, b"not borsh").unwrap();
    refused(&["verify", "--receipt", f.to_str().unwrap(), "--image-id", &aux], "not a borsh receipt");
    std::fs::remove_dir_all(&dir).ok();
}
