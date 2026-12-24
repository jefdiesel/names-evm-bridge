// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.28;

import {Test} from "forge-std/Test.sol";
import {L1SigGate, IL1SigVault} from "../src/L1SigGate.sol";
import {MockVerifier} from "./mocks/Mocks.sol";

/// `runHashOf` at the run lengths the public testnet produces. The checkpoint moves only at finalize, so a gate
/// that keeps up submits runs of at least one contest window of posts: about 50 posts an hour on channel 0404..04
/// (2026-12-20/21), so ~350 at the 7 h floor and ~1,200 at 24 h. The hash must stay linear in the run length.
contract L1SigRunHashTest is Test {
    L1SigGate gate;

    function setUp() public {
        bytes32[] memory k = new bytes32[](5);
        for (uint256 i; i < 5; ++i) {
            k[i] = keccak256(abi.encode("runhash key", i)) >> 8;
        }
        gate = new L1SigGate(
            L1SigGate.Config({
                verifier: new MockVerifier(),
                vault: IL1SigVault(address(0xBEEF)),
                channelId: keccak256("channel"),
                zoneId: keccak256("zone"),
                programId: keccak256("program"),
                updateImageId: keccak256("update"),
                auxImageId: keccak256("aux"),
                releaseImageId: keccak256("release"),
                reclaimImageId: keccak256("reclaim"),
                era: keccak256("era"),
                configTip: keccak256("config tip"),
                threshold: 4,
                keys: k,
                checkpointMsg: keccak256("checkpoint"),
                checkpointTipId: 1,
                checkpointTipHash: keccak256("tip"),
                minQuorum: 3,
                contestWindow: 24 hours,
                l1FinalityBound: 18 hours,
                testOnlyShortWindow: false
            })
        );
    }

    function _run(uint256 n) internal pure returns (L1SigGate.RunPost[] memory r) {
        r = new L1SigGate.RunPost[](n);
        for (uint256 i; i < n; ++i) {
            r[i] = L1SigGate.RunPost({
                entry: (i % 5) | ((i % 3 == 0 ? 1 : 0) << 16), msgId: keccak256(abi.encode("post", i))
            });
        }
    }

    /// The definition (l1sig_core `run_hash`): SHA-256("RFP022/l1sig/run/v1" || (u256be(entry) || msgId)...).
    function _ref(L1SigGate.RunPost[] memory run) internal pure returns (bytes32) {
        bytes memory b = new bytes(19 + 64 * run.length);
        bytes memory tag = "RFP022/l1sig/run/v1";
        for (uint256 i; i < 19; ++i) {
            b[i] = tag[i];
        }
        for (uint256 i; i < run.length; ++i) {
            bytes32 e = bytes32(run[i].entry);
            bytes32 m = run[i].msgId;
            for (uint256 j; j < 32; ++j) {
                b[19 + 64 * i + j] = e[j];
                b[19 + 64 * i + 32 + j] = m[j];
            }
        }
        return sha256(b);
    }

    function _gas(uint256 n) internal view returns (uint256 used, bytes32 h) {
        L1SigGate.RunPost[] memory r = _run(n);
        uint256 g0 = gasleft();
        h = gate.runHashOf(r);
        used = g0 - gasleft();
        assertEq(h, _ref(r), "runHashOf differs from the definition");
    }

    function test_RunHashMatchesTheDefinition() public view {
        for (uint256 n; n <= 9; ++n) {
            _gas(n);
        }
        _gas(64);
    }

    /// 1,500 posts (30 h at today's rate) must cost a small part of a block. Measured with the one-buffer hash
    /// (2026-12-21, call included): 85k gas at 350 posts, 588k at 1,500; growing the buffer post by post had cost
    /// 31M at 350 and 260M at 600, and ran out of gas at 1,500.
    function test_RunHashStaysSmallAtTestnetRunLengths() public {
        (uint256 g350,) = _gas(350);
        (uint256 g1500,) = _gas(1500);
        emit log_named_uint("runHashOf gas, 350 posts", g350);
        emit log_named_uint("runHashOf gas, 1500 posts", g1500);
        assertLt(g350, 150_000, "runHashOf of 350 posts");
        assertLt(g1500, 1_000_000, "runHashOf of 1,500 posts");
    }
}
