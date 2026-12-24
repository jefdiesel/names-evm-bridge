// SPDX-License-Identifier: MIT OR Apache-2.0
//! `eth-attest-idl` prints the attestation program's IDL; `--write F` (or `--out F`) writes it; `--check F` exits 1
//! when F differs from what the source generates (CI-style, as lez-programs' `check-idl`).

fn main() {
    let attest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let scratch = std::env::temp_dir().join(format!("eth-attest-idl-{}", std::process::id()));
    let out = eth_attest_idl::generate(&attest, &scratch);
    let _ = std::fs::remove_dir_all(&scratch);
    let text = out.unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2)
    });
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => print!("{text}"),
        ["--write" | "--out", f] => std::fs::write(f, &text).unwrap_or_else(|e| {
            eprintln!("{f}: {e}");
            std::process::exit(2)
        }),
        ["--check", f] => {
            if std::fs::read_to_string(f).ok().as_deref() != Some(text.as_str()) {
                eprintln!("{f} is missing or out of date: run `eth-attest-idl --write {f}`");
                std::process::exit(1);
            }
            println!("{f}: up to date");
        }
        _ => {
            eprintln!("usage: eth-attest-idl [--write FILE | --check FILE]");
            std::process::exit(2)
        }
    }
}
