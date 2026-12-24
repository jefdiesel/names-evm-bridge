// SPDX-License-Identifier: MIT OR Apache-2.0
//! The privacy circuit the guests pin follows the LEZ tag of `lee_core` (Cargo.toml, moved by
//! scripts/set-lez-version.sh): cfg `lez_v040` or `lez_v041`. Another tag fails the build until its
//! circuit id is added (lib.rs, networks/lez-protocols.json).
fn main() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rustc-check-cfg=cfg(lez_v040, lez_v041)");
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let toml = std::fs::read_to_string(format!("{dir}/Cargo.toml")).unwrap();
    let tag = toml
        .lines()
        .filter(|l| l.contains("logos-execution-zone.git"))
        .find_map(|l| l.split("tag = \"").nth(1).and_then(|r| r.split('"').next()))
        .expect("lee_core with a tag");
    println!("cargo:rustc-env=LEZ_PROTOCOL={tag}");
    match tag {
        "v0.4.0" => println!("cargo:rustc-cfg=lez_v040"),
        "v0.4.1" => println!("cargo:rustc-cfg=lez_v041"),
        other => panic!("LEZ {other}: add its privacy circuit id to outbound/core/src/lib.rs and networks/lez-protocols.json"),
    }
}
