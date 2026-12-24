// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.28;

import {Test} from "forge-std/Test.sol";
import {BridgeVault} from "../src/BridgeVault.sol";
import {IRiscZeroVerifier} from "../src/IRiscZeroVerifier.sol";
import {L1SigGate, IL1SigVault} from "../src/L1SigGate.sol";
import {L1SigDeploy} from "../script/L1SigDeploy.s.sol";
import {DemoUSDC} from "../script/DemoUSDC.sol";
import {MockGroth16Verifier} from "./mocks/Mocks.sol";

/// script/L1SigDeploy.s.sol with ONE change: the expected deployer is Anvil account 0 (a public test
/// key). Also used for the local rehearsal (ROUTE=l1sig) on an anvil started with --chain-id 11155111,
/// with a MockGroth16Verifier standing in ONLY for RISC Zero's Groth16 check:
///
///   SEPOLIA_PK=<anvil 0 key> RISC0_VERIFIER=<mock> COMMITTEE_JSON="$(cat channel.json)" CHANNEL_ID=... \
///   ... forge script test/L1SigDeployScript.t.sol:L1SigDeployHarness --rpc-url http://127.0.0.1:<anvil> --broadcast
contract L1SigDeployHarness is L1SigDeploy {
    function _deployer() internal view override returns (address) {
        return 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266;
    }
}

contract L1SigDeployScriptTest is Test {
    uint256 immutable ANVIL0_PK = vm.envUint("ANVIL_DEV_KEY_0");
    address constant ANVIL0 = 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266;
    uint256 constant SEPOLIA = 11155111;
    string constant CHANNEL_JSON = "../lez-bridge/l1sig/testdata/node-answers-0404/channel.json";

    // The public Logos testnet (LEZ 0.4.1): its channel, zone and fork digest (read 2026-12-20).
    bytes32 constant CHANNEL = 0x0404040404040404040404040404040404040404040404040404040404040404;
    bytes32 constant ZONE_ID = 0x52a0e23142834d7fd34215a14622015982d3c0b2e5c0252a74addf9bb6671bcb;
    bytes32 constant ERA = 0xc0ec1cf209079fa3a82ef0c86c0525c75594e14e7910328b8f9f78fb32996bbf;
    // The channel's committee as channel.json lists it (accredited_keys, configuration_threshold 4,
    // config_tip_hash), written out here so a parsing slip cannot pass unseen.
    bytes32 constant K0 = 0x09f5c8bf61074ea79f2d298c8e963c007c2c9b44ee1729f72cde59508a1f5f7e;
    bytes32 constant K1 = 0x431e4ff1430c3ceba013b00cf3e52e5b52d5bedb7b3f8576f0353cca7649fd3b;
    bytes32 constant K2 = 0x491422db53e9b3a2c3015915b3e334a7d0eaf8a9108872842daa3c4aa4e29506;
    bytes32 constant K3 = 0x6704e6c2a87c9eb1fc2a5af9af9df2850564d780a47e89141358f487e51c2489;
    bytes32 constant K4 = 0x84691d3d59b7b19347761d5da20eea151b26879734fa7155b683e95d07541245;
    bytes32 constant CONFIG_TIP = 0x64941f568912a87706f65b0d240d7500c70e9d6448843eee733562a2bd82662d;
    // Stand-ins: the plan passes the real values as inputs (none is a constant of the script).
    bytes32 constant UPDATE_ID = keccak256("test: l1sig update image id");
    bytes32 constant AUX_ID = keccak256("test: l1sig aux image id");
    bytes32 constant RELEASE_ID = keccak256("test: release image id");
    bytes32 constant RECLAIM_ID = keccak256("test: reclaim image id");
    bytes32 constant PROGRAM_ID = keccak256("test: v8 bridge program id");
    bytes32 constant G2_STATE0 = keccak256("test: G2 genesis state");
    bytes32 constant CP_MSG = keccak256("test: checkpoint msg");
    bytes32 constant CP_HASH = keccak256("test: checkpoint block hash");
    uint64 constant CP_ID = 24283;

    L1SigDeployHarness h;
    MockGroth16Verifier r0;

    function setUp() public {
        vm.chainId(SEPOLIA);
        vm.warp(1_766_000_000);
        h = new L1SigDeployHarness();
        r0 = new MockGroth16Verifier(0xe71e6620);
        vm.deal(ANVIL0, 10 ether);
    }

    /// The inputs as `params()` builds them (one value per env var, shared by gate and vault), with the
    /// committee read from the 0404 channel answer.
    function _p() internal view returns (L1SigDeploy.Params memory p) {
        (bytes32[] memory keys, uint16 t, bytes32 tip) = h.committeeFromJson(vm.readFile(CHANNEL_JSON));
        p.gate = L1SigGate.Config({
            verifier: r0,
            vault: IL1SigVault(address(0)),
            channelId: CHANNEL,
            zoneId: ZONE_ID,
            programId: PROGRAM_ID,
            updateImageId: UPDATE_ID,
            auxImageId: AUX_ID,
            releaseImageId: RELEASE_ID,
            reclaimImageId: RECLAIM_ID,
            era: ERA,
            configTip: tip,
            threshold: t,
            keys: keys,
            checkpointMsg: CP_MSG,
            checkpointTipId: CP_ID,
            checkpointTipHash: CP_HASH,
            minQuorum: 3,
            contestWindow: 7 hours,
            l1FinalityBound: 1 hours,
            testOnlyShortWindow: false
        });
        p.vault = L1SigDeploy.VaultParams({
            updateImageId: UPDATE_ID,
            releaseImageId: RELEASE_ID,
            reclaimImageId: RECLAIM_ID,
            lezChainId: CHANNEL,
            zoneId: ZONE_ID,
            programId: PROGRAM_ID,
            initialG2State: G2_STATE0,
            minReleaseDelay: 1 hours,
            releaseDelay: 1 hours,
            reuseUsdc: address(0)
        });
    }

    function test_CommitteeFromChannelJson() public view {
        (bytes32[] memory keys, uint16 t, bytes32 tip) = h.committeeFromJson(vm.readFile(CHANNEL_JSON));
        assertEq(keys.length, 5);
        assertEq(keys[0], K0);
        assertEq(keys[1], K1);
        assertEq(keys[2], K2);
        assertEq(keys[3], K3);
        assertEq(keys[4], K4);
        assertEq(t, 4);
        assertEq(tip, CONFIG_TIP);
        // 0x-prefixed values read the same.
        (bytes32[] memory k2, uint16 t2, bytes32 tip2) = h.committeeFromJson(
            string.concat(
                '{"accredited_keys":["', vm.toString(K0), '"],"configuration_threshold":1,"config_tip_hash":"',
                vm.toString(CONFIG_TIP), '"}'
            )
        );
        assertEq(k2.length, 1);
        assertEq(k2[0], K0);
        assertEq(t2, 1);
        assertEq(tip2, CONFIG_TIP);
    }

    function test_CommitteeJsonRefusesShortKey() public {
        vm.expectRevert(bytes("COMMITTEE_JSON: a value is not 32 bytes of hex"));
        h.committeeFromJson('{"accredited_keys":["09f5c8bf"],"configuration_threshold":1,"config_tip_hash":"00"}');
    }

    /// Deploy with the 0404 committee and check every stored value, then configure and check the
    /// token settings are SepoliaV4's.
    function test_DeployWith0404CommitteeStoresEveryValue() public {
        uint256 n0 = vm.getNonce(ANVIL0);
        (L1SigGate g, BridgeVault v, DemoUSDC usdc) = h.deploy(ANVIL0_PK, _p());
        assertEq(vm.getNonce(ANVIL0), n0 + 3, "DemoUSDC, gate, vault");
        assertEq(usdc.minter(), ANVIL0);

        // Gate
        assertEq(address(g.VERIFIER()), address(r0));
        assertEq(address(g.VAULT()), address(v));
        assertEq(g.CHANNEL_ID(), CHANNEL);
        assertEq(g.CFG_ID(), v.cfgId());
        assertEq(g.UPDATE_IMAGE_ID(), UPDATE_ID);
        assertEq(g.AUX_IMAGE_ID(), AUX_ID);
        assertEq(g.RELEASE_IMAGE_ID(), RELEASE_ID);
        assertEq(g.RECLAIM_IMAGE_ID(), RECLAIM_ID);
        assertEq(g.MIN_QUORUM(), 3);
        assertEq(g.CONTEST_WINDOW(), 7 hours);
        assertEq(g.L1_FINALITY_BOUND(), 1 hours);
        assertFalse(g.TEST_ONLY_SHORT_WINDOW());
        assertEq(g.era(), ERA);
        assertEq(g.prevEra(), ERA);
        assertEq(g.checkpointMsg(), CP_MSG);
        assertEq(g.checkpointTipId(), CP_ID);
        assertEq(g.checkpointTipHash(), CP_HASH);
        assertEq(g.configTip(), CONFIG_TIP);
        assertEq(g.committeeThreshold(), 4);
        bytes32[] memory keys = g.committeeKeys();
        assertEq(keys.length, 5);
        assertEq(keys[0], K0);
        assertEq(keys[1], K1);
        assertEq(keys[2], K2);
        assertEq(keys[3], K3);
        assertEq(keys[4], K4);
        assertEq(g.committeeHash(), g.committeeHashOf(CONFIG_TIP, 4, keys));
        assertTrue(g.usable());
        assertFalse(g.halted());
        assertEq(g.epoch(), 0);

        // Vault
        assertEq(address(v.verifier()), address(g));
        assertEq(v.updateImageId(), UPDATE_ID);
        assertEq(v.releaseImageId(), RELEASE_ID);
        assertEq(v.reclaimImageId(), RECLAIM_ID);
        assertEq(v.programId(), PROGRAM_ID);
        assertEq(v.cfgId(), v.computeCfgId(SEPOLIA, address(v), CHANNEL, ZONE_ID, PROGRAM_ID));
        assertEq(v.g2State(), G2_STATE0);
        assertEq(v.minReleaseDelay(), 1 hours);
        assertEq(v.adminDelay(), 1 hours);
        assertEq(v.admin(), ANVIL0);
        assertEq(v.freezer(), ANVIL0);
        assertEq(v.feeRecipient(), ANVIL0);
        assertEq(v.finalState(), bytes32(0));
        assertEq(v.windDownAt(), 0);

        // SepoliaV4's token settings.
        h.configureVault(ANVIL0_PK, v, address(usdc), 1 hours);
        _checkToken(v, address(usdc), 6, [uint256(100e6), 1_000e6, 10_000e6], 100_000e6);
        _checkToken(v, address(0), 18, [uint256(0.01 ether), 0.1 ether, 1 ether], 10 ether);
        (uint64 gw, uint256 gdc, uint256 grc,,) = v.globalCapState();
        assertEq(gw, 1 days);
        assertEq(gdc, 130_000e6);
        assertEq(grc, 130_000e6);
        assertEq(v.capWeight(address(usdc)), 1e18);
        assertEq(v.capWeight(address(0)), 3e9);
        h.configureVault(ANVIL0_PK, v, address(usdc), 1 hours); // re-runnable
    }

    function _checkToken(BridgeVault v, address token, uint8 dec, uint256[3] memory want, uint256 cap) internal view {
        (bool reg, bool df, bool rf, uint8 d, uint64 delay, uint256[] memory denoms, uint256[] memory dfee, uint256[] memory wfee,) =
            v.tokenConfig(token);
        assertTrue(reg);
        assertFalse(df);
        assertFalse(rf);
        assertEq(d, dec);
        assertEq(delay, 1 hours);
        assertEq(denoms.length, 3);
        for (uint32 i; i < 3; ++i) {
            assertEq(denoms[i], want[i]);
            assertEq(dfee[i], 0);
            assertEq(wfee[i], 0);
            uint256[] memory menu = v.relayFeeMenu(token, i);
            assertEq(menu.length, 2);
            assertEq(menu[0], want[i] / 200);
            assertEq(menu[1], want[i] / 100);
        }
        (uint64 w, uint256 dc, uint256 rc,,) = v.capState(token);
        assertEq(w, 1 days);
        assertEq(dc, cap);
        assertEq(rc, cap);
    }

    function _expectDeployRevert(L1SigDeploy.Params memory p, string memory why) internal {
        vm.expectRevert(bytes(why));
        h.deploy(ANVIL0_PK, p);
    }

    /// The gate and the vault must ask for the same image ids, refused before anything is deployed
    /// (check() runs before the broadcast; the nonce does not move).
    function test_RefusesUpdateImageMismatch() public {
        L1SigDeploy.Params memory p = _p();
        p.vault.updateImageId = keccak256("other update image");
        uint256 n0 = vm.getNonce(ANVIL0);
        _expectDeployRevert(p, "gate UPDATE_IMAGE_ID != vault updateImageId");
        assertEq(vm.getNonce(ANVIL0), n0);
    }

    function test_RefusesReleaseImageMismatch() public {
        L1SigDeploy.Params memory p = _p();
        p.vault.releaseImageId = keccak256("other release image");
        uint256 n0 = vm.getNonce(ANVIL0);
        _expectDeployRevert(p, "gate RELEASE_IMAGE_ID != vault releaseImageId");
        assertEq(vm.getNonce(ANVIL0), n0);
    }

    function test_RefusesReclaimImageMismatch() public {
        L1SigDeploy.Params memory p = _p();
        p.vault.reclaimImageId = keccak256("other reclaim image");
        uint256 n0 = vm.getNonce(ANVIL0);
        _expectDeployRevert(p, "gate RECLAIM_IMAGE_ID != vault reclaimImageId");
        assertEq(vm.getNonce(ANVIL0), n0);
    }

    function test_RefusesBindingMismatch() public {
        L1SigDeploy.Params memory p = _p();
        p.vault.lezChainId = keccak256("other chain");
        _expectDeployRevert(p, "gate channelId != vault lezChainId");
        p = _p();
        p.vault.zoneId = keccak256("other zone");
        _expectDeployRevert(p, "gate zoneId != vault zoneId");
        p = _p();
        p.vault.programId = keccak256("other program");
        _expectDeployRevert(p, "gate programId != vault programId");
    }

    function test_Refusals() public {
        L1SigDeploy.Params memory p = _p();
        p.gate.updateImageId = 0;
        p.vault.updateImageId = 0;
        _expectDeployRevert(p, "UPDATE_IMAGE_ID is zero");
        p = _p();
        p.gate.updateImageId = 0x025b461386c91f89efcad2e5596f06e12c782566b708965451889d31289cd711;
        p.vault.updateImageId = p.gate.updateImageId;
        _expectDeployRevert(p, "UPDATE_IMAGE_ID is the pre-V2-journal image");
        p = _p();
        p.gate.auxImageId = 0;
        _expectDeployRevert(p, "AUX_IMAGE_ID is zero");
        p = _p();
        p.gate.reclaimImageId = 0;
        p.vault.reclaimImageId = 0;
        _expectDeployRevert(p, "RECLAIM_IMAGE_ID is zero");
        p = _p();
        p.gate.auxImageId = RELEASE_ID;
        _expectDeployRevert(p, "two image ids are equal");
        p = _p();
        p.gate.era = 0;
        _expectDeployRevert(p, "ERA is zero (LEZ 0.4 signs under the L1 fork digest)");
        p = _p();
        p.gate.checkpointMsg = 0;
        _expectDeployRevert(p, "CHECKPOINT_MSG is zero");
        p = _p();
        p.gate.checkpointTipId = 0;
        _expectDeployRevert(p, "CHECKPOINT_TIP_ID is zero");
        p = _p();
        p.gate.testOnlyShortWindow = true;
        _expectDeployRevert(p, "testOnlyShortWindow on a real deploy");
        p = _p();
        p.gate.minQuorum = 5;
        _expectDeployRevert(p, "committee threshold below MIN_QUORUM or not a majority");
        p = _p();
        p.gate.l1FinalityBound = 1 hours - 1;
        _expectDeployRevert(p, "L1_FINALITY_BOUND_SECONDS below 1 hour");
        p = _p();
        p.gate.contestWindow = 7 hours - 1;
        _expectDeployRevert(p, "CONTEST_WINDOW_SECONDS below L1_FINALITY_BOUND_SECONDS + 6 hours");
        p = _p();
        p.vault.initialG2State = 0;
        _expectDeployRevert(p, "INITIAL_G2_STATE is zero");
        p = _p();
        p.vault.minReleaseDelay = 2 hours;
        _expectDeployRevert(p, "RELEASE_DELAY_SECONDS < MIN_RELEASE_DELAY_SECONDS");
        p = _p();
        p.gate.verifier = IRiscZeroVerifier(address(0xDEAD));
        _expectDeployRevert(p, "RISC0_VERIFIER has no code");
        p = _p();
        p.gate.verifier = new MockGroth16Verifier(0x73c457ba);
        _expectDeployRevert(p, "RISC0_VERIFIER is the 3.0.0 verifier (GHSA-g6qg-9j8p-7j87)");
        p = _p();
        p.vault.reuseUsdc = address(0xDEAD);
        _expectDeployRevert(p, "REUSE_USDC");
        vm.chainId(1);
        _expectDeployRevert(_p(), "not Sepolia");
    }

    /// configure() refuses a vault whose verifier is not an L1SigGate bound to it.
    function test_ConfigureRefusesOtherVaults() public {
        (, BridgeVault v, DemoUSDC usdc) = h.deploy(ANVIL0_PK, _p());
        BridgeVault plain = new BridgeVault(
            r0, UPDATE_ID, RELEASE_ID, RECLAIM_ID, CHANNEL, ZONE_ID, PROGRAM_ID, G2_STATE0, 0, ANVIL0, ANVIL0, ANVIL0, 1 hours
        );
        vm.expectRevert();
        h.configureVault(ANVIL0_PK, plain, address(usdc), 1 hours);
        h.configureVault(ANVIL0_PK, v, address(usdc), 1 hours);
    }
}
