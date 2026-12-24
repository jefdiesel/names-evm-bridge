// SPDX-License-Identifier: MIT OR Apache-2.0
//! The LEZ release this crate builds against is the tag of its LEZ dependencies (Cargo.toml, moved
//! together by scripts/set-lez-version.sh): `LEZ_PROTOCOL` (env) and, from v0.4.1 on, the cfg
//! `lez_zone` (signatures bound to the chain's zone: `message_with_keys(zone, next)`, `getZoneId`).
fn main() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rustc-check-cfg=cfg(lez_zone)");
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let toml = std::fs::read_to_string(format!("{dir}/Cargo.toml")).unwrap();
    let tag = toml
        .lines()
        .filter(|l| l.contains("logos-execution-zone.git"))
        .find_map(|l| l.split("tag = \"").nth(1).and_then(|r| r.split('"').next()))
        .expect("a LEZ dependency with a tag");
    println!("cargo:rustc-env=LEZ_PROTOCOL={tag}");
    match tag {
        "v0.4.0" => {}
        "v0.4.1" => println!("cargo:rustc-cfg=lez_zone"),
        other => panic!("LEZ {other}: add it to networks/lez-protocols.json and to this build script"),
    }
}
