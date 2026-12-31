// SPDX-License-Identifier: MIT OR Apache-2.0
//! Keeps `modules/lez_bridge/DEVELOPER.md` (RFP-022 R12) pinned to `LezBridgeModule` in `lib.rs`:
//! - every method on `LezBridgeModule` is named in the developer guide,
//! - every call named in the guide (`` `name(` ``, JSON `"method": "name"`, or QML
//!   `callModuleAsync("lez_bridge", "name", …)`) exists on `LezBridgeModule`,
//! - every ```json code block in the guide parses as valid JSON.

use std::collections::BTreeSet;

const DOC: &str = include_str!("../../DEVELOPER.md");
const LIB_RS: &str = include_str!("lib.rs");

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Extracts all method names declared inside `pub trait LezBridgeModule { … }`.
fn extract_trait_methods(src: &str) -> BTreeSet<String> {
    let start = src
        .find("pub trait LezBridgeModule")
        .expect("lib.rs must declare `pub trait LezBridgeModule`");
    let rest = &src[start..];
    let open = rest
        .find('{')
        .expect("`pub trait LezBridgeModule` must have an opening brace");
    let body = &rest[open..];

    // Walk character by character to locate the matching closing brace of the trait block,
    // ignoring line comments and string literals, and collect `fn <name>(` at brace depth 1.
    let bytes = body.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut trait_body = String::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'{' {
            depth += 1;
            if depth == 1 {
                i += 1;
                continue;
            }
        } else if b == b'}' {
            depth -= 1;
            if depth == 0 {
                break;
            }
        }
        if depth == 1 {
            trait_body.push(b as char);
        }
        i += 1;
    }
    assert_eq!(depth, 0, "unclosed `LezBridgeModule` trait block in lib.rs");

    let mut methods = BTreeSet::new();
    for line in trait_body.lines() {
        let t = line.trim();
        let Some(after_fn) = t.strip_prefix("fn ") else {
            continue;
        };
        let after_fn = after_fn.trim_start();
        let name: String = after_fn
            .bytes()
            .take_while(|&b| is_ident_char(b))
            .map(|b| b as char)
            .collect();
        if !name.is_empty() && after_fn[name.len()..].trim_start().starts_with('(') {
            methods.insert(name);
        }
    }
    methods
}

/// Extracts all backticked calls of the form `` `name(` `` outside fenced code blocks,
/// returning `(line_number, method_name)` pairs.
fn extract_backticked_calls(doc: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for (idx, line) in doc.lines().enumerate() {
        let line_no = idx + 1;
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                let start = i + 1;
                if start < bytes.len() && is_ident_start(bytes[start]) {
                    let mut end = start + 1;
                    while end < bytes.len() && is_ident_char(bytes[end]) {
                        end += 1;
                    }
                    if end < bytes.len() && bytes[end] == b'(' {
                        out.push((line_no, line[start..end].to_owned()));
                    }
                }
                // Advance past the closing backtick of this inline code span so we don't
                // confuse closing backticks with opening ones.
                i += 1;
                while i < bytes.len() && bytes[i] != b'`' {
                    i += 1;
                }
            }
            i += 1;
        }
    }
    assert!(!in_fence, "unclosed fenced code block in DEVELOPER.md");
    out
}

/// Extracts all fenced code blocks tagged with `lang` (e.g. `"json"`, `"qml"`),
/// returning `(start_line_number, body)` pairs.
fn extract_fenced_blocks(doc: &str, lang: &str) -> Vec<(usize, String)> {
    let mut blocks = Vec::new();
    let mut in_fence = false;
    let mut capture = false;
    let mut start_line = 0usize;
    let mut buf = String::new();
    for (idx, line) in doc.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_fence {
                in_fence = true;
                capture = rest.trim() == lang;
                start_line = line_no;
                buf.clear();
            } else {
                if capture {
                    blocks.push((start_line, buf.clone()));
                }
                in_fence = false;
                capture = false;
                buf.clear();
            }
            continue;
        }
        if capture {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    assert!(!in_fence, "unclosed fenced code block in DEVELOPER.md");
    blocks
}

/// Extracts literal method names from `callModuleAsync("lez_bridge", "<name>"` inside QML blocks.
fn extract_qml_calls(doc: &str) -> Vec<(usize, String)> {
    let needle = "callModuleAsync(\"lez_bridge\", \"";
    let mut out = Vec::new();
    for (start_line, body) in extract_fenced_blocks(doc, "qml") {
        for (offset, line) in body.lines().enumerate() {
            let mut rest = line;
            while let Some(pos) = rest.find(needle) {
                let after = &rest[pos + needle.len()..];
                if let Some(end) = after.find('"') {
                    let name = &after[..end];
                    if !name.is_empty() && name.bytes().all(is_ident_char) {
                        out.push((start_line + offset + 1, name.to_owned()));
                    }
                    rest = &after[end + 1..];
                } else {
                    break;
                }
            }
        }
    }
    out
}

#[test]
fn every_trait_method_is_documented_in_developer_guide() {
    let methods = extract_trait_methods(LIB_RS);
    assert!(
        methods.len() >= 36 && methods.contains("config") && methods.contains("recover"),
        "unexpected trait method extraction: {} methods",
        methods.len()
    );
    let documented: BTreeSet<String> = extract_backticked_calls(DOC)
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    let missing: Vec<&String> = methods.iter().filter(|m| !documented.contains(*m)).collect();
    assert!(
        missing.is_empty(),
        "LezBridgeModule methods missing from modules/lez_bridge/DEVELOPER.md: {missing:?}"
    );
}

#[test]
fn every_call_named_in_developer_guide_is_a_trait_method() {
    let methods = extract_trait_methods(LIB_RS);

    let bad_backticked: Vec<(usize, String)> = extract_backticked_calls(DOC)
        .into_iter()
        .filter(|(_, name)| !methods.contains(name))
        .collect();
    assert!(
        bad_backticked.is_empty(),
        "DEVELOPER.md names backticked call(s) that are not on LezBridgeModule: {bad_backticked:?}"
    );

    let bad_qml: Vec<(usize, String)> = extract_qml_calls(DOC)
        .into_iter()
        .filter(|(_, name)| !methods.contains(name))
        .collect();
    assert!(
        bad_qml.is_empty(),
        "DEVELOPER.md QML example(s) call method(s) that are not on LezBridgeModule: {bad_qml:?}"
    );

    let mut bad_json_methods = Vec::new();
    for (line_no, body) in extract_fenced_blocks(DOC, "json") {
        let v: serde_json::Value = serde_json::from_str(&body)
            .unwrap_or_else(|e| panic!("DEVELOPER.md ```json block at line {line_no} failed to parse: {e}"));
        if let Some(m) = v.get("method").and_then(serde_json::Value::as_str) {
            if !methods.contains(m) {
                bad_json_methods.push((line_no, m.to_owned()));
            }
        }
    }
    assert!(
        bad_json_methods.is_empty(),
        "DEVELOPER.md JSON request example(s) name method(s) that are not on LezBridgeModule: {bad_json_methods:?}"
    );
}

#[test]
fn every_json_block_in_developer_guide_parses_as_json() {
    let blocks = extract_fenced_blocks(DOC, "json");
    assert!(
        blocks.len() >= 10,
        "expected at least 10 ```json blocks in DEVELOPER.md, found {}",
        blocks.len()
    );
    for (line_no, body) in blocks {
        serde_json::from_str::<serde_json::Value>(&body).unwrap_or_else(|e| {
            panic!("DEVELOPER.md ```json block starting at line {line_no} is not valid JSON: {e}\n{body}")
        });
    }
}
