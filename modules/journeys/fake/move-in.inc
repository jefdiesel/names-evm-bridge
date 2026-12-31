step connect, send 0.01 ETH and claim it at once, all on Move
eval backend.loadUiModule('lez_bridge_ui')
expect bridge.move.card :: root.section === "move" && root.moveState.step !== "loading"
click bridge.move.main
checkfake state.requests.some(r => r.kind === "access")
fake act/others {"count":4}
fake act/approve
expect bridge.move.card :: root.accountsList.length > 0 && root.moveState.step === "amount"
scrollto bridge.move.main
fake set {"auto_approve":true}
click bridge.move.main
expect bridge.move.card :: root.moveState.step === "send" && root.depRequest !== null
# Below the fold when the "no way back" warning stands above it.
scrollto bridge.move.main
sendrequest bridge.move.card :: root.depRequest.steps
fake act/eth_blocks {"count":400}
fake act/light_client {"age_s":900}
timeout 90000
expect bridge.move.card :: root.moveState.step === "waiting"
click bridge.move.secondary
fake act/approve
expect bridge.move.claimEarlyBox :: root.claimPlan !== null && root.claimPlan.ok === true
click bridge.move.claimEarlyBox
expect bridge.move.claimEarlySend :: this.enabledState === true
click bridge.move.claimEarlySend
expect bridge.move.card :: root.moveState.step === "done"
