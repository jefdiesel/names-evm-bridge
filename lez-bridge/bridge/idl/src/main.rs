// SPDX-License-Identifier: MIT OR Apache-2.0
//! `lez-bridge-idl` prints the bridge program's IDL; `--out F` writes it to F; `--check F` exits 1
//! when F differs from what the source generates.

use std::process::exit;

fn main() {
    let bridge = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let scratch = std::env::temp_dir().join(format!("lez-bridge-idl-{}", std::process::id()));
    let out = lez_bridge_idl::generate(&bridge, &scratch);
    let _ = std::fs::remove_dir_all(&scratch);
    let text = out.unwrap_or_else(|e| {
        eprintln!("error: {e}");
        exit(2)
    });
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => print!("{text}"),
        ["--out", f] => std::fs::write(f, &text).unwrap_or_else(|e| {
            eprintln!("{f}: {e}");
            exit(2)
        }),
        ["--check", f] => {
            if std::fs::read_to_string(f).ok().as_deref() != Some(text.as_str()) {
                eprintln!("{f} is missing or out of date: run `lez-bridge-idl --out {f}`");
                exit(1);
            }
            println!("{f}: up to date");
        }
        _ => {
            eprintln!("usage: lez-bridge-idl [--out FILE | --check FILE]");
            exit(2)
        }
    }
}
