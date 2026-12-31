// SPDX-License-Identifier: MIT OR Apache-2.0
//! The address book of "Bridge to Ethereum" (`modules/NAMES-SEND-BACK.md` §3.1c): Ethereum
//! withdraw addresses this wallet saved under a short nickname, plus the addresses it sent back to
//! before (`send_back_recipients`) that have no name.
//!
//! - One list per module data folder (`<data>/address_book.json`, mode 600), shared by every LEZ
//!   account. Never on chain, never sent anywhere: a nickname appears only in these replies.
//! - Each entry: `address` (EIP-55), `nickname`, `saved_at` and `last_used` (unix seconds, the
//!   newest send-back to it, or null). At most [`MAX_SAVED`] saved entries.
//! - The four words of an entry are computed on every list for the bridge NEW send-backs use (the
//!   page's payload `1 | chainId | vault | address | 0`, exactly `send_back_check`'s words for
//!   that address): never stored, so they never outlive a change of bridge.
//! - A file that is there but can't be read is never overwritten: saving and removing refuse.

use crate::util::{self, now_ms};
use crate::withdraw::{self, WithdrawTo};
use crate::Bridge;
use serde_json::{json, Value};
use std::path::PathBuf;

pub const FILE: &str = "address_book.json";
/// At most this many saved (named) entries.
pub const MAX_SAVED: usize = 50;
pub const NICKNAME_MAX: usize = 24;

fn refusal(code: &str, message: impl Into<String>) -> Value {
    json!({ "ok": false, "error": { "code": code, "message": message.into() } })
}

fn address_of(e: &Value) -> Option<[u8; 20]> {
    e["address"].as_str().and_then(|s| util::eth_address(s).ok())
}

fn short(text: &str) -> String {
    format!("{}…{}", &text[..6], &text[text.len() - 4..])
}

/// The nickname as kept (trimmed), or the words of `bad_nickname`: 1 to 24 characters, only
/// letters, digits, spaces, dots, dashes and underscores (the Names app checks the same).
pub fn nickname(text: &str) -> Result<String, String> {
    let t = text.trim();
    if t.is_empty() {
        return Err("Give it a short name, such as main or ledger.".to_owned());
    }
    if t.chars().count() > NICKNAME_MAX {
        return Err(format!("Keep the name to {NICKNAME_MAX} characters or fewer."));
    }
    if !t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-')) {
        return Err("Use letters, digits, spaces, dots, dashes or underscores.".to_owned());
    }
    Ok(t.to_owned())
}

impl Bridge {
    fn book_path(&self) -> PathBuf {
        self.data.join(FILE)
    }

    /// The saved entries. Err (plain words) when the file is there but can't be read.
    fn book_entries(&self) -> Result<Vec<Value>, String> {
        let p = self.book_path();
        if !p.exists() {
            return Ok(Vec::new());
        }
        let v = util::read_json(&p).filter(Value::is_object).ok_or_else(|| {
            "This computer's address book can't be read, so nothing in it was changed. Remove its file in the LEZ Bridge's data folder to start a new one.".to_owned()
        })?;
        Ok(v["entries"].as_array().cloned().unwrap_or_default())
    }

    fn save_book(&self, entries: &[Value]) -> Result<(), String> {
        util::private_dir(&self.data).map_err(|e| e.to_string())?;
        let v = json!({ "version": 1, "entries": entries });
        util::write_private(&self.book_path(), serde_json::to_vec_pretty(&v).unwrap_or_default().as_slice()).map_err(|e| format!("cannot save the address book: {e}"))
    }

    /// A send-back to `address` went out at `at` (unix seconds): a saved entry's `last_used`
    /// moves on (`remember_recipient`). Nothing happens for an address with no saved entry.
    pub(crate) fn address_book_touch(&self, address: &[u8; 20], at: u64) -> Result<(), String> {
        let mut entries = self.book_entries()?;
        let Some(e) = entries.iter_mut().find(|e| address_of(e) == Some(*address)) else { return Ok(()) };
        if e["last_used"].as_u64().is_some_and(|t| t >= at) {
            return Ok(());
        }
        e["last_used"] = json!(at);
        self.save_book(&entries)
    }

    /// The words of `address` as a withdraw-to destination on the bridge new send-backs use now
    /// (relay-fee choice 0): `send_back_check(address)`'s words.
    fn book_words(&self, address: &[u8; 20]) -> (Value, Value) {
        let d = self.deployment();
        let w = WithdrawTo { chain_id: d.chain_id, vault: d.vault, recipient: *address, fee_choice: 0 };
        let digest = w.digest();
        (json!(crate::compare::words(&digest)), json!(crate::compare::words_text(&digest)))
    }

    fn book_row(&self, address: &[u8; 20], nickname: &str, saved_at: Option<u64>, last_used: Option<u64>, saved: bool) -> Value {
        let text = util::checksum_address(address);
        let (words, words_text) = self.book_words(address);
        json!({ "address": text, "short": short(&text), "nickname": nickname, "words": words, "words_text": words_text,
                "last_used": last_used, "saved_at": saved_at, "saved": saved })
    }

    /// `address_book_list()`: the saved entries, then every address sent back to before (any
    /// account, this bridge's chain) that has none, as `saved: false` with `nickname: ""`. Order:
    /// `last_used` newest first; never-used entries after them, `saved_at` newest first. No chain read.
    pub(crate) fn address_book_list_now(&self) -> Result<Value, String> {
        let d = self.deployment().clone();
        let (entries, problem) = match self.book_entries() {
            Ok(e) => (e, Value::Null),
            Err(e) => (Vec::new(), Value::from(e)),
        };
        let sent = self.sent_to_before(d.chain_id)?;
        let sent_at = |a: &[u8; 20]| sent.iter().find(|(b, _)| b == a).map(|(_, at)| *at);
        let mut rows: Vec<(Option<u64>, Option<u64>, Value)> = Vec::new();
        let mut seen: Vec<[u8; 20]> = Vec::new();
        for e in &entries {
            let Some(a) = address_of(e) else { continue };
            if seen.contains(&a) {
                continue;
            }
            seen.push(a);
            let used = match (e["last_used"].as_u64(), sent_at(&a)) {
                (Some(x), Some(y)) => Some(x.max(y)),
                (x, y) => x.or(y),
            };
            let saved_at = e["saved_at"].as_u64();
            rows.push((used, saved_at, self.book_row(&a, e["nickname"].as_str().unwrap_or_default(), saved_at, used, true)));
        }
        for (a, at) in &sent {
            if seen.contains(a) {
                continue;
            }
            seen.push(*a);
            rows.push((Some(*at), None, self.book_row(a, "", None, Some(*at), false)));
        }
        rows.sort_by_key(|(used, saved_at, _)| (used.is_none(), std::cmp::Reverse(used.unwrap_or(0)), std::cmp::Reverse(saved_at.unwrap_or(0))));
        Ok(json!({
            "addresses": rows.into_iter().map(|(_, _, r)| r).collect::<Vec<_>>(),
            "deployment": d.name, "chain_id": d.chain_id, "vault": util::checksum_address(&d.vault), "max": MAX_SAVED, "problem": problem,
        }))
    }

    /// `address_book_save(address, nickname)`: saves the address under the nickname (an address
    /// already saved is renamed). A refusal is `{ok: false, error: {code, message}}` and changes
    /// nothing. Local only.
    pub(crate) fn address_book_save_now(&mut self, address: &str, nick: &str) -> Result<Value, String> {
        let d = self.deployment().clone();
        // The address route's rules (`send_back_check`): EIP-55, 0x + 40 hex, not zero, not the vault.
        let w = match withdraw::withdraw_to_for_address(d.chain_id, &d.vault, address) {
            Ok(w) => w,
            Err(e) => return Ok(refusal(&format!("bad_address:{}", e.code), e.message)),
        };
        let a = w.recipient;
        // Not any bridge vault this app knows (an entry may be used on another bridge later).
        if self.known_deployments().iter().any(|k| k.vault == a) {
            return Ok(refusal("bad_address:recipient", "That is a bridge vault's address: a vault can't receive a release."));
        }
        let name = match nickname(nick) {
            Ok(n) => n,
            Err(m) => return Ok(refusal("bad_nickname", m)),
        };
        let mut entries = match self.book_entries() {
            Ok(e) => e,
            Err(m) => return Ok(refusal("unreadable", m)),
        };
        let lower = name.to_ascii_lowercase();
        if entries.iter().any(|e| address_of(e) != Some(a) && e["nickname"].as_str().is_some_and(|n| n.to_ascii_lowercase() == lower)) {
            return Ok(refusal("nickname_taken", "Another address already has that name. Choose another."));
        }
        let text = util::checksum_address(&a);
        let sent = self.sent_to_before(d.chain_id)?.into_iter().find(|(b, _)| *b == a).map(|(_, at)| at);
        match entries.iter_mut().find(|e| address_of(e) == Some(a)) {
            Some(e) => {
                e["nickname"] = json!(name);
                e["address"] = json!(text);
                if let Some(at) = sent.filter(|at| e["last_used"].as_u64().is_none_or(|t| t < *at)) {
                    e["last_used"] = json!(at);
                }
            }
            None => {
                if entries.len() >= MAX_SAVED {
                    return Ok(refusal("full", format!("Your list of addresses is full ({MAX_SAVED}). Remove one in Settings → Bridge first.")));
                }
                entries.push(json!({ "address": text, "nickname": name, "saved_at": now_ms() / 1000, "last_used": sent }));
            }
        }
        self.save_book(&entries)?;
        let list = self.address_book_list_now()?;
        let entry = list["addresses"].as_array().and_then(|l| l.iter().find(|x| x["address"] == text.as_str()).cloned()).unwrap_or(Value::Null);
        Ok(json!({ "ok": true, "entry": entry, "addresses": list["addresses"], "deployment": list["deployment"], "chain_id": list["chain_id"], "max": MAX_SAVED }))
    }

    /// `address_book_remove(address)`: drops the saved entry and forgets the address from the
    /// addresses sent to before, for every account, so it is not listed at all. An address that
    /// wasn't there answers `removed: false` (not an error). Local only.
    pub(crate) fn address_book_remove_now(&mut self, address: &str) -> Result<Value, String> {
        let Ok(a) = util::eth_address(withdraw::from_input(address).trim()) else {
            return Ok(refusal("bad_address:address", "That is not an Ethereum address (0x and 40 hex digits)."));
        };
        let mut entries = match self.book_entries() {
            Ok(e) => e,
            Err(m) => return Ok(refusal("unreadable", m)),
        };
        let before = entries.len();
        entries.retain(|e| address_of(e) != Some(a));
        let dropped = entries.len() != before;
        if dropped {
            self.save_book(&entries)?;
        }
        let forgot = self.forget_recipient_everywhere(&a)?;
        let list = self.address_book_list_now()?;
        Ok(json!({ "ok": true, "removed": dropped || forgot, "address": util::checksum_address(&a), "addresses": list["addresses"],
                   "deployment": list["deployment"], "chain_id": list["chain_id"], "max": MAX_SAVED }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nickname_is_trimmed_and_checked_as_the_names_app_checks_it() {
        assert_eq!(nickname("  main  ").unwrap(), "main");
        assert_eq!(nickname("Ledger 2_cold.box-x").unwrap(), "Ledger 2_cold.box-x");
        assert_eq!(nickname(&"a".repeat(24)).unwrap().len(), 24);
        let long = "a".repeat(25);
        for bad in ["", "   ", long.as_str(), "main!", "café", "a/b", "tab\there"] {
            assert!(nickname(bad).is_err(), "{bad:?}");
        }
    }
}
