// SPDX-License-Identifier: MIT OR Apache-2.0
//! The vendored lez-bridge crates (rust-lib/vendor, written by vendor/sync.sh) are byte-for-byte
//! copies of their originals' `src/` (and the whole patched Helios). Skipped, with a note, where
//! the lez-bridge tree is not beside the module (the module build's copy of the source).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.insert(p.strip_prefix(root).unwrap().to_path_buf(), std::fs::read(&p).unwrap());
            }
        }
    }
    out
}

#[test]
fn vendor_is_in_sync() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lb = here.join("../../../lez-bridge");
    if !lb.join("attest").is_dir() {
        eprintln!("vendor_is_in_sync: no lez-bridge tree beside the module; skipped");
        return;
    }
    for (name, from, sub) in [
        ("lc_follower", "attest/follower", "src"),
        ("eth_attest", "attest/program", "src"),
        ("eth_attest_core", "attest/core", "src"),
        ("helios-consensus-core", "attest/vendor/helios-consensus-core", ""),
    ] {
        let a = files(&lb.join(from).join(sub));
        let b = files(&here.join("vendor").join(name).join(sub));
        assert!(!a.is_empty(), "{from}: nothing to compare");
        assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>(), "vendor/{name}: other files than lez-bridge/{from}; run vendor/sync.sh");
        for (k, v) in &a {
            assert!(b[k] == *v, "vendor/{name}/{sub}/{}: differs from lez-bridge/{from}; run vendor/sync.sh", k.display());
        }
    }
}
