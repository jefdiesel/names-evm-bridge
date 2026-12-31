//! What a flow makes public, for the privacy indicator in every screen (RFP-022 Usability #5, #7;
//! Privacy #7). The texts follow DESIGN.md §8 ("What a private claim and burn still publish")
//! and the spec's statement of the privacy requirement: amount, token and timing are always
//! public; everything else that could link the Ethereum side to the LEZ side must stay on this
//! computer, unless the person chooses otherwise and confirms it.
//!
//! The private path is the default: an empty `choices` object is the fully private plan, and
//! every override that weakens it is listed with what it leaks and needs `confirm_weaker`.

use serde_json::{json, Value};

/// One override a person can choose, what it leaks, and to whom.
struct Override {
    key: &'static str,
    title: &'static str,
    leaks: &'static str,
    who: &'static str,
    flows: &'static [&'static str],
}

const OVERRIDES: [Override; 7] = [
    Override {
        key: "reveal_recipient",
        title: "Mint to my private account by name",
        leaks: "The mint names your private account instead of a one-time address. Anyone can then see that this account received a bridge mint of this token and amount at this time, and connect it to your later activity. The bridge does not sponsor the fee in this mode, so your account pays it.",
        who: "anyone reading the Logos chain",
        flows: &["claim"],
    },
    Override {
        key: "public_account",
        title: "Use a public account",
        leaks: "A claim into a public account publishes the deposit's secret, which ties your Ethereum deposit (and the address that paid for it) to this Logos account for good. A burn from a public account shows which account burned. Neither can be undone.",
        who: "anyone reading either chain",
        flows: &["deposit", "claim", "redeem"],
    },
    Override {
        key: "claim_early",
        title: "Skip the random privacy delay",
        leaks: "Claiming or releasing early leaks timing that links the claim to the deposit (or the release to the burn) among others of the same amount: an observer pairs the two events that sit close together.",
        who: "anyone comparing the two chains' timestamps",
        flows: &["claim", "redeem"],
    },
    Override {
        key: "all_at_once",
        title: "Deposit every piece at the same time",
        leaks: "Several deposits sent together, then claimed together, form a pattern (count, amounts, timing) that stands out from other people's deposits even though each piece is a standard amount.",
        who: "anyone reading the vault's deposits",
        flows: &["deposit"],
    },
    Override {
        key: "odd_amount",
        title: "Keep an amount that is not a standard denomination",
        leaks: "The bridge only moves standard amounts. Anything left over stays where it is; sending it some other way would fingerprint you.",
        who: "anyone reading amounts",
        flows: &["deposit", "redeem"],
    },
    Override {
        key: "self_relay",
        title: "Release on Ethereum myself (no relayer)",
        leaks: "Paying the release's gas yourself means the release transaction comes from an Ethereum address you funded. That address's history can identify you. A relayer, paid a fixed fee from the menu, avoids this.",
        who: "anyone reading Ethereum",
        flows: &["redeem"],
    },
    Override {
        key: "known_recipient",
        title: "Release to an address that is already mine and known",
        leaks: "The release recipient is public on Ethereum by construction. Sending to an address linked to your identity (an exchange deposit address, your main wallet) tells everyone who received the money, though not which burn paid it.",
        who: "anyone reading Ethereum",
        flows: &["redeem"],
    },
];

/// What every flow publishes whatever is chosen.
fn always_public(flow: &str, choices: &Value) -> Vec<Value> {
    let named = choices["reveal_recipient"] == true || choices["public_account"] == true;
    let timing_why = if choices["claim_early"] == true {
        "When you deposit, claim, burn and release is visible. You chose to skip the random privacy delay, so timing can link this action to the deposit or burn."
    } else {
        match flow {
            "claim" => "When you deposit, claim, burn and release is visible. The random privacy delay (1–48 h) is on: waiting a random time makes it harder to guess which deposit is yours among others of the same amount.",
            "redeem" => "When you deposit, claim, burn and release is visible. The random release delay (up to 24 h, once Ethereum has it) is on: waiting a random time makes it harder to guess which withdrawal is yours among others of the same amount.",
            _ => "When you deposit, claim, burn and release is visible. Spreading deposits out and waiting each deposit's random claim delay (1–48 h) is the protection.",
        }
    };
    let mut v = vec![
        json!({ "item": "Token and amount", "where": "both chains", "why": "Amounts are fixed denominations, so they say little when other people move the same amount. The fewer such moves, the less they hide." }),
        json!({ "item": "Timing", "where": "both chains", "why": timing_why }),
    ];
    match flow {
        "deposit" => {
            v.push(json!({ "item": "Your Ethereum address and the deposit", "where": "Ethereum", "why": "A deposit is an ordinary token transfer from your address. The commitment it carries reveals nothing about your Logos account." }));
        }
        "claim" if choices["public_account"] == true => {
            v.push(json!({ "item": "Your public Logos account and the deposit's secret", "where": "Logos", "why": "A public claim publishes the secret, which ties it to your Ethereum deposit." }));
        }
        "claim" => {
            if named {
                v.push(json!({ "item": "Your private account, named as the receiver", "where": "Logos", "why": "You chose to mint to it by name: this mint now points at it." }));
            } else {
                v.push(json!({ "item": "A one-time Logos address that receives the mint", "where": "Logos", "why": "Used once, for this claim only; it is not your account and does not lead to it." }));
            }
            v.push(json!({ "item": "The attestation anchor, the bridge and its deployment id", "where": "Logos", "why": "Shared by every claim under the same anchor, so it narrows the candidates to deposits made before that anchor." }));
            v.push(json!({ "item": "A claim nullifier", "where": "Logos", "why": "Stops a second claim of the same deposit. It cannot be linked to the deposit without your secret." }));
            if !named {
                v.push(json!({ "item": "The fixed sponsor payment and the fee", "where": "Logos", "why": "The same for every sponsored claim." }));
            }
        }
        "redeem" => {
            v.push(json!({ "item": "An exit commitment and the burned denomination", "where": "Logos", "why": "The commitment hides your Ethereum recipient." }));
            v.push(json!({ "item": "The release recipient, relayer and relay fee", "where": "Ethereum", "why": "Public by construction. The relay fee is 0 or a value from the vault's fixed menu, so it does not fingerprint you." }));
        }
        _ => {}
    }
    v.push(json!({ "item": "Your network address", "where": "the RPC and sequencer you use", "why": "Outside the bridge's protection. Use endpoints you trust, or your own." }));
    v
}

fn stays_private(flow: &str, choices: &Value) -> Vec<&'static str> {
    let named = choices["reveal_recipient"] == true || choices["public_account"] == true;
    let delay_on = choices["claim_early"] != true;
    let mut out = match flow {
        "claim" if choices["public_account"] == true => vec!["Nothing that links the two sides: a public claim publishes the deposit's secret"],
        "claim" if named => vec!["The deposit's secret", "Which Ethereum address paid for the deposit (only timing and amount can hint at it)"],
        "deposit" => vec!["Which Logos account the deposit is for", "The deposit's secret (it never leaves this computer)"],
        "claim" => vec!["Your Logos account", "Which deposit you are claiming", "The deposit's secret"],
        "redeem" => vec!["Which burn pays which release", "Your Logos account (for a private burn)", "The withdrawal's secret (it never leaves this computer)"],
        _ => vec![],
    };
    if delay_on {
        match flow {
            "claim" if choices["public_account"] != true => {
                out.push("Random privacy delay is on (1–48 h): waiting a random time makes it harder to guess which deposit is yours among others of the same amount");
            }
            "redeem" => {
                out.push("Random release delay is on (up to 24 h, once Ethereum has it): waiting a random time makes it harder to guess which withdrawal is yours among others of the same amount");
            }
            _ => {}
        }
    }
    out
}

fn privacy_delay_view(flow: &str, choices: &Value) -> Value {
    let active = choices["claim_early"] != true;
    match flow {
        "claim" => json!({
            "active": active,
            "status": if active { "on" } else { "overridden" },
            "text": if active {
                "Random claim delay (1–48 h) is on. Waiting a random time makes it harder to guess which deposit is yours among others of the same amount."
            } else {
                "The random wait before the claim is skipped. Timing links the claim to the deposit."
            },
        }),
        "redeem" => json!({
            "active": active,
            "status": if active { "on" } else { "overridden" },
            "text": if active {
                "Random release delay (up to 24 h, once Ethereum has it) is on. Waiting a random time makes it harder to guess which withdrawal is yours among others of the same amount."
            } else {
                "The random wait before the payout is skipped. Timing links the release to the burn."
            },
        }),
        _ => json!({
            "active": true,
            "status": "on",
            "text": "Each deposit gets a random claim delay (1–48 h) once claimable. Waiting a random time makes it harder to guess which deposit is yours among others of the same amount.",
        }),
    }
}

/// How easily an outsider who sees only amounts and times guesses which deposit a claim belongs to.
/// `others` is the number of deposits of the same amount by other people in the last `CLAIM_DELAY_MAX_S` (48 h).
pub fn guess(others: u64) -> Value {
    let max_s = crate::delay::CLAIM_DELAY_MAX_S;
    let min_s = crate::delay::CLAIM_DELAY_MIN_S;
    let window_h = max_s / 3_600;
    let half_hours = (max_s as f64) / 1_800.0;
    let now_pct = (100.0 / (1.0 + (others as f64) / half_hours))
        .round()
        .clamp(1.0, 100.0) as u64;
    let wait_pct = if others == 0 {
        100
    } else {
        let m = (others as f64) * ((max_s.saturating_sub(min_s)) as f64 / max_s as f64);
        (100.0 * (1.0 - (-m).exp()) / m)
            .round()
            .clamp(1.0, 100.0) as u64
    };
    json!({
        "others": others,
        "window_h": window_h,
        "now_pct": now_pct,
        "wait_pct": wait_pct,
        "assumes": "Assumes that deposits keep coming as in the last 2 days, each from a different person, and that the outsider sees only amounts and times.",
    })
}

/// The report for `choices` (a JSON object: `flow`, override keys set to true, and optional
/// `anonymity_set`, `recent_others` and `wait_s`). `level: "private"` means that no choice adds a public link, not that
/// nobody can guess: `crowd` (claims) says how well times alone hide it.
pub fn report(choices: &Value) -> Result<Value, String> {
    if !choices.is_object() {
        return Err("choices must be a JSON object, for example {\"flow\":\"claim\"}".to_owned());
    }
    let flow = choices["flow"].as_str().unwrap_or("claim");
    if !matches!(flow, "deposit" | "claim" | "redeem") {
        return Err(format!("unknown flow \"{flow}\": deposit, claim or redeem"));
    }
    for (k, _) in choices.as_object().unwrap() {
        if !matches!(k.as_str(), "flow" | "anonymity_set" | "recent_others" | "wait_s" | "confirm_weaker") && !OVERRIDES.iter().any(|o| o.key == k) {
            return Err(format!("unknown choice \"{k}\""));
        }
    }
    let chosen: Vec<&Override> = OVERRIDES.iter().filter(|o| o.flows.contains(&flow) && choices[o.key] == true).collect();
    let available: Vec<Value> = OVERRIDES
        .iter()
        .filter(|o| o.flows.contains(&flow))
        .map(|o| json!({ "key": o.key, "title": o.title, "leaks": o.leaks, "who": o.who, "chosen": choices[o.key] == true, "needs_confirmation": true }))
        .collect();
    let severe = chosen.iter().any(|o| matches!(o.key, "public_account" | "reveal_recipient"));
    let level = if chosen.is_empty() { "private" } else if severe { "exposed" } else { "reduced" };
    let mut notes = Vec::new();
    if let Some(n) = choices["anonymity_set"].as_u64() {
        notes.push(if n == 0 {
            "No other deposits of this amount yet: anyone can tell that a claim of it is yours, whatever the proof hides.".to_owned()
        } else if n < 10 {
            format!("Only {} of this amount so far: an observer has very few to choose from.", crate::util::count(n, "other deposit", "other deposits"))
        } else {
            format!("{n} other deposits of this amount so far; the times can narrow it down.")
        });
    }
    // A proof hides the link; times can still give it away. How well depends on how many others moved the amount lately.
    let crowd = match choices["recent_others"].as_u64() {
        Some(n) if flow == "claim" => {
            let text = if choices["claim_early"] == true {
                "Claiming at once usually gives it away: the claim follows your deposit. Waiting for others to deposit first doesn't change that; a random wait does.".to_owned()
            } else if n == 0 {
                "Nobody else deposited this amount in the last 2 days, so your claim is easy to match even after the wait.".to_owned()
            } else {
                format!("Others made {} of this amount in the last 2 days. At best nobody can tell which of these {} is yours.", crate::util::count(n, "deposit", "deposits"), n + 1)
            };
            json!({
                "recent_others": n,
                "window_h": crate::delay::CLAIM_DELAY_MAX_S / 3_600,
                "small": n < 10,
                "text": text,
                "guess": guess(n),
            })
        }
        _ => Value::Null,
    };
    let headline = match level {
        "private" => "Nothing published links the two sides. Amount, token and times are visible and can hint at it.",
        "reduced" => "Less private. The choices below make you easier to match by timing or pattern.",
        _ => "Not private. The choices below link your Ethereum side to your Logos account.",
    };
    Ok(json!({
        "flow": flow,
        "level": level,
        "headline": headline,
        "privacy_delay": privacy_delay_view(flow, choices),
        "always_public": always_public(flow, choices),
        "stays_private": stays_private(flow, choices),
        "overrides": available,
        "weakened_by": chosen.iter().map(|o| json!({ "key": o.key, "title": o.title, "leaks": o.leaks, "who": o.who })).collect::<Vec<_>>(),
        "requires_confirmation": !chosen.is_empty(),
        "confirmed": choices["confirm_weaker"] == true,
        "notes": notes,
        "crowd": crowd,
        "on_chain_error_text": "If a claim is refused on chain, the only message anyone sees is \"claim refused\": it never says which deposit. The detailed reason shown here is worked out on this computer and is not sent.",
    }))
}

/// Refuses `choices` that weaken privacy without `confirm_weaker: true`, naming each leak.
pub fn require_confirmation(choices: &Value) -> Result<(), String> {
    let r = report(choices)?;
    if r["requires_confirmation"] == true && choices["confirm_weaker"] != true {
        let list: Vec<String> = r["weakened_by"].as_array().unwrap().iter().map(|o| format!("{}: {}", o["title"].as_str().unwrap(), o["leaks"].as_str().unwrap())).collect();
        return Err(format!("these choices weaken your privacy and need confirm_weaker: true. {}", list.join(" ")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_private_and_needs_nothing() {
        for flow in ["deposit", "claim", "redeem"] {
            let r = report(&json!({ "flow": flow })).unwrap();
            assert_eq!(r["level"], "private", "{flow}");
            assert_eq!(r["requires_confirmation"], false);
            assert!(r["weakened_by"].as_array().unwrap().is_empty());
            assert!(require_confirmation(&json!({ "flow": flow })).is_ok());
            // Amount, token and timing are always listed as public.
            let items: Vec<&str> = r["always_public"].as_array().unwrap().iter().map(|i| i["item"].as_str().unwrap()).collect();
            assert!(items.contains(&"Token and amount") && items.contains(&"Timing"), "{flow}: {items:?}");
        }
    }

    #[test]
    fn every_weakening_override_says_what_it_leaks_and_needs_confirmation() {
        for o in OVERRIDES.iter() {
            for flow in o.flows {
                let choices = json!({ "flow": flow, o.key: true });
                let r = report(&choices).unwrap();
                assert_ne!(r["level"], "private", "{}", o.key);
                assert_eq!(r["requires_confirmation"], true);
                let w = &r["weakened_by"][0];
                assert_eq!(w["key"], o.key);
                assert!(w["leaks"].as_str().unwrap().len() > 60, "{} explains itself", o.key);
                assert!(!w["who"].as_str().unwrap().is_empty());
                let refused = require_confirmation(&choices).unwrap_err();
                assert!(refused.contains("confirm_weaker") && refused.contains(o.title));
                let mut confirmed = choices.clone();
                confirmed["confirm_weaker"] = Value::from(true);
                assert!(require_confirmation(&confirmed).is_ok());
            }
        }
    }

    #[test]
    fn linking_choices_read_as_exposed() {
        assert_eq!(report(&json!({ "flow": "claim", "reveal_recipient": true })).unwrap()["level"], "exposed");
        assert_eq!(report(&json!({ "flow": "claim", "public_account": true })).unwrap()["level"], "exposed");
        assert_eq!(report(&json!({ "flow": "claim", "claim_early": true })).unwrap()["level"], "reduced");
    }

    #[test]
    fn an_override_of_another_flow_does_not_count_and_unknown_keys_are_refused() {
        assert_eq!(report(&json!({ "flow": "deposit", "self_relay": true })).unwrap()["level"], "private");
        assert!(report(&json!({ "flow": "claim", "reveal": true })).is_err());
        assert!(report(&json!({ "flow": "swap" })).is_err());
        assert!(report(&json!([])).is_err());
    }

    #[test]
    fn what_is_public_follows_the_choice() {
        let private = report(&json!({ "flow": "claim" })).unwrap().to_string();
        assert!(private.contains("one-time Logos address") && !private.contains("Who paid the claim's fee"));
        let named = report(&json!({ "flow": "claim", "reveal_recipient": true })).unwrap();
        let text = named.to_string();
        assert!(text.contains("named as the receiver") && !text.contains("one-time Logos address") && !text.contains("Who paid the claim's fee"));
        let public = report(&json!({ "flow": "claim", "public_account": true })).unwrap().to_string();
        assert!(public.contains("deposit's secret") && public.contains("public claim publishes"));
    }

    #[test]
    fn a_claim_says_how_well_the_times_hide_it_and_never_to_wait_for_others() {
        let text = |c: Value| report(&c).unwrap()["crowd"]["text"].as_str().unwrap().to_owned();
        assert!(text(json!({ "flow": "claim", "recent_others": 0 })).contains("easy to match even after the wait"));
        assert!(text(json!({ "flow": "claim", "recent_others": 1 })).contains("1 deposit of this amount in the last 2 days. At best nobody can tell which of these 2"));
        assert!(text(json!({ "flow": "claim", "recent_others": 50, "claim_early": true })).contains("usually gives it away"));
        assert_eq!(report(&json!({ "flow": "claim", "recent_others": 10 })).unwrap()["crowd"]["small"], false);
        assert_eq!(report(&json!({ "flow": "claim", "recent_others": 9 })).unwrap()["crowd"]["small"], true);
        assert!(report(&json!({ "flow": "deposit", "recent_others": 9 })).unwrap()["crowd"].is_null());
        for n in [0, 3, 40] {
            let r = report(&json!({ "flow": "claim", "anonymity_set": n, "recent_others": n })).unwrap();
            assert!(!r["notes"].to_string().contains("more deposits"), "{r}");
            assert!(!r["headline"].as_str().unwrap().starts_with("Private"), "{r}");
        }
    }

    #[test]
    fn a_small_anonymity_set_is_said_plainly() {
        let r = report(&json!({ "flow": "claim", "anonymity_set": 3 })).unwrap();
        assert!(r["notes"][0].as_str().unwrap().contains("Only 3 other deposits"));
        let r0 = report(&json!({ "flow": "claim", "anonymity_set": 0 })).unwrap();
        assert!(r0["notes"][0].as_str().unwrap().starts_with("No other deposits of this amount yet"));
        assert!(r["on_chain_error_text"].as_str().unwrap().contains("claim refused"));
    }

    #[test]
    fn privacy_indicator_shows_random_delay_on_by_default_and_weakened_on_claim_early() {
        for flow in ["claim", "redeem"] {
            let on = report(&json!({ "flow": flow })).unwrap();
            assert_eq!(on["privacy_delay"]["active"], true, "{flow}: {on}");
            assert_eq!(on["privacy_delay"]["status"], "on", "{flow}: {on}");
            assert!(
                on["privacy_delay"]["text"].as_str().unwrap().contains("Waiting a random time"),
                "{flow}: {on}"
            );
            assert!(
                on["stays_private"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|s| s.as_str().unwrap_or("").to_ascii_lowercase().contains("waiting a random time")),
                "{flow}: {on}"
            );

            let early = report(&json!({ "flow": flow, "claim_early": true })).unwrap();
            assert_eq!(early["level"], "reduced", "{flow}: {early}");
            assert_eq!(early["privacy_delay"]["active"], false, "{flow}: {early}");
            assert_eq!(early["privacy_delay"]["status"], "overridden", "{flow}: {early}");
            assert!(
                early["privacy_delay"]["text"].as_str().unwrap().contains("Timing links"),
                "{flow}: {early}"
            );
            assert_eq!(early["requires_confirmation"], true);
            assert_eq!(early["weakened_by"][0]["key"], "claim_early");
            assert!(
                early["weakened_by"][0]["leaks"].as_str().unwrap().contains("timing that links"),
                "{flow}: {early}"
            );
        }
    }

    #[test]
    fn guess_matches_expected_odds_and_report_crowd_omits_when_unknown() {
        let expected = [
            (0u64, 100u64, 100u64),
            (1, 99, 64),
            (2, 98, 44),
            (4, 96, 25),
            (10, 91, 10),
            (20, 83, 5),
            (60, 62, 2),
        ];
        for (others, want_now, want_wait) in expected {
            let g = guess(others);
            assert_eq!(g["others"], others, "{g}");
            assert_eq!(g["window_h"], crate::delay::CLAIM_DELAY_MAX_S / 3_600, "{g}");
            assert_eq!(g["now_pct"], want_now, "others={others}: {g}");
            assert_eq!(g["wait_pct"], want_wait, "others={others}: {g}");
            assert_eq!(
                g["assumes"],
                "Assumes that deposits keep coming as in the last 2 days, each from a different person, and that the outsider sees only amounts and times."
            );
            let r = report(&json!({ "flow": "claim", "recent_others": others })).unwrap();
            assert_eq!(r["crowd"]["guess"], g, "report crowd.guess for others={others}");
        }
        // Extreme count stays clamped within 1..=100.
        let huge = guess(1_000_000);
        assert_eq!(huge["now_pct"], 1);
        assert_eq!(huge["wait_pct"], 1);
        // Unknown count: no crowd and no guess numbers.
        assert!(report(&json!({ "flow": "claim" })).unwrap()["crowd"].is_null());
        assert!(report(&json!({ "flow": "claim", "recent_others": null })).unwrap()["crowd"].is_null());
        assert!(report(&json!({ "flow": "deposit", "recent_others": 4 })).unwrap()["crowd"].is_null());
    }
}
