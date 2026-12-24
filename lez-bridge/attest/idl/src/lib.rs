// SPDX-License-Identifier: MIT OR Apache-2.0
//! The RFP-021 attestation program's IDL (RFP-021 Usability #4), in SPEL's format 2 for actor
//! programs, generated from `lez-bridge/attest/core` by SPEL's own generator
//! (`spel_framework_core::idl_gen::generate_idl`, the code behind `spel generate-idl`), SPEL
//! v0.8.1 (which pins LEZ v0.4.1). The method is the one `lez-bridge/bridge/idl` uses.
//!
//! The program was not written with SPEL. The generator reads a temporary copy of the core crate;
//! the program's own source is never changed (the bridge guest links `eth_attest_core`, so any
//! byte changed there changes a deployed image). What the generator cannot read as it stands is
//! handled in the copy, each rewrite guarded so that a change to the program breaks generation
//! instead of passing silently:
//!
//! 1. **The manifest.** `eth_attest_core`'s `Cargo.toml` inherits from the `lez-bridge`
//!    workspace (`version.workspace = true`, `lee_core.workspace = true`), which a copy outside
//!    that workspace cannot resolve, and the generator follows only `path = …` dependencies. The
//!    crate has none, so the copy's manifest names the package alone. Generation fails if the
//!    crate gains a path dependency (its types would then be missing).
//! 2. **A tuple.** `KeyWitnesses.absent` is `Vec<(u16, G1Uncompressed)>`; the generator refuses
//!    tuples. In the copy that one field is `Vec<AbsentKey>`, `AbsentKey { index: u16, key:
//!    G1Uncompressed }`: the same Borsh bytes (a tuple is its fields in order). The rewrite must
//!    match exactly once.
//! 3. **No events module.** The program emits events with `event("<Name>", &<Struct>)`
//!    (`attest/program/src`); the names are read from those calls and given to the generator as
//!    an `idl_events` module in the copy. Each name must be a struct of the core crate.
//! 4. **The namespace.** The program hashes `rfp021_attest::<Name>` for an event selector (the
//!    literal in its `fn event<`); the crate-derived default would be `eth_attest`.
//! 5. **Several untagged states.** Each PDA holds a bare struct or enum (config `InstanceConfig`,
//!    store `LcSummary`, anchor `AnchorRecord`, job `JobState`), with no tag that tells them
//!    apart. They are the IDL's `state_types`, in that order; `x-rfp021.actors` says which PDA
//!    holds which, with its seed.
//! 6. **The statements.** The statement types a consumer builds and asserts with
//!    `Query::AssertAnchor` (`inclusion::StorageStatement`, `AccountStatement`, `LogStatement`)
//!    are no message or state. A second generator run reads them through an IDL-only holder
//!    struct (not in the IDL) and their definitions are merged into `types`.
//!
//! The message enum is `Message` itself: `Instruction` (tag 0, from a transaction), `Effect`
//! (tag 1, between the program's own actors) and `Query` (tag 2, from anyone): the true first
//! byte of every message the program takes. Format 2 keeps doc comments on messages and fields
//! only, so `x-rfp021.variant_docs` carries those of every `Instruction`, `Effect` and `Query`
//! variant.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use spel_framework_core::idl_gen::{generate_idl, GenOptions};

/// The SPEL release whose generator this crate runs (`Cargo.toml` pins the tag, `Cargo.lock` its
/// commit, which the tests check).
pub const SPEL_TAG: &str = "v0.8.1";
pub const SPEL_COMMIT: &str = "2258072f167dbde78ce0d5566bcc5b06ed8b4675";

const TUPLE_FIELD: &str = "pub absent: Vec<(u16, G1Uncompressed)>,";
const TUPLE_REWRITE: &str = "pub absent: Vec<AbsentKey>,";
/// The second run's holder for the statement types (never in the IDL).
const STATEMENT_HOLDER: &str = "IdlStatements";

const IDL_ONLY: &str = r#"
/// One non-signer's key (IDL only: the program's type is the tuple `(u16, G1Uncompressed)`, the same Borsh bytes).
pub struct AbsentKey {
    /// The signer's index in the committee (0..512).
    pub index: u16,
    /// Its key, uncompressed.
    pub key: G1Uncompressed,
}

/// Not in the IDL: names the statement types for the generator's second run.
pub struct IdlStatements {
    pub storage: inclusion::StorageStatement,
    pub account: inclusion::AccountStatement,
    pub log: inclusion::LogStatement,
}
"#;

/// The account kinds of an instance in actor order, with their PDA seeds and state types
/// (`attest/core/src/lib.rs`: `config_seed`, `store_seed`, `anchor_seed`, `job_seed`).
pub const ACTORS: [(&str, &str, &str); 4] = [
    ("config", "SHA256(\"/RFP021/attest/config/v1\" ‖ instance_id)", "InstanceConfig"),
    ("store", "SHA256(\"/RFP021/attest/store/v1\" ‖ instance_id)", "LcSummary"),
    ("anchor", "SHA256(\"/RFP021/attest/anchor/v1\" ‖ instance_id ‖ kind ‖ value) (kind 1 block hash, 2 state root)", "AnchorRecord"),
    ("job", "SHA256(\"/RFP021/attest/job/v1\" ‖ job_id), job_id = SHA256(\"RFP021/job/v1\" ‖ borsh(prev) ‖ SHA256(update))", "JobState"),
];
/// The IDL's state types, in actor order.
pub const STATE_TYPES: [&str; 4] = [ACTORS[0].2, ACTORS[1].2, ACTORS[2].2, ACTORS[3].2];
/// The statements a consumer builds (`attest/core/src/inclusion.rs`).
pub const STATEMENTS: [&str; 3] = ["StorageStatement", "AccountStatement", "LogStatement"];
/// The enums whose variant docs `x-rfp021.variant_docs` carries.
pub const DOCUMENTED_ENUMS: [&str; 3] = ["Instruction", "Effect", "Query"];

/// `rfp021_attest`, the literal the program's `fn event<` hashes (`sha256(&[b"rfp021_attest::",
/// name])`), and the event names: the literal first argument of every `event(…)` call in the
/// program's sources (not `fn event<…>`, not the `.event(…)` method).
///
/// # Errors
/// The sources no longer have that shape, or an `event(…)` call names no literal.
pub fn program_events(program_src: &Path) -> Result<(String, Vec<String>), String> {
    let mut namespace = None;
    let mut names = Vec::new();
    let mut files: Vec<PathBuf> = std::fs::read_dir(program_src)
        .map_err(|e| format!("{}: {e}", program_src.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "rs"))
        .collect();
    files.sort();
    for f in files {
        let text = std::fs::read_to_string(&f).map_err(|e| format!("{}: {e}", f.display()))?;
        if let Some(i) = text.find("fn event<") {
            if namespace.is_some() {
                return Err("more than one `fn event<` in attest/program/src".into());
            }
            let rest = &text[i..];
            let body = &rest[..rest.find("\n}").unwrap_or(rest.len())];
            let a = body.find("b\"").ok_or("fn event has no namespace literal")? + 2;
            let b = body[a..].find("::\"").ok_or("fn event's namespace literal does not end in ::")?;
            if body[a..a + b].contains('"') {
                return Err("fn event's namespace literal does not end in ::".into());
            }
            namespace = Some(body[a..a + b].to_owned());
        }
        let mut at = 0;
        while let Some(i) = text[at..].find("event(") {
            let start = at + i;
            at = start + "event(".len();
            if text[..start].chars().next_back().is_some_and(|c| c == '.' || c == '_' || c.is_alphanumeric()) {
                continue;
            }
            let rest = text[at..].trim_start();
            let Some(r) = rest.strip_prefix('"') else {
                return Err(format!("an event(…) call at byte {start} of {} does not name its event with a string literal", f.display()));
            };
            let name = r[..r.find('"').ok_or("unterminated event name")?].to_owned();
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    if names.is_empty() {
        return Err("no event(\"<Name>\", …) call in attest/program/src".into());
    }
    Ok((namespace.ok_or("no `fn event<` in the program's sources")?, names))
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    for e in std::fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))? {
        let e = e.map_err(|e| e.to_string())?;
        let (p, q) = (e.path(), to.join(e.file_name()));
        if p.is_dir() {
            copy_tree(&p, &q)?;
        } else {
            std::fs::copy(&p, &q).map_err(|e| format!("{}: {e}", p.display()))?;
        }
    }
    Ok(())
}

/// The copy's `Cargo.toml` (rewrite 1): the package name alone, after checking the crate has no
/// path dependency the generator would have to follow.
fn manifest(core: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(core.join("Cargo.toml")).map_err(|e| format!("attest/core/Cargo.toml: {e}"))?;
    if !text.lines().any(|l| l.trim() == "name = \"eth_attest_core\"") {
        return Err("attest/core/Cargo.toml no longer names the package eth_attest_core".into());
    }
    if text.lines().any(|l| l.contains("path") && l.contains('=') && !l.trim_start().starts_with('#')) {
        return Err("attest/core/Cargo.toml has a path dependency now: name it in the copy's manifest (as lez-bridge/bridge/idl does) so its types are read".into());
    }
    Ok("[package]\nname = \"eth_attest_core\"\nversion = \"0.0.0\"\n\n[dependencies]\n".into())
}

/// The crate copy the generator reads: `attest/core` with the rewrites and the `idl_events`
/// module appended. Returns its directory.
fn prepared_copy(core: &Path, events: &[String], scratch: &Path) -> Result<PathBuf, String> {
    let dir = scratch.join("eth_attest_core");
    let _ = std::fs::remove_dir_all(&dir);
    copy_tree(&core.join("src"), &dir.join("src"))?;
    std::fs::write(dir.join("Cargo.toml"), manifest(core)?).map_err(|e| e.to_string())?;
    let lib = dir.join("src/lib.rs");
    let text = std::fs::read_to_string(&lib).map_err(|e| e.to_string())?;
    if text.matches(TUPLE_FIELD).count() != 1 {
        return Err(format!("expected `{TUPLE_FIELD}` exactly once in attest/core/src/lib.rs: the program changed, review the IDL rewrite"));
    }
    for e in events {
        if !text.contains(&format!("pub struct {e} {{")) {
            return Err(format!("event `{e}` is not a struct of eth_attest_core: the IDL assumes the name is the payload's type"));
        }
    }
    let mut text = text.replace(TUPLE_FIELD, TUPLE_REWRITE);
    text.push_str(IDL_ONLY);
    text.push_str("\n/// IDL only: the events the program emits (`attest/program/src`).\npub mod idl_events {\n    pub trait Event {\n        const NAME: &'static str;\n    }\n");
    for e in events {
        text.push_str(&format!("    impl Event for super::{e} {{\n        const NAME: &'static str = \"{e}\";\n    }}\n"));
    }
    text.push_str("}\n");
    std::fs::write(&lib, text).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// One generator run over the copy: the message enum `Message`, the given state types and events
/// module. A warning (an unreadable type or dependency) is an error.
fn run(dir: &Path, namespace: &str, states: &[&str], events: Option<&str>) -> Result<Value, String> {
    let opts = GenOptions {
        crate_dir: dir.to_path_buf(),
        message: Some("Message".into()),
        states: states.iter().map(|s| (*s).to_owned()).collect(),
        events: events.map(str::to_owned),
        namespace: Some(namespace.to_owned()),
    };
    let mut warnings = Vec::new();
    let idl = generate_idl(&opts, |w| warnings.push(w)).map_err(|e| e.to_string())?;
    if !warnings.is_empty() {
        return Err(format!("the generator warned: {}", warnings.join("; ")));
    }
    serde_json::to_value(&idl).map_err(|e| e.to_string())
}

/// `///` comments, one line each, trimmed, as SPEL's generator joins field docs.
fn docs(attrs: &[syn::Attribute]) -> Option<String> {
    let lines: Vec<String> = attrs
        .iter()
        .filter(|a| a.path().is_ident("doc"))
        .filter_map(|a| match &a.meta {
            syn::Meta::NameValue(nv) => match &nv.value {
                syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) => Some(s.value()),
                _ => None,
            },
            _ => None,
        })
        .map(|line| line.strip_prefix(' ').unwrap_or(&line).trim_end().to_owned())
        .collect();
    let text = lines.join("\n").trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// `"<Enum>::<Variant>": "<docs>"` for every documented variant of the program's message enums:
/// format 2 keeps docs on messages and fields only (SPEL's `IdlEnumVariant` has no `docs`), and
/// these say which PDA each effect goes to and who may send each instruction.
///
/// # Errors
/// An enum is missing from `attest/core/src/lib.rs`.
fn variant_docs(src: &str) -> Result<serde_json::Map<String, Value>, String> {
    let file = syn::parse_file(src).map_err(|e| format!("attest/core/src/lib.rs: {e}"))?;
    let mut out = serde_json::Map::new();
    for name in DOCUMENTED_ENUMS {
        let e = file
            .items
            .iter()
            .find_map(|i| match i {
                syn::Item::Enum(e) if e.ident == name => Some(e),
                _ => None,
            })
            .ok_or_else(|| format!("no enum {name} in attest/core/src/lib.rs"))?;
        for v in &e.variants {
            if let Some(d) = docs(&v.attrs) {
                out.insert(format!("{name}::{}", v.ident), d.into());
            }
        }
    }
    Ok(out)
}

/// The IDL as pretty JSON (with a final newline), from `attest_dir` (holding `core/` and
/// `program/`). `scratch` is a directory it may create and fill.
///
/// # Errors
/// The program's source changed in a way a rewrite here no longer matches, or the generator
/// refused it.
pub fn generate(attest_dir: &Path, scratch: &Path) -> Result<String, String> {
    let attest = attest_dir.canonicalize().map_err(|e| format!("{}: {e}", attest_dir.display()))?;
    let (namespace, events) = program_events(&attest.join("program/src"))?;
    let dir = prepared_copy(&attest.join("core"), &events, scratch)?;
    let mut idl = run(&dir, &namespace, &STATE_TYPES, Some("idl_events"))?;
    // The statements, through the holder of a second run, merged by name (one definition per name).
    let statements = run(&dir, &namespace, &[STATEMENT_HOLDER], None)?;
    let mut types: BTreeMap<String, Value> = BTreeMap::new();
    for td in [&idl, &statements].iter().flat_map(|v| v["types"].as_array().cloned().unwrap_or_default()) {
        let name = td["name"].as_str().unwrap_or_default().to_owned();
        if name == STATEMENT_HOLDER {
            continue;
        }
        if types.get(&name).is_some_and(|old| *old != td) {
            return Err(format!("type {name} generated two ways"));
        }
        types.insert(name, td);
    }
    for need in STATEMENTS.iter().chain(&STATE_TYPES).chain(&["AbsentKey"]) {
        if !types.contains_key(*need) {
            return Err(format!("{need} is missing from the generated types"));
        }
    }
    idl["types"] = Value::Array(types.into_values().collect());
    let src = std::fs::read_to_string(attest.join("core/src/lib.rs")).map_err(|e| e.to_string())?;
    let variant_docs = variant_docs(&src)?;
    idl["x-rfp021"] = json!({
        "about": "Not part of SPEL's format 2 (SPEL readers ignore it): what the format cannot say about this program. Which account holds which state type under which PDA seed, the statements a consumer builds and asserts with Query::AssertAnchor, which actor takes which message, the variant doc comments format 2 drops, and the rewrites through which the generator read the program's source (lez-bridge/attest/idl/README.md).",
        "messages": {
            "Instruction": "Sent by a transaction to the signer's own actor of this program; the signer's account must sign (any account may submit).",
            "Effect": "Only from this program's own actors, each to one of an instance's PDAs (config, store, anchor or job; variant_docs says which).",
            "Query": "From any actor of any program (a consumer), to an instance's PDA; it changes nothing and panics unless the assertion holds."
        },
        "pda": "SHA256(\"/LEE/v0.2/AccountId/PDA/\" ‖ 8 zero bytes ‖ program ‖ seed) (lee_core v0.4.1 AccountId::for_public_pda)",
        "instance_id": "SHA256(\"RFP021/instance/v1\" ‖ program ‖ borsh(InstanceConfig))",
        "actors": ACTORS.iter().map(|(k, s, t)| json!({"account": k, "seed": s, "state": {"defined": t}})).collect::<Vec<_>>(),
        "statements": STATEMENTS.iter().map(|t| json!({"defined": t})).collect::<Vec<_>>(),
        "events": events.iter().map(|e| json!({"name": e, "emitted_by": "store", "on": ["Effect::Advance"]})).collect::<Vec<_>>(),
        "selector": format!("SHA256(\"{namespace}::\" ‖ name)[..8]"),
        "generated_by": format!("lez-bridge/attest/idl (eth-attest-idl) with spel-framework-core {SPEL_TAG} ({SPEL_COMMIT})"),
        "rewrites": [
            "manifest: the copy names the package alone (attest/core inherits from the lez-bridge workspace and has no path dependency)",
            "KeyWitnesses.absent: Vec<(u16, G1Uncompressed)> in the program, described as Vec<AbsentKey> (same Borsh bytes)",
            "events: the names from the program's event(\"<Name>\", …) calls, each the payload struct of that name; the namespace from fn event's literal",
            "state_types: the four untagged account states (config, store, anchor, job), in actor order",
            "statements: read by a second run (holder IdlStatements, not in the IDL) and merged into types"
        ],
        "variant_docs": variant_docs,
    });
    let mut text = serde_json::to_string_pretty(&idl).map_err(|e| e.to_string())?;
    text.push('\n');
    Ok(text)
}
