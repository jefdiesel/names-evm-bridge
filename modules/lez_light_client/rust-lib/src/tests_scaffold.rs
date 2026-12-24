// SPDX-License-Identifier: MIT OR Apache-2.0
//! The scaffold patch (build.rs, scaffold_patch.rs) on this module's own generated scaffold
//! (testdata/scaffold/provider_gen-lez_light_client.rs.txt: logos-lidl-gen of builder c1572d8 on
//! lez_light_client.lidl with its two dependency contracts, written by check-scaffold.sh).

mod patch {
    include!(concat!(env!("CARGO_MANIFEST_DIR"), "/scaffold_patch.rs"));
}

const OWN: &str = include_str!("../testdata/scaffold/provider_gen-lez_light_client.rs.txt");
const LIDL: &str = include_str!("../lez_light_client.lidl");

#[test]
fn the_generated_scaffold_takes_its_lock_with_try_lock_at_all_three_sites() {
    assert!(OWN.contains("pub const LOGOS_MODULE_NAME: &str = \"lez_light_client\";"));
    assert_eq!(OWN.matches("INSTANCE.0.lock()").count(), 3);
    let patched = patch::patch_scaffold(OWN).unwrap();
    assert_eq!(patched.matches("INSTANCE.0.lock()").count(), 0);
    assert_eq!(patched.matches("INSTANCE.0.try_lock()").count(), 3);
    assert!(patched.contains("Err(_) => { crate::job::shutdown(); return 0 }"));
    assert!(patch::patch_scaffold(&OWN.replace("fn ensure_impl<", "fn ensure_it<")).is_err());
    assert!(patch::patch_scaffold(&patched).is_err());
}

#[test]
fn the_busy_answer_is_the_usual_envelope() {
    let a = super::scaffold_busy::answer("head");
    let v: serde_json::Value = serde_json::from_str(a.as_str().unwrap()).unwrap();
    assert_eq!((v["success"].as_bool(), v["busy"].as_bool()), (Some(false), Some(true)));
}

/// The copy is the scaffold of the committed contract: every method and event of the .lidl, and
/// no other (check-scaffold.sh regenerates it and compares byte for byte).
#[test]
fn the_scaffold_copy_is_the_contracts() {
    let methods: Vec<&str> = LIDL.lines().filter_map(|l| l.trim().strip_prefix("method ")).map(|l| &l[..l.find('(').unwrap()]).collect();
    let events: Vec<&str> = LIDL.lines().filter_map(|l| l.trim().strip_prefix("event ")).map(|l| &l[..l.find('(').unwrap()]).collect();
    assert_eq!(methods.len(), 23);
    assert_eq!(events, ["lc_state", "lc_step", "lc_alarm"]);
    for m in &methods {
        assert!(OWN.contains(&format!("\"{m}\" =>")), "the scaffold copy has no dispatch for {m}");
    }
    for e in &events {
        assert!(OWN.contains(&format!("pub fn emit_{e}(")), "the scaffold copy has no emit_{e}");
    }
    let dispatched = OWN.matches("\" => {").count();
    assert!(dispatched >= methods.len(), "{dispatched}");
}

/// The crate root imports no name the scaffold imports itself (lib.rs includes the scaffold at
/// the crate root; `use std::sync::{Arc, Mutex}` there broke a module build with E0252).
#[test]
fn the_crate_root_shares_no_import_with_the_scaffold() {
    fn imported(src: &str) -> std::collections::BTreeSet<String> {
        let mut names = std::collections::BTreeSet::new();
        for line in src.lines().filter(|l| l.starts_with("use ") || l.starts_with("pub use ")) {
            let body = line.trim_end_matches(';').split_once("use ").map_or("", |x| x.1);
            let list = match (body.find('{'), body.rfind('}')) {
                (Some(a), Some(b)) => body[a + 1..b].to_owned(),
                _ => body.rsplit("::").next().unwrap_or("").to_owned(),
            };
            for item in list.split(',').map(str::trim).filter(|i| !i.is_empty() && *i != "self") {
                let name = item.rsplit(" as ").next().unwrap().rsplit("::").next().unwrap();
                names.insert(name.to_owned());
            }
        }
        names
    }
    let scaffold = imported(OWN);
    assert!(scaffold.contains("Mutex") && scaffold.contains("CString"), "{scaffold:?}");
    let root = imported(include_str!("lib.rs"));
    assert!(root.contains("Arc"), "{root:?}");
    let both: Vec<_> = scaffold.intersection(&root).collect();
    assert!(both.is_empty(), "lib.rs imports {both:?} at the crate root, which the generated scaffold also imports");
}
