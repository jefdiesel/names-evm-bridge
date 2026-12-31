// press.mjs <out dir> <what seed.py printed>: (a test copy only; KIT = the kit folder) presses the Names Wallet 0.26.7 controls that call LEZ Bridge:
// the address book, Remove, the claim time, the by-hand proof and the release fee. The copy has no wallet: its Welcome page is put aside.
import fs from "fs"; const { FRAMEWORK } = await import(`${process.env.KIT}/_env.mjs`);
const { Inspector, App } = await import(FRAMEWORK); const insp = new Inspector(), app = new App(insp), out = process.argv[2]; const ids = JSON.parse(process.argv[3]).ids; const [dUnused, dPriv, sPlanned, sRec, sOld] = ids;
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
await insp.send("evaluate", { expression: "backend.loadUiModule('names_ui')" }); await wait(20000);
let id = ""; for (let n = 0; n < 15 && !id; n++) { await wait(6000); for (const [k, v] of [["walletView", "home"], ["walletView", ""], ["section", "wallet"], ["section", "names"], ["cliOutdated", false], ["bridgeActing", ""]]) { const f = await app.findByProperty(k, v); for (const x of f.matches || []) { const r = await insp.send("evaluate", { objectId: x.id, expression: "typeof openClaim" }); if (r.result === "function") { id = x.id; break; } } if (id) break; } }
if (!id) { console.log("names root not found"); process.exit(1); }
const ev = async (x) => { const r = await insp.send("evaluate", { objectId: id, expression: x }); return r.result ?? r.error ?? r; };
const shot = async (n) => { try { await ev("cliStatus = 'ready'; 1"); await wait(1500); const r = await app.screenshot(); fs.writeFileSync(`${out}/${n}.png`, Buffer.from(r.image || r.data || r, "base64")); } catch (e) { console.log("no picture", String(e).slice(0, 80)); } };
let bad = 0; const until = async (what, x, ms = 60000) => { const t = Date.now(); while (Date.now() - t < ms) { if (await ev(x) === true) { console.log("PASS", what, Date.now() - t, "ms"); return true; } await wait(500); } bad++; console.log("FAIL", what, "::", JSON.stringify(await ev(`JSON.stringify({view: walletView, sbError, line: bridgeRemoveLine, save: sbSaveLine, note: bridgeNote, book: sbBook, delay: pcDelay, why: pcDelayView.why})`)).slice(0, 900)); return false; };
const show = async () => { await ev("cliStatus = 'ready'; 1"); await wait(1200); };
const press = async (label, near = "") => { await show(); for (const prop of ["label", "text"]) { const f = await app.findByProperty(prop, label); for (const m of f.matches || []) { const r = await insp.send("evaluate", { objectId: m.id, expression: "(function() { var p = this, v = visible && width > 0 && typeof pressed === 'function'; return v && (typeof live === 'undefined' || live) })()" }); if (r.result !== true) continue; await insp.send("evaluate", { objectId: m.id, expression: "pressed()" }); console.log("pressed", JSON.stringify(label), "on the page"); return true; } } bad++; console.log("FAIL no such button on the page:", label); return false; };
await ev("section = 'wallet'; walletView = 'home'; loadBridges(); pollReceives(); 1");
await until("the features are read", "bridgeFeatures !== null && ['address_book','receive_remove','send_back_remove','claim_delay','release_fee_choice'].every(function(f) { return bridgeFeatures.indexOf(f) >= 0 })");
await until("the receives and send-backs are listed", `receives.some(function(r) { return r.id === '${dUnused}' })`); await ev("pollSendBacks(); 1"); await wait(15000);
console.log("listed:", await ev("JSON.stringify([receives.map(function(r) { return r.id }), sendBacks.map(function(r) { return r.id })])")); await shot("home");
// the address book: saved from a finished send-back's page, listed, removed in Settings
await ev(`openSendBack('', null, '${sRec}'); 1`); await wait(12000); await shot("sendback-recorded");
await show(); for (const m of (await app.findByProperty("hint", "A short name, such as main or ledger")).matches || []) await insp.send("evaluate", { objectId: m.id, expression: "text = 'main'" }); await wait(500); await press("Save");
await until("the address is saved", "sbSaveKind === 'done' && sbBook.length === 1", 30000); console.log("line:", await ev("sbSaveLine"), await ev("JSON.stringify(sbBook)")); await shot("address-saved");
// the by-hand witness command
await press("Make the proof");
await until("the by-hand command answers with a reason", "sbAsking === false && sbError.indexOf('no command to copy') >= 0", 60000); console.log("line:", await ev("sbError")); await shot("witness");
await ev("section = 'settings'; loadSavedRecipients(); 1"); await until("Settings lists the address", "savedRecipients !== null && savedRecipients.length === 1", 30000); await shot("settings");
await press("Remove"); await until("the address is removed", "savedRecipients.length === 0 && recipientForgetting === ''", 30000);
// the claim time
await ev(`section = 'wallet'; openPrivateClaim('${dPriv}'); 1`); await until("the claim page shows the planned time", "pcDelayView.on === true && pcDelayView.hold === true && pcDelayView.line.indexOf('Claiming ') === 0", 40000); console.log("line:", await ev("pcDelayView.line + ' | able ' + privateClaimAble")); await wait(1500); await shot("claim-plan"); await press("Claim now instead"); await until("the claim can go now", "pcDelayView.hold !== true", 30000); console.log("line:", await ev("pcDelayView.line")); await shot("claim-now");
// kept for the way back: one address saved again, by the call Save makes
await ev("bridgeCall('address_book_save', ['0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed', 'ledger'], function(v) { bridgeNote = 'SAVED ' + v.saved }, function(m) { bridgeNote = m }, 20000); 1"); await wait(2000);
// Names 0.26.7 shows its Ethereum card on a custom network only
// Remove on the card (Wallet, Bridge), then Remove again for the next row that offers it
await ev("section = 'wallet'; walletView = 'home'; walletTab = 'bridge'; networkChoice = 'custom'; 1"); await wait(2500); await shot("bridge-tab"); let removes = 0; const gone = `!receives.some(function(r) { return r.id === '${dUnused}' }) && !sendBacks.some(function(r) { return r.id === '${sPlanned}' })`;
while (removes < 5 && (await ev(gone)) !== true) { removes++; await ev("bridgeRemoveLine = ''; 1"); if (!(await press("Remove"))) break; await until(`removal ${removes} answered`, "bridgeRemoving === '' && bridgeRemoveLine !== ''", 90000); console.log("line:", await ev("bridgeRemoveLine")); await shot(`removed-${removes}`); }
await until("the unused receive and the planned send-back are gone", gone, 30000);
for (const [n, s, x] of [["the burned one stays", sRec, false], ["the one on a closed bridge stays", sOld, false]]) { await ev(`bridgeRemoveLine = ''; removeBridgeRow('send_back', '${s}'); 1`); await until(n, `bridgeRemoving === '' && bridgeRemoveLine !== '' && sendBacks.some(function(r) { return r.id === '${s}' }) === ${!x}`, 90000); console.log("line:", await ev("bridgeRemoveLine")); }
await shot("stays");
await ev("networkChoice = 'lez-0.4'; 1");
// the release fee: Names 0.26.7 carries the sheet (releasefee.mjs) but no page of it opens it, so its calls are made through Names' own bridge call
await ev(`bridgeCall('registry', [], function() { bridgeCall('send_back_fee_menu', ['ETH', '0'], function(v) { bridgeNote = 'FEES ' + JSON.stringify(v.choices.map(function(c) { return c.title })) }, function(m, k) { bridgeNote = 'FEES failed ' + k + ' ' + m }, 60000, true) }, function(m, k) { bridgeNote = 'FEES failed ' + k + ' ' + m }, 90000, true); 1`);
await until("the fee menu answers", "bridgeNote.indexOf('FEES [') === 0", 120000); console.log("line:", await ev("bridgeNote"));
await ev(`bridgeNote = ''; bridgeCall('send_back_plan_with', ['ETH', '0', 'Private/${"G".repeat(43)}', '0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed', '{"relay_fee_choice":1}'], function(v) { bridgeNote = 'PLAN ' + JSON.stringify(v).slice(0, 200) }, function(m, k) { bridgeNote = 'PLAN refused ' + k + ' ' + m }, 60000, true); 1`);
await until("the plan with a fee answers", "bridgeNote.indexOf('PLAN') === 0", 60000); console.log("line:", await ev("bridgeNote"));
console.log(bad === 0 ? "PRESS ok" : `PRESS FAIL ${bad}`); process.exit(bad ? 1 : 0);
