step make a deposit request
click bridge.nav.deposit
expectvisible bridge.deposit.account.0
expect bridge.deposit.plan :: root.canDeposit === true
set bridge.deposit.amount 0.01
click bridge.deposit.plan
expectvisible bridge.deposit.planCard
expect bridge.deposit.planCard :: root.depPlan.pieces.length === 1 && !root.depPlan.blocked
shot plan
click bridge.deposit.pieceBtn.0
checkfake state.requests.some(r => r.kind === "secret")
expectvisible bridge.walletNeeds.card
# Only this request: the app may have asked for the token list by now too, and claim.inc looks at that one.
fake act/approve {"kind":"secret"}
expect bridge.deposit.requestCard :: root.depRequest !== null
shot request
step the Ethereum wallet sends exactly that request
sendrequest bridge.deposit.requestCard :: root.depRequest.steps
checkfake state.mine === 1
