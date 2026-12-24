// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.28;

import {Test, console} from "forge-std/Test.sol";
import {IRiscZeroVerifier} from "../src/IRiscZeroVerifier.sol";
import {L1SigGate, IL1SigVault} from "../src/L1SigGate.sol";

/// A REAL Groth16 seal of one of the accredited route's guests against RISC Zero's RiscZeroGroth16Verifier
/// 3.1.0 on a Sepolia fork, then through an L1SigGate in front of that verifier. The seals in
/// test/fixtures/real-seals/ were proved on Colab CPU runtimes and wrapped to Groth16 on the CPU with RISC Zero's
/// prover image (run through scripts/repro-chroot): the update and aux images by
/// lez-bridge/outbound-l1sig/colab-prove.sh, the release and reclaim images by outbound_host and reclaim_host
/// with --prove (their README). Skipped unless both are set:
///
///   SEPOLIA_FORK_RPC=https://sepolia.gateway.tenderly.co L1SIG_SEAL_DIR=test/fixtures/real-seals/<name> \
///     forge test --mc L1SigRealSealTest
///
/// <name>/ holds seal.hex (selector | seal, as the verifier takes it), journal.hex, and image-id.txt (the id
/// it was proved under).
contract L1SigRealSealTest is Test {
    address constant V3_1 = 0x8c915b5071206C6E328BC18529586c513408aB3b;
    bytes4 constant VERIFICATION_FAILED = 0x439cc0cd; // RISC Zero's VerificationFailed()

    bytes seal;
    bytes journal;
    bytes32 image;

    function setUp() public {
        string memory rpc = vm.envOr("SEPOLIA_FORK_RPC", string(""));
        string memory dir = vm.envOr("L1SIG_SEAL_DIR", string(""));
        if (bytes(rpc).length == 0 || bytes(dir).length == 0) {
            console.log("skipped: set SEPOLIA_FORK_RPC and L1SIG_SEAL_DIR");
            vm.skip(true);
        }
        vm.createSelectFork(rpc);
        seal = vm.parseBytes(vm.trim(vm.readFile(string.concat(dir, "/seal.hex"))));
        journal = vm.parseBytes(vm.trim(vm.readFile(string.concat(dir, "/journal.hex"))));
        image = vm.parseBytes32(vm.trim(vm.readFile(string.concat(dir, "/image-id.txt"))));
        assertEq(bytes4(seal), bytes4(0xe71e6620), "the seal is not for the 3.1.0 Groth16 verifier");
        assertEq(seal.length, 260, "selector + 256-byte Groth16 proof");
        assertGt(V3_1.code.length, 0, "no verifier at the 3.1.0 address on this fork");
    }

    function test_RealSealOnRiscZeroVerifier() public view {
        IRiscZeroVerifier(V3_1).verify(seal, image, sha256(journal));
    }

    // Digests are computed BEFORE vm.expectRevert: sha256 is a call (precompile 0x02), and expectRevert applies
    // to the next call, which would be that one.
    function test_AnotherJournalOrImageFails() public {
        bytes32 otherJournal = sha256(abi.encodePacked(journal, uint8(0)));
        bytes32 digest = sha256(journal);
        vm.expectRevert(VERIFICATION_FAILED);
        IRiscZeroVerifier(V3_1).verify(seal, image, otherJournal);
        vm.expectRevert(VERIFICATION_FAILED);
        IRiscZeroVerifier(V3_1).verify(seal, keccak256("another image"), digest);
    }

    /// The gate hands release and reclaim seals straight to RISC Zero's verifier; an update-image seal
    /// only inside its own submit (the vault's call), so the same real seal is refused on its own; an image
    /// the gate does not pin is refused before the verifier.
    function test_ThroughTheGate() public {
        bytes32 digest = sha256(journal);
        bytes32 otherJournal = sha256(abi.encodePacked(journal, uint8(0)));
        L1SigGate asRelease = new L1SigGate(_cfg(keccak256("update"), image, keccak256("reclaim")));
        asRelease.verify(seal, image, digest);
        vm.expectRevert(VERIFICATION_FAILED);
        asRelease.verify(seal, image, otherJournal);
        L1SigGate asReclaim = new L1SigGate(_cfg(keccak256("update"), keccak256("release"), image));
        asReclaim.verify(seal, image, digest);
        vm.expectRevert(VERIFICATION_FAILED);
        asReclaim.verify(seal, image, otherJournal);
        L1SigGate asUpdate = new L1SigGate(_cfg(image, keccak256("release"), keccak256("reclaim")));
        vm.expectRevert(L1SigGate.UpdateNotThroughGate.selector);
        asUpdate.verify(seal, image, digest);
        L1SigGate notPinned = new L1SigGate(_cfg(keccak256("update"), keccak256("release"), keccak256("reclaim")));
        vm.expectRevert(L1SigGate.UnknownImage.selector);
        notPinned.verify(seal, image, digest);
    }

    function _cfg(bytes32 updateId, bytes32 releaseId, bytes32 reclaimId) internal pure returns (L1SigGate.Config memory c) {
        bytes32[] memory k = new bytes32[](3);
        for (uint256 i; i < 3; ++i) k[i] = keccak256(abi.encode("real-seal test key", i)) >> 8;
        c = L1SigGate.Config({
            verifier: IRiscZeroVerifier(V3_1),
            vault: IL1SigVault(address(0xDEAD)),
            channelId: keccak256("channel"),
            zoneId: keccak256("zone"),
            programId: keccak256("program"),
            updateImageId: updateId,
            auxImageId: keccak256("aux"),
            releaseImageId: releaseId,
            reclaimImageId: reclaimId,
            era: keccak256("era"),
            configTip: keccak256("config tip"),
            threshold: 2,
            keys: k,
            checkpointMsg: keccak256("checkpoint"),
            checkpointTipId: 1,
            checkpointTipHash: keccak256("tip"),
            minQuorum: 2,
            contestWindow: 7 hours,
            l1FinalityBound: 1 hours,
            testOnlyShortWindow: false
        });
    }
}
