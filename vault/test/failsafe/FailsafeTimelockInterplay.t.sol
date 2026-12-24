// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.24;

import {BridgeVault as V} from "../../src/BridgeVault.sol";
import {FailsafeBase} from "./Failsafe.t.sol";

/// Interplay between the M4 admin timelock and the M6 failsafe wind-down / reclaim rules on
/// the merged `BridgeVault`:
/// 1. Starting `windDown()` while timelocked admin actions are queued (queued actions keep their
///    eta, remain cancellable by the freezer, still obey `ScheduledBeforeFreeze`, and never undo
///    wind-down or move principal).
/// 2. Timelocked unfreezes or cap raises queued during wind-down (before or after `finalState`)
///    cannot reopen ERC-20 or ETH deposits.
/// 3. Reclaims after `finalState` cannot be blocked, reduced, redirected, or front-run by queued
///    weakening admin actions (even raising withdraw fees to 2%, swapping feeRecipient, proposing
///    admin, swapping freezer, lowering releaseDelay, lifting freezes, or raising caps).
/// 4. `freezeReclaims()` is instant and updates `lastFreezeAt`; lifting it (`Action.UnfreezeReclaims`)
///    is timelocked, cancellable by the freezer, and refused if pre-queued before `freezeReclaims()`.
/// 5. The admin cannot shorten `adminDelay` instantly during wind-down (`adminDelay` is immutable
///    with no setter in the ABI, and every timelocked action queued during or after wind-down still
///    waits the full `adminDelay`).
contract FailsafeTimelockInterplayTest is FailsafeBase {
    uint256 constant T0 = 1_000_000;

    /// Wind-down started while timelocked admin actions are already queued:
    /// - queued actions remain queued at their original `eta` and cannot run early (`ActionTooEarly`);
    /// - the freezer can still veto (`cancel`) a queued action during wind-down;
    /// - an uncancelled non-unfreeze action (`SetFeeRecipient`) can execute at `eta` without moving
    ///   principal or clearing `windDownAt` / `WIND_DOWN_SLOT`;
    /// - a queued `UnfreezeAll` is blocked by `ScheduledBeforeFreeze` if a freeze happened after it
    ///   was queued, and even an unblocked `UnfreezeAll` that executes at `eta` never reopens deposits.
    function test_WindDownWhileTimelockedActionsQueued() public {
        vm.warp(T0);
        _deposit(0, keccak256("c0"));

        address bob = makeAddr("bob");
        bytes memory pFee = abi.encode(bob);
        bytes memory pFreezer = abi.encode(bob);
        bytes memory pUnfreezeAll = abi.encode(true, true);
        bytes memory pUnfreezeTok = abi.encode(address(usdc), true, true);

        // Queue four actions before wind-down.
        vm.startPrank(admin);
        bytes32 idFee = v.schedule(V.Action.SetFeeRecipient, pFee);
        bytes32 idFreezer = v.schedule(V.Action.SetFreezer, pFreezer);
        bytes32 idUnfreezeAll = v.schedule(V.Action.UnfreezeAll, pUnfreezeAll);
        vm.stopPrank();
        uint64 eta = uint64(T0) + ADMIN_DELAY;

        // Wind-down starts halfway through the delay.
        vm.warp(T0 + 1 hours);
        vm.prank(admin);
        v.windDown();
        uint64 wAt = v.windDownAt();
        assertEq(wAt, T0 + 1 hours);
        assertEq(vm.load(address(v), v.WIND_DOWN_SLOT()), bytes32(uint256(1)));

        // Queued actions keep their original eta and still cannot run early.
        assertEq(v.scheduledEta(idFee), eta);
        assertEq(v.scheduledEta(idFreezer), eta);
        assertEq(v.scheduledEta(idUnfreezeAll), eta);
        vm.warp(eta - 1);
        vm.prank(admin);
        vm.expectRevert(V.ActionTooEarly.selector);
        v.execute(V.Action.SetFeeRecipient, pFee);

        // Freezer can still veto queued actions during wind-down.
        vm.prank(freezer);
        v.cancel(idFreezer);
        assertEq(v.scheduledEta(idFreezer), 0);

        // At eta: cancelled action is refused; uncancelled SetFeeRecipient executes cleanly;
        // UnfreezeAll executes (no freeze occurred after T0) yet deposits stay refused (IsWoundDown).
        vm.warp(eta);
        vm.startPrank(admin);
        vm.expectRevert(V.NotScheduled.selector);
        v.execute(V.Action.SetFreezer, pFreezer);
        v.execute(V.Action.SetFeeRecipient, pFee);
        v.execute(V.Action.UnfreezeAll, pUnfreezeAll);
        vm.stopPrank();

        assertEq(v.freezer(), freezer, "vetoed freezer change did not apply");
        assertEq(v.feeRecipient(), bob, "uncancelled action executed at eta");
        assertEq(v.windDownAt(), wAt, "windDownAt unchanged");
        assertEq(vm.load(address(v), v.WIND_DOWN_SLOT()), bytes32(uint256(1)), "WIND_DOWN_SLOT unchanged");
        assertEq(_principal(), 100e6, "principal untouched");

        vm.expectRevert(V.IsWoundDown.selector);
        _deposit(0, keccak256("c1"));

        // If a freeze occurs after an unfreeze was queued, ScheduledBeforeFreeze still blocks it.
        vm.prank(admin);
        v.schedule(V.Action.Unfreeze, pUnfreezeTok);
        vm.warp(eta + 10);
        vm.prank(freezer);
        v.freeze(address(usdc), true, true);
        vm.warp(eta + ADMIN_DELAY);
        vm.prank(admin);
        vm.expectRevert(V.ScheduledBeforeFreeze.selector);
        v.execute(V.Action.Unfreeze, pUnfreezeTok);
    }

    /// A timelocked unfreeze or cap raise (or cap disable) queued during wind-down—both before
    /// and after `finalState` is fixed—cannot reopen ERC-20 or ETH deposits.
    function test_TimelockedUnfreezeAndCapRaiseDuringWindDownCannotReopenDeposits() public {
        vm.warp(T0);
        _deposit(0, keccak256("c0"));

        // Enable tight caps and freeze deposits before wind-down.
        vm.startPrank(admin);
        v.setCaps(address(usdc), 1 days, 100e6, 100e6);
        v.setCaps(ETH, 1 days, 1 ether, 1 ether);
        v.setGlobalCaps(1 days, 100e6, 100e6);
        v.setCapWeight(address(usdc), 1e18);
        vm.stopPrank();
        vm.prank(freezer);
        v.freezeAll(true, false);
        vm.prank(freezer);
        v.freeze(address(usdc), true, false);
        vm.prank(freezer);
        v.freeze(ETH, true, false);

        // Start wind-down (before finalState).
        vm.warp(T0 + 100);
        vm.prank(admin);
        v.windDown();

        // Queue unfreezes and cap raises during wind-down (before finalState).
        bytes memory pUnfreezeAll = abi.encode(true, true);
        bytes memory pUnfreezeUsdc = abi.encode(address(usdc), true, true);
        bytes memory pUnfreezeEth = abi.encode(ETH, true, true);
        bytes memory pRaiseUsdc = abi.encode(address(usdc), uint64(1 hours), type(uint128).max, type(uint128).max);
        bytes memory pRaiseEth = abi.encode(ETH, uint64(1 hours), type(uint128).max, type(uint128).max);
        bytes memory pRaiseGlobal = abi.encode(uint64(1 hours), type(uint128).max, type(uint128).max);
        vm.startPrank(admin);
        bytes32 id = v.schedule(V.Action.UnfreezeAll, pUnfreezeAll);
        v.schedule(V.Action.Unfreeze, pUnfreezeUsdc);
        v.schedule(V.Action.Unfreeze, pUnfreezeEth);
        v.schedule(V.Action.SetCaps, pRaiseUsdc);
        v.schedule(V.Action.SetCaps, pRaiseEth);
        v.schedule(V.Action.SetGlobalCaps, pRaiseGlobal);
        vm.stopPrank();

        vm.warp(v.scheduledEta(id));
        vm.startPrank(admin);
        v.execute(V.Action.UnfreezeAll, pUnfreezeAll);
        v.execute(V.Action.Unfreeze, pUnfreezeUsdc);
        v.execute(V.Action.Unfreeze, pUnfreezeEth);
        v.execute(V.Action.SetCaps, pRaiseUsdc);
        v.execute(V.Action.SetCaps, pRaiseEth);
        v.execute(V.Action.SetGlobalCaps, pRaiseGlobal);
        vm.stopPrank();

        assertFalse(v.globalDepositsFrozen());
        vm.expectRevert(V.IsWoundDown.selector);
        _deposit(0, keccak256("c1"));
        vm.expectRevert(V.IsWoundDown.selector);
        _depositETH(keccak256("e1"));

        // Fix finalState, then disable caps completely via timelock: deposits still stay closed forever.
        _updateStop(_none(), _noExits(), 100);
        _execAsAdmin(V.Action.SetCaps, abi.encode(address(usdc), uint64(0), uint256(0), uint256(0)));
        _execAsAdmin(V.Action.SetGlobalCaps, abi.encode(uint64(0), uint256(0), uint256(0)));
        vm.expectRevert(V.IsWoundDown.selector);
        _deposit(0, keccak256("c2"));
        vm.expectRevert(V.IsWoundDown.selector);
        _depositETH(keccak256("e2"));
    }

    /// Reclaim after the final state cannot be blocked, reduced, redirected, or front-run by
    /// queued safety-weakening admin actions: raising withdraw/deposit fees to 2%, swapping
    /// feeRecipient/freezer, proposing a new admin, lowering releaseDelay, lifting freezes,
    /// raising caps, lowering capWeight, withdrawing accrued fees, or deregistering the token
    /// all leave principal untouched and both unclaimed depositors reclaim their full deposits.
    function test_ReclaimAfterFinalCannotBeBlockedOrFrontRunByQueuedAdminActions() public {
        vm.warp(T0);
        bytes32 root = _threeDepositsOneClaimedFinal();
        uint256 principalBefore = _principal();
        assertEq(principalBefore, 300e6);
        (,,,,,,,, uint256 accruedBefore) = v.tokenConfig(address(usdc));
        assertEq(accruedBefore, 3e6);

        // Queue every safety-weakening admin action to execute right before depositors reclaim.
        uint256[] memory maxFees = new uint256[](2);
        (maxFees[0], maxFees[1]) = (2e6, 20e6); // 2% max on both deposit and withdraw
        bytes memory pFees = abi.encode(address(usdc), maxFees, maxFees);
        bytes memory pFeeTo = abi.encode(admin);
        bytes memory pPropAdmin = abi.encode(makeAddr("newAdmin"));
        bytes memory pFreezer = abi.encode(makeAddr("newFreezer"));
        bytes memory pDelay = abi.encode(address(usdc), uint64(0));
        bytes memory pCaps = abi.encode(address(usdc), uint64(0), uint256(0), uint256(0));
        bytes memory pGlobCaps = abi.encode(uint64(0), uint256(0), uint256(0));
        bytes memory pWeight = abi.encode(address(usdc), uint256(0));
        bytes memory pUnfreezeAll = abi.encode(true, true);

        vm.startPrank(admin);
        bytes32 id = v.schedule(V.Action.SetFees, pFees);
        v.schedule(V.Action.SetFeeRecipient, pFeeTo);
        v.schedule(V.Action.ProposeAdmin, pPropAdmin);
        v.schedule(V.Action.SetFreezer, pFreezer);
        v.schedule(V.Action.SetReleaseDelay, pDelay);
        v.schedule(V.Action.SetCaps, pCaps);
        v.schedule(V.Action.SetGlobalCaps, pGlobCaps);
        v.schedule(V.Action.SetCapWeight, pWeight);
        v.schedule(V.Action.UnfreezeAll, pUnfreezeAll);
        vm.stopPrank();

        // Advance to eta and front-run the depositors' reclaims with every queued action +
        // withdrawFees + deregisterToken.
        vm.warp(v.scheduledEta(id));
        bytes32 fsBefore = v.finalState();
        uint64 wAtBefore = v.windDownAt();
        uint64 sbBefore = v.mintStoppedBlock();

        vm.startPrank(admin);
        v.execute(V.Action.SetFees, pFees);
        v.execute(V.Action.SetFeeRecipient, pFeeTo);
        v.execute(V.Action.ProposeAdmin, pPropAdmin);
        v.execute(V.Action.SetFreezer, pFreezer);
        v.execute(V.Action.SetReleaseDelay, pDelay);
        v.execute(V.Action.SetCaps, pCaps);
        v.execute(V.Action.SetGlobalCaps, pGlobCaps);
        v.execute(V.Action.SetCapWeight, pWeight);
        v.execute(V.Action.UnfreezeAll, pUnfreezeAll);
        v.withdrawFees(address(usdc));
        v.deregisterToken(address(usdc));
        vm.stopPrank();

        assertEq(usdc.balanceOf(admin), accruedBefore, "admin received only accrued deposit fees");
        assertEq(_principal(), principalBefore, "principal untouched by queued admin actions");
        assertEq(v.finalState(), fsBefore);
        assertEq(v.windDownAt(), wAtBefore);
        assertEq(v.mintStoppedBlock(), sbBefore);

        // Both unclaimed depositors reclaim immediately: full denomination paid (0 withdraw fee
        // taken even though withdrawFees were raised to 2%), both self-submitted and relayed.
        address d0 = makeAddr("depositor0");
        address d2 = makeAddr("depositor2");
        _reclaim(root, keccak256("nf0"), 0, 100e6, d0);
        bytes32 nf2 = keccak256("nf2");
        bytes memory s2 = _seal(v.finalState(), root, nf2, address(usdc), 100e6, d2, relayer, 1e6);
        v.reclaim(s2, root, nf2, address(usdc), 0, d2, relayer, 1e6);

        assertEq(usdc.balanceOf(d0), 100e6, "full 100 USDC reclaimed despite 2% withdrawFee");
        assertEq(usdc.balanceOf(d2), 99e6, "full 100 USDC minus 1 USDC relay fee");
        assertEq(usdc.balanceOf(relayer), 1e6);
        assertEq(_principal(), 100e6, "only the 1 claimed deposit remains");
    }

    /// `freezeReclaims()` is instant and updates `lastFreezeAt`; lifting it via
    /// `Action.UnfreezeReclaims` goes through the timelock, cannot be pre-queued before
    /// `freezeReclaims()` (`ScheduledBeforeFreeze`), and can be vetoed by the freezer.
    function test_UnfreezeReclaimsTimelockAndScheduledBeforeFreeze() public {
        vm.warp(T0);
        bytes32 root = _threeDepositsOneClaimedFinal();
        address to = makeAddr("to");
        bytes32 nf = keccak256("nf0");
        bytes memory s = _seal(v.finalState(), root, nf, address(usdc), 100e6, to, address(0), 0);

        // Compromised admin pre-queues Action.UnfreezeReclaims before any freeze.
        vm.prank(admin);
        bytes32 preId = v.schedule(V.Action.UnfreezeReclaims, "");
        uint64 preEta = v.scheduledEta(preId);

        // One second before eta, freezer calls freezeReclaims() immediately.
        vm.warp(preEta - 1);
        vm.prank(freezer);
        v.freezeReclaims();
        assertTrue(v.reclaimsFrozen());
        assertEq(v.lastFreezeAt(), preEta - 1);

        // Reclaim is paused, and the pre-queued UnfreezeReclaims is refused (ScheduledBeforeFreeze).
        vm.warp(preEta);
        vm.expectRevert(V.IsFrozen.selector);
        v.reclaim(s, root, nf, address(usdc), 0, to, address(0), 0);
        vm.prank(admin);
        vm.expectRevert(V.ScheduledBeforeFreeze.selector);
        v.execute(V.Action.UnfreezeReclaims, "");
        assertTrue(v.reclaimsFrozen());

        // Cancel the stale entry and schedule a fresh UnfreezeReclaims; freezer can veto it.
        vm.prank(admin);
        v.cancel(preId);
        vm.prank(admin);
        bytes32 id2 = v.schedule(V.Action.UnfreezeReclaims, "");
        vm.prank(freezer);
        v.cancel(id2);
        vm.warp(preEta + ADMIN_DELAY);
        vm.prank(admin);
        vm.expectRevert(V.NotScheduled.selector);
        v.execute(V.Action.UnfreezeReclaims, "");
        assertTrue(v.reclaimsFrozen());

        // Legitimate unfreeze scheduled after the freeze waits the full adminDelay.
        vm.prank(admin);
        bytes32 id3 = v.schedule(V.Action.UnfreezeReclaims, "");
        uint64 eta3 = v.scheduledEta(id3);
        vm.warp(eta3 - 1);
        vm.prank(admin);
        vm.expectRevert(V.ActionTooEarly.selector);
        v.execute(V.Action.UnfreezeReclaims, "");
        vm.warp(eta3);
        vm.prank(admin);
        v.execute(V.Action.UnfreezeReclaims, "");
        assertFalse(v.reclaimsFrozen());

        v.reclaim(s, root, nf, address(usdc), 0, to, address(0), 0);
        assertEq(usdc.balanceOf(to), 100e6);
    }

    /// The admin cannot shorten `adminDelay` instantly (or at all) during wind-down: `adminDelay`
    /// is immutable with no setter in the ABI, and actions scheduled both before and after
    /// `finalState` continue to require the full `adminDelay`.
    function test_AdminCannotShortenAdminDelayDuringWindDown() public {
        vm.warp(T0);
        assertEq(v.adminDelay(), ADMIN_DELAY);

        // No state-changing function in the ABI sets adminDelay.
        string memory json = vm.readFile("out/BridgeVault.sol/BridgeVault.json");
        for (uint256 i;; ++i) {
            string memory p = string.concat(".abi[", vm.toString(i), "]");
            if (!vm.keyExistsJson(json, p)) break;
            if (keccak256(bytes(vm.parseJsonString(json, string.concat(p, ".type")))) != keccak256("function")) {
                continue;
            }
            string memory mut = vm.parseJsonString(json, string.concat(p, ".stateMutability"));
            if (keccak256(bytes(mut)) == keccak256("view") || keccak256(bytes(mut)) == keccak256("pure")) continue;
            bytes32 nameHash = keccak256(bytes(vm.parseJsonString(json, string.concat(p, ".name"))));
            assertTrue(nameHash != keccak256("setAdminDelay"), "adminDelay must have no setter");
        }

        // Start wind-down (before finalState).
        vm.prank(admin);
        v.windDown();
        assertEq(v.adminDelay(), ADMIN_DELAY);

        // Action scheduled during wind-down before finalState still requires full ADMIN_DELAY.
        bytes memory pFreezer = abi.encode(makeAddr("nextFreezer"));
        vm.prank(admin);
        bytes32 id1 = v.schedule(V.Action.SetFreezer, pFreezer);
        uint64 eta1 = uint64(T0) + ADMIN_DELAY;
        assertEq(v.scheduledEta(id1), eta1);
        vm.warp(eta1 - 1);
        vm.prank(admin);
        vm.expectRevert(V.ActionTooEarly.selector);
        v.execute(V.Action.SetFreezer, pFreezer);
        vm.warp(eta1);
        vm.prank(admin);
        v.execute(V.Action.SetFreezer, pFreezer);
        assertEq(v.adminDelay(), ADMIN_DELAY);

        // Fix finalState: actions scheduled after finalState still require full ADMIN_DELAY.
        _updateStop(_none(), _noExits(), 100);
        vm.prank(admin);
        v.freezeReclaims();
        uint256 tAfterFinal = vm.getBlockTimestamp();
        vm.prank(admin);
        bytes32 id2 = v.schedule(V.Action.UnfreezeReclaims, "");
        uint64 eta2 = uint64(tAfterFinal) + ADMIN_DELAY;
        assertEq(v.scheduledEta(id2), eta2);
        vm.warp(eta2 - 1);
        vm.prank(admin);
        vm.expectRevert(V.ActionTooEarly.selector);
        v.execute(V.Action.UnfreezeReclaims, "");
        vm.warp(eta2);
        vm.prank(admin);
        v.execute(V.Action.UnfreezeReclaims, "");
        assertFalse(v.reclaimsFrozen());
        assertEq(v.adminDelay(), ADMIN_DELAY);
    }
}
