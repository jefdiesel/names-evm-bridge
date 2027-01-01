// node modules/lez_bridge_ui/logic.test.mjs
import assert from "node:assert/strict"
import { readdirSync, readFileSync } from "node:fs"
import * as L from "./qml/logic.mjs"

process.env.TZ = "UTC" // the pages show this computer's own time
let n = 0
function t(name, f) { f(); n++; console.log("ok", name) }

t("ids are shortened in the middle", () => {
    assert.equal(L.shortId("2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC"), "2if1EJ…6HUC")
    assert.equal(L.shortId("0x12"), "0x12")
})
t("a withdrawal's payout says one next thing, and never offers a step that can't work", () => {
    const offer = { available: true }
    assert.equal(L.payoutStep(null).act, "")
    assert.equal(L.payoutStep({ stage: "burned", settle_offer: offer }).act, "", "Ethereum has not recorded it")
    assert.equal(L.payoutStep({ stage: "recorded", settle_offer: offer }).act, "settle")
    assert.equal(L.payoutStep({ stage: "recorded", settle_offer: { available: false, reason: "None." } }).act, "")
    // No helper that fits: nothing to press, whatever a service offers (it used to be handed the secret).
    const none = L.payoutStep({ stage: "recorded", receipt: null, settle_offer: { available: true, helper: false, helper_reason: "It is made for bridge v8." } })
    assert.deepEqual([none.act, none.button], ["", ""])
    assert.match(none.text, /made for bridge v8/)
    // No service: the proof can still be made, then the person finishes alone.
    const shut = { stage: "recorded", settle_offer: { available: false, helper: true, finish_alone: "You can finish without any service." } }
    assert.equal(L.payoutStep(shut).act, "prove")
    assert.match(L.payoutStep({ ...shut, stage: "proved", receipt: { path: "/x/receipt.bin" } }).text, /finish without any service\. Your proof: \/x\/receipt\.bin/)
    assert.equal(L.payoutStep({ ...shut, stage: "proved", receipt: { path: "/x/receipt.bin" } }).act, "")
    assert.equal(L.payoutStep({ stage: "recorded", settle_id: "s1", settle: { stage: "proving", text: "x" }, settle_offer: offer }).act, "", "handed over once")
    assert.equal(L.payoutStep({ stage: "recorded", settle_id: "s1", settle: { stage: "failed", error: "Lost." }, settle_offer: offer }).act, "settle")
    const waits = { stage: "recorded", settle_offer: offer, release_delay: { waiting: true, ready_at: 1794665100 } }
    assert.equal(L.payoutStep(waits).act, "", "the random wait holds")
    assert.equal(L.payoutStep(waits, true).act, "settle", "unless the person skips it")
    assert.equal(L.payoutStep({ stage: "releasable" }).act, "code")
    // The service is paying: no release code beside it. When it gave up, the code is the way to finish.
    const paying = { stage: "releasable", settle_id: "s1", settle: { stage: "releasing", text: "Sending the release on Ethereum." }, settle_offer: offer }
    assert.deepEqual([L.payoutStep(paying).word, L.payoutStep(paying).act, L.payoutStep(paying).text], ["Being paid out", "", "Sending the release on Ethereum."])
    assert.equal(L.payoutStep({ ...paying, settle: { stage: "failed", error: "Lost." } }).act, "code")
    // Paid by someone else, not seen on Ethereum yet: the note is said, not the service's "Released".
    assert.equal(L.payoutStep({ ...paying, settle: { stage: "released", text: "Released on Ethereum." }, settle_note: "Looking for that payment." }).text, "Looking for that payment.")
    assert.equal(L.payoutStep({ stage: "released", released_tx: "0x" + "ab".repeat(32) }).act, "")
})
t("no deposit without a clear yes", () => {
    assert.equal(L.depositsClosedTitle({ ok: false, code: "closed" }), "Deposits are off")
    assert.equal(L.depositsClosedTitle({ ok: false, code: "lez_unreachable" }), "Deposits are off until this can be checked")
    assert.equal(L.depositsClosedTitle(null), "Deposits are off until this can be checked")
})
t("durations read naturally", () => {
    assert.equal(L.durationText(0), "none")
    assert.equal(L.durationText(null), "none")
    assert.equal(L.durationText(1), "1 s")
    assert.equal(L.durationText(671), "11 min")
    assert.equal(L.durationText(86400), "24 h")
    assert.equal(L.clockText(292), "4:52")
    assert.equal(L.elapsedText(0), "1 s")
    assert.equal(L.elapsedText(-0.4), "1 s")
    assert.equal(L.elapsedText(null), "1 s")
    assert.equal(L.elapsedText(671), "11 min")
})
t("privacy levels have words and shapes, not just colours", () => {
    for (const lvl of ["private", "reduced", "exposed"]) {
        const look = L.privacyLook(lvl)
        assert.ok(look.word.length > 3 && look.glyph.startsWith("shield"))
    }
    assert.notEqual(L.privacyLook("private").glyph, L.privacyLook("exposed").glyph)
})
t("phases are in the contract's order", () => {
    assert.deepEqual(L.PHASES.map(p => p.key), ["fetch", "simulate", "prove", "submit", "confirm"])
    assert.equal(L.phaseIndex("prove"), 2)
    assert.equal(L.phaseIndex("done"), 5)
})
t("a Names Wallet job starts with the person's approval", () => {
    assert.deepEqual(L.WALLET_PHASES.map(p => p.key), ["approve", "simulate", "prove", "submit", "confirm"])
    assert.equal(L.needsTitle("token_source"), "Approve the bridged tokens in your Names Wallet")
    assert.equal(L.errorTitle("wallet_check"), "Your Names Wallet stopped this call")
    assert.equal(L.requestWords("pending"), "Waiting for you in the Names app")
})
t("the estimate bar never fills before the job ends", () => {
    assert.equal(L.estimateFraction(2000, 671), 0.97)
    assert.equal(L.estimateFraction(0, 0), 0)
    assert.ok(Math.abs(L.estimateFraction(292, 671) - 0.435) < 0.001)
})
t("every CLI error code has a title", () => {
    for (const c of ["already_claimed", "anchor_not_finalized", "minting_frozen", "bad_denomination", "cap_exceeded", "token_not_registered", "proof_invalid"])
        assert.notEqual(L.errorTitle(c), "Something went wrong")
})
t("address and amount checks while typing", () => {
    assert.equal(L.ethAddressProblem(""), "")
    assert.match(L.ethAddressProblem("37a4"), /starts with 0x/)
    assert.match(L.ethAddressProblem("0x37a4"), /Too short/)
    assert.equal(L.ethAddressProblem("0x37a46E7334Dd061E0C7E2298247EE9278d0d321F"), "")
    assert.equal(L.amountProblem("1,250.5", 6), "")
    assert.match(L.amountProblem("1.1234567", 6), /6 decimals/)
    assert.match(L.amountProblem("1e6", 6), /digits/)
    for (const good of ["1,000", "12 500", "1,000,000.5", "0.01", " 100 ", "1000"]) assert.equal(L.amountProblem(good, 18), "", good)
    for (const comma of ["0,01", "0,1", "1,5", "0,100", "1,30", "1.000,50", ",5"]) assert.match(L.amountProblem(comma, 18), /with a point, as in 0\.01/, comma)
})
t("caps colour by use", () => {
    assert.equal(L.capTone(2.6), "ok")
    assert.equal(L.capTone(75), "warn")
    assert.equal(L.capTone(95), "bad")
    assert.equal(L.capWidth(0), 0)
    assert.equal(L.capWidth(0.2), 0.01)
})
t("choices carry only what was chosen", () => {
    assert.deepEqual(L.choices("claim", { reveal_recipient: true, claim_early: false }, false), { flow: "claim", reveal_recipient: true })
    assert.deepEqual(L.choices("claim", {}, true), { flow: "claim", confirm_weaker: true })
    assert.deepEqual(L.choices("claim", { anonymity_set: 3 }, false), { flow: "claim", anonymity_set: 3 })
    assert.deepEqual(L.choices("claim", { recent_others: 0 }, false), { flow: "claim", recent_others: 0 })
    assert.deepEqual(L.choices("redeem", { self_relay: false }, false), { flow: "redeem" })
    assert.deepEqual(L.choices("redeem", { self_relay: true }, false), { flow: "redeem", self_relay: true })
})
t("module replies unwrap, and a missing module is said plainly", () => {
    assert.deepEqual(L.unwrap('{"success":true,"value":1,"error":null}'), { ok: true, value: 1, fixture: false })
    assert.equal(L.unwrap('{"success":false,"value":null,"error":"no"}').error, "no")
    assert.match(L.unwrap("").error, /no answer/)
    assert.match(L.unwrap("{nope").error, /JSON/)
    assert.match(L.unwrap('"x"').error, /JSON/)
    // Basecamp 0.3.2: the module's JSON text, serialised again as a JSON string (LogosQmlBridge).
    const text = '{"success":true,"value":{"module_version":"0.1.0"},"error":null}'
    assert.deepEqual(L.unwrap(JSON.stringify(text)), { ok: true, value: { module_version: "0.1.0" }, fixture: false })
    assert.equal(L.unwrap(JSON.stringify('{"success":false,"value":null,"error":"no"}')).error, "no")
    // The bridge's own failures.
    assert.match(L.unwrap('{"error":"timeout","module":"lez_bridge","method":"config"}').error, /still working/)
    assert.match(L.unwrap('{"error":"Method not found","module":"lez_bridge","method":"relayed_claim_check"}').error, /older than this app/)
    assert.match(L.unwrap('{"error":"Module not connected","module":"lez_bridge"}').error, /not running/)
    assert.match(L.unwrap('{"something":1}').error, /missing or too old/)
})
t("stages map to words", () => {
    for (const s of L.STAGES) assert.notEqual(L.stageLook(s).word, s)
    assert.equal(L.dateText(1794571092), "13 Nov 11:58 AM")
    assert.equal(L.untilText(10, 20), "now")
})
t("the relayed claim says who signs and who pays, in the agreed words", () => {
    assert.equal(L.RELAY_WORDING, "The wallet signs the claim; the bridge's relay sends it and pays the fee.")
    assert.deepEqual(L.RELAY_PHASES.map(p => p.key), ["approve", "relay", "confirm"])
    assert.equal(L.needsTitle("programs"), "Approve the bridge's programs in your Names Wallet")
    assert.equal(L.needsTitle("public_account"), "Give this app the account this deposit is for")
})
t("every relayed-claim code has its own title, and the network is never called official", () => {
    const codes = ["bad_file", "private_account", "other_chain", "other_vault", "cfg_mismatch", "not_in_vault", "not_final", "root_not_attested",
        "already_claimed", "relay_cap", "relay_funds", "relay_once", "relay_refused", "relay_busy", "wrong_account", "busy", "leaves_mismatch", "no_relay", "wrong_chain"]
    const titles = new Set()
    for (const c of codes) { assert.notEqual(L.relayErrorTitle(c), "Something went wrong", c); titles.add(L.relayErrorTitle(c)) }
    assert.ok(titles.size >= codes.length - 2, "titles are specific")
    for (const c of codes) assert.doesNotMatch(L.relayErrorTitle(c), /official/i)
    assert.equal(L.networkLabel("the official network"), "LEZ 0.4 · bridge test network")
    assert.equal(L.networkLabel("LEZ 0.4 · bridge test network"), "LEZ 0.4 · bridge test network")
    assert.ok(L.relayRetryable("not_final") && L.relayRetryable("root_not_attested") && !L.relayRetryable("already_claimed"))
})
t("a claim file is pasted or chosen", () => {
    assert.equal(L.claimSource("").kind, "empty")
    assert.equal(L.claimSource('{"format":"logos-bridge-claim"}').problem, "")
    assert.match(L.claimSource('{"a":1}').problem, /not a bridge claim file/)
    assert.equal(L.claimSource("file:///srv/x/claim.json").kind, "path")
    assert.match(L.claimSource("0xabc").problem, /Paste the whole claim file/)
})
t("a restarting module host is retried for reads only; a busy RPC is a wait", () => {
    const r = L.unwrap('{"error":"Module source unavailable","module":"lez_bridge","message":"Module process crashed"}')
    assert.equal(r.transient, true)
    assert.equal(L.unwrap('{"error":"timeout","module":"lez_bridge"}').transient, undefined)
    for (const m of ["relayed_claim", "claim", "redeem", "admin_action", "make_deposit_request", "relayed_claim_cancel"]) assert.ok(!L.RETRY_SAFE.includes(m), m)
    for (const m of ["config", "registry", "relayed_claim_check", "relayed_claim_status"]) assert.ok(L.RETRY_SAFE.includes(m), m)
    assert.ok(L.isBusy("Sepolia's RPC is busy (rate limited, HTTP 429); retrying shortly."))
    assert.ok(L.isBusy("https://sepolia.gateway.tenderly.co: status code 429"))
    assert.ok(!L.isBusy("the Ethereum RPC did not answer in time"))
})
t("a busy Names Wallet is a wait, never 'install the Names app'", () => {
    const busy = "Your Names Wallet is busy; nothing was sent; try again."
    assert.equal(L.walletProblem(busy), "busy")
    assert.equal(L.walletProblemTitle(busy), "Your Names Wallet is busy")
    assert.equal(L.walletProblemTitle("Your Names Wallet didn't answer in time (it may be busy, or the Names app isn't installed or open). Nothing was sent; try again."), "Your Names Wallet didn't answer")
    assert.equal(L.walletProblemTitle("Your Names Wallet isn't reachable here (is the Names app installed and open?). Nothing was sent; try again."), "Your Names Wallet isn't reachable")
    assert.equal(L.walletProblemTitle("the bridge deployment changed"), "The bridge app could not do that")
    assert.doesNotMatch(L.walletCheckNote("busy"), /install/i)
    assert.doesNotMatch(L.walletCheckNote("no_answer"), /install/i)
    assert.match(L.walletCheckNote("wallet"), /install the Names app/)
    assert.equal(L.walletCheckNote(null), "")
    assert.equal(L.needsTitle("uncertain"), "Look in your Names app first")
    assert.equal(L.relayErrorTitle("wallet_no_answer"), "Your Names Wallet didn't answer")
    assert.equal(L.relayErrorTitle("no_deposit"), "No such deposit on this computer")
})
t("the module's busy answer is a retry, however Basecamp encodes it", () => {
    const env = JSON.stringify({ success: false, busy: true, value: null, error: "The LEZ Bridge is busy with another call; nothing was done. Ask again in a moment." })
    for (const reply of [env, JSON.stringify(env)]) {
        const r = L.unwrap(reply)
        assert.equal(r.ok, false); assert.equal(r.transient, true); assert.equal(r.busy, true)
        assert.match(r.error, /busy/)
    }
    assert.equal(L.unwrap(JSON.stringify({ success: false, value: null, error: "no" })).transient, undefined)
})
t("desk deposit requests fall back to request_qr and expose code, compare words and fee (R3)", () => {
    const q = { size: 21, rows: ["1"] }
    const v = L.depositRequestView({
        qr: null, request_qr: q, request: "logosdep1abc",
        compare: { words_text: "abandon · ability · able · about" },
        bridge_fee: { text: "Bridge fee 3 dUSDC (0.3%)" }
    })
    assert.deepEqual(v, { qr: q, code: "logosdep1abc", compare: "abandon · ability · able · about", fee: "Bridge fee 3 dUSDC (0.3%)" })
    assert.equal(L.depositRequestView({ qr: null, request_qr: q, bridge_fee: { error: "quote failed" } }).fee, "quote failed")
    assert.deepEqual(L.depositRequestView(null), { qr: null, code: "", compare: "", fee: "" })
})
t("Settings bridged-tokens status never says waiting when nothing was proposed (R8)", () => {
    assert.equal(L.tokenSourceStatus(null), "Asking…")
    assert.match(L.tokenSourceStatus({ mode: "names", problem: "unreachable" }), /unavailable/i)
    assert.match(L.tokenSourceStatus({ connected: false, token_source: { accepted: false, request: null } }), /connect/i)
    assert.match(L.tokenSourceStatus({ connected: true, token_source: { accepted: false, problem: "RPC failed" } }), /RPC failed/)
    assert.equal(L.tokenSourceStatus({ connected: true, token_source: { accepted: false, request: null } }), "Not proposed yet")
    assert.equal(L.tokenSourceStatus({ connected: true, token_source: { accepted: false, request: { request: "ts-1" } } }), "Waiting for your approval in the Names app")
    assert.equal(L.tokenSourceStatus({ connected: true, token_source: { accepted: true, request: null } }), "Listed in your wallet")
})
t("Exits heading reflects proof-checked vaults and only says cannot release when exits_possible is false (R5)", () => {
    assert.equal(L.exitsHeading({ release_kind: "proof", exits_possible: true, release_note: "Withdrawals back to Ethereum are checked by proof on Ethereum." }), "Releases are checked by proof on Ethereum")
    assert.equal(L.exitsHeading({ release_kind: "never", exits_possible: false, release_note: "Cannot pay out" }), "This deployment cannot release on Ethereum")
    assert.equal(L.exitsHeading({ release_kind: "operator", exits_possible: true, release_note: "" }), "Releases on this vault are signed by the bridge operator")
    assert.equal(L.exitsHeading({ release_kind: "proof", exits_possible: false, release_note: "" }), "Releasing on Ethereum is not possible yet")
    // Unread is not "impossible" and not "delisted".
    assert.equal(L.exitsHeading(null), "Ethereum can't be read right now")
    assert.deepEqual([true, false, null, undefined].map(L.listedWord), ["Registered", "Delisted (claims and releases continue)", "Not read", "Not read"])
})
t("default Deposit/Redeem amount uses the token's smallest denomination (R10)", () => {
    assert.equal(L.defaultAmountFor({ symbol: "ETH", denoms: [{ text: "0.01" }, { text: "0.1" }, { text: "1" }] }), "0.01")
    assert.equal(L.defaultAmountFor({ symbol: "dUSDC", denoms: [{ text: "100" }, { text: "1,000" }] }), "100")
    assert.equal(L.defaultAmountFor(null), "")
})
t("Names-mode Holdings never shows the empty-wallet box (R15)", () => {
    assert.equal(L.showHoldingsEmpty({ wallet: "names", accounts: [], totals: [], note: "In Names" }), false)
    assert.equal(L.showHoldingsEmpty({ reading: true, accounts: [] }), false)
    assert.equal(L.showHoldingsEmpty({ accounts: [] }), true)
    assert.equal(L.showHoldingsEmpty({ accounts: [{ account: "A" }] }), false)
})
t("relayed claim restore picks newest running job and never displays block null (R18)", () => {
    assert.equal(L.newestRunningRelayedClaim([{ id: "done-1", state: "done" }, { id: "run-2", state: "running" }, { id: "run-1", state: "running" }]).id, "run-2")
    assert.equal(L.newestRunningRelayedClaim([{ id: "done-1", state: "done" }]), null)
    assert.equal(L.relayedClaimResultHeading({ block: 5249, tx: "0xabc" }, "LEZ 0.4"), "✓  Claimed in block 5249 on LEZ 0.4")
    const noBlock = L.relayedClaimResultHeading({ block: null, tx: null }, "LEZ 0.4")
    assert.doesNotMatch(noBlock, /null/)
    assert.match(noBlock, /Claimed/)
})
t("vault deposit reading progress formats N of M blocks and unknown stage reads plainly (L1)", () => {
    assert.equal(L.depositsReadingText({ scanned: 1400, total: 254037 }), "Reading the vault's deposits: 1,400 of 254,037 blocks")
    assert.equal(L.depositsReadingText({ message: "Reading…" }), "Reading…")
    assert.equal(L.depositsReadingText(null), "")
    assert.equal(L.stageLook("unknown").word, "Status unknown")
})
t("old-bridge deposit cards claim no anchor numbers and name the bridge they were made on", () => {
    const oldDep = {
        account: "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
        account_kind: "public",
        stage: "finalized",
        has_attestation: true,
        leaf_index: 0,
        anonymity_set: 2,
        deployment: { id: "sepolia-demo-v2", label: "sepolia-demo-v2", current: false }
    }
    const sub = L.depositCardSubtitle(oldDep)
    assert.doesNotMatch(sub, /under the anchor/)
    assert.match(sub, /Made on sepolia-demo-v2/)
    assert.match(sub, /which this app is not using now/)
    const why = L.depositPlanClaimWhy(oldDep)
    assert.match(why, /made on sepolia-demo-v2/)
    assert.doesNotMatch(why, /Settings/) // no screen offers a switch
    assert.equal(L.showDepositTimeline({ ...oldDep, timeline: [{ step: "sent" }] }), false)
    const curAttest = { ...oldDep, deployment: { id: "sepolia-demo-v2", label: "sepolia-demo-v2", current: true } }
    assert.equal(L.showDepositTimeline({ ...curAttest, timeline: [{ step: "sent" }] }), true)
    assert.equal(L.showDepositTimeline({ ...curAttest, timeline: { length: 5 } }), true)
    assert.equal(L.showDepositTimeline({ ...curAttest, timeline: [] }), false)
    assert.match(L.depositCardSubtitle(curAttest), /2 other deposits of this amount under the anchor/)
    const curNoAttest = { ...oldDep, has_attestation: false, deployment: { id: "bridge-test-network-v5", label: "bridge v5", current: true } }
    assert.match(L.depositCardSubtitle(curNoAttest), /2 other deposits of this amount finalized/)
    assert.match(L.depositPlanClaimWhy(curNoAttest), /Ethereum attestation/)
})
t("mid-scan reading replies are retryable progress, never errors or refusals", () => {
    const prog = { scanned: 1400, total: 233603, last_block: 12145039, target_block: 12377242, message: "Reading the vault's deposits: 1,400 of 233,603 blocks" }
    const rcMid = { ok: false, reading: prog, message: prog.message }
    assert.deepEqual(L.readingProgress(rcMid), prog)
    assert.equal(L.relayedCheckError(rcMid), null)
    assert.equal(L.depositsReadingText(L.readingProgress(rcMid)), "Reading the vault's deposits: 1,400 of 233,603 blocks")
    const rcErr = { ok: false, error: { code: "eth_unreachable", message: "Sepolia can't be read" } }
    assert.equal(L.readingProgress(rcErr), null)
    assert.deepEqual(L.relayedCheckError(rcErr), rcErr.error)
    const cpMid = { ok: false, reading: prog, message: prog.message }
    assert.deepEqual(L.readingProgress(cpMid), prog)
    assert.equal(L.claimPlanError(cpMid), null)
    const cpErr = { ok: false, error: { code: "already_claimed", message: "already claimed" } }
    assert.deepEqual(L.claimPlanError(cpErr), cpErr.error)
    const depMid = { reading: prog, message: prog.message }
    assert.deepEqual(L.readingProgress(depMid), prog)
    assert.equal(L.readingProgress({ commitment: "0xabc" }), null)
    assert.equal(L.readingProgress({ reading: true }), null)
})
t("Holdings poll has an in-flight guard like depositsPolling", () => {
    assert.equal(L.canStartHoldingsPoll(false), true)
    assert.equal(L.canStartHoldingsPoll(true), false)
    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /property bool holdingsPolling:\s*false/)
    assert.match(qml, /function loadHoldings\(\)\s*\{\s*if \(!Logic\.canStartHoldingsPoll\(holdingsPolling\)\) return\s*holdingsPolling = true/)
})
t("request timer poll keeps unreachable cooldown while Check now clears it", () => {
    assert.equal(L.walletRequestMethod(false), "wallet_request")
    assert.equal(L.walletRequestMethod(undefined), "wallet_request")
    assert.equal(L.walletRequestMethod(true), "wallet_request_now")
    assert.ok(L.RETRY_SAFE.includes("wallet_request"))
    assert.ok(L.RETRY_SAFE.includes("wallet_request_now"))
    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /call\(Logic\.walletRequestMethod\(manual\), \[id\]/)
    assert.match(qml, /onTriggered:\s*root\.pollNeeds\(false\)/)
    assert.match(qml, /objectName:\s*"bridge\.walletNeeds\.checkNow"[^}]*onClicked:\s*root\.pollNeeds\(true\)/)
})
t("redeem reading replies show Logos block progress and keep polling while on the redeem screen", () => {
    const prog = { scanned: 1600, total: 189414, next_block: 13198, last_block: 13197, target_block: 201011, message: "Reading the bridge's Logos blocks: 1,600 of 189,414 blocks" }
    const mid = { reading: prog, message: prog.message }
    assert.deepEqual(L.readingProgress(mid), prog)
    assert.equal(L.redeemReadingText(L.readingProgress(mid)), "Reading the bridge's Logos blocks: 1,600 of 189,414 blocks")
    assert.equal(L.redeemReadingText({ scanned: 400, total: 1200 }), "Reading the bridge's Logos blocks: 400 of 1,200 blocks")
    assert.equal(L.redeemReadingText({}), "Reading the bridge's Logos blocks…")
    assert.equal(L.redeemReadingText(null), "")
    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /objectName:\s*"bridge\.redeem\.reading"/)
    assert.match(qml, /Logic\.redeemReadingText\(root\.rdmReading\)/)
    assert.match(qml, /root\.section === "redeem"\)\s*root\.runPlanRedeem\(seq\)/)
    assert.match(qml, /root\.section === "redeem"\)\s*root\.runStartRedeem\(seq\)/)
})
t("background Logos blocks status shows progress while reading, hides when done, and retries on error (R7)", () => {
    const reading = { state: "reading", progress: { scanned: 188580, total: 189414, next_block: 200178, target_block: 201011, message: "Reading the bridge's Logos blocks: 188,580 of 189,414 blocks" }, error: null }
    const done = { state: "done", progress: { scanned: 189414, total: 189414, next_block: 201012, target_block: 201011, message: "Reading the bridge's Logos blocks: 189,414 of 189,414 blocks" }, error: null }
    const failed = { state: "error", progress: reading.progress, error: "could not reach https://lez.nameswallet.app/" }

    assert.equal(L.shouldPollBlocks(null), false)
    assert.equal(L.shouldPollBlocks(reading), true)
    assert.equal(L.shouldPollBlocks(done), false)
    assert.equal(L.shouldPollBlocks(failed), false)

    assert.equal(L.showBlocksBox(null), false)
    assert.equal(L.showBlocksBox(reading), true)
    assert.equal(L.showBlocksBox(done), false)
    assert.equal(L.showBlocksBox(failed), true)

    assert.equal(L.blocksStatusTitle(reading), "Reading the bridge's Logos blocks")
    assert.equal(L.blocksStatusMessage(reading), "Reading the bridge's Logos blocks: 188,580 of 189,414 blocks")
    assert.equal(L.blocksStatusTitle(failed), "Could not read the bridge's Logos blocks")
    assert.equal(L.blocksStatusMessage(failed), "could not reach https://lez.nameswallet.app/")
    assert.equal(L.blocksStatusMessage(done), "")
    assert.ok(L.RETRY_SAFE.includes("lez_blocks_status"))

    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /property var blocksStatus:\s*null/)
    assert.match(qml, /objectName:\s*"bridge\.redeem\.blocks"/)
    assert.match(qml, /interval:\s*2000;[\s\S]*?onTriggered:\s*root\.loadBlocksStatus\(\)/)
    assert.match(qml, /call\("lez_blocks_status",\s*\[\]/)
    assert.match(qml, /action:\s*root\.blocksStatus && root\.blocksStatus\.state === "error" \? "Try again" : ""/)
    assert.match(qml, /onActed:\s*root\.loadBlocksStatus\(\)/)
})
t("blocks status line explains a 429 rate-limit pause and keeps existing text for other states (R8)", () => {
    const baseProg = {
        scanned: 188580,
        total: 189414,
        next_block: 200178,
        target_block: 201011,
        message: "Reading the bridge's Logos blocks: 188,580 of 189,414 blocks",
        calls: 4,
        retried: 1
    }
    const rateLimited = {
        state: "reading",
        progress: { ...baseProg, waiting: { reason: "rate_limited", seconds: 4 } },
        error: null
    }
    assert.equal(L.shouldPollBlocks(rateLimited), true)
    assert.equal(L.showBlocksBox(rateLimited), true)
    assert.equal(L.blocksStatusTitle(rateLimited), "Reading the bridge's Logos blocks")
    assert.equal(L.blocksStatusMessage(rateLimited), "The chain asked us to slow down. Reading again in 4 s.")
    assert.equal(
        L.blocksStatusMessage({ state: "reading", progress: { ...baseProg, waiting: { reason: "rate_limited", seconds: 1 } }, error: null }),
        "The chain asked us to slow down. Reading again in 1 s."
    )
    assert.equal(
        L.redeemReadingText({ ...baseProg, waiting: { reason: "rate_limited", seconds: 3 } }),
        "The chain asked us to slow down. Reading again in 3 s."
    )

    // Other states keep their existing texts.
    const otherBridge = {
        state: "reading",
        progress: { ...baseProg, waiting: { reason: "other_bridge" } },
        error: null
    }
    assert.equal(L.blocksStatusMessage(otherBridge), "Reading the bridge's Logos blocks: 188,580 of 189,414 blocks")
    const normalReading = {
        state: "reading",
        progress: { ...baseProg, waiting: null },
        error: null
    }
    assert.equal(L.blocksStatusMessage(normalReading), "Reading the bridge's Logos blocks: 188,580 of 189,414 blocks")
    const done = { state: "done", progress: { ...baseProg, waiting: null }, error: null }
    assert.equal(L.blocksStatusMessage(done), "")
    const failed = { state: "error", progress: { ...baseProg, waiting: null }, error: "unreachable" }
    assert.equal(L.blocksStatusMessage(failed), "unreachable")
})
t("committee-route exit stages show update wait, countdown, finalizable, and calm dispute/halted notices while v2-v5 stay unchanged", () => {
    const v5Burned = { stage: "burned", release: { vault_note: "Releases are checked by proof.", reason: "needs proof" } }
    assert.deepEqual(L.exitStageLook(v5Burned, 1000), { tone: "solid", word: "Burned" })
    assert.equal(L.exitStatusText(v5Burned, 1000), "Releases are checked by proof.")
    assert.deepEqual(L.exitStageLook({ stage: "planned", release: { reason: "burn first" } }, 1000), { tone: "muted", word: "Planned" })
    assert.equal(L.exitStatusText({ stage: "planned", release: { reason: "burn first" } }, 1000), "burn first")

    const recorded = { ...v5Burned, update_status: { stage: "recorded", text: null } }
    assert.deepEqual(L.exitStageLook(recorded, 1000), { tone: "solid", word: "Burned" })
    assert.equal(L.exitStatusText(recorded, 1000), "Releases are checked by proof.")

    const waiting = {
        ...v5Burned,
        update_status: { stage: "waiting", text: "Waiting for the next bridge update (no fixed times yet)." }
    }
    assert.deepEqual(L.exitStageLook(waiting, 1000), { tone: "muted", word: "Waiting for update" })
    assert.equal(L.exitStatusText(waiting, 1000), "Waiting for the next bridge update (no fixed times yet).")

    const pending = {
        ...v5Burned,
        update_status: { stage: "pending", finalize_at: 20000, text: "In a bridge update; final on Ethereum in 4 h." }
    }
    assert.deepEqual(L.exitStageLook(pending, 5600), { tone: "ink", word: "In a bridge update" })
    assert.equal(L.exitStatusText(pending, 5600), "In a bridge update; final on Ethereum in 4 h.")
    assert.equal(L.exitStatusText(pending, null), "In a bridge update; final on Ethereum in 4 h.")
    assert.deepEqual(L.exitStageLook(pending, 20000), { tone: "ink", word: "Wait over" })
    assert.equal(L.exitStatusText(pending, 20000), "In a bridge update; its wait is over, and it applies when the bridge operator finalizes it on Ethereum.")

    const finalizable = {
        ...v5Burned,
        update_status: { stage: "finalizable", finalize_at: 20000, text: "In a bridge update; its wait is over, and it applies when the bridge operator finalizes it on Ethereum." }
    }
    assert.deepEqual(L.exitStageLook(finalizable, null), { tone: "ink", word: "Wait over" })
    assert.equal(L.exitStatusText(finalizable, null), "In a bridge update; its wait is over, and it applies when the bridge operator finalizes it on Ethereum.")

    assert.equal(L.committeeGateNoticeTitle(null), "")
    assert.equal(L.committeeGateNoticeTitle({ dispute: { at: 10 }, halted: false, notice: "Bridge updates are paused while a dispute is checked." }), "Bridge updates are paused")
    assert.equal(L.committeeGateNoticeTitle({ dispute: null, halted: true, notice: "Bridge updates have stopped on Ethereum." }), "Bridge updates have stopped")

    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /objectName:\s*"bridge\.exits\.gateNotice"/)
    assert.doesNotMatch(qml, /ErrorNote\s*\{\s*objectName:\s*"bridge\.exits\.gateNotice"/)
})
t("light-client deposits show anchor progress, 4 h wait, and plain no-CLI notice", () => {
    const lcWaiting = {
        account: "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
        account_kind: "private",
        stage: "finalized",
        stage_text: "Final on Ethereum; waiting for the light client to pass Ethereum block 12123500 (now at block 12123027; it updates about every 4 h).",
        has_attestation: true,
        leaf_index: 4,
        anonymity_set: 2,
        deployment: { id: "v8-fixture", label: "v8 fixture", current: true },
        light_client: { checked: true, anchor_block: 12123027, waiting_for_block: 12123500, update_cadence: "about every 4 h", reason: null }
    }
    assert.match(L.depositCardSubtitle(lcWaiting), /Light client is at Ethereum block 12,123,027; waiting to pass block 12,123,500/)
    assert.match(L.depositPlanClaimWhy(lcWaiting), /waiting for the light client to pass Ethereum block 12,123,500/)
    assert.match(L.depositPlanClaimWhy(lcWaiting), /every 4 h/)
    assert.equal(L.depositOverviewSub(lcWaiting), "Waiting for the light client to pass Ethereum block 12123500 (now at block 12123027; it updates about every 4 h).")

    const lcUnavail = {
        ...lcWaiting,
        stage_text: "Final on Ethereum; waiting for the light client to pass Ethereum block 12123500 (it updates about every 4 h; there is no light-client store on this network yet).",
        light_client: { checked: false, anchor_block: null, waiting_for_block: 12123500, update_cadence: "about every 4 h", reason: "there is no light-client store on this network yet" }
    }
    // Late or stopped: the module's own words, never the usual "every 4 h".
    const lcStopped = { ...lcWaiting, light_client: { ...lcWaiting.light_client, pace: "stopped", pace_text: "it has stopped until the people who run this bridge bring it up to date; your deposit waits in the vault" } }
    assert.match(L.depositPlanClaimWhy(lcStopped), /it has stopped until/)
    assert.doesNotMatch(L.depositPlanClaimWhy(lcStopped), /every 4 h/)
    const wayStopped = L.onItsWay("in", { stage: "finalized", at: null, pace: "stopped", since: 1 }, "0.01 ETH", 1000, {})
    assert.match(wayStopped.text, /^There is no arrival time right now\. Logos lost track of Ethereum/)
    assert.doesNotMatch(JSON.stringify(wayStopped), /4 hours|can't be read/)
    assert.match(L.onItsWay("in", { stage: "finalized", at: null, pace: "late", since: 1 }, "0.01 ETH", 1000, {}).text, /longer than usual/)
    assert.equal(L.depositsClosedTitle({ ok: false, code: "light_client_stopped" }), "Logos is behind on Ethereum")

    assert.match(L.depositCardSubtitle(lcUnavail), /there is no light-client store on this network yet/)
    assert.doesNotMatch(L.depositCardSubtitle(lcUnavail), /under the anchor/)
    assert.match(L.depositPlanClaimWhy(lcUnavail), /there is no light-client store on this network yet/)

    const tileChecked = L.attestationTile({ attestation: { anchor_age_text: "2 h", anchor_block: 12123027, updater: "The light client updates about every 4 h." } })
    assert.equal(tileChecked.big, "2 h")
    assert.match(tileChecked.sub, /12,123,027/)
    assert.match(tileChecked.sub, /every 4 h/)

    const tileUnavail = L.attestationTile({ attestation: null, attestation_status: { checked: false, reason: "there is no light-client store on this network yet" } })
    assert.equal(tileUnavail.t, "Ethereum light client")
    assert.match(tileUnavail.sub, /There is no light-client store on this network yet/)
    assert.match(tileUnavail.sub, /every 4 h/)

    const tileV5 = L.attestationTile({ attestation: null })
    assert.deepEqual(tileV5, { t: "Ethereum attestation", big: "—", unit: "old", sub: "Not read" })
})
t("claim card shows one-time blinded recipient from vector and keeps null fallback", () => {
    const dep = { account: "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC" }
    const withRec = L.claimOneTimeDetail({ recipient: "B8UnZGJdFP3dtvUFeXsp8NTySWBY2qU8FwDK4oari3wT" }, dep)
    assert.equal(withRec, "The mint goes to B8UnZG…i3wT, used once and never again. Your account 2if1EJ…6HUC receives the tokens inside the proof without being named.")

    const vec = JSON.parse(readFileSync(new URL("../lez_bridge/rust-lib/testdata/attested-claim-v1.json", import.meta.url), "utf8"))
    const vecDetail = L.claimOneTimeDetail({ recipient: vec.expected.recipient_one_time }, { account: vec.inputs.claimer })
    assert.equal(vecDetail, "The mint goes to AALZw8…yJFj, used once and never again. Your account DWkPQk…rWzM receives the tokens inside the proof without being named.")

    const nativeNoRec = L.claimOneTimeDetail({ recipient: null }, dep)
    assert.equal(nativeNoRec, "The mint goes to a one-time address, used once and never again. Your account 2if1EJ…6HUC receives the tokens inside the proof without being named.")
    assert.equal(L.claimErrorCode(true), "")
    assert.equal(L.claimErrorCode(false), "cli_error")

    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /Logic\.claimOneTimeDetail\(root\.claimPlan, root\.claimFor\)/)
    assert.match(qml, /Logic\.claimErrorCode\(root\.namesWallet\)/)
})
t("blocks status shows slow-endpoint retry note as reading progress, never as an error (R15)", () => {
    const baseProg = {
        scanned: 188580,
        total: 189414,
        next_block: 200178,
        target_block: 201011,
        message: "Reading the bridge's Logos blocks: 188,580 of 189,414 blocks",
        calls: 4,
        retried: 2
    }
    const retrying = {
        state: "reading",
        note: "The Logos endpoint is slow; trying again in 5 s",
        progress: {
            ...baseProg,
            note: "The Logos endpoint is slow; trying again in 5 s",
            waiting: { reason: "retrying", seconds: 5, note: "The Logos endpoint is slow; trying again in 5 s" }
        },
        error: null
    }
    assert.equal(L.shouldPollBlocks(retrying), true)
    assert.equal(L.showBlocksBox(retrying), true)
    assert.equal(L.blocksStatusTitle(retrying), "Reading the bridge's Logos blocks")
    assert.equal(L.blocksStatusMessage(retrying), "The Logos endpoint is slow; trying again in 5 s")
    assert.equal(L.redeemReadingText(retrying.progress), "The Logos endpoint is slow; trying again in 5 s")

    // Also works when waiting carries only reason + seconds (without prebuilt note).
    const waitingOnly = {
        state: "reading",
        progress: { ...baseProg, waiting: { reason: "retrying", seconds: 2 } },
        error: null
    }
    assert.equal(L.blocksStatusMessage(waitingOnly), "The Logos endpoint is slow; trying again in 2 s")
    assert.equal(L.redeemReadingText(waitingOnly.progress), "The Logos endpoint is slow; trying again in 2 s")

    // Slow getLastBlockId note (R16): stays reading and keeps polling, never an error.
    const slowTip = {
        state: "reading",
        note: "The Logos endpoint is slow; asking again",
        progress: {
            ...baseProg,
            note: "The Logos endpoint is slow; asking again",
            waiting: { reason: "retrying", note: "The Logos endpoint is slow; asking again" }
        },
        error: null
    }
    assert.equal(L.shouldPollBlocks(slowTip), true)
    assert.equal(L.showBlocksBox(slowTip), true)
    assert.equal(L.blocksStatusMessage(slowTip), "The Logos endpoint is slow; asking again")
    assert.equal(L.redeemReadingText(slowTip.progress), "The Logos endpoint is slow; asking again")

    // Redeem screen renders reading state as loading (not error) using blocksStatusMessage.
    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /objectName:\s*"bridge\.redeem\.blocks"[\s\S]*?kind:\s*root\.blocksStatus && root\.blocksStatus\.state === "error" \? "error" : "loading"[\s\S]*?message:\s*Logic\.blocksStatusMessage\(root\.blocksStatus\)/)
})
t("v8 render fixtures use the v8 testnet config and match module waiting-deposit wording (R17)", () => {
    const cfgV8 = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/config__v8.json", import.meta.url), "utf8"))
    assert.equal(cfgV8.success, true)
    assert.equal(cfgV8.value.lez_network, "LEZ 0.4.1 · Logos testnet")
    assert.equal(cfgV8.value.deployment.name, "v8-fixture-testnet")

    const renderPy = readFileSync(new URL("./tools/render.py", import.meta.url), "utf8")
    assert.match(renderPy, /V8\s*=\s*\{"config":\s*"config__v8"\}/)
    for (const name of ["exits-v8-pending", "exits-v8-dispute", "exits-v8-halted", "pending-v8-lc", "home-v8-lc", "pending-v8-no-store", "home-v8-no-store"]) {
        assert.match(renderPy, new RegExp(`"${name}":[^\\n]*dict\\(V8,`))
    }

    for (const file of ["deposits__v8_lc.json", "deposits__v8_no_store.json"]) {
        const fx = JSON.parse(readFileSync(new URL(`../fixtures/v2-demo/${file}`, import.meta.url), "utf8"))
        for (const dep of fx.value.deposits) {
            const sug = dep.timeline.find(s => s.step === "suggested")
            assert.ok(sug, `${file} ${dep.id} missing suggested step`)
            assert.match(sug.detail, /^not under the anchor yet \(/)
            assert.doesNotMatch(sug.detail, /of this amount under the anchor/)
        }
    }
})
t("transient partial registry answers retry at 10 s then 30 s up to 5 times, and stop or reset cleanly (R19)", () => {
    const partialTransient = { partial: true, problems_transient: true, problems: ["Logos bridge: answered HTTP 530 to getAccount"] }
    const partialPermanent = { partial: true, problems_transient: false, problems: ["Logos bridge: answered HTTP 400 to getAccount"] }
    const partialLegacy = { partial: true, problems: ["Logos bridge: old module"] }
    const full = { partial: false, problems_transient: false, problems: [] }

    // 10 s on first retry, 30 s on retries 2..5, then stop (null).
    assert.equal(L.registryPartialRetryMs(partialTransient, 0), 10000)
    assert.equal(L.registryPartialRetryMs(partialTransient, 1), 30000)
    assert.equal(L.registryPartialRetryMs(partialTransient, 2), 30000)
    assert.equal(L.registryPartialRetryMs(partialTransient, 3), 30000)
    assert.equal(L.registryPartialRetryMs(partialTransient, 4), 30000)
    assert.equal(L.registryPartialRetryMs(partialTransient, 5), null)
    assert.equal(L.registryPartialRetryMs(partialTransient, 6), null)
    assert.equal(L.registryPartialRetryMs(partialTransient, -1), 10000)

    // Non-transient, legacy, full or missing answers never schedule a partial retry.
    assert.equal(L.registryPartialRetryMs(partialPermanent, 0), null)
    assert.equal(L.registryPartialRetryMs(partialLegacy, 0), null)
    assert.equal(L.registryPartialRetryMs(full, 0), null)
    assert.equal(L.registryPartialRetryMs(null, 0), null)

    // Banner line while waiting, while in flight, and once stopped / non-transient.
    assert.equal(L.registryPartialRetryText(partialTransient, false, 20000, 10000), "Trying again in 10 s.")
    assert.equal(L.registryPartialRetryText(partialTransient, false, 40000, 10000), "Trying again in 30 s.")
    assert.equal(L.registryPartialRetryText(partialTransient, false, 10200, 10000), "Trying again in 1 s.")
    assert.equal(L.registryPartialRetryText(partialTransient, false, 9500, 10000), "Trying again in 1 s.")
    assert.equal(L.registryPartialRetryText(partialTransient, true, 0, 10000), "Trying again…")
    assert.equal(L.registryPartialRetryText(partialTransient, false, 0, 10000), "")
    assert.equal(L.registryPartialRetryText(partialPermanent, true, 20000, 10000), "")
    assert.equal(L.registryPartialRetryText(partialLegacy, false, 20000, 10000), "")
    assert.equal(L.registryPartialRetryText(full, true, 20000, 10000), "")

    // QML wires registryRetry and the partial banner to the pure helpers.
    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /Logic\.registryPartialRetryMs\(v, registryPartialRetries\)/)
    assert.match(qml, /registryRetry\.interval = waitMs/)
    assert.match(qml, /objectName:\s*"bridge\.home\.partialRetry"[\s\S]*?Logic\.registryPartialRetryText\(root\.registry, root\.registryLoading, root\.registryPartialRetryAt, root\.now\)/)
})
t("Ethereum admin op groups cover all 21 ops, build valid payloads, and format sender/schedule/pending states (R23)", () => {
    const allOps = L.ETH_ADMIN_GROUPS.flatMap(g => g.ops.map(o => o.op))
    assert.equal(allOps.length, 21)
    assert.equal(new Set(allOps).size, 21)
    assert.deepEqual(L.ETH_ADMIN_GROUPS.map(g => g.key), ["registry", "limits", "freezes", "roles", "fees"])
    assert.ok(L.RETRY_SAFE.includes("admin_eth_plan"))
    assert.ok(L.RETRY_SAFE.includes("admin_eth_pending"))

    assert.deepEqual(L.splitCsv("0.01, 0.1 , 1"), ["0.01", "0.1", "1"])
    assert.deepEqual(L.parseRelayMenuText("0.5, 1; 5, 10\n50, 100"), [["0.5", "1"], ["5", "10"], ["50", "100"]])

    // Register token payload and validation
    const regOk = L.buildEthAdminPayload("register_token", {
        token: "ETH", decimals: "18", denoms: "0.01, 0.1", deposit_fees: "0, 0", withdraw_fees: "0, 0", release_delay: "3600"
    })
    assert.equal(regOk.ok, true)
    assert.deepEqual(regOk.payload.denoms, ["0.01", "0.1"])
    const regBad = L.buildEthAdminPayload("register_token", {
        token: "ETH", decimals: "18", denoms: "0.01, 0.1", deposit_fees: "0", withdraw_fees: "0, 0", release_delay: "3600"
    })
    assert.equal(regBad.ok, false)
    assert.match(regBad.error, /one deposit fee and one withdraw fee/i)

    // Relay menu, caps, cap weight, freezes, roles, cancel, withdraw fees
    assert.deepEqual(L.buildEthAdminPayload("set_relay_menu", { token: "dUSDC", menus: "0.5, 1; 5, 10" }).payload.menus, [["0.5", "1"], ["5", "10"]])
    assert.equal(L.buildEthAdminPayload("set_caps", { token: "dUSDC", window: "86400", deposit_cap: "50,000", release_cap: "50,000" }).ok, true)
    assert.equal(L.buildEthAdminPayload("set_global_caps", { window: "86400", deposit_cap: "100,000", release_cap: "100,000" }).ok, true)
    assert.equal(L.buildEthAdminPayload("set_cap_weight", { token: "dUSDC", weight_mode: "usd", usd_per_token: "1" }).payload.usd_per_token, "1")
    assert.equal(L.buildEthAdminPayload("set_cap_weight", { token: "dUSDC", weight_mode: "raw", weight: "1000000000000000000" }).payload.weight, "1000000000000000000")
    assert.equal(L.buildEthAdminPayload("freeze", { token: "dUSDC", deposits: false, releases: false }).ok, false)
    assert.equal(L.buildEthAdminPayload("freeze", { token: "dUSDC", deposits: true, releases: false }).ok, true)
    assert.equal(L.buildEthAdminPayload("set_fee_recipient", { address: "0x0000000000000000000000000000000000000000" }).ok, false)
    assert.equal(L.buildEthAdminPayload("set_fee_recipient", { address: "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F" }).ok, true)
    assert.equal(L.buildEthAdminPayload("cancel", { action_id: "0x1234" }).ok, false)
    assert.equal(L.buildEthAdminPayload("cancel", { action_id: "0x" + "aa".repeat(32) }).ok, true)
    assert.equal(L.buildEthAdminPayload("accept_admin", {}).ok, true)
    assert.equal(L.buildEthAdminPayload("withdraw_fees", { token: "dUSDC" }).ok, true)

    // Sender & schedule lines
    assert.match(L.ethPlanSenderLine({ from: "admin", from_address: "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F" }), /admin.*0x37a46E7334Dd061E0C7E2298247EE9278d0d321F/)
    assert.match(L.ethPlanScheduleLine({ kind: "scheduled", eta: 1794577836 }), /^Send this now, then come back after .* (AM|PM) to execute\.$/)
    assert.equal(L.ethPlanScheduleLine({ kind: "instant" }), "")

    // Pending actions look & timing
    assert.equal(L.pendingActionLook("ready").word, "Ready to execute")
    assert.equal(L.pendingActionLook("waiting").word, "Waiting")
    assert.equal(L.pendingActionLook("expired").word, "Expired")
    assert.equal(L.pendingActionLook("executed").word, "Executed")
    assert.equal(L.pendingActionLook("cancelled").word, "Cancelled")
    assert.match(L.pendingActionTimingText({ state: "waiting", eta: 1794576036, remaining_text: "30 min" }), /Ready after .*30 min left/)
    assert.match(L.pendingActionTimingText({ state: "ready", expires_at: 1795178400, expires_in_text: "7 days" }), /Ready now.*7 days left/)
    assert.match(L.pendingActionTimingText({ state: "executed", executed_block: 12125500 }), /12,125,500/)
    assert.match(L.pendingActionTimingText({ state: "cancelled", cancelled_by: "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F" }), /Cancelled by 0x37a4/)
})
t("Admin screen wires Ethereum planner, Copy buttons, Scheduled actions, fixtures, and Usability #8 errors (R23)", () => {
    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /component EthTxStep:/)
    assert.match(qml, /text:\s*root\.admCopiedKey === txStep\.keyPrefix \+ ":to" \? "Copied" : "Copy to"/)
    assert.match(qml, /text:\s*root\.admCopiedKey === txStep\.keyPrefix \+ ":value" \? "Copied" : "Copy value"/)
    assert.match(qml, /text:\s*root\.admCopiedKey === txStep\.keyPrefix \+ ":data" \? "Copied" : "Copy data"/)
    assert.match(qml, /objectName:\s*"bridge\.admin\.ethPlanBtn"[\s\S]*?text:\s*root\.admEthBusy \? "Checking…" : "Plan"/)
    assert.match(qml, /objectName:\s*"bridge\.admin\.ethPendingRefresh"[\s\S]*?text:\s*root\.admEthPendingBusy \? "Checking…" : "Refresh"/)
    assert.match(qml, /objectName:\s*"bridge\.admin\.ethPlanSender"[\s\S]*?Logic\.ethPlanSenderLine\(root\.admEthPlan\)/)
    assert.match(qml, /objectName:\s*"bridge\.admin\.ethPlanSchedule"[\s\S]*?Logic\.ethPlanScheduleLine\(root\.admEthPlan\)/)
    assert.match(qml, /objectName:\s*"bridge\.admin\.ethPending"/)
    // Usability #8: admin error uses StateBox, never ErrorNote (which names deposits/claims).
    assert.match(qml, /StateBox\s*\{\s*objectName:\s*"bridge\.admin\.ethPlanError"/)
    assert.doesNotMatch(qml, /ErrorNote\s*\{\s*objectName:\s*"bridge\.admin\./)

    // New fixtures parse cleanly and match expected shapes, and render.py lists the new scenarios.
    const adminStatus = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/admin_status.json", import.meta.url), "utf8"))
    assert.equal(adminStatus.value.ethereum.admin_delay_s, 3600)
    assert.equal(adminStatus.value.ethereum.reclaims_frozen, false)
    assert.ok(adminStatus.value.operations.filter(o => o.side === "ethereum").every(o => o.available === true && !!o.from))

    const pendingFx = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/admin_eth_pending.json", import.meta.url), "utf8"))
    assert.equal(pendingFx.value.counts.ready, 1)
    assert.equal(pendingFx.value.counts.waiting, 1)
    assert.equal(pendingFx.value.counts.executed, 1)

    const instFx = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/admin_eth_plan__instant.json", import.meta.url), "utf8"))
    assert.equal(instFx.value.kind, "instant")
    const schedFx = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/admin_eth_plan__scheduled.json", import.meta.url), "utf8"))
    assert.equal(schedFx.value.kind, "scheduled")
    assert.ok(schedFx.value.execute_step && schedFx.value.steps.length === 1)
    const errFx = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/admin_eth_plan__error.json", import.meta.url), "utf8"))
    assert.equal(errFx.success, false)
    assert.doesNotMatch(errFx.error, /deposit|commitment|leaf/i)

    const renderPy = readFileSync(new URL("./tools/render.py", import.meta.url), "utf8")
    for (const sc of ["admin", "admin-eth-instant", "admin-eth-scheduled", "admin-eth-error", "admin-eth-freezes", "admin-eth-roles", "admin-eth-fees"]) {
        assert.match(renderPy, new RegExp(`"${sc}":`))
    }
})
t("Settings Ethereum module status helpers, QML wiring, fixtures, and render scenes (R25)", () => {
    assert.ok(L.RETRY_SAFE.includes("eth_module_status"))
    // Immediate feedback while checking
    assert.equal(L.ethModuleStatusText(null, true, ""), "Checking…")
    assert.equal(L.ethModuleStatusDetail(null, true, ""), "")
    assert.equal(L.ethModuleStatusBad(null, true, ""), false)
    // Not checked yet
    assert.equal(L.ethModuleStatusText(null, false, ""), "Not checked yet")
    assert.equal(L.ethModuleStatusBad(null, false, ""), false)
    // Ready (with summary and fallback without summary)
    const ready = {
        chain_id: 11155111, loaded: true, chain_configured: true,
        verified_proxy: false, verified_proxy_mode: "off", head_block: 12399405,
        status: "ready",
        summary: "Loaded · chain 11155111 configured · verified proxy off · head block 12,399,405",
        detail: null, error: null
    }
    assert.equal(L.ethModuleStatusText(ready, false, ""), ready.summary)
    assert.equal(L.ethModuleStatusDetail(ready, false, ""), "")
    assert.equal(L.ethModuleStatusBad(ready, false, ""), false)
    assert.match(L.ethModuleStatusText({ ...ready, summary: "", verified_proxy: true, verified_proxy_mode: "required" }, false, ""), /verified proxy on.*12,399,405/)
    // Not loaded
    const notLoaded = {
        chain_id: 11155111, loaded: false, chain_configured: false,
        status: "not_loaded", summary: "Not loaded in Basecamp",
        detail: "The Logos Ethereum module isn't loaded in Basecamp: install and load eth_rpc_module, or choose JSON-RPC in Settings",
        error: "The Logos Ethereum module isn't loaded in Basecamp: install and load eth_rpc_module, or choose JSON-RPC in Settings"
    }
    assert.equal(L.ethModuleStatusText(notLoaded, false, ""), "Not loaded in Basecamp")
    assert.match(L.ethModuleStatusDetail(notLoaded, false, ""), /eth_rpc_module/)
    assert.equal(L.ethModuleStatusBad(notLoaded, false, ""), true)
    // Chain not configured
    const unconf = {
        chain_id: 11155111, loaded: true, chain_configured: false,
        status: "unconfigured", summary: "Loaded · chain 11155111 not configured",
        detail: "Chain 11155111 isn't configured in the Logos Ethereum module; set its endpoint in the Ethereum RPC app (eth_rpc_ui), or choose JSON-RPC in Settings",
        error: "Chain 11155111 isn't configured in the Logos Ethereum module; set its endpoint in the Ethereum RPC app (eth_rpc_ui), or choose JSON-RPC in Settings"
    }
    assert.equal(L.ethModuleStatusText(unconf, false, ""), "Loaded · chain 11155111 not configured")
    assert.match(L.ethModuleStatusDetail(unconf, false, ""), /Ethereum RPC app \(eth_rpc_ui\)/)
    assert.doesNotMatch(L.ethModuleStatusDetail(unconf, false, ""), /Ethereum settings/)
    assert.equal(L.ethModuleStatusBad(unconf, false, ""), true)
    // Call-level error
    assert.equal(L.ethModuleStatusText(null, false, "module timed out"), "Could not check")
    assert.equal(L.ethModuleStatusDetail(null, false, "module timed out"), "module timed out")
    assert.equal(L.ethModuleStatusBad(null, false, "module timed out"), true)

    // QML drops "Not wired yet" and "reads nothing", shows KV + Check button with "Checking…".
    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.doesNotMatch(qml, /Not wired yet/)
    assert.doesNotMatch(qml, /reads nothing/)
    assert.match(qml, /Reads go through Basecamp's Ethereum module and its providers; the RPC above is not used\./)
    assert.match(qml, /objectName:\s*"bridge\.settings\.ethModuleStatus"[\s\S]*?Logic\.ethModuleStatusText\(root\.ethModuleStatus, root\.ethModuleChecking, root\.ethModuleError\)/)
    assert.match(qml, /objectName:\s*"bridge\.settings\.ethModuleCheck"[\s\S]*?text:\s*root\.ethModuleChecking \? "Checking…" : "Check"[\s\S]*?onClicked:\s*root\.checkEthModule\(\)/)
    assert.match(qml, /call\("eth_module_status",\s*\[\]/)

    // Render fixtures and render.py scenarios exist and parse cleanly.
    const cfgMod = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/config__eth_module.json", import.meta.url), "utf8"))
    assert.equal(cfgMod.value.eth_source, "logos_module")
    const fxOk = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/eth_module_status.json", import.meta.url), "utf8"))
    assert.equal(fxOk.value.status, "ready")
    assert.equal(fxOk.value.head_block, 12399405)
    const fxNotLoaded = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/eth_module_status__not_loaded.json", import.meta.url), "utf8"))
    assert.equal(fxNotLoaded.value.loaded, false)
    const fxUnconf = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/eth_module_status__unconfigured.json", import.meta.url), "utf8"))
    assert.equal(fxUnconf.value.loaded, true)
    assert.equal(fxUnconf.value.chain_configured, false)
    assert.match(fxUnconf.value.detail, /Ethereum RPC app \(eth_rpc_ui\)/)
    assert.match(fxUnconf.value.error, /Ethereum RPC app \(eth_rpc_ui\)/)
    assert.doesNotMatch(fxUnconf.value.detail, /Ethereum settings/)
    assert.doesNotMatch(fxUnconf.value.error, /Ethereum settings/)

    const renderPy = readFileSync(new URL("./tools/render.py", import.meta.url), "utf8")
    for (const sc of ["settings-eth-module", "settings-eth-module-not-loaded", "settings-eth-module-unconfigured"]) {
        assert.match(renderPy, new RegExp(`"${sc}":`))
    }
})
t("Ethereum admin fixtures and admin-eth-error scene use plain screen titles and never expose action ids (R26)", () => {
    const titleByOp = Object.fromEntries(L.ETH_ADMIN_GROUPS.flatMap(g => g.ops.map(o => [o.op, o.title])))
    const underscoredIds = Object.keys(titleByOp).filter(op => op.includes("_"))

    // admin-eth-error fixture and render.py scenario quote the plain title for set_release_delay ("Release delay").
    const errFx = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/admin_eth_plan__error.json", import.meta.url), "utf8"))
    assert.equal(errFx.success, false)
    assert.ok(errFx.error.startsWith(`The vault refused "${titleByOp.set_release_delay}": `), errFx.error)
    assert.match(errFx.error, /\(DelayTooShort\)/)
    for (const id of underscoredIds) {
        assert.equal(errFx.error.includes(id), false, `admin_eth_plan__error.json must not contain ${id}: ${errFx.error}`)
    }
    const renderPy = readFileSync(new URL("./tools/render.py", import.meta.url), "utf8")
    assert.match(renderPy, /"admin-eth-error":[^\n]*selectEthAdminOp\('set_release_delay'\)[^\n]*"admin_eth_plan":\s*"admin_eth_plan__error"/)

    // Plan and pending fixtures carry plain titles in user-facing fields while keeping machine op ids.
    const instFx = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/admin_eth_plan__instant.json", import.meta.url), "utf8"))
    assert.equal(instFx.value.op, "set_caps")
    assert.equal(instFx.value.title, titleByOp.set_caps)

    const schedFx = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/admin_eth_plan__scheduled.json", import.meta.url), "utf8"))
    assert.equal(schedFx.value.op, "set_caps")
    assert.equal(schedFx.value.title, titleByOp.set_caps)
    assert.equal(schedFx.value.action_name, titleByOp.set_caps)

    const pendingFx = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/admin_eth_pending.json", import.meta.url), "utf8"))
    const plainTitles = new Set(Object.values(titleByOp))
    for (const act of pendingFx.value.actions) {
        assert.ok(plainTitles.has(act.action_name), `pending action_name should be a plain screen title, got "${act.action_name}"`)
    }

    for (const file of ["admin_status.json", "admin_status__no_timelock.json"]) {
        const st = JSON.parse(readFileSync(new URL(`../fixtures/v2-demo/${file}`, import.meta.url), "utf8"))
        for (const o of st.value.operations.filter(x => x.side === "ethereum")) {
            const baseOp = o.op.replace(/^eth_/, "")
            assert.equal(o.title, titleByOp[baseOp], `${file} ${o.op} title mismatch`)
        }
    }
})
t("Settings Ethereum source switch reloads registry, vault, deposits, exits, and gate; partial banner prefers plain status_note (R29)", () => {
    assert.deepEqual(L.ethSourceReloadMethods("rpc", false), ["config", "registry", "deposits", "exits"])
    assert.deepEqual(L.ethSourceReloadMethods("logos_module", false), ["config", "eth_module_status", "registry", "deposits", "exits"])
    assert.deepEqual(L.ethSourceReloadMethods("logos_module", true), ["config", "eth_module_status", "registry", "deposits", "exits", "admin_status", "admin_eth_pending"])

    // Transient partial registry prefers plain status_note over raw problems; permanent keeps problems.
    const transientReg = {
        partial: true,
        problems_transient: true,
        problems: ["Ethereum vault: https://sepolia.example/ answered HTTP 503"],
        status_note: "Ethereum is not answering right now; the app will keep trying."
    }
    const permReg = {
        partial: true,
        problems_transient: false,
        problems: ["Ethereum vault: execution reverted"],
        status_note: null
    }
    assert.deepEqual(L.registryPartialLines(transientReg), ["Ethereum is not answering right now; the app will keep trying."])
    assert.deepEqual(L.registryPartialLines(permReg), ["Ethereum vault: execution reverted"])
    assert.deepEqual(L.registryPartialLines(null), [])

    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /objectName:\s*"bridge\.settings\.ethSourceRpc"[\s\S]*?onChosen:\s*root\.selectEthSource\("rpc"\)/)
    assert.match(qml, /objectName:\s*"bridge\.settings\.ethSourceModule"[\s\S]*?onChosen:\s*root\.selectEthSource\("logos_module"\)/)
    const reloadFn = qml.match(/function reloadNetworkScreens\(source\)\s*\{[\s\S]*?\n    \}/)
    assert.ok(reloadFn, "Main.qml must define reloadNetworkScreens(source)")
    assert.match(reloadFn[0], /Logic\.ethSourceReloadMethods\(source,\s*admin !== null \|\| section === "admin"\)/)
    for (const method of L.ethSourceReloadMethods("logos_module", true)) {
        assert.match(reloadFn[0], new RegExp(`\\b${method}:\\s*function\\(\\)`), `reloadNetworkScreens missing loader for ${method}`)
    }
    assert.match(qml, /function selectEthSource\(source\)[\s\S]*?call\("set_eth_source"[\s\S]*?reloadNetworkScreens\(source\)/)
    assert.match(qml, /function saveSettings\(\)[\s\S]*?call\("set_sequencer"[\s\S]*?reloadNetworkScreens\("rpc"\)/)
    assert.match(qml, /objectName:\s*"bridge\.home\.partial"[\s\S]*?Logic\.registryPartialLines\(root\.registry\)/)
})
t("random privacy delay indicator, screen texts, confirmation, and render fixtures (U5)", () => {
    assert.equal(L.stageLook("waiting").word, "Waiting privacy delay")
    assert.equal(L.depositOverviewSub({ stage: "waiting", claim_after: 1794623304 }), "Waiting random privacy delay until " + L.dateText(1794623304))
    assert.equal(L.depositOverviewSub({ stage: "claimable" }), "The random privacy delay has passed")

    const plan = { claim_after: 1794623304, claim_delay: { ready_at: 1794623304, why: L.CLAIM_DELAY_WHY } }
    assert.equal(L.claimReadyAt(plan), 1794623304)
    const detail = L.claimDelayWaitDetail(plan, 1794601704)
    assert.match(detail, /In 6 h/)
    assert.match(detail, /Waiting a random time makes it harder to guess which deposit is yours among others of the same amount/)
    const staticDetail = L.claimDelayWaitDetail(plan, null)
    assert.match(staticDetail, /Ready at 14 Nov 2:28 AM/)
    assert.match(staticDetail, /Waiting a random time makes it harder to guess which deposit is yours among others of the same amount/)

    assert.match(L.claimEarlyConfirmText(), /timing/i)
    assert.match(L.claimEarlyConfirmText(), /links/i)
    assert.deepEqual(L.relayedClaimOptions({ ok: true, claim_early: true }, false, false, false), {})
    assert.deepEqual(L.relayedClaimOptions({ ok: true, claim_early: true }, true, false, false), {})
    assert.deepEqual(L.relayedClaimOptions({ ok: true, claim_early: true }, true, true, false), { claim_early: true, confirm_weaker: true })
    assert.deepEqual(L.relayedClaimOptions({ ok: true, claim_early: true }, true, true, true), { after_uncertain: true, claim_early: true, confirm_weaker: true })
    assert.deepEqual(L.relayedClaimOptions({ ok: true, claim_early: false }, true, true, false), {})
    // Recorded override (using the module's exact `override_recorded` field): never asks again.
    assert.deepEqual(
        L.relayedClaimOptions(
            { ok: true, claim_early: true, claim_delay: { waiting: true, ready_at: 1794623304, remaining_s: 3600, why: L.CLAIM_DELAY_WHY, override_recorded: true } },
            true,
            true,
            false
        ),
        {}
    )

    const exitWaiting = {
        stage: "burned",
        release_delay: { waiting: true, override_recorded: false, ready_at: 1794623304, remaining_s: 21600, why: L.RELEASE_DELAY_WHY },
        release: { vault_note: "fallback" }
    }
    const exitText = L.exitStatusText(exitWaiting, 1794601704)
    assert.match(exitText, /Waiting random privacy delay until 14 Nov 2:28 AM \(in 6 h\)/)
    assert.match(exitText, /Waiting a random time makes it harder to guess which exit is yours among others of the same amount/)
    const exitOverridden = {
        stage: "burned",
        release_delay: { waiting: true, override_recorded: true, ready_at: 1794623304, remaining_s: 21600, why: L.RELEASE_DELAY_WHY },
        release: { vault_note: "fallback" }
    }
    assert.equal(L.exitStatusText(exitOverridden, 1794601704), "fallback")

    // Privacy indicator & render fixtures checks.
    const fx = (name) => JSON.parse(readFileSync(new URL(`../fixtures/v2-demo/${name}.json`, import.meta.url), "utf8")).value
    const claimDefault = fx("privacy_report__claim")
    assert.equal(claimDefault.privacy_delay.active, true)
    assert.equal(claimDefault.privacy_delay.status, "on")
    assert.match(L.privacyDelayText(claimDefault), /Waiting a random time makes it harder to guess which deposit is yours among others of the same amount/)

    const claimEarly = fx("privacy_report__claim__claim_early")
    assert.equal(claimEarly.privacy_delay.active, false)
    assert.equal(claimEarly.privacy_delay.status, "overridden")
    assert.match(L.privacyDelayText(claimEarly), /random wait before the claim is skipped/i)
    assert.match(L.privacyHeadline(claimEarly), /random privacy delay/)
    assert.match(L.acceptText(claimEarly, "this claim"), /timing links the claim to the deposit/)

    const redeemDefault = fx("privacy_report__redeem")
    assert.equal(redeemDefault.privacy_delay.active, true)
    assert.equal(redeemDefault.privacy_delay.status, "on")
    assert.match(L.privacyDelayText(redeemDefault), /Random release delay/)

    const MODULE_DELAY_KEYS = ["override_recorded", "ready_at", "remaining_s", "waiting", "why"]
    for (const name of ["claim_plan", "claim_plan__names", "relayed_claim_check"]) {
        const v = fx(name)
        assert.equal(v.claim_early, true, name)
        assert.ok(v.claim_after > 0, name)
        assert.equal(v.claim_delay.waiting, true, name)
        assert.equal(v.claim_delay.override_recorded, false, name)
        assert.deepEqual(Object.keys(v.claim_delay).sort(), MODULE_DELAY_KEYS, `${name}.claim_delay keys must match module`)
        assert.match(v.claim_delay.why, /Waiting a random time makes it harder to guess which deposit is yours among others of the same amount/, name)
        const pr = v.privacy_report || v.privacy
        assert.equal(pr.privacy_delay.status, "on", name)
    }
    // Every fixture in v2-demo: any claim_delay / release_delay object must have the module's exact keys.
    const fxDir = new URL("../fixtures/v2-demo/", import.meta.url)
    const checkDelayKeys = (obj, where) => {
        if (!obj || typeof obj !== "object") return
        if (Array.isArray(obj)) {
            obj.forEach((item, idx) => checkDelayKeys(item, `${where}[${idx}]`))
            return
        }
        for (const [k, v] of Object.entries(obj)) {
            if ((k === "claim_delay" || k === "release_delay") && v && typeof v === "object") {
                assert.deepEqual(Object.keys(v).sort(), MODULE_DELAY_KEYS, `${where}.${k} keys must match module`)
            } else {
                checkDelayKeys(v, `${where}.${k}`)
            }
        }
    }
    for (const file of readdirSync(fxDir)) {
        if (!file.endsWith(".json")) continue
        checkDelayKeys(JSON.parse(readFileSync(new URL(file, fxDir), "utf8")), file)
    }

    const planDep = fx("plan_deposit")
    assert.match(planDep.claim_advice, /Waiting a random time makes it harder to guess which deposit is yours among others of the same amount/)
    assert.doesNotMatch(planDep.claim_advice, /no sooner than 24 h/)
    for (const p of planDep.pieces) {
        assert.equal("claim_after_s" in p, false, "plan_deposit pieces must not show an unenforced claim_after_s")
    }

    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /objectName:\s*rail\.objectName \? rail\.objectName \+ "\.delay" : ""/)
    assert.match(qml, /Logic\.privacyDelayText\(rail\.report\)/)
    assert.match(qml, /objectName:\s*"bridge\.claim\.timingWait"[\s\S]*?Logic\.claimDelayWaitDetail/)
    assert.match(qml, /objectName:\s*"bridge\.claimfile\.privacyDelay"/)
    assert.match(qml, /objectName:\s*"bridge\.claimfile\.timingWait"/)
    assert.match(qml, /objectName:\s*"bridge\.claimfile\.timingNow"/)
    assert.match(qml, /objectName:\s*"bridge\.claimfile\.confirmEarly"/)
    assert.match(qml, /Logic\.relayedClaimOptions\(rcCheck,\s*rcClaimNow,\s*rcClaimConfirm,\s*afterUncertain\)/)
    assert.match(qml, /claim_delay\.override_recorded/)
    assert.doesNotMatch(qml, /early_override/)
    assert.doesNotMatch(qml, /Claim each piece no sooner than a day after it/)
})
t("a sent transaction still waiting for its block never reads as failed or merely running", () => {
    assert.equal(L.jobLook("running", { waiting_for_block: true }).word, "Sent, waiting")
    assert.equal(L.jobLook("running", {}).word, "Running")
    assert.equal(L.jobLook("done", { waiting_for_block: true }).word, "Finished")
})
t("wei is shown as ETH, digit for digit", () => {
    assert.equal(L.weiText("10030000000000000"), "0.01003 ETH")
    assert.equal(L.weiText("1000000000000000000"), "1 ETH")
    assert.equal(L.weiText("1234500000000000000000"), "1,234.5 ETH")
    assert.equal(L.weiText("1"), "0.000000000000000001 ETH")
    assert.equal(L.weiText("0"), "0 ETH")
})
t("a finished job says what the person got and where to go next", () => {
    const claim = { kind: "claim", state: "done", subject: "dep-1", result: { block: 7 } }
    assert.equal(L.jobDone(claim, [{ id: "dep-1", denom_text: "0.01", symbol: "ETH" }]).title, "Your 0.01 ETH arrived on Logos")
    assert.equal(L.jobDone(claim, []).go, "holdings")
    assert.equal(L.jobDone({ kind: "redeem", state: "done", result: { tx: "ab" } }, []).go, "exits")
    assert.match(L.jobDone({ kind: "claim", state: "done", result: { dry_run: true, simulated_in: "2 s" } }, []).more, /Nothing was proven or sent/)
    assert.equal(L.jobDone({ kind: "claim", state: "running", result: null }, []).title, "")
})
t("a stopped job offers the way on, and a missing fee says what to do", () => {
    const failed = { kind: "claim", state: "failed", error: { code: "wallet_failed", message: "The Names Wallet says: not enough LEZ to pay the fee: this account holds 0 LEZ" } }
    assert.equal(L.jobRetry(failed).go, "claim")
    assert.match(L.jobRetry(failed).hint, /Add LEZ to it in the Names app/)
    assert.equal(L.jobRetry({ kind: "redeem", state: "cancelled", error: { message: "Cancelled; nothing was signed or sent." } }).hint, "")
    // An unknown outcome is never offered as a plain retry.
    for (const state of ["running", "unknown", "partly_sent", "done"]) assert.equal(L.jobRetry({ kind: "claim", state, error: { message: "x" } }).button, "")
})
t("who pays the claim's fee is said from the bridge's own numbers, never assumed", () => {
    assert.match(L.claimFee({ sponsor_amount: "0", claims_float_covers: null }).line, /You pay it.*before you deposit/)
    assert.equal(L.claimFee({ sponsor_amount: "20000000", claims_float_covers: 0 }).self, true)
    assert.match(L.claimFee({ sponsor_amount: "20000000", claims_float_covers: 4 }).line, /^Paid by the bridge/)
    assert.doesNotMatch(L.claimFee(null).line, /Paid by/)
})
t("Move follows the way back with its own steps until it is paid out", () => {
    const reg = { vault: {}, lez: {}, deposits_open: { ok: true } }
    const claimed = { id: "dep-1", denom_text: "0.01", symbol: "ETH", stage: "claimed" }
    const burning = L.moveStep({ registry: reg, deposits: [claimed], job: { kind: "redeem", state: "running", phase: "prove" } })
    assert.deepEqual(burning.steps, L.MOVE_BACK_STEPS)
    assert.doesNotMatch(burning.title + burning.text, /deposit/)
    const row = { id: "x-0", amount: "0.01 ETH", word: "Recorded on Ethereum", text: "Ask for the payout.", waitsForYou: true, released: false }
    const back = L.moveStep({ registry: reg, deposits: [claimed], withdrawals: [row] })
    assert.equal(back.step, "back"); assert.equal(back.action, "exits"); assert.match(back.title, /0.01 ETH/)
    // Paid out: the start again, not a trap.
    assert.notEqual(L.moveStep({ registry: reg, deposits: [claimed], withdrawals: [{ ...row, released: true }], accounts: [{ kind: "private" }] }).step, "back")
    // A deposit that waits for the person is not hidden by a withdrawal that doesn't.
    const ready = { id: "dep-2", denom_text: "0.1", symbol: "ETH", stage: "claimable" }
    assert.equal(L.moveStep({ registry: reg, deposits: [ready], withdrawals: [{ ...row, waitsForYou: false }] }).step, "claim")
})
t("Move counts other people only, and says when they are few", () => {
    const own = [{ stage: "claimed", denom_text: "0.01", symbol: "ETH" }]
    assert.equal(L.denomOthersCount({ deposits: 5, lez_claims: 0 }, own, "ETH", "0.01"), 4)
    assert.equal(L.denomOthersCount({ deposits: 5, lez_claims: 1 }, own, "ETH", "0.01"), 4)
    assert.equal(L.denomOthersCount({ deposits: 5, lez_claims: 0 }, [{ ...own[0], stage: "waiting" }], "ETH", "0.01"), 4)
    assert.match(L.moveCrowdText(4), /easy to guess/)
    assert.doesNotMatch(L.moveCrowdText(40), /easy to guess/)
})
t("Move never calls a private account public because the claim was early, and says who pays the fee", () => {
    const deposits = [{ id: "dep-1", denom_text: "0.01", symbol: "ETH", account_kind: "private", stage: "claimed" }]
    const done = L.moveStep({ deposits, job: { kind: "claim", state: "done", subject: "dep-1", meta: { deposit: "dep-1", privacy: "weaker" }, result: { tx: "ab" } }, registry: {} })
    assert.equal(done.step, "done")
    assert.doesNotMatch(done.text, /public/)
    const how = L.moveStep({ accounts: [{ account: "Private/x", kind: "private" }], registry: { vault: {}, lez: { sponsor_amount: "0", claims_float_covers: null }, deposits_open: { ok: true } } })
    assert.equal(how.step, "amount")
    assert.match(how.text, /have a little LEZ/)
})
t("a claim that runs is not offered again, and a skipped delay is not called passed", () => {
    const d = { id: "dep-1", stage: "claimable", claim_early_override: true }
    assert.equal(L.claimRunning(d, [{ kind: "claim", subject: "dep-1", state: "running" }]), true)
    assert.equal(L.claimRunning(d, [{ kind: "claim", subject: "dep-1", state: "cancelled" }]), false)
    assert.equal(L.claimRunning(d, [{ kind: "claim", subject: "dep-2", state: "running" }]), false)
    assert.equal(L.depositOverviewSub(d), "You chose to claim early")
    assert.equal(L.jobsEnded([{ id: "j", state: "running" }], [{ id: "j", state: "done" }]), true)
    assert.equal(L.jobsEnded([{ id: "j", state: "running" }], [{ id: "j", state: "running" }]), false)
})
t("no advice to undo what can't be undone any more", () => {
    const r = { level: "reduced", weakened_by: [{ key: "claim_early", title: "x" }] }
    assert.match(L.privacyHeadline(r), /wait for the random time/)
    assert.doesNotMatch(L.privacyHeadline(r, ["claim_early"]), /wait for the random time|undefined|Nobody else/)
})
t("the claim page keeps saying the early claim was chosen", () => {
    assert.equal(L.earlyRecorded({ claim_delay: { override_recorded: true } }), true)
    assert.equal(L.earlyRecorded({ claim_delay: { waiting: true } }), false)
    assert.equal(L.earlyRecorded(null), false)
})
t("the first page follows a withdrawal, and never says sent-back tokens are still held", () => {
    assert.doesNotMatch(L.depositOverviewSub({ stage: "claimed" }), /holdings/)
    const burned = { id: "a-0", stage: "burned", denom_text: "0.01", symbol: "ETH", update_status: { stage: "waiting", text: "Waiting for the next bridge update." } }
    // A burn the wallet is already proving is not "waiting" for the person.
    assert.equal(L.exitStageLook({ stage: "proposed", wallet_phase: "approve" }, 0).word, "Waiting in your wallet")
    assert.equal(L.exitStageLook({ stage: "proposed", wallet_phase: "prove" }, 0).word, "Your wallet is working on it")
    assert.match(L.homeWithdrawals([{ id: "w", stage: "proposed", wallet_phase: "prove", denom_text: "1", symbol: "ETH" }], {}, null)[0].text, /makes the proof/)
    assert.match(L.homeWithdrawals([{ id: "w", stage: "proposed", wallet_phase: "approve", denom_text: "1", symbol: "ETH" }], {}, null)[0].text, /Approve it/)
    const rows = L.homeWithdrawals([{ id: "p", stage: "planned" }, { id: "n", stage: "not_sent" }, burned], { "a-0": { stage: "released" } }, null)
    assert.equal(rows.length, 1)
    assert.equal(rows[0].word, "Paid out")
    assert.match(L.homeWithdrawals([burned], {}, null)[0].text, /next bridge update/)
    assert.deepEqual(L.movedByApp([{ stage: "claimed", symbol: "ETH", denom_text: "0.01" }, { stage: "waiting", symbol: "ETH", denom_text: "0.1" }], [burned]), [{ symbol: "ETH", arrived: "0.01", back: "0.01" }])
})
t("a claim is never called private because its proof is", () => {
    const rep = crowd => ({ flow: "claim", level: "private", weakened_by: [], crowd })
    assert.equal(L.privacyLook("private", rep(null)).word, "Can be guessed")
    assert.equal(L.privacyLook("private", rep({ small: true, text: "T" })).tone, "warn")
    assert.equal(L.privacyLook("private", rep({ small: false, text: "T" })).word, "Hard to guess")
    assert.match(L.privacyHeadline(rep({ small: true, text: "T." })), /the times can\. T\.$/)
    for (const f of ["deposit", "claim", "redeem"]) assert.notEqual(L.privacyLook("private", { flow: f }).word, "Private")
})
t("Move follows a withdrawal forward only, and says that it was paid", () => {
    const exit = { id: "x", stage: "burned", symbol: "ETH", denom_text: "0.01" }
    const at = (pay, justPaid) => L.moveStep({ registry: { vault: {} }, connected: true, accounts: [{}], justPaid, withdrawals: L.homeWithdrawals([exit], pay ? { x: pay } : {}, 1000) })
    const wait = { stage: "recorded", settle_offer: { available: true }, release_delay: { waiting: true, ready_at: 5000 } }
    const done = [null, { stage: "burned" }, wait, { ...wait, release_delay: { waiting: false } }, { ...wait, settle_id: "s", settle: { stage: "proving" } }].map(p => at(p).progress.done)
    assert.deepEqual(done, [2, 2, 3, 4, 4], "once the random wait is over, \"Wait\" is behind you")
    assert.equal(at({ stage: "released" }, "x").step, "paid")
    assert.match(at({ stage: "released" }, "x").title, /^Complete: 0.01 ETH is in your Ethereum account$/)
    assert.notEqual(at({ stage: "released" }, "").step, "paid")
})
t("large amounts count in full, and a paid request is never asked for again", () => {
    const dep = (stage, commitment) => ({ stage, commitment, symbol: "dUSDC", denom_text: "1,000" })
    assert.deepEqual(L.movedByApp([dep("claimed"), dep("claimed")], [{ stage: "burned", symbol: "dUSDC", denom_text: "1,000" }]), [{ symbol: "dUSDC", arrived: "2,000", back: "1,000" }])
    assert.equal(L.depositPaid({ commitment: "0xAB" }, [dep("requested", "0xab")]), null)
    assert.equal(L.depositPaid({ commitment: "0xAB" }, [dep("included", "0xcd")]), null)
    assert.equal(L.depositPaid({ commitment: "0xAB" }, [dep("included", "0xab")]).stage, "included")
    assert.equal(L.depositPaid(null, null), null)
})
t("before a burn: how long it takes, and warnings that look like warnings", () => {
    const reg = { vault: { min_release_delay_s: 0, tokens: [{ release_delay_s: 3600 }], committee_gate: { contest_window_s: 86400, contest_window_text: "24 h" } } }
    assert.equal(L.payoutWhen(reg), "After the bridge's next update, which has no fixed time yet. Then come a planned 24-hour safety check, a planned 1-hour delay and a random wait of up to 24 hours, for your privacy. You come back once, to press Pay me out.")
    // Both waits as the vault has them now, and nothing about a day or a schedule that no one keeps.
    assert.match(L.payoutWhen({ vault: { min_release_delay_s: 7200, committee_gate: { contest_window_s: 6 * 3600, contest_window_text: "6 h" } } }), /a planned 6-hour safety check, a planned 2-hour delay and/)
    assert.match(L.payoutWhen({ ...reg, payout_service: { here: false } }), /finish it yourself: this bridge has no payout service yet\.$/)
    assert.equal(L.payoutWhen({ vault: {} }), "")
    assert.equal(L.redeemWarningTone("This recipient is a contract. Make sure"), "warn")
    assert.equal(L.redeemWarningTone("Your Names Wallet checks that"), "")
    assert.equal(L.redeemWarningTone("This computer has no proof helper for this bridge, and"), "warn")
    assert.equal(L.jobLook("running", { phase: "approve" }).word, "Waiting for you")
})
t("a paid withdrawal never says it is still waiting, though its row is older", () => {
    const row = { stage: "burned", update_status: { stage: "pending", text: "In a bridge update; final on Ethereum in 24 h.", finalize_at: 0, remaining_s: 86400 } }
    const waiting = L.exitCardText(row, { stage: "burned" }, { text: "step" }, null)
    assert.match(waiting, /final on Ethereum/)
    for (const stage of ["recorded", "proved", "settling", "released"]) assert.equal(L.exitCardText(row, { stage }, { text: "step" }, null), "step")
    assert.match(L.exitCardText(row, null, { text: "step" }, null), /final on Ethereum/)
})
t("burn recovery address parser and stage labels (R40 recover_exits)", () => {
    const a1 = "0x68B54942A37aE5ceBA34D47eFB8d33a293d3975d"
    const a2 = "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F"
    assert.equal(L.parseRecoverEthDests("").ok, false)
    assert.match(L.parseRecoverEthDests("").error, /1 to 8/)
    assert.deepEqual(L.parseRecoverEthDests(a1), { ok: true, addresses: [a1], error: "" })
    assert.deepEqual(L.parseRecoverEthDests(`${a1}, ${a2}\n${a1.toLowerCase()}`), { ok: true, addresses: [a1, a2], error: "" })
    assert.equal(L.parseRecoverEthDests("not-an-address").ok, false)
    assert.equal(L.parseRecoverEthDests("0x0000000000000000000000000000000000000000").ok, false)
    const nine = Array.from({ length: 9 }, (_, i) => "0x" + String(i + 1).padStart(40, "a")).join(", ")
    assert.equal(L.parseRecoverEthDests(nine).ok, false)
    assert.match(L.parseRecoverEthDests(nine).error, /at most 8/)

    // Stage labels distinguish vault-recorded vs LEZ-only send-backs vs private redeem pieces (R41).
    assert.equal(
        L.recoverExitStageText({ stage: "burned", kind: "send_back", source: "vault_and_lez", leaf_index: 0 }),
        "Recorded on Ethereum (ready to follow)"
    )
    assert.equal(
        L.recoverExitStageText({ stage: "burned", kind: "send_back", source: "vault", leaf_index: 2 }),
        "Recorded on Ethereum (ready to follow)"
    )
    assert.equal(
        L.recoverExitStageText({ stage: "burned", kind: "send_back", source: "lez", leaf_index: null }),
        "Left Logos, waiting for the next bridge update"
    )
    assert.equal(
        L.recoverExitStageText({ stage: "burned", kind: "redeem", source: "lez", leaf_index: null }),
        "Left Logos (found again here)"
    )
    assert.equal(L.recoverExitStageText("burned"), "Left Logos, waiting for the next bridge update")
    assert.match(L.recoverExitStageText("checking"), /Logos/)
    assert.match(L.recoverExitStageText("reverted"), /still there/)
    assert.match(L.recoverExitsReadingText({ scanned: 100, total: 1000 }), /100 of 1,000/)

    // Recovery poll decision & busy-reset wiring in Main.qml (R41).
    assert.equal(L.recoverPollDecision(3, 3, "recover"), "poll")
    assert.equal(L.recoverPollDecision(3, 3, "home"), "stop")
    assert.equal(L.recoverPollDecision(2, 3, "recover"), "ignore")
    assert.equal(L.recoverPollDecision(2, 3, "home"), "ignore")

    const fxRecNames = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/recover__names.json", import.meta.url), "utf8")).value
    assert.equal(fxRecNames.exits.available, true)
    assert.equal(fxRecNames.exits.method, "recover_exits")

    const fxRecExits = JSON.parse(readFileSync(new URL("../fixtures/v2-demo/recover_exits.json", import.meta.url), "utf8")).value
    assert.equal(Array.isArray(fxRecExits.found), true)
    assert.equal(fxRecExits.found.length, 1)
    assert.equal(fxRecExits.found[0].id.startsWith("sb-"), true)
    assert.equal(Array.isArray(fxRecExits.repaired), true)
    assert.equal(Array.isArray(fxRecExits.limits), true)
    assert.ok(fxRecExits.limits.length >= 3)
    assert.match(fxRecExits.limits[2], /private account.*Burned on Logos \(found by recovery\)/i)

    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /call\("recover_exits"/)
    assert.match(qml, /objectName:\s*"bridge\.recover\.ethDests"/)
    assert.match(qml, /objectName:\s*"bridge\.recover\.scanExits"/)
    assert.match(qml, /objectName:\s*"bridge\.recover\.exitsReading"/)
    assert.match(qml, /objectName:\s*"bridge\.recover\.exitsResult"/)
    assert.match(qml, /Logic\.recoverExitStageText\(modelData\)/)
    assert.match(qml, /function cancelRecoverPolls\(\)[\s\S]*?recBusy = false[\s\S]*?recExitsBusy = false/)
    assert.match(qml, /onSectionChanged:[\s\S]*?if \(section !== "recover"\) cancelRecoverPolls\(\)/)
    assert.match(qml, /Logic\.recoverPollDecision\(seq, root\.recSeq, root\.section\)[\s\S]*?root\.recBusy = false/)
    assert.match(qml, /Logic\.recoverPollDecision\(seq, root\.recExitsSeq, root\.section\)[\s\S]*?root\.recExitsBusy = false/)
})

t("moveStep covers all 13 steps, precedence, fallbacks, public accounts, and plain language (R54)", () => {
    const VALID_STEPS = ["loading", "offline", "closed", "connect", "amount", "send", "arriving", "waiting", "claim", "approve", "proving", "sent", "done"]
    const VALID_ACTIONS = ["retry", "connect", "make", "copy", "claim", "cancel", "again", ""]
    const JARGON = /\b(anchors?|anchored|nullifiers?|commitments?|light[\s-]?client|deployments?|call\s?data|epochs?|floats?)\b|!/i

    const openReg = {
        deposits_open: { ok: true, code: null, text: null, retry: false },
        tokens: [{ symbol: "dUSDC", denoms: [{ index: 0, text: "100", deposits: 5, lez_claims: 2 }] }]
    }
    const closedReg = {
        deposits_open: { ok: false, code: "closed", text: "This bridge is closed.", retry: false },
        tokens: []
    }
    const pausedReg = {
        deposits_open: { ok: false, code: "deposits_frozen", text: "Deposits are frozen.", retry: false },
        tokens: []
    }
    const privAccounts = [{ account: "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC", kind: "private" }]
    const pubAccounts = [{ account: "6iArKUXxhUJqS7kCaPNhwMWt3ro71PDyBj7jwAyE2VQV", kind: "public" }]
    const reqObj = {
        denom_text: "100",
        symbol: "dUSDC",
        total_text: "100",
        account_kind: "private",
        deposit: { id: "dep-req-1", account_kind: "private" }
    }
    // 2026-11-14 14:05:00 UTC -> 1794665100; same day 11:00:00 UTC -> 1794654000
    const nowSameDay = 1794654000
    const readyAt1405 = 1794665100

    const seenTexts = []
    function checkShape(res, expectedStep, expectedAction, expectedDone) {
        assert.ok(VALID_STEPS.includes(res.step), `valid step: ${res.step}`)
        assert.ok(VALID_ACTIONS.includes(res.action), `valid action: ${res.action}`)
        assert.equal(res.step, expectedStep)
        if (expectedAction !== undefined) assert.equal(res.action, expectedAction)
        assert.equal(res.progress.total, 5)
        if (expectedDone !== undefined) assert.equal(res.progress.done, expectedDone)
        assert.equal(typeof res.title, "string")
        assert.equal(typeof res.text, "string")
        assert.equal(typeof res.button, "string")
        assert.equal(typeof res.tone, "string")
        assert.equal(typeof res.depositId, "string")
        assert.ok(res.title.length > 0, `${res.step} title non-empty`)
        assert.ok(res.text.length > 0, `${res.step} text non-empty`)
        if (res.action === "") assert.equal(res.button, "")
        else assert.ok(res.button.length > 0, `${res.step} button non-empty`)
        seenTexts.push({ step: res.step, title: res.title, text: res.text, button: res.button })
        return res
    }

    // 1. loading
    checkShape(L.moveStep({ registry: null, registryError: "" }), "loading", "", 0)

    // 2. offline
    checkShape(L.moveStep({ registry: null, registryError: "light client rpc failed!" }), "offline", "retry", 0)

    // With no Ethereum server left it is Ethereum that is named, not the bridge or its module.
    for (const e of ["could not reach Ethereum: none of its 3 servers gives an answer.", "the Ethereum RPC https://x.example did not answer in time; try again"])
        assert.equal(checkShape(L.moveStep({ registry: null, registryError: e }), "offline", "retry", 0).title, "Cannot reach Ethereum")

    assert.equal(checkShape(L.moveStep({ registry: { deposits_open: { ok: false, code: "ethereum_unread", text: "anchor float" } } }), "closed", "retry", 0).title, "Cannot reach Ethereum")

    // 3. closed (permanent and retryable variants)
    checkShape(L.moveStep({ registry: closedReg, connected: true, accounts: privAccounts }), "closed", "", 0)
    checkShape(L.moveStep({ registry: pausedReg, connected: true, accounts: privAccounts }), "closed", "retry", 0)
    for (const code of ["light_client_stale", "light_client_stopped", "gate_disputed", "old_verifier", "gate_stopped", "wrong_bridge", "lez_unreachable", "mint_frozen"]) {
        const r = L.moveStep({ registry: { deposits_open: { ok: false, code, text: "anchor float" } }, connected: true })
        assert.equal(r.step, "closed")
        seenTexts.push({ step: `closed:${code}`, title: r.title, text: r.text, button: r.button })
    }
    checkShape(L.moveStep({ registry: { tokens: [] }, connected: true }), "closed", "retry", 0)

    // 4. connect
    checkShape(L.moveStep({ registry: openReg, connected: false, accounts: [] }), "connect", "connect", 0)

    // 5. amount
    const amtStep = checkShape(L.moveStep({ registry: openReg, connected: true, accounts: privAccounts }), "amount", "make", 1)
    assert.equal(amtStep.title, "How much?")

    // 6. send
    const sendStep = checkShape(L.moveStep({ registry: openReg, connected: true, accounts: privAccounts, request: reqObj }), "send", "copy", 1)
    assert.equal(sendStep.depositId, "dep-req-1")
    assert.equal(sendStep.button, "Copy request")

    // 7. arriving (included and finalized)
    const incStep = checkShape(L.moveStep({
        registry: openReg, connected: true,
        deposits: [{ id: "dep-inc", stage: "included", denom_text: "100", symbol: "dUSDC", account_kind: "private" }]
    }), "arriving", "", 2)
    assert.equal(incStep.depositId, "dep-inc")
    assert.match(incStep.text, /about 15 minutes/)
    assert.match(incStep.text, /up to 4 hours/)

    const finStep = checkShape(L.moveStep({
        registry: openReg, connected: true,
        deposits: [{ id: "dep-fin", stage: "finalized", denom_text: "100", symbol: "dUSDC", account_kind: "private" }]
    }), "arriving", "", 2)
    assert.equal(finStep.depositId, "dep-fin")
    assert.match(finStep.text, /up to 4 hours/)

    // 8. waiting
    const waitStep = checkShape(L.moveStep({
        registry: openReg, connected: true, now: nowSameDay,
        deposits: [{ id: "dep-wait", stage: "waiting", denom_text: "100", symbol: "dUSDC", claim_after: readyAt1405, account_kind: "private" }]
    }), "waiting", "", 3)
    assert.equal(waitStep.depositId, "dep-wait")
    assert.match(waitStep.title, /until 2:05 PM/)
    assert.match(waitStep.text, /random wait is planned/)

    // 9. claim
    const claimStep = checkShape(L.moveStep({
        registry: openReg, connected: true,
        deposits: [{ id: "dep-claim", stage: "claimable", denom_text: "100", symbol: "dUSDC", account_kind: "private" }]
    }), "claim", "claim", 4)
    assert.equal(claimStep.depositId, "dep-claim")

    // 10. approve (via job.phase === "approve" and via needs)
    const appJobStep = checkShape(L.moveStep({
        registry: openReg, connected: true,
        job: { id: "wr-1", kind: "claim", state: "running", phase: "approve", can_cancel: true, subject: "dep-claim" }
    }), "approve", "cancel", 4)
    assert.equal(appJobStep.depositId, "dep-claim")

    for (const nk of ["connect", "private_account", "public_account", "secret", "token_source", "network", "programs", "other"]) {
        const nr = L.moveStep({ needs: { needs: nk, request: { state: "pending" } } })
        assert.equal(nr.step, "approve")
        seenTexts.push({ step: `needs:${nk}`, title: nr.title, text: nr.text, button: nr.button })
    }
    checkShape(L.moveStep({ needs: { needs: "secret", request: { state: "rejected" } } }), "approve", "retry", 1)
    checkShape(L.moveStep({ needs: { needs: "secret", back: true, request: { state: "pending" } } }), "approve", "cancel", 0)
    assert.equal(L.moveStep({ needs: { needs: "programs", back: true, request: { state: "pending" } } }).steps[4], "Paid out")
    assert.equal(L.moveStep({ needs: { needs: "programs", request: { state: "pending" } } }).steps[4], "Receive")
    checkShape(L.moveStep({ needs: { needs: "secret", request: { state: "expired" } } }), "approve", "retry", 1)

    // 11. proving (running and paused)
    const provStep = checkShape(L.moveStep({
        job: { id: "j-1", kind: "claim", state: "running", phase: "prove", elapsed_s: 292, prove_estimate_s: 671, can_cancel: true, subject: "dep-claim" }
    }), "proving", "cancel", 4)
    assert.equal(provStep.depositId, "dep-claim")
    assert.match(provStep.text, /about 11 minutes/)

    checkShape(L.moveStep({
        job: { id: "j-2", kind: "claim", state: "paused", phase: "prove", can_cancel: false, subject: "dep-claim" }
    }), "proving", "", 4)

    // 12. sent (job.waiting_for_block)
    const sentStep = checkShape(L.moveStep({
        job: { id: "j-3", kind: "claim", state: "running", phase: "confirm", waiting_for_block: true, can_cancel: false, subject: "dep-claim" }
    }), "sent", "", 4)
    assert.equal(sentStep.depositId, "dep-claim")

    // 13. done
    const doneStep = checkShape(L.moveStep({
        job: { id: "j-4", kind: "claim", state: "done", subject: "dep-claim", meta: { privacy: "private" }, result: { block: 5120 } },
        deposits: [{ id: "dep-claim", stage: "claimed", denom_text: "100", symbol: "dUSDC", account_kind: "private" }]
    }), "done", "again", 5)
    assert.equal(doneStep.depositId, "dep-claim")
    assert.equal(doneStep.button, "Move more")
    assert.match(doneStep.title, /100 dUSDC/)

    // Precedence: a claimable deposit beats a closed bridge and beats offline
    const claimOverClosed = checkShape(L.moveStep({
        registry: closedReg, connected: true,
        deposits: [{ id: "dep-c1", stage: "claimable", denom_text: "100", symbol: "dUSDC", account_kind: "private" }]
    }), "claim", "claim", 4)
    assert.equal(claimOverClosed.depositId, "dep-c1")

    const claimOverOffline = checkShape(L.moveStep({
        registry: null, registryError: "offline",
        deposits: [{ id: "dep-c2", stage: "claimable", denom_text: "100", symbol: "dUSDC", account_kind: "private" }]
    }), "claim", "claim", 4)
    assert.equal(claimOverOffline.depositId, "dep-c2")

    // Precedence: two deposits, the claimable one wins; waiting beats finalized; other-bridge deposits skipped
    const twoDeps = checkShape(L.moveStep({
        registry: openReg, connected: true, now: nowSameDay,
        deposits: [
            { id: "dep-w", stage: "waiting", claim_after: readyAt1405, denom_text: "100", symbol: "dUSDC" },
            { id: "dep-other", stage: "claimable", deployment: { current: false, label: "old-bridge" }, denom_text: "1,000", symbol: "dUSDC" },
            { id: "dep-c", stage: "claimable", denom_text: "100", symbol: "dUSDC" }
        ]
    }), "claim", "claim", 4)
    assert.equal(twoDeps.depositId, "dep-c")

    const waitBeatsFin = checkShape(L.moveStep({
        registry: openReg, connected: true, now: nowSameDay,
        deposits: [
            { id: "dep-f", stage: "finalized", denom_text: "100", symbol: "dUSDC" },
            { id: "dep-w", stage: "waiting", claim_after: readyAt1405, denom_text: "100", symbol: "dUSDC" }
        ]
    }), "waiting", "", 3)
    assert.equal(waitBeatsFin.depositId, "dep-w")

    // Other-bridge deposit alone does not block starting a new deposit
    checkShape(L.moveStep({
        registry: openReg, connected: true, accounts: privAccounts,
        deposits: [{ id: "dep-other", stage: "claimable", deployment: { current: false, label: "old" } }]
    }), "amount", "make", 1)

    // Precedence: needs beats deposits; running job beats needs
    checkShape(L.moveStep({
        registry: openReg, connected: true,
        needs: { needs: "secret", request: { state: "pending" } },
        deposits: [{ id: "dep-c", stage: "claimable", denom_text: "100", symbol: "dUSDC" }]
    }), "approve", "cancel", 3) // asked for a deposit that is ready: the bar never goes back to "Send"

    checkShape(L.moveStep({
        registry: openReg, connected: true,
        job: { id: "j-run", kind: "claim", state: "running", phase: "prove", can_cancel: true, subject: "dep-c" },
        needs: { needs: "secret", request: { state: "pending" } },
        deposits: [{ id: "dep-c", stage: "claimable", denom_text: "100", symbol: "dUSDC" }]
    }), "proving", "cancel", 4)

    // Unknown stage falls back to arriving and never throws
    const unk = checkShape(L.moveStep({
        deposits: [{ id: "dep-unk", stage: "some_unknown_stage", denom_text: "100", symbol: "dUSDC" }]
    }), "arriving", "", 2)
    assert.equal(unk.depositId, "dep-unk")
    assert.equal(L.moveStep(null).step, "loading")
    assert.equal(L.moveStep(undefined).step, "loading")
    assert.equal(L.moveStep({ deposits: [null, undefined, { id: "dep-nostage" }] }).step, "arriving")

    // Busy flag turns active button into "Working…"
    assert.equal(L.moveStep({ registry: openReg, connected: true, accounts: privAccounts, busy: true }).button, "Working…")
    assert.equal(L.moveStep({ registry: openReg, connected: true, deposits: [{ id: "d1", stage: "waiting" }], busy: true }).button, "")

    // Never say something is private when the deposit goes to a public account
    const pubSteps = [
        L.moveStep({ registry: openReg, connected: true, accounts: pubAccounts }),
        L.moveStep({ registry: openReg, connected: true, request: { denom_text: "100", symbol: "dUSDC", account_kind: "public", deposit: { id: "d-pub", account_kind: "public" } } }),
        L.moveStep({ deposits: [{ id: "d-pub", stage: "included", denom_text: "100", symbol: "dUSDC", account_kind: "public" }] }),
        L.moveStep({ now: nowSameDay, deposits: [{ id: "d-pub", stage: "waiting", denom_text: "100", symbol: "dUSDC", claim_after: readyAt1405, account_kind: "public" }] }),
        L.moveStep({ deposits: [{ id: "d-pub", stage: "claimable", denom_text: "100", symbol: "dUSDC", account_kind: "public" }] }),
        L.moveStep({ needs: { needs: "public_account", request: { state: "pending" } } }),
        L.moveStep({ job: { id: "j-pub", kind: "claim", state: "done", subject: "d-pub", meta: { privacy: "exposed" } }, deposits: [{ id: "d-pub", stage: "claimed", denom_text: "100", symbol: "dUSDC", account_kind: "public" }] })
    ]
    for (const ps of pubSteps) {
        const combined = `${ps.title} ${ps.text} ${ps.button}`
        assert.doesNotMatch(combined, /\bprivat/i, `public account must not be called private (${ps.step}): ${combined}`)
        seenTexts.push({ step: `public:${ps.step}`, title: ps.title, text: ps.text, button: ps.button })
    }

    // Denomination others count clamps at 0
    assert.equal(L.denomOthersCount({ deposits: 5, lez_claims: 2 }), 3)
    assert.equal(L.denomOthersCount({ deposits: 1, lez_claims: 4 }), 0)
    assert.equal(L.denomOthersCount(null), 0)
    assert.equal(L.denomOthersText({ deposits: 5, lez_claims: 2 }), "3 others moved this amount")
    assert.equal(L.denomOthersText({ deposits: 2, lez_claims: 1 }), "1 other moved this amount")
    assert.equal(L.denomOthersText({ deposits: 0, lez_claims: 3 }), "0 others moved this amount")

    // Every generated text is free of forbidden jargon and exclamation marks
    for (const item of seenTexts) {
        for (const field of ["title", "text", "button"]) {
            assert.doesNotMatch(item[field], JARGON, `forbidden jargon or ! in ${item.step}.${field}: ${item[field]}`)
        }
    }
})

t("Move screen QML wiring, shared QrCode, timers, and QML JS compatibility (R54 Part B)", () => {
    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")

    // Default section remains "home"
    assert.match(qml, /property string section:\s*"move"/)

    // Sidebar: bridge.nav.move first, then Details heading, then bridge.nav.home
    const iMove = qml.indexOf('objectName: "bridge.nav.move"')
    const iDetails = qml.indexOf('text: "Details"')
    const iHome = qml.indexOf('objectName: "bridge.nav.home"')
    assert.ok(iMove > 0 && iDetails > iMove && iHome > iDetails, "Move nav comes first, followed by Details heading and Overview")

    // Required Move objectNames and layout constraints
    for (const name of [
        "bridge.move.card",
        "bridge.move.steps",
        "bridge.move.title",
        "bridge.move.text",
        "bridge.move.main",
        "bridge.move.qr",
        "bridge.move.error",
        "bridge.move.errorRetry"
    ]) {
        assert.ok(qml.includes(`"${name}"`), `missing objectName ${name}`)
    }
    assert.match(qml, /objectName:\s*"bridge\.move\.amount\." \+ index/)
    assert.match(qml, /objectName:\s*"bridge\.move\.card"[\s\S]{0,200}Layout\.maximumWidth:\s*560/)
    assert.match(qml, /objectName:\s*"bridge\.move\.card"[\s\S]{0,240}Layout\.alignment:\s*Qt\.AlignLeft/)
    assert.match(qml, /objectName:\s*"bridge\.move\.main"[\s\S]{0,120}visible:\s*moveButtons\.hasMain/)

    // Shared QrCode component used by both Deposit and Move (no copied Canvas)
    assert.match(qml, /component QrCode:\s*Rectangle/)
    assert.match(qml, /QrCode\s*\{[\s\S]{0,120}objectName:\s*"bridge\.deposit\.qr"/)
    assert.match(qml, /QrCode\s*\{[\s\S]{0,120}objectName:\s*"bridge\.move\.qr"/)
    const qrPaintMatches = qml.match(/row\.charAt\(x\) === "1"/g) || []
    assert.equal(qrPaintMatches.length, 1, "QR Canvas drawing code must appear exactly once")

    // Existing module calls are reused (no second copy of any module call)
    assert.equal((qml.match(/call\(again \? "registry_refresh" : "registry"/g) || []).length, 1, "one registry read, fresh when asked")
    for (const method of ["wallet_connect", "claim_plan", "deposits", "job", "jobs", "accounts"]) {
        const re = new RegExp(`call\\("${method}"`, "g")
        const count = (qml.match(re) || []).length
        assert.equal(count, 1, `module call "${method}" must appear once, found ${count}`)
    }
    assert.equal((qml.match(/call\("claim"/g) || []).length, 1, 'module call "claim" must appear once')
    assert.equal((qml.match(/make_deposit_request/g) || []).length, 1, 'make_deposit_request must appear once')

    // Deposit/claim/job functions and timers accept "move"
    assert.match(qml, /root\.section === "deposit" \|\| root\.section === "move"/)
    assert.match(qml, /root\.section === "claim" \|\| root\.section === "move"/)
    assert.match(qml, /root\.section === "proving" \|\| root\.section === "move"/)
    assert.match(qml, /if \(root\.section === "move"\) root\.loadDeposits\(\)/)

    // QML JS compatibility: no optional chaining, no BigInt literals, no generator functions
    assert.doesNotMatch(qml, /\?\.[A-Za-z_$]/)
    assert.doesNotMatch(qml, /\bfunction\s*\*/)
    assert.doesNotMatch(qml, /\b\d+n\b/)
})
t("the relay pays: offered only when there is a choice, with what it learns", () => {
    const r = { available: true, wallet_can: true, closed: null, text: "The relay pays.", leaks: "It sees your network address.", why_not: null }
    assert.deepEqual(L.relayFee({ ok: true, relay_pays: r }), { can: true, line: "The relay pays.", leaks: "It sees your network address.", why: "" })
    assert.deepEqual(L.relayFee({ ok: true, relay_pays: { ...r, available: false, closed: "its funds are low", why_not: "The relay takes no claims: its funds are low." } }).why, "The relay takes no claims: its funds are low.")
    assert.equal(L.relayFee({ ok: true, relay_pays: { ...r, available: false, wallet_can: false } }), null, "today's wallets: nothing to choose")
    for (const p of [null, { ok: true }, { ok: true, relay_pays: null }, { ok: false, relay_pays: r }]) assert.equal(L.relayFee(p), null)
})

t("Part C: Exits 0.8 s tick-ignored notice and Redeem retry fields after restart (R55)", () => {
    const tokens = [
        { symbol: "ETH", decimals: 18 },
        { symbol: "dUSDC", decimals: 6 }
    ]
    const exits = [
        { id: "rdm-1-0", plan: "rdm-1", job: "wr-100", symbol: "dUSDC", denom_text: "100", eth_to: "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F", stage: "not_sent" },
        { id: "rdm-2-0", plan: "rdm-2", job: null, symbol: "ETH", denom_text: "0.01", eth_to: "0x68B54942A37aE5ceBA34D47eFB8d33a293d3975d", stage: "burned" }
    ]
    // Names Wallet cancelled/failed redeem job matched by job id & plan id after restart.
    const namesJob = { id: "wr-100", kind: "redeem", subject: "rdm-1", state: "cancelled", meta: { plan: "rdm-1", piece: 0, symbol: "dUSDC", amount_text: "100" } }
    assert.deepEqual(L.redeemRetryFields(namesJob, exits, tokens), {
        symbol: "dUSDC",
        tokenIndex: 1,
        amount: "100",
        ethTo: "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F"
    })
    // CLI redeem job (job: null on exits row) matched by plan id, keeps total amount_text from meta.
    const cliJob = { id: "redeem-2", kind: "redeem", subject: "rdm-2", state: "failed", meta: { plan: "rdm-2", symbol: "ETH", amount_text: "0.02" } }
    assert.deepEqual(L.redeemRetryFields(cliJob, exits, tokens), {
        symbol: "ETH",
        tokenIndex: 0,
        amount: "0.02",
        ethTo: "0x68B54942A37aE5ceBA34D47eFB8d33a293d3975d"
    })
    // Non-redeem job or null returns null.
    assert.equal(L.redeemRetryFields({ id: "wr-9", kind: "claim", subject: "dep-1" }, exits, tokens), null)
    assert.equal(L.redeemRetryFields(null, exits, tokens), null)

    // QML wiring for Part C.1 (a second tap when the page just moved is not a yes, and it is said) and Part C.2 (retryJob fills token/amount/ethTo).
    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /if \(settled \|\| meant\) \{ refused = ""/)
    assert.match(qml, /if \(!root\.tooSoon\(\[exitCard\.xid, means, modelData\.eth_to, modelData\.receive_text, modelData\.relay_fee_text\]\.join\("\|"\)\)\) root\.payoutAct\(exitCard\.xid\)/)
    assert.match(qml, /moveCanRunMain && !root\.tooSoon\("main\|" \+ moveButtons\.shape \+ moveButtons\.facts\)\) root\.moveRunAction/)
    assert.match(qml, /Logic\.redeemRetryFields\(job, exitsList, tokens\)/)
})

t("Part D: moveStep way back steps, monotonicity, special cases, and plain language (R55)", () => {
    const JARGON = /\b(anchors?|anchored|nullifiers?|commitments?|light[\s-]?client|deployments?|call\s?data|epochs?|floats?)\b|!/i
    const openReg = {
        deposits_open: { ok: true, code: null, text: null, retry: false },
        tokens: [{ symbol: "ETH", denoms: [{ index: 0, text: "0.01" }, { index: 1, text: "0.1" }] }]
    }
    const addr = "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F"
    const heldTokens = [{ symbol: "ETH", balance_text: "0.02", denoms: [{ index: 0, text: "0.01" }] }]
    const plan1 = {
        id: "rdm-1",
        symbol: "ETH",
        amount_text: "0.01",
        receive_text: "0.00995",
        eth_to: addr,
        exits_possible: true,
        blocked: null,
        pieces: [{ denom_text: "0.01", receive_text: "0.00995", relay_fee_text: "0.00005" }],
        privacy: { level: "reduced", requires_confirmation: true, weakened_by: [{ key: "known_recipient", title: "known recipient" }] }
    }
    const plan3 = {
        ...plan1,
        id: "rdm-3",
        amount_text: "0.03",
        receive_text: "0.02985",
        pieces: [
            { denom_text: "0.01", receive_text: "0.00995", relay_fee_text: "0.00005" },
            { denom_text: "0.01", receive_text: "0.00995", relay_fee_text: "0.00005" },
            { denom_text: "0.01", receive_text: "0.00995", relay_fee_text: "0.00005" }
        ]
    }
    // 2026-11-14 11:00 UTC and 14:05 UTC
    const now1100 = 1794654000
    const at1405 = 1794665100
    const seen = []
    function check(r, step, action, done, blockedBy = "") {
        assert.deepEqual(r.steps, L.MOVE_BACK_STEPS, `${step} must use MOVE_BACK_STEPS`)
        assert.equal(r.step, step)
        assert.equal(r.action, action)
        assert.equal(r.blockedBy, blockedBy)
        assert.equal(r.progress.done, done)
        assert.equal(r.progress.total, 5)
        if (action === "" && blockedBy === "") assert.equal(r.button, "")
        else assert.ok(r.button.length > 0)
        seen.push({ step, title: r.title, text: r.text, button: r.button })
        return r
    }

    // 1. backAmount: Continue works only when amount held and valid address; without the address it says so
    check(L.moveStep({ registry: openReg, back: { open: true, tokens: heldTokens, denom: 0, to: "", toProblem: "" } }), "backAmount", "", 0, "Type the Ethereum address first.")
    check(L.moveStep({ registry: openReg, back: { open: true, tokens: heldTokens, denom: 0, to: "0x123", toProblem: "Too short" } }), "backAmount", "", 0, "Type the Ethereum address first.")
    check(L.moveStep({ registry: openReg, back: { open: true, tokens: [], denom: 0, to: addr, toProblem: "" } }), "backAmount", "", 0)
    const baOk = check(L.moveStep({ registry: openReg, back: { open: true, tokens: heldTokens, denom: 0, to: addr, toProblem: "" } }), "backAmount", "backPlan", 0)
    assert.equal(baOk.title, "Send back to Ethereum")
    assert.equal(baOk.button, "Continue")

    // 2. backReview: requires confirmation box ticked; says receive, fee, full address, timing sentence
    const brUnconfirmed = check(L.moveStep({ registry: openReg, back: { open: true, tokens: heldTokens, denom: 0, to: addr, plan: plan1, confirm: false } }), "backReview", "", 0, "Tick the box first.")
    assert.equal(brUnconfirmed.title, "Send back 0.01 ETH")
    assert.equal(brUnconfirmed.button, "Send back 0.01 ETH")
    // Amount, fee and address stand once, in the rows below the text (bridge.move.backReceive, backFee, backToFull).
    assert.doesNotMatch(brUnconfirmed.text, /0x|ETH/)
    assert.ok(brUnconfirmed.text.startsWith("There is no arrival time yet: it goes with the bridge's next update, and updates have no fixed times yet. After that come a planned safety check and a random wait of up to 24 hours. An objection"), brUnconfirmed.text)
    assert.match(brUnconfirmed.text, /You come back once, to press "Pay me out"/)
    const brAlone = L.moveStep({ registry: { ...openReg, payout_service: { here: false } }, back: { open: true, tokens: heldTokens, denom: 0, to: addr, plan: plan1, confirm: false } }).text
    assert.match(brAlone, /You come back once: without that nothing arrives\.$/); assert.doesNotMatch(brAlone, /Pay me out/)
    const brOk = check(L.moveStep({ registry: openReg, back: { open: true, tokens: heldTokens, denom: 0, to: addr, plan: plan1, confirm: true } }), "backReview", "backBurn", 0)
    assert.equal(brOk.button, "Send back 0.01 ETH")
    // Multiple pieces left: "Next piece" wording
    const brMulti = check(L.moveStep({ registry: openReg, back: { open: true, tokens: heldTokens, denom: 0, to: addr, plan: plan3, confirm: true } }), "backReview", "backBurn", 0)
    assert.match(brMulti.button, /next piece/i)

    // 3. Vault can't release: plan's own sentence, no burn button
    const blockedPlan = { ...plan1, exits_possible: false, blocked: "This vault cannot pay out on Ethereum yet." }
    const brBlocked = check(L.moveStep({ registry: openReg, back: { open: true, plan: blockedPlan, confirm: true } }), "backReview", "", 0)
    assert.equal(brBlocked.text, "This vault cannot pay out on Ethereum yet.")

    // 4. Burned -> pending update -> backWait -> backPay -> backPaying -> paid (progress.done never goes down)
    const exitBase = { id: "rdm-1-0", plan: "rdm-1", stage: "burned", symbol: "ETH", denom_text: "0.01", receive_text: "0.00995" }
    const sBurned = check(L.moveStep({ registry: openReg, exits: [exitBase], payouts: {}, now: now1100 }), "back", "", 2)
    assert.equal(sBurned.title, "0.00995 ETH is on its way to Ethereum")

    const exitPending = { ...exitBase, update_status: { stage: "pending", finalize_at: at1405 } }
    const sPending = check(L.moveStep({ registry: openReg, exits: [exitPending], payouts: { "rdm-1-0": { stage: "burned" } }, now: now1100 }), "back", "", 2)
    assert.match(sPending.title, /^Ethereum checks it until 2:05 PM/)

    const payWait = { stage: "recorded", settle_offer: { available: true }, release_delay: { waiting: true, ready_at: at1405 } }
    const sWait = check(L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": payWait }, now: now1100 }), "backWait", "", 3)
    assert.match(sWait.title, /^Wait until 2:05 PM/)

    // Early box ticked -> moves to backPay (done 4); one button, which says what the service sees
    const sPayEarly = check(L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": payWait }, back: { early: true }, now: now1100 }), "backPay", "backPay", 4)
    assert.equal(sPayEarly.title, "Your next step: get your 0.00995 ETH")
    assert.equal(sPayEarly.button, "Pay me out")
    assert.match(sPayEarly.text, /sees the address, the amount and your network address, never your secret/)
    const sPayReady = check(L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": { ...payWait, release_delay: { waiting: false } } }, now: now1100 }), "backPay", "backPay", 4)
    assert.equal(sPayReady.button, "Pay me out")

    const payHanded = { ...payWait, settle_id: "s-1", settle: { stage: "proving", text: "Preparing your payout on Ethereum." } }
    const sPaying = check(L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": payHanded }, now: now1100 }), "backPaying", "", 4)
    assert.equal(sPaying.title, "On its way to Ethereum: the payout usually takes about 10 minutes")

    // Asked for: a clock time as an estimate, then "later than usual" with what to do; without the time it was asked, no clock.
    const asked = (ago) => L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": { ...payHanded, settle_asked: now1100 - ago } }, now: now1100 })
    assert.match(asked(60).title, /^On its way to Ethereum: can arrive about today 11:10\u00a0AM$/)
    assert.match(asked(60).text, /That is an estimate: a payout usually takes about 10 minutes\./)
    assert.match(asked(3600).title, /later than usual$/)
    assert.match(asked(3600).text, /It was expected about today 10:10\u00a0AM\. The app keeps asking, and if the service gives up you can try again here\./)
    assert.doesNotMatch(asked(3600).text, /estimate/)
    // The service's answer isn't known now: what is known, and no clock.
    const unknown = L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": { ...payHanded, settle_asked: now1100 - 60, settle_note: "The payout service can't be reached. Asked again in 1 minute." } }, now: now1100 })
    assert.match(unknown.title, /the payout usually takes about 10 minutes$/)
    assert.match(unknown.text, /^The payout service can't be reached\./)
    assert.doesNotMatch(unknown.text, /estimate|expected/)
    // Before the send-back: a service is named as sure only when one is open.
    assert.match(L.payoutSeesText({ payout: { service: true } }), /^When you ask for the payout later, a payout service sends the money\. It then sees the Ethereum address, the amount and your network address, never/)
    assert.match(L.payoutSeesText({ payout: { service: false } }), /^If a payout service pays you out later, it sees the Ethereum address/)
    assert.equal(L.payoutSeesText({}) + L.payoutSeesText(null), "")
    const sPaid = check(L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": { stage: "released" } }, justPaid: "rdm-1-0", now: now1100 }), "paid", "again", 5)
    assert.equal(sPaid.button, "Move more")
    assert.deepEqual([sBurned, sPending, sWait, sPayReady, sPaying, sPaid].map(x => x.progress.done), [2, 2, 3, 4, 4, 5])

    // 5. Partial plan (including after restart from exits() alone) + piece needing person comes first
    const partialExits = [
        { id: "rdm-3-0", plan: "rdm-3", stage: "burned", symbol: "ETH", denom_text: "0.01", receive_text: "0.00995" },
        { id: "rdm-3-1", plan: "rdm-3", stage: "planned", symbol: "ETH", denom_text: "0.01", receive_text: "0.00995" },
        { id: "rdm-3-2", plan: "rdm-3", stage: "planned", symbol: "ETH", denom_text: "0.01", receive_text: "0.00995" }
    ]
    const sPartial = check(L.moveStep({ registry: openReg, exits: partialExits, payouts: { "rdm-3-0": { stage: "burned" } }, back: { privacy: plan3.privacy, confirm: true }, now: now1100 }), "backReview", "backBurn", 1)
    assert.equal(sPartial.title, "Sent back 0.01 of 0.03 ETH")
    assert.match(sPartial.text, /each piece needs its own approval/i)
    assert.equal(sPartial.button, "Send the next piece")
    assert.equal(sPartial.planId, "rdm-3")
    // When piece 0 already needs the person (payout ready), it comes first
    const sPartialPayFirst = check(L.moveStep({ registry: openReg, exits: partialExits, payouts: { "rdm-3-0": { stage: "recorded", settle_offer: { available: true } } }, now: now1100 }), "backPay", "backPay", 4)
    assert.equal(sPartialPayFirst.exitId, "rdm-3-0")

    // 6. Rejected / expired / cancelled in the wallet
    for (const msg of ["You rejected it in the Names app.", "Nobody answered it in the Names app within 10 minutes.", "Cancelled."]) {
        const sRej = check(L.moveStep({ registry: openReg, job: { id: "wr-r", kind: "redeem", state: "cancelled", error: { code: "wallet_rejected", message: msg } } }), "backJob", "backRetry", 0)
        assert.match(sRej.title + " " + sRej.text, /Not sent back/)
        assert.equal(sRej.button, "Try again")
    }

    // 7. Failed before it was sent (reverted, proof failed, no memory, no LEZ for the fee)
    for (const errObj of [
        { code: "reverted", message: "Transaction reverted" },
        { code: "wallet_failed", message: "proof failed to build" },
        { code: "wallet_failed", message: "out of memory while proving" },
        { code: "wallet_failed", message: "not enough LEZ for fee" }
    ]) {
        const sFail = check(L.moveStep({ registry: openReg, job: { id: "wr-f", kind: "redeem", state: "failed", error: errObj } }), "backJob", "backRetry", 0)
        assert.match(sFail.text, /still on Logos/i)
        assert.equal(sFail.button, "Try again")
    }

    // 8. unanswered: never "failed", never a second burn button; offers "I looked, go on" (backSeen)
    const sUnans = check(L.moveStep({ registry: openReg, exits: [{ id: "rdm-u-0", plan: "rdm-u", stage: "unanswered", symbol: "ETH", denom_text: "0.01" }] }), "back", "backSeen", 0)
    assert.equal(sUnans.text, "Your wallet didn't say whether it was sent. Look in your Names app before you send it again.")
    assert.equal(sUnans.button, "I looked, go on")
    assert.doesNotMatch(sUnans.title + " " + sUnans.text, /\bfailed\b/i)
    const sUnansErr = check(L.moveStep({ registry: openReg, back: { open: true, plan: plan1, confirm: true, error: "Your Names Wallet didn't answer in time" } }), "back", "backSeen", 0)
    assert.equal(sUnansErr.text, "Your wallet didn't say whether it was sent. Look in your Names app before you send it again.")
    assert.equal(sUnansErr.button, "I looked, go on")

    // 9. Payout failed
    const sNote = L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": { stage: "releasable", settle_id: "s-1", settle: { stage: "wrapping" }, settle_note: "The payout service can't say how far this is: Busy. Asking again in 5 s." } } })
    assert.equal(sNote.step, "backPaying")
    const sSaid = L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": { stage: "recorded", settle_id: "s-1", settle: { stage: "released" } } } })
    assert.deepEqual([sSaid.step, sSaid.button], ["backPaying", ""], "not paid until Ethereum shows it")
    assert.match(sSaid.title, /looking for the payment on Ethereum/)
    assert.match(sNote.text, /^The payout service can't say how far this is: Busy\. Asking again in 5 s\. Until Ethereum pays/)
    const payFailed = { stage: "recorded", settle_id: "s-2", settle: { stage: "failed", error: "Ethereum gas spiked" }, settle_offer: { available: true } }
    const sPayFail = check(L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": payFailed } }), "backPay", "backPay", 4)
    assert.equal(sPayFail.title, "The payout stopped")
    assert.match(sPayFail.text, /Ethereum gas spiked/)
    assert.match(sPayFail.text, /Your 0\.00995 ETH is safe\. Only you can ask for it\./)
    assert.equal(sPayFail.button, "Try again")
    // Asked again and refused: the new reason stands in the note, so the old one goes
    const sAgain = L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": payFailed }, back: { askErrors: { "rdm-1-0": "The payout service is checking another proof" } } })
    assert.deepEqual([sAgain.title, sAgain.text, sAgain.button], ["The payout stopped", "Your 0.00995 ETH is safe. Only you can ask for it.", "Try again"])

    // 10. No payout service: never a button that cannot work
    const payNoSvc = { stage: "recorded", settle_offer: { available: false, reason: "Service offline." } }
    const sNoSvc = check(L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": payNoSvc } }), "back", "", 4)
    assert.equal(sNoSvc.title, "Nobody pays out right now")
    assert.match(sNoSvc.text, /safe/)
    const sAlone = check(L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": { stage: "recorded", settle_offer: { available: false, helper: true, finish_alone: "Finish so." } } } }), "backPay", "backPay", 4)
    assert.deepEqual([sAlone.title, sAlone.button, sAlone.alone], ["Nobody pays out right now", "Make the proof", "Finish so."])
    // No helper that fits this bridge: said, only looking again is offered, and it comes before the wait and before any service
    const sNoHelper = check(L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": { ...payWait, settle_offer: { available: true, helper: false, helper_reason: "No helper here." } } }, now: now1100 }), "back", "helper", 3)
    assert.equal(sNoHelper.button, "Check again")
    assert.match(sNoHelper.title, /can't make your proof/)
    assert.match(sNoHelper.text, /No helper here\./)
    // The proof being made here is not "the service has it"; a proof that stopped says why
    assert.equal(check(L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": { stage: "proving", settle_offer: { available: true } } } }), "backPaying", "", 4).title, "Making your proof")
    const sStop = check(L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": { stage: "recorded", prove_error: { message: "memory is short; try again later" }, settle_offer: { available: true, helper: true } } } }), "backPay", "backPay", 4)
    assert.deepEqual([sStop.title, sStop.button], ["The proof stopped", "Try again"])
    assert.match(sStop.text, /^Memory is short; try again later\. Your /)

    // 11. Precedence: claimable deposit beats waiting withdrawal; opening back by hand beats claimable deposit,
    //     but running job and needs still beat back.open
    const claimableDep = { id: "dep-c", stage: "claimable", denom_text: "0.01", symbol: "ETH" }
    assert.equal(L.moveStep({ registry: openReg, deposits: [claimableDep], exits: [exitBase], payouts: { "rdm-1-0": payWait }, now: now1100 }).step, "claim")
    assert.equal(L.moveStep({ registry: openReg, deposits: [claimableDep], back: { open: true, tokens: heldTokens, denom: 0, to: addr } }).step, "backAmount")
    assert.equal(L.moveStep({ registry: openReg, deposits: [claimableDep], needs: { needs: "secret", request: { state: "pending" } }, back: { open: true, tokens: heldTokens, denom: 0, to: addr } }).step, "approve")
    assert.equal(L.moveStep({ registry: openReg, deposits: [claimableDep], job: { id: "j-run", kind: "claim", state: "running", phase: "prove" }, back: { open: true, tokens: heldTokens, denom: 0, to: addr } }).step, "proving")

    // 12. moveBackTokens filters to held movable amounts (CLI totals and Names movedByApp)
    const cliBackToks = L.moveBackTokens(openReg, { totals: [{ symbol: "ETH", balance_text: "0.02" }] }, [], [], false)
    assert.equal(cliBackToks.length, 1)
    assert.equal(cliBackToks[0].balance_text, "0.02")
    assert.deepEqual(cliBackToks[0].denoms.map(d => d.text), ["0.01"])
    const namesBackToks = L.moveBackTokens(openReg, { totals: [] }, [{ stage: "claimed", symbol: "ETH", denom_text: "0.01" }, { stage: "claimed", symbol: "ETH", denom_text: "0.01" }], [], true)
    assert.equal(namesBackToks.length, 1)
    assert.equal(namesBackToks[0].balance_text, "0.02")
    assert.equal(L.moveBackTokens(openReg, { totals: [] }, [{ stage: "claimed", symbol: "ETH", denom_text: "0.01" }], [exitBase], true).length, 0)

    // 13. Plain words check across every new text (R54 word list + no "private" as a promise)
    for (const item of seen) {
        for (const field of ["title", "text", "button"]) {
            assert.doesNotMatch(item[field], JARGON, `forbidden jargon or ! in ${item.step}.${field}: ${item[field]}`)
            assert.doesNotMatch(item[field], /\bprivate\b/i, `no "private" as a promise in ${item.step}.${field}: ${item[field]}`)
        }
    }
})

t("Part E: guessLines(guess) and Move way-back + odds QML wiring (R55)", () => {
    const assumes = "Assumes that deposits keep coming as in the last 2 days, each from a different person, and that the outsider sees only amounts and times."
    // 1. Positive others: two exact lines + assumes
    const g4 = L.guessLines({ others: 4, window_h: 48, now_pct: 96, wait_pct: 25, assumes })
    assert.equal(g4.known, true)
    assert.equal(g4.zero, false)
    assert.equal(g4.wait, "Wait: an outsider guesses which deposit is yours about 25% of the time.")
    assert.equal(g4.now, "Now: about 96% of the time.")
    assert.equal(g4.assumes, assumes)

    // 2. Zero others
    const g0 = L.guessLines({ others: 0, window_h: 48, now_pct: 100, wait_pct: 100, assumes })
    assert.equal(g0.known, true)
    assert.equal(g0.zero, true)
    assert.equal(g0.wait, "Nobody else moved this amount in the last 2 days: your claim points at your deposit either way.")
    assert.equal(g0.now, "")
    assert.equal(g0.assumes, assumes)

    // 3. Null / unknown: no number at all
    for (const bad of [null, undefined, {}, { others: null }]) {
        const gu = L.guessLines(bad)
        assert.equal(gu.known, false)
        assert.equal(gu.wait, "Can't tell how many others there are right now")
        assert.equal(gu.now, "")
        assert.equal(gu.assumes, "")
        assert.doesNotMatch(gu.wait + gu.now + gu.assumes, /\d/)
    }

    // 4. QML wiring checks for Part E
    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    for (const name of [
        "bridge.move.backTo",
        "bridge.move.backReceive",
        "bridge.move.backFee",
        "bridge.move.finishAlone",
        "bridge.move.backEarly",
        "bridge.move.odds",
        "bridge.claim.odds"
    ]) {
        assert.ok(qml.includes(`"${name}"`), `missing objectName ${name}`)
    }
    assert.ok(qml.includes("Fixed once you send it, and public on Ethereum. Best is a fresh address not linked to you."))
    assert.ok(qml.includes("Less private: the timing can link this payout to what I sent back"))
    assert.ok(qml.includes("it shows the same four words. If they differ, don't send."))
    assert.match(qml, /Logic\.guessLines\(/)
    // No second copy of plan_redeem / redeem / send_back_*
    for (const method of ["plan_redeem", "redeem"]) {
        const re = new RegExp(`call\\("${method}"`, "g")
        const count = (qml.match(re) || []).length
        assert.equal(count, 1, `module call "${method}" must appear once, found ${count}`)
    }
    for (const method of ["send_back_settle", "send_back_prove", "send_back_release_code"]) {
        const re = new RegExp(`"${method}"`, "g")
        const count = (qml.match(re) || []).length
        assert.equal(count, 1, `module method "${method}" must appear once, found ${count}`)
    }
    // planRedeem / startRedeem accept move
    assert.match(qml, /root\.section === "redeem" \|\| root\.section === "move"/)
    // Send back on done and Claim now on waiting stay in Move (no go("redeem") or openClaim from Move)
    assert.doesNotMatch(qml, /else if \(mode === "sendBack"\) \{ root\.go\("redeem"\) \}/)
    assert.doesNotMatch(qml, /else if \(mode === "early"\)[\s\S]{0,200}root\.openClaim\(/)
    // QML JS compatibility preserved
    assert.doesNotMatch(qml, /\?\.[A-Za-z_$]/)
    assert.doesNotMatch(qml, /\bfunction\s*\*/)
    assert.doesNotMatch(qml, /\b\d+n\b/)
})

t("R56 Part A: partial plan consent, backBurn target choice, and rdmConfirm reset", () => {
    const openReg = { deposits_open: { ok: true, code: null, text: null, retry: false } }
    const addr = "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F"
    const partialExits = [
        { id: "rdm-3-0", plan: "rdm-3", stage: "burned", symbol: "ETH", denom_text: "0.01", receive_text: "0.00995", eth_to: addr },
        { id: "rdm-3-1", plan: "rdm-3", stage: "planned", symbol: "ETH", denom_text: "0.01", receive_text: "0.00995", eth_to: addr },
        { id: "rdm-3-2", plan: "rdm-3", stage: "planned", symbol: "ETH", denom_text: "0.01", receive_text: "0.00995", eth_to: addr }
    ]
    const privNeedsConfirm = { level: "reduced", requires_confirmation: true, weakened_by: [{ key: "known_recipient", title: "known recipient" }] }
    const privNoConfirm = { level: "private", requires_confirmation: false, weakened_by: [] }

    // 1. Partial step after restart (rdmPlan === null): no backBurn while back.privacy is unknown
    const pUnknown = L.moveStep({ registry: openReg, exits: partialExits, payouts: { "rdm-3-0": { stage: "burned" } } })
    assert.equal(pUnknown.step, "backReview")
    assert.equal(pUnknown.planId, "rdm-3")
    assert.equal(pUnknown.action, "")

    const pNullPriv = L.moveStep({ registry: openReg, exits: partialExits, payouts: { "rdm-3-0": { stage: "burned" } }, back: { privacy: null, confirm: true } })
    assert.equal(pNullPriv.step, "backReview")
    assert.equal(pNullPriv.action, "")

    // Requires confirmation and not ticked -> no backBurn
    const pUnconfirmed = L.moveStep({ registry: openReg, exits: partialExits, payouts: { "rdm-3-0": { stage: "burned" } }, back: { privacy: privNeedsConfirm, confirm: false } })
    assert.equal(pUnconfirmed.step, "backReview")
    assert.equal(pUnconfirmed.action, "")

    // Requires confirmation and ticked -> backBurn enabled
    const pConfirmed = L.moveStep({ registry: openReg, exits: partialExits, payouts: { "rdm-3-0": { stage: "burned" } }, back: { privacy: privNeedsConfirm, confirm: true } })
    assert.equal(pConfirmed.step, "backReview")
    assert.equal(pConfirmed.action, "backBurn")
    assert.equal(pConfirmed.button, "Send the next piece")
    assert.equal(pConfirmed.planId, "rdm-3")

    // Report says no confirmation needed -> backBurn enabled without tick
    const pFree = L.moveStep({ registry: openReg, exits: partialExits, payouts: { "rdm-3-0": { stage: "burned" } }, back: { privacy: privNoConfirm, confirm: false } })
    assert.equal(pFree.step, "backReview")
    assert.equal(pFree.action, "backBurn")

    // Leftover rdmPlan from Redeem page (different id) does not grant confirmation or block partial plan
    const leftoverPlan = { id: "rdm-other", privacy: privNoConfirm, blocked: "Other plan blocked", exits_possible: false }
    const pLeftover = L.moveStep({ registry: openReg, exits: partialExits, payouts: { "rdm-3-0": { stage: "burned" } }, back: { plan: leftoverPlan, privacy: privNeedsConfirm, confirm: false } })
    assert.equal(pLeftover.step, "backReview")
    assert.equal(pLeftover.planId, "rdm-3")
    assert.equal(pLeftover.action, "")
    assert.notEqual(pLeftover.text, "Other plan blocked")

    // Full recipient address lookup from pieces
    assert.equal(L.planRecipient(partialExits, "rdm-3"), addr)
    assert.equal(L.planRecipient(partialExits, "rdm-missing"), "")
    assert.equal(L.planRecipient(null, "rdm-3"), "")

    // 2. backBurnTarget: use rdmPlan only when rdmPlan.id === st.planId
    assert.deepEqual(L.backBurnTarget("rdm-3", { id: "rdm-3" }), { useRdmPlan: true, planId: "rdm-3" })
    assert.deepEqual(L.backBurnTarget("rdm-3", { id: "rdm-other" }), { useRdmPlan: false, planId: "rdm-3" })
    assert.deepEqual(L.backBurnTarget("rdm-3", null), { useRdmPlan: false, planId: "rdm-3" })
    assert.deepEqual(L.backBurnTarget("", { id: "rdm-other" }), { useRdmPlan: false, planId: "" })

    // 3. shouldResetRedeemConfirm resets whenever plan on screen changes (preserving only temporary walletNeeds)
    assert.equal(L.shouldResetRedeemConfirm("rdm-1", "rdm-2", false), true)
    assert.equal(L.shouldResetRedeemConfirm("rdm-1", "rdm-2", true), true)
    assert.equal(L.shouldResetRedeemConfirm("rdm-1", "", false), true)
    assert.equal(L.shouldResetRedeemConfirm("rdm-1", "", true), false)
    assert.equal(L.shouldResetRedeemConfirm("rdm-1", "rdm-1", false), false)
    assert.equal(L.shouldResetRedeemConfirm("", "rdm-1", false), true)

    // 4. QML wiring checks for Part A
    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.doesNotMatch(qml, /rdmStartConfirm\s*=\s*overridePlanId\s*\?\s*true/)
    assert.match(qml, /rdmStartConfirm\s*=\s*rdmConfirm/)
    assert.match(qml, /privacyFor\("redeem",\s*\{\},\s*[^,]+,\s*"rdmPrivacy"\)/)
    assert.match(qml, /privacy:\s*root\.rdmPrivacy/)
    assert.match(qml, /Logic\.planRecipient\(/)
    assert.match(qml, /Logic\.backBurnTarget\(st\.planId,\s*root\.rdmPlan\)/)
    assert.match(qml, /Logic\.shouldResetRedeemConfirm\(/)
    assert.match(qml, /objectName:\s*"bridge\.move\.backPrivacy"/)
    assert.match(qml, /objectName:\s*"bridge\.move\.backConfirm"[\s\S]{0,400}Logic\.acceptText\([^,]+,\s*"this send-back", root\.moveBackNoHelper\)/)
    assert.equal((qml.match(/call\("privacy_report"/g) || []).length, 1, 'module call "privacy_report" must appear once')
})

t("R56 Part B: unanswered backSeen, partial backKeep, precedence, and backPay Keep waiting", () => {
    const openReg = { deposits_open: { ok: true, code: null, text: null, retry: false } }
    const privAccounts = [{ account: "Private/1", kind: "private" }]
    const now1100 = 1794654000
    const at1405 = 1794665100
    const unansExit = { id: "rdm-u-0", plan: "rdm-u", stage: "unanswered", symbol: "ETH", denom_text: "0.01" }
    const burnedExit = { id: "rdm-1-0", plan: "rdm-1", stage: "burned", symbol: "ETH", denom_text: "0.01", receive_text: "0.00995" }
    const claimableDep = { id: "dep-c", stage: "claimable", denom_text: "0.01", symbol: "ETH" }
    const waitingDep = { id: "dep-w", stage: "waiting", claim_after: at1405, denom_text: "0.01", symbol: "ETH" }
    const payReady = { stage: "recorded", settle_offer: { available: true } }
    const payWait = { stage: "recorded", settle_offer: { available: true }, release_delay: { waiting: true, ready_at: at1405 } }
    const privNeedsConfirm = { level: "reduced", requires_confirmation: true, weakened_by: [{ key: "known_recipient", title: "known recipient" }] }

    // 1. Unanswered exit has "I looked, go on" (action: "backSeen") and hiding it via back.seen lets others show
    const sUnans = L.moveStep({ registry: openReg, connected: true, accounts: privAccounts, exits: [unansExit], deposits: [waitingDep], now: now1100 })
    assert.equal(sUnans.step, "back")
    assert.equal(sUnans.title, "Check your Names app")
    assert.equal(sUnans.button, "I looked, go on")
    assert.equal(sUnans.action, "backSeen")
    assert.equal(sUnans.exitId, "rdm-u-0")

    // Once marked seen in back.seen, waiting deposit or waiting withdrawal or amount shows
    const sAfterSeenDep = L.moveStep({ registry: openReg, connected: true, accounts: privAccounts, exits: [unansExit], deposits: [waitingDep], back: { seen: { "rdm-u-0": true } }, now: now1100 })
    assert.equal(sAfterSeenDep.step, "waiting")
    assert.equal(sAfterSeenDep.depositId, "dep-w")

    const sAfterSeenBack = L.moveStep({ registry: openReg, connected: true, accounts: privAccounts, exits: [unansExit, burnedExit], payouts: { "rdm-1-0": payWait }, back: { seen: { "rdm-u-0": true } }, now: now1100 })
    assert.equal(sAfterSeenBack.step, "backWait")
    assert.equal(sAfterSeenBack.exitId, "rdm-1-0")

    const sAfterSeenAmt = L.moveStep({ registry: openReg, connected: true, accounts: privAccounts, exits: [unansExit], back: { seen: { "rdm-u-0": true } }, now: now1100 })
    assert.equal(sAfterSeenAmt.step, "amount")

    // Claimable deposit and payout needing person both go BEFORE unanswered exit
    const sClaimBeforeUnans = L.moveStep({ registry: openReg, exits: [unansExit], deposits: [claimableDep], now: now1100 })
    assert.equal(sClaimBeforeUnans.step, "claim")
    assert.equal(sClaimBeforeUnans.depositId, "dep-c")

    const sPayBeforeUnans = L.moveStep({ registry: openReg, exits: [unansExit, burnedExit], payouts: { "rdm-1-0": payReady }, now: now1100 })
    assert.equal(sPayBeforeUnans.step, "backPay")
    assert.equal(sPayBeforeUnans.exitId, "rdm-1-0")

    // Unanswered error from a try that just got no answer gets the same button ("I looked, go on" / "backSeen")
    const sUnansErr = L.moveStep({ registry: openReg, exits: [unansExit], back: { open: true, plan: { id: "rdm-u" }, error: "Your Names Wallet didn't answer in time" } })
    assert.equal(sUnansErr.step, "back")
    assert.equal(sUnansErr.title, "Check your Names app")
    assert.equal(sUnansErr.button, "I looked, go on")
    assert.equal(sUnansErr.action, "backSeen")

    // 2. Partial plan: claimable deposit goes before it; hiding plan in back.seen lets other withdrawals/deposits show
    const partialExits = [
        { id: "rdm-3-0", plan: "rdm-3", stage: "burned", symbol: "ETH", denom_text: "0.01", receive_text: "0.00995" },
        { id: "rdm-3-1", plan: "rdm-3", stage: "planned", symbol: "ETH", denom_text: "0.01", receive_text: "0.00995" },
        { id: "rdm-3-2", plan: "rdm-3", stage: "planned", symbol: "ETH", denom_text: "0.01", receive_text: "0.00995" }
    ]
    const sClaimBeforePartial = L.moveStep({ registry: openReg, exits: partialExits, deposits: [claimableDep], payouts: { "rdm-3-0": { stage: "burned" } }, back: { privacy: privNeedsConfirm, confirm: true }, now: now1100 })
    assert.equal(sClaimBeforePartial.step, "claim")
    assert.equal(sClaimBeforePartial.depositId, "dep-c")

    const sPartialHidden = L.moveStep({ registry: openReg, exits: partialExits, payouts: { "rdm-3-0": { stage: "burned" } }, back: { privacy: privNeedsConfirm, seen: { "rdm-3": true } }, now: now1100 })
    assert.equal(sPartialHidden.step, "back")
    assert.equal(sPartialHidden.exitId, "rdm-3-0")

    // 3. backPay after "Skip the random wait" returns backWait once early tick is taken back
    const sPayEarly = L.moveStep({ registry: openReg, exits: [burnedExit], payouts: { "rdm-1-0": payWait }, back: { early: { "rdm-1-0": true } }, now: now1100 })
    assert.equal(sPayEarly.step, "backPay")
    const sBackToWait = L.moveStep({ registry: openReg, exits: [burnedExit], payouts: { "rdm-1-0": payWait }, back: { early: { "rdm-1-0": false } }, now: now1100 })
    assert.equal(sBackToWait.step, "backWait")

    // 4. QML wiring checks for Part B
    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /property var moveSeen:\s*\(\{\}\)/)
    assert.match(qml, /seen:\s*root\.moveSeen/)
    assert.match(qml, /if \(act === "backSeen"\)/)
    assert.match(qml, /"backKeep"/)
    assert.match(qml, /Keep the rest on Logos/)
    assert.match(qml, /mode === "backKeepWaiting"[\s\S]{0,120}"Keep waiting"|mode === "backEarlyToggle"[\s\S]{0,120}"Keep waiting"/)
    assert.match(qml, /else if \(mode === "backKeepWaiting"\)[\s\S]{0,320}payoutEarly/)
})

t("a deposit just before Ethereum's signers change says that it may wait, and only then", () => {
    const reg = (s) => ({ attestation: { pace: "ok", signers_change_in_s: s } })
    assert.match(L.mayWaitText(reg(18000)), /^A deposit you make now may wait a day or longer before you can claim it\. Ethereum's signers change in about 5 h, and Logos doesn't know the new ones yet\./)
    for (const r of [null, {}, { attestation: null }, { attestation: {} }, reg(null), reg(0)]) assert.equal(L.mayWaitText(r), "")
})
t("R56 Part C: percentage odds, rejected step text, and disabled main button with blockedBy", () => {
    const openReg = { deposits_open: { ok: true, code: null, text: null, retry: false } }
    const addr = "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F"
    const heldTokens = [{ symbol: "ETH", balance_text: "0.02", denoms: [{ index: 0, text: "0.01" }] }]
    const privNeedsConfirm = { level: "reduced", requires_confirmation: true, weakened_by: [{ key: "known_recipient", title: "known recipient" }] }
    const plan1 = {
        id: "rdm-1",
        symbol: "ETH",
        amount_text: "0.01",
        receive_text: "0.00995",
        eth_to: addr,
        exits_possible: true,
        blocked: null,
        pieces: [{ denom_text: "0.01", receive_text: "0.00995", relay_fee_text: "0.00005" }],
        privacy: privNeedsConfirm
    }

    // 1. Odds as percentages
    const g = L.guessLines({ others: 4, window_h: 48, now_pct: 96, wait_pct: 25, assumes: "Assumes steady deposits." })
    assert.equal(g.wait, "Wait: an outsider guesses which deposit is yours about 25% of the time.")
    assert.equal(g.now, "Now: about 96% of the time.")

    // 2. Rejected step: the title says it once
    const sRej = L.moveStep({ registry: openReg, job: { id: "wr-r", kind: "redeem", state: "cancelled", error: { code: "wallet_rejected", message: "Rejected." } } })
    assert.equal(sRej.title, "Not sent back")
    const sFail = L.moveStep({ registry: openReg, exits: [{ id: "f-1", plan: "f", stage: "burned", net: "9950000000000000", symbol: "ETH", decimals: 18 }], payouts: { "f-1": { stage: "recorded", settle: { stage: "failed", error: "the proof service ran out of time" }, settle_offer: { available: true } } } })
    assert.equal(sFail.title, "The payout stopped")
    assert.match(sFail.text, /^The proof service ran out of time\. Your /)
    assert.equal(sRej.text, "Your tokens are still in your Logos account. Try again when you are ready.")
    assert.equal(sRej.blockedBy, "")

    // 3. Disabled main button with blockedBy: "Tick the box first." on backReview & backPay; "" on every other step
    const brBlockedBox = L.moveStep({ registry: openReg, back: { open: true, tokens: heldTokens, denom: 0, to: addr, plan: plan1, confirm: false } })
    assert.equal(brBlockedBox.step, "backReview")
    assert.equal(brBlockedBox.button, "Send back 0.01 ETH")
    assert.equal(brBlockedBox.action, "")
    assert.equal(brBlockedBox.blockedBy, "Tick the box first.")

    const brConfirmed = L.moveStep({ registry: openReg, back: { open: true, tokens: heldTokens, denom: 0, to: addr, plan: plan1, confirm: true } })
    assert.equal(brConfirmed.action, "backBurn")
    assert.equal(brConfirmed.blockedBy, "")

    // Partial backReview with privacy requiring confirmation -> disabled "Send the next piece" + blockedBy
    const partialExits = [
        { id: "rdm-3-0", plan: "rdm-3", stage: "burned", symbol: "ETH", denom_text: "0.01", receive_text: "0.00995" },
        { id: "rdm-3-1", plan: "rdm-3", stage: "planned", symbol: "ETH", denom_text: "0.01", receive_text: "0.00995" }
    ]
    const pBlockedBox = L.moveStep({ registry: openReg, exits: partialExits, payouts: { "rdm-3-0": { stage: "burned" } }, back: { privacy: privNeedsConfirm, confirm: false } })
    assert.equal(pBlockedBox.step, "backReview")
    assert.equal(pBlockedBox.button, "Send the next piece")
    assert.equal(pBlockedBox.action, "")
    assert.equal(pBlockedBox.blockedBy, "Tick the box first.")

    // Partial backReview with unknown privacy -> no button and blockedBy === ""
    const pUnknown = L.moveStep({ registry: openReg, exits: partialExits, payouts: { "rdm-3-0": { stage: "burned" } } })
    assert.equal(pUnknown.button, "")
    assert.equal(pUnknown.action, "")
    assert.equal(pUnknown.blockedBy, "")

    const exitBase = { id: "rdm-1-0", plan: "rdm-1", stage: "burned", symbol: "ETH", denom_text: "0.01", receive_text: "0.00995" }
    const payReady = { stage: "recorded", settle_offer: { available: true } }

    // No working proof helper: a tick before the burn even when the privacy report asks for none, whole or partial
    const free = { level: "private", requires_confirmation: false, weakened_by: [] }
    const planNoHelper = { ...plan1, privacy: free, payout: { helper: false, service: true, finish_alone: "Finish so." } }
    const nh = (confirm, plan) => L.moveStep({ registry: openReg, back: { open: true, tokens: heldTokens, denom: 0, to: addr, plan, confirm } })
    assert.deepEqual([nh(false, planNoHelper).action, nh(false, planNoHelper).blockedBy], ["", "Tick the box first."])
    assert.equal(nh(true, planNoHelper).action, "backBurn")
    assert.equal(nh(false, { ...planNoHelper, payout: { helper: true, service: true } }).action, "backBurn", "with a helper there is nothing to tick")
    const pNoHelper = L.moveStep({ registry: openReg, exits: partialExits, payouts: { "rdm-3-0": { stage: "burned" } }, back: { privacy: free, noHelper: true, confirm: false } })
    assert.deepEqual([pNoHelper.action, pNoHelper.blockedBy], ["", "Tick the box first."])
    assert.match(L.acceptText(free, "this send-back", true), /^I understand that this computer can't finish the payout on Ethereum yet: that takes a Mac/)
    assert.match(L.acceptText(privNeedsConfirm, "this send-back", true), /easier to link to me\. I understand that this computer can't finish the payout/)
    assert.doesNotMatch(L.acceptText(privNeedsConfirm, "this send-back", false), /paid out/)
    assert.equal(L.noProofHelper(null, { helper_here: false }, { vault: { release_kind: "proof" } }), true)
    assert.equal(L.noProofHelper(null, { helper_here: false }, { vault: { release_kind: "operator" } }), false)
    assert.equal(L.noProofHelper(null, { helper_here: true }, { payout_helper: { here: false } }), true, "a helper that doesn't fit this bridge")
    assert.equal(L.noWayBackText({ payout_helper: { here: true, reason: null } }), "")
    const none = { payout_helper: { here: true, reason: null }, payout_service: { here: false } }
    assert.match(L.noWayBackText(none), /^The way back to Ethereum is still hard here: this bridge has no payout service yet\..* stays yours on Logos\.$/)
    assert.equal(L.noWayBackText({ ...none, payout_service: { here: true } }), "")
    const ex = [{ plan: "a", stage: "planned" }, { plan: "b", stage: "planned" }, { plan: "b", stage: "burned" }, { plan: "c", stage: "not_sent" }, { plan: "c", stage: "planned" }, { plan: "d", stage: "proposed" }]
    assert.deepEqual(L.shownExits(ex).map((e) => e.plan + e.stage), ["bplanned", "bburned", "dproposed"], "drafts nobody sent are not withdrawals")
    assert.equal(L.checkedText(new Date(2026, 0, 1, 9, 5).getTime()), "Checked at 9:05 AM. Nothing new yet.")
    assert.equal(L.checkedText(0), "")
    assert.equal(L.noWayBackText({ vault: {} }), "", "a bridge that needs no proof")
    assert.equal(L.noWayBackText({ payout_helper: { here: false, reason: "Why." } }), "From here you can move to Logos, but not back to Ethereum yet. What you move isn't lost: it stays yours on Logos. Why.")
    assert.equal(L.noProofHelper(planNoHelper, { helper_here: true }, null), true, "the plan's answer beats a helper that is only present")

    // Every non-box-blocked step returns blockedBy: ""
    for (const st of [
        L.moveStep({ registry: null }),
        L.moveStep({ registry: openReg, connected: false }),
        L.moveStep({ registry: openReg, connected: true, accounts: [{ kind: "private" }] }),
        L.moveStep({ registry: openReg, exits: [exitBase], payouts: { "rdm-1-0": payReady } }),
        L.moveStep({ registry: openReg, back: { open: true, plan: { ...plan1, exits_possible: false, blocked: "Vault blocked." }, confirm: false } })
    ]) {
        assert.equal(st.blockedBy, "", `step ${st.step} must have blockedBy === ""`)
    }

    // The screen has no words, box or call that would hand a service the exit secret
    const src = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8") + readFileSync(new URL("./qml/logic.mjs", import.meta.url), "utf8")
    assert.doesNotMatch(src, /consent|send_back_witness/i)

    // QML wiring: disabled main button visible when blockedBy !== "", guarded onClicked and moveRunAction, blockedBy line below button
    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /hasMain:\s*root\.moveState\.action !== "" \|\| root\.moveState\.blockedBy !== ""/)
    assert.match(qml, /objectName:\s*"bridge\.move\.main"[\s\S]{0,500}why:\s*root\.moveState\.blockedBy/)
    assert.match(qml, /objectName:\s*"bridge\.move\.main"[\s\S]{0,600}if \(root\.moveCanRunMain && !root\.tooSoon\("main\|" \+ moveButtons\.shape \+ moveButtons\.facts\)\) root\.moveRunAction\(\)/)
    assert.match(qml, /function moveRunAction\(\)\s*\{\s*if \(!root\.moveCanRunMain\) return/)
    assert.match(qml, /objectName:\s*"bridge\.move\.blockedBy"[\s\S]{0,240}text:\s*root\.moveState\.blockedBy/)
})
t("on its way: complete names its chain, the estimate follows the chain, nothing says arrived early", () => {
    process.env.TZ = "America/New_York"
    const T = Date.UTC(2026, 11, 27, 13, 0) / 1000, H = 3600 // Sunday 8 AM in New York
    assert.equal(L.arriveText(T + 55 * H - 60, T, true), "about Tuesday 3 PM")
    assert.equal(L.arriveText(T + 55 * H - 3000, T, false), "by about Tuesday 3 PM")
    assert.equal(L.arriveText(T + 1500, T, true), "about today 8:25 AM")
    assert.equal(L.arriveText(T + 8 * 24 * H, T, true), "about Monday 4 January 8 AM")
    assert.equal(L.arriveText(T - 1, T, true), "any moment now")
    assert.equal(L.arriveText(null, T, true), "")
    const arr = (o) => ({ at: T + 55 * H, sure: false, since: T - 5 * H, stage: "window", window_s: 24 * H, vault_delay_s: H, window_is_most: false, slipped: false, cancelled: false, first_at: T + 55 * H, ...o })
    const w = L.onItsWay("back", arr({}), "0.01 ETH", T, { tx: "abc", helper: true })
    assert.equal(w.line, "Logos transaction complete: 0.01 ETH sent")
    assert.equal(w.title, "On its way to Ethereum: can arrive by about Tuesday 3\u00a0PM") // never a line of only "PM"
    assert.equal(w.text, "Part of this wait is a planned 24-hour safety check, so a fake withdrawal can be caught before any money moves.")
    assert.match(L.onItsWay("back", arr({ stage: "window", window_is_most: true, window_s: 6 * H }), "0.01 ETH", T).text, /^Most of this wait is a planned 6-hour safety check, so/)
    assert.ok(Math.abs(w.fraction - 5 / 60) < 1e-9)
    assert.match(w.next, /^Your next step: when it is your turn \(ready by about Tuesday 2:45 PM\), open this app and press "Pay me out"\. No rush: it waits for you\. The money arrives about 15 minutes after you press, not before\.$/)
    assert.match(L.onItsWay("back", arr({}), "0.01 ETH", T, { helper: false, helperReason: "Why." }).next, /can't be done on this computer yet. Why.$/)
    assert.deepEqual(w.details.map((d) => d.mark), ["done", "done", "now", "later", "later", "later"])
    assert.deepEqual(w.details.map((d) => d.label), ["", "", "planned, for safety", "planned, for your privacy", "", ""])
    // Moved: said, with the first estimate and why.
    assert.match(L.onItsWay("back", arr({ at: T + 80 * H, slipped: true }), "0.01 ETH", T).moved, /^The bridge update finishes later than first expected\. First expected about Tuesday 3 PM\.$/)
    assert.match(L.onItsWay("back", arr({ stage: "wait", at: T + 80 * H, sure: true, slipped: true }), "0.01 ETH", T).moved, /^The bridge update finished later than first expected\./)
    // Past its check and not finished: nobody knows when, so no time, no bar, and not "can't be read".
    const over = L.onItsWay("back", arr({ at: null, late: true, window_end: T }), "0.01 ETH", T)
    assert.equal(over.title, "On its way to Ethereum")
    assert.match(over.text, /^There is no arrival time right now\. The planned safety check is over, but the bridge's update is not finished/)
    assert.equal(over.fraction, -1)
    assert.ok(over.details.some(d => d.mark === "now" && d.text === "Safety check, 24 hours (over; the update is not finished yet)"), JSON.stringify(over.details))
    assert.match(L.onItsWay("back", arr({ stage: "update", at: null, cancelled: true }), "0.01 ETH", T).moved, /cancelled, so your amount goes in the next one\. Nobody else can take it\./)
    // Every jump is said, up or down, and the cancelled notice doesn't outlive the next update.
    assert.equal(L.onItsWay("back", arr({ was: T + 31 * H, cancelled: true }), "0.01 ETH", T).moved, "A bridge update was cancelled. Your amount is in the new one now. Later than before: it was about Monday 3 PM.")
    // No update holds it yet: no time anywhere, because nobody knows when the next one comes, and no bar.
    const u0 = L.onItsWay("back", arr({ stage: "update", at: null, first_at: null }), "0.01 ETH", T, { helper: true })
    assert.deepEqual([u0.title, u0.fraction, u0.moved], ["On its way to Ethereum", -1, ""])
    assert.equal(u0.text, "There is no arrival time yet. Your amount goes to Ethereum with the bridge's next update, and updates have no fixed times yet. After that comes a planned 24-hour safety check and a planned 1-hour delay.")
    assert.ok(!/\d (AM|PM)|daily|a day/.test(JSON.stringify(u0)), JSON.stringify(u0))
    assert.deepEqual(u0.details.map((d) => d.mark), ["done", "now", "later", "later", "later", "later"])
    assert.match(L.onItsWay("back", arr({ stage: "update", at: null, update_after: T + 2 * H + 60 }), "0.01 ETH", T).details[1].text, /an earlier update is being checked until today 10:30 AM/)
    // The vault's own hour can't be skipped, the random wait can.
    const vw = (o) => L.onItsWay("back", arr({ stage: "wait", sure: true, at: T + 9 * H, ready_at: T + 9 * H - 900, ...o }), "0.01 ETH", T)
    assert.match(vw({ vault_until: T + H }).text, /^First comes the vault's planned 1-hour delay, until today 9 AM\. Then a planned random wait, .* You can skip the random part\.$/)
    assert.match(vw({ vault_until: T - H }).text, /^This is a planned random wait, .* You can skip it\.$/)
    // Nobody pays out here: when the person's turn is, not when money arrives.
    const al = L.onItsWay("back", arr({}), "0.01 ETH", T, { helper: true, service: false })
    assert.equal(al.title, "On its way to Ethereum: your turn by about Tuesday 2:45\u00a0PM")
    assert.match(al.next, /no payout service yet, so you then finish it yourself/); assert.ok(!/arrive|Pay me out|10 minutes/.test(JSON.stringify(al)), JSON.stringify(al))
    const inNew = L.onItsWay("back", arr({ stage: "window", at: T + 31 * H, was: T + 55 * H, cancelled: true }), "0.01 ETH", T)
    assert.deepEqual([inNew.moved, inNew.warn], ["A bridge update was cancelled. Your amount is in the new one now. Earlier than before: it was about Tuesday 3 PM.", false])
    // Quoted as it was read: the headline said 11 AM, so the note doesn't say 10:30.
    const old = { at: T + 74 * H + 2400, sure: false }, head = /about .*/.exec(L.onItsWay("back", arr(old), "0.01 ETH", T).title)[0].replace("\u00a0", " ")
    for (const later of [0, 3 * H]) assert.ok(L.onItsWay("back", arr({ was: old.at, was_sure: false, was_seen: T }), "0.01 ETH", T + later).moved.endsWith("Earlier than before: it was " + head + "."), head)
    assert.equal(L.arriveText(T + 1500, T + 9 * H, true, T), "about today 8:25 AM")
    assert.match(L.onItsWay("back", arr({ sure: true, stage: "wait" }), "0.01 ETH", T).next, /^Your next step: from about Tuesday 2:45 PM, open this app and press "Pay me out"\. No rush: it waits for you\. The/)
    const ex = { stage: "burned", update_status: { stage: "waiting", text: "Waiting for the next bridge update." }, arrival: arr({ stage: "update", at: null, cancelled: true }) }
    assert.equal(L.exitStatusText(ex, T), "A bridge update was cancelled, so your amount goes in the next one. Waiting for the next bridge update. Then comes a planned 1-hour delay and a random wait of up to 24 hours, and you finish it here.")
    assert.match(L.exitStatusText({ stage: "burned", update_status: { stage: "pending", finalize_at: T + 24 * H }, arrival: arr({ stage: "window" }) }, T), /final on Ethereum in .* Then comes a planned 1-hour delay and a random wait of up to 24 hours, and you finish it here\.$/)
    assert.equal(L.onItsWay("back", arr({ at: null, stage: "paused" }), "0.01 ETH", T).close, "You can close this app while you wait.")
    for (let m = 0; m < 24; m++) for (const sure of [true, false]) { // press first, then it arrives: never the same time
        const x = L.onItsWay("back", arr({ at: T + 55 * H + m * 300, sure }), "0.01 ETH", T), t = (s) => /about Tuesday (\d+):?(\d*).(AM|PM)/.exec(s).slice(1, 3).reduce((a, b) => a * 60 + Number(b || 0), 0)
        assert.ok(t(x.next) + 15 <= t(x.title), x.title + " / " + x.next)
    }
    assert.equal(L.moveBadge(L.moveStep({ registry: { deposits_open: { ok: true } }, connected: true, accounts: [{}], now: T, job: { id: "j", kind: "redeem", state: "running", phase: "approve" } })), "Your turn")
    assert.match(w.close, /vault on Ethereum holds it for you, and nobody else can take it/)
    assert.equal(L.arriveText(T - 26 * H, T, true, true), "about Saturday 6 AM", "a time told before may be over")
    // Not read, paused, stopped: no time at all, and no bar.
    for (const [stage, say] of [["unread", /Ethereum can't be read/], ["paused", /objected/], ["stopped", /have stopped/]]) {
        const u = L.onItsWay("back", arr({ at: null, stage }), "0.01 ETH", T)
        assert.equal(u.title, "On its way to Ethereum"); assert.match(u.text, say); assert.equal(u.fraction, -1)
        assert.ok(!/\d (AM|PM)/.test(u.title + u.text + u.next + u.moved))
    }
    const i = L.onItsWay("in", { at: T + 52 * H, sure: false, since: T, stage: "included" }, "0.01 ETH", T, {})
    assert.equal(i.line, "Ethereum transaction complete: 0.01 ETH sent")
    assert.equal(i.text, "", "no safety check that way")
    assert.match(i.title, /^On its way to Logos: can arrive by about/)
    assert.match(i.next, /press "Receive 0\.01 ETH"/) // the button's own words
    for (const x of [w, i]) assert.ok(!/\b(chose|chosen|choice|picked)\b/i.test(JSON.stringify(x)), "the owner's word is planned")
    process.env.TZ = "UTC"
    for (const x of [w, i]) assert.ok(!/\b(done|arrived|finished|received)\b/i.test([x.line, x.title, x.text, x.moved, x.next, x.close].join(" ")))
    // On the page: sent, on its way, then the person's own step, and complete only when it is paid.
    const row = (pay, more) => ({ id: "x-0", plan: "x", amount: "0.01 ETH", receive: "0.00995 ETH", released: pay.stage === "released", waitsForYou: false, text: "", stage: 2, exit: { arrival: arr({}), lez_tx: "abc", ...more }, pay })
    const step = (pay, more) => L.moveStep({ registry: { deposits_open: { ok: true }, payout_helper: { here: true } }, connected: true, accounts: [{}], now: T, withdrawals: [row(pay, more)], exits: [], back: {} })
    const s1 = step({ stage: "burned" })
    assert.deepEqual([s1.step, s1.sent.line, s1.sent.tx], ["back", "Logos transaction complete: 0.01 ETH sent", "abc"])
    assert.match(s1.title, /can arrive by about/); assert.ok(s1.way)
    const s2 = step({ stage: "recorded", settle_offer: { available: true, helper: true } })
    assert.deepEqual([s2.step, s2.title, L.moveBadge(s2), !!s2.way], ["backPay", "Your next step: get your 0.00995 ETH", "Your turn", false])
    assert.equal(L.moveBadge(s1), "")
    const s3 = step({ stage: "released" }, { arrival_new: true })
    assert.deepEqual([s3.step, s3.title, L.moveBadge(s3)], ["paid", "Complete: 0.00995 ETH is in your Ethereum account", "Arrived"])
    assert.match(s3.text, / You sent 0\.01 ETH; the difference is the fee\.$/)
    assert.notEqual(step({ stage: "released" }, { arrival_new: false }).step, "paid")
    // The wait ends when the button comes: one time for both
    const pw = L.onItsWay("in", { at: T + 9 * H + 600, sure: true, since: T, stage: "waiting", ready_at: T + 9 * H - 300 }, "0.01 ETH", T, {})
    assert.match(pw.next, /from about today 10 PM, /); assert.match(pw.details[3].text, /until about today 10 PM/)
    // No address yet: the button is there, and says what is missing
    const form = L.moveStep({ registry: { deposits_open: { ok: true } }, connected: true, accounts: [{}], now: T, back: { open: true, tokens: [{ symbol: "ETH", denoms: [{ denom_text: "0.01", held: true, count: 1 }] }], denom: 0, to: "" } })
    assert.deepEqual([form.step, form.button, form.action, form.blockedBy], ["backAmount", "Continue", "", "Type the Ethereum address first."])
})
t("the app's own looking is silent only while it works: a failure, or three minutes without an answer, is said", () => {
    const now = new Date(2027, 0, 1, 10, 50).getTime(), good = now - 20000, dep = { step: "waiting", depositId: "dep-1" }, pay = { step: "backPay", exitId: "r-0" }
    assert.equal(L.lookText(dep, { deposits: good }, {}, now), "")
    assert.match(L.lookText(dep, { deposits: good }, { deposits: true }, now), /^The chains can't be read right now\. Last read at .*49.*\.$/)
    assert.equal(L.lookText(dep, {}, { deposits: true }, now), "The chains can't be read right now.")
    assert.match(L.lookText(dep, { deposits: now - 181000 }, {}, now), /^Last read at .*\. Trying again\.$/)
    // The older of the two reads counts, and only what this page shows
    assert.match(L.lookText(pay, { exits: good, "pay:r-0": now - 400000 }, {}, now), /^Last read at /)
    assert.equal(L.lookText(pay, { exits: good, "pay:r-0": good }, { deposits: true, "pay:r-9": true }, now), "")
    assert.match(L.lookText(pay, { exits: good }, { "pay:r-0": true }, now), /^The chains can't be read right now\. Last read at /)
    assert.equal(L.lookText({ step: "amount" }, {}, { deposits: true }, now), "")
    // Row by row: another deposit that can't be read is not this page's business, and a first read is no failure
    assert.deepEqual(L.readRows({ deposits: [{ id: "a", stage: "waiting" }, { id: "b", stage: "unknown" }, { id: "c", stage: "unknown", reading: true }] }), [{ key: "dep:a", ok: true }, { key: "dep:b", ok: false }])
    assert.deepEqual(L.readRows({ exits: [{ id: "x", arrival: { stage: "unread" } }, { id: "y" }] }), [{ key: "exit:x", ok: false }, { key: "exit:y", ok: true }])
    assert.equal(L.lookText(dep, { deposits: good, "dep:dep-1": good }, { "dep:dep-2": true }, now), "")
    assert.match(L.lookText(dep, { deposits: good, "dep:dep-1": good }, { "dep:dep-1": true }, now), /^The chains can't be read right now\. Last read at /)
    assert.equal(L.unreadReply({ stage: "burned", busy: true, note: "Ethereum can't be reached" }), true)
    const why = "The proof helper on this computer could not be checked against this bridge (the Ethereum RPC http://x failed). Try again in a minute."
    assert.equal(L.unreadReply({ stage: "recorded", settle_offer: { helper: false, helper_reason: why } }), true)
    assert.equal(L.unreadReply({ stage: "recorded", settle_offer: { helper: false, helper_reason: "This computer has no proof helper." } }), false)
    assert.match(L.payoutStep({ stage: "recorded", settle_offer: { helper: false, helper_reason: why } }, false).text, /Ethereum can't be read right now, so the app couldn't check/)
    assert.doesNotMatch(L.payoutStep({ stage: "recorded", settle_offer: { helper: false, helper_reason: why } }, false).text, /http/)
    assert.equal(L.unreadReply({ stage: "recorded", busy: true, note: "The Ethereum vault has not seen this exit root yet; checking again in 9 s." }), false)
})

t("what the app takes for a failed look are the module's own sentences", () => {
    // If this fails, a sentence was reworded in the module: change it in logic.mjs too (helperUnread, serviceUnread, unreadReply).
    const rs = readFileSync(new URL("../lez_bridge/rust-lib/src/sendback.rs", import.meta.url), "utf8")
    const said = (start) => { const m = [...rs.matchAll(/"((?:[^"\\]|\\.)*)"/g)].map((x) => x[1]).filter((x) => x.startsWith(start)); assert.ok(m.length > 0, "the module no longer says: " + start); return m }
    for (const x of said("The proof helper on this computer could not be")) assert.equal(L.helperUnread({ helper: false, helper_reason: x }), true)
    for (const x of said("The payout service can't be compared")) assert.equal(L.serviceUnread({ available: false, reason: x }), true)
    for (const x of said("The Ethereum vault has not seen this exit root yet; checking")) assert.equal(L.unreadReply({ busy: true, note: x }), false)
    for (const x of said("The proof helper on this computer did not start")) assert.equal(L.helperUnread({ helper: false, helper_reason: x }), false)
    for (const x of said("This bridge has no payout service.")) assert.equal(L.serviceUnread({ available: false, reason: x }), false)
})

t("one failed look keeps what was known of the helper and the service; a real no replaces it", () => {
    const good = { available: true, helper: true, finish_alone: "x" }, noRead = { available: false, reason: "The payout service can't be compared with this bridge while Ethereum can't be read. Try again in a minute.", helper: false, helper_reason: "The proof helper on this computer could not be checked against this bridge (x). Try again in a minute.", finish_alone: "y" }
    const kept = L.keptOffer(good, noRead)
    assert.deepEqual([kept.available, kept.helper, kept.finish_alone], [true, true, "y"])
    const no = { available: false, reason: "This bridge has no payout service.", helper: false, helper_reason: "This computer has no proof helper." }
    assert.deepEqual(L.keptOffer(good, no), no)
    assert.equal(L.unreadReply({ stage: "recorded", settle_offer: noRead }), true)
    assert.equal(L.unreadReply({ stage: "recorded", settle_offer: no }), false)
})

t("another address, amount or fee is another press; a later arrival time is not", () => {
    const st = { step: "backPay", exitId: "r-0", gets: "0.00995 ETH, after the fee", title: "a" }, of = (x, to) => L.moveFacts({ ...st, ...x }, to || "0x1", null, null, "")
    assert.equal(of({}), of({ title: "b", text: "c" }))
    for (const other of [of({}, "0x2"), of({ gets: "0.0098 ETH, after the fee" }), of({ exitId: "r-1" })]) assert.notEqual(other, of({}))
    const review = (p) => L.moveFacts({ step: "backReview", planId: "p" }, "0x1", p, null, "")
    assert.notEqual(review({ receive_text: "1 ETH", relay_fee_text: "0.1" }), review({ receive_text: "1 ETH", relay_fee_text: "0.2" }))
    assert.notEqual(L.moveFacts({ step: "amount" }, "", null, null, "fee 1"), L.moveFacts({ step: "amount" }, "", null, null, "fee 2"))
    assert.notEqual(L.moveFacts({ step: "claim", depositId: "d" }, "", null, { can: true, fee: "1" }, ""), L.moveFacts({ step: "claim", depositId: "d" }, "", null, { can: true, fee: "2" }, ""))
})

console.log(n, "passed")

t("the corner never calls a test chain or this computer's own data live", () => {
    const sep = { chain_id: 11155111, network: "LEZ 0.4.1 · Logos testnet", lez_rpc: "https://testnet.lez.logos.co" }
    assert.equal(L.dataModeText(false, { eth_rpc: { 11155111: "https://a.example" }, deployment: sep }), "Live data")
    assert.equal(L.dataModeText(false, { eth_rpc: { 11155111: "http://127.0.0.1:8545" }, deployment: sep }), "Read from this computer")
    assert.equal(L.dataModeText(false, { eth_rpc: { 1: "http://localhost:1", 11155111: "https://a.example" }, deployment: sep }), "Live data", "another chain's address doesn't count")
    assert.match(L.dataModeText(false, { eth_rpc: {}, deployment: { ...sep, network: "Fake chains, test only" } }), /Test data/)
    assert.match(L.dataModeText(false, { eth_rpc: {}, lez_network: "LEZ 0.4 · local sequencer", deployment: sep }), /Test data/)
    assert.equal(L.dataModeText(true, null), "Recorded data")
    assert.equal(L.dataModeText(false, null), "Reading…")
})

t("a closed bridge says why, and a missing helper can be checked again", () => {
    const closed = (o) => L.moveStep({ registry: { deposits_open: { ok: false, ...o } }, deposits: [], accounts: [], now: 1 })
    assert.equal(closed({ code: "closed", text: "This bridge is closed: it moved to a new address. Don't send anything to it." }).text, "Why: it moved to a new address. New deposits are turned off. Do not send tokens to it.")
    assert.equal(closed({ code: "closed" }).text, "New deposits are turned off for this bridge. Do not send tokens to it.")
    assert.match(L.helperCheckedText({ payout_helper: { here: false } }, 5e11, false), /^Checked at .*still can't make the proof/)
    assert.match(L.helperCheckedText({ payout_helper: { here: true } }, 5e11, false), /can make the proof now/)
    assert.match(L.noWayBackText({ payout_helper: { here: false, reason: "This computer has no proof helper for this bridge, and so on." } }), /What you move isn't lost: it stays yours on Logos\. To bring it back, you need a Mac with an Apple chip, your Names Wallet/)
    assert.match(L.noWayBackText({ payout_helper: { here: false, reason: "The proof helper on this computer could not be checked." } }), /could not be checked/)
    assert.match(L.helperCheckedText(null, 5e11, true), /can't be read/)
    // Beside a cancelled or late update, the check never says that there is nothing new.
    assert.equal(L.checkedText(new Date(2026, 0, 1, 9, 5).getTime(), true), "Checked at 9:05 AM. This is how it stands now.")
})

t("the fee for moving in is said at the amount, and never guessed", () => {
    const p = { deposit_fees: "30000000000000", deposit_fees_text: "0.00003", total_to_send_text: "0.01003", symbol: "ETH", warnings: [] }
    assert.equal(L.moveInFeeText(p, "0.01 ETH"), "Fee to move in: 0.00003 ETH. You send 0.01003 ETH, plus gas.")
    assert.equal(L.moveInFeeText({ ...p, deposit_fees: "0" }, "0.01 ETH"), "No fee to move in. You send 0.01 ETH, plus gas.")
    assert.equal(L.moveInFeeText(null, "0.01 ETH"), "Reading the fee…")
    // The module's own words when the desk's fee can't be read, both of them.
    const rs = readFileSync(new URL("../lez_bridge/rust-lib/src/lib.rs", import.meta.url), "utf8")
    assert.equal(rs.match(/The deposit desk's bridge fee [^"]*could not be quoted now;/g).length, 2)
    for (const x of ["error", { ...p, deposit_fees: "0", warnings: ["The deposit desk's bridge fee could not be quoted now; you also send it on Ethereum."] }])
        assert.match(L.moveInFeeText(x, "0.01 ETH"), /can't be read right now\. You see it before you pay/)
})

// The bar with the hours of a real way back (the times are arrival.rs's own test): it only stands still where a test skips the hours.
t("the bar follows the clock over a real way back and a real way in", () => {
    const H = 3600, T = 1800000000, F = (kind, a, h) => L.onItsWay(kind, { since: T, stage: "update", ...a }, "0.01 ETH", T + h * H).fraction
    const latest = { at: T + 62.25 * H }, win = { stage: "window", at: T + 58.25 * H }, drawn = { stage: "wait", at: T + 40.25 * H, sure: true }
    const back = [F("back", latest, 1), F("back", latest, 5), F("back", latest, 9), F("back", win, 10), F("back", win, 22), F("back", win, 33), F("back", drawn, 34), F("back", drawn, 39)]
    assert.deepEqual(back.map((x) => Math.round(x * 100)), [3, 8, 14, 17, 38, 57, 84, 95])
    const inn = [F("in", { stage: "included", at: T + 52.6 * H }, 0.2), F("in", { stage: "finalized", at: T + 52.6 * H }, 4), F("in", { stage: "waiting", at: T + 20.25 * H, sure: true }, 5), F("in", { stage: "waiting", at: T + 20.25 * H, sure: true }, 18)]
    assert.deepEqual(inn.map((x) => Math.round(x * 100)), [3, 8, 25, 89])
    // The same stages with no time passed, as in the skipped-hours test: a sliver, because hardly any time has passed.
    assert.equal(F("back", { stage: "ready", at: T + 0.3 * H }, 0.01), 0.033333333333333333)
})

t("the receipt names what was sent, the fee, what arrived and when, and leaves out what nobody recorded", () => {
    const at = new Date(2026, 11, 27, 14, 3).getTime() / 1000, day = "27 December 2026, 2:03 PM"
    assert.deepEqual(L.moveReceipt("back", { denom_text: "0.01", symbol: "ETH", receive_text: "0.0099", sent_time: at }, { fee_text: "0.0001 ETH", receive_text: "0.0099 ETH", released_time: at }, null),
        [{ k: "Sent", v: "0.01 ETH · " + day }, { k: "Fee", v: "0.0001 ETH" }, { k: "Received", v: "0.0099 ETH · " + day }])
    assert.deepEqual(L.moveReceipt("in", { denom_text: "0.01", symbol: "ETH", total_text: "0.0101", fee_text: "0.0001", deposit_time: at }, null, { state: "done", finished: at * 1000 }),
        [{ k: "Sent", v: "0.0101 ETH · " + day }, { k: "Fee", v: "0.0001 ETH" }, { k: "Received", v: "0.01 ETH · " + day }])
    assert.deepEqual(L.moveReceipt("in", { denom_text: "0.01", symbol: "ETH" }, null, null), [{ k: "Sent", v: "0.01 ETH" }, { k: "Received", v: "0.01 ETH" }])
    assert.deepEqual(L.moveReceipt("in", null, null, null), [])
})

t("what an earlier bridge holds is listed as closed, and Move never waits for it", () => {
    const old = { id: "dep-v5", stage: "finalized", denom_text: "0.01", symbol: "ETH", account: "x", account_kind: "public", deployment: { id: "bridge-test-network-v5", label: "bridge v5", current: false, closed: "the test network it ran on was shut down on 26 December 2026." } }
    assert.equal(L.otherBridgeReason(old), "made on bridge v5, which is closed: the test network it ran on was shut down on 26 December 2026")
    assert.equal(L.otherBridgeReason({ deployment: { label: "bridge v6", current: false } }), "made on bridge v6, which this app is not using now")
    for (const stage of ["requested", "finalized", "claimable"]) assert.match(L.depositOverviewSub({ ...old, stage }), /^Made on bridge v5, which is closed: /)
    assert.equal(L.depositOverviewSub({ ...old, stage: "requested", deployment: { current: true } }), "Send it from an Ethereum wallet")
    const reg = { deposits_open: { ok: true }, tokens: [] }
    const empty = L.moveStep({ registry: reg, connected: true, accounts: [{ kind: "private" }], deposits: [] })
    const exit = { id: "r-0", plan: "r", stage: "burned", symbol: "ETH", denom_text: "0.01", elsewhere: true }
    const after = L.moveStep({ registry: reg, connected: true, accounts: [{ kind: "private" }], deposits: [old], exits: [exit] })
    assert.deepEqual([after.step, after.title], [empty.step, empty.title])
})
