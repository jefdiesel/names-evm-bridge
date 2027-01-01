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
// "Private" is never said because a proof is private: a claim can still be guessed from times (report.crowd).
export function privacyLook(level, report) {
    if (level === "private" && report && report.flow === "claim") {
        if (report.crowd && !report.crowd.small) return { tone: "ok", word: "Hard to guess", glyph: "shield-full" }
        return { tone: "warn", word: "Can be guessed", glyph: "shield-half" }
    }
    if (level === "private") return { tone: "ok", word: "No public link", glyph: "shield-full" }   // ink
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
// The line under a claim's "Approve in my Names Wallet" while the wallet can't say yet whether it is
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

export function jobLook(state, job) {
    if (state === "running" && job && job.waiting_for_block === true) return { tone: "accent", word: "Sent, waiting" }
    if (state === "running" && job && job.phase === "approve") return { tone: "accent", word: "Waiting for you" }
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

// The way on from a job that stopped: `{go, button, hint}`. Planning again is always safe: the plan reads
// the chains first and says so when the first try did land.
export function jobRetry(job) {
    var no = { go: "", button: "", hint: "" }
    if (!job || !job.error || (job.state !== "failed" && job.state !== "cancelled")) return no
    var fee = /not enough LEZ|insufficient (funds|balance)/i.test(String(job.error.message || ""))
    var hint = fee ? "Your account needs some LEZ for the network fee. Add LEZ to it in the Names app, then try again." : ""
    if (job.kind === "claim") return { go: "claim", button: "Try this claim again", hint: hint }
    if (job.kind === "redeem") return { go: "redeem", button: "Plan it again", hint: hint }
    return no
}

// The bridge's relay as the payer of a claim, from `claim_plan().relay_pays`: `{can, line, leaks, why}`, or null when
// there is nothing to choose (the bridge pays already, no relay, or a wallet that can't hand its proof over).
export function relayFee(plan) {
    var r = plan && plan.ok ? plan.relay_pays : null
    if (!r || r.wallet_can !== true) return null
    return { can: r.available === true, line: String(r.text || ""), leaks: String(r.leaks || ""), why: r.available === true ? "" : String(r.why_not || "") }
}

// Token, amount and Ethereum address for "Plan it again" on a withdrawal job, recovered from job.meta and exits().
export function redeemRetryFields(job, exits, tokens) {
    if (!job || job.kind !== "redeem") return null
    var meta = job.meta && typeof job.meta === "object" ? job.meta : {}
    var planId = meta.plan ? String(meta.plan) : (job.subject ? String(job.subject) : "")
    var list = Array.isArray(exits) ? exits : []
    var exact = null, firstPlan = null
    for (var i = 0; i < list.length; i++) {
        var e = list[i]
        if (!e) continue
        if (!exact && job.id && e.job === job.id) exact = e
        if (!firstPlan && planId !== "" && e.plan === planId) firstPlan = e
    }
    var row = exact || firstPlan
    var symbol = String((row && row.symbol) || meta.symbol || "")
    var amount = String(meta.amount_text || (row && row.denom_text) || "")
    var ethTo = String((row && row.eth_to) || meta.eth_to || "")
    var tokenIndex = -1
    var toks = Array.isArray(tokens) ? tokens : []
    for (var t = 0; t < toks.length; t++) {
        if (toks[t] && toks[t].symbol === symbol) { tokenIndex = t; break }
    }
    return { symbol: symbol, tokenIndex: tokenIndex, amount: amount, ethTo: ethTo }
}

// Who pays LEZ's network fee for a claim, from the registry's `lez`: `{self, line, big, unit}`. Said
// BEFORE a deposit, since a person without LEZ could deposit and then not claim.
export function claimFee(lez) {
    var n = lez ? lez.claims_float_covers : null
    if (lez && (lez.sponsor_amount === "0" || lez.sponsor_amount === 0))
        return { self: true, line: "You pay it: your account needs a little LEZ when you claim. Get some in the Names app before you deposit.", big: "You", unit: "pay the claim's fee" }
    if (n === 0)
        return { self: true, line: "The bridge usually pays it, but its fee float is empty now: have a little LEZ in your account, or the claim waits until it is filled.", big: "0", unit: "sponsored claims left" }
    if (n === null || n === undefined)
        return { self: false, line: "Not known right now: the bridge on Logos couldn't be read.", big: "—", unit: "sponsored claims left" }
    return { self: false, line: "Paid by the bridge's fee float while it lasts.", big: String(n), unit: "sponsored claims left" }
}

// What a finished job came to, in the person's own terms: `{title, more, go, button}`. `deposits` is
// `deposits().deposits`, to name the amount of a claim.
export function jobDone(job, deposits) {
    var r = job && job.result
    if (!job || job.state !== "done" || !r) return { title: "", more: "", go: "", button: "" }
    var where = r.block ? "Applied in Logos block " + r.block + "." : r.tx ? "Transaction " + shortId(r.tx) + "." : ""
    if (r.dry_run) return { title: "Dry run passed", more: "Simulated in " + r.simulated_in + ". Nothing was proven or sent.", go: "", button: "" }
    if (job.kind === "claim") {
        var d = (deposits || []).filter(function(x) { return x.id === job.subject })[0]
        return { title: d ? "Your " + d.denom_text + " " + d.symbol + " arrived on Logos" : "Your deposit arrived on Logos", more: where, go: "holdings", button: "See holdings" }
    }
    if (job.kind === "redeem") return { title: "Burned on Logos", more: "\"Sent back\" shows how far the payout on Ethereum is. " + where, go: "exits", button: "Follow the payout" }
    return { title: "Finished", more: where, go: "", button: "" }
}

// Titles for the CLI's error codes (CLI-CONTRACT.md §1, RFP-022 Usability #8). The message
// below the title is the local diagnosis, which never leaves this computer.
export function errorTitle(code) {
    var t = {
        cfg_mismatch: "This deposit is for another bridge",
        token_not_registered: "Token not supported",
        minting_ended: "Claims have ended",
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
        partly_sent: "Only a part was sent",
        cli_error: "That didn't work",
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
    var s = String(text || "").trim()
    if (s === "") return ""
    // Commas and spaces only group thousands; "0,01" (a decimal comma) must never be read as 1.
    if (/[, _]/.test(s) && /^[\d., _]*$/.test(s) && !/^[1-9]\d{0,2}([, _]\d{3})+(\.\d*)?$/.test(s)) return "Write decimals with a point, as in 0.01."
    s = s.replace(/[, _]/g, "")
    if (!/^\d*\.?\d*$/.test(s) || s === ".") return "Use digits, with one decimal point."
    var frac = s.indexOf(".") >= 0 ? s.split(".")[1].length : 0
    if (frac > decimals) return "This token has " + decimals + " decimals."
    return ""
}

// The privacy_report choice object for a set of chosen overrides.
export function choices(flow, chosen, confirmed) {
    var c = { flow: flow }
    for (var k in chosen) {
        if ((k === "anonymity_set" || k === "recent_others") && typeof chosen[k] === "number") c[k] = chosen[k]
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
    return d.getDate() + " " + mm[d.getMonth()] + " " + localClock(d)
}

// This computer's own time, the same clock on every page.
function localClock(d) {
    var h = d.getHours(), m = d.getMinutes()
    return (h % 12 === 0 ? 12 : h % 12) + ":" + (m < 10 ? "0" : "") + m + (h < 12 ? " AM" : " PM")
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

// Wei as ETH, on the digits themselves (no float, no BigInt): "10030000000000000" -> "0.01003 ETH".
export function weiText(wei) {
    var s = String(wei === undefined || wei === null ? "" : wei)
    if (!/^\d+$/.test(s)) return s
    s = s.replace(/^0+/, "")
    while (s.length < 19) s = "0" + s
    var frac = s.slice(-18).replace(/0+$/, "")
    return group(s.slice(0, -18)) + (frac === "" ? "" : "." + frac) + " ETH"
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

export const CLAIM_DELAY_WHY = "Waiting a random time makes it harder to guess which deposit is yours among others of the same amount."
export const RELEASE_DELAY_WHY = "Waiting a random time makes it harder to guess which exit is yours among others of the same amount."

// What causes each privacy override, and what undoes it, for the indicator's headline.
export const CAUSES = {
    reveal_recipient: ["you mint to your own account by name", "choose the one-time address", "minting to my own account by name"],
    claim_early: ["you skip the random privacy delay (timing links the claim to the deposit)", "wait for the random time", "skipping the random privacy delay (timing links the claim to the deposit)"],
    public_account: ["the Logos account is public", "choose a private account", "using a public account"],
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
    return "I accept that the timing links this claim to my deposit for anyone who compares the two."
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
export function acceptText(report, what, noHelper) {
    var w = report && report.requires_confirmation !== false && report.weakened_by ? report.weakened_by : []
    var parts = []
    for (var i = 0; i < w.length; i++) parts.push(CAUSES[w[i].key] ? CAUSES[w[i].key][2] : w[i].title.toLowerCase())
    var link = parts.length > 0 ? "I accept that " + parts.join(" and ") + " makes " + what + " easier to link to me." : ""
    return link + (noHelper ? (link !== "" ? " " : "") + "I understand that this computer can't finish the payout on Ethereum yet: that takes a Mac with a working proof helper and my Names Wallet on it." : "")
}

// No working proof helper here for this bridge: nobody can pay this person out. The plan knows best (its
// helper was asked); without a plan (a partial send-back after a restart), what the module says is here.
export function noProofHelper(plan, cfg, registry) {
    if (plan && plan.payout) return plan.payout.helper === false
    var v = registry && registry.vault ? registry.vault : null
    if (registry && registry.payout_helper) return registry.payout_helper.here === false
    return !!(v && v.release_kind === "proof" && cfg && cfg.helper_here === false)
}

// Said before anyone pays into the bridge: this computer can't bring the money back yet. "" when it can.
// A bridge that names no payout service: known without asking one. (One that is only closed now is `settle_offer`'s.)
export function noPayoutService(registry) {
    return !!(registry && registry.payout_service && registry.payout_service.here === false)
}

export function noWayBackText(registry) {
    var h = registry && registry.payout_helper ? registry.payout_helper : null
    if (noPayoutService(registry))
        return "The way back to Ethereum is still hard here: this bridge has no payout service yet. To bring money back you need a Mac with an Apple chip, and then an Intel or AMD Linux computer with Docker, and a little ETH, to finish it yourself. What you move isn't lost: it stays yours on Logos."
    if (!h || h.here !== false) return ""
    var why = String(h.reason || "")
    // Before a deposit the short of it is enough; the whole reason is said where the way back starts.
    if (/^This computer (has no proof helper|can't make)/.test(why)) why = "To bring it back, you need a Mac with an Apple chip, your Names Wallet and the newest LEZ Bridge."
    return "From here you can move to Logos, but not back to Ethereum yet. What you move isn't lost: it stays yours on Logos. " + why
}

// Before a deposit: Logos may lose track of Ethereum within a day, and then the deposit can't be claimed for a while.
export function mayWaitText(registry) {
    var s = registry && registry.attestation ? Number(registry.attestation.signers_change_in_s) : 0
    if (!(s > 0)) return ""
    return "A deposit you make now may wait a day or longer before you can claim it. Ethereum's signers change in about " + durationText(s) + ", and Logos doesn't know the new ones yet. If it doesn't learn them in time, no deposit can be claimed until the people who run this bridge bring it up to date. Your deposit waits in the vault, and nobody else can take it."
}

// After "Check again" at a missing proof helper: every press gets an answer.
export function helperCheckedText(registry, atMs, failed) {
    var at = "Checked at " + localClock(new Date(Number(atMs))) + ". "
    if (failed) return at + "The bridge can't be read right now, so this app can't tell. Try again in a minute."
    var h = registry && registry.payout_helper ? registry.payout_helper : null
    if (!h) return at + "This app can't tell right now. Try again in a minute."
    return at + (h.here === false ? "Nothing changed: this computer still can't make the proof." : "This computer can make the proof now.")
}

// Which data the corner names: never "live" for test chains, nor for a chain read from this computer (which can be a
// person's own node, so that is not called a test).
export function dataModeText(fixtures, cfg) {
    if (fixtures) return "Recorded data"
    if (!cfg) return "Reading…"
    var d = cfg.deployment || {}, eth = cfg.eth_rpc && typeof cfg.eth_rpc === "object" ? cfg.eth_rpc[String(d.chain_id)] : cfg.eth_rpc
    if (/local sequencer|test only/i.test([cfg.lez_network, d.network, d.lez_network].join(" "))) return "Test data, not a real network"
    var local = /^[a-z]+:\/\/(localhost|127\.|0\.0\.0\.0|\[::1\])/i
    return local.test(String(eth || "")) || local.test(String(d.lez_rpc || "")) ? "Read from this computer" : "Live data"
}

// Taking a deposit back (`take_backs`): the chip on each row.
export function takeBackLook(stage) {
    var m = { proving: ["Making the proof", "accent"], stopped: ["Stopped", "bad"], proved: ["Proof made, not paid yet", "ink"], sealed: ["Ready to send", "accent"], paid: ["Paid back", "ink"] }
    var x = m[stage] || ["Can't be read right now", "muted"]
    return { word: x[0], tone: x[1] }
}

function receiptTime(secs) {
    var n = Number(secs) || 0
    if (!(n > 0)) return ""
    var d = new Date(n * 1000)
    return d.getDate() + " " + MONTH_NAMES[d.getMonth()] + " " + d.getFullYear() + ", " + localClock(d)
}

// The short receipt of a finished move: what was sent, the fee, what arrived, and when. A value nobody recorded is left out.
export function moveReceipt(kind, row, pay, job) {
    var r = row || {}, p = pay || {}, out = []
    function add(k, v, at) { if (v) out.push({ k: k, v: v + (at ? " · " + at : "") }) }
    if (kind === "back") {
        add("Sent", (r.denom_text || "") && r.denom_text + " " + r.symbol, receiptTime(r.sent_time))
        add("Fee", p.fee_text || "")
        add("Received", p.receive_text || (r.receive_text ? r.receive_text + " " + r.symbol : ""), receiptTime(p.released_time))
        return out
    }
    var amt = r.denom_text ? r.denom_text + " " + r.symbol : ""
    add("Sent", r.total_text ? r.total_text + " " + r.symbol : amt, receiptTime(r.deposit_time))
    if (r.fee_text) add("Fee", r.fee_text + " " + r.symbol)
    add("Received", amt, job && job.state === "done" && job.dry_run !== true ? receiptTime(Number(job.finished) / 1000) : "")
    return out
}

// The fee for moving in, said where the amount is picked. `p`: `plan_deposit`'s answer for that one amount; null: not
// read yet; "error": it can't be read.
export function moveInFeeText(p, amount) {
    if (!p) return "Reading the fee…"
    var unread = p === "error" || (p.warnings || []).some(function(w) { return /could not be quoted/.test(w) })
    if (unread) return "The fee to move in can't be read right now. You see it before you pay."
    if (String(p.deposit_fees) === "0") return "No fee to move in. You send " + amount + ", plus gas."
    return "Fee to move in: " + p.deposit_fees_text + " " + p.symbol + ". You send " + p.total_to_send_text + " " + p.symbol + ", plus gas."
}

// Whether a burn needs a tick first: the privacy report asks for one, or no payout is possible from here.
export function burnNeedsTick(report, noHelper) {
    return !!(noHelper || (report && report.requires_confirmation === true))
}

// How to be paid with no service, and where this person's own proof is once it is made.
export function finishAloneText(pay) {
    var offer = pay && pay.settle_offer ? pay.settle_offer : {}
    if (!offer.finish_alone) return ""
    return offer.finish_alone + (pay.receipt && pay.receipt.path ? " Your proof: " + pay.receipt.path : "")
}

// The indicator's sentence: what it is, and for anything weaker, why and how to undo it.
// `settled`: keys that can no longer be undone here (an early claim that was recorded): no advice to undo them.
export function privacyHeadline(report, settled) {
    if (!report) return "Checking what this would make public…"
    if (report.level === "private" && report.flow === "claim" && report.crowd)
        return "Nothing published links this claim to your deposit, but the times can. " + report.crowd.text
    if (report.level === "private")
        return "Nothing published links the two sides. Amount, token and times are visible and can hint at it."
    var why = [], undo = []
    var w = report.weakened_by || []
    for (var i = 0; i < w.length; i++) {
        var c = CAUSES[w[i].key]
        if (c) { why.push(c[0]); if (c[1] !== "" && (settled || []).indexOf(w[i].key) < 0) undo.push(c[1]) }
    }
    if (why.length === 0) return report.headline || ""
    return "Because " + why.join(" and ") + "." + (undo.length ? " To make it " + "more private, " + undo.join(" and ") + "." : "")
}

// Plain advice for an error code; the CLI's own words are shown under it as details.
export function errorAdvice(code) {
    var t = {
        already_claimed: "This deposit was claimed already. Nothing was sent.",
        already_burned: "This exit commitment was already burned. Nothing was proposed.",
        anchor_not_finalized: "The attestation on Logos has not reached this deposit yet. It becomes claimable after the next attestation update.",
        root_not_attested: "The deposit is not attested on Logos yet. Try again after the next attestation update.",
        minting_frozen: "The bridge's admin has paused claims for every token. Your deposit stays claimable; try again once claims reopen.",
        minting_frozen_token: "The bridge's admin has paused claims of this token. Your deposit stays claimable; try again once claims reopen.",
        burning_frozen: "Redemptions of this token are paused. Nothing was burned.",
        wrong_leaf: "This computer's record of the deposit does not match the vault. Nothing was sent.",
        cfg_mismatch: "This deposit was made on another bridge, which this app is not using now.",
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
        minting_ended: "Claims have ended",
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
    "wallet_request", "wallet_request_now", "privacy_report", "relayed_claim_check", "relayed_claim_check_with", "relayed_claim_status", "relayed_claims", "claim_plan", "plan_deposit", "plan_redeem", "take_back_check", "take_backs", "lez_blocks_status", "eth_module_status"]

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

// A token's state on the vault: not read is not the same as delisted.
export function listedWord(registered) {
    return registered === true ? "Registered" : registered === false ? "Delisted (claims and releases continue)" : "Not read"
}

// Heading for the Exits and release screen, chosen from the vault's release kind and capability.
export function exitsHeading(vault) {
    if (!vault) return "Ethereum can't be read right now"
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
        return "The Logos endpoint is slow; trying again in " + rsecs + " s"
    }
    if (reading.note) return String(reading.note)
    if (reading.message) return String(reading.message)
    if (typeof reading.scanned === "number" && typeof reading.total === "number") {
        return "Reading the bridge's Logos blocks: " + group(reading.scanned) + " of " + group(reading.total) + " blocks"
    }
    return "Reading the bridge's Logos blocks…"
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
    if (status.state === "error") return "Could not read the bridge's Logos blocks"
    if (status.state === "reading") return "Reading the bridge's Logos blocks"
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
    if (status.state === "error") return String(status.error || "Could not read the bridge's Logos blocks.")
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
    if (d.deployment.closed) return "made on " + label + ", which is closed: " + String(d.deployment.closed).replace(/\.$/, "")
    return "made on " + label + ", which this app is not using now"
}

/** The headline over `registry().deposits_open.text` when no deposit may be made. */
export function depositsClosedTitle(open) {
    var code = open ? open.code : ""
    if (code === "closed") return "Deposits are off"
    if (code === "light_client_stale" || code === "light_client_stopped") return "Logos is behind on Ethereum"
    if (code === "deposits_frozen" || code === "mint_frozen") return "The bridge is paused"
    if (code === "old_verifier" || code === "gate_stopped" || code === "gate_disputed" || code === "wound_down" || code === "wrong_bridge" || code === "no_bridge" || code === "no_vault") return "Don't deposit into this bridge"
    return "Deposits are off until this can be checked"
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
        var scope = d.has_attestation === false ? " of this amount finalized." : " of this amount under the anchor."
        return base + " " + capitalized(plural(d.anonymity_set, "other deposit", "other deposits")) + scope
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
            return "waiting for the light client to pass Ethereum block " + group(d.light_client.waiting_for_block) + " (now at block " + group(d.light_client.anchor_block) + "; " + (d.light_client.pace_text || "it updates about every 4 h") + ")"
        }
        return "waiting for the light client to pass Ethereum block " + group(d.light_client.waiting_for_block) + " (it updates about every 4 h; " + (d.light_client.reason || "the light client could not be read") + ")"
    }
    return "not final enough yet"
}

export function depositOverviewSub(d) {
    if (!d) return ""
    if (isOtherBridgeDeposit(d) && d.stage !== "claimed") return capitalized(otherBridgeReason(d)) // never "send it": that bridge may be gone
    if (d.stage === "waiting" || d.stage === "anchored") return d.claim_after ? "Waiting random privacy delay until " + dateText(d.claim_after) : "Waiting random privacy delay"
    if (d.stage === "requested") return "Send it from an Ethereum wallet"
    if (d.stage === "claimed") return "It arrived on Logos"
    if (d.stage === "claimable") return d.claim_early_override === true || (d.claim_delay && d.claim_delay.override_recorded) ? "You chose to claim early" : "The random privacy delay has passed"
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
    if (exit.stage === "proposed" && exit.wallet_phase && exit.wallet_phase !== "approve") return { tone: "accent", word: "Your wallet is working on it" }
    if (exit.stage === "proposed") return { tone: "accent", word: "Waiting in your wallet" }
    return { tone: "muted", word: "Planned" }
}

// Withdrawal status line on an Exit card. For v2–v5 (no `update_status`) or recorded exits
// (`checkpointTipId >= burn_block`), this keeps today's release note unchanged.
function exitRest(a) {
    var d = a ? Number(a.vault_delay_s) || 0 : 0
    return a ? " Then comes " + (d > 0 ? "a planned " + lengthWord(d) + " delay and " : "") + "a random wait of up to 24 hours, and you finish it here." : ""
}
export function exitStatusText(exit, nowSecs) {
    if (!exit) return ""
    var u = exit.update_status
    if (exit.stage === "burned" && u && u.stage && u.stage !== "recorded") {
        if (u.stage === "pending" && nowSecs !== undefined && nowSecs !== null && Number(nowSecs) > 0 && u.finalize_at) {
            var rem = Number(u.finalize_at) - Number(nowSecs)
            if (rem <= 0) return "In a bridge update; its wait is over, and it applies when the bridge operator finalizes it on Ethereum."
            return "In a bridge update; final on Ethereum in " + durationText(rem) + "." + exitRest(exit.arrival)
        }
        if (u.text) {
            var again = u.stage === "waiting" && exit.arrival && exit.arrival.cancelled === true
            return (again ? "A bridge update was cancelled, so your amount goes in the next one. " : "") + String(u.text) + (u.stage === "waiting" ? exitRest(exit.arrival) : "")
        }
    }
    if (exit.release_delay && exit.release_delay.waiting && !exit.release_delay.override_recorded && exit.release_delay.ready_at) {
        var atText = dateText(exit.release_delay.ready_at)
        var inText = (nowSecs !== undefined && nowSecs !== null && Number(nowSecs) > 0) ? " (" + untilText(exit.release_delay.ready_at, nowSecs) + ")" : ""
        return "Waiting random privacy delay until " + atText + inText + ". " + (exit.release_delay.why || RELEASE_DELAY_WHY)
    }
    if (!exit.release) return ""
    return exit.release.vault_note ? String(exit.release.vault_note) : String(exit.release.reason || "")
}

// The payout of a burned private withdrawal (`exit_follow`'s view): what to say and the one thing to do
// next. `early`: the person chose to skip the random wait. `act`: "" (nothing to do), "prove", "settle", "code" (copy the release code).
const PROVING_TEXT = "This computer makes the proof that pays you out. It takes about 20 seconds on a recent Mac, longer on an older one. Keep this app open."
// What leaves this computer when "Pay me out" is pressed, said where it is pressed.
const PAYOUT_ASK_TEXT = "Your computer makes a proof, then a payout service sends the money. The service sees the address, the amount and your network address, never your secret or your Logos account."

// The same, before a send-back starts: it can't be undone, so it is said first.
// `plan`: the send-back's plan; with no service open now, one is only a possibility. "": the plan says nothing of a payout.
export function payoutSeesText(plan) {
    var p = plan && plan.payout ? plan.payout : null
    if (!p) return ""
    return (p.service ? "When you ask for the payout later, a payout service sends the money. It then sees" : "If a payout service pays you out later, it sees")
        + " the Ethereum address, the amount and your network address, never your secret or your Logos account."
}

// The payout, once asked for: an estimate from when it was asked, and what to do when that is over. `null`: not known when
// (also while the service's own answer isn't known: `settle_note` says why then, and no time is promised).
const PAYOUT_TAKES_S = 600
export function payoutEta(p, now) {
    // The service pays when the vault's own delay is over, however early it was asked.
    var asked = p && Number(p.settle_asked) > 0 ? Math.max(Number(p.settle_asked), Number(p.releasable_at) || 0) : 0, n = Number(now) || 0
    if (!(asked > 0) || !(n > 0) || p.settle_note) return null
    var at = asked + PAYOUT_TAKES_S, late = n > at + 300
    return { late: late, vault: Number(p.releasable_at) > n, when: arriveText(at, n, true, asked).replace(/ (AM|PM)$/, "\u00a0$1") }
}

export function payoutStep(p, early) {
    if (!p || !p.stage) return { word: "", text: "", act: "", button: "" }
    var offer = p.settle_offer || {}
    var text = String(p.settle_note || p.note || p.text || "")
    if (p.stage === "released") return { word: "Paid out", tone: "ink", text: "Paid out on Ethereum to the address you chose." + (p.released_tx ? " Transaction " + shortId(p.released_tx) + "." : ""), act: "", button: "" }
    if (p.stage === "burned" || p.stage === "checking") return { word: "Waiting for Ethereum", tone: "muted", text: "It left Logos. The next bridge update records it on Ethereum; nothing to do until then.", act: "", button: "" }
    if (p.stage === "proving") return { word: "Making the proof", tone: "accent", text: PROVING_TEXT, act: "", button: "" }
    // Before "releasable": the service's converted proof makes this app's own release possible too, but it is paying already.
    if (p.settle_id && p.settle && p.settle.stage !== "failed") return { word: "Being paid out", tone: "accent", text: String(p.settle_note || p.settle.text || "The payout service has your proof; the money arrives once Ethereum's wait is over."), act: "", button: "" }
    if (p.stage === "releasable") return { word: "Ready", tone: "ink", text: text, act: "code", button: "Copy the release code" }
    if (p.stage === "recorded" || p.stage === "proved") {
        var why = p.settle && p.settle.error ? String(p.settle.error) + " " : p.prove_error ? "The proof stopped: " + String(p.prove_error.message || p.prove_error) + " " : ""
        if (offer.helper === false && !p.receipt) return { word: "Needs the proof helper", tone: "warn", text: "Ethereum knows about this withdrawal. It does not expire, and nobody else can take it. " + helperWhy(offer), act: "", button: "" }
        if (offer.available !== true) return { word: "Recorded on Ethereum", tone: "ink", text: why + "Ethereum knows about this withdrawal, but this bridge has no payout service right now. Your tokens are safe: only you can release them, and nobody can take them. " + finishAloneText(p) + (offer.reason && !/has no payout service/.test(offer.reason) ? " " + offer.reason : ""), act: p.receipt || offer.helper === undefined ? "" : "prove", button: p.receipt || offer.helper === undefined ? "" : "Make the proof" }
        var d = p.release_delay
        if (d && d.waiting && !d.override_recorded && !early)
            return { word: "Waiting, for privacy", tone: "ink", text: "Ethereum knows about this withdrawal. Ask for the payout after " + dateText(d.ready_at) + ": the random wait makes it harder to guess which send-back is yours. Come back then and press Pay me out.", act: "", button: "" }
        return { word: "Recorded on Ethereum", tone: "ink", text: why + "Ethereum knows about this withdrawal. " + PAYOUT_ASK_TEXT, act: "settle", button: "Pay me out" }
    }
    return { word: "Waiting", tone: "muted", text: text, act: "", button: "" }
}

export function jobsEnded(before, after) {
    var a = Array.isArray(after) ? after : [], b = Array.isArray(before) ? before : []
    return b.some(function(o) { return o.state === "running" && a.some(function(n) { return n.id === o.id && n.state !== "running" }) })
}

// Is this deposit's claim being made now? Then no screen offers to plan it a second time.
export function claimRunning(d, jobs) {
    var l = Array.isArray(jobs) ? jobs : []
    for (var i = 0; i < l.length; i++)
        if (d && l[i].kind === "claim" && l[i].subject === d.id && ["running", "paused", "unknown"].indexOf(l[i].state) >= 0) return true
    return false
}

// The early claim was recorded before: the page must keep saying so when it is opened again.
export function earlyRecorded(plan) {
    return !!(plan && plan.claim_delay && plan.claim_delay.override_recorded === true)
}

// How long a withdrawal takes, said before the burn. Empty when this bridge has no gate to read it from.
export function payoutWhen(registry) {
    var g = registry && registry.vault ? registry.vault.committee_gate : null
    if (!g || !g.contest_window_text) return ""
    return "After the bridge's next update, which has no fixed time yet. Then come " + plannedWaits(registry) + ", for your privacy. " + (noPayoutService(registry) ? "You then finish it yourself: this bridge has no payout service yet." : "You come back once, to press Pay me out.")
}

// The waits every withdrawal has after a bridge update, as this bridge's gate and vault say them.
function plannedWaits(registry) {
    var v = registry && registry.vault ? registry.vault : {}, g = v.committee_gate || {}
    var d = vaultDelay(v), w = Number(g.contest_window_s) || 0
    return "a planned " + (w > 0 ? lengthWord(w) + " " : g.contest_window_text ? g.contest_window_text + " " : "") + "safety check" + (d > 0 ? ", a planned " + lengthWord(d) + " delay" : "") + " and a random wait of up to 24 hours"
}
function vaultDelay(v) {
    return Math.max.apply(null, [Number(v && v.min_release_delay_s) || 0].concat((v && Array.isArray(v.tokens) ? v.tokens : []).map(function(t) { return Number(t.release_delay_s) || 0 })))
}

export function redeemWarningTone(text) {
    return /recipient is a contract|No payout service|proof helper|can block addresses|could burn twice/i.test(String(text || "")) ? "warn" : ""
}

// Withdrawals on the first page: only burns that happened or wait in the wallet. `payouts` by exit id.
// Which of Move's way-back steps a withdrawal is at: 2 update, 3 wait, 4 paying, 5 paid. Never goes back.
function withdrawalStep(pay) {
    if (!pay || ["burned", "checking", "reading"].indexOf(pay.stage) >= 0) return 2
    if (pay.stage === "released") return 5
    var d = pay.release_delay
    return (pay.stage === "recorded" || pay.stage === "proved") && !pay.settle_id && d && d.waiting && !d.override_recorded ? 3 : 4 // the wait is over: only the payout is left
}

export function homeWithdrawals(exits, payouts, nowS) {
    var out = [], list = Array.isArray(exits) ? exits : []
    for (var i = 0; i < list.length; i++) {
        var e = list[i]
        if (e.stage !== "burned" && e.stage !== "proposed") continue
        var pay = payouts ? payouts[e.id] || null : null, step = payoutStep(pay, false), look = exitStageLook(e, nowS)
        out.push({ id: e.id, plan: e.plan || "", amount: e.denom_text + " " + e.symbol, receive: (e.receive_text || e.denom_text) + " " + e.symbol, word: step.word !== "" ? step.word : look.word,
                   text: e.stage === "proposed" ? (e.wallet_phase && e.wallet_phase !== "approve" ? "Your wallet makes the proof and sends it. Keep Basecamp open." : "Approve it in the Names app") : exitCardText(e, pay, step, nowS), waitsForYou: step.act !== "", stage: withdrawalStep(pay), released: !!(pay && pay.stage === "released"), exit: e, pay: pay })
    }
    return out
}

// What this app moved, per token, when the wallet doesn't tell balances (Names Wallet): counts of the
// app's own records, never called a balance.
export function movedByApp(deposits, exits) {
    var by = {}, order = []
    function row(sym) { if (!by[sym]) { by[sym] = { symbol: sym, arrived: 0, back: 0 }; order.push(sym) } return by[sym] }
    var d = Array.isArray(deposits) ? deposits : [], x = Array.isArray(exits) ? exits : []
    for (var i = 0; i < d.length; i++) if (d[i].stage === "claimed") row(d[i].symbol).arrived += plainNumber(d[i].denom_text)
    for (var j = 0; j < x.length; j++) if (x[j].stage === "burned") row(x[j].symbol).back += plainNumber(x[j].denom_text)
    var tidy = function(n) { return String(Number(n.toFixed(8))) }
    return order.map(function(s) { return { symbol: s, arrived: group(tidy(by[s].arrived)), back: group(tidy(by[s].back)) } })
}

// The module writes amounts for people ("1,000").
function plainNumber(text) { return Number(String(text === undefined ? "" : text).replace(/,/g, "")) || 0 }

// The deposit made from the request on screen, once Ethereum has it: then nobody may be told to send it (again).
export function depositPaid(request, deposits) {
    if (!request || !request.commitment || !Array.isArray(deposits)) return null
    var c = String(request.commitment).toLowerCase()
    for (var i = 0; i < deposits.length; i++)
        if (String(deposits[i].commitment || "").toLowerCase() === c && deposits[i].stage !== "requested") return deposits[i]
    return null
}

// The one sentence on a withdrawal's card. The exits() row is read apart from the payout and can be older:
// once Ethereum has recorded the withdrawal, only the payout speaks.
export function exitCardText(exit, pay, step, nowS) {
    var status = exitStatusText(exit, nowS)
    if (!pay) return status
    var ahead = ["reading", "checking", "burned"].indexOf(pay.stage) >= 0
    var u = exit.update_status
    return ahead && u && u.stage !== "recorded" && status !== "" ? status : step.text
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
        if (kind === "redeem") return "Left Logos (found again here)"
        return "Left Logos, waiting for the next bridge update"
    case "checking": return "Found on Logos, waiting for Ethereum"
    case "recorded": return "Recorded on Ethereum"
    case "proved": return "Proved"
    case "wrapped": return "Proof ready, waiting for the planned delay"
    case "releasable": return "Ready to release"
    case "released": return "Released"
    case "reverted": return "Did not leave Logos: your tokens are still there"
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

// ── Simple one-screen flow ("Move") ─────────────────────────────────────

export const MOVE_STEPS = ["Connect", "Send", "Seen by Logos", "Wait", "Receive"]
export const MOVE_BACK_STEPS = ["Approve", "Leave Logos", "Update", "Wait", "Paid out"]

// Deposits of this amount by OTHER people: this app's own are no cover. An own claimed deposit cancels
// its own claim, so other people's claims are the ones taken off besides.
export function denomOthersCount(denom, own, symbol, amountText) {
    if (!denom) return 0
    var dep = Number(denom.deposits) || 0, clm = Number(denom.lez_claims) || 0
    var mine = 0, mineClaimed = 0, list = Array.isArray(own) ? own : []
    for (var i = 0; i < list.length; i++) {
        var d = list[i]
        if (!d || d.symbol !== symbol || d.denom_text !== amountText || d.stage === "requested" || isOtherBridgeDeposit(d)) continue
        mine += 1
        if (d.stage === "claimed") mineClaimed += 1
    }
    return Math.max(0, dep - mine - Math.max(0, clm - mineClaimed))
}

export function denomOthersText(denom, own, symbol, amountText) {
    return plural(denomOthersCount(denom, own, symbol, amountText), "other", "others") + " moved this amount"
}

export function moveCrowdText(others) {
    if (others < 10) return "Few others moved this amount so far, so yours is easy to guess. The random wait before you receive it helps."
    return "The more people move an amount, the harder yours is to guess."
}

// Plain odds lines from `deposit.guess` (shared by Move's waiting step and the Claim page).
export function guessLines(guess) {
    if (!guess || typeof guess !== "object" || typeof guess.wait_pct !== "number" || typeof guess.now_pct !== "number") {
        return {
            known: false,
            zero: false,
            wait: "Can't tell how many others there are right now",
            now: "",
            assumes: ""
        }
    }
    var assumes = guess.assumes ? String(guess.assumes) : ""
    if (Number(guess.others) === 0) {
        return {
            known: true,
            zero: true,
            wait: "Nobody else moved this amount in the last 2 days: your claim points at your deposit either way.",
            now: "",
            assumes: assumes
        }
    }
    return {
        known: true,
        zero: false,
        wait: "Wait: an outsider guesses which deposit is yours about " + Math.round(guess.wait_pct) + "% of the time.",
        now: "Now: about " + Math.round(guess.now_pct) + "% of the time.",
        assumes: assumes
    }
}

function moveWaitTimeText(epochSecs, nowSecs) {
    var r = Number(epochSecs) || 0
    if (r <= 0) return ""
    var d = new Date(r * 1000)
    var n = Number(nowSecs) || 0
    if (n > 0) {
        var nd = new Date(n * 1000)
        if (d.getFullYear() === nd.getFullYear() &&
            d.getMonth() === nd.getMonth() &&
            d.getDate() === nd.getDate()) {
            return localClock(d)
        }
    }
    return dateText(r)
}

function moveAmountLabel(obj) {
    if (!obj) return ""
    var amt = obj.denom_text ? String(obj.denom_text) : ""
    var sym = obj.symbol ? String(obj.symbol) : ""
    if (amt && sym) return amt + " " + sym
    if (amt) return amt
    return ""
}

function moveDepositRank(d) {
    if (!d || typeof d !== "object") return -1
    if (isOtherBridgeDeposit(d)) return -1
    if (d.claimed === true || d.stage === "claimed") return -1
    if (d.stage === "requested") return -1
    if (d.stage === "claimable") return 4
    if (d.stage === "waiting" || d.stage === "anchored") return 3
    if (d.stage === "finalized") return 2
    if (d.stage === "included") return 1
    return 0
}

function moveBestDeposit(list) {
    var best = null
    var bestRank = -1
    for (var i = 0; i < list.length; i++) {
        var d = list[i]
        var r = moveDepositRank(d)
        if (r < 0) continue
        if (r > bestRank) {
            best = d
            bestRank = r
        } else if (r === bestRank && r === 3 && best && d.claim_after && (!best.claim_after || Number(d.claim_after) < Number(best.claim_after))) {
            best = d
        }
    }
    return best
}

function moveFindDeposit(list, id) {
    if (!id) return null
    for (var i = 0; i < list.length; i++) {
        if (list[i] && list[i].id === id) return list[i]
    }
    return null
}

function moveProveEstimateText(job) {
    var secs = job && Number(job.prove_estimate_s) > 0 ? Number(job.prove_estimate_s) : 660
    var mins = Math.max(1, Math.round(secs / 60))
    return mins === 1 ? "1 minute" : mins + " minutes"
}

function tidyAmount(n) {
    var rounded = Number(Number(n || 0).toFixed(8))
    var parts = String(rounded).split(".")
    return group(parts[0]) + (parts.length > 1 ? "." + parts[1] : "")
}

// Tokens the person holds on LEZ in at least one movable denomination, for Move's way back.
export function moveBackTokens(registry, holdings, deposits, exits, namesWallet) {
    var regToks = registry && Array.isArray(registry.tokens) ? registry.tokens : []
    if (regToks.length === 0) return []
    var held = {}
    var totals = holdings && Array.isArray(holdings.totals) ? holdings.totals : []
    if (totals.length > 0) {
        for (var i = 0; i < totals.length; i++) {
            var t = totals[i]
            if (!t || !t.symbol) continue
            var amt = plainNumber(t.balance_text)
            if (amt > 0) held[t.symbol] = { amount: amt, text: String(t.balance_text) }
        }
    } else if (namesWallet) {
        var moved = movedByApp(deposits, exits)
        for (var j = 0; j < moved.length; j++) {
            var m = moved[j]
            var net = Math.max(0, plainNumber(m.arrived) - plainNumber(m.back))
            if (net > 1e-12) held[m.symbol] = { amount: net, text: tidyAmount(net) }
        }
    }
    var out = []
    for (var k = 0; k < regToks.length; k++) {
        var tok = regToks[k]
        if (!tok || !tok.symbol || !held[tok.symbol]) continue
        var h = held[tok.symbol]
        var denoms = Array.isArray(tok.denoms) ? tok.denoms : []
        var movable = []
        for (var di = 0; di < denoms.length; di++) {
            var dAmt = plainNumber(denoms[di] && denoms[di].text)
            if (dAmt > 0 && dAmt <= h.amount + 1e-12) movable.push(denoms[di])
        }
        if (movable.length > 0) {
            out.push({ symbol: tok.symbol, decimals: tok.decimals, balance_text: h.text, denoms: movable })
        }
    }
    return out
}

function backHasHeldDenom(backInput) {
    if (!backInput || !Array.isArray(backInput.tokens) || backInput.tokens.length === 0) return false
    var tok = backInput.tokens[0]
    for (var i = 0; i < backInput.tokens.length; i++) {
        if (backInput.tokens[i] && Array.isArray(backInput.tokens[i].denoms) && backInput.tokens[i].denoms.length > 0) {
            tok = backInput.tokens[i]
            break
        }
    }
    if (!tok) return false
    if (Array.isArray(tok.denoms)) return tok.denoms.length > 0
    return true
}

export function backPlanFeeText(plan) {
    var pieces = plan && Array.isArray(plan.pieces) ? plan.pieces : []
    var sym = plan && plan.symbol ? String(plan.symbol) : ""
    if (pieces.length === 1 && pieces[0] && pieces[0].relay_fee_text) {
        var one = String(pieces[0].relay_fee_text)
        return plainNumber(one) > 0 ? one + (sym ? " " + sym : "") : "None"
    }
    var sum = 0
    for (var i = 0; i < pieces.length; i++) sum += plainNumber(pieces[i] && pieces[i].relay_fee_text)
    if (sum > 0) return tidyAmount(sum) + (sym ? " " + sym : "")
    return "None"
}

function backFailedText(errObj) {
    var code = errObj && errObj.code ? String(errObj.code) : ""
    var msg = errObj && errObj.message ? String(errObj.message) : ""
    if (/not enough LEZ|insufficient (funds|balance)/i.test(msg)) {
        return "Your account did not have enough LEZ for the network fee. Your tokens are still on Logos."
    }
    if (/memory|oom|killed|\bram\b/i.test(msg)) {
        return "This computer ran out of memory while creating the proof. Your tokens are still on Logos."
    }
    if (code === "proof_invalid" || /proof/i.test(msg)) {
        return "Creating the proof did not finish. Your tokens are still on Logos."
    }
    if (code === "reverted" || /reverted|refused/i.test(msg)) {
        return "The network turned the send-back down because something changed while it was being checked. Your tokens are still on Logos."
    }
    return "Sending back stopped before anything left Logos. Your tokens are still on Logos."
}

const WEEKDAYS = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"]
const MONTH_NAMES = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"]

// "about Tuesday 3 PM", in this computer's own time. Rounded up, so it isn't early: to the hour, or to five
// minutes within two hours, to the half hour when every wait is known. `sure` false: some waits aren't drawn yet, so
// it is the latest, "by about …". `said`: a time told before, which may be over.
export function arriveText(at, now, sure, said, round) {
    var t = Number(at) || 0, n = Number(now) || 0
    if (!(t > 0) || !(n > 0)) return ""
    if (t <= n && !said) return "any moment now"
    var seen = Number(said) > 1 ? Number(said) : n // a time told before is rounded as it was then
    var step = t - seen <= 7200 && said !== true ? 300 : Number(round) > 0 ? Number(round) : sure === false ? 3600 : 1800
    var d = new Date(Math.ceil(t / step) * step * 1000)
    if (step === 3600 && d.getMinutes() !== 0) d = new Date(d.getTime() + (60 - d.getMinutes()) * 60000) // half-hour time zones
    var nd = new Date(n * 1000), h = d.getHours(), m = d.getMinutes()
    var clock = (h % 12 === 0 ? 12 : h % 12) + (m > 0 ? ":" + (m < 10 ? "0" : "") + m : "") + (h < 12 ? " AM" : " PM")
    var days = Math.round((new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime() - new Date(nd.getFullYear(), nd.getMonth(), nd.getDate()).getTime()) / 86400000)
    var day = days === 0 ? "today" : days > -7 && days < 7 ? WEEKDAYS[d.getDay()] : WEEKDAYS[d.getDay()] + " " + d.getDate() + " " + MONTH_NAMES[d.getMonth()]
    return (sure === false ? "by about " : "about ") + day + " " + clock
}

function lengthWord(secs) {
    var v = Math.max(0, Math.round(Number(secs) || 0))
    if (v >= 7200 || v === 3600) return Math.round(v / 3600) + "-hour"
    return Math.max(1, Math.round(v / 60)) + "-minute"
}

// Money that has left one chain and is not yet on the other. `kind`: "back" (Logos to Ethereum) or "in". `a`: the
// row's `arrival` from the module (null: this bridge gives none). Never says complete, or gives a time, beyond what
// the chains say now. `line`: what is complete, and on which chain; `title`: where the money is.
export function onItsWay(kind, a, amount, now, more) {
    var x = more || {}, back = kind === "back", A = a || {}
    var from = back ? "Logos" : "Ethereum", to = back ? "Ethereum" : "Logos"
    var out = { line: from + " transaction complete: " + amount + " sent", tx: x.tx ? String(x.tx) : "", title: "On its way to " + to, text: "", moved: "", warn: false, next: "", checked: Number(A.as_of) > 0 ? "Last checked " + localClock(new Date(Number(A.as_of) * 1000)) + "." : "", close: "Meanwhile the bridge's vault on Ethereum holds it for you, and nobody else can take it. You can close this app while you wait.", fraction: -1, details: [] }
    var at = Number(A.at) || 0, sure = A.sure === true, pay = 900, win = Number(A.window_s) || 0, own = Number(A.vault_delay_s) || 0
    if (at > 0) {
        out.title += ": can arrive " + arriveText(at, now, sure).replace(/ (AM|PM)$/, "\u00a0$1")
        var since = Number(A.since) || 0
        if (since > 0 && at > since) out.fraction = Math.max(0.03, Math.min(0.95, (Number(now) - since) / (at - since)))
    } else {
        out.text = A.stage === "paused" ? "There is no arrival time right now. Somebody objected to a bridge update, and payouts wait until that is settled. Your amount waits too, and nobody else can take it."
            : A.stage === "stopped" ? "There is no arrival time. The bridge's updates to Ethereum have stopped. Your amount waits, and nobody else can take it."
            : A.stage === "update" ? "There is no arrival time yet. Your amount goes to Ethereum with the bridge's next update, and updates have no fixed times yet." + (win > 0 ? " After that comes a planned " + lengthWord(win) + " safety check" + (own > 0 ? " and a planned " + lengthWord(own) + " delay" : "") + "." : "")
            : back && A.stage === "window" && A.late === true ? "There is no arrival time right now. The planned safety check is over, but the bridge's update is not finished on Ethereum yet, and that has no fixed time. Your amount waits, and nobody else can take it."
            : !back && A.pace === "stopped" ? "There is no arrival time right now. Logos lost track of Ethereum and can't see your deposit until the people who run this bridge bring it up to date. Your deposit waits, and nobody else can take it."
            : !back && A.pace === "late" ? "There is no arrival time right now. Logos hasn't heard from Ethereum for longer than usual, and your deposit is seen once it does. Your deposit waits, and nobody else can take it."
            : "There is no arrival time right now, because " + (back ? "Ethereum" : "Logos") + " can't be read. Your transaction is not affected."
    }
    if (out.text.indexOf("nobody else can take it") >= 0) out.close = "You can close this app while you wait."
    var checking = back && A.stage === "window", fixed = Number(A.vault_until) > Number(now)
    if (at > 0 && checking && win > 0)
        out.text = (A.window_is_most === true ? "Most" : "Part") + " of this wait is a planned " + lengthWord(win) + " safety check, so a fake withdrawal can be caught before any money moves."
    else if (at > 0 && (A.stage === "wait" || A.stage === "waiting"))
        out.text = (back && fixed ? "First comes the vault's planned " + (own > 0 ? lengthWord(own) + " " : "") + "delay, until " + arriveText(A.vault_until, now, true, undefined, 900).replace(/^about /, "") + ". Then a planned random wait" : "This is a planned random wait") + ", so nobody can easily match your two transactions. You can skip " + (back && fixed ? "the random part." : "it.")
    var was = Number(A.was) || 0, told = function(t, s, seen) { return arriveText(t, now, s, seen || true).replace(/^by /, "") }
    if (back && A.cancelled === true && A.stage === "update") out.moved = "A bridge update was cancelled, so your amount goes in the next one. Nobody else can take it."
    else if (back && A.cancelled === true && A.stage === "window") out.moved = "A bridge update was cancelled. Your amount is in the new one now."
    else if (at > 0 && A.slipped === true) out.moved = back ? "The bridge update " + (checking ? "finishes" : "finished") + " later than first expected." : "Logos is slower than usual to see Ethereum."
    out.warn = out.moved !== "" && A.stage !== "window" || (at > 0 && A.slipped === true)
    if (at > 0 && was > at + 1800) out.moved += (out.moved ? " " : "") + "Earlier than before: it was " + told(was, A.was_sure === true, A.was_seen) + "."
    else if (at > 0 && was > 0 && at > was + 1800) out.moved += (out.moved ? " " : "") + "Later than before: it was " + told(was, A.was_sure === true, A.was_seen) + "."
    else if (at > 0 && A.slipped === true && Number(A.first_at) > 0) out.moved += " First expected " + told(A.first_at, false) + "."
    var ready = at > 0 ? arriveText(at - pay, now, sure, undefined, 900) : "" // finer than the arrival, so always before it
    var alone = back && x.service === false // nobody pays out here: when the money arrives is up to the person
    if (alone && at > 0) out.title = "On its way to Ethereum: your turn " + ready.replace(/ (AM|PM)$/, "\u00a0$1")
    if (back && x.helper === false) out.next = "Your next step can't be done on this computer yet. " + (x.helperReason ? String(x.helperReason) : "It has no proof helper.")
    else if (alone) out.next = "Your next step: when it is your turn, open this app and make the proof. This bridge has no payout service yet, so you then finish it yourself, on an Intel or AMD Linux computer with Docker. No rush: it waits for you."
    else out.next = "Your next step: " + (ready === "" ? "when it is your turn, " : sure ? "from " + ready + ", " : "when it is your turn (ready " + ready + "), ") + "open this app and press " + (back ? "\"Pay me out\"" : "\"Receive" + (/^\d/.test(amount) ? " " + amount : "") + "\"") + ". No rush: it waits for you. The money arrives about 15 minutes after you press, not before."
    var part = function(mark, text, planned) { out.details.push({ mark: mark, text: text, label: planned ? "planned, " + planned : "" }) }
    if (back) {
        var st = A.stage === "update" ? 1 : A.stage === "window" ? 2 : A.stage === "recorded" || A.stage === "wait" ? 3 : A.stage === "ready" ? 4 : 0
        var m = function(k) { return st > k ? "done" : st === k ? "now" : "later" }
        part("done", "In a Logos block")
        part(st === 0 ? "later" : m(1), "Logos becoming final, then the bridge's next update, at no fixed time yet" + (st === 1 && A.update_after ? " (an earlier update is being checked until " + arriveText(A.update_after, now, true).replace(/^about /, "") + ")" : ""))
        part(st === 0 ? "later" : m(2), "Safety check" + (win > 0 ? ", " + lengthWord(win).replace("-", " ") + (win >= 120 ? "s" : "") : "") + (st === 2 && A.late === true ? " (over; the update is not finished yet)" : st === 2 && A.window_end ? " (until " + arriveText(A.window_end, now, true) + ")" : ""), "for safety")
        part(st === 0 ? "later" : m(3), (own > 0 ? "The vault's " + lengthWord(own) + " delay, then a random wait" : "Release delay, random") + (A.ready_at ? " (until " + arriveText(A.ready_at, now, true, undefined, 900) + ")" : ", up to 24 hours") + "; you can skip " + (own > 0 ? "the random part" : "it"), "for your privacy")
        part(st === 4 ? "now" : "later", "Making the proof on your computer, about 20 seconds on a recent Mac")
        part("later", alone ? "The payout on Ethereum, which you finish yourself" : "The payout on Ethereum, about 10 minutes")
    } else {
        var si = ["included", "finalized", "waiting", "claimable"].indexOf(A.stage)
        var mi = function(k) { return si < 0 ? "later" : si > k ? "done" : si === k ? "now" : "later" }
        part("done", "In an Ethereum block")
        part(mi(0), "Ethereum becoming final, about 15 minutes")
        part(mi(1), "Seen by Logos, " + (A.pace ? "at no fixed time right now" : "up to 4 hours") + (si === 1 && A.pickup_by ? " (" + arriveText(A.pickup_by, now, true).replace(/^about/, "by about") + ")" : ""))
        part(mi(2), "Private wait, random" + (A.ready_at ? " (until " + arriveText(A.ready_at, now, true, undefined, 900) + ")" : ", 1 to 48 hours") + "; you can skip it", "for your privacy")
        part(mi(3), "Making the proof on your computer, about 11 minutes")
    }
    return out
}

// The Move badge: what needs the person now, or that something arrived.
export function moveBadge(state) {
    if (!state) return ""
    if (state.step === "paid") return "Arrived"
    if (state.step === "claim" || state.step === "approve" || (state.step === "backJob" && state.title === "Approve in your Names app") || (state.step === "backPay" && state.tone !== "muted")) return "Your turn"
    return ""
}

// Withdrawals to show: a plan nobody sent any piece of is a draft, not a payout to wait for. (A plan with one
// piece sent keeps its other pieces.) A burn that was rejected in the wallet never happened either.
export function shownExits(exits) {
    var list = Array.isArray(exits) ? exits : [], begun = {}
    for (var i = 0; i < list.length; i++) if (list[i].plan && list[i].stage !== "planned" && list[i].stage !== "not_sent") begun[list[i].plan] = true
    return list.filter(function(e) { return e.stage !== "not_sent" && (e.stage !== "planned" || begun[e.plan] === true) })
}

// After "Check now" with the same step still on screen: when it was checked, so the press had an answer.
// `news`: the screen already tells of a change (a late or cancelled update), so "nothing new" would contradict it.
// The helper wasn't found wrong: the chain it is checked against couldn't be read.
export function helperUnread(offer) { return !!offer && offer.helper === false && /could not be checked against this bridge/.test(String(offer.helper_reason || "")) }
// The same for the payout service: it wasn't found wrong either. (The module compares again before it hands over anything.)
export function serviceUnread(offer) { return !!offer && offer.available === false && /while Ethereum can't be read/.test(String(offer.reason || "")) }
export function keptOffer(old, offer) {
    var out = Object.assign({}, offer)
    if (helperUnread(offer)) { out.helper = old.helper; out.helper_reason = old.helper_reason }
    if (serviceUnread(offer)) { out.available = old.available; out.reason = old.reason }
    return out
}
function helperWhy(offer) {
    if (helperUnread(offer)) return "Ethereum can't be read right now, so the app couldn't check the proof helper on this computer. Try again in a minute."
    return offer.helper_reason || "This computer has no proof helper."
}

// Which rows of "deposits" or "exits" were read and which weren't, each by itself: an old deposit this app can't read says
// nothing about the one on the page. One that is still being read for the first time is neither.
export function readRows(v) {
    var out = []
    ;((v && v.deposits) || []).forEach(function(d) { if (d && !d.reading) out.push({ key: "dep:" + d.id, ok: d.stage !== "unknown" }) })
    ;((v && v.exits) || []).forEach(function(e) { if (e) out.push({ key: "exit:" + e.id, ok: !(e.arrival && e.arrival.stage === "unread") }) })
    return out
}

// The answer about one payout that couldn't read a chain, though it came.
export function unreadReply(v) {
    if (!v || helperUnread(v.settle_offer) || serviceUnread(v.settle_offer)) return true
    return v.busy === true && !/has not seen this exit root yet/.test(String(v.note || ""))
}

// The app looks at the chains by itself and shows nothing while it does. When that fails, or hasn't worked for three
// minutes, the line in the kept place says so. `good`, `bad`: by what was read, as Main.qml's lookGood has it.
export function lookText(state, good, bad, now) {
    var st = state || {}, g = good || {}, b = bad || {}
    var back = !!st.exitId || String(st.step || "").indexOf("back") === 0
    if (!back && !st.depositId) return ""
    var keys = back ? ["exits", "exit:" + st.exitId, "pay:" + st.exitId] : ["deposits", "dep:" + st.depositId]
    var failed = false, last = 0
    for (var i = 0; i < keys.length; i++) {
        if (b[keys[i]] === true) failed = true
        var t = Number(g[keys[i]]) || 0
        if (t > 0 && (last === 0 || t < last)) last = t
    }
    var at = last > 0 ? localClock(new Date(last)) : ""
    if (failed) return "The chains can't be read right now." + (at !== "" ? " Last read at " + at + "." : "")
    if (last > 0 && Number(now) - last > 180000) return "Last read at " + at + ". Trying again."
    return ""
}

// What a press on Move's buttons is about, as one text: another address, amount, fee, deposit or send-back is another press.
export function moveFacts(state, recipient, plan, relayFee, feeIn) {
    var st = state || {}, step = String(st.step || ""), p = plan || {}, out = [st.depositId || "", st.exitId || "", st.planId || "", st.gets || ""]
    if (step.indexOf("back") === 0) out.push(recipient || "")
    if (step === "backReview") out.push(p.receive_text || "", p.relay_fee_text || "", p.burned_text || "")
    if (step === "claim") out.push(relayFee ? JSON.stringify(relayFee) : "")
    if (step === "amount") out.push(feeIn || "")
    return out.join("|")
}

export function checkedText(atMs, news) {
    if (!(Number(atMs) > 0)) return ""
    return "Checked at " + localClock(new Date(Number(atMs))) + (news ? ". This is how it stands now." : ". Nothing new yet.")
}

function findPartialPlan(exits, seen) {
    var list = Array.isArray(exits) ? exits : []
    var byPlan = {}, order = []
    for (var i = 0; i < list.length; i++) {
        var e = list[i]
        if (!e || !e.plan) continue
        if (!byPlan[e.plan]) {
            byPlan[e.plan] = { planId: String(e.plan), symbol: String(e.symbol || ""), burned: 0, total: 0, burnedCount: 0, plannedCount: 0, unansweredCount: 0 }
            order.push(e.plan)
        }
        var g = byPlan[e.plan]
        var amt = plainNumber(e.denom_text)
        g.total += amt
        if (e.stage === "burned") { g.burned += amt; g.burnedCount += 1 }
        else if (e.stage === "planned") { g.plannedCount += 1 }
        else if (e.stage === "unanswered") { g.unansweredCount += 1 }
    }
    for (var j = order.length - 1; j >= 0; j--) {
        var p = byPlan[order[j]]
        if (p.burnedCount > 0 && p.plannedCount > 0 && p.unansweredCount === 0 && !backFlagFor(seen, p.planId)) {
            return {
                planId: p.planId,
                symbol: p.symbol,
                burnedText: tidyAmount(p.burned),
                totalText: tidyAmount(p.total),
                burnedCount: p.burnedCount,
                remainingCount: p.plannedCount
            }
        }
    }
    return null
}

// Full recipient address for a plan's pieces in exits().
export function planRecipient(exits, planId) {
    if (!planId || !Array.isArray(exits)) return ""
    var pid = String(planId)
    for (var i = 0; i < exits.length; i++) {
        if (exits[i] && String(exits[i].plan || "") === pid && exits[i].eth_to) {
            return String(exits[i].eth_to)
        }
    }
    return ""
}

// Choose which plan id to burn from Move's backBurn button: use rdmPlan only when rdmPlan.id === st.planId.
export function backBurnTarget(stepPlanId, rdmPlan) {
    var target = stepPlanId ? String(stepPlanId) : ""
    if (target === "") return { useRdmPlan: false, planId: "" }
    if (rdmPlan && typeof rdmPlan === "object" && String(rdmPlan.id || "") === target) {
        return { useRdmPlan: true, planId: target }
    }
    return { useRdmPlan: false, planId: target }
}

// A tick for one plan must never count for another: reset rdmConfirm whenever the plan on screen changes,
// preserving it only while temporarily paused for a wallet approval of the same plan.
export function shouldResetRedeemConfirm(prevPlanId, nextPlanId, hasWalletNeeds) {
    var prev = prevPlanId ? String(prevPlanId) : ""
    var next = nextPlanId ? String(nextPlanId) : ""
    if (next === prev) return false
    if (next === "" && hasWalletNeeds === true) return false
    return true
}

function backFlagFor(val, id) {
    if (val === true) return true
    if (val && typeof val === "object" && id) return val[id] === true
    return false
}

// `deposits_open` says "This bridge is closed: <why> Don't send anything to it."; the card's title has said the first part.
function closedWhy(text) {
    var why = String(text || "").replace(/^This bridge is closed: */, "").replace(/ *Don't send anything to it\.$/, "").trim()
    return why === "" ? "New deposits are turned off for this bridge. " : "Why: " + why + " New deposits are turned off. "
}

export function moveStep(input) {
    var s = input && typeof input === "object" ? input : {}
    var backInput = s.back && typeof s.back === "object" ? s.back : null
    var busy = !!s.busy || !!(backInput && backInput.busy)
    // Only this bridge's money: what an earlier bridge holds never moves on here, and is listed on its own pages.
    var deposits = (Array.isArray(s.deposits) ? s.deposits : (s.deposits && Array.isArray(s.deposits.deposits) ? s.deposits.deposits : [])).filter(function(d) { return !isOtherBridgeDeposit(d) })
    var accounts = Array.isArray(s.accounts) ? s.accounts : []
    var job = s.job && typeof s.job === "object" ? s.job : null
    var needs = s.needs && typeof s.needs === "object" ? s.needs : null
    var req = s.request && typeof s.request === "object" ? s.request : null
    var claimPlan = s.claimPlan && typeof s.claimPlan === "object" ? s.claimPlan : null
    var reg = s.registry && typeof s.registry === "object" ? s.registry : null
    var regErr = s.registryError ? String(s.registryError) : ""
    var now = Number(s.now) || 0
    var exits = (Array.isArray(s.exits) ? s.exits : []).filter(function(e) { return !(e && e.elsewhere === true) })
    var payouts = s.payouts && typeof s.payouts === "object" ? s.payouts : {}
    var withdrawals = Array.isArray(s.withdrawals) ? s.withdrawals : []
    if (withdrawals.length === 0 && exits.length > 0) withdrawals = homeWithdrawals(exits, payouts, now)

    var goingBack = !!(job && job.kind === "redeem" && (job.state === "running" || job.state === "paused"))
    var steps = MOVE_STEPS
    function result(step, title, text, button, action, tone, done, depositId, exitId, planId, blockedBy) {
        var act = action || ""
        var blk = blockedBy ? String(blockedBy) : ""
        var btn = act !== "" ? (busy ? "Working…" : (button || "")) : (blk !== "" ? (button || "") : "")
        return {
            step: step,
            steps: steps,
            title: title,
            text: text,
            button: btn,
            label: button || "", // what the button is, also while it says "Working…"
            action: act,
            blockedBy: blk,
            tone: tone,
            progress: { done: done, total: 5 },
            depositId: depositId ? String(depositId) : "",
            exitId: exitId ? String(exitId) : "",
            planId: planId ? String(planId) : ""
        }
    }
    function backStep(step, title, text, button, action, tone, done, exitId, planId, blockedBy) {
        var out = result(step, title, text, button, action, tone, done, "", exitId, planId, blockedBy)
        out.steps = MOVE_BACK_STEPS
        return out
    }
    function back(title, text, button, action, tone, done) {
        return backStep(goingBack ? "backJob" : "back", title, text, button, action, tone, done, "", "")
    }
    function withdrawalNeedsPerson(row) {
        if (!row || row.released === true) return false
        var pay = row.pay || null
        if (!pay) return row.waitsForYou === true
        if (pay.settle && pay.settle.stage === "failed") return !!(pay.settle_offer && pay.settle_offer.available === true)
        var early = backFlagFor(backInput ? backInput.early : false, row.id)
        return payoutStep(pay, early).act !== ""
    }
    function backFromWithdrawal(row) {
        var amt = row.receive || row.amount || ""
        var pay = row.pay || null
        var ex = row.exit || null
        if (!pay && !ex && !backInput) {
            return backStep("back", amt + (row.waitsForYou ? " is waiting for you" : " is on its way to Ethereum"), row.text + " You can close this app and come back.",
                row.waitsForYou ? "Continue" : "See details", "exits", row.waitsForYou ? "accent" : "muted", row.stage || 2, row.id, row.plan)
        }
        var u = ex && ex.update_status ? ex.update_status : null
        var sent = row.amount || amt, arr = ex && ex.arrival ? ex.arrival : null
        var help = s.registry && s.registry.payout_helper ? s.registry.payout_helper : {}
        var way = onItsWay("back", arr, sent, now, { tx: ex ? ex.lez_tx : "", helper: help.here, helperReason: help.reason, service: noPayoutService(s.registry) ? false : undefined })
        var after = function(st) { st.sent = { line: way.line, tx: way.tx }; st.gets = amt !== sent ? amt + ", after the fee" : ""; return st }
        var waitStep = function(step, done, act) {
            var st = after(backStep(step, way.title, way.text, "", "", "muted", done, row.id, row.plan))
            st.way = way
            return st
        }
        // 1. Before Ethereum has recorded the withdrawal (waiting for bridge update or contest window).
        if (!pay || ["burned", "checking", "reading"].indexOf(pay.stage) >= 0) {
            if (arr) return waitStep("back", 2)
            if (u && u.stage === "pending" && Number(u.finalize_at) > 0) {
                var checkUntil = moveWaitTimeText(u.finalize_at, now)
                var remPart = now > 0 && Number(u.finalize_at) > now ? " (" + untilText(u.finalize_at, now) + ")" : ""
                return backStep("back", "Ethereum checks it until " + checkUntil,
                    "Your " + amt + " is in a bridge update. Until " + checkUntil + remPart + " anyone can object to a wrong update. An objection pauses payouts for everyone until it is settled; your amount waits and nobody else can take it. You can close this app and come back.",
                    "", "", "muted", 2, row.id, row.plan)
            }
            return backStep("back", amt + " is on its way to Ethereum",
                "Your " + amt + " left Logos and is waiting for the bridge's next update to carry it to Ethereum. Updates have no fixed times yet. You can close this app and come back.",
                "", "", "muted", 2, row.id, row.plan)
        }
        // 2. The proof is being made here, or the payout service has it.
        if (pay.stage === "proving") {
            return after(backStep("backPaying", "Making your proof", PROVING_TEXT, "", "", "accent", 4, row.id, row.plan))
        }
        if (pay.settle_id && pay.settle && pay.settle.stage === "released") {
            return after(backStep("backPaying", "The payout service says it is paid: looking for the payment on Ethereum",
                "Your " + amt + " is shown as paid once this app sees the payment on Ethereum. Nothing is left for you to do. You can close this app.",
                "", "", "accent", 4, row.id, row.plan))
        }
        if (pay.settle_id && pay.settle && pay.settle.stage !== "failed") {
            var eta = payoutEta(pay, now)
            return after(backStep("backPaying", "On its way to Ethereum: " + (!eta ? "the payout usually takes about 10 minutes" : eta.late ? "later than usual" : "can arrive " + eta.when),
                (pay.settle_note ? String(pay.settle_note) + " " : "The payout service has your proof. ") + (!eta ? "" : eta.late ? "It was expected " + eta.when + ". The app keeps asking, and if the service gives up you can try again here. " : (eta.vault ? "The vault's own planned delay is not over yet, and nobody can skip it. " : "") + "That is an estimate: a payout usually takes about 10 minutes" + (eta.vault ? " after it. " : ". ")) + "Until Ethereum pays it to your address, your " + amt + " stays in the bridge's vault, and nobody else can take it. Nothing is left for you to do. You can close this app.",
                "", "", "accent", 4, row.id, row.plan))
        }
        var offer = pay.settle_offer || {}
        var rd = pay.release_delay
        var recorded = pay.stage === "recorded" || pay.stage === "proved"
        var waits = !!(rd && rd.waiting && !rd.override_recorded)
        // 3. No helper that fits this bridge: nobody can pay out, and no service is offered the secret instead.
        if (recorded && offer.helper === false && !pay.receipt) {
            return after(backStep("back", "This computer can't make your proof yet",
                "Ethereum has your " + amt + ". It does not expire, and nobody else can take it. " + helperWhy(offer),
                "Check again", "helper", "muted", waits ? 3 : 4, row.id, row.plan))
        }
        // 4. No payout service right now: the proof can still be made, and the person can finish alone.
        if (recorded && offer.available !== true) {
            var canProve = !pay.receipt && offer.helper === true
            var none = noPayoutService(s.registry)
            var closed = backStep(canProve ? "backPay" : "back", none ? "Ethereum has it: you finish it yourself" : serviceUnread(offer) ? "The payout service can't be checked right now" : "Nobody pays out right now",
                "Ethereum knows about your withdrawal, but " + (none ? "this bridge has no payout service yet" : serviceUnread(offer) ? "the app can't read Ethereum to check the payout service" : "no payout service is open right now") + ". Your " + amt + " is safe. Only you can ask for it. Check again later" + (offer.finish_alone ? ", or finish alone." : "."),
                canProve ? "Make the proof" : "", canProve ? "backPay" : "", "muted", waits ? 3 : 4, row.id, row.plan)
            closed.alone = finishAloneText(pay)
            return after(closed)
        }
        // 5. Random privacy wait before asking for payout.
        var early = backFlagFor(backInput ? backInput.early : false, row.id)
        if (recorded && !pay.settle_id && waits && !early) {
            if (arr) return waitStep("backWait", 3)
            var waitUntil = moveWaitTimeText(rd.ready_at, now)
            var waitIn = Number(rd.ready_at) > 0 && now > 0 ? " (" + untilText(rd.ready_at, now) + ")" : ""
            return backStep("backWait", waitUntil ? "Wait until " + waitUntil : "Wait before payout",
                "Your " + amt + " is ready on Ethereum. Wait until " + (waitUntil || "later") + waitIn + " before asking for the payout. This random wait is planned, because a payout right after a send-back is easy to match. You can close this app and come back then.",
                "", "", "muted", 3, row.id, row.plan)
        }
        // 6. The payout or the proof stopped: why, that nothing is lost, and Try again.
        var stopped = pay.settle && pay.settle.stage === "failed" ? (pay.settle.error ? String(pay.settle.error) : "The payout service did not finish it.")
            : pay.prove_error ? String(pay.prove_error.message || pay.prove_error) : ""
        // Asked again and refused: the note below the text says why. The older reason would stand beside it as if it were the same.
        if (stopped !== "" && backInput && backInput.askErrors && backInput.askErrors[row.id]) {
            return after(backStep("backPay", "The payout stopped", "Your " + amt + " is safe. Only you can ask for it.",
                "Try again", "backPay", "bad", 4, row.id, row.plan))
        }
        if (stopped !== "") {
            stopped = stopped.charAt(0).toUpperCase() + stopped.slice(1)
            if (!/[.]$/.test(stopped)) stopped += "."
            return after(backStep("backPay", pay.settle && pay.settle.stage === "failed" ? "The payout stopped" : "The proof stopped",
                stopped + " Your " + amt + " is safe. Only you can ask for it.",
                "Try again", "backPay", "bad", 4, row.id, row.plan))
        }
        // 7. Payout can be asked for.
        if (pay.stage === "releasable") {
            return after(backStep("backPay", amt + " is waiting for you",
                "Your " + amt + " is ready to release on Ethereum.",
                "Copy the release code", "backPay", "accent", 4, row.id, row.plan))
        }
        return after(backStep("backPay", "Your next step: get your " + amt, PAYOUT_ASK_TEXT,
            "Pay me out", "backPay", "accent", 4, row.id, row.plan))
    }

    // 0. The way back to Ethereum, while the wallet works on it.
    if (goingBack) {
        if (job.waiting_for_block === true)
            return back("Sent to Logos", "Your wallet sent it. Waiting for a Logos block usually takes a minute or two. Nothing to press.", "", "", "muted", 1)
        if (job.phase === "approve")
            return back("Approve in your Names app", "Open your Names app and approve sending your tokens back to Ethereum. This screen continues on its own.", job.can_cancel !== false ? "Cancel" : "", job.can_cancel !== false ? "cancel" : "", "accent", 0)
        return back("Creating your proof", "Your computer proves that these tokens leave Logos. This usually takes about " + moveProveEstimateText(job) + ". Keep this app open until it finishes.", job.can_cancel === true ? "Cancel" : "", job.can_cancel === true ? "cancel" : "", "accent", 1)
    }

    // 1. Running or paused job always wins.
    if (job && (job.state === "running" || job.state === "paused")) {
        var jDepId = job.subject ? String(job.subject) : (job.meta && job.meta.deposit ? String(job.meta.deposit) : "")
        if (job.waiting_for_block === true) {
            return result(
                "sent",
                "Sent to Logos",
                "Your claim was sent to the Logos network. Waiting for it to appear in a block usually takes a minute or two. You do not need to press anything.",
                "",
                "",
                "muted",
                4,
                jDepId
            )
        }
        if (job.phase === "approve") {
            var appCanCancel = job.can_cancel !== false
            return result(
                "approve",
                "Approve in your Names app",
                "Open your Names app and approve the request. Keep this app open. It continues on its own once you approve.",
                appCanCancel ? "Cancel" : "",
                appCanCancel ? "cancel" : "",
                "accent",
                4,
                jDepId
            )
        }
        var proveCanCancel = job.can_cancel === true
        if (job.state === "paused") {
            return result(
                "proving",
                "Paused while memory is low",
                "Proof creation paused to save memory on this computer. It resumes on its own when memory is free.",
                proveCanCancel ? "Cancel" : "",
                proveCanCancel ? "cancel" : "",
                "accent",
                4,
                jDepId
            )
        }
        return result(
            "proving",
            "Creating your proof",
            "Your computer is checking the deposit and building a proof. This usually takes about " + moveProveEstimateText(job) + ". Keep this app open until it finishes.",
            proveCanCancel ? "Cancel" : "",
            proveCanCancel ? "cancel" : "",
            "accent",
            4,
            jDepId
        )
    }

    // 2. Pending wallet approval (`needs`) beats deposits and everything below.
    if (needs) {
        var nState = needs.request && needs.request.state ? String(needs.request.state) : "pending"
        var nKind = needs.needs ? String(needs.needs) : ""
        var nDone = (nKind === "connect" || nKind === "private_account" || nKind === "network") ? 0
            : (nKind === "secret" || nKind === "token_source") ? 1
            : 4
        if (needs.back === true) { steps = MOVE_BACK_STEPS; nDone = 0 } // asked on the way back to Ethereum
        else if (moveDepositRank(moveBestDeposit(deposits)) >= 3) nDone = Math.max(nDone, 3) // asked for a claim: the bar never goes back
        if (nState === "rejected") {
            return result(
                "approve",
                "Approval was declined",
                "Nothing was signed or sent. Try again when you are ready.",
                "Try again",
                "retry",
                "accent",
                nDone,
                ""
            )
        }
        if (nState === "expired" || nState === "cancelled") {
            return result(
                "approve",
                "Approval timed out",
                "The request closed before it was approved. Nothing was sent. Try again to send a new request.",
                "Try again",
                "retry",
                "accent",
                nDone,
                ""
            )
        }
        var nTitle = "Approve in your Names app"
        var nText = "Open your Names app and approve the request. This screen continues on its own once you approve."
        if (nKind === "connect") {
            nTitle = "Approve connection in Names"
            nText = "Open your Names app and approve connecting this app. This screen continues on its own once you approve."
        } else if (nKind === "private_account") {
            nTitle = "Share an account in Names"
            nText = "Open your Names app and share a private account for receiving tokens. This screen continues on its own once you approve."
        } else if (nKind === "public_account") {
            nTitle = "Share your account in Names"
            nText = "Open your Names app and share the public account for this deposit. This screen continues on its own once you approve."
        } else if (nKind === "secret") {
            nTitle = "Approve a key in Names"
            nText = "Open your Names app and approve what this app asks for: the key for this transfer, and maybe the list of your bridged tokens. Neither moves any money. This screen continues on its own once you approve."
        } else if (nKind === "token_source") {
            nTitle = "Approve bridged tokens in Names"
            nText = "Open your Names app so your wallet can list bridged tokens. This screen continues on its own once you approve."
        } else if (nKind === "network") {
            nTitle = "Switch network in Names"
            nText = "Open your Names app and switch to the Logos network. This screen continues on its own once you switch."
        } else if (nKind === "programs") {
            nTitle = "Approve the bridge in Names"
            nText = "Open your Names app and approve the bridge steps. This screen continues on its own once you approve."
        }
        return result("approve", nTitle, nText, "Cancel", "cancel", "accent", nDone, "")
    }

    // 2b. Opening "back" by hand wins over everything except a running job and `needs`.
    var seen = backInput && backInput.seen && typeof backInput.seen === "object" ? backInput.seen : null
    if (backInput && backInput.error && /didn't answer|unanswered/i.test(String(backInput.error))) {
        var errPlanId = backInput.plan && backInput.plan.id ? String(backInput.plan.id) : ""
        var errExitId = ""
        for (var eui = 0; eui < exits.length; eui++) {
            if (exits[eui] && exits[eui].stage === "unanswered" && (!errPlanId || String(exits[eui].plan || "") === errPlanId) && !backFlagFor(seen, exits[eui].id)) {
                errExitId = String(exits[eui].id || "")
                if (!errPlanId && exits[eui].plan) errPlanId = String(exits[eui].plan)
                break
            }
        }
        return backStep("back", "Check your Names app",
            "Your wallet didn't say whether it was sent. Look in your Names app before you send it again.",
            "I looked, go on", "backSeen", "warn", 0, errExitId, errPlanId)
    }
    if (backInput && backInput.open === true) {
        if (backInput.plan && typeof backInput.plan === "object") {
            var plan = backInput.plan
            var planAmt = (plan.amount_text ? String(plan.amount_text) : "") + (plan.symbol ? " " + String(plan.symbol) : "")
            if (plan.blocked || plan.exits_possible === false) {
                return backStep("backReview", planAmt ? "Send back " + planAmt : "Send back to Ethereum",
                    String(plan.blocked || "This bridge cannot pay out on Ethereum right now."),
                    "", "", "bad", 0, "", plan.id)
            }
            var pieces = Array.isArray(plan.pieces) ? plan.pieces : []
            var leftPieces = 0
            for (var pi = 0; pi < pieces.length; pi++) {
                if (!pieces[pi] || pieces[pi].burned !== true) leftPieces += 1
            }
            if (leftPieces === 0 && pieces.length > 0) leftPieces = pieces.length
            var reviewText = "There is no arrival time yet: it goes with the bridge's next update, and updates have no fixed times yet. After that come " + plannedWaits(reg) + ". An objection pauses payouts for everyone until it is settled; your amount waits and nobody else can take it. " + (noPayoutService(reg) ? "You come back once: without that nothing arrives." : "You come back once, to press \"Pay me out\": without that nothing arrives.")
            if (leftPieces > 1) reviewText += " This moves in " + leftPieces + " pieces, and each piece needs its own approval in your Names app."
            var planPrivacy = (plan.privacy && typeof plan.privacy === "object")
                ? plan.privacy
                : (backInput.privacy && typeof backInput.privacy === "object" ? backInput.privacy : null)
            var needsBox = !!planPrivacy && burnNeedsTick(planPrivacy, noProofHelper(plan) || backInput.noHelper === true) && backInput.confirm !== true
            var canBurn = !!planPrivacy && !needsBox
            var burnBtn = leftPieces > 1 ? "Send the next piece" : (planAmt ? "Send back " + planAmt : "Send back")
            return backStep("backReview", planAmt ? "Send back " + planAmt : "Send back to Ethereum", reviewText,
                (canBurn || needsBox) ? burnBtn : "", canBurn ? "backBurn" : "", "ink", 0, "", plan.id,
                needsBox ? "Tick the box first." : "")
        }
        var heldOk = backHasHeldDenom(backInput)
        var toStr = String(backInput.to || "").trim()
        var toOk = toStr !== "" && !backInput.toProblem && ethAddressProblem(toStr) === ""
        var amtHelp = backInput.reading
            ? redeemReadingText(backInput.reading)
            : heldOk
                ? "Choose how much to send back and the Ethereum address that receives it. Moving a fixed amount makes you harder to match."
                : "You do not hold a movable amount of bridged tokens on Logos right now."
        return backStep("backAmount", "Send back to Ethereum", amtHelp,
            heldOk && !backInput.reading ? "Continue" : "", heldOk && toOk ? "backPlan" : "", "ink", 0, "", "",
            heldOk && !toOk && !backInput.reading ? "Type the Ethereum address first." : "")
    }

    // 2c. A withdrawal job that was rejected, expired, cancelled, or failed before leaving LEZ.
    if (job && job.kind === "redeem" && (job.state === "cancelled" || job.state === "failed")) {
        if (job.state === "cancelled" || (job.error && job.error.code === "wallet_rejected")) {
            return backStep("backJob", "Not sent back",
                "Your tokens are still in your Logos account. Try again when you are ready.",
                "Try again", "backRetry", "muted", 0, "", job.subject || "")
        }
        return backStep("backJob", "Could not send back", backFailedText(job.error),
            "Try again", "backRetry", "bad", 0, "", job.subject || "")
    }

    // 3. A finished claim job shows what arrived, with "Move more".
    if (job && job.state === "done" && (!job.kind || job.kind === "claim")) {
        var doneDepId = job.subject ? String(job.subject) : (job.meta && job.meta.deposit ? String(job.meta.deposit) : "")
        var doneDep = moveFindDeposit(deposits, doneDepId)
        var doneAmt = moveAmountLabel(doneDep)
        var donePublic = !!(doneDep && doneDep.account_kind === "public")
        var doneText = job.dry_run === true
            ? "The test check finished. Nothing was sent on the network."
            : donePublic
                ? "It is yours to use now, in your public account."
                : "It is yours to use now, in your private account."
        return result(
            "done",
            job.dry_run === true ? "The test check finished" : "Complete: " + (doneAmt || "your tokens") + (doneAmt ? " is" : " are") + " in your Logos account",
            doneText,
            "Move more",
            "again",
            "ok",
            5,
            doneDepId
        )
    }

    // 3a. A withdrawal under way, unanswered burn, or partial multi-piece plan.
    // A payout that needs the person and a deposit that is claimable go before unanswered burns,
    // partial plans, and waiting withdrawals.
    var open1 = null
    for (var w = 0; w < withdrawals.length; w++) {
        if (withdrawals[w].released === true) continue
        if (!open1 || (withdrawalNeedsPerson(withdrawals[w]) && !withdrawalNeedsPerson(open1))) open1 = withdrawals[w]
    }
    var nextDep = moveBestDeposit(deposits)
    var nextDepId = nextDep && nextDep.id ? String(nextDep.id) : ""
    var nextDepPlanMatches = !!(nextDep && claimPlan && (!claimPlan.deposit || !nextDepId || claimPlan.deposit.id === nextDepId))
    var nextDepPlanWaiting = !!(nextDepPlanMatches && claimPlan.claim_early === true && !(claimPlan.claim_delay && claimPlan.claim_delay.override_recorded))
    var depClaimable = !!(nextDep && nextDep.stage === "claimable" && !nextDepPlanWaiting)
    if (open1 && withdrawalNeedsPerson(open1)) {
        return backFromWithdrawal(open1)
    }
    if (!depClaimable) {
        for (var ui = 0; ui < exits.length; ui++) {
            if (exits[ui] && exits[ui].stage === "unanswered" && !backFlagFor(seen, exits[ui].id)) {
                return backStep("back", "Check your Names app",
                    "Your wallet didn't say whether it was sent. Look in your Names app before you send it again.",
                    "I looked, go on", "backSeen", "warn", 0, exits[ui].id || "", exits[ui].plan || "")
            }
        }
        var partial = findPartialPlan(exits, seen)
        if (partial) {
            var partPlan = (backInput && backInput.plan && String(backInput.plan.id || "") === partial.planId) ? backInput.plan : null
            var partBlocked = !!(partPlan && (partPlan.blocked || partPlan.exits_possible === false))
            var partPrivacy = (partPlan && partPlan.privacy && typeof partPlan.privacy === "object")
                ? partPlan.privacy
                : (backInput && backInput.privacy && typeof backInput.privacy === "object" ? backInput.privacy : null)
            var partNeedsBox = !partBlocked && !!partPrivacy && burnNeedsTick(partPrivacy, noProofHelper(partPlan) || !!(backInput && backInput.noHelper === true)) && !(backInput && backInput.confirm === true)
            var partCanBurn = !partBlocked && !!partPrivacy && !partNeedsBox
            return backStep("backReview",
                "Sent back " + partial.burnedText + " of " + partial.totalText + (partial.symbol ? " " + partial.symbol : ""),
                partBlocked
                    ? String(partPlan.blocked || "This bridge cannot pay out on Ethereum right now.")
                    : "Each piece needs its own approval in your Names app. " + plural(partial.remainingCount, "piece", "pieces") + " left to send. Pieces already sent are being followed.",
                (partCanBurn || partNeedsBox) ? "Send the next piece" : "", partCanBurn ? "backBurn" : "",
                partBlocked ? "bad" : "accent", 1, "", partial.planId,
                partNeedsBox ? "Tick the box first." : "")
        }
        if (open1) {
            return backFromWithdrawal(open1)
        }
    }
    // Paid while the person was here: said until they go on.
    for (var p1 = 0; p1 < withdrawals.length; p1++)
        if (!nextDep && withdrawals[p1].released === true && (withdrawals[p1].id === s.justPaid || (withdrawals[p1].exit && withdrawals[p1].exit.arrival_new === true))) {
            return backStep("paid", "Complete: " + (withdrawals[p1].receive || withdrawals[p1].amount) + " is in your Ethereum account", withdrawals[p1].text + (withdrawals[p1].receive && withdrawals[p1].amount && withdrawals[p1].receive !== withdrawals[p1].amount ? " You sent " + withdrawals[p1].amount + "; the difference is the fee." : ""), "Move more", "again", "ok", 5, withdrawals[p1].id, withdrawals[p1].plan)
        }

    // 4. Furthest unfinished deposit in `deposits` (beats closed/offline and unsent requests).
    var dep = moveBestDeposit(deposits)
    if (dep) {
        var depId = dep.id ? String(dep.id) : ""
        var depAmt = moveAmountLabel(dep)
        var depPublic = dep.account_kind === "public"
        var planMatches = claimPlan && (!claimPlan.deposit || !depId || claimPlan.deposit.id === depId)
        var planWaiting = planMatches && claimPlan.claim_early === true && !(claimPlan.claim_delay && claimPlan.claim_delay.override_recorded)

        if (planMatches && claimPlan.ok === false && claimPlan.error && claimPlan.error.code === "already_claimed") {
            return result(
                "done",
                "Complete: " + (depAmt || "your tokens") + (depAmt ? " is" : " are") + " in your Logos account",
                depPublic ? "It is yours to use now, in your public account." : "It is yours to use now, in your private account.",
                "Move more",
                "again",
                "ok",
                5,
                depId
            )
        }

        var wayIn = onItsWay("in", dep.arrival || null, depAmt || "your deposit", now, { tx: dep.tx })
        var afterIn = function(st) { if (depAmt) st.sent = { line: wayIn.line, tx: wayIn.tx }; return st }
        var waitIn2 = function(step, done) {
            var st = afterIn(result(step, wayIn.title, wayIn.text, "", "", "muted", done, depId))
            st.way = wayIn
            return st
        }

        if (dep.stage === "claimable" && !planWaiting) {
            var claimTitle = depAmt ? "Ready to receive " + depAmt : "Ready to receive"
            var claimTarget = depPublic ? "your public Logos account" : "your private Logos account"
            var claimText = "Your wait is over. Claiming sends " + (depAmt || "your tokens") + " to " + claimTarget + ". Your computer will create a proof, which takes about 11 minutes."
            var claimBtn = depAmt ? "Receive " + depAmt : "Receive tokens"
            return afterIn(result("claim", claimTitle, claimText, claimBtn, "claim", "accent", 4, depId))
        }

        if (dep.stage === "waiting" || dep.stage === "anchored" || planWaiting) {
            if (dep.arrival && dep.stage === "waiting") return waitIn2("waiting", 3)
            var readyAt = Number(dep.claim_after) || (planMatches ? claimReadyAt(claimPlan) : 0)
            var whenStr = moveWaitTimeText(readyAt, now)
            var waitTitle = whenStr ? "Wait until " + whenStr : "Wait before claiming"
            var waitWhere = depPublic ? " before claiming into your public account." : " before claiming."
            var waitLine = whenStr
                ? "Wait until " + whenStr + (now > 0 ? " (" + untilText(readyAt, now) + ")" : "") + waitWhere
                : "Wait a few hours" + waitWhere
            var waitText = "Your " + (depAmt || "deposit") + " is ready on Logos. " + waitLine + " This random wait is planned, because a claim right after a deposit is easy to match. You can close this app and come back then."
            return result("waiting", waitTitle, waitText, "", "", "muted", 3, depId)
        }

        if ((dep.stage === "finalized" || dep.stage === "included") && dep.arrival) return waitIn2("arriving", 2)

        if (dep.stage === "finalized") {
            var finTitle = depAmt ? "Waiting for Logos to see " + depAmt : "Waiting for Logos"
            var finText = "Your deposit is final on Ethereum. Waiting for Logos to pick it up usually takes up to 4 hours. You can close this app and come back later."
            return result("arriving", finTitle, finText, "", "", "muted", 2, depId)
        }

        if (dep.stage === "included") {
            var incTitle = depAmt ? "Your " + depAmt + " is arriving" : "Your deposit is arriving"
            var incText = "Ethereum has your deposit. Waiting for it to become final takes about 15 minutes. After that, Logos picks it up in up to 4 hours. You can close this app and come back later."
            return result("arriving", incTitle, incText, "", "", "muted", 2, depId)
        }

        // Unknown stage falls back to arriving and never throws.
        var unkTitle = depAmt ? "Checking your " + depAmt : "Checking your deposit"
        var unkText = "Your deposit is on its way. Waiting for Ethereum takes about 15 minutes. After that, Logos picks it up in up to 4 hours."
        return result("arriving", unkTitle, unkText, "", "", "muted", 2, depId)
    }

    // 5. A made deposit request that nobody sent on Ethereum yet.
    if (req) {
        var reqAmt = moveAmountLabel(req)
        var reqDepId = req.deposit && req.deposit.id ? String(req.deposit.id) : ""
        var reqPublic = req.account_kind === "public" || (req.deposit && req.deposit.account_kind === "public")
        var reqTitle = reqAmt ? "Send " + reqAmt + " from Ethereum" : "Send from Ethereum"
        var reqText = reqPublic
            ? "Scan this code or copy the request into your Ethereum wallet. This deposit goes to a public Logos account. This screen follows by itself, within a minute after you send: don't send twice."
            : "Scan this code or copy the request into your Ethereum wallet. This screen follows by itself, within a minute after you send: don't send twice."
        if (req.total_text && req.denom_text && plainNumber(req.total_text) > plainNumber(req.denom_text))
            reqText += " It sends " + req.total_text + " " + (req.symbol || "") + ": the amount and the bridge's fee."
        return result("send", reqTitle, reqText, "Copy request", "copy", "accent", 1, reqDepId)
    }

    // 6. Starting a new deposit: loading, offline, and closed stop only NEW deposits.
    if (!reg) {
        if (regErr !== "") {
            var noEth = /could not reach Ethereum\b|could not reach the Ethereum RPC|the Ethereum RPC \S+ (did not answer|failed)/i.test(regErr)
            return result(
                "offline",
                noEth ? "Cannot reach Ethereum" : "Cannot reach the bridge",
                noEth ? "No Ethereum server answers right now. Nothing was sent. Check your internet connection and try again." : "The bridge did not answer right now. Nothing was sent. Check your connection and try again.",
                "Try again",
                "retry",
                "bad",
                0,
                ""
            )
        }
        return result(
            "loading",
            "Checking the bridge",
            "Reading Ethereum and Logos. This takes a few seconds, or up to a minute when they are slow.",
            "",
            "",
            "muted",
            0,
            ""
        )
    }

    var open = reg.deposits_open
    if (!open || open.ok !== true) {
        var code = open && open.code ? String(open.code) : ""
        if (code === "closed") {
            return result(
                "closed",
                "This bridge is closed",
                closedWhy(open.text) + "Do not send tokens to it.",
                "",
                "",
                "bad",
                0,
                ""
            )
        }
        if (code === "old_verifier" || code === "gate_stopped" || code === "wrong_bridge") {
            return result(
                "closed",
                "Do not deposit into this bridge",
                "New deposits are turned off on this bridge.",
                "",
                "",
                "bad",
                0,
                ""
            )
        }
        if (code === "deposits_frozen" || code === "mint_frozen") {
            return result(
                "closed",
                "The bridge is paused",
                "New deposits are paused right now. Nothing was sent. Check again later.",
                "Check again",
                "retry",
                "bad",
                0,
                ""
            )
        }
        if (code === "light_client_stale" || code === "light_client_stopped") {
            return result(
                "closed",
                "Logos is behind on Ethereum",
                code === "light_client_stopped" ? "Logos lost track of Ethereum and can't see new deposits until the people who run this bridge bring it up to date. Wait before sending new tokens." : "Logos has not heard from Ethereum recently, and nobody can say yet when it will. Wait before sending new tokens.",
                "Check again",
                "retry",
                "bad",
                0,
                ""
            )
        }
        if (code === "gate_disputed") {
            return result(
                "closed",
                "The bridge is paused",
                "Bridge updates are paused while a check finishes. Wait until it settles before sending new tokens.",
                "Check again",
                "retry",
                "bad",
                0,
                ""
            )
        }
        if (code === "ethereum_unread") {
            return result("closed", "Cannot reach Ethereum", "This app can't read Ethereum right now. Nothing was sent. Check your internet connection and try again.",
                "Check again", "retry", "bad", 0, "")
        }
        return result(
            "closed",
            "Deposits are off right now",
            "This app could not check both sides of the bridge. Nothing was sent. Try again in a moment.",
            "Check again",
            "retry",
            "bad",
            0,
            ""
        )
    }

    // 7. Connect wallet.
    var isConnected = s.connected === true || (s.connected === undefined && accounts.length > 0)
    if (!isConnected) {
        return result(
            "connect",
            "Connect your wallet",
            "Connect your Names Wallet so this app knows where to send your tokens on Logos.",
            "Connect wallet",
            "connect",
            "accent",
            0,
            ""
        )
    }

    // 8. Pick amount.
    var hasPrivate = false
    for (var ai = 0; ai < accounts.length; ai++) {
        if (accounts[ai] && accounts[ai].kind === "private") {
            hasPrivate = true
            break
        }
    }
    var publicOnly = accounts.length > 0 && !hasPrivate
    var amountText = publicOnly
        ? "Choose one of the fixed amounts below. Your tokens will arrive in your public Logos account."
        : "Choose one of the fixed amounts below. Moving the same amount as other people helps hide which transfer is yours."
    if (claimFee(reg.lez).self) amountText += " This bridge doesn't pay Logos's network fee: have a little LEZ in your account before you send."
    amountText += " It arrives in 1 to 3 days with the random wait that makes you harder to match, or in about 4 hours without it. Coming back later has no fixed time yet and takes longer than a day, for a small fee."
    return result("amount", "How much?", amountText, "Continue", "make", "ink", 1, "")
}
