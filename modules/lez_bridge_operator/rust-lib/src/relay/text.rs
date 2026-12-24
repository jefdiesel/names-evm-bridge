//! Text hygiene (review M3, L7 of `relayer.py`): what goes to the log has long hex runs blanked; what goes to a
//! client is one of the CLI's designed refusal texts or a fixed text, never an internal URL, path or transport error.

use serde_json::Value;

pub const GENERIC_ERROR: &str = "relay error; try again later (the operator's log has the details)";

/// How long a hex run must be to be blanked in the log (a secret, instruction bytes, a transaction).
const HEX_RUN: usize = 40;
/// What a scrubbed or public text is cut to (characters).
const MAX_TEXT: usize = 300;

fn hex_run(b: &[u8], from: usize) -> usize {
    b[from..].iter().take_while(|c| c.is_ascii_hexdigit()).count()
}

/// For the log: every run of 40 or more hex digits (with its `0x`, if any) becomes `<hex>`; at most 300 characters.
/// The same as `relayer.py`'s `scrub` (`(?:0x)?[0-9a-fA-F]{40,}`).
pub fn scrub(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'0' && b.get(i + 1) == Some(&b'x') && hex_run(b, i + 2) >= HEX_RUN {
            i += 2 + hex_run(b, i + 2);
            out.extend_from_slice(b"<hex>");
            continue;
        }
        let n = hex_run(b, i);
        if n >= HEX_RUN {
            i += n;
            out.extend_from_slice(b"<hex>");
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    // only ASCII runs were taken out, so the bytes are still UTF-8
    String::from_utf8_lossy(&out).chars().take(MAX_TEXT).collect()
}

/// `str(v or "")` of a JSON value, as the Python logs it.
pub fn text_of(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(false) => String::new(),
        other if !truthy(other) => String::new(),
        other => other.to_string(),
    }
}

/// Whether `text` names something internal: a URL, a local path, a source line, loopback, a transport error.
fn internal(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    const NEEDLES: [&str; 14] = [
        "http://",
        "https://",
        "/users/",
        "/volumes/",
        "/home/",
        "/private/",
        "/tmp/",
        "/var/",
        "127.0.0.1",
        "localhost",
        "os error",
        "connection refused",
        "error sending request",
        "stack backtrace",
    ];
    if NEEDLES.iter().any(|n| t.contains(n)) {
        return true;
    }
    t.match_indices(".rs:").any(|(i, _)| t.as_bytes().get(i + 4).is_some_and(u8::is_ascii_digit))
}

/// For a client: the CLI's refusal text as it is (at most 300 characters), or [`GENERIC_ERROR`] when it names
/// anything internal. An empty reason is "refused".
pub fn public_reason(reason: &Value) -> String {
    let text = text_of(reason);
    let text = if text.is_empty() { "refused".to_owned() } else { text };
    if internal(&text) {
        GENERIC_ERROR.to_owned()
    } else {
        text.chars().take(MAX_TEXT).collect()
    }
}

/// Python's truthiness of a JSON value.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `(0x)?[0-9a-fA-F]{2,2*max_tx_bytes}`, the whole text.
pub fn tx_hex_ok(tx: &str, max_tx_bytes: usize) -> bool {
    let body = tx.strip_prefix("0x").unwrap_or(tx);
    (2..=2 * max_tx_bytes).contains(&body.len()) && body.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scrub_blanks_long_hex_runs_with_their_prefix_and_cuts_at_300() {
        let h = "ab".repeat(20);
        assert_eq!(scrub(&format!("x 0x{h} y")), "x <hex> y");
        assert_eq!(scrub(&format!("x {h}1 y")), "x <hex> y");
        assert_eq!(scrub(&"a".repeat(39)), "a".repeat(39));
        assert_eq!(scrub(&format!("12340x{h}")), "1234<hex>");
        assert_eq!(scrub(&"é".repeat(400)).chars().count(), 300);
    }

    #[test]
    fn public_reason_passes_designed_texts_and_hides_internal_ones() {
        assert_eq!(public_reason(&json!("stale nonce: rebuild")), "stale nonce: rebuild");
        assert_eq!(public_reason(&json!("stand-in CLI: nothing checked")), "stand-in CLI: nothing checked", "the RUN's stand-in");
        assert_eq!(public_reason(&Value::Null), "refused");
        for t in [
            "relay error: error sending request for url (http://127.0.0.1:3290/)",
            "at src/relay.rs:12",
            "No such file /Users/x",
            "Connection refused (os error 61)",
        ] {
            assert_eq!(public_reason(&json!(t)), GENERIC_ERROR, "{t}");
        }
        assert_eq!(public_reason(&json!("the claim's relay.rs: fine")), "the claim's relay.rs: fine");
    }

    #[test]
    fn the_transaction_shape() {
        assert!(tx_hex_ok("ab", 8192) && tx_hex_ok("0xabc", 8192) && tx_hex_ok(&"ab".repeat(8192), 8192));
        assert!(!tx_hex_ok("a", 8192) && !tx_hex_ok("zz", 8192) && !tx_hex_ok(&"ab".repeat(8193), 8192));
        assert!(tx_hex_ok(&"ab".repeat(12288), 12288));
    }
}
