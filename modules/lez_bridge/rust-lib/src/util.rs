//! Small shared pieces: hex, hashes, amounts as decimal text, private files.

use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::Path;
use tiny_keccak::{Hasher, Keccak};

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn hex0x(bytes: &[u8]) -> String {
    format!("0x{}", to_hex(bytes))
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn hex_bytes(text: &str) -> Result<Vec<u8>, String> {
    let t = text.trim();
    let t = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    let bytes = t.as_bytes();
    if !bytes.iter().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("not hex ({} bytes)", bytes.len()));
    }
    if bytes.len() % 2 != 0 {
        return Err(format!("odd-length hex ({} hex digits)", bytes.len()));
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0]).ok_or_else(|| format!("not hex ({} bytes)", bytes.len()))?;
        let lo = hex_nibble(pair[1]).ok_or_else(|| format!("not hex ({} bytes)", bytes.len()))?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

pub fn hex32(text: &str) -> Result<[u8; 32], String> {
    let bytes = hex_bytes(text)?;
    let n = bytes.len();
    bytes.try_into().map_err(|_| format!("expected 32 bytes of hex, got {n}"))
}

pub fn keccak(data: &[u8]) -> [u8; 32] {
    let mut k = Keccak::v256();
    k.update(data);
    let mut out = [0u8; 32];
    k.finalize(&mut out);
    out
}

pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

/// The 4-byte selector of a Solidity signature such as `depositCount()`.
pub fn selector(signature: &str) -> [u8; 4] {
    let h = keccak(signature.as_bytes());
    [h[0], h[1], h[2], h[3]]
}

/// An Ethereum address from text (0x + 40 hex), lower-cased bytes.
pub fn eth_address(text: &str) -> Result<[u8; 20], String> {
    let t = text.trim();
    if !(t.starts_with("0x") || t.starts_with("0X")) || t.len() != 42 {
        return Err(format!("{t} is not an Ethereum address (0x and 40 hex digits)"));
    }
    hex_bytes(t)?.try_into().map_err(|_| format!("{t} is not an Ethereum address"))
}

/// EIP-55 mixed-case spelling of an address.
pub fn checksum_address(address: &[u8; 20]) -> String {
    let lower = to_hex(address);
    let hash = keccak(lower.as_bytes());
    let mut out = String::from("0x");
    for (i, c) in lower.chars().enumerate() {
        let nibble = (hash[i / 2] >> (if i % 2 == 0 { 4 } else { 0 })) & 0xf;
        if c.is_ascii_alphabetic() && nibble >= 8 {
            out.push(c.to_ascii_uppercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Whether mixed-case text fails its EIP-55 checksum (all-lower or all-upper text has none).
pub fn bad_checksum(text: &str) -> bool {
    let body = text.trim().trim_start_matches("0x").trim_start_matches("0X");
    let mixed = body.chars().any(|c| c.is_ascii_lowercase()) && body.chars().any(|c| c.is_ascii_uppercase());
    match eth_address(text) {
        Ok(a) => mixed && checksum_address(&a) != format!("0x{body}"),
        Err(_) => true,
    }
}

/// A LEZ account id: base58 of 32 bytes.
pub fn lez_account(text: &str) -> Result<[u8; 32], String> {
    let t = text.trim().trim_start_matches("Private/").trim_start_matches("Public/");
    let bytes = bs58::decode(t).into_vec().map_err(|_| format!("{t} is not a Logos account id (base58)"))?;
    bytes.try_into().map_err(|_| format!("{t} is not a Logos account id (32 bytes)"))
}

/// A whole number of base units, from decimal text (`"100000000"`).
pub fn units(text: &str) -> Result<u128, String> {
    let t = text.trim();
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("not a whole number: {text}"));
    }
    t.parse::<u128>().map_err(|_| format!("too large: {text}"))
}

/// A human amount (`"1,300.5"`, `"0.01"`) in base units of a token with `decimals`.
pub fn parse_amount(text: &str, decimals: u8) -> Result<u128, String> {
    if !separators_ok(text.trim()) {
        return Err(format!("\"{}\" is not clear: write decimals with a point, as in 0.01", text.trim()));
    }
    let t: String = text.trim().chars().filter(|c| *c != ',' && *c != '_' && *c != ' ').collect();
    if t.is_empty() {
        return Err("enter an amount".to_owned());
    }
    let (whole, frac) = t.split_once('.').unwrap_or((&t, ""));
    if !whole.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) || (whole.is_empty() && frac.is_empty()) {
        return Err(format!("\"{text}\" is not an amount"));
    }
    if frac.len() > decimals as usize {
        return Err(format!("this token has {decimals} decimals; \"{text}\" has more"));
    }
    let scale = 10u128.checked_pow(decimals as u32).ok_or("too many decimals")?;
    let w: u128 = if whole.is_empty() { 0 } else { whole.parse().map_err(|_| format!("\"{text}\" is too large"))? };
    let mut f: u128 = if frac.is_empty() { 0 } else { frac.parse().map_err(|_| "bad fraction".to_owned())? };
    f *= 10u128.pow((decimals as usize - frac.len()) as u32);
    w.checked_mul(scale).and_then(|x| x.checked_add(f)).ok_or_else(|| format!("\"{text}\" is too large"))
}

/// Commas, spaces and underscores only ever group thousands: "0,01" is a decimal comma, and must never be read as 1.
fn separators_ok(t: &str) -> bool {
    let (whole, frac) = t.split_once('.').unwrap_or((t, ""));
    if frac.contains([',', '_', ' ']) {
        return false;
    }
    let mut groups = whole.split([',', '_', ' ']);
    let first = groups.next().unwrap_or("");
    let rest: Vec<&str> = groups.collect();
    rest.is_empty() || ((1..=3).contains(&first.len()) && !first.starts_with('0') && rest.iter().all(|g| g.len() == 3))
}

/// Base units as a human amount: `format_amount(100000000, 6)` = `"100"`, with thousands separators.
pub fn format_amount(value: u128, decimals: u8) -> String {
    let scale = 10u128.pow(decimals as u32);
    let whole = value / scale;
    let frac = value % scale;
    let mut w = group(&whole.to_string());
    if frac > 0 {
        let f = format!("{frac:0width$}", width = decimals as usize);
        w.push('.');
        w.push_str(f.trim_end_matches('0'));
    }
    w
}

fn group(digits: &str) -> String {
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A span of seconds as people say it: "40 s", "11 min", "3 h", "2 days".
pub fn duration_text(secs: u64) -> String {
    match secs {
        0..=89 => format!("{} s", secs.max(1)),
        90..=5399 => format!("{} min", (secs + 30) / 60),
        5400..=172_799 => format!("{} h", (secs + 1800) / 3600),
        _ => format!("{} days", (secs + 43_200) / 86_400),
    }
}

/// `n` and a noun, singular or plural: "1 deposit", "3 deposits".
pub fn count(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// Writes `bytes` to `path` with mode 0600, through a temporary file and a rename.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        private_dir(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

pub fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)
}

pub fn random32() -> Result<[u8; 32], String> {
    let mut out = [0u8; 32];
    getrandom::getrandom(&mut out).map_err(|e| format!("no randomness from the OS: {e}"))?;
    Ok(out)
}

/// Default maximum HTTP JSON-RPC reply size (4 MB).
pub const MAX_RPC_REPLY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum HTTP JSON-RPC reply size for LEZ `getBlockRange` (32 MB).
pub const MAX_BLOCK_RANGE_REPLY_BYTES: usize = 32 * 1024 * 1024;
/// Maximum decoded byte size of a single LEZ block from `getBlockRange`: the reply cap itself.
/// The official 0.4.1 testnet's largest block seen on 2026-12-23 was about 1 MB (a 100-block
/// reply up to 4.5 MB), so a tighter cap could stall the reader on a real block.
pub const MAX_SINGLE_BLOCK_BYTES: usize = MAX_BLOCK_RANGE_REPLY_BYTES;

#[derive(Debug)]
pub enum BoundedReadError {
    TooLarge { limit: usize },
    Io(std::io::Error),
}

/// Reads at most `limit` bytes from `reader` through `Read::take(limit + 1)`.
/// If the stream yields more than `limit` bytes, stops immediately and returns `TooLarge`.
pub fn read_bounded<R: std::io::Read>(reader: R, limit: usize) -> Result<Vec<u8>, BoundedReadError> {
    use std::io::Read;
    let mut buf = Vec::new();
    reader
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(BoundedReadError::Io)?;
    if buf.len() > limit {
        return Err(BoundedReadError::TooLarge { limit });
    }
    Ok(buf)
}

pub fn read_json(path: &Path) -> Option<serde_json::Value> {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok())
}

/// Copies `raw` bytes of `path` once to `<stem>.<tag>-<unix ms>.json` (mode 0600) beside `path`.
/// If a backup with the same tag and exact bytes already exists beside `path`, returns that backup
/// without creating another copy.
pub fn backup_file_once(path: &Path, tag: &str, raw: &[u8]) -> Option<std::path::PathBuf> {
    let dir = path.parent()?;
    let stem = path.file_stem()?.to_str()?;
    let prefix = format!("{stem}.{tag}-");
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut existing: Vec<std::path::PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".json"))
            })
            .collect();
        existing.sort();
        for p in existing {
            if std::fs::read(&p).ok().as_deref() == Some(raw) {
                return Some(p);
            }
        }
    }
    let mut ts = now_ms();
    let mut backup = dir.join(format!("{prefix}{ts}.json"));
    while backup.exists() {
        ts = ts.saturating_add(1);
        backup = dir.join(format!("{prefix}{ts}.json"));
    }
    write_private(&backup, raw).ok()?;
    Some(backup)
}

/// Copies `raw` bytes of an unreadable/corrupt file `path` once to
/// `<stem>.unreadable-<unix ms>.json` (mode 0600) beside `path`. If a backup with the same
/// bytes already exists beside `path`, returns that backup without creating another copy.
pub fn backup_unreadable_once(path: &Path, raw: &[u8]) -> Option<std::path::PathBuf> {
    backup_file_once(path, "unreadable", raw)
}

/// Formats a plain error for an unreadable or malformed persistent file, backing up `raw` once
/// when bytes were read.
pub fn unreadable_file_error(path: &Path, reason: &str, raw: Option<&[u8]>) -> String {
    let copied = raw.and_then(|b| backup_unreadable_once(path, b));
    match copied {
        Some(backup) => format!(
            "{} is unreadable ({reason}); a copy was saved at {}. Nothing was changed. Repair or move that file before trying again.",
            path.display(),
            backup.display()
        ),
        None => format!(
            "{} cannot be read ({reason}). Nothing was changed. Fix its permissions or restore a backup before trying again.",
            path.display()
        ),
    }
}

/// Strictly reads a persistent JSON-object file (`positions.json`, `wallet.json`, `config.json`,
/// `bridges.json`).
/// - Absent (`NotFound`): `Ok(None)`.
/// - Present and valid JSON object: `Ok(Some(value))`.
/// - Present and unreadable, non-UTF-8, invalid JSON, or not a JSON object: copies the bytes once
///   to `<stem>.unreadable-<unix ms>.json` (mode 0600, when readable) and returns a plain error
///   saying nothing was changed and where the file is.
pub fn read_json_object_strict(path: &Path) -> Result<Option<serde_json::Value>, String> {
    let raw = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unreadable_file_error(path, &e.to_string(), None)),
    };
    let text = match std::str::from_utf8(&raw) {
        Ok(t) => t,
        Err(e) => return Err(unreadable_file_error(path, &format!("not valid UTF-8: {e}"), Some(&raw))),
    };
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => return Err(unreadable_file_error(path, &format!("not valid JSON: {e}"), Some(&raw))),
    };
    if !value.is_object() {
        return Err(unreadable_file_error(path, "expected a JSON object", Some(&raw)));
    }
    Ok(Some(value))
}

/// Refuses to overwrite `path` if a file already exists there that cannot be read as a JSON object
/// (making the one-time backup copy when readable).
pub fn ensure_writable_json_object(path: &Path) -> Result<(), String> {
    read_json_object_strict(path).map(|_| ())
}

/// The folder of the library this code runs in (the installed module's), from the loader.
pub fn library_dir() -> Option<std::path::PathBuf> {
    #[repr(C)]
    struct DlInfo {
        fname: *const std::ffi::c_char,
        fbase: *mut std::ffi::c_void,
        sname: *const std::ffi::c_char,
        saddr: *mut std::ffi::c_void,
    }
    extern "C" {
        fn dladdr(addr: *const std::ffi::c_void, info: *mut DlInfo) -> std::ffi::c_int;
    }
    let mut i = DlInfo { fname: std::ptr::null(), fbase: std::ptr::null_mut(), sname: std::ptr::null(), saddr: std::ptr::null_mut() };
    // SAFETY: dladdr only fills the struct; the name it gives lives as long as the library is loaded.
    let name = unsafe {
        if dladdr(library_dir as *const std::ffi::c_void, &mut i) == 0 || i.fname.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr(i.fname).to_string_lossy().into_owned()
    };
    std::fs::canonicalize(name).ok()?.parent().map(std::path::Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_round_trip_with_decimals() {
        assert_eq!(parse_amount("100", 6).unwrap(), 100_000_000);
        assert_eq!(parse_amount("1,300.5", 6).unwrap(), 1_300_500_000);
        assert_eq!(parse_amount("0.01", 18).unwrap(), 10_000_000_000_000_000);
        assert_eq!(parse_amount("1 300 000", 0).unwrap(), 1_300_000);
        // A decimal comma, as in much of Europe: refused, never read as a hundred times more.
        for t in ["0,01", "0,1", "1,5", "0,100", "1,30", "1.000,50", "1,0000", ",5", "0 01"] {
            assert!(parse_amount(t, 18).unwrap_err().contains("0.01"), "{t}");
        }
        assert!(parse_amount("0.0000001", 6).is_err());
        assert!(parse_amount("1e6", 6).is_err());
        assert!(parse_amount("", 6).is_err());
        assert_eq!(format_amount(1_300_500_000, 6), "1,300.5");
        assert_eq!(format_amount(10_000_000_000_000_000, 18), "0.01");
        assert_eq!(format_amount(0, 18), "0");
    }

    #[test]
    fn selectors_and_checksums_match_known_values() {
        // ERC-20 transfer(address,uint256) is a9059cbb everywhere.
        assert_eq!(to_hex(&selector("transfer(address,uint256)")), "a9059cbb");
        // EIP-55's own test vector.
        let a = eth_address("0x5aaeb6053f3e94c9b9a09f33669435e7ef1beaed").unwrap();
        assert_eq!(checksum_address(&a), "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed");
        assert!(!bad_checksum("0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed"));
        assert!(bad_checksum("0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAeD"));
        assert!(!bad_checksum("0x8c8b2664de28e5287158db4db65d448638871b74"));
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(duration_text(40), "40 s");
        assert_eq!(duration_text(671), "11 min");
        assert_eq!(duration_text(86_400), "24 h");
        assert_eq!(duration_text(3 * 86_400), "3 days");
    }

    #[test]
    fn read_bounded_accepts_exact_limit_and_stops_immediately_above_limit() {
        struct CountingInfinite {
            read_bytes: usize,
        }
        impl std::io::Read for CountingInfinite {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                for b in buf.iter_mut() {
                    *b = b'a';
                }
                self.read_bytes += buf.len();
                Ok(buf.len())
            }
        }

        let exact = vec![b'x'; 128];
        let got = read_bounded(std::io::Cursor::new(exact.clone()), 128).unwrap();
        assert_eq!(got, exact);

        let mut inf = CountingInfinite { read_bytes: 0 };
        match read_bounded(&mut inf, 128) {
            Err(BoundedReadError::TooLarge { limit: 128 }) => {}
            other => panic!("expected TooLarge, got {other:?}"),
        }
        assert_eq!(inf.read_bytes, 129, "take(limit + 1) must stop after 1 byte over limit");
    }

    #[test]
    fn hex_errors_omit_input_text_and_reject_non_ascii_without_panicking() {
        let marker = "deadbeefcafe0123456789abcdef";
        // 63 hex chars (odd length, 1 char short of 32 bytes).
        let secret63 = format!("0x{marker}{}", "a".repeat(63 - marker.len()));
        let err63 = hex32(&secret63).unwrap_err();
        assert!(!err63.contains(marker), "secret leaked in error: {err63}");
        assert!(err63.contains("63"), "expected length in error: {err63}");

        // 65 hex chars (odd length, 1 char past 32 bytes).
        let secret65 = format!("0x{marker}{}", "b".repeat(65 - marker.len()));
        let err65 = hex32(&secret65).unwrap_err();
        assert!(!err65.contains(marker), "secret leaked in error: {err65}");
        assert!(err65.contains("65"), "expected length in error: {err65}");

        // 66 hex chars (33 bytes, even length, wrong byte count for hex32).
        let secret66 = format!("0x{marker}{}", "c".repeat(66 - marker.len()));
        let err66 = hex32(&secret66).unwrap_err();
        assert!(!err66.contains(marker), "secret leaked in error: {err66}");
        assert!(err66.contains("33"), "expected byte length in error: {err66}");

        // Non-ASCII inputs that would panic when slicing `&str` on byte boundaries.
        let non_ascii_secret = format!("0x€a{marker}{}", "d".repeat(60 - marker.len()));
        let err_na = hex32(&non_ascii_secret).unwrap_err();
        assert!(!err_na.contains(marker), "secret leaked in error: {err_na}");
        assert!(!err_na.contains('€'), "non-ASCII input leaked in error: {err_na}");
        assert!(err_na.contains("not hex"), "unexpected error: {err_na}");

        let err_euro = hex_bytes("0x€a").unwrap_err();
        assert!(!err_euro.contains('€'), "{err_euro}");
        assert!(err_euro.contains("not hex"), "{err_euro}");

        let err_emoji = hex_bytes("0x😀").unwrap_err();
        assert!(!err_emoji.contains('😀'), "{err_emoji}");
        assert!(err_emoji.contains("not hex"), "{err_emoji}");

        // eth_address with 42-byte UTF-8 input (10 four-byte emojis after 0x) must error, not panic.
        let emoji_addr = format!("0x{}", "😀".repeat(10));
        assert_eq!(emoji_addr.len(), 42);
        assert!(eth_address(&emoji_addr).is_err());

        // Valid uppercase/lowercase hex still decodes cleanly.
        assert_eq!(hex_bytes("0X0aBc").unwrap(), vec![0x0a, 0xbc]);
        assert_eq!(hex32(&format!("0x{}", "5a".repeat(32))).unwrap(), [0x5a; 32]);
    }
}
