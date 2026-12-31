step the app opens and asks for the wallet
eval backend.loadUiModule('lez_bridge_ui')
expectvisible bridge.nav.deposit
expect bridge.nav.settings :: root.cfg !== null
click bridge.nav.settings
scrollto bridge.settings.walletConnect
click bridge.settings.walletConnect
checkfake state.requests.some(r => r.kind === "access")
fake act/approve
checkfake state.connected === true
