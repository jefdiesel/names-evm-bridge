//! The small primitives claim_relay needs without new crates: HMAC-SHA256 (the client tags), base58 for account ids,
//! hex, the bridge's nullifier PDA, and fresh day keys from the system's random source.

pub use l1sig_core::sha256;

/// HMAC-SHA256 (RFC 2104) on the crate's SHA-256.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&sha256(&[key]));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let inner = sha256(&[&k.map(|b| b ^ 0x36), msg]);
    sha256(&[&k.map(|b| b ^ 0x5c), &inner])
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Result<Vec<u8>, String> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    if !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("not hex".into());
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.to_string())).collect()
}

pub fn unhex32(s: &str) -> Result<[u8; 32], String> {
    unhex(s)?.try_into().map_err(|_| "not 32 bytes".to_owned())
}

const B58: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// Base58 (Bitcoin alphabet) of 32 bytes, as LEZ writes account ids.
pub fn b58_encode(bytes: &[u8; 32]) -> String {
    let zeros = bytes.iter().take_while(|b| **b == 0).count();
    let mut digits: Vec<u8> = Vec::new();
    for &b in bytes {
        let mut carry = u32::from(b);
        for d in digits.iter_mut() {
            carry += u32::from(*d) << 8;
            *d = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let mut out = String::with_capacity(zeros + digits.len());
    out.extend(std::iter::repeat_n('1', zeros));
    out.extend(digits.iter().rev().map(|d| B58[*d as usize] as char));
    out
}

/// A base58 account id (optionally `Public/`-prefixed) as its 32 bytes.
pub fn b58_decode32(s: &str) -> Result<[u8; 32], String> {
    let t = s.strip_prefix("Public/").unwrap_or(s);
    if t.is_empty() {
        return Err(format!("{s:?} is not a base58 account id"));
    }
    let mut bytes: Vec<u8> = Vec::new();
    for c in t.bytes() {
        let v = B58.iter().position(|x| *x == c).ok_or_else(|| format!("{s:?} is not a base58 account id"))? as u32;
        let mut carry = v;
        for b in bytes.iter_mut() {
            carry += u32::from(*b) * 58;
            *b = (carry & 0xff) as u8;
            carry >>= 8;
        }
        while carry > 0 {
            bytes.push((carry & 0xff) as u8);
            carry >>= 8;
        }
    }
    let zeros = t.bytes().take_while(|c| *c == b'1').count();
    bytes.extend(std::iter::repeat_n(0, zeros));
    bytes.reverse();
    bytes.try_into().map_err(|_| format!("{s:?} is not a 32-byte account id"))
}

/// LEZ v0.4.1's PDA rule (`networks/lez-protocols.json` `pda_prefix`, padded to 32 bytes) and the bridge's
/// nullifier seed (`modules/lez_bridge/rust-lib/src/lez.rs`).
const PDA_PREFIX: &[u8; 32] = b"/LEE/v0.2/AccountId/PDA/\0\0\0\0\0\0\0\0";
const NULLIFIER_SEED_DOMAIN: &[u8] = b"/RFP022/bridge/claim-nullifier/v1";

pub fn pda(program: &[u8; 32], seed: &[u8; 32]) -> [u8; 32] {
    sha256(&[PDA_PREFIX, program, seed])
}

/// The account the bridge marks a spent nullifier with.
pub fn nullifier_pda(bridge: &[u8; 32], nullifier: &[u8; 32]) -> [u8; 32] {
    pda(bridge, &sha256(&[NULLIFIER_SEED_DOMAIN, nullifier]))
}

/// 32 fresh random bytes as hex (a day key), from `/dev/urandom`; an error rather than a weak key.
pub fn random_hex32() -> Result<String, String> {
    use std::io::Read;
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| format!("no random source for the day key: {e}"))?;
    Ok(hex(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc_4231() {
        // test case 2
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // test case 6: a key longer than the block
        assert_eq!(
            hex(&hmac_sha256(&[0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First")),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn base58_round_trips_and_matches_known_ids() {
        let zero = [0u8; 32];
        assert_eq!(b58_encode(&zero), "11111111111111111111111111111111");
        assert_eq!(b58_decode32("11111111111111111111111111111111").unwrap(), zero);
        // the soak payer named in the run: decodes to 32 bytes and back
        let id = "AQYyUrwix4BxvfDPz9x1CzjTeirqcdKc7k3D5mBAjxYJ";
        let b = b58_decode32(&format!("Public/{id}")).unwrap();
        assert_eq!(b58_encode(&b), id);
        let mut x = [7u8; 32];
        x[0] = 0;
        assert_eq!(b58_decode32(&b58_encode(&x)).unwrap(), x);
        assert!(b58_decode32("0OIl").is_err() && b58_decode32("").is_err() && b58_decode32("1111").is_err());
    }

    #[test]
    fn the_nullifier_pda_is_the_bridge_s_rule() {
        // pda(program, seed) = SHA256(prefix | program | seed), seed = SHA256(domain | nullifier)
        let (bridge, nf) = ([1u8; 32], [2u8; 32]);
        let seed = sha256(&[b"/RFP022/bridge/claim-nullifier/v1", &nf]);
        assert_eq!(nullifier_pda(&bridge, &nf), sha256(&[b"/LEE/v0.2/AccountId/PDA/\0\0\0\0\0\0\0\0", &bridge, &seed]));
        assert_eq!(unhex32(&format!("0x{}", hex(&nf))).unwrap(), nf);
        assert_eq!(random_hex32().unwrap().len(), 64);
    }
}
