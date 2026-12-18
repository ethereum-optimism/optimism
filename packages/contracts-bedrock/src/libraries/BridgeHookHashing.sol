// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

// Libraries
import { BridgeHookTypes } from "src/libraries/BridgeHookTypes.sol";

/// @title BridgeHookHashing
/// @notice Derives the identifiers of bridge hook items. Each hash frees its encoding afterwards.
library BridgeHookHashing {
    /// @notice Hashes all item fields to key verdicts and held items.
    /// @param _item Item to hash.
    /// @return id_ Item ID.
    function hashItem(BridgeHookTypes.Item memory _item) internal pure returns (bytes32 id_) {
        bytes memory encoded = abi.encode(_item);
        id_ = keccak256(encoded);
        _free(encoded);
    }

    /// @notice Hashes a calldata item as `hashItem` does, without first copying it to memory.
    /// @param _item Item to hash.
    /// @return id_ Item ID.
    function hashCalldataItem(BridgeHookTypes.Item calldata _item) internal pure returns (bytes32 id_) {
        bytes memory encoded = abi.encode(_item);
        id_ = keccak256(encoded);
        _free(encoded);
    }

    /// @notice Moves the free memory pointer back to the start of the encoding, which nothing
    ///         references once it is hashed. The encoding must be the last allocation.
    /// @param _encoded The encoding to free.
    function _free(bytes memory _encoded) private pure {
        assembly ("memory-safe") {
            mstore(0x40, _encoded)
        }
    }
}
