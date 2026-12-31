step burn on LEZ for an Ethereum address
click bridge.nav.redeem
set bridge.redeem.amount 0.01
set bridge.redeem.recipient 0x37a46E7334Dd061E0C7E2298247EE9278d0d321F
scrollto bridge.redeem.plan
click bridge.redeem.plan
expect bridge.redeem.planCard :: root.rdmPlan !== null && root.rdmPlan.pieces.length === 1
# Said before the burn, not after it: this computer can make the payout's proof, and nobody else learns the link.
expect bridge.redeem.planCard :: root.rdmPlan.payout.helper === true && root.rdmPlan.payout.service === true && root.rdmPlan.privacy.level === "private"
shot redeem
scrollto bridge.redeem.burn
click bridge.redeem.burn
expect bridge.jobs.state :: root.section === "proving" && root.job !== null && root.job.kind !== "claim"
expect bridge.jobs.state :: root.job.state === "done"
shot burned
