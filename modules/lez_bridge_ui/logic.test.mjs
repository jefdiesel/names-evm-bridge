// node modules/lez_bridge_ui/logic.test.mjs
import assert from "node:assert/strict"
import { readdirSync, readFileSync } from "node:fs"
import * as L from "./qml/logic.mjs"

let n = 0
function t(name, f) { f(); n++; console.log("ok", name) }

t("ids are shortened in the middle", () => {
    assert.equal(L.shortId("2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC"), "2if1EJ…6HUC")
    assert.equal(L.shortId("0x12"), "0x12")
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
    assert.equal(L.dateText(1794571092).endsWith("UTC"), true)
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
t("old-bridge deposit cards claim no anchor numbers and name the bridge to switch to", () => {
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
    assert.match(sub, /switching to sepolia-demo-v2 in Settings/)
    const why = L.depositPlanClaimWhy(oldDep)
    assert.match(why, /made on sepolia-demo-v2/)
    assert.match(why, /Settings/)
    assert.equal(L.showDepositTimeline({ ...oldDep, timeline: [{ step: "sent" }] }), false)
    const curAttest = { ...oldDep, deployment: { id: "sepolia-demo-v2", label: "sepolia-demo-v2", current: true } }
    assert.equal(L.showDepositTimeline({ ...curAttest, timeline: [{ step: "sent" }] }), true)
    assert.equal(L.showDepositTimeline({ ...curAttest, timeline: { length: 5 } }), true)
    assert.equal(L.showDepositTimeline({ ...curAttest, timeline: [] }), false)
    assert.match(L.depositCardSubtitle(curAttest), /2 deposits of this amount under the anchor/)
    const curNoAttest = { ...oldDep, has_attestation: false, deployment: { id: "bridge-test-network-v5", label: "bridge v5", current: true } }
    assert.match(L.depositCardSubtitle(curNoAttest), /2 deposits of this amount finalized/)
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
t("redeem reading replies show LEZ block progress and keep polling while on the redeem screen", () => {
    const prog = { scanned: 1600, total: 189414, next_block: 13198, last_block: 13197, target_block: 201011, message: "Reading the bridge's LEZ blocks: 1,600 of 189,414 blocks" }
    const mid = { reading: prog, message: prog.message }
    assert.deepEqual(L.readingProgress(mid), prog)
    assert.equal(L.redeemReadingText(L.readingProgress(mid)), "Reading the bridge's LEZ blocks: 1,600 of 189,414 blocks")
    assert.equal(L.redeemReadingText({ scanned: 400, total: 1200 }), "Reading the bridge's LEZ blocks: 400 of 1,200 blocks")
    assert.equal(L.redeemReadingText({}), "Reading the bridge's LEZ blocks…")
    assert.equal(L.redeemReadingText(null), "")
    const qml = readFileSync(new URL("./qml/Main.qml", import.meta.url), "utf8")
    assert.match(qml, /objectName:\s*"bridge\.redeem\.reading"/)
    assert.match(qml, /Logic\.redeemReadingText\(root\.rdmReading\)/)
    assert.match(qml, /root\.section === "redeem"\)\s*root\.runPlanRedeem\(seq\)/)
    assert.match(qml, /root\.section === "redeem"\)\s*root\.runStartRedeem\(seq\)/)
})
t("background LEZ blocks status shows progress while reading, hides when done, and retries on error (R7)", () => {
    const reading = { state: "reading", progress: { scanned: 188580, total: 189414, next_block: 200178, target_block: 201011, message: "Reading the bridge's LEZ blocks: 188,580 of 189,414 blocks" }, error: null }
    const done = { state: "done", progress: { scanned: 189414, total: 189414, next_block: 201012, target_block: 201011, message: "Reading the bridge's LEZ blocks: 189,414 of 189,414 blocks" }, error: null }
    const failed = { state: "error", progress: reading.progress, error: "could not reach https://lez.nameswallet.app/" }

    assert.equal(L.shouldPollBlocks(null), false)
    assert.equal(L.shouldPollBlocks(reading), true)
    assert.equal(L.shouldPollBlocks(done), false)
    assert.equal(L.shouldPollBlocks(failed), false)

    assert.equal(L.showBlocksBox(null), false)
    assert.equal(L.showBlocksBox(reading), true)
    assert.equal(L.showBlocksBox(done), false)
    assert.equal(L.showBlocksBox(failed), true)

    assert.equal(L.blocksStatusTitle(reading), "Reading the bridge's LEZ blocks")
    assert.equal(L.blocksStatusMessage(reading), "Reading the bridge's LEZ blocks: 188,580 of 189,414 blocks")
    assert.equal(L.blocksStatusTitle(failed), "Could not read the bridge's LEZ blocks")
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
        message: "Reading the bridge's LEZ blocks: 188,580 of 189,414 blocks",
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
    assert.equal(L.blocksStatusTitle(rateLimited), "Reading the bridge's LEZ blocks")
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
    assert.equal(L.blocksStatusMessage(otherBridge), "Reading the bridge's LEZ blocks: 188,580 of 189,414 blocks")
    const normalReading = {
        state: "reading",
        progress: { ...baseProg, waiting: null },
        error: null
    }
    assert.equal(L.blocksStatusMessage(normalReading), "Reading the bridge's LEZ blocks: 188,580 of 189,414 blocks")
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
        update_status: { stage: "waiting", text: "Waiting for the next bridge update (they run about once a day, then wait 6 h)." }
    }
    assert.deepEqual(L.exitStageLook(waiting, 1000), { tone: "muted", word: "Waiting for update" })
    assert.equal(L.exitStatusText(waiting, 1000), "Waiting for the next bridge update (they run about once a day, then wait 6 h).")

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
        message: "Reading the bridge's LEZ blocks: 188,580 of 189,414 blocks",
        calls: 4,
        retried: 2
    }
    const retrying = {
        state: "reading",
        note: "The LEZ endpoint is slow; trying again in 5 s",
        progress: {
            ...baseProg,
            note: "The LEZ endpoint is slow; trying again in 5 s",
            waiting: { reason: "retrying", seconds: 5, note: "The LEZ endpoint is slow; trying again in 5 s" }
        },
        error: null
    }
    assert.equal(L.shouldPollBlocks(retrying), true)
    assert.equal(L.showBlocksBox(retrying), true)
    assert.equal(L.blocksStatusTitle(retrying), "Reading the bridge's LEZ blocks")
    assert.equal(L.blocksStatusMessage(retrying), "The LEZ endpoint is slow; trying again in 5 s")
    assert.equal(L.redeemReadingText(retrying.progress), "The LEZ endpoint is slow; trying again in 5 s")

    // Also works when waiting carries only reason + seconds (without prebuilt note).
    const waitingOnly = {
        state: "reading",
        progress: { ...baseProg, waiting: { reason: "retrying", seconds: 2 } },
        error: null
    }
    assert.equal(L.blocksStatusMessage(waitingOnly), "The LEZ endpoint is slow; trying again in 2 s")
    assert.equal(L.redeemReadingText(waitingOnly.progress), "The LEZ endpoint is slow; trying again in 2 s")

    // Slow getLastBlockId note (R16): stays reading and keeps polling, never an error.
    const slowTip = {
        state: "reading",
        note: "The LEZ endpoint is slow; asking again",
        progress: {
            ...baseProg,
            note: "The LEZ endpoint is slow; asking again",
            waiting: { reason: "retrying", note: "The LEZ endpoint is slow; asking again" }
        },
        error: null
    }
    assert.equal(L.shouldPollBlocks(slowTip), true)
    assert.equal(L.showBlocksBox(slowTip), true)
    assert.equal(L.blocksStatusMessage(slowTip), "The LEZ endpoint is slow; asking again")
    assert.equal(L.redeemReadingText(slowTip.progress), "The LEZ endpoint is slow; asking again")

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
    const partialTransient = { partial: true, problems_transient: true, problems: ["LEZ bridge: answered HTTP 530 to getAccount"] }
    const partialPermanent = { partial: true, problems_transient: false, problems: ["LEZ bridge: answered HTTP 400 to getAccount"] }
    const partialLegacy = { partial: true, problems: ["LEZ bridge: old module"] }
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
    assert.match(L.ethPlanScheduleLine({ kind: "scheduled", eta: 1794577836 }), /^Send this now, then come back after .* UTC to execute\.$/)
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
    assert.match(detail, /Waiting a random time hides which deposit is yours among others of the same amount/)
    const staticDetail = L.claimDelayWaitDetail(plan, null)
    assert.match(staticDetail, /Ready at 14 Nov 02:28 UTC/)
    assert.match(staticDetail, /Waiting a random time hides which deposit is yours among others of the same amount/)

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
    assert.match(exitText, /Waiting random privacy delay until 14 Nov 02:28 UTC \(in 6 h\)/)
    assert.match(exitText, /Waiting a random time hides which exit is yours among others of the same amount/)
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
    assert.match(L.privacyDelayText(claimDefault), /Waiting a random time hides which deposit is yours among others of the same amount/)

    const claimEarly = fx("privacy_report__claim__claim_early")
    assert.equal(claimEarly.privacy_delay.active, false)
    assert.equal(claimEarly.privacy_delay.status, "overridden")
    assert.match(L.privacyDelayText(claimEarly), /overridden/i)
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
        assert.match(v.claim_delay.why, /Waiting a random time hides which deposit is yours among others of the same amount/, name)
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
    assert.match(planDep.claim_advice, /Waiting a random time hides which deposit is yours among others of the same amount/)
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
        "Burned on LEZ, waiting for the next bridge update"
    )
    assert.equal(
        L.recoverExitStageText({ stage: "burned", kind: "redeem", source: "lez", leaf_index: null }),
        "Burned on LEZ (found by recovery)"
    )
    assert.equal(L.recoverExitStageText("burned"), "Burned on LEZ, waiting for the next bridge update")
    assert.match(L.recoverExitStageText("checking"), /LEZ/)
    assert.match(L.recoverExitStageText("reverted"), /reverted/i)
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
    assert.match(fxRecExits.limits[2], /private account.*Burned on LEZ \(found by recovery\)/i)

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
console.log(n, "passed")
