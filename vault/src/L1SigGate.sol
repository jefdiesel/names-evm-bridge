// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.28;

import {IRiscZeroVerifier} from "./IRiscZeroVerifier.sol";

/// The vault side the gate drives (`BridgeVault`, unchanged).
interface IL1SigVault {
    function update(bytes calldata journal, bytes calldata seal) external;
    function verifier() external view returns (IRiscZeroVerifier);
    function updateImageId() external view returns (bytes32);
    function cfgId() external view returns (bytes32);
    function g2State() external view returns (bytes32);
}

/// ONE vault's verifier for ACCREDITED checkpoints (branch `seqsig-accredited`: "T distinct accredited
/// keys built on N"). A NEW contract beside v7's `SeqSigGate` (which is deployed and unchanged); the
/// signer set is the LEZ channel's accredited committee on the Logos Blockchain (L1), followed through
/// the channel's configuration history. Never deployed.
///
/// The update image (`outbound_guest_l1sig`) proves the TrustedTip statement AND that a run of L1
/// channel posts starting at this gate's last checkpoint (`checkpointMsg`, the post that carried the
/// last applied update's end block, and that block) reaches the update's end block N, and that at least
/// the committee's threshold of DISTINCT committee keys signed posts at or after N's that extend the LEZ
/// chain from N. Its journal is the vault's `abi.encode(UpdateJournal)` followed by the 19-word tail
/// (`Tail`, 608 bytes).
///
/// - Rotation: the committee commitment (channel, config tip, threshold, keys in L1 order) is rotated by
///   a proven ChannelConfig op signed by exactly the current threshold (`stageRotation`, a window,
///   `finalizeRotation`); an update staged under the old committee is dropped.
/// - Continuity and publication: every update's run starts at `checkpointMsg`, so a forged lineage must
///   branch off a real MsgId the gate already accepted, and the submitter publishes the whole run (each
///   post's MsgId, signer index and whether it is counted) in `submit`'s calldata; `runHash` binds it.
/// - Fork alarm (aux kind 4: one signed post): a committee key's post at a parent inside the pending run,
///   other than the run's own post there. If that run post is a COUNTED post by the same key, the key
///   double-posted: it is ejected (by key bytes, for good) and the update cancelled if it lost its quorum.
///   Otherwise the gate enters a DISPUTE (each key raises at most one alarm per committee epoch).
/// - Conflicting quorum (aux kind 3 at the pending height with another hash): a DISPUTE, not a halt.
/// - Dispute: no submit, finalize or rotation. `resolve` ends it with a DEEP checkpoint after
///   `L1_FINALITY_BOUND`: the committee's threshold of active keys endorsing one hash at that height
///   with every counted post at least `L1_FINALITY_BOUND` later in LEZ time than N. The pending update
///   resumes with a fresh window if it is that hash, else it is refuted. A deep checkpoint of ANOTHER hash
///   at an already resolved height halts the gate for good (that needs the threshold to sign two deep
///   conflicting chains). A second config op on one config tip (aux kind 1) also halts for good.
/// - Era rotation: an update whose last counted posts (at least the threshold of active keys) are in a
///   new fork-digest format moves `era` to it when it is applied; runs may still start in `prevEra`.
/// - Re-anchor: if the post that carried an applied update's end block is orphaned by a reorg, a deep
///   checkpoint from the previous checkpoint to the same block through another post moves the checkpoint.
/// - The contest window has a configurable floor: `L1_FINALITY_BOUND` (>= 1 h) plus `WATCHER_MARGIN`; a
///   shorter one only behind the visible `TEST_ONLY_SHORT_WINDOW`.
///
/// The trust statement: an update counts when a quorum of the channel's accredited committee (as the
/// committee lineage the gate followed names it) endorsed it, bounded by the caps, the contest window and
/// disputes. It is NOT bounded by stake. A threshold of colluding keys can still forge an update; a fork
/// alarm makes that public and delays it by at least the L1 finality bound, and then their own deep
/// checkpoint resolves the dispute their way (see the design note kept in the private repository).
contract L1SigGate is IRiscZeroVerifier {
    struct Config {
        IRiscZeroVerifier verifier;
        IL1SigVault vault;
        /// The LEZ channel id on L1; also the vault's `lezChainId`, so `CFG_ID` binds it.
        bytes32 channelId;
        bytes32 zoneId;
        bytes32 programId;
        bytes32 updateImageId;
        bytes32 auxImageId;
        bytes32 releaseImageId;
        bytes32 reclaimImageId;
        /// The signed format: the L1 fork digest, or zero for node 0.3.4's format (no digest).
        bytes32 era;
        /// The genesis committee: the channel's config tip (zero if not known), threshold, keys in L1 order.
        bytes32 configTip;
        uint16 threshold;
        bytes32[] keys;
        /// The genesis checkpoint: the MsgId of the post that carried the vault's genesis G2 tip block,
        /// and that block (id, hash).
        bytes32 checkpointMsg;
        uint64 checkpointTipId;
        bytes32 checkpointTipHash;
        uint256 minQuorum;
        uint64 contestWindow;
        uint64 l1FinalityBound;
        bool testOnlyShortWindow;
    }

    struct Tail {
        bytes32 committee;
        uint256 threshold;
        uint256 size;
        uint256 signers;
        bytes32 runHash;
        bytes32 channel;
        bytes32 era;
        uint256 blockId;
        bytes32 blockHash;
        bytes32 anchorMsgId;
        bytes32 lastMsgId;
        bytes32 startParent;
        uint256 startTipId;
        bytes32 startTipHash;
        bytes32 lastEra;
        uint256 lastEraSigners;
        uint256 anchorTs;
        uint256 minCountedTs;
        uint256 runLength;
    }

    /// One post of a published run: `entry` = signer index (0xffff: not a committee key) | counted << 16.
    struct RunPost {
        uint256 entry;
        bytes32 msgId;
    }

    /// Word 6 is `blockId` and word 7 `acceptedAt`, as in `SeqSigGate.pending()` (the wallet module reads
    /// word 6).
    struct Pending {
        bytes32 journalDigest;
        bytes32 prevState;
        bytes32 newState;
        bytes32 anchorMsgId;
        bytes32 blockHash;
        uint64 epoch;
        uint64 blockId;
        uint64 acceptedAt;
        uint64 signers;
        bytes32 runHash;
        bytes32 committee;
        bytes32 startParent;
        bytes32 newEra;
        bool eraChange;
    }

    struct PendingRotation {
        bytes32 oldCommittee;
        bytes32 newCommittee;
        bytes32 parentConfig;
        bytes32 newConfig;
        bytes32 keysHash; // keccak256(abi.encode(newKeys))
        uint16 newThreshold;
        uint64 signers;
        uint64 acceptedAt;
    }

    struct Dispute {
        uint64 at;
        uint64 blockId;
        bytes32 pendingHash;
        uint256 kind; // KIND_POST (fork alarm) or KIND_CHECKPOINT (conflicting quorum)
    }

    IRiscZeroVerifier public immutable VERIFIER;
    IL1SigVault public immutable VAULT;
    bytes32 public immutable CFG_ID;
    bytes32 public immutable CHANNEL_ID;
    bytes32 public immutable UPDATE_IMAGE_ID;
    bytes32 public immutable AUX_IMAGE_ID;
    bytes32 public immutable RELEASE_IMAGE_ID;
    bytes32 public immutable RECLAIM_IMAGE_ID;
    /// A committee is usable only with threshold >= MIN_QUORUM (>= 2) and 2 * threshold > size.
    uint256 public immutable MIN_QUORUM;
    uint64 public immutable CONTEST_WINDOW;
    uint64 public immutable L1_FINALITY_BOUND;
    bool public immutable TEST_ONLY_SHORT_WINDOW;

    uint64 public constant WATCHER_MARGIN = 6 hours;
    uint64 public constant MIN_L1_FINALITY_BOUND = 1 hours;
    uint256 public constant MAX_KEYS = 64;
    bytes32 public constant CFG_TAG = keccak256("RFP022/cfg/v1");
    uint256 public constant KIND_ROTATION = 1;
    uint256 public constant KIND_CHECKPOINT = 3;
    uint256 public constant KIND_POST = 4;
    uint256 public constant NOT_A_MEMBER = 0xffff;
    uint256 public constant COUNTED = 1 << 16;

    string public constant KIND =
        "l1sig: RISC Zero verifies every proof; an update needs the threshold of the channel's accredited L1 committee endorsing its LEZ end block on a run from the last checkpoint (in the proof), anyone submits; committee rotated by proven config ops; contest window: double posts eject, fork alarms and conflicting quorums open a dispute that a deep checkpoint resolves";

    uint256 internal constant TAIL = 608;
    uint256 internal constant MIN_VAULT_JOURNAL = 320;
    uint256 internal constant ROTATION_HEAD = 352;
    uint256 internal constant CHECKPOINT_LEN = 640;
    uint256 internal constant POST_LEN = 160;
    uint256 internal constant P = 0x7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffed;
    uint256 internal constant Y8A = 0x7a03ac9277fdc74ec6cc392cfa53202a0f67100d760b3cba4fd84d3d706a17c7;
    uint256 internal constant Y8B = 0x05fc536d880238b13933c6d305acdfd5f098eff289f4c345b027b2c28f95e826;

    // ------------------------------------------------------------------ state

    bytes32 public committeeHash;
    bytes32 public configTip;
    uint16 public committeeThreshold;
    uint64 public epoch;
    bool public usable;
    bool public halted;
    /// The signed format updates and rotations are read in; moved by an applied era rotation.
    bytes32 public era;
    /// The era before the last era rotation: a run that starts in it and ends in `era` is still accepted
    /// (the posts right after the boundary are in the old format).
    bytes32 public prevEra;
    /// The last checkpoint: the post that carried the last applied update's end block, and that block.
    bytes32 public checkpointMsg;
    uint64 public checkpointTipId;
    bytes32 public checkpointTipHash;
    /// The checkpoint before the current one: `reanchor` starts from it.
    bytes32 public prevCheckpointMsg;
    uint64 public prevCheckpointTipId;
    bytes32 public prevCheckpointTipHash;
    bytes32[] internal _keys;
    mapping(bytes32 => bool) public ejected;
    /// epoch + 1 of a key's last fork alarm (one per key per committee epoch).
    mapping(bytes32 => uint64) public alarmEpoch;
    Pending internal _pending;
    PendingRotation internal _rotation;
    Dispute internal _dispute;
    mapping(bytes32 => bool) public refuted;
    /// The hash a dispute at a height was resolved to.
    mapping(uint64 => bytes32) public resolved;

    bytes32 private transient _open;

    error ZeroAddress();
    error BadImmutable();
    error BadCommittee();
    error BadKey(uint256 index);
    error BadQuorum();
    error WindowTooShort();
    error WrongVault();
    error BadJournal();
    error WrongCommittee();
    error WrongChannel();
    error WrongEra();
    error WrongStart();
    error BadRun();
    error BadSignerBitmap();
    error EjectedSigner();
    error WrongConfig();
    error StaleState();
    error NoStateAdvance();
    error PendingExists();
    error NoPending();
    error ContestWindowOpen();
    error ContestWindowClosed();
    error WrongJournal();
    error Refuted();
    error BadEvidence();
    error NotTheSameCheckpoint();
    error NoConflict();
    error NotAQuorum();
    error NotAMember();
    error AlarmSpent();
    error WrongKind();
    error Halted();
    error Disputed();
    error NoDispute();
    error TooEarly();
    error NotDeep();
    error GateDead();
    error StaleCommittee();
    error UnknownImage();
    error UpdateNotThroughGate();
    error OnlySelf();
    error SimulationOk();

    event UpdateAccepted(
        bytes32 journalDigest, bytes32 newState, uint64 blockId, bytes32 blockHash, uint64 signers, uint256 finalizableAt
    );
    event UpdateApplied(bytes32 journalDigest, bytes32 newState, bytes32 checkpointMsg);
    event UpdateDropped(bytes32 journalDigest, uint64 epoch);
    event EraRotated(bytes32 oldEra, bytes32 newEra);
    event RotationStaged(
        bytes32 oldCommittee, bytes32 newCommittee, bytes32 newConfig, uint16 newThreshold, bytes32[] newKeys, uint256 finalizableAt
    );
    event CommitteeRotated(bytes32 committee, bytes32 configTip, uint16 threshold, uint256 size, uint64 epoch, bool usable);
    event Equivocation(bytes32 journalDigest, bytes32 key, bytes32 parent, bool cancelled);
    event DisputeOpened(uint256 kind, uint64 blockId, bytes32 pendingHash, bytes32 by, bytes32 theirs);
    event DisputeResolved(uint64 blockId, bytes32 blockHash, bool pendingKept);
    event Reanchored(bytes32 orphaned, bytes32 kept);
    event GateHalted(uint256 kind, uint64 conflictingQuorum, bytes32 mine, bytes32 theirs);

    constructor(Config memory c) {
        if (address(c.verifier) == address(0) || address(c.vault) == address(0)) revert ZeroAddress();
        if (
            c.updateImageId == bytes32(0) || c.auxImageId == bytes32(0) || c.releaseImageId == bytes32(0)
                || c.reclaimImageId == bytes32(0) || c.updateImageId == c.auxImageId
                || c.updateImageId == c.releaseImageId || c.updateImageId == c.reclaimImageId
                || c.auxImageId == c.releaseImageId || c.auxImageId == c.reclaimImageId
                || c.releaseImageId == c.reclaimImageId || c.channelId == bytes32(0)
        ) revert BadImmutable();
        if (c.minQuorum < 2) revert BadQuorum();
        if (!c.testOnlyShortWindow) {
            if (c.l1FinalityBound < MIN_L1_FINALITY_BOUND) revert WindowTooShort();
            if (uint256(c.contestWindow) < uint256(c.l1FinalityBound) + WATCHER_MARGIN) revert WindowTooShort();
        } else if (c.contestWindow == 0) {
            revert WindowTooShort();
        }
        _checkKeys(c.keys);
        if (c.threshold == 0 || c.threshold > c.keys.length) revert BadCommittee();
        if (c.threshold < c.minQuorum || 2 * uint256(c.threshold) <= c.keys.length) revert BadQuorum();
        VERIFIER = c.verifier;
        VAULT = c.vault;
        CHANNEL_ID = c.channelId;
        CFG_ID = sha256(abi.encodePacked(CFG_TAG, block.chainid, address(c.vault), c.channelId, c.zoneId, c.programId));
        UPDATE_IMAGE_ID = c.updateImageId;
        AUX_IMAGE_ID = c.auxImageId;
        RELEASE_IMAGE_ID = c.releaseImageId;
        RECLAIM_IMAGE_ID = c.reclaimImageId;
        MIN_QUORUM = c.minQuorum;
        CONTEST_WINDOW = c.contestWindow;
        L1_FINALITY_BOUND = c.l1FinalityBound;
        TEST_ONLY_SHORT_WINDOW = c.testOnlyShortWindow;
        era = c.era;
        prevEra = c.era;
        checkpointMsg = c.checkpointMsg;
        checkpointTipId = c.checkpointTipId;
        checkpointTipHash = c.checkpointTipHash;
        _keys = c.keys;
        configTip = c.configTip;
        committeeThreshold = c.threshold;
        committeeHash = committeeHashOf(c.configTip, c.threshold, c.keys);
        usable = true;
        emit CommitteeRotated(committeeHash, c.configTip, c.threshold, c.keys.length, 0, true);
    }

    /// The era at deploy time is not kept separately; `ERA()` is the current `era` (v1's name).
    function ERA() external view returns (bytes32) {
        return era;
    }

    /// `SHA-256("RFP022/l1sig/committee/v1" || channel || configTip || u16be(threshold) || u16be(n) || keys)`.
    function committeeHashOf(bytes32 tip, uint16 threshold, bytes32[] memory keys) public view returns (bytes32) {
        return sha256(abi.encodePacked("RFP022/l1sig/committee/v1", CHANNEL_ID, tip, threshold, uint16(keys.length), keys));
    }

    /// `SHA-256("RFP022/l1sig/run/v1" || (u256be(entry) || msgId)...)` (l1sig_core `run_hash`).
    /// One buffer, the run copied in as it sits in calldata (RunPost is two static words, so the array's
    /// elements are its 64-byte entries back to back): linear in the run's length. A gate that keeps up submits
    /// runs of at least one contest window of posts (~50 an hour on the public testnet), and growing the buffer
    /// post by post cost 31M gas at 350 posts and 260M at 600.
    function runHashOf(RunPost[] calldata run) public pure returns (bytes32) {
        bytes memory tag = "RFP022/l1sig/run/v1";
        bytes memory b = new bytes(tag.length + 64 * run.length);
        assembly ("memory-safe") {
            let p := add(b, 32)
            mstore(p, mload(add(tag, 32))) // the tag (19 bytes; the rest of this word is overwritten, or past b's length)
            calldatacopy(add(p, mload(tag)), run.offset, mul(run.length, 64))
        }
        return sha256(b);
    }

    function keyOk(bytes32 key) public pure returns (bool) {
        uint256 le;
        for (uint256 i; i < 32; ++i) {
            le |= uint256(uint8(key[i])) << (8 * i);
        }
        uint256 y = le & ((1 << 255) - 1);
        return y < P && y != 0 && y != 1 && y != P - 1 && y != Y8A && y != Y8B;
    }

    function _checkKeys(bytes32[] memory keys) internal pure {
        uint256 n = keys.length;
        if (n == 0 || n > MAX_KEYS) revert BadCommittee();
        for (uint256 i; i < n; ++i) {
            if (!keyOk(keys[i])) revert BadKey(i);
            for (uint256 j; j < i; ++j) {
                if (keys[j] == keys[i]) revert BadCommittee();
            }
        }
    }

    /// The checks a tail shares with a checkpoint journal: committee, channel, the start at this gate's
    /// checkpoint, a quorum of active signers within the committee.
    function _checkTail(Tail memory t) internal view {
        if (t.committee != committeeHash || t.threshold != committeeThreshold || t.size != _keys.length) {
            revert WrongCommittee();
        }
        if (t.channel != CHANNEL_ID) revert WrongChannel();
        if (t.era != era && !(t.era == prevEra && t.lastEra == era)) revert WrongEra();
        if (t.startParent != checkpointMsg || t.startTipId != checkpointTipId || t.startTipHash != checkpointTipHash) {
            revert WrongStart();
        }
        if (t.signers >> t.size != 0 || t.lastEraSigners & ~t.signers != 0) revert BadSignerBitmap();
        if (t.blockId > type(uint64).max) revert BadJournal();
    }

    // ------------------------------------------------------------------ updates

    /// Anyone: stage an update. `journal` is the update guest's whole journal, `seal` its proof, `run` the
    /// whole run of posts it covers (published here, so that anyone can check it against L1).
    function submit(bytes calldata journal, bytes calldata seal, RunPost[] calldata run) external {
        if (halted) revert Halted();
        if (_dispute.at != 0) revert Disputed();
        if (!usable || activeSigners() < committeeThreshold) revert GateDead();
        if (_pending.acceptedAt != 0) revert PendingExists();
        if (
            address(VAULT.verifier()) != address(this) || VAULT.updateImageId() != UPDATE_IMAGE_ID
                || VAULT.cfgId() != CFG_ID
        ) revert WrongVault();
        uint256 n = journal.length;
        if (n < MIN_VAULT_JOURNAL + TAIL) revert BadJournal();
        Tail memory t = abi.decode(journal[n - TAIL:], (Tail));
        _checkTail(t);
        if (_popcount(t.signers) < committeeThreshold) revert BadSignerBitmap();
        if (_countActive(t.signers) != _popcount(t.signers)) revert EjectedSigner();
        if (t.runLength != run.length || runHashOf(run) != t.runHash) revert BadRun();
        bool eraChange = t.lastEra != era;
        if (eraChange && _countActive(t.lastEraSigners) < committeeThreshold) revert NotAQuorum();
        if (refuted[keccak256(abi.encode(t.blockId, t.blockHash))]) revert Refuted();
        VERIFIER.verify(seal, UPDATE_IMAGE_ID, sha256(journal));

        bytes calldata vj = journal[:n - TAIL];
        bytes32 prev = bytes32(vj[64:96]);
        bytes32 next = bytes32(vj[96:128]);
        if (bytes32(vj[32:64]) != CFG_ID) revert WrongConfig();
        if (prev != VAULT.g2State()) revert StaleState();
        if (next == prev) revert NoStateAdvance();
        bytes32 digest = sha256(vj);
        _bubbleUnlessOk(vj);

        _pending = Pending({
            journalDigest: digest,
            prevState: prev,
            newState: next,
            anchorMsgId: t.anchorMsgId,
            blockHash: t.blockHash,
            epoch: epoch,
            blockId: uint64(t.blockId),
            acceptedAt: uint64(block.timestamp),
            signers: uint64(t.signers),
            runHash: t.runHash,
            committee: t.committee,
            startParent: t.startParent,
            newEra: t.lastEra,
            eraChange: eraChange
        });
        emit UpdateAccepted(digest, next, uint64(t.blockId), t.blockHash, uint64(t.signers), block.timestamp + CONTEST_WINDOW);
    }

    /// Anyone, once the window has passed: apply the pending update (`vaultJournal`: the vault part). The
    /// post that carried its end block becomes the checkpoint the next run starts from.
    function finalize(bytes calldata vaultJournal) external {
        if (halted) revert Halted();
        if (_dispute.at != 0) revert Disputed();
        Pending memory p = _pending;
        if (p.acceptedAt == 0) revert NoPending();
        if (block.timestamp < uint256(p.acceptedAt) + CONTEST_WINDOW) revert ContestWindowOpen();
        if (p.epoch != epoch) revert StaleCommittee();
        if (sha256(vaultJournal) != p.journalDigest) revert WrongJournal();
        delete _pending;
        prevCheckpointMsg = checkpointMsg;
        prevCheckpointTipId = checkpointTipId;
        prevCheckpointTipHash = checkpointTipHash;
        checkpointMsg = p.anchorMsgId;
        checkpointTipId = p.blockId;
        checkpointTipHash = p.blockHash;
        if (p.eraChange) {
            emit EraRotated(era, p.newEra);
            prevEra = era;
            era = p.newEra;
        }
        _open = keccak256(abi.encode(address(VAULT), p.journalDigest));
        VAULT.update(vaultJournal, "");
        _open = bytes32(0);
        emit UpdateApplied(p.journalDigest, p.newState, p.anchorMsgId);
    }

    // ------------------------------------------------------------------ rotations

    function stageRotation(bytes calldata journal, bytes calldata seal) external {
        if (halted) revert Halted();
        if (_dispute.at != 0) revert Disputed();
        if (_rotation.acceptedAt != 0) revert PendingExists();
        (PendingRotation memory r, bytes32[] memory newKeys) = _readRotation(journal);
        if (r.oldCommittee != committeeHash) revert WrongCommittee();
        if (r.parentConfig != configTip) revert WrongConfig();
        if (_popcount(r.signers) != committeeThreshold || uint256(r.signers) >> _keys.length != 0) revert BadSignerBitmap();
        VERIFIER.verify(seal, AUX_IMAGE_ID, sha256(journal));
        r.acceptedAt = uint64(block.timestamp);
        _rotation = r;
        emit RotationStaged(r.oldCommittee, r.newCommittee, r.newConfig, r.newThreshold, newKeys, block.timestamp + CONTEST_WINDOW);
    }

    function finalizeRotation(bytes32[] calldata newKeys) external {
        if (halted) revert Halted();
        if (_dispute.at != 0) revert Disputed();
        PendingRotation memory r = _rotation;
        if (r.acceptedAt == 0) revert NoPending();
        if (block.timestamp < uint256(r.acceptedAt) + CONTEST_WINDOW) revert ContestWindowOpen();
        if (keccak256(abi.encode(newKeys)) != r.keysHash) revert WrongJournal();
        delete _rotation;
        if (_pending.acceptedAt != 0) {
            emit UpdateDropped(_pending.journalDigest, _pending.epoch);
            delete _pending;
        }
        _keys = newKeys;
        committeeHash = r.newCommittee;
        configTip = r.newConfig;
        committeeThreshold = r.newThreshold;
        epoch += 1;
        usable = r.newThreshold >= MIN_QUORUM && 2 * uint256(r.newThreshold) > newKeys.length;
        emit CommitteeRotated(r.newCommittee, r.newConfig, r.newThreshold, newKeys.length, epoch, usable);
    }

    function _readRotation(bytes calldata j) internal view returns (PendingRotation memory r, bytes32[] memory keys) {
        if (j.length < ROTATION_HEAD || uint256(bytes32(j[0:32])) != KIND_ROTATION) revert WrongKind();
        if (bytes32(j[32:64]) != CHANNEL_ID) revert WrongChannel();
        if (bytes32(j[64:96]) != era) revert WrongEra();
        uint256 t = uint256(bytes32(j[256:288]));
        uint256 n = uint256(bytes32(j[320:352]));
        if (uint256(bytes32(j[288:320])) != 320 || n == 0 || n > MAX_KEYS || j.length != ROTATION_HEAD + 32 * n) {
            revert BadJournal();
        }
        if (t == 0 || t > n) revert BadJournal();
        keys = new bytes32[](n);
        for (uint256 i; i < n; ++i) {
            keys[i] = bytes32(j[ROTATION_HEAD + 32 * i:ROTATION_HEAD + 32 * i + 32]);
        }
        r.oldCommittee = bytes32(j[96:128]);
        r.newCommittee = bytes32(j[128:160]);
        r.parentConfig = bytes32(j[160:192]);
        r.newConfig = bytes32(j[192:224]);
        if (uint256(bytes32(j[224:256])) >> 64 != 0) revert BadSignerBitmap();
        r.signers = uint64(uint256(bytes32(j[224:256])));
        // forge-lint: disable-next-line(unsafe-typecast)
        r.newThreshold = uint16(t); // t <= n <= 64, checked above
        r.keysHash = keccak256(abi.encode(keys));
        if (committeeHashOf(r.newConfig, r.newThreshold, keys) != r.newCommittee) revert BadJournal();
    }

    // ------------------------------------------------------------------ contest

    /// Anyone, inside the window of what it contests. `evidence` is an aux journal, `seal` its proof.
    /// - kind 4 (one signed post) against the pending update: `run` = the run published at submit, `at`
    ///   = the position of the run post the evidence competes with (same parent, another MsgId).
    /// - kind 3 (checkpoint) against the pending update: another hash at its height, by a quorum.
    /// - kind 1 (rotation) against the pending rotation: another config op on the same config tip.
    function contest(bytes calldata evidence, bytes calldata seal, RunPost[] calldata run, uint256 at) external {
        if (halted) revert Halted();
        if (_dispute.at != 0) revert Disputed();
        if (evidence.length < 32) revert WrongKind();
        uint256 kind = uint256(bytes32(evidence[0:32]));
        if (kind == KIND_POST) _contestPost(evidence, seal, run, at);
        else if (kind == KIND_CHECKPOINT) _contestCheckpoint(evidence, seal);
        else if (kind == KIND_ROTATION) _contestRotation(evidence, seal);
        else revert WrongKind();
    }

    function _openPending() internal view returns (Pending memory p) {
        p = _pending;
        if (p.acceptedAt == 0) revert NoPending();
        if (block.timestamp >= uint256(p.acceptedAt) + CONTEST_WINDOW) revert ContestWindowClosed();
    }

    function _contestPost(bytes calldata e, bytes calldata seal, RunPost[] calldata run, uint256 at) internal {
        Pending memory p = _openPending();
        if (e.length != POST_LEN) revert BadEvidence();
        (, bytes32 channel, bytes32 key, bytes32 parent, bytes32 msgId) = abi.decode(e, (uint256, bytes32, bytes32, bytes32, bytes32));
        if (channel != CHANNEL_ID) revert WrongChannel();
        if (runHashOf(run) != p.runHash || at >= run.length) revert BadRun();
        bytes32 runParent = at == 0 ? p.startParent : run[at - 1].msgId;
        if (parent != runParent) revert NotTheSameCheckpoint();
        if (msgId == run[at].msgId) revert NoConflict();
        uint256 n = _keys.length;
        uint256 member = NOT_A_MEMBER;
        for (uint256 i; i < n; ++i) {
            if (_keys[i] == key) {
                member = i;
                break;
            }
        }
        if (member == NOT_A_MEMBER || ejected[key]) revert NotAMember();
        VERIFIER.verify(seal, AUX_IMAGE_ID, sha256(e));
        uint256 entry = run[at].entry;
        if (entry & COUNTED != 0 && entry & 0xffff == member) {
            // the same key signed the run's counted post at this parent and another one: a double post
            ejected[key] = true;
            bool cancelled = _countActive(p.signers) < committeeThreshold;
            if (cancelled) {
                refuted[keccak256(abi.encode(uint256(p.blockId), p.blockHash))] = true;
                delete _pending;
            }
            emit Equivocation(p.journalDigest, key, parent, cancelled);
            return;
        }
        // two posts at one parent by different keys (or the run post is not counted): a fork alarm
        if (alarmEpoch[key] == epoch + 1) revert AlarmSpent();
        alarmEpoch[key] = epoch + 1;
        _dispute = Dispute({at: uint64(block.timestamp), blockId: p.blockId, pendingHash: p.blockHash, kind: KIND_POST});
        emit DisputeOpened(KIND_POST, p.blockId, p.blockHash, key, msgId);
    }

    function _contestCheckpoint(bytes calldata e, bytes calldata seal) internal {
        Pending memory p = _openPending();
        if (e.length != CHECKPOINT_LEN) revert BadEvidence();
        Tail memory t = abi.decode(e[32:], (Tail));
        _checkTail(t);
        if (t.committee != p.committee) revert WrongCommittee();
        if (t.blockId != p.blockId) revert NotTheSameCheckpoint();
        if (t.blockHash == p.blockHash) revert NoConflict();
        if (_countActive(t.signers) < committeeThreshold) revert NotAQuorum();
        VERIFIER.verify(seal, AUX_IMAGE_ID, sha256(e));
        _dispute = Dispute({at: uint64(block.timestamp), blockId: p.blockId, pendingHash: p.blockHash, kind: KIND_CHECKPOINT});
        emit DisputeOpened(KIND_CHECKPOINT, p.blockId, p.blockHash, bytes32(t.signers), t.blockHash);
    }

    function _contestRotation(bytes calldata e, bytes calldata seal) internal {
        PendingRotation memory r = _rotation;
        if (r.acceptedAt == 0) revert NoPending();
        if (block.timestamp >= uint256(r.acceptedAt) + CONTEST_WINDOW) revert ContestWindowClosed();
        (PendingRotation memory x,) = _readRotation(e);
        if (x.oldCommittee != r.oldCommittee || x.parentConfig != r.parentConfig) revert NotTheSameCheckpoint();
        if (x.newConfig == r.newConfig) revert NoConflict();
        if (_popcount(x.signers) != committeeThreshold) revert NotAQuorum();
        VERIFIER.verify(seal, AUX_IMAGE_ID, sha256(e));
        halted = true;
        delete _rotation;
        delete _pending;
        emit GateHalted(KIND_ROTATION, x.signers, r.newConfig, x.newConfig);
    }

    // ------------------------------------------------------------------ disputes

    /// Anyone, at least `L1_FINALITY_BOUND` after a dispute opened: a DEEP checkpoint (aux kind 3) at the
    /// disputed height, from this gate's checkpoint, by the threshold of active keys, every counted post at
    /// least `L1_FINALITY_BOUND` after N in LEZ time (and not in the future). It names the hash the height
    /// resolves to. Without an open dispute, a deep checkpoint of another hash at a resolved height halts
    /// the gate for good.
    function resolve(bytes calldata journal, bytes calldata seal) external {
        if (halted) revert Halted();
        if (journal.length != CHECKPOINT_LEN || uint256(bytes32(journal[0:32])) != KIND_CHECKPOINT) revert WrongKind();
        Tail memory t = abi.decode(journal[32:], (Tail));
        _checkTail(t);
        if (_countActive(t.signers) < committeeThreshold) revert NotAQuorum();
        if (t.minCountedTs < t.anchorTs + uint256(L1_FINALITY_BOUND) * 1000 || t.minCountedTs > block.timestamp * 1000) {
            revert NotDeep();
        }
        Dispute memory d = _dispute;
        if (d.at == 0) {
            bytes32 earlier = resolved[uint64(t.blockId)];
            if (earlier == bytes32(0)) revert NoDispute();
            if (earlier == t.blockHash) revert NoConflict();
            VERIFIER.verify(seal, AUX_IMAGE_ID, sha256(journal));
            halted = true;
            delete _pending;
            emit GateHalted(KIND_CHECKPOINT, uint64(t.signers), earlier, t.blockHash);
            return;
        }
        if (block.timestamp < uint256(d.at) + L1_FINALITY_BOUND) revert TooEarly();
        if (t.blockId != d.blockId) revert NotTheSameCheckpoint();
        VERIFIER.verify(seal, AUX_IMAGE_ID, sha256(journal));
        delete _dispute;
        resolved[d.blockId] = t.blockHash;
        bool kept = t.blockHash == d.pendingHash && _pending.acceptedAt != 0;
        if (kept) {
            _pending.acceptedAt = uint64(block.timestamp); // a fresh window
            // After a reorg the surviving lineage may carry the same block N in another post: the next run
            // must start from the post the deep (finalized) lineage carries.
            _pending.anchorMsgId = t.anchorMsgId;
        } else if (_pending.acceptedAt != 0) {
            refuted[keccak256(abi.encode(uint256(d.blockId), d.pendingHash))] = true;
            delete _pending;
        }
        emit DisputeResolved(d.blockId, t.blockHash, kept);
    }

    /// Anyone: move the current checkpoint onto the lineage L1 kept. After a reorg, the post that carried an
    /// applied update's end block can be orphaned while the surviving lineage carries the same block in
    /// another post; then no honest run starts at `checkpointMsg` and the gate would stall. `journal` is a
    /// DEEP checkpoint (aux kind 3) from the PREVIOUS checkpoint to the current checkpoint block (same id
    /// and hash) through another post: `checkpointMsg` becomes that post. No pending update survives it
    /// (it started at the orphaned post).
    function reanchor(bytes calldata journal, bytes calldata seal) external {
        if (halted) revert Halted();
        if (_dispute.at != 0) revert Disputed();
        if (journal.length != CHECKPOINT_LEN || uint256(bytes32(journal[0:32])) != KIND_CHECKPOINT) revert WrongKind();
        Tail memory t = abi.decode(journal[32:], (Tail));
        if (t.committee != committeeHash || t.threshold != committeeThreshold || t.size != _keys.length) {
            revert WrongCommittee();
        }
        if (t.channel != CHANNEL_ID) revert WrongChannel();
        if (t.era != era && t.era != prevEra) revert WrongEra();
        if (
            prevCheckpointMsg == bytes32(0) || t.startParent != prevCheckpointMsg || t.startTipId != prevCheckpointTipId
                || t.startTipHash != prevCheckpointTipHash
        ) revert WrongStart();
        if (t.blockId != checkpointTipId || t.blockHash != checkpointTipHash) revert NotTheSameCheckpoint();
        if (t.anchorMsgId == checkpointMsg) revert NoConflict();
        if (t.signers >> t.size != 0 || _countActive(t.signers) < committeeThreshold) revert NotAQuorum();
        if (t.minCountedTs < t.anchorTs + uint256(L1_FINALITY_BOUND) * 1000 || t.minCountedTs > block.timestamp * 1000) {
            revert NotDeep();
        }
        VERIFIER.verify(seal, AUX_IMAGE_ID, sha256(journal));
        emit Reanchored(checkpointMsg, t.anchorMsgId);
        checkpointMsg = t.anchorMsgId;
        if (_pending.acceptedAt != 0) {
            emit UpdateDropped(_pending.journalDigest, _pending.epoch);
            delete _pending;
        }
    }

    // ------------------------------------------------------------------ simulation

    function simulate(bytes calldata vaultJournal) external {
        if (msg.sender != address(this)) revert OnlySelf();
        _open = keccak256(abi.encode(address(VAULT), sha256(vaultJournal)));
        VAULT.update(vaultJournal, "");
        revert SimulationOk();
    }

    function _bubbleUnlessOk(bytes calldata vaultJournal) internal {
        try this.simulate(vaultJournal) {}
        catch (bytes memory r) {
            if (r.length >= 4 && bytes4(r) == SimulationOk.selector) return;
            assembly ("memory-safe") {
                revert(add(r, 32), mload(r))
            }
        }
    }

    // ------------------------------------------------------------------ IRiscZeroVerifier

    function verify(bytes calldata seal, bytes32 imageId, bytes32 journalDigest) external view {
        if (imageId == UPDATE_IMAGE_ID) {
            if (msg.sender != address(VAULT) || _open != keccak256(abi.encode(msg.sender, journalDigest))) {
                revert UpdateNotThroughGate();
            }
            return;
        }
        if (imageId != RELEASE_IMAGE_ID && imageId != RECLAIM_IMAGE_ID) revert UnknownImage();
        VERIFIER.verify(seal, imageId, journalDigest);
    }

    // ------------------------------------------------------------------ views

    function pending() external view returns (Pending memory) {
        return _pending;
    }

    function pendingRotation() external view returns (PendingRotation memory) {
        return _rotation;
    }

    function dispute() external view returns (Dispute memory) {
        return _dispute;
    }

    function committeeKeys() external view returns (bytes32[] memory) {
        return _keys;
    }

    function finalizableAt() external view returns (uint256) {
        uint64 at = _pending.acceptedAt;
        return at == 0 ? 0 : uint256(at) + CONTEST_WINDOW;
    }

    function rotationFinalizableAt() external view returns (uint256) {
        uint64 at = _rotation.acceptedAt;
        return at == 0 ? 0 : uint256(at) + CONTEST_WINDOW;
    }

    function activeSigners() public view returns (uint256 c) {
        uint256 n = _keys.length;
        for (uint256 i; i < n; ++i) {
            if (!ejected[_keys[i]]) ++c;
        }
    }

    function dead() external view returns (bool) {
        return halted || !usable || activeSigners() < committeeThreshold;
    }

    function _countActive(uint256 bitmap) internal view returns (uint256 c) {
        uint256 n = _keys.length;
        for (uint256 i; i < n; ++i) {
            // forge-lint: disable-next-line(incorrect-shift)
            if (bitmap & (1 << i) != 0 && !ejected[_keys[i]]) ++c;
        }
    }

    function _popcount(uint256 x) internal pure returns (uint256 c) {
        while (x != 0) {
            x &= x - 1;
            ++c;
        }
    }
}
