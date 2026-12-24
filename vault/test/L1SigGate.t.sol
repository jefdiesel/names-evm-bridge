// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.28;

import {Test} from "forge-std/Test.sol";
import {BridgeVault} from "../src/BridgeVault.sol";
import {IRiscZeroVerifier} from "../src/IRiscZeroVerifier.sol";
import {L1SigGate, IL1SigVault} from "../src/L1SigGate.sol";
import {MockVerifier, TestToken} from "./mocks/Mocks.sol";

/// The accredited-checkpoint gate in front of an unchanged BridgeVault, with the test MockVerifier.
///
/// What a key signed is checked inside the guests (`lez-bridge/l1sig`, `l1sig_core`: tested natively on
/// real public-testnet posts and on synthetic quorums, rotations and double posts). Here the journals stand
/// for what the guests commit; the tests check the on-chain layer: the committee commitment and its
/// rotation, continuity from the checkpoint, the published run, ejection, fork alarms, disputes and their
/// resolution, era rotation, the windows.
contract L1SigGateTest is Test {
    bytes32 constant UPDATE_ID = keccak256("test: l1sig update image");
    bytes32 constant AUX_ID = keccak256("test: l1sig aux image");
    bytes32 constant RELEASE_ID = keccak256("test: release image");
    bytes32 constant RECLAIM_ID = keccak256("test: reclaim image");
    bytes32 constant PROGRAM_ID = keccak256("test: program");
    bytes32 constant CHANNEL = keccak256("test: LEZ channel on L1");
    bytes32 constant ZONE_ID = keccak256("test: zone");
    bytes32 constant ERA = keccak256("test: fork digest");
    bytes32 constant ERA2 = keccak256("test: the next fork digest");
    bytes32 constant CFG0 = keccak256("test: genesis config tip");
    bytes32 constant G0 = keccak256("test: genesis state");
    bytes32 constant CP0 = keccak256("test: the post of the genesis tip block");
    uint64 constant TIP0 = 99;
    bytes32 constant TIP0_HASH = keccak256("test: LEZ block 99");
    uint16 constant T = 3;
    uint64 constant BOUND = 18 hours;
    uint64 constant WINDOW = 24 hours;
    uint256 constant BLOCK = 120;
    bytes32 constant HASH = keccak256("test: LEZ block 120");
    bytes32 constant OTHER_HASH = keccak256("test: another LEZ block 120");
    uint256 constant COUNTED = 1 << 16;
    uint256 constant TS = 1_800_000_000_000; // N's LEZ timestamp (ms)

    MockVerifier mv;
    L1SigGate gate;
    BridgeVault v;
    TestToken usdc;
    bytes32[] keys;
    address anyone = address(0xA11CE);
    address other = address(0x07E5);

    function _keys(string memory tag, uint256 n) internal pure returns (bytes32[] memory k) {
        k = new bytes32[](n);
        for (uint256 i; i < n; ++i) k[i] = keccak256(abi.encode(tag, i)) >> 8; // L1 order: not sorted
    }

    function _cfg(bytes32[] memory k, uint16 t, uint64 window, uint64 bound, bool testOnly, address vault)
        internal
        view
        returns (L1SigGate.Config memory c)
    {
        c = L1SigGate.Config({
            verifier: mv,
            vault: IL1SigVault(vault),
            channelId: CHANNEL,
            zoneId: ZONE_ID,
            programId: PROGRAM_ID,
            updateImageId: UPDATE_ID,
            auxImageId: AUX_ID,
            releaseImageId: RELEASE_ID,
            reclaimImageId: RECLAIM_ID,
            era: ERA,
            configTip: CFG0,
            threshold: t,
            keys: k,
            checkpointMsg: CP0,
            checkpointTipId: TIP0,
            checkpointTipHash: TIP0_HASH,
            minQuorum: 2,
            contestWindow: window,
            l1FinalityBound: bound,
            testOnlyShortWindow: testOnly
        });
    }

    function makeGate(L1SigGate.Config memory c) external returns (L1SigGate) {
        return new L1SigGate(c);
    }

    function _gateReverts(L1SigGate.Config memory c, bytes memory err) internal {
        try this.makeGate(c) {
            fail();
        } catch (bytes memory r) {
            assertEq(r, err);
        }
    }

    function _deploy(bytes32[] memory k, uint16 t, uint64 window, uint64 bound, bool testOnly)
        internal
        returns (L1SigGate g, BridgeVault w)
    {
        address predicted = vm.computeCreateAddress(address(this), vm.getNonce(address(this)) + 1);
        g = new L1SigGate(_cfg(k, t, window, bound, testOnly, predicted));
        w = new BridgeVault(
            IRiscZeroVerifier(address(g)), UPDATE_ID, RELEASE_ID, RECLAIM_ID, CHANNEL, ZONE_ID, PROGRAM_ID, G0, 0,
            address(this), address(this), address(this), 1 hours
        );
        assertEq(address(w), predicted);
        assertEq(w.cfgId(), g.CFG_ID());
    }

    function setUp() public {
        vm.warp(TS / 1000 + 3 days); // the test clock: LEZ timestamps of the made-up posts are in the past
        mv = new MockVerifier();
        keys = _keys("l1 key", 4);
        usdc = new TestToken("USDC", 6);
        (gate, v) = _deploy(keys, T, WINDOW, BOUND, false);
        uint256[] memory d = new uint256[](1);
        d[0] = 100e6;
        v.registerToken(address(usdc), 6, d, new uint256[](1), new uint256[](1), 0);
        usdc.approve(address(v), type(uint256).max);
        usdc.mint(address(this), 1000e6);
        for (uint256 i; i < 8; ++i) v.deposit(address(usdc), 0, keccak256(abi.encode("C", i)));
    }

    // ------------------------------------------------------------------ journal helpers

    function _vj(bytes32 prev, bytes32 next) internal view returns (bytes memory) {
        bytes32[] memory roots = new bytes32[](1);
        roots[0] = v.depositRoot();
        BridgeVault.ClaimDelta[] memory cl = new BridgeVault.ClaimDelta[](1);
        cl[0] = BridgeVault.ClaimDelta(address(usdc), 0, 1);
        BridgeVault.Exit[] memory ex = new BridgeVault.Exit[](1);
        ex[0] = BridgeVault.Exit(address(usdc), 0, keccak256(abi.encode("E", next)));
        return abi.encode(BridgeVault.UpdateJournal(v.cfgId(), prev, next, roots, cl, ex));
    }

    function _msg(uint256 blockId, uint256 i) internal pure returns (bytes32) {
        return keccak256(abi.encode("post", blockId, i));
    }

    /// A run: one unsigned prefix post (key 0's), then one counted post per set bit of `signers`.
    function _run(uint256 signers, uint256 blockId) internal pure returns (L1SigGate.RunPost[] memory r) {
        uint256 c;
        for (uint256 i; i < 64; ++i) if (signers & (1 << i) != 0) ++c;
        r = new L1SigGate.RunPost[](c + 1);
        r[0] = L1SigGate.RunPost(0, _msg(blockId, 99));
        uint256 k = 1;
        for (uint256 i; i < 64; ++i) if (signers & (1 << i) != 0) r[k++] = L1SigGate.RunPost(i | COUNTED, _msg(blockId, i));
    }

    function _t(uint256 signers, uint256 blockId, bytes32 h, L1SigGate.RunPost[] memory run)
        internal
        view
        returns (L1SigGate.Tail memory t)
    {
        t = L1SigGate.Tail({
            committee: gate.committeeHash(),
            threshold: gate.committeeThreshold(),
            size: gate.committeeKeys().length,
            signers: signers,
            runHash: this.runHashMem(run),
            channel: CHANNEL,
            era: gate.era(),
            blockId: blockId,
            blockHash: h,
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
    }

    /// `runHashOf` takes calldata: an external self-call turns memory into calldata.
    function runHashMem(L1SigGate.RunPost[] calldata run) external view returns (bytes32) {
        return gate.runHashOf(run);
    }

    function _good(uint256 signers, uint256 blockId, bytes32 h)
        internal
        view
        returns (bytes memory vj, bytes memory full, L1SigGate.RunPost[] memory run)
    {
        vj = _vj(v.g2State(), keccak256(abi.encode("s", v.g2State(), blockId)));
        run = _run(signers, blockId);
        full = bytes.concat(vj, abi.encode(_t(signers, blockId, h, run)));
    }

    function _seal(bytes32 img, bytes memory journal) internal pure returns (bytes memory) {
        return abi.encodePacked(img, sha256(journal));
    }

    function _submit(bytes memory full, L1SigGate.RunPost[] memory run) internal {
        bytes memory s = _seal(UPDATE_ID, full);
        vm.prank(anyone);
        gate.submit(full, s, run);
    }

    function _post(bytes32 key, bytes32 parent, bytes32 msgId) internal pure returns (bytes memory) {
        return abi.encode(uint256(4), CHANNEL, key, parent, msgId);
    }

    function _checkpoint(L1SigGate.Tail memory t) internal pure returns (bytes memory) {
        return bytes.concat(bytes32(uint256(3)), abi.encode(t));
    }

    function _rot(bytes32 oldC, bytes32 parent, bytes32 newCfg, uint256 signers, uint16 newT, bytes32[] memory newKeys)
        internal
        view
        returns (bytes memory)
    {
        bytes32 newC = gate.committeeHashOf(newCfg, newT, newKeys);
        return bytes.concat(
            abi.encode(uint256(1), CHANNEL, gate.era(), oldC, newC, parent, newCfg, signers, uint256(newT), uint256(320), newKeys.length),
            abi.encodePacked(newKeys)
        );
    }

    function _contest(bytes memory ev, L1SigGate.RunPost[] memory run, uint256 at) internal {
        bytes memory s = _seal(AUX_ID, ev);
        vm.prank(other);
        gate.contest(ev, s, run, at);
    }

    function _stage(bytes memory rj) internal {
        bytes memory s = _seal(AUX_ID, rj);
        vm.prank(anyone);
        gate.stageRotation(rj, s);
    }

    function _rotateTo(bytes32[] memory newKeys, uint16 newT, bytes32 newCfg, uint256 signers) internal {
        _stage(_rot(gate.committeeHash(), gate.configTip(), newCfg, signers, newT, newKeys));
        vm.warp(block.timestamp + WINDOW);
        gate.finalizeRotation(newKeys);
    }

    function _slice(bytes memory b, uint256 at) internal pure returns (bytes32 w) {
        assembly ("memory-safe") {
            w := mload(add(add(b, 32), at))
        }
    }

    function _apply(uint256 signers, uint256 blockId, bytes32 h) internal returns (bytes memory vj) {
        bytes memory full;
        L1SigGate.RunPost[] memory run;
        (vj, full, run) = _good(signers, blockId, h);
        _submit(full, run);
        vm.warp(block.timestamp + WINDOW);
        gate.finalize(vj);
    }

    // ------------------------------------------------------------------ constructor

    function test_Constructor() public view {
        assertEq(gate.committeeHash(), sha256(abi.encodePacked("RFP022/l1sig/committee/v1", CHANNEL, CFG0, uint16(T), uint16(4), keys)));
        assertEq(gate.committeeThreshold(), T);
        assertEq(gate.configTip(), CFG0);
        assertEq(gate.committeeKeys(), keys);
        assertEq(gate.era(), ERA);
        assertEq(gate.ERA(), ERA);
        assertEq(gate.checkpointMsg(), CP0);
        assertEq(gate.checkpointTipId(), TIP0);
        assertEq(gate.checkpointTipHash(), TIP0_HASH);
        assertEq(gate.UPDATE_IMAGE_ID(), UPDATE_ID);
        assertEq(gate.AUX_IMAGE_ID(), AUX_ID);
        assertEq(gate.RELEASE_IMAGE_ID(), RELEASE_ID);
        assertEq(gate.RECLAIM_IMAGE_ID(), RECLAIM_ID);
        assertEq(gate.CONTEST_WINDOW(), WINDOW);
        assertEq(gate.L1_FINALITY_BOUND(), BOUND);
        assertTrue(gate.usable());
        assertFalse(gate.dead());
        assertEq(gate.dispute().at, 0);
    }

    function test_ConstructorRefusals() public {
        address p = address(0xDEAD);
        L1SigGate.Config memory c = _cfg(keys, T, WINDOW, BOUND, false, p);
        this.makeGate(c);
        c.verifier = IRiscZeroVerifier(address(0));
        _gateReverts(c, abi.encodeWithSelector(L1SigGate.ZeroAddress.selector));
        c = _cfg(keys, T, WINDOW, BOUND, false, p);
        c.auxImageId = UPDATE_ID;
        _gateReverts(c, abi.encodeWithSelector(L1SigGate.BadImmutable.selector));
        c = _cfg(keys, T, WINDOW, BOUND, false, p);
        c.reclaimImageId = bytes32(0);
        _gateReverts(c, abi.encodeWithSelector(L1SigGate.BadImmutable.selector));
        c = _cfg(keys, T, WINDOW, BOUND, false, p);
        c.reclaimImageId = RELEASE_ID;
        _gateReverts(c, abi.encodeWithSelector(L1SigGate.BadImmutable.selector));
        c = _cfg(keys, T, WINDOW, BOUND, false, p);
        c.reclaimImageId = UPDATE_ID;
        _gateReverts(c, abi.encodeWithSelector(L1SigGate.BadImmutable.selector));
        c = _cfg(keys, T, WINDOW, BOUND, false, p);
        c.reclaimImageId = AUX_ID;
        _gateReverts(c, abi.encodeWithSelector(L1SigGate.BadImmutable.selector));
        c = _cfg(keys, T, WINDOW, BOUND, false, p);
        c.channelId = bytes32(0);
        _gateReverts(c, abi.encodeWithSelector(L1SigGate.BadImmutable.selector));
        c = _cfg(keys, T, WINDOW, BOUND, false, p);
        c.minQuorum = 1;
        _gateReverts(c, abi.encodeWithSelector(L1SigGate.BadQuorum.selector));
        _gateReverts(_cfg(keys, 2, WINDOW, BOUND, false, p), abi.encodeWithSelector(L1SigGate.BadQuorum.selector));
        _gateReverts(_cfg(keys, 5, WINDOW, BOUND, false, p), abi.encodeWithSelector(L1SigGate.BadCommittee.selector));
        // small committees (L1 gives threshold 1 for n <= 2): refused
        _gateReverts(_cfg(_keys("small", 2), 1, WINDOW, BOUND, false, p), abi.encodeWithSelector(L1SigGate.BadQuorum.selector));
        _gateReverts(_cfg(_keys("small", 1), 1, WINDOW, BOUND, false, p), abi.encodeWithSelector(L1SigGate.BadQuorum.selector));
        this.makeGate(_cfg(_keys("three", 3), 2, WINDOW, BOUND, false, p));
        bytes32[] memory dup = _keys("dup", 4);
        dup[3] = dup[1];
        _gateReverts(_cfg(dup, T, WINDOW, BOUND, false, p), abi.encodeWithSelector(L1SigGate.BadCommittee.selector));
        bytes32[] memory weak = _keys("weak", 4);
        weak[2] = bytes32(uint256(1) << 248);
        _gateReverts(_cfg(weak, T, WINDOW, BOUND, false, p), abi.encodeWithSelector(L1SigGate.BadKey.selector, 2));
        _gateReverts(_cfg(_keys("big", 65), 44, WINDOW, BOUND, false, p), abi.encodeWithSelector(L1SigGate.BadCommittee.selector));
        // the window: at least the L1 finality bound (itself at least 1 h) plus the watcher margin
        _gateReverts(_cfg(keys, T, 7 hours, 30 minutes, false, p), abi.encodeWithSelector(L1SigGate.WindowTooShort.selector));
        _gateReverts(_cfg(keys, T, BOUND + 6 hours - 1, BOUND, false, p), abi.encodeWithSelector(L1SigGate.WindowTooShort.selector));
        this.makeGate(_cfg(keys, T, BOUND + 6 hours, BOUND, false, p));
        L1SigGate g = this.makeGate(_cfg(keys, T, 600, 0, true, p));
        assertTrue(g.TEST_ONLY_SHORT_WINDOW());
        _gateReverts(_cfg(keys, T, 0, 0, true, p), abi.encodeWithSelector(L1SigGate.WindowTooShort.selector));
    }

    /// The same bytes as `lez-bridge/l1sig/tests/synthetic.rs` `golden_hashes` and `tools/l1sig_ref.py`.
    function test_GoldenHashesMatchRust() public {
        L1SigGate.Config memory c = _cfg(keys, T, WINDOW, BOUND, false, address(0xDEAD));
        c.channelId = bytes32(uint256(0x0101010101010101010101010101010101010101010101010101010101010101));
        L1SigGate g = this.makeGate(c);
        bytes32[] memory k = new bytes32[](4);
        for (uint256 i; i < 4; ++i) k[i] = bytes32(uint256(0x0a + i) * 0x0101010101010101010101010101010101010101010101010101010101010101);
        assertEq(
            g.committeeHashOf(bytes32(uint256(0x0202020202020202020202020202020202020202020202020202020202020202)), 3, k),
            0x28013da64571dcbc76d334f46e127d1a5cce2db1fff5ee3c18eff1d397d84bd7
        );
        L1SigGate.RunPost[] memory r = new L1SigGate.RunPost[](3);
        r[0] = L1SigGate.RunPost(0 | COUNTED, bytes32(uint256(0xa0) * 0x0101010101010101010101010101010101010101010101010101010101010101));
        r[1] = L1SigGate.RunPost(2, bytes32(uint256(0xa2) * 0x0101010101010101010101010101010101010101010101010101010101010101));
        r[2] = L1SigGate.RunPost(0xffff | COUNTED, bytes32(uint256(0xa3) * 0x0101010101010101010101010101010101010101010101010101010101010101));
        assertEq(this.runHashMem(r), 0x289f91c5776d1cef902ddf55508437c49ff4d717179e5c4c714166b3d76d0592);
    }

    // ------------------------------------------------------------------ submit, finalize, continuity

    function test_SubmitFinalizeMovesTheCheckpoint() public {
        (bytes memory vj, bytes memory full, L1SigGate.RunPost[] memory run) = _good(0x7, BLOCK, HASH);
        _submit(full, run);
        L1SigGate.Pending memory p = gate.pending();
        assertEq(p.blockId, BLOCK);
        assertEq(p.startParent, CP0);
        (, bytes memory raw) = address(gate).staticcall(abi.encodeWithSignature("pending()"));
        assertEq(uint256(_slice(raw, 6 * 32)), BLOCK, "pending() word 6 = block id, as SeqSigGate's");
        vm.expectRevert(L1SigGate.ContestWindowOpen.selector);
        gate.finalize(vj);
        vm.warp(block.timestamp + WINDOW);
        gate.finalize(vj);
        assertEq(v.g2State(), _slice(vj, 96));
        assertEq(gate.checkpointMsg(), run[1].msgId, "the post that carried N");
        assertEq(gate.checkpointTipId(), BLOCK);
        assertEq(gate.checkpointTipHash(), HASH);
        // the next run must start there
        (, bytes memory next, L1SigGate.RunPost[] memory run2) = _good(0x7, BLOCK + 10, OTHER_HASH);
        _submit(next, run2);
        vm.expectRevert(L1SigGate.UpdateNotThroughGate.selector);
        v.update(vj, "");
        vm.expectRevert(L1SigGate.UnknownImage.selector);
        gate.verify("", AUX_ID, bytes32(0));
        gate.verify(abi.encodePacked(RELEASE_ID, bytes32(uint256(5))), RELEASE_ID, bytes32(uint256(5)));
    }

    function test_SubmitRefusals() public {
        bytes memory vj = _vj(v.g2State(), keccak256("next"));
        L1SigGate.RunPost[] memory run = _run(0x7, BLOCK);
        L1SigGate.Tail memory t = _t(0x7, BLOCK, HASH, run);
        bytes4[] memory err = new bytes4[](12);
        L1SigGate.Tail[] memory bad = new L1SigGate.Tail[](12);
        for (uint256 i; i < 12; ++i) bad[i] = _t(0x7, BLOCK, HASH, run);
        bad[0].committee = keccak256("old");
        err[0] = L1SigGate.WrongCommittee.selector;
        bad[1].threshold = 2;
        err[1] = L1SigGate.WrongCommittee.selector;
        bad[2].channel = keccak256("x");
        err[2] = L1SigGate.WrongChannel.selector;
        bad[3].era = ERA2;
        err[3] = L1SigGate.WrongEra.selector;
        bad[4].startParent = keccak256("a made-up parent");
        err[4] = L1SigGate.WrongStart.selector;
        bad[5].startTipHash = keccak256("another start block");
        err[5] = L1SigGate.WrongStart.selector;
        bad[6].signers = 0x3;
        bad[6].lastEraSigners = 0x3;
        err[6] = L1SigGate.BadSignerBitmap.selector;
        bad[7].signers = 0x17;
        err[7] = L1SigGate.BadSignerBitmap.selector;
        bad[8].runHash = keccak256("another run");
        err[8] = L1SigGate.BadRun.selector;
        bad[9].runLength = run.length + 1;
        err[9] = L1SigGate.BadRun.selector;
        bad[10].lastEraSigners = 0x8; // endorsers in the last era that did not endorse
        err[10] = L1SigGate.BadSignerBitmap.selector;
        bad[11].lastEra = ERA2;
        bad[11].lastEraSigners = 0x3; // an era change without a quorum in the new era
        err[11] = L1SigGate.NotAQuorum.selector;
        for (uint256 i; i < bad.length; ++i) {
            bytes memory full = bytes.concat(vj, abi.encode(bad[i]));
            bytes memory s = _seal(UPDATE_ID, full);
            vm.expectRevert(err[i]);
            gate.submit(full, s, run);
        }
        // the published run must be the one the proof hashed
        bytes memory ok = bytes.concat(vj, abi.encode(t));
        L1SigGate.RunPost[] memory other_ = _run(0x7, BLOCK);
        other_[0].msgId = keccak256("not the post");
        bytes memory s2 = _seal(UPDATE_ID, ok);
        vm.expectRevert(L1SigGate.BadRun.selector);
        gate.submit(ok, s2, other_);
        _submit(ok, run);
        vm.expectRevert(L1SigGate.PendingExists.selector);
        gate.submit(ok, s2, run);
    }

    // ------------------------------------------------------------------ kind 4: double post and fork alarm

    function test_DoublePostOfACountedPostEjects() public {
        (, bytes memory full, L1SigGate.RunPost[] memory run) = _good(0x7, BLOCK, HASH); // run: prefix, keys 0, 1, 2
        _submit(full, run);
        // key 1's counted post is run[2], at parent run[1]: another post by key 1 there
        _contest(_post(keys[1], run[1].msgId, keccak256("key 1's other post")), run, 2);
        assertTrue(gate.ejected(keys[1]));
        assertEq(gate.pending().acceptedAt, 0, "2 of 3 left: cancelled");
        assertTrue(gate.refuted(keccak256(abi.encode(BLOCK, HASH))));
        assertEq(gate.dispute().at, 0, "attributable: no dispute");
    }

    function test_ForkAlarmOpensADispute() public {
        (bytes memory vj, bytes memory full, L1SigGate.RunPost[] memory run) = _good(0x7, BLOCK, HASH);
        _submit(full, run);
        // key 3 (not a signer of the update) posted another child at the run's first parent (the checkpoint)
        _contest(_post(keys[3], CP0, keccak256("the real L1 child")), run, 0);
        L1SigGate.Dispute memory d = gate.dispute();
        assertEq(d.blockId, BLOCK);
        assertEq(d.pendingHash, HASH);
        assertEq(d.kind, 4);
        assertFalse(gate.ejected(keys[3]));
        // nothing moves while disputed
        vm.warp(block.timestamp + WINDOW);
        vm.expectRevert(L1SigGate.Disputed.selector);
        gate.finalize(vj);
        bytes memory fs = _seal(UPDATE_ID, full);
        vm.expectRevert(L1SigGate.Disputed.selector);
        gate.submit(full, fs, run);
        bytes memory rj = _rot(gate.committeeHash(), CFG0, keccak256("cfg"), 0x7, 2, _keys("n", 3));
        bytes memory rs = _seal(AUX_ID, rj);
        vm.expectRevert(L1SigGate.Disputed.selector);
        gate.stageRotation(rj, rs);
    }

    /// A run as long as the public testnet makes them: the checkpoint moves only at finalize, so a gate that keeps
    /// up submits at least one contest window of posts (~50 an hour on channel 0404..04: ~1,200 at 24 h). 1,500 posts
    /// (30 h) must fit one Sepolia transaction: under the 2^24 gas cap per transaction (EIP-7825) with the calldata
    /// floor (EIP-7623) included, and under the ~128 KiB txpool size limit. So must a contest that names its last post.
    function test_SubmitAndContestALongRun() public {
        uint256 n = 1500;
        vm.pauseGasMetering();
        L1SigGate.RunPost[] memory run = new L1SigGate.RunPost[](n);
        for (uint256 i; i < n - 3; ++i) {
            run[i] = L1SigGate.RunPost(i % 4, _msg(BLOCK, 1000 + i));
        }
        for (uint256 i; i < 3; ++i) {
            run[n - 3 + i] = L1SigGate.RunPost(i | COUNTED, _msg(BLOCK, i));
        }
        bytes memory vj = _vj(v.g2State(), keccak256(abi.encode("s", v.g2State(), BLOCK)));
        bytes memory full = bytes.concat(vj, abi.encode(_t(0x7, BLOCK, HASH, run)));
        bytes memory s = _seal(UPDATE_ID, full);
        bytes memory cd = abi.encodeCall(L1SigGate.submit, (full, s, run));
        vm.resumeGasMetering();
        vm.prank(anyone);
        uint256 g0 = gasleft();
        gate.submit(full, s, run);
        uint256 used = g0 - gasleft();
        vm.pauseGasMetering();
        (uint256 std, uint256 floor) = _calldataGas(cd);
        uint256 txGas = 21_000 + (std + used > floor ? std + used : floor);
        emit log_named_uint("submit, 1,500 posts: execution gas", used);
        emit log_named_uint("submit, 1,500 posts: calldata bytes", cd.length);
        emit log_named_uint("submit, 1,500 posts: transaction gas (with the calldata floor)", txGas);
        assertLt(txGas, 1 << 24, "submit must fit Sepolia's per-transaction gas cap");
        assertLt(cd.length, 120_000, "submit must stay under the txpool's 128 KiB transaction limit");

        bytes memory ev = _post(keys[3], run[n - 2].msgId, keccak256("another child of the run's last parent"));
        bytes memory es = _seal(AUX_ID, ev);
        cd = abi.encodeCall(L1SigGate.contest, (ev, es, run, n - 1));
        vm.resumeGasMetering();
        vm.prank(other);
        g0 = gasleft();
        gate.contest(ev, es, run, n - 1);
        used = g0 - gasleft();
        vm.pauseGasMetering();
        (std, floor) = _calldataGas(cd);
        txGas = 21_000 + (std + used > floor ? std + used : floor);
        emit log_named_uint("contest at post 1,500: transaction gas (with the calldata floor)", txGas);
        assertLt(txGas, 1 << 24, "contest must fit Sepolia's per-transaction gas cap");
        assertEq(gate.dispute().kind, 4);
        vm.resumeGasMetering();
    }

    /// (standard calldata gas, EIP-7623 floor: 10 a token, a zero byte 1 token, any other byte 4).
    function _calldataGas(bytes memory cd) internal pure returns (uint256 std, uint256 floor) {
        uint256 z;
        for (uint256 i; i < cd.length; ++i) {
            if (cd[i] == 0) ++z;
        }
        uint256 nz = cd.length - z;
        std = 4 * z + 16 * nz;
        floor = 10 * (z + 4 * nz);
    }

    function test_ForkAlarmRefusals() public {
        (, bytes memory full, L1SigGate.RunPost[] memory run) = _good(0x7, BLOCK, HASH);
        bytes memory ev = _post(keys[3], CP0, keccak256("x"));
        bytes memory s = _seal(AUX_ID, ev);
        vm.expectRevert(L1SigGate.NoPending.selector);
        gate.contest(ev, s, run, 0);
        _submit(full, run);
        // the same post as the run's: no conflict; a parent not in the run; outside the run
        bytes memory same = _post(keys[3], CP0, run[0].msgId);
        s = _seal(AUX_ID, same);
        vm.expectRevert(L1SigGate.NoConflict.selector);
        gate.contest(same, s, run, 0);
        bytes memory off = _post(keys[3], keccak256("elsewhere"), keccak256("x"));
        s = _seal(AUX_ID, off);
        vm.expectRevert(L1SigGate.NotTheSameCheckpoint.selector);
        gate.contest(off, s, run, 0);
        s = _seal(AUX_ID, ev);
        vm.expectRevert(L1SigGate.BadRun.selector);
        gate.contest(ev, s, run, run.length);
        // a published run that is not the pending one
        L1SigGate.RunPost[] memory wrong = _run(0x7, BLOCK);
        wrong[3].msgId = keccak256("no");
        vm.expectRevert(L1SigGate.BadRun.selector);
        gate.contest(ev, s, wrong, 0);
        // not a committee key; an ejected key; another channel
        bytes memory stranger = _post(keccak256("stranger") >> 8, CP0, keccak256("x"));
        s = _seal(AUX_ID, stranger);
        vm.expectRevert(L1SigGate.NotAMember.selector);
        gate.contest(stranger, s, run, 0);
        bytes memory ch = abi.encode(uint256(4), keccak256("other"), keys[3], CP0, keccak256("x"));
        s = _seal(AUX_ID, ch);
        vm.expectRevert(L1SigGate.WrongChannel.selector);
        gate.contest(ch, s, run, 0);
        // after the window: closed
        vm.warp(block.timestamp + WINDOW);
        s = _seal(AUX_ID, ev);
        vm.expectRevert(L1SigGate.ContestWindowClosed.selector);
        gate.contest(ev, s, run, 0);
    }

    /// One fork alarm per key per committee epoch: a single key cannot keep the gate disputed.
    function test_OneAlarmPerKeyPerEpoch() public {
        (, bytes memory full, L1SigGate.RunPost[] memory run) = _good(0x7, BLOCK, HASH);
        _submit(full, run);
        _contest(_post(keys[3], CP0, keccak256("griefer's post")), run, 0);
        _resolveTo(BLOCK, HASH, 0x7); // the honest chain is deep: the update stays
        assertEq(gate.pending().blockHash, HASH);
        bytes memory again = _post(keys[3], CP0, keccak256("griefer's second post"));
        bytes memory s = _seal(AUX_ID, again);
        vm.expectRevert(L1SigGate.AlarmSpent.selector);
        gate.contest(again, s, run, 0);
    }

    // ------------------------------------------------------------------ disputes

    /// A deep checkpoint journal for `h` at `blockId`, from the gate's checkpoint, counted posts `lag` ms
    /// after N.
    function _deep(uint256 signers, uint256 blockId, bytes32 h, uint256 lag) internal view returns (bytes memory) {
        L1SigGate.RunPost[] memory run = _run(signers, blockId);
        L1SigGate.Tail memory t = _t(signers, blockId, h, run);
        t.minCountedTs = TS + lag;
        return _checkpoint(t);
    }

    function _resolveTo(uint256 blockId, bytes32 h, uint256 signers) internal {
        vm.warp(block.timestamp + BOUND);
        bytes memory j = _deep(signers, blockId, h, uint256(BOUND) * 1000);
        gate.resolve(j, _seal(AUX_ID, j));
    }

    function test_ConflictingQuorumIsADisputeNotAHalt() public {
        (bytes memory vj, bytes memory full, L1SigGate.RunPost[] memory run) = _good(0x7, BLOCK, HASH);
        _submit(full, run);
        L1SigGate.RunPost[] memory none = new L1SigGate.RunPost[](0);
        // two keys are not a quorum
        bytes memory two = _checkpoint(_t(0xc, BLOCK, OTHER_HASH, _run(0xc, BLOCK)));
        bytes memory s = _seal(AUX_ID, two);
        vm.expectRevert(L1SigGate.NotAQuorum.selector);
        gate.contest(two, s, none, 0);
        bytes memory same = _checkpoint(_t(0xe, BLOCK, HASH, _run(0xe, BLOCK)));
        s = _seal(AUX_ID, same);
        vm.expectRevert(L1SigGate.NoConflict.selector);
        gate.contest(same, s, none, 0);
        // a quorum on another hash at the same height (an L1 reorg can make honest keys do this)
        _contest(_checkpoint(_t(0xe, BLOCK, OTHER_HASH, _run(0xe, BLOCK))), none, 0);
        assertFalse(gate.halted(), "no permanent halt");
        assertEq(gate.dispute().kind, 3);
        // resolution needs the finality bound to pass and the endorsements to be deep in LEZ time
        bytes memory deepOther = _deep(0xe, BLOCK, OTHER_HASH, uint256(BOUND) * 1000);
        s = _seal(AUX_ID, deepOther);
        vm.expectRevert(L1SigGate.TooEarly.selector);
        gate.resolve(deepOther, s);
        vm.warp(block.timestamp + BOUND);
        bytes memory shallow = _deep(0xe, BLOCK, OTHER_HASH, uint256(BOUND) * 1000 - 1);
        bytes memory s2 = _seal(AUX_ID, shallow);
        vm.expectRevert(L1SigGate.NotDeep.selector);
        gate.resolve(shallow, s2);
        // the reorg settled on OTHER_HASH: the pending update (HASH) is refuted and dropped
        gate.resolve(deepOther, s);
        assertEq(gate.dispute().at, 0);
        assertEq(gate.resolved(uint64(BLOCK)), OTHER_HASH);
        assertEq(gate.pending().acceptedAt, 0);
        assertTrue(gate.refuted(keccak256(abi.encode(BLOCK, HASH))));
        vm.expectRevert(L1SigGate.NoPending.selector);
        gate.finalize(vj);
        // the gate takes updates again
        (, bytes memory again, L1SigGate.RunPost[] memory run2) = _good(0x7, BLOCK, OTHER_HASH);
        _submit(again, run2);
        // a deep checkpoint of ANOTHER hash at the resolved height: two deep conflicting quorums, halt
        bytes memory deepMine = _deep(0x7, BLOCK, HASH, uint256(BOUND) * 1000);
        gate.resolve(deepMine, _seal(AUX_ID, deepMine));
        assertTrue(gate.halted());
    }

    function test_ResolveKeepsThePendingUpdateWithAFreshWindow() public {
        (bytes memory vj, bytes memory full, L1SigGate.RunPost[] memory run) = _good(0x7, BLOCK, HASH);
        _submit(full, run);
        _contest(_post(keys[3], CP0, keccak256("fork")), run, 0);
        _resolveTo(BLOCK, HASH, 0x7);
        L1SigGate.Pending memory p = gate.pending();
        assertEq(p.blockHash, HASH);
        assertEq(p.acceptedAt, block.timestamp, "a fresh window");
        vm.expectRevert(L1SigGate.ContestWindowOpen.selector);
        gate.finalize(vj);
        vm.warp(block.timestamp + WINDOW);
        gate.finalize(vj);
        assertEq(gate.checkpointTipHash(), HASH);
    }

    function test_ResolveRefusals() public {
        bytes memory j = _deep(0x7, BLOCK, HASH, uint256(BOUND) * 1000);
        bytes memory s = _seal(AUX_ID, j);
        vm.expectRevert(L1SigGate.NoDispute.selector);
        gate.resolve(j, s);
        (, bytes memory full, L1SigGate.RunPost[] memory run) = _good(0x7, BLOCK, HASH);
        _submit(full, run);
        _contest(_post(keys[3], CP0, keccak256("fork")), run, 0);
        vm.warp(block.timestamp + BOUND);
        // another height; a non-quorum; counted posts in the future
        bytes memory h2 = _deep(0x7, BLOCK + 1, HASH, uint256(BOUND) * 1000);
        bytes memory s2 = _seal(AUX_ID, h2);
        vm.expectRevert(L1SigGate.NotTheSameCheckpoint.selector);
        gate.resolve(h2, s2);
        bytes memory few = _deep(0x3, BLOCK, HASH, uint256(BOUND) * 1000);
        bytes memory s3 = _seal(AUX_ID, few);
        vm.expectRevert(L1SigGate.NotAQuorum.selector);
        gate.resolve(few, s3);
        bytes memory future = _deep(0x7, BLOCK, HASH, 30 days * 1000);
        bytes memory s4 = _seal(AUX_ID, future);
        vm.expectRevert(L1SigGate.NotDeep.selector);
        gate.resolve(future, s4);
        // a checkpoint that does not start at the gate's checkpoint
        L1SigGate.Tail memory t = _t(0x7, BLOCK, HASH, _run(0x7, BLOCK));
        t.minCountedTs = TS + uint256(BOUND) * 1000;
        t.startParent = keccak256("a made-up parent");
        bytes memory madeUp = _checkpoint(t);
        bytes memory s5 = _seal(AUX_ID, madeUp);
        vm.expectRevert(L1SigGate.WrongStart.selector);
        gate.resolve(madeUp, s5);
    }

    // ------------------------------------------------------------------ era rotation

    function test_EraRotatesWhenAnUpdateWithANewEraQuorumApplies() public {
        (bytes memory vj,, ) = _good(0x7, BLOCK, HASH);
        L1SigGate.RunPost[] memory run = _run(0xe, BLOCK);
        L1SigGate.Tail memory t = _t(0xe, BLOCK, HASH, run);
        t.lastEra = ERA2;
        t.lastEraSigners = 0xe; // keys 1, 2, 3 endorsed in the new format
        bytes memory full = bytes.concat(vj, abi.encode(t));
        _submit(full, run);
        assertTrue(gate.pending().eraChange);
        assertEq(gate.era(), ERA, "not before it applies");
        vm.warp(block.timestamp + WINDOW);
        gate.finalize(vj);
        assertEq(gate.era(), ERA2);
        assertEq(gate.prevEra(), ERA);
        // the next run starts right after N's post, still in the OLD format, and ends in the new one: accepted
        bytes memory vj2 = _vj(v.g2State(), keccak256("after the era"));
        L1SigGate.RunPost[] memory run2 = _run(0x7, BLOCK + 5);
        L1SigGate.Tail memory t2 = _t(0x7, BLOCK + 5, OTHER_HASH, run2);
        t2.era = ERA;
        t2.lastEra = ERA2;
        L1SigGate.Tail memory t3 = _t(0x7, BLOCK + 5, OTHER_HASH, run2);
        t3.era = ERA; // and lastEra = the current era read before the rotation: ERA
        bytes memory bad2 = bytes.concat(vj2, abi.encode(_withLast(t3, ERA)));
        bytes memory sb = _seal(UPDATE_ID, bad2);
        vm.expectRevert(L1SigGate.WrongEra.selector); // a run wholly in the old format after the rotation
        gate.submit(bad2, sb, run2);
        bytes memory next = bytes.concat(vj2, abi.encode(t2));
        _submit(next, run2);
        assertFalse(gate.pending().eraChange);
        bytes memory oldEraRot = bytes.concat(
            abi.encode(uint256(1), CHANNEL, ERA, gate.committeeHash(), bytes32(0), CFG0, keccak256("c"), uint256(7), uint256(2), uint256(320), uint256(1)),
            abi.encodePacked(keys[0])
        );
        bytes memory s = _seal(AUX_ID, oldEraRot);
        vm.expectRevert(L1SigGate.WrongEra.selector);
        gate.stageRotation(oldEraRot, s);
    }

    function _withLast(L1SigGate.Tail memory t, bytes32 last) internal pure returns (L1SigGate.Tail memory) {
        t.lastEra = last;
        return t;
    }

    function test_ResolveKeepAdoptsTheDeepAnchor() public {
        (bytes memory vj, bytes memory full, L1SigGate.RunPost[] memory run) = _good(0x7, BLOCK, HASH);
        _submit(full, run);
        _contest(_post(keys[3], CP0, keccak256("fork")), run, 0);
        vm.warp(block.timestamp + BOUND);
        // the surviving lineage carries the same block N in ANOTHER post
        L1SigGate.Tail memory t = _t(0x7, BLOCK, HASH, _run(0x7, BLOCK));
        t.anchorMsgId = keccak256("the post L1 kept");
        t.minCountedTs = TS + uint256(BOUND) * 1000;
        bytes memory j = _checkpoint(t);
        gate.resolve(j, _seal(AUX_ID, j));
        assertEq(gate.pending().anchorMsgId, keccak256("the post L1 kept"));
        vm.warp(block.timestamp + WINDOW);
        gate.finalize(vj);
        assertEq(gate.checkpointMsg(), keccak256("the post L1 kept"), "the next run starts on the kept lineage");
    }

    // ------------------------------------------------------------------ re-anchor

    function _reanchorJournal(bytes32 anchorMsg, uint256 lag) internal view returns (bytes memory) {
        L1SigGate.Tail memory t = _t(0x7, BLOCK, HASH, _run(0x7, BLOCK));
        t.startParent = gate.prevCheckpointMsg();
        t.startTipId = gate.prevCheckpointTipId();
        t.startTipHash = gate.prevCheckpointTipHash();
        t.anchorMsgId = anchorMsg;
        t.minCountedTs = TS + lag;
        return _checkpoint(t);
    }

    function test_ReanchorMovesAnOrphanedCheckpoint() public {
        // before any applied update there is no previous checkpoint
        bytes memory early = _reanchorJournal(keccak256("kept"), uint256(BOUND) * 1000);
        bytes memory se = _seal(AUX_ID, early);
        vm.expectRevert(L1SigGate.WrongStart.selector);
        gate.reanchor(early, se);
        _apply(0x7, BLOCK, HASH);
        bytes32 orphaned = gate.checkpointMsg();
        assertEq(gate.prevCheckpointMsg(), CP0);
        // a pending update that started at the orphaned post
        (, bytes memory full, L1SigGate.RunPost[] memory run) = _good(0x7, BLOCK + 9, OTHER_HASH);
        _submit(full, run);
        // refusals: the same post; not deep; another block
        bytes memory same = _reanchorJournal(orphaned, uint256(BOUND) * 1000);
        bytes memory s1 = _seal(AUX_ID, same);
        vm.expectRevert(L1SigGate.NoConflict.selector);
        gate.reanchor(same, s1);
        bytes memory shallow = _reanchorJournal(keccak256("kept"), 1000);
        bytes memory s2 = _seal(AUX_ID, shallow);
        vm.expectRevert(L1SigGate.NotDeep.selector);
        gate.reanchor(shallow, s2);
        // the kept lineage, deep: the checkpoint moves and the stale pending update is dropped
        bytes memory j = _reanchorJournal(keccak256("kept"), uint256(BOUND) * 1000);
        gate.reanchor(j, _seal(AUX_ID, j));
        assertEq(gate.checkpointMsg(), keccak256("kept"));
        assertEq(gate.checkpointTipHash(), HASH);
        assertEq(gate.pending().acceptedAt, 0);
        (, bytes memory again, L1SigGate.RunPost[] memory run2) = _good(0x7, BLOCK + 9, OTHER_HASH);
        _submit(again, run2);
    }

    // ------------------------------------------------------------------ rotation (unchanged in kind)

    function test_RotationFollowsTheConfigLineage() public {
        bytes32 oldC = gate.committeeHash();
        bytes32[] memory nk = _keys("next committee", 3);
        nk[0] = keys[2];
        bytes32 cfg1 = keccak256("config 1");
        _stage(_rot(oldC, CFG0, cfg1, 0xb, 2, nk));
        vm.expectRevert(L1SigGate.ContestWindowOpen.selector);
        gate.finalizeRotation(nk);
        vm.warp(block.timestamp + WINDOW);
        vm.expectRevert(L1SigGate.WrongJournal.selector);
        gate.finalizeRotation(keys);
        gate.finalizeRotation(nk);
        assertEq(gate.committeeHash(), gate.committeeHashOf(cfg1, 2, nk));
        assertEq(gate.epoch(), 1);
        // the OLD committee cannot sign after the rotation
        bytes memory vj = _vj(v.g2State(), keccak256("next"));
        L1SigGate.RunPost[] memory run = _run(0x7, BLOCK);
        L1SigGate.Tail memory t = _t(0x7, BLOCK, HASH, run);
        t.committee = oldC;
        t.threshold = T;
        t.size = 4;
        bytes memory oldTail = bytes.concat(vj, abi.encode(t));
        bytes memory s = _seal(UPDATE_ID, oldTail);
        vm.expectRevert(L1SigGate.WrongCommittee.selector);
        gate.submit(oldTail, s, run);
        bytes memory oldRot = _rot(oldC, CFG0, keccak256("rival from the past"), 0x7, 2, nk);
        s = _seal(AUX_ID, oldRot);
        vm.expectRevert(L1SigGate.WrongCommittee.selector);
        gate.stageRotation(oldRot, s);
        // the new committee's 2 of 3 can
        _apply(0x3, BLOCK, HASH);
        // a fork alarm budget is per epoch: rotating again gives keys a new one
        _rotateTo(_keys("third", 4), 3, keccak256("config 2"), 0x5);
        assertEq(gate.epoch(), 2);
    }

    function test_RotationRefusals() public {
        bytes32 c = gate.committeeHash();
        bytes32[] memory nk = _keys("next", 3);
        bytes32 cfg1 = keccak256("config 1");
        bytes[] memory bad = new bytes[](6);
        bytes4[] memory err = new bytes4[](6);
        bad[0] = _rot(keccak256("not the committee"), CFG0, cfg1, 0x7, 2, nk);
        err[0] = L1SigGate.WrongCommittee.selector;
        bad[1] = _rot(c, keccak256("not the tip"), cfg1, 0x7, 2, nk);
        err[1] = L1SigGate.WrongConfig.selector;
        bad[2] = _rot(c, CFG0, cfg1, 0x3, 2, nk);
        err[2] = L1SigGate.BadSignerBitmap.selector;
        bad[3] = _rot(c, CFG0, cfg1, 0xf, 2, nk);
        err[3] = L1SigGate.BadSignerBitmap.selector;
        bad[4] = _rot(c, CFG0, cfg1, 0x7, 4, nk);
        err[4] = L1SigGate.BadJournal.selector;
        bad[5] = abi.encode(uint256(2));
        err[5] = L1SigGate.WrongKind.selector;
        for (uint256 i; i < bad.length; ++i) {
            bytes memory s = _seal(AUX_ID, bad[i]);
            vm.expectRevert(err[i]);
            gate.stageRotation(bad[i], s);
        }
        bytes memory good = _rot(c, CFG0, cfg1, 0x7, 2, nk);
        bytes memory tampered = bytes.concat(good);
        tampered[tampered.length - 1] ^= 0x01;
        bytes memory s2 = _seal(AUX_ID, tampered);
        vm.expectRevert(L1SigGate.BadJournal.selector);
        gate.stageRotation(tampered, s2);
        _stage(good);
        bytes memory gs = _seal(AUX_ID, good);
        vm.expectRevert(L1SigGate.PendingExists.selector);
        gate.stageRotation(good, gs);
    }

    function test_RivalConfigOnOneTipHalts() public {
        bytes32 c = gate.committeeHash();
        bytes32[] memory nk = _keys("next", 3);
        _stage(_rot(c, CFG0, keccak256("config 1"), 0x7, 2, nk));
        L1SigGate.RunPost[] memory none = new L1SigGate.RunPost[](0);
        bytes memory same = _rot(c, CFG0, keccak256("config 1"), 0xe, 2, nk);
        bytes memory s = _seal(AUX_ID, same);
        vm.expectRevert(L1SigGate.NoConflict.selector);
        gate.contest(same, s, none, 0);
        _contest(_rot(c, CFG0, keccak256("config 1, rival"), 0xe, 2, _keys("rival", 3)), none, 0);
        assertTrue(gate.halted());
        vm.expectRevert(L1SigGate.Halted.selector);
        gate.finalizeRotation(nk);
    }

    function test_RotationDropsAPendingUpdate() public {
        _stage(_rot(gate.committeeHash(), CFG0, keccak256("config 1"), 0x7, 2, _keys("next", 3)));
        vm.warp(block.timestamp + 1 hours);
        (bytes memory vj, bytes memory full, L1SigGate.RunPost[] memory run) = _good(0x7, BLOCK, HASH);
        _submit(full, run);
        vm.warp(block.timestamp + WINDOW);
        gate.finalizeRotation(_keys("next", 3));
        assertEq(gate.pending().acceptedAt, 0, "dropped");
        vm.expectRevert(L1SigGate.NoPending.selector);
        gate.finalize(vj);
    }

    function test_UnusableCommitteeStopsUpdatesUntilALaterConfig() public {
        _rotateTo(_keys("two", 2), 1, keccak256("config small"), 0x7);
        assertFalse(gate.usable());
        (, bytes memory full, L1SigGate.RunPost[] memory run) = _good(0x1, BLOCK, HASH);
        bytes memory s = _seal(UPDATE_ID, full);
        vm.expectRevert(L1SigGate.GateDead.selector);
        gate.submit(full, s, run);
        _rotateTo(_keys("four again", 4), 3, keccak256("config big"), 0x2);
        assertTrue(gate.usable());
        (, full, run) = _good(0x7, BLOCK, HASH);
        _submit(full, run);
    }

    function test_EjectionSurvivesRotationAndTwoKillTheGate() public {
        (, bytes memory full, L1SigGate.RunPost[] memory run) = _good(0xf, BLOCK, HASH);
        _submit(full, run);
        _contest(_post(keys[0], run[0].msgId, keccak256("x")), run, 1);
        _contest(_post(keys[1], run[1].msgId, keccak256("y")), run, 2);
        assertEq(gate.activeSigners(), 2);
        assertEq(gate.pending().acceptedAt, 0, "2 of 4 left: cancelled");
        assertTrue(gate.dead());
        bytes32[] memory nk = _keys("next", 3);
        nk[0] = keys[1];
        _rotateTo(nk, 2, keccak256("config 1"), 0x7);
        assertFalse(gate.dead());
        assertEq(gate.activeSigners(), 2);
        (, bytes memory withIt, L1SigGate.RunPost[] memory run2) = _good(0x3, BLOCK + 1, HASH);
        bytes memory s = _seal(UPDATE_ID, withIt);
        vm.expectRevert(L1SigGate.EjectedSigner.selector);
        gate.submit(withIt, s, run2);
        (, bytes memory without, L1SigGate.RunPost[] memory run3) = _good(0x6, BLOCK + 1, HASH);
        _submit(without, run3);
    }

    function test_ReclaimPassesThroughGate() public {
        bytes32 depRoot = v.depositRoot();
        v.windDown();

        address[] memory wd = new address[](1);
        wd[0] = v.GLOBAL();
        bytes32 nextState = keccak256(abi.encode("final-state", v.g2State()));
        bytes memory vj = abi.encode(
            BridgeVault.UpdateJournalV2(
                v.cfgId(),
                v.g2State(),
                nextState,
                new bytes32[](0),
                new BridgeVault.ClaimDelta[](0),
                new BridgeVault.Exit[](0),
                keccak256("claim-acc"),
                0,
                wd,
                uint64(BLOCK)
            )
        );
        L1SigGate.RunPost[] memory run = _run(0x7, BLOCK);
        bytes memory full = bytes.concat(vj, abi.encode(_t(0x7, BLOCK, HASH, run)));
        _submit(full, run);
        vm.warp(block.timestamp + WINDOW);
        gate.finalize(vj);
        assertEq(v.finalState(), nextState);
        assertEq(v.mintStoppedBlock(), BLOCK);

        // Reclaim succeeds through the vault whose verifier is L1SigGate (MockVerifier underneath).
        address recipient = makeAddr("reclaimer");
        bytes32 nf = keccak256("reclaim-nf-0");
        bytes32 digest = sha256(
            abi.encode(v.cfgId(), depRoot, nextState, nf, address(usdc), uint256(100e6), recipient, address(0), uint256(0))
        );
        bytes memory seal = mv.sealFor(RECLAIM_ID, digest);
        v.reclaim(seal, depRoot, nf, address(usdc), 0, recipient, address(0), 0);
        assertEq(usdc.balanceOf(recipient), 100e6);
        assertTrue(v.reclaimNullifierSpent(nf));

        // Unknown image id is still refused.
        vm.expectRevert(L1SigGate.UnknownImage.selector);
        gate.verify("", AUX_ID, bytes32(0));
        vm.expectRevert(L1SigGate.UnknownImage.selector);
        gate.verify("", keccak256("unknown image"), bytes32(0));

        // Update image still reverts UpdateNotThroughGate when not called through finalize.
        bytes32 vjDigest = sha256(vj);
        vm.expectRevert(L1SigGate.UpdateNotThroughGate.selector);
        gate.verify("", UPDATE_ID, vjDigest);
        vm.expectRevert(L1SigGate.UpdateNotThroughGate.selector);
        v.update(vj, "");
    }
}
