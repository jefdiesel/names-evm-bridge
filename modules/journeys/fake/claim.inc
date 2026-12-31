step LEZ learns of the deposit and the claim is sent to the wallet
fake act/eth_blocks {"count":400}
fake act/light_client {"age_s":900}
click bridge.nav.pending
click bridge.pending.refresh
expect bridge.pending.refresh :: root.deposits !== null && root.deposits.deposits.length === 1 && ["waiting","claimable"].indexOf(root.deposits.deposits[0].stage) >= 0
shot arrived
clickid bridge.pending.refresh :: "bridge.pending.planClaim." + root.deposits.deposits[0].id
expectvisible bridge.walletNeeds.card
shot approve-tokens
fake set {"auto_approve":true}
fake act/approve
expect bridge.claim.timingNow :: root.claimPlan !== null && root.claimPlan.ok === true
click bridge.claim.timingNow
scrollto bridge.claim.confirmWeaker
click bridge.claim.confirmWeaker
expect bridge.claim.start :: root.claimPrivacy.confirmed === true
shot claim-ready
click bridge.claim.start
checkfake state.requests.some(r => r.kind === "call")
expect bridge.jobs.state :: root.section === "proving" && root.job !== null
