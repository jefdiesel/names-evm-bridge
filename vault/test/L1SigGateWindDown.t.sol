// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.28;

import {Test} from "forge-std/Test.sol";
import {BridgeVault} from "../src/BridgeVault.sol";
import {IRiscZeroVerifier} from "../src/IRiscZeroVerifier.sol";
import {L1SigGate, IL1SigVault} from "../src/L1SigGate.sol";
import {MockVerifier, TestToken} from "./mocks/Mocks.sol";
import {L1SigV2Vector as V} from "./fixtures/L1SigV2Vector.sol";

/// End-to-end wind-down and reclaim flow through `L1SigGate` on the merged `BridgeVault`:
/// every V2 (and V1 comparison) update journal comes verbatim from Rust's
/// `outbound_core::journal::UpdateJournal::abi_encode` (`test/fixtures/L1SigV2Vector.sol`).
contract L1SigGateWindDownTest is Test {
    bytes32 constant UPDATE_ID = keccak256("test: l1sig v2 update image");
    bytes32 constant AUX_ID = keccak256("test: l1sig aux image");
    bytes32 constant RELEASE_ID = keccak256("test: release image");
    bytes32 constant RECLAIM_ID = keccak256("test: reclaim image");
    bytes32 constant ERA = keccak256("test: fork digest");
    bytes32 constant CFG0 = keccak256("test: genesis config tip");
    bytes32 constant CP0 = keccak256("test: genesis checkpoint msg");
    uint64 constant TIP0 = 100;
    bytes32 constant TIP0_HASH = keccak256("test: LEZ block 100");
    uint16 constant T = 3;
    uint64 constant BOUND = 18 hours;
    uint64 constant WINDOW = 24 hours;
    uint256 constant COUNTED = 1 << 16;
    uint256 constant TS = 1_800_000_000_000;

    MockVerifier mv;
    L1SigGate gate;
    BridgeVault v;
    bytes32[] keys;
    address admin = makeAddr("admin");
    address anyone = makeAddr("anyone");
    bytes32 depRoot;

    function _keys() internal pure returns (bytes32[] memory k) {
        k = new bytes32[](4);
        for (uint256 i; i < 4; ++i) k[i] = keccak256(abi.encode("l1sig winddown key", i)) >> 8;
    }

    function setUp() public {
        vm.chainId(V.EVM_CHAIN_ID);
        vm.warp(TS / 1000 + 3 days);
        mv = new MockVerifier();
        keys = _keys();
        gate = new L1SigGate(
            L1SigGate.Config({
                verifier: mv,
                vault: IL1SigVault(V.VAULT),
                channelId: V.CHANNEL_ID,
                zoneId: V.ZONE_ID,
                programId: V.PROGRAM_ID,
                updateImageId: UPDATE_ID,
                auxImageId: AUX_ID,
                releaseImageId: RELEASE_ID,
                reclaimImageId: RECLAIM_ID,
                era: ERA,
                configTip: CFG0,
                threshold: T,
                keys: keys,
                checkpointMsg: CP0,
                checkpointTipId: TIP0,
                checkpointTipHash: TIP0_HASH,
                minQuorum: 2,
                contestWindow: WINDOW,
                l1FinalityBound: BOUND,
                testOnlyShortWindow: false
            })
        );
        bytes memory args = abi.encode(
            address(gate),
            UPDATE_ID,
            RELEASE_ID,
            RECLAIM_ID,
            V.CHANNEL_ID,
            V.ZONE_ID,
            V.PROGRAM_ID,
            V.STATE_0,
            uint64(0),
            admin,
            admin,
            admin,
            uint64(1 hours)
        );
        deployCodeTo("BridgeVault.sol:BridgeVault", args, V.VAULT);
        v = BridgeVault(V.VAULT);
        assertEq(v.cfgId(), V.CFG_ID, "Rust and Solidity cfgId must agree");
        assertEq(gate.CFG_ID(), V.CFG_ID, "gate CFG_ID must equal vault cfgId");

        vm.etch(V.USDC, address(new TestToken("USDC", 6)).code);
        uint256[] memory d = new uint256[](1);
        d[0] = 100e6;
        uint256[] memory z = new uint256[](1);
        vm.prank(admin);
        v.registerToken(V.USDC, 6, d, z, z, 0);

        TestToken(V.USDC).mint(address(this), 500e6);
        TestToken(V.USDC).approve(V.VAULT, type(uint256).max);
        for (uint256 i; i < 3; ++i) {
            v.deposit(V.USDC, 0, keccak256(abi.encode("dep", i)));
        }
        depRoot = v.depositRoot();
    }

    function runHashMem(L1SigGate.RunPost[] calldata run) external view returns (bytes32) {
        return gate.runHashOf(run);
    }

    function _run(uint256 signers, uint256 blockId) internal pure returns (L1SigGate.RunPost[] memory r) {
        uint256 c;
        for (uint256 i; i < 64; ++i) if (signers & (1 << i) != 0) ++c;
        r = new L1SigGate.RunPost[](c + 1);
        r[0] = L1SigGate.RunPost(0, keccak256(abi.encode("prefix", blockId)));
        uint256 k = 1;
        for (uint256 i; i < 64; ++i) {
            if (signers & (1 << i) != 0) {
                r[k++] = L1SigGate.RunPost(i | COUNTED, keccak256(abi.encode("post", blockId, i)));
            }
        }
    }

    function _wrap(bytes memory vj, uint256 blockId, bytes32 blockHash)
        internal
        view
        returns (bytes memory full, bytes memory seal, L1SigGate.RunPost[] memory run)
    {
        uint256 signers = 0x7; // keys 0, 1, 2 (threshold 3)
        run = _run(signers, blockId);
        L1SigGate.Tail memory t = L1SigGate.Tail({
            committee: gate.committeeHash(),
            threshold: gate.committeeThreshold(),
            size: gate.committeeKeys().length,
            signers: signers,
            runHash: this.runHashMem(run),
            channel: V.CHANNEL_ID,
            era: gate.era(),
            blockId: blockId,
            blockHash: blockHash,
            anchorMsgId: run[1].msgId,
            lastMsgId: run[run.length - 1].msgId,
            startParent: gate.checkpointMsg(),
            startTipId: gate.checkpointTipId(),
            startTipHash: gate.checkpointTipHash(),
            lastEra: gate.era(),
            lastEraSigners: signers,
            anchorTs: TS,
            minCountedTs: TS,
            runLength: run.length
        });
        full = bytes.concat(vj, abi.encode(t));
        seal = mv.sealFor(UPDATE_ID, sha256(full));
    }

    function _submitAndFinalize(bytes memory vj, uint256 blockId, bytes32 blockHash) internal {
        (bytes memory full, bytes memory seal, L1SigGate.RunPost[] memory run) = _wrap(vj, blockId, blockHash);
        vm.prank(anyone);
        gate.submit(full, seal, run);
        vm.expectRevert(L1SigGate.ContestWindowOpen.selector);
        gate.finalize(vj);
        vm.warp(block.timestamp + WINDOW);
        vm.prank(anyone);
        gate.finalize(vj);
    }

    function _reclaimSeal(bytes32 fs, bytes32 root, bytes32 nf, address recipient)
        internal
        view
        returns (bytes memory)
    {
        bytes32 digest = sha256(
            abi.encode(V.CFG_ID, root, fs, nf, V.USDC, uint256(100e6), recipient, address(0), uint256(0))
        );
        return mv.sealFor(RECLAIM_ID, digest);
    }

    /// Full accredited-route wind-down and reclaim lifecycle using Rust-encoded V1 & V2 journals:
    /// 1. Pre-windDown V2 stop journal is refused (`NotWoundDown`); normal V2 update advances the vault.
    /// 2. After `windDown()`: a V1 journal through the gate advances `g2State` but NEVER fixes `finalState`;
    ///    a V2 journal without `GLOBAL` also never fixes `finalState`.
    /// 3. The first V2 journal holding `GLOBAL` + `mintStoppedBlock` fixes `finalState` and `mintStoppedBlock`.
    /// 4. Post-final updates dropping `GLOBAL` (`MintNotStopped`) or adding claims (`ClaimsAfterMintStop`)
    ///    are refused; an honest backed exit with `GLOBAL` kept succeeds without moving `finalState`.
    /// 5. Reclaims for unclaimed deposits succeed through the gate, and over-reclaim / replay are refused.
    function test_WindDownFinalStateAndReclaimThroughGate() public {
        // 1a. Before windDown(), a V2 journal claiming mint stopped reverts NotWoundDown during submit simulation.
        {
            (bytes memory fullEarly, bytes memory sealEarly, L1SigGate.RunPost[] memory runEarly) =
                _wrap(V.JOURNAL_V2_EARLY_STOP, 110, keccak256("b110"));
            vm.prank(anyone);
            vm.expectRevert(BridgeVault.NotWoundDown.selector);
            gate.submit(fullEarly, sealEarly, runEarly);
        }

        // 1b. Normal V2 update through the gate advances the merged vault (1 USDC claim recorded).
        _submitAndFinalize(V.JOURNAL_V2_ADVANCE, 110, keccak256("b110"));
        assertEq(v.g2State(), V.STATE_1);
        assertEq(v.claimedValue(V.USDC), 100e6);
        assertEq(v.finalState(), bytes32(0));
        assertEq(v.mintStoppedBlock(), 0);

        // 2. Admin winds down the vault.
        vm.prank(admin);
        v.windDown();
        assertGt(v.windDownAt(), 0);
        assertEq(v.windDownState(), V.STATE_1);

        // Reclaim before finalState is fixed reverts NotFinal.
        address r0 = makeAddr("reclaimer0");
        bytes memory earlyReclaimSeal = _reclaimSeal(V.STATE_1, depRoot, keccak256("nf0"), r0);
        vm.expectRevert(BridgeVault.NotFinal.selector);
        v.reclaim(earlyReclaimSeal, depRoot, keccak256("nf0"), V.USDC, 0, r0, address(0), 0);

        // 3. A V1 journal through the gate after windDown() advances g2State but NEVER fixes finalState.
        _submitAndFinalize(V.JOURNAL_V1_AFTER_WINDDOWN, 120, keccak256("b120"));
        assertEq(v.g2State(), V.STATE_2_V1);
        assertEq(v.finalState(), bytes32(0), "V1 journal must never fix finalState");
        assertEq(v.mintStoppedBlock(), 0);
        bytes memory afterV1Seal = _reclaimSeal(V.STATE_2_V1, depRoot, keccak256("nf0"), r0);
        vm.expectRevert(BridgeVault.NotFinal.selector);
        v.reclaim(afterV1Seal, depRoot, keccak256("nf0"), V.USDC, 0, r0, address(0), 0);

        // 4. A V2 journal without GLOBAL (even with mintStoppedBlock set) also never fixes finalState.
        _submitAndFinalize(V.JOURNAL_V2_NO_STOP, 130, keccak256("b130"));
        assertEq(v.g2State(), V.STATE_2_NO_STOP);
        assertEq(v.finalState(), bytes32(0), "V2 without GLOBAL must not fix finalState");
        assertEq(v.mintStoppedBlock(), 0);

        // 5. First V2 journal holding GLOBAL + mintStoppedBlock fixes finalState and mintStoppedBlock.
        _submitAndFinalize(V.JOURNAL_V2_STOP, V.MINT_STOPPED_BLOCK, keccak256("b500"));
        assertEq(v.g2State(), V.STATE_3_FINAL);
        assertEq(v.finalState(), V.STATE_3_FINAL);
        assertEq(v.mintStoppedBlock(), V.MINT_STOPPED_BLOCK);
        assertEq(v.finalAt(), block.timestamp);

        // 6a. Later update dropping GLOBAL is refused (MintNotStopped), as Failsafe.t.sol expects.
        {
            (bytes memory fullDrop, bytes memory sealDrop, L1SigGate.RunPost[] memory runDrop) =
                _wrap(V.JOURNAL_V2_DROP_GLOBAL, 510, keccak256("b510"));
            vm.prank(anyone);
            vm.expectRevert(BridgeVault.MintNotStopped.selector);
            gate.submit(fullDrop, sealDrop, runDrop);
        }

        // 6b. Later update carrying a late claim is refused (ClaimsAfterMintStop), as Failsafe.t.sol expects.
        {
            (bytes memory fullClaim, bytes memory sealClaim, L1SigGate.RunPost[] memory runClaim) =
                _wrap(V.JOURNAL_V2_LATE_CLAIM, 510, keccak256("b510"));
            vm.prank(anyone);
            vm.expectRevert(BridgeVault.ClaimsAfterMintStop.selector);
            gate.submit(fullClaim, sealClaim, runClaim);
        }

        // 6c. Honest backed exit with GLOBAL kept and no claims still applies through the gate
        //     without changing finalState or mintStoppedBlock.
        _submitAndFinalize(V.JOURNAL_V2_HONEST_EXIT, 510, keccak256("b510"));
        assertEq(v.g2State(), V.STATE_4_HONEST_EXIT);
        assertEq(v.finalState(), V.STATE_3_FINAL, "finalState never moves once fixed");
        assertEq(v.mintStoppedBlock(), V.MINT_STOPPED_BLOCK);
        assertEq(v.exitCount(), 1);

        // 7. Reclaim succeeds through L1SigGate for both unclaimed deposits (3 deposited, 1 claimed).
        bytes32 nf1 = keccak256("reclaim-nf-1");
        bytes32 nf2 = keccak256("reclaim-nf-2");
        address r1 = makeAddr("reclaimer1");
        address r2 = makeAddr("reclaimer2");
        v.reclaim(_reclaimSeal(V.STATE_3_FINAL, depRoot, nf1, r1), depRoot, nf1, V.USDC, 0, r1, address(0), 0);
        assertEq(TestToken(V.USDC).balanceOf(r1), 100e6);
        assertEq(v.reclaims(V.USDC, 0), 1);

        // Replay of the same nullifier is refused.
        bytes memory replaySeal = _reclaimSeal(V.STATE_3_FINAL, depRoot, nf1, r2);
        vm.expectRevert(BridgeVault.NullifierSpent.selector);
        v.reclaim(replaySeal, depRoot, nf1, V.USDC, 0, r2, address(0), 0);

        // Second unclaimed deposit reclaims cleanly.
        v.reclaim(_reclaimSeal(V.STATE_3_FINAL, depRoot, nf2, r2), depRoot, nf2, V.USDC, 0, r2, address(0), 0);
        assertEq(TestToken(V.USDC).balanceOf(r2), 100e6);
        assertEq(v.reclaims(V.USDC, 0), 2);

        // Third reclaim exceeds (deposits - claims) and is refused.
        address r3 = makeAddr("reclaimer3");
        bytes32 nf3 = keccak256("reclaim-nf-3");
        bytes memory overSeal = _reclaimSeal(V.STATE_3_FINAL, depRoot, nf3, r3);
        vm.expectRevert(BridgeVault.ReclaimsExceedDeposits.selector);
        v.reclaim(overSeal, depRoot, nf3, V.USDC, 0, r3, address(0), 0);
    }
}
