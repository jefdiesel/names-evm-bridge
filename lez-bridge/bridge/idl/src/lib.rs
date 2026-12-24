// SPDX-License-Identifier: MIT OR Apache-2.0
//! The LEZ bridge program's IDL (RFP-022 Usability #4), in SPEL's format 2 for actor programs,
//! generated from `lez-bridge/bridge` (`bridge_core`) by SPEL's own generator
//! (`spel_framework_core::idl_gen::generate_idl`, the code behind `spel generate-idl`), SPEL
//! v0.8.1.
//!
//! The program was not written with SPEL. The generator reads a temporary copy of the crate; the
//! program's own source is never changed (the guest `methods/bridge_guest` is
//! `actor_entrypoint!(raw bridge_core::handle)`, so any byte changed in `bridge_core` changes a
//! deployed image). What the generator cannot read as it stands is handled in the copy, each
//! rewrite guarded so that a change to the program breaks generation instead of passing silently:
//!
//! 1. **Dependencies.** The generator follows only `path = …` dependencies, and `bridge_core`'s
//!    are `workspace = true`. The copy's `Cargo.toml` names the workspace's path dependencies
//!    (`bridge_token_core`, `eth_attest_core`) by their real directories, so the types the
//!    messages take from them (`AnchorWitness`, `StorageProof`, `BurnNotice`, …) are read from
//!    their own source.
//! 2. **`Balance`.** `lee_core` is a git dependency, which the generator does not read. Its
//!    `Balance` is `u128` (`lee_core::account`); the copy defines that alias.
//! 3. **The wind-down flag.** `Config::mint_wound_down` is a `WoundDown`, whose hand-written Borsh
//!    is no byte while false and the byte 1 once true, as the config's last field, so configs
//!    written before it existed still decode. The format has no optional tail. The copy's
//!    `Config` leaves the field out (what every config that has not wound down is, and what
//!    `Effect::Init` carries), and an IDL-only `WoundDownConfig { config: Config,
//!    mint_wound_down: bool }` is the config once wound down: the same bytes.
//! 4. **The PDA marker.** A recorded root or spent nullifier PDA holds the one byte
//!    `MARK = [1]`, which has no Rust type; the IDL-only `Mark(u8)` describes it.
//! 5. **No events module.** The program emits with `event("<Name>", &value)`; the names are read
//!    from those calls (each a struct of the crate) and given to the generator as an
//!    `idl_events` module. The namespace is the literal the program hashes in `fn selector`
//!    (`rfp022_bridge`), not the crate-derived default (`bridge`).
//! 6. **The burn notice.** A message from another program (the token program) is decoded as a
//!    raw `BurnNotice`, with no `Message` tag, which format 2's `messages` cannot express. A
//!    second generator run reads `BurnNotice` from `bridge_token_core` and its definition is
//!    merged into `types`; `x-rfp022.inbound` says when the program takes it.
//!
//! The message enum is `Message` itself: `Instruction` (tag 0, from a transaction) and `Effect`
//! (tag 1, between the program's own actors), the true first byte of every other message the
//! program takes. `state_types` lists the three untagged states (`Config`, `WoundDownConfig`,
//! `Mark`); `x-rfp022.actors` says which PDA holds which, with its seed. Format 2 keeps doc
//! comments on messages and fields only, so `x-rfp022.variant_docs` carries those of every
//! `Instruction`, `AdminOp` and `Effect` variant (which actor each effect goes to, the retired
//! instructions), and `x-rfp022.retired` lists the two instructions the program refuses.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use spel_framework_core::idl_gen::{generate_idl, GenOptions};

/// The SPEL release whose generator this crate runs (`Cargo.toml` pins the tag, `Cargo.lock` its
/// commit, which the tests check).
pub const SPEL_TAG: &str = "v0.8.1";
pub const SPEL_COMMIT: &str = "2258072f167dbde78ce0d5566bcc5b06ed8b4675";

/// The IDL's state types, in actor order (config, then its wound-down form, then the marker).
pub const STATE_TYPES: [&str; 3] = ["Config", "WoundDownConfig", "Mark"];

/// `bridge_core`'s import of `lee_core::account::Balance`: the alias the copy adds stands for it.
const BALANCE_IMPORT: &str = "account::{AccountId, Actor, ActorState, Balance},";
/// The wind-down flag the copy's `Config` leaves out, its type and the encoding that makes it so.
const WOUND_DOWN_FIELD: &str = "    pub mint_wound_down: WoundDown,";
const WOUND_DOWN_TYPE: &str = "pub struct WoundDown(pub bool);";
const WOUND_DOWN_ENCODING: &str = "if self.0 { writer.write_all(&[1]) } else { Ok(()) }";
/// What a root or nullifier PDA holds once set.
const MARK: &str = "const MARK: [u8; 1] = [1];";
/// The second run's holder for `BurnNotice` (never in the IDL).
const INBOUND_HOLDER: &str = "TokenProgramInbound";

/// Each event, the actor that emits it and the deliveries it is emitted on (checked against the
/// program's own runs in `tests/program.rs`; a new event fails generation until it is here).
const EVENTS_ON: [(&str, &[&str]); 4] = [
    ("RootRecorded", &["Effect::AttestRoot"]),
    ("MintWoundDown", &["Effect::WindDownAttested", "Effect::AttestWindDown"]),
    ("Claimed", &["Effect::Claim", "Effect::ClaimAttested"]),
    ("Exited", &["BurnNotice"]),
];

const IDL_ONLY: &str = r#"
/// IDL only (lez-bridge/bridge/idl): read by the generator in place of what it cannot read.
pub mod idl_only {
    /// `lee_core::account::Balance` (lee_core is a git dependency, which the generator does not read).
    pub type Balance = u128;

    /// The config's state once the failsafe wind-down is proven.
    pub struct WoundDownConfig {
        /// The config's fields before its wind-down flag: a `Config`.
        pub config: Config,
        /// Always true (the byte 1). The program's `Config::mint_wound_down`, its last field, encodes as no byte while false and as 1 once the wind-down is proven (`WoundDown`), so a config that has not wound down is a plain `Config` and one that has is this.
        pub mint_wound_down: bool,
    }

    /// A root or nullifier PDA's state.
    pub struct Mark(
        /// Always 1 (the program's `MARK`): the root is recorded (root PDA) or the claim nullifier is spent (nullifier PDA). Until then the account holds no state.
        pub u8,
    );

    /// Not in the IDL: names `BurnNotice` for the generator's second run.
    pub struct TokenProgramInbound {
        pub notice: BurnNotice,
    }
}
"#;

/// The event namespace the program hashes: the `b"<namespace>::"` literal in its `fn selector`
/// (`sha256(&[b"rfp022_bridge::", name])[..8]`), which `fn event` uses for every event.
///
/// # Errors
/// The source no longer has that shape: review the IDL before regenerating it.
pub fn namespace(src: &str) -> Result<String, String> {
    let body = item(src, "fn selector(")?;
    let a = body.find("b\"").ok_or("fn selector has no byte-string namespace literal")? + 2;
    let b = body[a..].find("::\"").ok_or("fn selector's namespace literal does not end in `::`")?;
    if !item(src, "fn event<")?.contains("selector: selector(name)") {
        return Err("fn event no longer takes its selector from fn selector".into());
    }
    Ok(body[a..a + b].to_owned())
}

/// The names of the events the program emits, in source order: the literal first argument of
/// every `event(…)` call (not `fn event<…>`, not the `.event(…)` method). Each must be a struct
/// of the crate, which is the event's payload.
///
/// # Errors
/// An `event(…)` call whose name is not a string literal, or a name that is no struct here.
pub fn program_events(src: &str) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let mut at = 0;
    while let Some(i) = src[at..].find("event(") {
        let start = at + i;
        at = start + "event(".len();
        if src[..start].chars().next_back().is_some_and(|c| c == '.' || c == '_' || c.is_alphanumeric()) {
            continue;
        }
        let rest = src[at..].trim_start();
        let Some(r) = rest.strip_prefix('"') else {
            return Err(format!("an event(…) call at byte {start} of bridge/src/lib.rs does not name its event with a string literal"));
        };
        let name = r[..r.find('"').ok_or("unterminated event name")?].to_owned();
        if !src.contains(&format!("pub struct {name} {{")) {
            return Err(format!("event `{name}` is not a struct of bridge_core: the IDL assumes the name is the payload's type"));
        }
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        return Err("no event(\"<Name>\", …) call in bridge/src/lib.rs".into());
    }
    Ok(names)
}

/// The text of the item starting at `head`, to its closing brace at the start of a line.
fn item<'a>(src: &'a str, head: &str) -> Result<&'a str, String> {
    if src.matches(head).count() != 1 {
        return Err(format!("expected `{head}` exactly once in bridge/src/lib.rs"));
    }
    let rest = &src[src.find(head).unwrap_or_default()..];
    let end = rest.find("\n}").ok_or_else(|| format!("`{head}` has no closing brace"))?;
    Ok(&rest[..end])
}

/// The byte-string literal of the one line starting with `decl` (`const X: … = b"…";`).
fn byte_literal(src: &str, decl: &str) -> Result<String, String> {
    let lines: Vec<&str> = src.lines().filter(|l| l.starts_with(decl)).collect();
    let [line] = lines.as_slice() else {
        return Err(format!("expected one line starting with `{decl}` in bridge/src/lib.rs"));
    };
    let a = line.find("b\"").ok_or_else(|| format!("`{decl}` is not a byte string"))? + 2;
    let b = line[a..].find('"').ok_or_else(|| format!("`{decl}` is unterminated"))?;
    Ok(line[a..a + b].to_owned())
}

fn exactly_once(text: &str, what: &str, why: &str) -> Result<(), String> {
    if text.matches(what).count() == 1 {
        Ok(())
    } else {
        Err(format!("expected `{what}` exactly once in bridge/src/lib.rs: {why}"))
    }
}

/// `text` with `Config::mint_wound_down` (and its doc comment) removed, after checking it is the
/// last field of `Config` and still encodes as described in rewrite 3.
fn drop_wound_down(text: &str) -> Result<String, String> {
    let why = "the program's wind-down flag changed, review WoundDownConfig";
    exactly_once(text, WOUND_DOWN_TYPE, why)?;
    exactly_once(text, WOUND_DOWN_ENCODING, why)?;
    exactly_once(text, WOUND_DOWN_FIELD, why)?;
    let lines: Vec<&str> = text.lines().collect();
    let at = lines.iter().position(|l| *l == WOUND_DOWN_FIELD).ok_or(why)?;
    if lines.get(at + 1) != Some(&"}") {
        return Err(format!("`mint_wound_down` is no longer the last field of its struct: {why}"));
    }
    let mut from = at;
    while from > 0 && lines[from - 1].trim_start().starts_with("///") {
        from -= 1;
    }
    if lines[..from].iter().rev().find(|l| l.starts_with("pub struct ")) != Some(&"pub struct Config {") {
        return Err(format!("`mint_wound_down` is no longer a field of Config: {why}"));
    }
    let mut out: Vec<&str> = lines[..from].to_vec();
    out.extend_from_slice(&lines[at + 1..]);
    Ok(out.join("\n") + "\n")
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

fn read_toml(path: &Path) -> Result<toml::Table, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    text.parse::<toml::Table>().map_err(|e| format!("{}: {e}", path.display()))
}

/// The copy's `Cargo.toml`: `bridge_core`'s path dependencies (its own or the workspace's), each
/// by its real directory. Also returns those dependencies' names and workspace-relative dirs.
fn manifest(bridge: &Path) -> Result<(String, Vec<(String, String)>), String> {
    let own = read_toml(&bridge.join("Cargo.toml"))?;
    let workspace = bridge.parent().ok_or("lez-bridge/bridge has no parent directory")?;
    let ws = read_toml(&workspace.join("Cargo.toml"))?;
    let ws_deps = ws.get("workspace").and_then(|w| w.get("dependencies")).and_then(toml::Value::as_table).ok_or("lez-bridge/Cargo.toml has no [workspace.dependencies]")?;
    let name = own.get("package").and_then(|p| p.get("name")).and_then(toml::Value::as_str).ok_or("bridge/Cargo.toml has no package name")?;
    let deps = own.get("dependencies").and_then(toml::Value::as_table).ok_or("bridge/Cargo.toml has no [dependencies]")?;
    let mut table = toml::Table::new();
    let mut read = Vec::new();
    for (dep, spec) in deps {
        let (base, spec) = if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
            (workspace, ws_deps.get(dep).ok_or_else(|| format!("{dep} is not in [workspace.dependencies]"))?)
        } else {
            (bridge, spec)
        };
        let Some(rel) = spec.get("path").and_then(toml::Value::as_str) else { continue };
        let dir = base.join(rel).canonicalize().map_err(|e| format!("{dep} ({rel}): {e}"))?;
        let shown = dir.strip_prefix(workspace).map_or_else(|_| rel.to_owned(), |p| p.display().to_string());
        let mut path = toml::Table::new();
        path.insert("path".into(), toml::Value::String(dir.to_str().ok_or("a non-UTF-8 path")?.to_owned()));
        table.insert(dep.clone(), path.into());
        read.push((dep.clone(), shown));
    }
    let mut package = toml::Table::new();
    package.insert("name".into(), name.into());
    package.insert("version".into(), "0.0.0".into());
    let mut doc = toml::Table::new();
    doc.insert("package".into(), package.into());
    doc.insert("dependencies".into(), table.into());
    Ok((toml::to_string(&doc).map_err(|e| e.to_string())?, read))
}

/// The crate copy the generator reads: `bridge/src` with the rewrites and the `idl_only` and
/// `idl_events` modules, under a manifest naming the real path dependencies. Returns its
/// directory and the dependencies it names.
fn prepared_copy(bridge: &Path, events: &[String], scratch: &Path) -> Result<(PathBuf, Vec<(String, String)>), String> {
    let dir = scratch.join("bridge_core");
    let _ = std::fs::remove_dir_all(&dir);
    copy_tree(&bridge.join("src"), &dir.join("src"))?;
    let (manifest, deps) = manifest(bridge)?;
    std::fs::write(dir.join("Cargo.toml"), manifest).map_err(|e| e.to_string())?;
    let lib = dir.join("src/lib.rs");
    let text = std::fs::read_to_string(&lib).map_err(|e| e.to_string())?;
    exactly_once(&text, BALANCE_IMPORT, "the lee_core import changed, review the Balance alias")?;
    exactly_once(&text, MARK, "the PDA marker changed, review Mark")?;
    let mut text = drop_wound_down(&text)?;
    text.push_str(IDL_ONLY);
    text.push_str("\n/// IDL only: the events the program emits (its `event(\"<Name>\", …)` calls).\npub mod idl_events {\n    pub trait Event {\n        const NAME: &'static str;\n    }\n");
    for e in events {
        text.push_str(&format!("    impl Event for super::{e} {{\n        const NAME: &'static str = \"{e}\";\n    }}\n"));
    }
    text.push_str("}\n");
    std::fs::write(&lib, text).map_err(|e| e.to_string())?;
    Ok((dir, deps))
}

/// One generator run over the copy: the message enum `Message`, the given state types and events
/// module. A warning (an unreadable dependency) is an error.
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

/// The enums whose variant docs `x-rfp022.variant_docs` carries.
pub const DOCUMENTED_ENUMS: [&str; 3] = ["Instruction", "AdminOp", "Effect"];

/// `"<Enum>::<Variant>": "<docs>"` for every documented variant of the program's message enums:
/// format 2 keeps docs on messages and fields only (SPEL's `IdlEnumVariant` has no `docs`), and
/// these say which actor a message goes to and which instructions are retired.
fn variant_docs(src: &str) -> Result<serde_json::Map<String, Value>, String> {
    let file = syn::parse_file(src).map_err(|e| format!("bridge/src/lib.rs: {e}"))?;
    let mut out = serde_json::Map::new();
    for name in DOCUMENTED_ENUMS {
        let e = file
            .items
            .iter()
            .find_map(|i| match i {
                syn::Item::Enum(e) if e.ident == name => Some(e),
                _ => None,
            })
            .ok_or_else(|| format!("no enum {name} in bridge/src/lib.rs"))?;
        for v in &e.variants {
            if let Some(d) = docs(&v.attrs) {
                out.insert(format!("{name}::{}", v.ident), d.into());
            }
        }
    }
    Ok(out)
}

/// The account kinds of a deployment, from the program's seed constants.
fn actors(src: &str) -> Result<Value, String> {
    let config = byte_literal(src, "const CONFIG_SEED: [u8; 32] = *b\"")?;
    if config.len() != 32 {
        return Err("CONFIG_SEED is not 32 bytes".into());
    }
    let root = byte_literal(src, "const ROOT_SEED_DOMAIN: &[u8] = b\"")?;
    let nullifier = byte_literal(src, "const NULLIFIER_SEED_DOMAIN: &[u8] = b\"")?;
    let nfc = byte_literal(src, "pub const NFC_DOMAIN: &[u8] = b\"")?;
    Ok(json!([
        {
            "account": "config",
            "seed": format!("the 32 bytes \"{config}\", unhashed"),
            "seed_bytes": config,
            "state": [{"defined": "Config"}, {"defined": "WoundDownConfig"}],
            "notes": "One per deployment, created by Initialize or InitializeAttested. Config until the failsafe wind-down is proven, then WoundDownConfig (the same bytes and one more, 1). Its native balance (not state) is the float that pays a one-time recipient's sponsor amount; anyone may top it up with a native transfer."
        },
        {
            "account": "root",
            "seed": format!("SHA256(\"{root}\" ‖ root)"),
            "seed_domain": root,
            "state": [{"defined": "Mark"}],
            "notes": "Stand-in configs only: no state until the attestor's AttestRoot records the root (Effect::RecordRoot); a claim's Effect::AssertRoot refuses a root PDA without state."
        },
        {
            "account": "nullifier",
            "seed": format!("SHA256(\"{nullifier}\" ‖ nullifier), nullifier = SHA256(\"{nfc}\" ‖ k ‖ dest ‖ token ‖ u256(denom))"),
            "seed_domain": nullifier,
            "nullifier_domain": nfc,
            "state": [{"defined": "Mark"}],
            "notes": "No state until a claim spends it (Effect::SpendClaim), which refuses a nullifier PDA that has state."
        }
    ]))
}

/// The IDL as pretty JSON with a final newline, from `bridge_dir` (`lez-bridge/bridge`, inside
/// the lez-bridge workspace). `scratch` is a directory it may create and fill.
///
/// # Errors
/// The program's source changed in a way a rewrite here no longer matches, or the generator
/// refused it.
pub fn generate(bridge_dir: &Path, scratch: &Path) -> Result<String, String> {
    let bridge = bridge_dir.canonicalize().map_err(|e| format!("{}: {e}", bridge_dir.display()))?;
    let src = std::fs::read_to_string(bridge.join("src/lib.rs")).map_err(|e| e.to_string())?;
    let namespace = namespace(&src)?;
    let events = program_events(&src)?;
    let mut on: Vec<&str> = EVENTS_ON.iter().map(|e| e.0).collect();
    on.sort_unstable();
    let mut emitted: Vec<&str> = events.iter().map(String::as_str).collect();
    emitted.sort_unstable();
    if on != emitted {
        return Err(format!("the program emits {emitted:?}, EVENTS_ON describes {on:?}: describe every event"));
    }
    let (dir, deps) = prepared_copy(&bridge, &events, scratch)?;
    let mut idl = run(&dir, &namespace, &STATE_TYPES, Some("idl_events"))?;

    // BurnNotice, through the holder of a second run, merged by name (one definition per name).
    let mut types: BTreeMap<String, Value> = BTreeMap::new();
    let inbound = run(&dir, &namespace, &[INBOUND_HOLDER], None)?;
    for td in [&idl, &inbound].iter().flat_map(|v| v["types"].as_array().cloned().unwrap_or_default()) {
        let name = td["name"].as_str().unwrap_or_default().to_owned();
        if name == INBOUND_HOLDER {
            continue;
        }
        if types.get(&name).is_some_and(|old| *old != td) {
            return Err(format!("type {name} generated two ways"));
        }
        types.insert(name, td);
    }
    for (need, why) in [("BurnNotice", "the burn notice"), ("WoundDownConfig", "the wound-down config"), ("Mark", "the PDA marker")] {
        if !types.contains_key(need) {
            return Err(format!("{need} ({why}) is missing from the generated types"));
        }
    }
    if types.contains_key("WoundDown") {
        return Err("a type other than Config still holds a WoundDown, which no IDL type describes: review rewrite 3".into());
    }
    idl["types"] = Value::Array(types.into_values().collect());

    let event_list: Vec<Value> = events
        .iter()
        .map(|e| {
            let on = EVENTS_ON.iter().find(|x| x.0 == e).map_or(&[][..], |x| x.1);
            json!({"name": e, "emitted_by": "config", "on": on})
        })
        .collect();
    // The retired instructions: the variants documented RETIRED, which must be exactly the
    // variants of the program's one INIT_RETIRED refusal.
    let variant_docs = variant_docs(&src)?;
    let retired: Vec<String> = variant_docs.iter().filter(|(_, d)| d.as_str().is_some_and(|d| d.starts_with("RETIRED"))).map(|(k, _)| k.clone()).collect();
    let refusals: Vec<&str> = src.lines().filter(|l| l.trim_end().ends_with("=> panic!(\"{INIT_RETIRED}\"),")).collect();
    let [refusal] = refusals.as_slice() else {
        return Err("expected one `=> panic!(\"{INIT_RETIRED}\")` arm in bridge/src/lib.rs: review x-rfp022.retired".into());
    };
    let refused: Vec<String> = refusal.split('|').map(|p| p.trim().split([' ', '{', '(']).next().unwrap_or_default().to_owned()).collect();
    if refused != retired {
        return Err(format!("the program refuses {refused:?} as retired, its docs mark {retired:?}: review x-rfp022.retired"));
    }

    let mut read = vec!["bridge (bridge_core, the program)".to_owned()];
    read.extend(deps.iter().map(|(name, dir)| format!("{dir} ({name})")));
    idl["x-rfp022"] = json!({
        "about": "Not part of SPEL's format 2 (SPEL readers ignore it): what the format cannot say about this program. Which account holds which state type and under which PDA seed, the burn notice it takes untagged from the token program, which actor emits each event, the retired instructions, the variant doc comments format 2 drops, and the rewrites through which the generator read the program's source (lez-bridge/bridge/idl/README.md).",
        "messages": {
            "Instruction": "Sent by a transaction to the signer's own actor of this program; the signer's account must sign.",
            "Effect": "Only from this program's own actors, each to one of its PDAs (config, root or nullifier) with that PDA's seed (variant_docs says which)."
        },
        "retired": {
            "variants": retired,
            "notes": "Refused by the program (\"Init is retired: the program's header account sends Initialize\"); kept in the enum so older blocks decode."
        },
        "inbound": [{
            "name": "BurnNotice",
            "type": {"defined": "BurnNotice"},
            "to": "config",
            "from": "the config's token_program, when a holder burns with its BurnWithNotice { definition, amount, notify: the config actor, memo: the exit commitment }",
            "encoding": "Raw Borsh of BurnNotice, no Message tag: the program decodes a message as a BurnNotice exactly when its sender's program is not this program."
        }],
        "pda": "SHA256(\"/LEE/v0.2/AccountId/PDA/\" ‖ 8 zero bytes ‖ program ‖ seed) (lee_core v0.4.1 AccountId::for_public_pda)",
        "actors": actors(&src)?,
        "events": event_list,
        "selector": format!("SHA256(\"{namespace}::\" ‖ name)[..8]"),
        "generated_by": format!("lez-bridge/bridge/idl (lez-bridge-idl) with spel-framework-core {SPEL_TAG} ({SPEL_COMMIT})"),
        "read": read,
        "rewrites": [
            "dependencies: the copy's manifest names the workspace path dependencies by path (the program's are workspace = true, which the generator does not follow)",
            "Balance: lee_core::account::Balance, described as u128 (lee_core is a git dependency, which the generator does not read)",
            "Config::mint_wound_down: its WoundDown encodes as no byte while false and as 1 once true (the last field); Config is described without it, and a wound-down config as WoundDownConfig { config: Config, mint_wound_down: bool }, the same bytes",
            "Mark: the one-byte state 1 (the program's MARK) of a recorded root or spent nullifier PDA, which has no Rust type",
            "events: the names from the program's event(\"<Name>\", …) calls, each the payload struct of that name; the namespace from fn selector's literal",
            "BurnNotice: read from bridge_token_core by a second run (holder TokenProgramInbound, not in the IDL) and merged into types"
        ],
        "variant_docs": variant_docs,
    });
    let mut text = serde_json::to_string_pretty(&idl).map_err(|e| e.to_string())?;
    text.push('\n');
    Ok(text)
}
