// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.24;

/// Pure helper library linked externally by `BridgeVault` (deployed once, zero storage access).
/// Holds the depth-32 SHA-256 zero-hash table and pure tree hashing, V2 update-journal tail
/// decoding, and pure admin parameter validation so the merged vault stays well under EIP-170.
library BridgeVaultLib {
    uint256 internal constant DEPTH = 32;
    uint256 internal constant MAX_FEE_BPS = 200;
    uint256 internal constant MAX_DENOMS = 8;
    uint256 internal constant MAX_RELAY_FEES = 4;
    address internal constant GLOBAL = address(type(uint160).max);
    bytes32 internal constant CFG_TAG = keccak256("RFP022/cfg/v1");

    /// zeros[i] = root of an empty SHA-256 subtree of height i (zeros[0] = 0x00..00).
    bytes internal constant ZEROS =
        hex"0000000000000000000000000000000000000000000000000000000000000000f5a5fd42d16a20302798ef6ed309979b43003d2320d9f0e8ea9831a92759fb4bdb56114e00fdd4c1f85c892bf35ac9a89289aaecb1ebd0a96cde606a748b5d71c78009fdf07fc56a11f122370658a353aaa542ed63e44c4bc15ff4cd105ab33c536d98837f2dd165a55d5eeae91485954472d56f246df256bf3cae19352a123c9efde052aa15429fae05bad4d0b1d7c64da64d03d7a1854a588c2cb8430c0d30d88ddfeed400a8755596b21942c1497e114c302e6118290f91e6772976041fa187eb0ddba57e35f6d286673802a4af5975e22506c7cf4c64bb6be5ee11527f2c26846476fd5fc54a5d43385167c95144f2643f533cc85bb9d16b782f8d7db193506d86582d252405b840018792cad2bf1259f1ef5aa5f887e13cb2f0094f51e1ffff0ad7e659772f9534c195c815efc4014ef1e1daed4404c06385d11192e92b6cf04127db05441cd833107a52be852868890e4317e6a02ab47683aa75964220b7d05f875f140027ef5118a2247bbb84ce8f2f0f1123623085daf7960c329f5fdf6af5f5bbdb6be9ef8aa618e4bf8073960867171e29676f8b284dea6a08a85eb58d900f5e182e3c50ef74969ea16c7726c549757cc23523c369587da7293784d49a7502ffcfb0340b1d7885688500ca308161a7f96b62df9d083b71fcc8f2bb8fe6b1689256c0d385f42f5bbe2027a22c1996e110ba97c171d3e5948de92beb8d0d63c39ebade8509e0ae3c9c3876fb5fa112be18f905ecacfecb92057603ab95eec8b2e541cad4e91de38385f2e046619f54496c2382cb6cacd5b98c26f5a4f893e908917775b62bff23294dbbe3a1cd8e6cc1c35b4801887b646a6f81f17fcddba7b592e3133393c16194fac7431abf2f5485ed711db282183c819e08ebaa8a8d7fe3af8caa085a7639a832001457dfb9128a8061142ad0335629ff23ff9cfeb3c337d7a51a6fbf00b9e34c52e1c9195c969bd4e7a0bfd51d5c5bed9c1167e71f0aa83cc32edfbefa9f4d3e0174ca85182eec9f3a09f6a6c0df6377a510d731206fa80a50bb6abe29085058f16212212a60eec8f049fecb92d8c8e0a84bc021352bfecbeddde993839f614c3dac0a3ee37543f9b412b16199dc158e23b544619e312724bb6d7c3153ed9de791d764a366b389af13c58bf8a8d90481a467657cdd2986268250628d0c10e385c58c6191e6fbe05191bcc04f133f2cea72c1c4848930bd7ba8cac54661072113fb278869e07bb8587f91392933374d017bcbe18869ff2c22b28cc10510d9853292803328be4fb0e80495e8bb8d271f5b889636b5fe28e79f1b850f8658246ce9b6a1e7b49fc06db7143e8fe0b4f2b0c5523a5c985e929f70af28d0bdd1a90a808f977f597c7c778c489e98d3bd8910d31ac0f7";

    error BadDenomination();
    error FeeTooHigh();
    error TimelockRequired();
    error BadRelayFeeMenu();

    /// Root of an empty depth-32 SHA-256 Merkle tree.
    function emptyRoot() external pure returns (bytes32) {
        bytes32 z = _zero(DEPTH - 1);
        return sha256(abi.encodePacked(z, z));
    }

    /// Pure hashing half of `Sha256IncrementalTree.insert`:
    /// `branch` holds `filled[0 .. tz-1]` followed by `filled[h]` for every `h > tz` where bit `h`
    /// of `size` is 1, where `tz` is the trailing-zero count of `size`.
    /// Returns `(tz, filledNode, root)`.
    function insertPure(uint256 size, bytes32 leaf, bytes32[] calldata branch)
        external
        pure
        returns (uint256 tz, bytes32 filledNode, bytes32 root)
    {
        uint256 s = size;
        bytes32 node = leaf;
        while (s & 1 == 0) {
            node = sha256(abi.encodePacked(branch[tz], node));
            ++tz;
            s >>= 1;
        }
        filledNode = node;

        bytes memory zs = ZEROS;
        s = size;
        uint256 u = tz;
        node = bytes32(0);
        for (uint256 h; h < DEPTH; ++h) {
            if (s & 1 == 1) {
                bytes32 left = h == tz ? filledNode : branch[u++];
                node = sha256(abi.encodePacked(left, node));
            } else {
                bytes32 z;
                assembly ("memory-safe") {
                    z := mload(add(add(zs, 32), mul(h, 32)))
                }
                node = sha256(abi.encodePacked(node, z));
            }
            s >>= 1;
        }
        root = node;
    }

    function _zero(uint256 level) internal pure returns (bytes32 z) {
        bytes memory zs = ZEROS;
        assembly ("memory-safe") {
            z := mload(add(add(zs, 32), mul(level, 32)))
        }
    }

    struct ClaimDelta {
        address token;
        uint32 denomIndex;
        uint64 count;
    }

    struct Exit {
        address token;
        uint32 denomIndex;
        bytes32 commitment;
    }

    struct UpdateJournal {
        bytes32 cfgId;
        bytes32 prevState;
        bytes32 newState;
        bytes32[] depositRootsUsed;
        ClaimDelta[] claims;
        Exit[] exits;
    }

    struct UpdateJournalV2 {
        bytes32 cfgId;
        bytes32 prevState;
        bytes32 newState;
        bytes32[] depositRootsUsed;
        ClaimDelta[] claims;
        Exit[] exits;
        bytes32 claimAccRoot;
        uint64 claimAccCount;
        address[] woundDown;
        uint64 mintStoppedBlock;
    }

    struct ParsedJournal {
        bytes32 cfgId;
        bytes32 prevState;
        bytes32 newState;
        bool stopped;
        uint64 stoppedBlock;
        uint256 rootsDataOff;
        uint256 rootsLen;
        uint256 claimsDataOff;
        uint256 claimsLen;
        uint256 exitsDataOff;
        uint256 exitsLen;
    }

    /// Validates an ABI-encoded V1 (`UpdateJournal`) or V2 (`UpdateJournalV2`) G2 journal and
    /// returns the header fields plus validated calldata data offsets and lengths for the three
    /// arrays (`depositRootsUsed`, `claims`, `exits`) so `BridgeVault.update` needs no struct
    /// ABI decoder of its own.
    function parseUpdateJournal(bytes calldata journal) external pure returns (ParsedJournal memory p) {
        uint256 base = 0;
        uint256 rOff = 0;
        if (journal.length >= 160) {
            assembly ("memory-safe") {
                base := calldataload(journal.offset)
            }
            if (base <= journal.length - 128) {
                assembly ("memory-safe") {
                    rOff := calldataload(add(add(journal.offset, base), 0x60))
                }
            }
        }
        if (rOff >= 0x140) {
            UpdateJournalV2 memory j2 = abi.decode(journal, (UpdateJournalV2));
            p.cfgId = j2.cfgId;
            p.prevState = j2.prevState;
            p.newState = j2.newState;
            p.rootsLen = j2.depositRootsUsed.length;
            p.claimsLen = j2.claims.length;
            p.exitsLen = j2.exits.length;
            p.stoppedBlock = j2.mintStoppedBlock;
            for (uint256 i; i < j2.woundDown.length; ++i) {
                if (j2.woundDown[i] == GLOBAL) {
                    p.stopped = true;
                    break;
                }
            }
        } else {
            UpdateJournal memory j1 = abi.decode(journal, (UpdateJournal));
            p.cfgId = j1.cfgId;
            p.prevState = j1.prevState;
            p.newState = j1.newState;
            p.rootsLen = j1.depositRootsUsed.length;
            p.claimsLen = j1.claims.length;
            p.exitsLen = j1.exits.length;
        }
        uint256 cOff;
        uint256 eOff;
        assembly ("memory-safe") {
            let head := add(journal.offset, base)
            rOff := calldataload(add(head, 0x60))
            cOff := calldataload(add(head, 0x80))
            eOff := calldataload(add(head, 0xa0))
        }
        p.rootsDataOff = base + rOff + 32;
        p.claimsDataOff = base + cOff + 32;
        p.exitsDataOff = base + eOff + 32;
    }

    function checkFee(uint256 denom, uint256 fee) internal pure {
        if (fee * 10_000 > denom * MAX_FEE_BPS) revert FeeTooHigh();
    }

    function validateRegisterToken(uint256[] calldata denoms, uint256[] calldata depositFees, uint256[] calldata wFees)
        external
        pure
    {
        if (denoms.length == 0 || denoms.length > MAX_DENOMS) revert BadDenomination();
        if (depositFees.length != denoms.length || wFees.length != denoms.length) revert BadDenomination();
        for (uint256 i; i < denoms.length; ++i) {
            if (denoms[i] == 0) revert BadDenomination();
            for (uint256 m; m < i; ++m) {
                if (denoms[m] == denoms[i]) revert BadDenomination();
            }
            checkFee(denoms[i], depositFees[i]);
            checkFee(denoms[i], wFees[i]);
        }
    }

    function validateAddDenomination(
        uint256[] calldata existing,
        uint256 denom,
        uint256 depositFee,
        uint256 withdrawFee
    ) external pure {
        if (denom == 0 || existing.length >= MAX_DENOMS) revert BadDenomination();
        for (uint256 i; i < existing.length; ++i) {
            if (existing[i] == denom) revert BadDenomination();
        }
        checkFee(denom, depositFee);
        checkFee(denom, withdrawFee);
    }

    function validateFees(
        uint256[] calldata denoms,
        uint256[] calldata curDep,
        uint256[] calldata curW,
        uint256[] calldata depositFees,
        uint256[] calldata wFees,
        bool mustNotRaise
    ) external pure {
        if (depositFees.length != denoms.length || wFees.length != denoms.length) {
            revert BadDenomination();
        }
        for (uint256 i; i < denoms.length; ++i) {
            checkFee(denoms[i], depositFees[i]);
            checkFee(denoms[i], wFees[i]);
            if (mustNotRaise && (depositFees[i] > curDep[i] || wFees[i] > curW[i])) {
                revert TimelockRequired();
            }
        }
    }

    function validateRelayFeeMenu(
        uint256[] calldata denoms,
        uint256[] calldata withdrawFees,
        uint256[][] calldata menus
    ) external pure {
        uint256 n = denoms.length;
        if (menus.length != n) revert BadDenomination();
        for (uint256 i; i < n; ++i) {
            uint256[] calldata m = menus[i];
            if (m.length > MAX_RELAY_FEES) revert BadRelayFeeMenu();
            uint256 denom = denoms[i];
            for (uint256 k; k < m.length; ++k) {
                uint256 fee = m[k];
                if (fee == 0) revert BadRelayFeeMenu();
                for (uint256 j; j < k; ++j) {
                    if (m[j] == fee) revert BadRelayFeeMenu();
                }
                checkFee(denom, fee);
                if (fee + withdrawFees[i] > denom) revert FeeTooHigh();
            }
        }
    }
}
