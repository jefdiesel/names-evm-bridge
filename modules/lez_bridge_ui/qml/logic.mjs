// Pure helpers for the LEZ Bridge mini-app. No arithmetic on amounts happens here: the
// lez_bridge module returns every amount as decimal text already formatted (`*_text`), because
// values reach 1e18 and more. These functions only choose words, tones and shapes.

export function shortId(text) {
    var s = String(text || "")
    if (s.length <= 14) return s
    return s.slice(0, 6) + "…" + s.slice(-4)
}

export function durationText(secs) {
    var n = Number(secs)
    if (!n || n <= 0) return "none"
    var s = Math.floor(n)
    if (s < 90) return Math.max(1, s) + " s"
    if (s < 5400) return Math.round(s / 60) + " min"
    if (s < 172800) return Math.round(s / 3600) + " h"
    return Math.round(s / 86400) + " days"
}

// Elapsed time or age ("Read 1 s ago", "running for 1 s"): never returns "none" for 0 or
// slightly negative clock skew between the 1 s UI timer and a fresh module timestamp.
export function elapsedText(secs) {
    var s = Math.max(1, Math.floor(Number(secs) || 0))
    return durationText(s)
}

export function clockText(secs) {
    var s = Math.max(0, Math.floor(Number(secs) || 0))
    var m = Math.floor(s / 60), r = s % 60
    return m + ":" + (r < 10 ? "0" : "") + r
}

// The privacy indicator's three states. Colour is never the only signal: each has its own
// word and glyph shape.
export function privacyLook(level) {
    if (level === "private") return { tone: "ok", word: "Private", glyph: "shield-full" }   // ink
    if (level === "reduced") return { tone: "warn", word: "Less private", glyph: "shield-half" }
    if (level === "exposed") return { tone: "bad", word: "Not private", glyph: "shield-open" }
    return { tone: "muted", word: "Checking privacy…", glyph: "shield-half" }
}

export const STAGES = ["requested", "included", "finalized", "waiting", "claimable", "claimed"]

export function stageLook(stage) {
    switch (stage) {
    case "requested": return { tone: "muted", word: "Not sent yet" }
    case "included": return { tone: "ink", word: "On Ethereum" }
    case "finalized": return { tone: "ink", word: "Final on Ethereum" }
    case "waiting":
    case "anchored": return { tone: "ink", word: "Waiting privacy delay" }
    case "claimable": return { tone: "solid", word: "Ready to claim" }
    case "claimed": return { tone: "muted", word: "Claimed" }
    case "unknown": return { tone: "muted", word: "Status unknown" }
    }
    return { tone: "muted", word: String(stage || "unknown") }
}

export const PHASES = [
    { key: "fetch", word: "Fetch", hint: "Reads the deposit list, the storage proof and the anchor" },
    { key: "simulate", word: "Simulate", hint: "Runs the claim on this computer and checks it would pass" },
    { key: "prove", word: "Prove", hint: "Makes the zero-knowledge proof (the long part)" },
    { key: "submit", word: "Submit", hint: "Sends the proved transaction to the sequencer" },
    { key: "confirm", word: "Confirm", hint: "Waits for it to be included" }
]

// A Names Wallet job: the person approves in the Names app, then the wallet simulates again,
// proves on this computer, sends and waits for the block.
export const WALLET_PHASES = [
    { key: "approve", word: "Approve", hint: "Your Names app shows what it does and asks you" },
    { key: "simulate", word: "Check", hint: "Your wallet runs it again and stops if anything changed" },
    { key: "prove", word: "Prove", hint: "Your wallet makes the proof on this computer (the long part)" },
    { key: "submit", word: "Submit", hint: "Your wallet sends the proved transaction" },
    { key: "confirm", word: "Confirm", hint: "Waits for it to be included" }
]

// What the person must approve in the Names app before the bridge can go on (module `needs`).
export function needsTitle(needs) {
    switch (needs) {
    case "connect": return "Connect your Names Wallet"
    case "private_account": return "Give this app a private account"
    case "token_source": return "Approve the bridged tokens in your Names Wallet"
    case "secret": return "Approve this app's secrets in your Names Wallet"
    case "public_account": return "Give this app the account this deposit is for"
    case "programs": return "Approve the bridge's programs in your Names Wallet"
    case "network": return "Switch your Names Wallet to LEZ 0.4"
    case "uncertain": return "Look in your Names app first"
    }
    return "Approve in the Names app"
}

// What a Names Wallet failure the module passed on means (module wallet.rs BUSY_TEXT,
// NO_ANSWER_TEXT, UNREACHABLE_TEXT): busy is "ask again shortly", never "install the Names app".
export function walletProblem(text) {
    var s = String(text || "")
    if (/Names Wallet is busy/i.test(s)) return "busy"
    if (/Names Wallet didn't answer/i.test(s)) return "no_answer"
    if (/Names Wallet isn't reachable/i.test(s)) return "unreachable"
    return ""
}
export function walletProblemTitle(text) {
    switch (walletProblem(text)) {
    case "busy": return "Your Names Wallet is busy"
    case "no_answer": return "Your Names Wallet didn't answer"
    case "unreachable": return "Your Names Wallet isn't reachable"
    }
    return "The bridge app could not do that"
}
// The line under a claim's "Send to my Names Wallet" while the wallet can't say yet whether it is
// connected (relayed.rs relay_wallet_view `needs`).
export function walletCheckNote(needs) {
    switch (needs) {
    case "wallet": return "The Names Wallet is not answering here: install the Names app (0.17 or later) and open it, then send this."
    case "busy": return "Your Names Wallet is busy right now (another call is running in it). You can send this; it is asked again when you do."
    case "no_answer": return "Your Names Wallet didn't answer in time. You can send this; it is asked again when you do."
    }
    return ""
}

// A Names Wallet request's state, in words.
export function requestWords(state) {
    switch (state) {
    case "pending": return "Waiting for you in the Names app"
    case "approved": case "done": return "Approved"
    case "rejected": return "You rejected it in the Names app"
    case "expired": return "Nobody answered it within 10 minutes"
    case "cancelled": return "Cancelled"
    }
    return ""
}

export function phaseIndex(phase) {
    if (phase === "done") return PHASES.length
    for (var i = 0; i < PHASES.length; i++) if (PHASES[i].key === phase) return i
    return 0
}

// Share of the estimate used so far, for a bar labelled as an estimate. Never shows full
// until the job says it finished.
export function estimateFraction(elapsed, estimate) {
    var e = Number(estimate) || 0
    if (e <= 0) return 0
    return Math.max(0, Math.min(0.97, (Number(elapsed) || 0) / e))
}

export function jobLook(state) {
    switch (state) {
    case "running": return { tone: "accent", word: "Running" }
    case "paused": return { tone: "warn", word: "Paused" }
    case "done": return { tone: "solid", word: "Finished" }
    case "failed": return { tone: "bad", word: "Stopped with an error" }
    case "cancelled": return { tone: "muted", word: "Cancelled" }
    case "unknown": return { tone: "warn", word: "Outcome unknown" }
    }
    return { tone: "muted", word: String(state || "") }
}

// Titles for the CLI's error codes (CLI-CONTRACT.md §1, RFP-022 Usability #8). The message
// below the title is the local diagnosis, which never leaves this computer.
export function errorTitle(code) {
    var t = {
        cfg_mismatch: "This deposit is for another bridge",
        token_not_registered: "Token not supported",
        minting_frozen: "Claims are paused",
        minting_frozen_token: "Claims of this token are paused",
        burning_frozen: "Redemptions of this token are paused",
        bad_denomination: "Not a valid amount",
        wrong_amount: "Not a valid amount",
        wrong_leaf: "The deposit does not match",
        proof_invalid: "The proof did not verify",
        root_not_attested: "Not final enough yet",
        anchor_not_finalized: "Not final enough yet",
        already_claimed: "Already claimed",
        already_burned: "Already burned",
        float_empty: "The bridge's fee float is empty",
        not_loopback: "Sequencer not allowed",
        wallet_missing: "No wallet",
        reverted: "Included, then refused",
        cap_exceeded: "Over the bridge's limit",
        cli_error: "The bridge program stopped",
        job_error: "The job stopped",
        wallet_check: "Your Names Wallet stopped this call",
        wallet_failed: "Your Names Wallet could not finish it",
        wallet_rejected: "Nothing was sent"
    }
    return t[code] || "Something went wrong"
}

export function capTone(pct) {
    var p = Number(pct)
    if (isNaN(p)) return "muted"
    if (p >= 90) return "bad"
    if (p >= 70) return "warn"
    return "ok"
}

export function capWidth(pct) {
    var p = Number(pct)
    if (isNaN(p) || p <= 0) return 0
    return Math.max(0.01, Math.min(1, p / 100))
}

// A quick shape check while typing; the module does the checksum.
export function ethAddressProblem(text) {
    var s = String(text || "").trim()
    if (s === "") return ""
    if (!/^0x[0-9a-fA-F]*$/.test(s)) return "An Ethereum address starts with 0x, then hex digits."
    if (s.length < 42) return "Too short: an address has 40 hex digits after 0x."
    if (s.length > 42) return "Too long: an address has 40 hex digits after 0x."
    return ""
}

export function amountProblem(text, decimals) {
    var s = String(text || "").replace(/[, _]/g, "").trim()
    if (s === "") return ""
    if (!/^\d*\.?\d*$/.test(s) || s === ".") return "Use digits, with one decimal point."
    var frac = s.indexOf(".") >= 0 ? s.split(".")[1].length : 0
    if (frac > decimals) return "This token has " + decimals + " decimals."
    return ""
}

// The privacy_report choice object for a set of chosen overrides.
export function choices(flow, chosen, confirmed) {
    var c = { flow: flow }
    for (var k in chosen) {
        if (k === "anonymity_set" && typeof chosen[k] === "number") c[k] = chosen[k]
        else if (chosen[k]) c[k] = true
    }
    if (confirmed) c.confirm_weaker = true
    return c
}

export function freezeWord(frozen) {
    if (frozen === true) return "Frozen"
    if (frozen === false) return "Open"
    return "Unknown"
}

export function plural(n, one, many) {
    return n + " " + (Number(n) === 1 ? one : many)
}

export function dateText(epochSecs) {
    var n = Number(epochSecs)
    if (!n) return ""
    var d = new Date(n * 1000)
    var mm = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
    var hh = d.getUTCHours(), mi = d.getUTCMinutes()
    return d.getUTCDate() + " " + mm[d.getUTCMonth()] + " " + (hh < 10 ? "0" : "") + hh + ":" + (mi < 10 ? "0" : "") + mi + " UTC"
}

export function untilText(epochSecs, nowSecs) {
    var d = Number(epochSecs) - Number(nowSecs)
    if (!(d > 0)) return "now"
    return "in " + durationText(d)
}

// The reply text of a module call: {success, value, error}; anything else is a broken module.
// A module reply as Basecamp hands it to QML. Since Basecamp 0.3.2 the bridge serialises every
// result as JSON (LogosQmlBridge::serializeResultForTesting, logos-view-module-runtime), so this
// module's own JSON text arrives as a JSON string literal: parse up to twice (as names_ui does).
// The bridge's own failures are an object with `error` and no `success`: say which.
export function unwrap(reply) {
    if (reply === undefined || reply === null || String(reply) === "") return { ok: false, error: "The lez_bridge module gave no answer; it may still be starting. Try again." }
    var r = reply
    for (var depth = 0; depth < 2 && typeof r === "string"; depth++) {
        try { r = JSON.parse(r) } catch (e) { return { ok: false, error: "The lez_bridge module answered something that isn't JSON." } }
    }
    if (r && typeof r === "object" && "success" in r) {
        if (r.success) return { ok: true, value: r.value, fixture: !!r.fixture }
        // The module's own busy answer (its dispatch, scaffold_patch.rs): not taken, ask again.
        if (r.busy === true) return { ok: false, transient: true, busy: true, error: String(r.error || "The LEZ Bridge is busy; ask again in a moment.") }
        return { ok: false, error: String(r.error || "The module did not say why.") }
    }
    var said = r && typeof r === "object" ? String(r.error || "") + (r.message ? ": " + r.message : "") : String(r)
    if (/timeout/i.test(said)) return { ok: false, error: "The lez_bridge module is still working on an earlier request (or starting). Try again in a moment." }
    if (/method not found|unknown_method/i.test(said)) return { ok: false, error: "The lez_bridge module is older than this app: install the matching lez_bridge package. (" + said + ")" }
    if (/not connected|unavailable|not available|crashed|not reachable|waiting for replica/i.test(said)) return { ok: false, transient: true, error: "The lez_bridge module is restarting or not running; this app reconnects by itself. If it stays like this, close and reopen the app. (" + said + ")" }
    return { ok: false, error: "The lez_bridge module is missing or too old. Install it from the Package Manager." + (said ? " (" + said.slice(0, 200) + ")" : "") }
}

// Thousands separators for a whole number given as text (no arithmetic: values can exceed
// what a JavaScript number holds exactly).
export function group(text) {
    var s = String(text === undefined || text === null ? "" : text)
    if (!/^\d+$/.test(s)) return s
    return s.replace(/\B(?=(\d{3})+(?!\d))/g, ",")
}

export function capitalized(text) {
    var s = String(text || "")
    return s.charAt(0).toUpperCase() + s.slice(1)
}

// Megabytes as gigabytes the way the measurements are quoted (9,403 MB = 9.4 GB).
export function gb(mb) {
    var n = Number(mb) || 0
    return (n / 1000).toFixed(1) + " GB"
}

export const CLAIM_DELAY_WHY = "Waiting a random time hides which deposit is yours among others of the same amount."
export const RELEASE_DELAY_WHY = "Waiting a random time hides which exit is yours among others of the same amount."

// What causes each privacy override, and what undoes it, for the indicator's headline.
export const CAUSES = {
    reveal_recipient: ["you mint to your own account by name", "choose the one-time address", "minting to my own account by name"],
    claim_early: ["you skip the random privacy delay (timing links the claim to the deposit)", "choose Wait", "skipping the random privacy delay (timing links the claim to the deposit)"],
    public_account: ["the LEZ account is public", "choose a private account", "using a public account"],
    all_at_once: ["every piece goes at once", "spread the pieces out", "sending every piece at once"],
    odd_amount: ["you keep an amount that is not a denomination", "bridge whole denominations", "keeping an odd amount"],
    self_relay: ["you submit the release yourself", "choose a relayer", "submitting the release myself"],
    known_recipient: ["the recipient address is linked to you", "use a fresh address", "a recipient linked to me"]
}

export function privacyDelayText(report) {
    if (!report || !report.privacy_delay || !report.privacy_delay.text) return ""
    return String(report.privacy_delay.text)
}

export function claimReadyAt(plan) {
    if (!plan) return 0
    if (plan.claim_after) return Number(plan.claim_after) || 0
    if (plan.claim_delay && plan.claim_delay.ready_at) return Number(plan.claim_delay.ready_at) || 0
    if (plan.deposit && plan.deposit.claim_after) return Number(plan.deposit.claim_after) || 0
    return 0
}

export function claimDelayWaitDetail(plan, nowSecs) {
    var ready = claimReadyAt(plan)
    var why = (plan && plan.claim_delay && plan.claim_delay.why) ? String(plan.claim_delay.why) : CLAIM_DELAY_WHY
    var when = ""
    if (ready > 0) {
        if (nowSecs !== undefined && nowSecs !== null && Number(nowSecs) > 0) {
            when = capitalized(untilText(ready, nowSecs)) + " (" + dateText(ready) + "). "
        } else {
            when = "Ready at " + dateText(ready) + ". "
        }
    }
    return when + why
}

export function claimEarlyConfirmText() {
    return "I accept that skipping the random privacy delay leaks timing that links this claim to my deposit."
}

export function relayedClaimOptions(check, claimEarlyNow, confirmed, afterUncertain) {
    var opts = {}
    if (afterUncertain) opts.after_uncertain = true
    var waiting = !!(check && check.ok && check.claim_early && !(check.claim_delay && check.claim_delay.override_recorded))
    if (waiting && claimEarlyNow && confirmed) {
        opts.claim_early = true
        opts.confirm_weaker = true
    }
    return opts
}

// "I accept that …": the chosen overrides as noun phrases.
export function acceptText(report, what) {
    var w = report && report.weakened_by ? report.weakened_by : []
    var parts = []
    for (var i = 0; i < w.length; i++) parts.push(CAUSES[w[i].key] ? CAUSES[w[i].key][2] : w[i].title.toLowerCase())
    return "I accept that " + parts.join(" and ") + " makes " + what + " easier to link to me."
}

// The indicator's sentence: what it is, and for anything weaker, why and how to undo it.
export function privacyHeadline(report) {
    if (!report) return "Checking what this would make public…"
    if (report.level === "private")
        return "Nothing published links the two sides. Amount, token and timing are visible."
    var why = [], undo = []
    var w = report.weakened_by || []
    for (var i = 0; i < w.length; i++) {
        var c = CAUSES[w[i].key]
        if (c) { why.push(c[0]); undo.push(c[1]) }
    }
    if (why.length === 0) return report.headline || ""
    return "Because " + why.join(" and ") + ". To make it private, " + undo.join(" and ") + "."
}

// Plain advice for an error code; the CLI's own words are shown under it as details.
export function errorAdvice(code) {
    var t = {
        already_claimed: "This deposit was claimed already. Nothing was sent.",
        already_burned: "This exit commitment was already burned. Nothing was proposed.",
        anchor_not_finalized: "The attestation on LEZ has not reached this deposit yet. It becomes claimable after the next attestation update.",
        root_not_attested: "The deposit is not attested on LEZ yet. Try again after the next attestation update.",
        minting_frozen: "The bridge's admin has paused claims for every token. Your deposit stays claimable; try again once claims reopen.",
        minting_frozen_token: "The bridge's admin has paused claims of this token. Your deposit stays claimable; try again once claims reopen.",
        burning_frozen: "Redemptions of this token are paused. Nothing was burned.",
        wrong_leaf: "This computer's record of the deposit does not match the vault. Nothing was sent.",
        cfg_mismatch: "This deposit was made for another bridge deployment. Switch the deployment in Settings.",
        float_empty: "The bridge's fee float cannot sponsor another claim right now. Nothing was proven or sent.",
        proof_invalid: "The Ethereum proof for this deposit did not check out. Nothing was sent.",
        token_not_registered: "This token is not supported by this bridge.",
        bad_denomination: "That is not one of the amounts this token moves in.",
        wrong_amount: "That is not one of the amounts this token moves in.",
        reverted: "The transaction was included and then refused, because something changed after it was checked. Check your holdings before trying again."
    }
    return t[code] || ""
}

// Call data as a function selector and 32-byte words, one per line, for checking by eye.
export function calldataLines(hex) {
    var h = String(hex || "").replace(/^0x/, "")
    if (h.length < 8) return h
    var out = ["0x" + h.slice(0, 8) + "  (function)"]
    for (var i = 8; i < h.length; i += 64) out.push(h.slice(i, i + 64))
    return out.join("\n")
}

// ── Claim a deposit (a claim file, into a public account; relayed) ──────

// The words every relayed-claim screen uses.
export const RELAY_WORDING = "The wallet signs the claim; the bridge's relay sends it and pays the fee."

// The steps of a relayed claim (module relayed.rs PHASES).
export const RELAY_PHASES = [
    { key: "approve", word: "Approve", hint: "Your Names app shows the call your wallet built; your wallet signs it" },
    { key: "relay", word: "Relay", hint: "The bridge's relay checks it, sends it and pays the fee" },
    { key: "confirm", word: "Confirm", hint: "Waits for its block on the bridge test network" }
]

// Titles for the relayed claim's codes (module relayed.rs): specific, never "official".
export function relayErrorTitle(code) {
    var t = {
        bad_file: "That is not a usable claim file",
        private_account: "This deposit is for a private account",
        other_chain: "This deposit is on another chain",
        other_vault: "This deposit went to another vault",
        cfg_mismatch: "This deposit is for another bridge",
        token_not_registered: "Token not supported",
        bad_denomination: "Not a valid amount",
        wrong_amount: "Not a valid amount",
        wrong_leaf: "The claim file's leaf does not match",
        not_in_vault: "No such deposit in the vault",
        not_final: "Not final on Sepolia yet",
        root_not_attested: "Not recorded on the bridge test network yet",
        already_claimed: "Already claimed",
        minting_frozen: "Claims are paused",
        minting_frozen_token: "Claims of this token are paused",
        leaves_mismatch: "The vault's deposits don't add up here",
        no_bridge: "No bridge on this network",
        wrong_chain: "This bridge belongs to another network",
        bridge_unreadable: "The bridge's settings can't be read",
        bad_config: "This app's bridge settings are out of date",
        no_relay: "No claim relay for this bridge",
        relay_cap: "The relay's limit is reached",
        relay_funds: "The relay is out of funds",
        relay_once: "The relay already sent this claim",
        relay_refused: "The relay refused the claim",
        relay_busy: "The relay is busy",
        wallet_no_answer: "Your Names Wallet didn't answer",
        no_deposit: "No such deposit on this computer",
        relay_unavailable: "The relay is not answering",
        rate_limited: "Too many requests just now",
        unreachable: "The bridge test network can't be reached",
        eth_unreachable: "Sepolia can't be read",
        wrong_account: "Wrong account",
        busy: "The relay was busy",
        landed_or_used: "Your account was used since you approved",
        reverted: "Included, then refused",
        wallet_failed: "Your Names Wallet could not finish it",
        wallet_rejected: "Nothing was sent"
    }
    return t[code] || "Something went wrong"
}

// Whether a code is worth trying again later as it is (time fixes it), for the button.
export function relayRetryable(code) {
    return ["not_final", "root_not_attested", "unreachable", "eth_unreachable", "rate_limited", "relay_busy", "relay_unavailable", "relay_cap", "relay_funds", "minting_frozen", "minting_frozen_token"].indexOf(code) >= 0
}

// What the person gave: a claim file's text, a path, or nothing usable yet.
export function claimSource(text) {
    var t = String(text || "").trim()
    if (t === "") return { kind: "empty", problem: "" }
    if (t.charAt(0) === "{") return t.indexOf("logos-bridge-claim") >= 0 ? { kind: "json", problem: "" } : { kind: "json", problem: "This JSON is not a bridge claim file (no \"logos-bridge-claim\" format)." }
    if (t.indexOf("file://") === 0 || t.charAt(0) === "/") return { kind: "path", problem: "" }
    return { kind: "other", problem: "Paste the whole claim file (it starts with {), or choose the file." }
}

// The network label rule: "LEZ 0.4 · bridge test network", never "official".
export function networkLabel(text) {
    var t = String(text || "").trim()
    if (t === "" || /official/i.test(t)) return "LEZ 0.4 · bridge test network"
    return t
}

// Reads the app may send again by itself when the module host was restarting (never anything that
// proposes, signs or sends).
export const RETRY_SAFE = ["config", "registry", "deposits", "holdings", "jobs", "job", "accounts", "exits", "admin_status", "admin_eth_plan", "admin_eth_pending", "wallet_status",
    "wallet_request", "wallet_request_now", "privacy_report", "relayed_claim_check", "relayed_claim_check_with", "relayed_claim_status", "relayed_claims", "claim_plan", "plan_deposit", "plan_redeem", "lez_blocks_status", "eth_module_status"]

// Module call used to check a pending Names Wallet request: the 2.5 s timer poll keeps any
// unreachable cooldown intact, while the person's "Check now" button clears it and asks again.
export function walletRequestMethod(manual) {
    return manual ? "wallet_request_now" : "wallet_request"
}

// An Ethereum RPC that rate-limits (HTTP 429) is a wait, not an error.
export function isBusy(text) {
    return /\b429\b|too many requests|rate.?limit|is busy/i.test(String(text || ""))
}

// Pick the QR matrix and summary fields from a deposit request reply (desk deployments set
// `qr: null` and put the scannable link in `request_qr`).
export function depositRequestView(req) {
    if (!req) return { qr: null, code: "", compare: "", fee: "" }
    return {
        qr: req.qr || req.request_qr || null,
        code: req.request ? String(req.request) : "",
        compare: req.compare && req.compare.words_text ? String(req.compare.words_text) : "",
        fee: req.bridge_fee ? String(req.bridge_fee.text || req.bridge_fee.error || "") : ""
    }
}

// Plain status of the Names Wallet bridged-token source for Settings (never says "Waiting for
// your approval" unless a request was actually proposed).
export function tokenSourceStatus(ws) {
    if (!ws) return "Asking…"
    if (ws.problem) return "Not checked (Names Wallet unavailable)"
    if (!ws.connected) return "Not proposed yet (connect your Names Wallet first)"
    var ts = ws.token_source
    if (!ts) return "Not proposed yet"
    if (ts.accepted) return "Listed in your wallet"
    if (ts.problem) return "Could not propose: " + ts.problem
    if (ts.request && ts.request.request) return "Waiting for your approval in the Names app"
    return "Not proposed yet"
}

// Heading for the Exits and release screen, chosen from the vault's release kind and capability.
export function exitsHeading(vault) {
    if (!vault) return "Releasing on Ethereum is not possible yet"
    if (vault.release_kind === "operator") return "Releases on this vault are signed by the bridge operator"
    if (vault.exits_possible) return vault.release_kind === "proof" ? "Releases are checked by proof on Ethereum" : "Releases are enabled on Ethereum"
    if (vault.release_note) return "This deployment cannot release on Ethereum"
    return "Releasing on Ethereum is not possible yet"
}

// Default amount for Deposit / Redeem: the token's smallest denomination.
export function defaultAmountFor(token) {
    if (!token || !token.denoms || !token.denoms.length) return ""
    return String(token.denoms[0].text || "")
}

// Whether Holdings should show the "No wrapped tokens in this wallet" empty state.
// Never in Names Wallet mode (tokens live in the Names app) and never while reading.
export function showHoldingsEmpty(holdings) {
    if (!holdings || holdings.reading || holdings.wallet === "names") return false
    return Array.isArray(holdings.accounts) && holdings.accounts.length === 0
}

// Return the newest running relayed-claim job from `relayed_claims()`, or null.
export function newestRunningRelayedClaim(list) {
    var jobs = Array.isArray(list) ? list : (list && Array.isArray(list.jobs) ? list.jobs : [])
    for (var i = 0; i < jobs.length; i++) {
        if (jobs[i] && jobs[i].state === "running") return jobs[i]
    }
    return null
}

// Headline for a finished relayed claim; never prints "block null".
export function relayedClaimResultHeading(result, net) {
    if (!result) return ""
    if (result.block !== null && result.block !== undefined && result.block !== "") {
        return "✓  Claimed in block " + result.block + " on " + net
    }
    return "✓  Claimed on " + net + " (transaction not known)"
}

// Progress line while the module is scanning a vault's Deposit logs across calls.
export function depositsReadingText(reading) {
    if (!reading) return ""
    if (typeof reading.scanned === "number" && typeof reading.total === "number") {
        return "Reading the vault's deposits: " + group(reading.scanned) + " of " + group(reading.total) + " blocks"
    }
    return String(reading.message || "Reading the vault's deposits…")
}

// Progress line while the module is syncing the bridge's LEZ blocks for a redemption.
export function redeemReadingText(reading) {
    if (!reading) return ""
    if (reading.waiting && reading.waiting.reason === "rate_limited") {
        var secs = Math.max(1, Math.ceil(Number(reading.waiting.seconds) || 0))
        return "The chain asked us to slow down. Reading again in " + secs + " s."
    }
    if (reading.waiting && reading.waiting.reason === "retrying") {
        if (reading.waiting.note) return String(reading.waiting.note)
        var rsecs = Math.max(1, Math.ceil(Number(reading.waiting.seconds) || 0))
        return "The LEZ endpoint is slow; trying again in " + rsecs + " s"
    }
    if (reading.note) return String(reading.note)
    if (reading.message) return String(reading.message)
    if (typeof reading.scanned === "number" && typeof reading.total === "number") {
        return "Reading the bridge's LEZ blocks: " + group(reading.scanned) + " of " + group(reading.total) + " blocks"
    }
    return "Reading the bridge's LEZ blocks…"
}

// Background LEZ bridge-blocks scan status (`lez_blocks_status()`) on the Redeem screen.
export function shouldPollBlocks(status) {
    return !!(status && status.state === "reading")
}

export function showBlocksBox(status) {
    return !!(status && (status.state === "reading" || status.state === "error"))
}

export function blocksStatusTitle(status) {
    if (!status) return ""
    if (status.state === "error") return "Could not read the bridge's LEZ blocks"
    if (status.state === "reading") return "Reading the bridge's LEZ blocks"
    return ""
}

export function blocksStatusMessage(status) {
    if (!status) return ""
    if (status.state === "reading") {
        if (status.note && (!status.progress || !status.progress.waiting || status.progress.waiting.reason !== "rate_limited")) {
            return String(status.note)
        }
        return redeemReadingText(status.progress)
    }
    if (status.state === "error") return String(status.error || "Could not read the bridge's LEZ blocks.")
    return ""
}

// Extract vault-log scan progress from any module reply that paused mid-scan.
// Never treats a mid-scan reply as a failure or refusal.
export function readingProgress(reply) {
    if (!reply || typeof reply !== "object" || !reply.reading || typeof reply.reading !== "object") return null
    return reply.reading
}

export function claimPlanError(plan) {
    if (!plan || plan.ok || readingProgress(plan)) return null
    return plan.error || null
}

export function relayedCheckError(check) {
    if (!check || check.ok || readingProgress(check)) return null
    return check.error || null
}

// Whether Holdings should issue a poll call (never overlaps an in-flight call).
export function canStartHoldingsPoll(inFlight) {
    return !inFlight
}

// Whether a stored deposit belongs to a bridge deployment other than the active one.
export function isOtherBridgeDeposit(d) {
    return !!(d && d.deployment && d.deployment.current === false)
}

export function otherBridgeReason(d) {
    if (!isOtherBridgeDeposit(d)) return ""
    var label = d.deployment.label || d.deployment.id || "another bridge"
    return "made on " + label + "; can be claimed after switching to " + label + " in Settings"
}

export function depositCardSubtitle(d) {
    if (!d) return ""
    var base = "To " + shortId(d.account) + ", a " + d.account_kind + " account."
    if (isOtherBridgeDeposit(d)) {
        return base + " " + capitalized(otherBridgeReason(d)) + "."
    }
    if (d.light_client && d.light_client.checked === false) {
        return base + " Light client head not checked (" + (d.light_client.reason || "the light client could not be read") + ")."
    }
    if (d.light_client && d.light_client.checked === true && d.light_client.waiting_for_block) {
        return base + " Light client is at Ethereum block " + group(d.light_client.anchor_block) + "; waiting to pass block " + group(d.light_client.waiting_for_block) + "."
    }
    if (d.leaf_index !== undefined && d.leaf_index !== null) {
        var scope = d.has_attestation === false ? " of this amount finalized, yours included." : " of this amount under the anchor, yours included."
        return base + " " + capitalized(plural(d.anonymity_set, "deposit", "deposits")) + scope
    }
    return base
}

export function depositPlanClaimWhy(d) {
    if (!d) return "not final enough yet"
    if (d.stage === "claimed") return "already claimed"
    if (isOtherBridgeDeposit(d)) return otherBridgeReason(d)
    if (d.stage === "requested") return "send the deposit on Ethereum first"
    if (d.has_attestation === false) return "private claims need a bridge with an Ethereum attestation"
    if (d.light_client && d.light_client.waiting_for_block) {
        if (d.light_client.checked) {
            return "waiting for the light client to pass Ethereum block " + group(d.light_client.waiting_for_block) + " (now at block " + group(d.light_client.anchor_block) + "; it updates about every 4 h)"
        }
        return "waiting for the light client to pass Ethereum block " + group(d.light_client.waiting_for_block) + " (it updates about every 4 h; " + (d.light_client.reason || "the light client could not be read") + ")"
    }
    return "not final enough yet"
}

export function depositOverviewSub(d) {
    if (!d) return ""
    if (d.stage === "waiting" || d.stage === "anchored") return d.claim_after ? "Waiting random privacy delay until " + dateText(d.claim_after) : "Waiting random privacy delay"
    if (d.stage === "requested") return "Send it from an Ethereum wallet"
    if (d.stage === "claimed") return "In your holdings"
    if (d.stage === "claimable") return "The random privacy delay has passed"
    if (d.stage === "finalized" && d.light_client && d.stage_text) {
        return capitalized(String(d.stage_text).replace(/^Final on Ethereum;\s*/i, ""))
    }
    if (d.stage === "unknown") return String(d.error || d.stage_text || "")
    return ""
}

export function attestationTile(registry) {
    if (registry && registry.attestation) {
        var updater = registry.attestation.updater || "Newer ones wait for the next update."
        return {
            t: "Ethereum attestation",
            big: registry.attestation.anchor_age_text ? String(registry.attestation.anchor_age_text) : "—",
            unit: "old",
            sub: "Covers deposits up to block " + group(registry.attestation.anchor_block) + ". " + updater
        }
    }
    if (registry && registry.attestation_status && registry.attestation_status.checked === false) {
        var why = registry.attestation_status.reason || "the light client could not be read"
        return {
            t: "Ethereum light client",
            big: "—",
            unit: "",
            sub: capitalized(why) + ". It updates about every 4 h."
        }
    }
    return { t: "Ethereum attestation", big: "—", unit: "old", sub: "Not read" }
}

export function showDepositTimeline(d) {
    return !!(d && !isOtherBridgeDeposit(d) && d.timeline && d.timeline.length > 0)
}

// Withdrawal stage chip on the Exits screen. Committee-route (`L1SigGate`) exits carry
// `update_status`; v2–v5 exits (and recorded committee exits) keep the exact existing words.
export function exitStageLook(exit, nowSecs) {
    if (!exit) return { tone: "muted", word: "Planned" }
    var u = exit.update_status
    if (exit.stage === "burned" && u && u.stage && u.stage !== "recorded") {
        if (u.stage === "finalizable") return { tone: "ink", word: "Wait over" }
        if (u.stage === "pending") {
            if (nowSecs !== undefined && nowSecs !== null && Number(nowSecs) > 0 && u.finalize_at && Number(nowSecs) >= Number(u.finalize_at))
                return { tone: "ink", word: "Wait over" }
            return { tone: "ink", word: "In a bridge update" }
        }
        if (u.stage === "waiting") return { tone: "muted", word: "Waiting for update" }
    }
    if (exit.stage === "burned") return { tone: "solid", word: "Burned" }
    if (exit.stage === "simulated") return { tone: "muted", word: "Dry run only" }
    if (exit.stage === "proposed") return { tone: "accent", word: "Waiting in your wallet" }
    return { tone: "muted", word: "Planned" }
}

// Withdrawal status line on an Exit card. For v2–v5 (no `update_status`) or recorded exits
// (`checkpointTipId >= burn_block`), this keeps today's release note unchanged.
export function exitStatusText(exit, nowSecs) {
    if (!exit) return ""
    var u = exit.update_status
    if (exit.stage === "burned" && u && u.stage && u.stage !== "recorded") {
        if (u.stage === "pending" && nowSecs !== undefined && nowSecs !== null && Number(nowSecs) > 0 && u.finalize_at) {
            var rem = Number(u.finalize_at) - Number(nowSecs)
            if (rem <= 0) return "In a bridge update; its wait is over, and it applies when the bridge operator finalizes it on Ethereum."
            return "In a bridge update; final on Ethereum in " + durationText(rem) + "."
        }
        if (u.text) return String(u.text)
    }
    if (exit.release_delay && exit.release_delay.waiting && !exit.release_delay.override_recorded && exit.release_delay.ready_at) {
        var atText = dateText(exit.release_delay.ready_at)
        var inText = (nowSecs !== undefined && nowSecs !== null && Number(nowSecs) > 0) ? " (" + untilText(exit.release_delay.ready_at, nowSecs) + ")" : ""
        return "Waiting random privacy delay until " + atText + inText + ". " + (exit.release_delay.why || RELEASE_DELAY_WHY)
    }
    if (!exit.release) return ""
    return exit.release.vault_note ? String(exit.release.vault_note) : String(exit.release.reason || "")
}

// Calm heading for a committee-route gate dispute/halt notice (never an error box).
export function committeeGateNoticeTitle(gate) {
    if (!gate || !gate.notice) return ""
    if (gate.halted) return "Bridge updates have stopped"
    if (gate.dispute) return "Bridge updates are paused"
    return "Bridge updates"
}

// One-time recipient description on the Claim card: shows the shortened blinded address when
// present, and keeps a null fallback for older plans that lack `recipient`.
export function claimOneTimeDetail(claimPlan, claimFor) {
    var rec = claimPlan && claimPlan.recipient ? shortId(claimPlan.recipient) : ""
    var target = rec !== "" ? rec : "a one-time address"
    var acct = claimFor && claimFor.account ? shortId(claimFor.account) : ""
    return "The mint goes to " + target + ", used once and never again. Your account " + acct + " receives the tokens inside the proof without being named."
}

// Top-level claim error code: CLI mode uses "cli_error"; Names Wallet mode builds claims natively
// and never attributes errors to the developer CLI program.
export function claimErrorCode(namesWallet) {
    return namesWallet ? "" : "cli_error"
}

// Automatic retry schedule for a partial registry answer whose problems are all transient
// (e.g. Cloudflare 530 or a timeout): 10 s first, then 30 s, at most 5 times in a row.
// Given the registry answer and how many automatic retries have run so far, returns the
// wait in milliseconds, or null to stop / not retry.
export const REGISTRY_PARTIAL_MAX_RETRIES = 5
export function registryPartialRetryMs(registry, count) {
    if (!registry || registry.partial !== true || registry.problems_transient !== true) return null
    var n = Math.floor(Number(count) || 0)
    if (n < 0) n = 0
    if (n >= REGISTRY_PARTIAL_MAX_RETRIES) return null
    return n === 0 ? 10000 : 30000
}

// Lines shown inside the Overview's partial-registry banner (`bridge.home.partial`):
// on a transient network outage with a plain `status_note`, show that plain note instead of raw
// transport/HTTP error strings; otherwise show the registry's `problems` list.
export function registryPartialLines(registry) {
    if (!registry) return []
    if (registry.problems_transient === true && registry.status_note) {
        return [String(registry.status_note)]
    }
    return Array.isArray(registry.problems) ? registry.problems : []
}

// Methods re-read after Settings switches the Ethereum source ("rpc" <-> "logos_module") so
// Overview, Deposits, Exits, and Admin immediately show registry, vault, and gate data from the
// newly selected source.
export function ethSourceReloadMethods(source, adminOpen) {
    var methods = ["config"]
    if (source === "logos_module") methods.push("eth_module_status")
    methods.push("registry", "deposits", "exits")
    if (adminOpen) methods.push("admin_status", "admin_eth_pending")
    return methods
}

// Extra status line for the Overview's partial-registry banner while a transient failure is
// being retried automatically ("Trying again in N s." / "Trying again…"), or "" otherwise.
export function registryPartialRetryText(registry, loading, retryAtMs, nowMs) {
    if (!registry || registry.partial !== true || registry.problems_transient !== true) return ""
    if (loading) return "Trying again…"
    var at = Number(retryAtMs) || 0
    if (at <= 0) return ""
    var secs = Math.max(1, Math.ceil((at - (Number(nowMs) || 0)) / 1000))
    return "Trying again in " + secs + " s."
}

// ── Ethereum vault admin (admin_eth_plan & admin_eth_pending) ───────────

export const ETH_ADMIN_GROUPS = [
    {
        key: "registry",
        title: "Token registry",
        ops: [
            { op: "register_token", title: "Register token", from: "admin" },
            { op: "deregister_token", title: "Delist token", from: "admin" },
            { op: "add_denomination", title: "Add amount", from: "admin" },
            { op: "set_fees", title: "Fees", from: "admin" },
            { op: "set_relay_menu", title: "Relay menu", from: "admin" }
        ]
    },
    {
        key: "limits",
        title: "Limits",
        ops: [
            { op: "set_caps", title: "Token caps", from: "admin" },
            { op: "set_global_caps", title: "Global caps", from: "admin" },
            { op: "set_cap_weight", title: "Cap weight", from: "admin" },
            { op: "set_release_delay", title: "Release delay", from: "admin" }
        ]
    },
    {
        key: "freezes",
        title: "Freezes",
        ops: [
            { op: "freeze", title: "Freeze token", from: "freezer or admin" },
            { op: "freeze_all", title: "Freeze all", from: "freezer or admin" },
            { op: "freeze_reclaims", title: "Freeze reclaims", from: "freezer or admin" },
            { op: "unfreeze", title: "Unfreeze token", from: "admin" },
            { op: "unfreeze_all", title: "Unfreeze all", from: "admin" },
            { op: "unfreeze_reclaims", title: "Unfreeze reclaims", from: "admin" }
        ]
    },
    {
        key: "roles",
        title: "Roles",
        ops: [
            { op: "set_freezer", title: "Set freezer", from: "admin" },
            { op: "propose_admin", title: "Propose admin", from: "admin" },
            { op: "accept_admin", title: "Accept admin", from: "pending_admin" },
            { op: "set_fee_recipient", title: "Fee recipient", from: "admin" },
            { op: "cancel", title: "Cancel action", from: "freezer or admin" }
        ]
    },
    {
        key: "fees",
        title: "Fees",
        ops: [
            { op: "withdraw_fees", title: "Withdraw fees", from: "anyone" }
        ]
    }
]

export function ethAdminGroup(key) {
    for (var i = 0; i < ETH_ADMIN_GROUPS.length; i++) {
        if (ETH_ADMIN_GROUPS[i].key === key) return ETH_ADMIN_GROUPS[i]
    }
    return ETH_ADMIN_GROUPS[0]
}

export function splitCsv(text) {
    var parts = String(text || "").split(",")
    var out = []
    for (var i = 0; i < parts.length; i++) {
        var s = parts[i].trim()
        if (s !== "") out.push(s)
    }
    return out
}

export function parseRelayMenuText(text) {
    var rows = String(text || "").split(/[;\n]/)
    var out = []
    for (var i = 0; i < rows.length; i++) {
        var r = rows[i].trim()
        if (r === "") continue
        out.push(splitCsv(r))
    }
    return out
}

// Builds the JSON payload for `admin_eth_plan` from the Admin screen's form values.
// Returns `{ ok: true, payload }` or `{ ok: false, error }` with clear, actionable wording.
export function buildEthAdminPayload(op, form) {
    var f = form || {}
    var tok = String(f.token || "").trim()
    function needToken() {
        if (tok === "") return "Choose a token or enter its Ethereum address."
        return ""
    }
    switch (op) {
    case "register_token": {
        if (tok === "") return { ok: false, error: "Enter ETH or the ERC-20 token address to register." }
        var denoms = splitCsv(f.denoms)
        var df = splitCsv(f.deposit_fees)
        var wf = splitCsv(f.withdraw_fees)
        if (denoms.length === 0) return { ok: false, error: "Enter at least one denomination (comma-separated)." }
        if (df.length !== denoms.length || wf.length !== denoms.length)
            return { ok: false, error: "Enter one deposit fee and one withdraw fee for each denomination." }
        var dec = String(f.decimals === undefined || f.decimals === null ? "" : f.decimals).trim()
        if (dec === "" && tok.toUpperCase() !== "ETH")
            return { ok: false, error: "Enter the token's decimals (for example, 6 for USDC or 18 for ETH)." }
        var delay = String(f.release_delay === undefined || f.release_delay === null ? "" : f.release_delay).trim()
        if (delay === "") return { ok: false, error: "Enter the release delay in seconds." }
        var payload = { op: op, token: tok, denoms: denoms, deposit_fees: df, withdraw_fees: wf, release_delay: delay }
        if (dec !== "") payload.decimals = dec
        return { ok: true, payload: payload }
    }
    case "deregister_token": {
        var err = needToken()
        if (err) return { ok: false, error: err }
        return { ok: true, payload: { op: op, token: tok } }
    }
    case "add_denomination": {
        var err = needToken()
        if (err) return { ok: false, error: err }
        var denom = String(f.denom || "").trim()
        if (denom === "") return { ok: false, error: "Enter the new denomination amount." }
        return {
            ok: true,
            payload: {
                op: op,
                token: tok,
                denom: denom,
                deposit_fee: String(f.deposit_fee || "0").trim() || "0",
                withdraw_fee: String(f.withdraw_fee || "0").trim() || "0"
            }
        }
    }
    case "set_fees": {
        var err = needToken()
        if (err) return { ok: false, error: err }
        var df2 = splitCsv(f.deposit_fees)
        var wf2 = splitCsv(f.withdraw_fees)
        if (df2.length === 0 || wf2.length === 0) return { ok: false, error: "Enter comma-separated deposit and withdraw fees (one per denomination)." }
        if (df2.length !== wf2.length) return { ok: false, error: "Deposit fees and withdraw fees must have the same number of entries." }
        return { ok: true, payload: { op: op, token: tok, deposit_fees: df2, withdraw_fees: wf2 } }
    }
    case "set_relay_menu": {
        var err = needToken()
        if (err) return { ok: false, error: err }
        var menus = parseRelayMenuText(f.menus)
        if (menus.length === 0) return { ok: false, error: "Enter one menu per denomination, separated by semicolons or new lines (for example: 0.5, 1; 5, 10)." }
        return { ok: true, payload: { op: op, token: tok, menus: menus } }
    }
    case "set_caps": {
        var err = needToken()
        if (err) return { ok: false, error: err }
        var win = String(f.window === undefined || f.window === null ? "" : f.window).trim()
        var dc = String(f.deposit_cap || "").trim()
        var rc = String(f.release_cap || "").trim()
        if (win === "") return { ok: false, error: "Enter the cap window in seconds (0 turns caps off)." }
        if (dc === "" || rc === "") return { ok: false, error: "Enter both a deposit cap and a release cap." }
        return { ok: true, payload: { op: op, token: tok, window: win, deposit_cap: dc, release_cap: rc } }
    }
    case "set_global_caps": {
        var gwin = String(f.window === undefined || f.window === null ? "" : f.window).trim()
        var gdc = String(f.deposit_cap || "").trim()
        var grc = String(f.release_cap || "").trim()
        if (gwin === "") return { ok: false, error: "Enter the global cap window in seconds (0 turns caps off)." }
        if (gdc === "" || grc === "") return { ok: false, error: "Enter both a global deposit cap and a global release cap in USD." }
        return { ok: true, payload: { op: op, window: gwin, deposit_cap: gdc, release_cap: grc } }
    }
    case "set_cap_weight": {
        var err = needToken()
        if (err) return { ok: false, error: err }
        if (f.weight_mode === "raw") {
            var w = String(f.weight || "").trim()
            if (w === "") return { ok: false, error: "Enter the raw cap weight (whole number)." }
            return { ok: true, payload: { op: op, token: tok, weight: w } }
        }
        var u = String(f.usd_per_token || "").trim()
        if (u === "") return { ok: false, error: "Enter the USD value per token (for example, 1 or 3000)." }
        return { ok: true, payload: { op: op, token: tok, usd_per_token: u } }
    }
    case "set_release_delay": {
        var err = needToken()
        if (err) return { ok: false, error: err }
        var d = String(f.delay === undefined || f.delay === null ? "" : f.delay).trim()
        if (d === "") return { ok: false, error: "Enter the release delay in seconds." }
        return { ok: true, payload: { op: op, token: tok, delay: d } }
    }
    case "freeze":
    case "unfreeze": {
        var err = needToken()
        if (err) return { ok: false, error: err }
        if (!f.deposits && !f.releases) return { ok: false, error: "Choose deposits, releases, or both." }
        return { ok: true, payload: { op: op, token: tok, deposits: !!f.deposits, releases: !!f.releases } }
    }
    case "freeze_all":
    case "unfreeze_all": {
        if (!f.deposits && !f.releases) return { ok: false, error: "Choose deposits, releases, or both." }
        return { ok: true, payload: { op: op, deposits: !!f.deposits, releases: !!f.releases } }
    }
    case "freeze_reclaims":
    case "unfreeze_reclaims":
    case "accept_admin":
        return { ok: true, payload: { op: op } }
    case "set_freezer": {
        var addr = String(f.address || "").trim()
        var p = ethAddressProblem(addr)
        if (addr === "") return { ok: false, error: "Enter the freezer Ethereum address (or the zero address to clear it)." }
        if (p) return { ok: false, error: p }
        return { ok: true, payload: { op: op, freezer: addr } }
    }
    case "propose_admin": {
        var addr2 = String(f.address || "").trim()
        var p2 = ethAddressProblem(addr2)
        if (addr2 === "") return { ok: false, error: "Enter the new admin Ethereum address." }
        if (p2) return { ok: false, error: p2 }
        return { ok: true, payload: { op: op, admin: addr2 } }
    }
    case "set_fee_recipient": {
        var addr3 = String(f.address || "").trim()
        var p3 = ethAddressProblem(addr3)
        if (addr3 === "") return { ok: false, error: "Enter the fee recipient Ethereum address." }
        if (p3) return { ok: false, error: p3 }
        if (/^0x0{40}$/i.test(addr3)) return { ok: false, error: "Fee recipient cannot be the zero address." }
        return { ok: true, payload: { op: op, recipient: addr3 } }
    }
    case "withdraw_fees": {
        var err = needToken()
        if (err) return { ok: false, error: err }
        return { ok: true, payload: { op: op, token: tok } }
    }
    case "cancel": {
        var id = String(f.action_id || "").trim()
        if (!/^0x[0-9a-fA-F]{64}$/.test(id)) return { ok: false, error: "Enter the 32-byte scheduled action id (0x followed by 64 hex digits)." }
        return { ok: true, payload: { op: op, id: id } }
    }
    }
    return { ok: false, error: "Choose an Ethereum vault action to plan." }
}

// Plain line saying who must send the planned transaction and from which address.
export function ethPlanSenderLine(plan) {
    if (!plan) return ""
    if (plan.from_text) return String(plan.from_text)
    if (plan.from === "admin") return plan.from_address ? "Send from the admin (" + plan.from_address + ")." : "Send from the vault admin."
    if (plan.from === "freezer or admin") {
        if (plan.from_address && plan.from_alt_address)
            return "Send from the freezer (" + plan.from_address + ") or the admin (" + plan.from_alt_address + ")."
        return plan.from_address ? "Send from the freezer / admin (" + plan.from_address + ")." : "Send from the freezer or admin."
    }
    if (plan.from === "pending_admin") return plan.from_address ? "Send from the proposed admin (" + plan.from_address + ")." : "Send from the proposed admin."
    if (plan.from === "anyone") return "Anyone can send this transaction."
    return ""
}

// Plain schedule instruction for timelocked plans.
export function ethPlanScheduleLine(plan) {
    if (!plan || plan.kind !== "scheduled") return ""
    var when = plan.eta ? dateText(plan.eta) : "the timelock wait"
    return "Send this now, then come back after " + when + " to execute."
}

// Visual tone and label for a scheduled timelock action state (`admin_eth_pending`).
export function pendingActionLook(state) {
    switch (state) {
    case "ready": return { tone: "solid", word: "Ready to execute" }
    case "waiting": return { tone: "accent", word: "Waiting" }
    case "expired": return { tone: "warn", word: "Expired" }
    case "executed": return { tone: "ok", word: "Executed" }
    case "cancelled": return { tone: "muted", word: "Cancelled" }
    }
    return { tone: "muted", word: String(state || "Unknown") }
}

// Timing line for one item in `admin_eth_pending().actions`.
export function pendingActionTimingText(action) {
    if (!action) return ""
    if (action.state === "waiting") {
        var left = action.remaining_text || durationText(action.remaining_s)
        var at = action.eta ? dateText(action.eta) : ""
        return (at ? "Ready after " + at : "Waiting in timelock") + (left && left !== "none" ? " (" + left + " left)" : "")
    }
    if (action.state === "ready") {
        var exp = action.expires_at ? dateText(action.expires_at) : ""
        var expLeft = action.expires_in_text || durationText(action.expires_in_s)
        return "Ready now" + (exp ? "; execute before " + exp : "") + (expLeft && expLeft !== "none" ? " (" + expLeft + " left)" : "")
    }
    if (action.state === "expired") {
        return action.expires_at ? "Expired after " + dateText(action.expires_at) : "Expired"
    }
    if (action.state === "executed") {
        return action.executed_block ? "Executed in block " + group(action.executed_block) : "Executed"
    }
    if (action.state === "cancelled") {
        return action.cancelled_by ? "Cancelled by " + shortId(action.cancelled_by) : "Cancelled"
    }
    return ""
}

// One-line status text for Settings -> Ethereum module KV (`eth_module_status()`).
export function ethModuleStatusText(status, checking, error) {
    if (checking) return "Checking…"
    if (error) return "Could not check"
    if (!status) return "Not checked yet"
    if (status.summary) return String(status.summary)
    if (!status.loaded) return "Not loaded in Basecamp"
    if (!status.chain_configured) {
        return "Loaded · chain " + (status.chain_id !== undefined && status.chain_id !== null ? status.chain_id : "") + " not configured"
    }
    var parts = ["Loaded"]
    if (status.chain_id !== undefined && status.chain_id !== null) parts.push("chain " + status.chain_id + " configured")
    if (status.verified_proxy === true) parts.push("verified proxy on")
    else if (status.verified_proxy_mode === "required") parts.push("verified proxy required (not ready)")
    else if (status.verified_proxy === false) parts.push("verified proxy off")
    if (status.head_block !== undefined && status.head_block !== null) parts.push("head block " + group(status.head_block))
    else parts.push("could not read head block")
    return parts.join(" · ")
}

// Guidance / error line shown under the Ethereum module status KV when something needs attention.
export function ethModuleStatusDetail(status, checking, error) {
    if (checking) return ""
    if (error) return String(error)
    if (!status) return ""
    if (status.detail) return String(status.detail)
    if (status.error) return String(status.error)
    return ""
}

// Whether the Ethereum module status represents a problem (not loaded, unconfigured, or read error).
export function ethModuleStatusBad(status, checking, error) {
    if (checking) return false
    if (error) return true
    if (!status) return false
    return !status.loaded || !status.chain_configured || !!status.error || status.status === "error" || status.status === "not_loaded" || status.status === "unconfigured"
}

// ── Burn recovery (`recover_exits`) ─────────────────────────────────────

// Parse 1–8 Ethereum withdrawal addresses entered on the Recovery screen (separated by commas,
// semicolons, spaces, or new lines). Deduplicates case-insensitively and validates each address.
export function parseRecoverEthDests(text) {
    var raw = String(text || "").trim()
    if (raw === "") {
        return { ok: false, addresses: [], error: "Enter 1 to 8 Ethereum withdrawal addresses you sent back to (0x…)." }
    }
    var parts = raw.split(/[\s,;]+/).filter(function(s) { return s !== "" })
    if (parts.length === 0) {
        return { ok: false, addresses: [], error: "Enter 1 to 8 Ethereum withdrawal addresses you sent back to (0x…)." }
    }
    var seen = {}
    var out = []
    for (var i = 0; i < parts.length; i++) {
        var addr = parts[i]
        var p = ethAddressProblem(addr)
        if (p) return { ok: false, addresses: [], error: "Address " + (i + 1) + ": " + p }
        if (/^0x0{40}$/i.test(addr)) return { ok: false, addresses: [], error: "The zero address cannot receive a release." }
        var key = addr.toLowerCase()
        if (!seen[key]) {
            seen[key] = true
            out.push(addr)
        }
    }
    if (out.length > 8) {
        return { ok: false, addresses: [], error: "Enter at most 8 Ethereum withdrawal addresses per scan." }
    }
    return { ok: true, addresses: out, error: "" }
}

// Plain label for a recovered burn (`recover_exits().found[]` item, or a stage string).
export function recoverExitStageText(itemOrStage) {
    var isObj = itemOrStage !== null && typeof itemOrStage === "object"
    var stage = isObj ? itemOrStage.stage : itemOrStage
    var kind = isObj ? itemOrStage.kind : null
    var inVault = isObj
        ? ((itemOrStage.leaf_index !== null && itemOrStage.leaf_index !== undefined) ||
           itemOrStage.source === "vault" || itemOrStage.source === "vault_and_lez")
        : false
    switch (stage) {
    case "burned":
        if (inVault) return "Recorded on Ethereum (ready to follow)"
        if (kind === "redeem") return "Burned on LEZ (found by recovery)"
        return "Burned on LEZ, waiting for the next bridge update"
    case "checking": return "Found on LEZ (waiting for Ethereum update)"
    case "recorded": return "Recorded on Ethereum"
    case "proved": return "Proved"
    case "wrapped": return "Proof ready (waiting delay)"
    case "releasable": return "Ready to release"
    case "released": return "Released"
    case "reverted": return "Burn reverted on LEZ"
    }
    return String(stage || "Found")
}

// Whether a Recovery reading poll should continue ("poll"), stop and clear busy ("stop"),
// or be ignored because a newer scan started ("ignore").
export function recoverPollDecision(seq, currentSeq, section) {
    if (seq !== currentSeq) return "ignore"
    return section === "recover" ? "poll" : "stop"
}

// Plain progress line while `recover_exits` catches up on the bridge's LEZ blocks.
export function recoverExitsReadingText(reading) {
    if (!reading) return ""
    return redeemReadingText(reading)
}
