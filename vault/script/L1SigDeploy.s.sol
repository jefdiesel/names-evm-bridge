// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.28;

import {Script, console} from "forge-std/Script.sol";
import {BridgeVault} from "../src/BridgeVault.sol";
import {IRiscZeroVerifier} from "../src/IRiscZeroVerifier.sol";
import {L1SigGate, IL1SigVault} from "../src/L1SigGate.sol";
import {DemoUSDC} from "./DemoUSDC.sol";

/// The selector-bearing part of RISC Zero's `RiscZeroGroth16Verifier` (risc0-ethereum v3.1.0).
interface IL1SigGroth16Selector {
    function SELECTOR() external view returns (bytes4);
}

/// v8 on Sepolia (chain 11155111): the accredited-committee route (`docs/SEQSIG-ACCREDITED.md`).
///
/// Deploys an `L1SigGate` in front of RISC Zero's BARE `RiscZeroGroth16Verifier` 3.1.0 (selector
/// 0xe71e6620), bound to the vault created right after it (its predicted CREATE address), and that
/// merged `BridgeVault` (timelocked admin + wind-down) with the gate as its verifier. An update counts
/// only once the gate has seen a quorum of the channel's accredited committee sign the LEZ block it
/// ends at and the contest window has passed; releases and reclaims go straight to RISC Zero's
/// verifier through the gate. Denominations, caps, fees and the relay menu are `SepoliaV4.s.sol`'s.
///
/// Env (every id is an INPUT: no defaults):
///   SEPOLIA_PK          deployer key (never printed); must be DEPLOYER below (admin, freezer, fee recipient)
///   RISC0_VERIFIER      optional: the bare Groth16 verifier (default 0x8c91…aB3b, 3.1.0); SELECTOR() 0xe71e6620
///   COMMITTEE_JSON      the TEXT of the node's `GET /channel/<CHANNEL_ID>` answer (format of
///                       lez-bridge/l1sig/testdata/node-answers-0404/channel.json): `accredited_keys` (the
///                       genesis committee, in the node's order), `configuration_threshold`, `config_tip_hash`
///   CHANNEL_ID          the LEZ channel id on L1 (`lez-bridge chain-id`); also the vault's lezChainId
///   ZONE_ID             the bridge's root-source id (`lez-bridge source-id`)
///   PROGRAM_ID          the v8 LEZ bridge program id
///   ERA                 the L1 fork digest the committee signs under (`GET /chain/fork`), not zero
///   CHECKPOINT_MSG, CHECKPOINT_TIP_ID, CHECKPOINT_TIP_HASH
///                       the genesis checkpoint: the MsgId of the post that carried the vault's genesis G2
///                       tip block, and that block (id, hash)
///   UPDATE_IMAGE_ID     outbound_guest_l1sig (journal-v2) image id
///   AUX_IMAGE_ID        l1sig_aux_guest image id
///   RELEASE_IMAGE_ID    G3 release guest image id
///   RECLAIM_IMAGE_ID    reclaim guest image id
///   INITIAL_G2_STATE    `outbound_host genesis` G2_STATE= for the v8 bridge, not zero
///   MIN_QUORUM          the floor a rotated committee's threshold must keep (>= 2)
///   L1_FINALITY_BOUND_SECONDS, CONTEST_WINDOW_SECONDS
///                       stated decisions: bound >= 1 hour, window >= bound + 6 hours (the gate's floors)
///   MIN_RELEASE_DELAY_SECONDS, RELEASE_DELAY_SECONDS
///                       stated decisions, as SepoliaV4 (plan 2026-12-20: 3600 / 3600)
///   REUSE_USDC          optional: an existing DemoUSDC minted by DEPLOYER
///   EXPECTED_GATE, EXPECTED_VAULT, EXPECTED_CFG_ID   optional: what the simulation predicted
/// adminDelay is 1 hour (the owner, 2026-12-20).
///
///   forge script script/L1SigDeploy.s.sol --rpc-url <sepolia>                  # simulate
///   ... --broadcast --slow --gas-estimate-multiplier 1000 --with-gas-price <cap> --priority-gas-price <tip>
///   ... --sig "configure()"  with VAULT, USDC, RELEASE_DELAY_SECONDS set (registry, menus, caps, delay)
contract L1SigDeploy is Script {
    address constant DEPLOYER = 0x37a46E7334Dd061E0C7E2298247EE9278d0d321F;
    uint256 constant SEPOLIA = 11155111;
    address constant RISC0_GROTH16_V3_1 = 0x8c915b5071206C6E328BC18529586c513408aB3b;
    bytes4 constant SELECTOR_V3_1 = 0xe71e6620;
    bytes4 constant SELECTOR_V3_0 = 0x73c457ba; // vulnerable (GHSA-g6qg-9j8p-7j87)
    /// The update image id before the V2 journal (L1SIG1): a vault pinned to it could never wind down.
    bytes32 constant OLD_UPDATE_IMAGE_ID = 0x025b461386c91f89efcad2e5596f06e12c782566b708965451889d31289cd711;
    uint64 constant MAX_DELAY = 30 days;
    uint64 constant CAP_WINDOW = 1 days;
    uint64 public constant ADMIN_DELAY = 1 hours;

    string constant BANNER =
        "v8: updates need a quorum of the channel's accredited committee + the contest window; proofs checked by RISC Zero's Groth16 verifier 3.1.0. TESTNET.";

    struct VaultParams {
        bytes32 updateImageId;
        bytes32 releaseImageId;
        bytes32 reclaimImageId;
        bytes32 lezChainId;
        bytes32 zoneId;
        bytes32 programId;
        bytes32 initialG2State;
        uint64 minReleaseDelay;
        uint64 releaseDelay;
        address reuseUsdc;
    }

    /// `gate.vault` is ignored on input: deploy() binds the gate to the vault's predicted address.
    struct Params {
        L1SigGate.Config gate;
        VaultParams vault;
    }

    /// Virtual only so the test harness can use a public test key (test/L1SigDeployScript.t.sol).
    function _deployer() internal view virtual returns (address) {
        return DEPLOYER;
    }

    function _pk() internal view returns (uint256 pk) {
        pk = vm.envUint("SEPOLIA_PK");
        require(vm.addr(pk) == _deployer(), "SEPOLIA_PK is not the expected deployer");
    }

    /// The genesis committee from the node's channel answer: keys (hex, with or without 0x), threshold
    /// and config tip. Order is kept: the gate hashes the keys in this order.
    function committeeFromJson(string memory json)
        public
        pure
        returns (bytes32[] memory keys, uint16 threshold, bytes32 configTip)
    {
        string[] memory ks = vm.parseJsonStringArray(json, ".accredited_keys");
        keys = new bytes32[](ks.length);
        for (uint256 i; i < ks.length; ++i) {
            keys[i] = _hex32(ks[i]);
        }
        uint256 t = vm.parseJsonUint(json, ".configuration_threshold");
        require(t > 0 && t <= type(uint16).max, "COMMITTEE_JSON: configuration_threshold");
        threshold = uint16(t);
        configTip = _hex32(vm.parseJsonString(json, ".config_tip_hash"));
    }

    function _hex32(string memory s) internal pure returns (bytes32) {
        bytes memory b = bytes(s);
        bool prefixed = b.length >= 2 && b[0] == "0" && (b[1] == "x" || b[1] == "X");
        require(b.length == (prefixed ? 66 : 64), "COMMITTEE_JSON: a value is not 32 bytes of hex");
        return vm.parseBytes32(prefixed ? s : string.concat("0x", s));
    }

    function params() public view returns (Params memory p) {
        (bytes32[] memory keys, uint16 threshold, bytes32 configTip) = committeeFromJson(vm.envString("COMMITTEE_JSON"));
        bytes32 channel = vm.envBytes32("CHANNEL_ID");
        bytes32 zone = vm.envBytes32("ZONE_ID");
        bytes32 program = vm.envBytes32("PROGRAM_ID");
        bytes32 updateId = vm.envBytes32("UPDATE_IMAGE_ID");
        bytes32 releaseId = vm.envBytes32("RELEASE_IMAGE_ID");
        bytes32 reclaimId = vm.envBytes32("RECLAIM_IMAGE_ID");
        p.gate = L1SigGate.Config({
            verifier: IRiscZeroVerifier(vm.envOr("RISC0_VERIFIER", RISC0_GROTH16_V3_1)),
            vault: IL1SigVault(address(0)),
            channelId: channel,
            zoneId: zone,
            programId: program,
            updateImageId: updateId,
            auxImageId: vm.envBytes32("AUX_IMAGE_ID"),
            releaseImageId: releaseId,
            reclaimImageId: reclaimId,
            era: vm.envBytes32("ERA"),
            configTip: configTip,
            threshold: threshold,
            keys: keys,
            checkpointMsg: vm.envBytes32("CHECKPOINT_MSG"),
            checkpointTipId: uint64(vm.envUint("CHECKPOINT_TIP_ID")),
            checkpointTipHash: vm.envBytes32("CHECKPOINT_TIP_HASH"),
            minQuorum: vm.envUint("MIN_QUORUM"),
            contestWindow: _secondsEnv("CONTEST_WINDOW_SECONDS"),
            l1FinalityBound: _secondsEnv("L1_FINALITY_BOUND_SECONDS"),
            testOnlyShortWindow: false
        });
        p.vault = VaultParams({
            updateImageId: updateId,
            releaseImageId: releaseId,
            reclaimImageId: reclaimId,
            lezChainId: channel,
            zoneId: zone,
            programId: program,
            initialG2State: vm.envBytes32("INITIAL_G2_STATE"),
            minReleaseDelay: _secondsEnv("MIN_RELEASE_DELAY_SECONDS"),
            releaseDelay: _secondsEnv("RELEASE_DELAY_SECONDS"),
            reuseUsdc: vm.envOr("REUSE_USDC", address(0))
        });
    }

    /// A required duration in seconds: no default, so the value is always a stated decision.
    function _secondsEnv(string memory name) internal view returns (uint64) {
        uint256 s = vm.envUint(name);
        require(s <= MAX_DELAY, string.concat(name, " above 30 days (seconds, not milliseconds?)"));
        return uint64(s);
    }

    /// Refuses, before anything is deployed, every input that would strand the vault, weaken it, or
    /// leave the gate and the vault disagreeing on what they check.
    function check(Params memory p) public view {
        L1SigGate.Config memory g = p.gate;
        VaultParams memory v = p.vault;
        address r0 = address(g.verifier);
        require(r0.code.length > 0, "RISC0_VERIFIER has no code");
        bytes4 sel = IL1SigGroth16Selector(r0).SELECTOR();
        require(sel != SELECTOR_V3_0, "RISC0_VERIFIER is the 3.0.0 verifier (GHSA-g6qg-9j8p-7j87)");
        require(sel == SELECTOR_V3_1, "RISC0_VERIFIER selector is not 0xe71e6620 (3.1.0)");

        // The gate checks updates under its ids and passes releases and reclaims to RISC Zero; the vault
        // asks for them under its own. Any difference strands the vault (UnknownImage / never final).
        require(g.updateImageId == v.updateImageId, "gate UPDATE_IMAGE_ID != vault updateImageId");
        require(g.releaseImageId == v.releaseImageId, "gate RELEASE_IMAGE_ID != vault releaseImageId");
        require(g.reclaimImageId == v.reclaimImageId, "gate RECLAIM_IMAGE_ID != vault reclaimImageId");
        // CFG_ID binds both to one (chain, vault, channel, zone, program).
        require(g.channelId == v.lezChainId, "gate channelId != vault lezChainId");
        require(g.zoneId == v.zoneId, "gate zoneId != vault zoneId");
        require(g.programId == v.programId, "gate programId != vault programId");

        require(g.updateImageId != bytes32(0), "UPDATE_IMAGE_ID is zero");
        require(g.updateImageId != OLD_UPDATE_IMAGE_ID, "UPDATE_IMAGE_ID is the pre-V2-journal image");
        require(g.auxImageId != bytes32(0), "AUX_IMAGE_ID is zero");
        require(g.releaseImageId != bytes32(0), "RELEASE_IMAGE_ID is zero");
        require(g.reclaimImageId != bytes32(0), "RECLAIM_IMAGE_ID is zero");
        require(
            g.updateImageId != g.auxImageId && g.updateImageId != g.releaseImageId && g.updateImageId != g.reclaimImageId
                && g.auxImageId != g.releaseImageId && g.auxImageId != g.reclaimImageId
                && g.releaseImageId != g.reclaimImageId,
            "two image ids are equal"
        );
        require(g.channelId != bytes32(0), "CHANNEL_ID is zero");
        require(g.zoneId != bytes32(0), "ZONE_ID is zero");
        require(g.programId != bytes32(0), "PROGRAM_ID is zero");
        require(g.era != bytes32(0), "ERA is zero (LEZ 0.4 signs under the L1 fork digest)");
        require(g.configTip != bytes32(0), "COMMITTEE_JSON: config_tip_hash is zero");
        require(g.checkpointMsg != bytes32(0), "CHECKPOINT_MSG is zero");
        require(g.checkpointTipId != 0, "CHECKPOINT_TIP_ID is zero");
        require(g.checkpointTipHash != bytes32(0), "CHECKPOINT_TIP_HASH is zero");
        require(!g.testOnlyShortWindow, "testOnlyShortWindow on a real deploy");
        require(g.minQuorum >= 2, "MIN_QUORUM below 2");
        require(g.keys.length > 0, "COMMITTEE_JSON: no accredited_keys");
        require(
            g.threshold >= g.minQuorum && 2 * uint256(g.threshold) > g.keys.length,
            "committee threshold below MIN_QUORUM or not a majority"
        );
        require(g.l1FinalityBound >= 1 hours, "L1_FINALITY_BOUND_SECONDS below 1 hour");
        require(
            uint256(g.contestWindow) >= uint256(g.l1FinalityBound) + 6 hours,
            "CONTEST_WINDOW_SECONDS below L1_FINALITY_BOUND_SECONDS + 6 hours"
        );

        // The G2 guest's prevState is SHA256(tag | state), never zero (v3's mistake).
        require(v.initialG2State != bytes32(0), "INITIAL_G2_STATE is zero");
        require(v.releaseDelay >= v.minReleaseDelay, "RELEASE_DELAY_SECONDS < MIN_RELEASE_DELAY_SECONDS");
        require(v.minReleaseDelay <= MAX_DELAY && v.releaseDelay <= MAX_DELAY, "delay above 30 days");
        if (v.reuseUsdc != address(0)) {
            require(v.reuseUsdc.code.length > 0 && DemoUSDC(v.reuseUsdc).minter() == _deployer(), "REUSE_USDC");
        }
    }

    function _printDecisions(Params memory p) internal pure {
        console.log("==================================================================");
        console.log("COMMITTEE: %s keys, threshold %s, MIN_QUORUM %s", p.gate.keys.length, uint256(p.gate.threshold), p.gate.minQuorum);
        console.log("L1_FINALITY_BOUND=%s s CONTEST_WINDOW=%s s", uint256(p.gate.l1FinalityBound), uint256(p.gate.contestWindow));
        console.log("MIN_RELEASE_DELAY=%s s RELEASE_DELAY=%s s ADMIN_DELAY=%s s", uint256(p.vault.minReleaseDelay), uint256(p.vault.releaseDelay), uint256(ADMIN_DELAY));
        console.log("==================================================================");
    }

    function run() external {
        require(block.chainid == SEPOLIA, "not Sepolia");
        console.log(BANNER);
        uint256 pk = _pk();
        Params memory p = params();
        _printDecisions(p);
        (L1SigGate g, BridgeVault v, DemoUSDC usdc) = deploy(pk, p);

        address wantGate = vm.envOr("EXPECTED_GATE", address(0));
        if (wantGate != address(0)) require(address(g) == wantGate, "gate address differs from EXPECTED_GATE");
        address wantVault = vm.envOr("EXPECTED_VAULT", address(0));
        if (wantVault != address(0)) require(address(v) == wantVault, "vault address differs from EXPECTED_VAULT");
        bytes32 wantCfg = vm.envOr("EXPECTED_CFG_ID", bytes32(0));
        if (wantCfg != bytes32(0)) require(v.cfgId() == wantCfg, "cfgId differs from EXPECTED_CFG_ID");

        console.log("RISC0_VERIFIER=%s (bare RiscZeroGroth16Verifier, selector 0xe71e6620)", address(g.VERIFIER()));
        console.log("GATE=%s (L1SigGate; the vault's verifier)", address(g));
        console.log("VAULT=%s", address(v));
        console.log("USDC=%s", address(usdc));
        console.log("CFG_ID=%s", vm.toString(v.cfgId()));
        console.log("COMMITTEE_HASH=%s", vm.toString(g.committeeHash()));
        console.log("PROGRAM_ID=%s", vm.toString(v.programId()));
        console.log("UPDATE_IMAGE_ID=%s", vm.toString(v.updateImageId()));
        console.log("RELEASE_IMAGE_ID=%s", vm.toString(v.releaseImageId()));
        console.log("RECLAIM_IMAGE_ID=%s", vm.toString(v.reclaimImageId()));
        console.log("AUX_IMAGE_ID=%s", vm.toString(g.AUX_IMAGE_ID()));
        console.log("G2_STATE=%s (the first update's prevState)", vm.toString(v.g2State()));
    }

    /// Creates the DemoUSDC (unless reused), the gate and the vault from `pk`, and checks every value.
    function deploy(uint256 pk, Params memory p) public returns (L1SigGate g, BridgeVault v, DemoUSDC usdc) {
        require(block.chainid == SEPOLIA, "not Sepolia");
        check(p);
        address me = _deployer();
        require(vm.addr(pk) == me, "key is not the expected deployer");
        VaultParams memory vp = p.vault;
        vm.startBroadcast(pk);
        usdc = vp.reuseUsdc != address(0) ? DemoUSDC(vp.reuseUsdc) : new DemoUSDC();
        // The gate is bound to the vault and the vault's verifier is the gate: deploy the gate with the
        // vault's predicted address (the next CREATE after the gate), then the vault.
        address predicted = vm.computeCreateAddress(me, vm.getNonce(me) + 1);
        L1SigGate.Config memory c = p.gate;
        c.vault = IL1SigVault(predicted);
        g = new L1SigGate(c);
        v = new BridgeVault(
            IRiscZeroVerifier(address(g)),
            vp.updateImageId,
            vp.releaseImageId,
            vp.reclaimImageId,
            vp.lezChainId,
            vp.zoneId,
            vp.programId,
            vp.initialG2State,
            vp.minReleaseDelay,
            me, // admin
            me, // freezer
            me, // fee recipient
            ADMIN_DELAY
        );
        vm.stopBroadcast();
        verify(g, v, p);
    }

    /// Every stored value of the pair against the inputs.
    function verify(L1SigGate g, BridgeVault v, Params memory p) public view {
        L1SigGate.Config memory c = p.gate;
        VaultParams memory vp = p.vault;
        address me = _deployer();
        require(address(g.VAULT()) == address(v), "gate is not bound to the vault");
        require(address(v.verifier()) == address(g), "vault verifier is not the gate");
        require(address(g.VERIFIER()) == address(c.verifier), "gate VERIFIER");
        require(g.CFG_ID() == v.cfgId(), "gate CFG_ID differs from the vault's");
        require(v.cfgId() == v.computeCfgId(SEPOLIA, address(v), vp.lezChainId, vp.zoneId, vp.programId), "cfgId");
        require(g.CHANNEL_ID() == c.channelId, "gate CHANNEL_ID");
        require(g.UPDATE_IMAGE_ID() == v.updateImageId(), "gate and vault update image ids differ");
        require(g.RELEASE_IMAGE_ID() == v.releaseImageId(), "gate and vault release image ids differ");
        require(g.RECLAIM_IMAGE_ID() == v.reclaimImageId(), "gate and vault reclaim image ids differ");
        require(
            v.updateImageId() == vp.updateImageId && v.releaseImageId() == vp.releaseImageId
                && v.reclaimImageId() == vp.reclaimImageId && g.AUX_IMAGE_ID() == c.auxImageId,
            "image ids"
        );
        require(g.MIN_QUORUM() == c.minQuorum, "MIN_QUORUM");
        require(g.CONTEST_WINDOW() == c.contestWindow, "CONTEST_WINDOW");
        require(g.L1_FINALITY_BOUND() == c.l1FinalityBound, "L1_FINALITY_BOUND");
        require(!g.TEST_ONLY_SHORT_WINDOW(), "TEST_ONLY_SHORT_WINDOW");
        require(g.era() == c.era && g.prevEra() == c.era, "era");
        require(
            g.checkpointMsg() == c.checkpointMsg && g.checkpointTipId() == c.checkpointTipId
                && g.checkpointTipHash() == c.checkpointTipHash,
            "checkpoint"
        );
        require(g.configTip() == c.configTip && g.committeeThreshold() == c.threshold, "committee tip/threshold");
        require(keccak256(abi.encode(g.committeeKeys())) == keccak256(abi.encode(c.keys)), "committee keys");
        require(g.committeeHash() == g.committeeHashOf(c.configTip, c.threshold, c.keys), "committee hash");
        require(g.usable() && !g.halted(), "gate not usable");
        require(v.g2State() == vp.initialG2State, "g2State");
        require(v.minReleaseDelay() == vp.minReleaseDelay, "minReleaseDelay");
        require(v.adminDelay() == ADMIN_DELAY, "adminDelay");
        require(v.admin() == me && v.freezer() == me && v.feeRecipient() == me, "roles");
    }

    /// Registry, relay-fee menus, caps and the tokens' release delay: SepoliaV4's values. Re-runnable:
    /// tokens already registered are skipped.
    function configure() external {
        require(block.chainid == SEPOLIA, "not Sepolia");
        console.log(BANNER);
        BridgeVault v = BridgeVault(vm.envAddress("VAULT"));
        uint64 delay = _secondsEnv("RELEASE_DELAY_SECONDS");
        configureVault(_pk(), v, vm.envAddress("USDC"), delay);
    }

    function configureVault(uint256 pk, BridgeVault v, address usdc, uint64 releaseDelay) public {
        require(v.admin() == _deployer(), "not our vault");
        require(releaseDelay >= v.minReleaseDelay(), "RELEASE_DELAY_SECONDS < the vault's minReleaseDelay");
        require(address(L1SigGate(address(v.verifier())).VAULT()) == address(v), "not a v8 (L1SigGate) vault");

        // USDC: 100, 1,000, 10,000 (6 decimals); ETH: 0.01, 0.1, 1.
        uint256[] memory ud = new uint256[](3);
        ud[0] = 100e6;
        ud[1] = 1_000e6;
        ud[2] = 10_000e6;
        uint256[] memory ed = new uint256[](3);
        ed[0] = 0.01 ether;
        ed[1] = 0.1 ether;
        ed[2] = 1 ether;
        (bool uReg,,,,,,,,) = v.tokenConfig(usdc);
        (bool eReg,,,,,,,,) = v.tokenConfig(address(0));

        vm.startBroadcast(pk);
        if (!uReg) v.registerToken(usdc, 6, ud, new uint256[](3), new uint256[](3), releaseDelay);
        if (!eReg) v.registerToken(address(0), 18, ed, new uint256[](3), new uint256[](3), releaseDelay);
        // Relay-fee menus: 0.5% and 1% of each denomination.
        v.setRelayFeeMenu(usdc, _menu(ud));
        v.setRelayFeeMenu(address(0), _menu(ed));
        // Caps at the recommended floor (DESIGN.md §6.1a): 10x each token's largest denomination per day,
        // deposit and release. Raising them later is timelocked (adminDelay).
        v.setCaps(usdc, CAP_WINDOW, 100_000e6, 100_000e6);
        v.setCaps(address(0), CAP_WINDOW, 10 ether, 10 ether);
        // Global caps in USD with 6 decimals (USDC weight 1e18, ETH at $3000 = 3e9): the two floors together.
        v.setGlobalCaps(CAP_WINDOW, 130_000e6, 130_000e6);
        v.setCapWeight(usdc, 1e18);
        v.setCapWeight(address(0), 3e9);
        vm.stopBroadcast();
    }

    function _menu(uint256[] memory denoms) internal pure returns (uint256[][] memory m) {
        m = new uint256[][](denoms.length);
        for (uint256 i; i < denoms.length; ++i) {
            m[i] = new uint256[](2);
            m[i][0] = denoms[i] / 200; // 0.5%
            m[i][1] = denoms[i] / 100; // 1%
        }
    }
}
