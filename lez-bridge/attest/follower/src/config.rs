// SPDX-License-Identifier: MIT OR Apache-2.0
//! The follower's configuration: a JSON file, then `LCF_<KEY>` environment variables over it
//! (`LCF_POLL_S=60`, `LCF_BEACON_RPC=url1,url2`). The wallet password is never a setting: it comes
//! from `password_file` (mode 600 or stricter) or from the inherited `LEE_WALLET_PASSWORD`. An RPC
//! URL may carry a provider key: the follower shows only its host anywhere it writes.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The attestation program (base58 account id).
    pub program: String,
    /// The instance id (0x + 64 hex).
    pub instance: String,
    /// The payer: a public account of `wallet_dir` (`Public/<id>` or `<id>`).
    pub operator: String,
    /// LEZ JSON-RPC, read by the follower and given to the CLI as `LEZ_BRIDGE_SEQUENCER` (the CLI
    /// accepts loopback chains and the bridge's public demo endpoint). On the public Logos testnet: the
    /// profile's `lez_rpc_forward` (`deploy/lez-loopback-forward.py`, `http://127.0.0.1:3601`).
    pub lez_rpc: String,
    /// The LEZ network profile (`networks/<name>.json`), given to every CLI run as `--network F`
    /// before the subcommand (lc-handoff.sh `NETWORK_PROFILE`). Required on the public Logos testnet;
    /// start-up refuses a path that does not exist and a profile whose `lez_zone_id` is not the
    /// chain's.
    #[serde(default)]
    pub network_profile: Option<PathBuf>,
    /// Treat the chain as the official one whatever its URL and zone say (lc-handoff.sh
    /// `OFFICIAL_CHAIN=1`): then `network_profile` is required.
    #[serde(default)]
    pub official_chain: bool,
    /// `auto` (the Logos module when it answers, else the RPCs), `logos_module` or `rpc`.
    #[serde(default = "auto")]
    pub ethereum_source: String,
    /// How to call a Logos Core module: the command up to `call`.
    #[serde(default = "logosctl")]
    pub logos_call: Vec<String>,
    /// Beacon APIs, tried in order, for reads and for the CLI's update fetch (each send tries them
    /// in turn). Required in every mode: the update SSZ never comes through the Logos module.
    pub beacon_rpc: Vec<String>,
    /// Execution JSON-RPCs (their chain id must be the instance's).
    #[serde(default)]
    pub execution_rpc: Vec<String>,
    /// The `lez-bridge` CLI of branch public-update or later.
    pub cli: PathBuf,
    pub wallet_dir: PathBuf,
    #[serde(default)]
    pub password_file: Option<PathBuf>,
    /// Status, journal, run logs, committee cache.
    pub state_dir: PathBuf,
    /// `127.0.0.1:<port>` (loopback only) for `GET /status`; none: the status file only.
    #[serde(default)]
    pub status_listen: Option<String>,
    #[serde(default = "d60")]
    pub poll_s: u64,
    #[serde(default = "d1800")]
    pub finality_interval_s: u64,
    #[serde(default = "d300")]
    pub max_defer_s: u64,
    /// Native LEZ (decimal text: balances exceed what JSON numbers hold).
    #[serde(default = "floor")]
    pub balance_floor: String,
    #[serde(default = "d3600")]
    pub ws_margin_s: u64,
    #[serde(default = "d900")]
    pub child_timeout_s: u64,
    /// lc-handoff.sh `MIN_SIGNERS` (470): below it no period Begin goes out until the period's
    /// last `period_margin_s`.
    #[serde(default = "d470")]
    pub min_signers: u16,
    /// lc-handoff.sh `PERIOD_MARGIN_HOURS` (6 h), in seconds.
    #[serde(default = "d21600")]
    pub period_margin_s: u64,
    /// lc-handoff.sh `ALARM_WARN_HOURS`, `ALARM_PAGE_HOURS`, `ALARM_EMERGENCY_HOURS`, `PROOF_HOURS`.
    #[serde(default = "d96")]
    pub alarm_warn_h: u64,
    #[serde(default = "d48")]
    pub alarm_page_h: u64,
    #[serde(default = "d18")]
    pub alarm_emergency_h: u64,
    #[serde(default = "d6")]
    pub alarm_stop_h: u64,
}

fn d470() -> u16 {
    470
}
fn d21600() -> u64 {
    21_600
}
fn d96() -> u64 {
    96
}
fn d48() -> u64 {
    48
}
fn d18() -> u64 {
    18
}
fn d6() -> u64 {
    6
}

fn auto() -> String {
    "auto".into()
}
fn logosctl() -> Vec<String> {
    vec!["logosctl".into(), "--json".into(), "call".into()]
}
fn d60() -> u64 {
    60
}
fn d300() -> u64 {
    300
}
fn d900() -> u64 {
    900
}
fn d1800() -> u64 {
    1800
}
fn d3600() -> u64 {
    3600
}
fn floor() -> String {
    // more than four full-limit public updates (10M gas each, lc-handoff.sh's floor)
    "400000000".into()
}

pub const MIN_POLL_S: u64 = 30;

impl Config {
    pub fn load(path: &Path, env: impl Iterator<Item = (String, String)>) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut v: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let obj = v.as_object_mut().ok_or("the config is not a JSON object")?;
        for (k, val) in env {
            let Some(key) = k.strip_prefix("LCF_") else { continue };
            let key = key.to_ascii_lowercase();
            let new = match key.as_str() {
                "beacon_rpc" | "execution_rpc" | "logos_call" => Value::from(val.split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect::<Vec<_>>()),
                "poll_s" | "finality_interval_s" | "max_defer_s" | "ws_margin_s" | "child_timeout_s" | "min_signers" | "period_margin_s" | "alarm_warn_h" | "alarm_page_h" | "alarm_emergency_h" | "alarm_stop_h" => {
                    Value::from(val.parse::<u64>().map_err(|e| format!("{k}: {e}"))?)
                }
                "official_chain" => Value::from(matches!(val.trim(), "1" | "true" | "yes")),
                "password" | "wallet_password" => return Err(format!("{k}: a password is never a setting; use password_file or LEE_WALLET_PASSWORD")),
                _ => Value::from(val),
            };
            obj.insert(key, new);
        }
        let c: Config = serde_json::from_value(v).map_err(|e| format!("{}: {e}", path.display()))?;
        c.validate()?;
        Ok(c)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.poll_s < MIN_POLL_S {
            return Err(format!("poll_s {} is under {MIN_POLL_S}: the follower never polls faster", self.poll_s));
        }
        if !["auto", "logos_module", "rpc"].contains(&self.ethereum_source.as_str()) {
            return Err(format!("ethereum_source {}: auto, logos_module or rpc", self.ethereum_source));
        }
        if self.beacon_rpc.is_empty() {
            return Err("beacon_rpc: at least one beacon API (the CLI fetches the update SSZ from it)".into());
        }
        if let Some(u) = self.beacon_rpc.iter().find(|u| !crate::sources::plain(u)) {
            return Err(format!(
                "beacon_rpc {}: has a path, query or user info, where provider keys go; this branch's CLI takes the beacon API only as --beacon, which any user sees in ps. Use a keyless URL (scheme://host[:port]) or a loopback proxy",
                crate::sources::redact(u)
            ));
        }
        if self.min_signers > 512 {
            return Err(format!("min_signers {}: a sync committee has 512 members", self.min_signers));
        }
        if !(self.alarm_warn_h >= self.alarm_page_h && self.alarm_page_h >= self.alarm_emergency_h && self.alarm_emergency_h >= self.alarm_stop_h) {
            return Err("alarm_*_h: warn >= page >= emergency >= stop".into());
        }
        self.balance_floor.parse::<u128>().map_err(|e| format!("balance_floor: {e}"))?;
        crate::codec::account_id(&self.program)?;
        crate::codec::account_id(&self.operator)?;
        crate::codec::word(&self.instance)?;
        Ok(())
    }

    /// lc-handoff.sh `is_official_chain`: `official_chain`, or an `lez_rpc` that is neither
    /// loopback nor the bridge's demo chain, or the public Logos testnet's zone (`getZoneId`
    /// 0x52a0e231…1bcb, `networks/logos-testnet.json`).
    pub fn is_official_chain(&self, zone: Option<&str>) -> bool {
        let u = self.lez_rpc.trim().to_ascii_lowercase();
        let ours = ["http://127.0.0.1", "http://localhost", "http://[::1]", "https://lez.nameswallet.app"].iter().any(|p| u.starts_with(p));
        let z = zone.map(|z| z.trim().trim_start_matches("0x").to_ascii_lowercase()).unwrap_or_default();
        self.official_chain || !ours || (z.starts_with("52a0e231") && z.ends_with("1bcb"))
    }

    /// lc-handoff.sh `check_start_guards` (public only, so its PRIVATE/PRIV rules do not apply: the
    /// follower is `PRIVATE=never`): a `network_profile` that does not exist is refused, the
    /// public Logos testnet without one is refused, and a profile whose `lez_zone_id` is not the chain's
    /// (`zone`, from `getZoneId`) is refused before anything is sent.
    pub fn check_start_guards(&self, zone: Option<&str>) -> Result<(), String> {
        match &self.network_profile {
            Some(p) => {
                let text = std::fs::read_to_string(p).map_err(|e| format!("network_profile not found: {} ({e})", p.display()))?;
                let v: Value = serde_json::from_str(&text).map_err(|e| format!("network_profile {}: {e}", p.display()))?;
                let want = v["lez_zone_id"].as_str().map(|z| z.trim().trim_start_matches("0x").to_ascii_lowercase()).filter(|z| !z.is_empty());
                let have = zone.map(|z| z.trim().trim_start_matches("0x").to_ascii_lowercase());
                if let (Some(w), Some(h)) = (&want, &have) {
                    if w != h {
                        return Err(format!("network_profile {} pins zone 0x{w}, the chain at lez_rpc signs for 0x{h}: wrong profile or wrong chain", p.display()));
                    }
                }
                Ok(())
            }
            None if self.is_official_chain(zone) => Err("refusing to start on the public Logos testnet without network_profile (the CLI's --network <profile>, networks/logos-testnet.json)".into()),
            None => Ok(()),
        }
    }

    /// The wallet password from `password_file`, refused unless only its owner can read it.
    pub fn password(&self) -> Result<Option<String>, String> {
        let Some(p) = &self.password_file else { return Ok(None) };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(p).map_err(|e| format!("{}: {e}", p.display()))?.permissions().mode();
            if mode & 0o077 != 0 {
                return Err(format!("{}: mode {:o}; make it 600 (only the owner may read a password file)", p.display(), mode & 0o777));
            }
        }
        let t = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
        Ok(Some(t.trim_end_matches(['\r', '\n']).to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn file_then_env_and_the_refusals() {
        let dir = std::env::temp_dir().join(format!("lcf-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = r#"{"program":"GGo5C4hf4kMF2198SqWka6BRgUCL1LDNASJaBADFnxtT","instance":"0xd75ae73188e10f726678b5495e5cc0db3ccd9104c8ca3ddbbb2ca96bd5683eb1",
          "operator":"Public/9Wb7sBxsHBV1RPhHj4qPhQaRaiNn72L7EFjAsQdmuhNR","lez_rpc":"http://127.0.0.1:1","beacon_rpc":["https://b"],
          "cli":"/x","wallet_dir":"/w","state_dir":"/s"}"#;
        let f = write(&dir, "c.json", base);
        let c = Config::load(&f, std::iter::empty()).unwrap();
        assert_eq!((c.poll_s, c.max_defer_s, c.ethereum_source.as_str()), (60, 300, "auto"));
        let env = vec![("LCF_POLL_S".to_owned(), "45".to_owned()), ("LCF_BEACON_RPC".to_owned(), "https://a, https://b".to_owned()), ("OTHER".to_owned(), "x".to_owned())];
        let c = Config::load(&f, env.into_iter()).unwrap();
        assert_eq!(c.poll_s, 45);
        assert_eq!(c.beacon_rpc, vec!["https://a", "https://b"]);
        assert!(Config::load(&f, vec![("LCF_POLL_S".to_owned(), "5".to_owned())].into_iter()).unwrap_err().contains("never polls faster"));
        assert!(Config::load(&f, vec![("LCF_PASSWORD".to_owned(), "x".to_owned())].into_iter()).unwrap_err().contains("never a setting"));
        let bad = write(&dir, "bad.json", &base.replace("\"cli\"", "\"password\":\"x\",\"cli\""));
        assert!(Config::load(&bad, std::iter::empty()).is_err(), "unknown keys, a password among them, are refused");
        // lc-handoff.sh's defaults, and the keyed beacon URL the CLI would show in ps
        assert_eq!((c.min_signers, c.period_margin_s, c.alarm_warn_h, c.alarm_stop_h, c.official_chain), (470, 21_600, 96, 6, false));
        let c2 = Config::load(&f, vec![("LCF_MIN_SIGNERS".to_owned(), "480".to_owned()), ("LCF_OFFICIAL_CHAIN".to_owned(), "1".to_owned()), ("LCF_NETWORK_PROFILE".to_owned(), "/n.json".to_owned())].into_iter()).unwrap();
        assert_eq!((c2.min_signers, c2.official_chain, c2.network_profile.as_deref()), (480, true, Some(Path::new("/n.json"))));
        let keyed = Config::load(&f, vec![("LCF_BEACON_RPC".to_owned(), "https://b.example/v3/KEY".to_owned())].into_iter()).unwrap_err();
        assert!(keyed.contains("--beacon") && !keyed.contains("KEY"), "{keyed}");
        // the password file must be 600
        let pw = write(&dir, "pw", "secret\n");
        std::process::Command::new("chmod").arg("644").arg(&pw).status().unwrap();
        let mut c = Config::load(&f, std::iter::empty()).unwrap();
        c.password_file = Some(pw.clone());
        assert!(c.password().unwrap_err().contains("mode 644"));
        std::process::Command::new("chmod").arg("600").arg(&pw).status().unwrap();
        assert_eq!(c.password().unwrap().as_deref(), Some("secret"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_start_guards_follow_lc_handoff() {
        let dir = std::env::temp_dir().join(format!("lcf-guards-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = r#"{"program":"GGo5C4hf4kMF2198SqWka6BRgUCL1LDNASJaBADFnxtT","instance":"0xd75ae73188e10f726678b5495e5cc0db3ccd9104c8ca3ddbbb2ca96bd5683eb1",
          "operator":"Public/9Wb7sBxsHBV1RPhHj4qPhQaRaiNn72L7EFjAsQdmuhNR","lez_rpc":"http://127.0.0.1:3601","beacon_rpc":["https://b"],
          "cli":"/x","wallet_dir":"/w","state_dir":"/s"}"#;
        let f = write(&dir, "c.json", base);
        let official = "0x52a0e23142834d7fd34215a14622015982d3c0b2e5c0252a74addf9bb6671bcb";
        let mut c = Config::load(&f, std::iter::empty()).unwrap();
        assert!(c.check_start_guards(Some("0x01")).is_ok(), "a loopback chain of another zone needs no profile");
        assert!(c.check_start_guards(Some(official)).unwrap_err().contains("public Logos testnet"), "the public Logos testnet's zone needs one, even through a loopback forwarder");
        c.lez_rpc = "https://testnet.lez.logos.co".into();
        assert!(c.check_start_guards(None).is_err(), "a public URL that is not the demo chain counts as the public Logos testnet");
        c.lez_rpc = "https://lez.nameswallet.app/".into();
        assert!(c.check_start_guards(None).is_ok());
        c.official_chain = true;
        assert!(c.check_start_guards(None).is_err());
        c.network_profile = Some(dir.join("missing.json"));
        assert!(c.check_start_guards(None).unwrap_err().contains("not found"));
        let prof = write(&dir, "logos-testnet.json", &format!(r#"{{"name":"logos-testnet","lez_protocol":"v0.4.1","lez_zone_id":"{official}"}}"#));
        c.network_profile = Some(prof);
        assert!(c.check_start_guards(Some(official)).is_ok());
        assert!(c.check_start_guards(Some("0x02")).unwrap_err().contains("pins zone"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
