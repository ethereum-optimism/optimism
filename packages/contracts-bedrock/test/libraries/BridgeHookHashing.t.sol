// SPDX-License-Identifier: MIT
pragma solidity 0.8.15;

// Testing
import { Test } from "test/setup/Test.sol";

// Libraries
import { BridgeHookHashing } from "src/libraries/BridgeHookHashing.sol";
import { BridgeHookTypes } from "src/libraries/BridgeHookTypes.sol";

/// @title BridgeHookHashing_Harness
/// @notice Passes an item in calldata to `hashCalldataItem`, which only an external call can do.
contract BridgeHookHashing_Harness {
    /// @notice Hashes the item and returns the free memory pointer before and after.
    function hashCalldataItem(BridgeHookTypes.Item calldata _item)
        external
        pure
        returns (bytes32 id_, uint256 freeBefore_, uint256 freeAfter_)
    {
        assembly {
            freeBefore_ := mload(0x40)
        }
        id_ = BridgeHookHashing.hashCalldataItem(_item);
        assembly {
            freeAfter_ := mload(0x40)
        }
    }
}

/// @title BridgeHookHashing_hashItem_Test
/// @notice Tests the `hashItem` function of the `BridgeHookHashing` library.
contract BridgeHookHashing_hashItem_Test is Test {
    /// @notice Tests that a fixed item hashes to an ID computed offchain, pinning the encoding.
    function test_hashItem_knownItem_succeeds() external pure {
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ERC20,
            from: 0x1111111111111111111111111111111111111111,
            aliased: true,
            to: 0x2222222222222222222222222222222222222222,
            ethAmount: 3,
            l2Value: 4,
            gasLimit: 5,
            isCreation: true,
            data: hex"deadbeef",
            nonce: 6
        });

        // Computed offchain with cast, as the keccak hash of the ABI encoded item above.
        assertEq(BridgeHookHashing.hashItem(item), 0x3a78d36b9abbdf147902f081af3e3c02f07c7a6599e30e32bb78d906bb878356);
    }

    /// @notice Tests that hashing frees the encoding, so later allocations reuse its memory, and
    ///         that the item allocated before the hash stays intact when they do.
    function testFuzz_hashItem_freesEncoding_succeeds(BridgeHookTypes.Item memory _item) external pure {
        uint256 encodedLength = abi.encode(_item).length;
        uint256 freeBefore = _freeMemoryPointer();
        bytes32 id = BridgeHookHashing.hashItem(_item);
        assertEq(_freeMemoryPointer(), freeBefore);

        // Overwrite the freed memory with nonzero bytes.
        bytes memory filler = new bytes(encodedLength * 2);
        for (uint256 i; i < filler.length; i++) {
            filler[i] = 0xff;
        }
        assertEq(id, keccak256(abi.encode(_item)));
    }

    /// @notice Returns the free memory pointer.
    function _freeMemoryPointer() internal pure returns (uint256 pointer_) {
        assembly {
            pointer_ := mload(0x40)
        }
    }
}

/// @title BridgeHookHashing_hashCalldataItem_Test
/// @notice Tests the `hashCalldataItem` function of the `BridgeHookHashing` library.
contract BridgeHookHashing_hashCalldataItem_Test is Test {
    BridgeHookHashing_Harness internal harness;

    function setUp() public {
        harness = new BridgeHookHashing_Harness();
    }

    /// @notice Tests that a calldata item hashes to the ID of the same item in memory, and that
    ///         hashing frees the encoding.
    function testFuzz_hashCalldataItem_matchesHashItem_succeeds(BridgeHookTypes.Item memory _item) external view {
        (bytes32 id, uint256 freeBefore, uint256 freeAfter) = harness.hashCalldataItem(_item);

        assertEq(id, BridgeHookHashing.hashItem(_item));
        assertEq(freeAfter, freeBefore);
    }
}
