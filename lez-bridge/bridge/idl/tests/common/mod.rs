// SPDX-License-Identifier: MIT OR Apache-2.0
//! Shared by the IDL tests: the committed IDL, a Borsh decoder and encoder driven by the IDL
//! alone (written from SPEL's format reference, `docs/reference/idl.md`, not from SPEL's decoder,
//! which every check also runs), and the field-by-field checks.

#![allow(dead_code)]

use std::sync::OnceLock;

use serde_json::{json, Map, Value};
use spel_framework_core::idl::{IdlType, SpelIdl};

/// `lez-bridge/bridge/artifacts/lez_bridge-idl.json`, read at run time so the tests build before
/// it exists.
pub const ARTIFACT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../artifacts/lez_bridge-idl.json");

pub fn artifact() -> &'static str {
    static TEXT: OnceLock<String> = OnceLock::new();
    TEXT.get_or_init(|| std::fs::read_to_string(ARTIFACT).unwrap_or_else(|e| panic!("{ARTIFACT}: {e} (run `bash .job/tests.sh gen`)")))
}

pub fn idl() -> &'static Value {
    static IDL: OnceLock<Value> = OnceLock::new();
    IDL.get_or_init(|| serde_json::from_str(artifact()).expect("the artifact is JSON"))
}

/// The artifact as SPEL reads it.
pub fn spel() -> &'static SpelIdl {
    static IDL: OnceLock<SpelIdl> = OnceLock::new();
    IDL.get_or_init(|| SpelIdl::from_json(artifact()).unwrap_or_else(|e| panic!("SPEL refuses the artifact: {e}")))
}

pub fn def(name: &str) -> &'static Value {
    idl()["types"].as_array().expect("types").iter().find(|t| t["name"] == name).unwrap_or_else(|| panic!("type {name} is not in the IDL"))
}

pub fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn take<'a>(b: &'a [u8], at: &mut usize, n: usize) -> &'a [u8] {
    assert!(*at + n <= b.len(), "short input: {n} bytes wanted at byte {at} of {}", b.len());
    let s = &b[*at..*at + n];
    *at += n;
    s
}

fn len(b: &[u8], at: &mut usize) -> usize {
    u32::from_le_bytes(take(b, at, 4).try_into().unwrap()) as usize
}

/// Decodes a value of `ty` (an IDL field type) from `b` at `at`, into JSON: a primitive as
/// `{"<type>": "<hex of its bytes>"}`, a struct as an object, an enum as
/// `{"variant", "tag", "fields"}`.
pub fn decode(ty: &Value, b: &[u8], at: &mut usize) -> Value {
    if let Some(p) = ty.as_str() {
        let n = match p {
            "u8" | "i8" | "bool" => 1,
            "u16" | "i16" => 2,
            "u32" | "i32" => 4,
            "u64" | "i64" => 8,
            "u128" | "i128" => 16,
            "account_id" | "program_id" => 32,
            "string" => {
                let n = len(b, at);
                return Value::from(String::from_utf8(take(b, at, n).to_vec()).expect("UTF-8"));
            }
            other => panic!("unknown primitive {other}"),
        };
        let bytes = take(b, at, n);
        if p == "bool" {
            assert!(bytes[0] <= 1, "a bool is 0 or 1, not {}", bytes[0]);
        }
        return json!({ p: hex(bytes) });
    }
    if let Some(t) = ty.get("vec") {
        let n = len(b, at);
        return Value::Array((0..n).map(|_| decode(t, b, at)).collect());
    }
    if let Some(t) = ty.get("option") {
        return match take(b, at, 1)[0] {
            0 => Value::Null,
            1 => json!({ "some": decode(t, b, at) }),
            x => panic!("bad option tag {x}"),
        };
    }
    if let Some(a) = ty.get("array") {
        let n = a[1].as_u64().expect("array length") as usize;
        return Value::Array((0..n).map(|_| decode(&a[0], b, at)).collect());
    }
    let name = ty["defined"].as_str().unwrap_or_else(|| panic!("unknown type {ty}"));
    let d = def(name);
    match d["kind"].as_str().expect("kind") {
        "struct" => Value::Object(fields(&d["fields"], b, at)),
        "enum" => {
            let tag = take(b, at, 1)[0] as usize;
            let vs = list(&d["variants"]);
            assert!(tag < vs.len(), "{name}: tag {tag}, but the IDL has {} variants", vs.len());
            json!({ "variant": vs[tag]["name"], "tag": tag, "fields": fields(&vs[tag]["fields"], b, at) })
        }
        k => panic!("kind {k}"),
    }
}

pub fn fields(fs: &Value, b: &[u8], at: &mut usize) -> Map<String, Value> {
    list(fs).iter().map(|f| (f["name"].as_str().expect("field name").to_owned(), decode(&f["type"], b, at))).collect()
}

/// Encodes what [`decode`] made back to bytes, from the IDL alone.
pub fn encode(ty: &Value, v: &Value, out: &mut Vec<u8>) {
    if let Some(p) = ty.as_str() {
        if p == "string" {
            let s = v.as_str().expect("string");
            out.extend((s.len() as u32).to_le_bytes());
            out.extend(s.as_bytes());
        } else {
            out.extend(unhex(v[p].as_str().expect("hex")));
        }
        return;
    }
    if let Some(t) = ty.get("vec") {
        out.extend((list(v).len() as u32).to_le_bytes());
        list(v).iter().for_each(|x| encode(t, x, out));
        return;
    }
    if let Some(t) = ty.get("option") {
        match v.get("some") {
            None => out.push(0),
            Some(x) => {
                out.push(1);
                encode(t, x, out);
            }
        }
        return;
    }
    if let Some(a) = ty.get("array") {
        list(v).iter().for_each(|x| encode(&a[0], x, out));
        return;
    }
    let d = def(ty["defined"].as_str().expect("defined"));
    if d["kind"] == "enum" {
        let tag = v["tag"].as_u64().expect("tag");
        out.push(tag as u8);
        encode_fields(&d["variants"][tag as usize]["fields"], &v["fields"], out);
    } else {
        encode_fields(&d["fields"], v, out);
    }
}

pub fn encode_fields(fs: &Value, vals: &Value, out: &mut Vec<u8>) {
    for f in list(fs) {
        encode(&f["type"], &vals[f["name"].as_str().expect("field name")], out);
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex")).collect()
}

/// Decodes `bytes` as `ty` through the IDL to the last byte, encodes the result back to the same
/// bytes, and has SPEL's own decoder read them as well.
pub fn round_trip(ty: &Value, bytes: &[u8]) -> Value {
    let mut at = 0;
    let v = decode(ty, bytes, &mut at);
    assert_eq!(at, bytes.len(), "{ty}: {} bytes left after decoding through the IDL", bytes.len() - at);
    let mut again = Vec::new();
    encode(ty, &v, &mut again);
    assert_eq!(again, bytes, "{ty}: the IDL re-encodes other bytes");
    let t: IdlType = serde_json::from_value(ty.clone()).expect("an IDL type");
    spel_framework_core::decode::decode_value(bytes, &t, spel()).unwrap_or_else(|e| panic!("SPEL's decoder refuses {ty}: {e}"));
    v
}

/// A whole message the program decodes as `Message`: the first byte names the IDL message, then
/// its fields, to the last byte; SPEL's `decode_message` agrees. Returns the message's name and
/// its decoded fields.
pub fn message(bytes: &[u8]) -> (String, Value) {
    let tag = bytes[0];
    let msg = list(&idl()["messages"]).iter().find(|m| m["tag"] == tag).unwrap_or_else(|| panic!("no IDL message has tag {tag}"));
    let mut at = 1;
    let v = Value::Object(fields(&msg["fields"], bytes, &mut at));
    assert_eq!(at, bytes.len(), "{}: {} bytes left after its fields", msg["name"], bytes.len() - at);
    let mut again = vec![tag];
    encode_fields(&msg["fields"], &v, &mut again);
    assert_eq!(again, bytes, "{}: the IDL re-encodes other bytes", msg["name"]);
    let (name, _) = spel_framework_core::decode::decode_message(bytes, spel()).unwrap_or_else(|e| panic!("SPEL's decoder refuses the message: {e}"));
    assert_eq!(msg["name"], name.as_str());
    (name, v)
}

/// Each field of a struct or variant, by name, with the bytes the program encodes it as.
pub type Want = Vec<(&'static str, Vec<u8>)>;

/// `want![a, b]`: the fields named `a` and `b` (bindings of those names), each Borsh-encoded by
/// the program's own types.
#[macro_export]
macro_rules! want {
    ($($x:ident),* $(,)?) => { vec![$((stringify!($x), borsh::to_vec($x).unwrap())),*] };
}

/// A one-field tuple variant's field (`"0"`).
pub fn pos(x: &impl borsh::BorshSerialize) -> Want {
    vec![("0", borsh::to_vec(x).unwrap())]
}

/// The bytes of each field of `fs`, read through the IDL from `b` at `at`.
fn spans(fs: &Value, b: &[u8], at: &mut usize) -> Vec<(String, Vec<u8>)> {
    list(fs)
        .iter()
        .map(|f| {
            let start = *at;
            decode(&f["type"], b, at);
            (f["name"].as_str().expect("field name").to_owned(), b[start..*at].to_vec())
        })
        .collect()
}

fn same(what: &str, got: &[(String, Vec<u8>)], want: &Want) {
    let names: Vec<&str> = got.iter().map(|g| g.0.as_str()).collect();
    let wanted: Vec<&str> = want.iter().map(|w| w.0).collect();
    assert_eq!(names, wanted, "{what}: the IDL's fields (in order) are the program's");
    for ((name, g), (_, w)) in got.iter().zip(want) {
        assert_eq!(hex(g), hex(w), "{what}.{name}: the IDL reads other bytes than the program's value of this field");
    }
}

/// `bytes`, the program's encoding of a value of the enum `name`, decode through the IDL as
/// variant `variant` with exactly the fields `want`, each field's bytes the program's encoding of
/// that field; then the whole value round-trips.
pub fn check_variant(name: &str, bytes: &[u8], variant: &str, want: &Want) {
    let d = def(name);
    assert_eq!(d["kind"], "enum", "{name}");
    let tag = bytes[0] as usize;
    let vs = list(&d["variants"]);
    assert!(tag < vs.len(), "{name}::{variant} has tag {tag}; the IDL's {name} has {} variants", vs.len());
    assert_eq!(vs[tag]["name"], variant, "{name}: Borsh tag {tag} is {variant} in the program");
    let mut at = 1;
    let got = spans(&vs[tag]["fields"], bytes, &mut at);
    assert_eq!(at, bytes.len(), "{name}::{variant}: {} bytes left after its fields", bytes.len() - at);
    same(&format!("{name}::{variant}"), &got, want);
    round_trip(&json!({ "defined": name }), bytes);
}

/// As [`check_variant`], for the struct `name`.
pub fn check_struct(name: &str, bytes: &[u8], want: &Want) {
    let d = def(name);
    assert_eq!(d["kind"], "struct", "{name}");
    let mut at = 0;
    let got = spans(&d["fields"], bytes, &mut at);
    assert_eq!(at, bytes.len(), "{name}: {} bytes left after its fields", bytes.len() - at);
    same(name, &got, want);
    round_trip(&json!({ "defined": name }), bytes);
}
