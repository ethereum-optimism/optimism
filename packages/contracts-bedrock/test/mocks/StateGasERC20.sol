// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

// Libraries
import { ERC20 } from "@rari-capital/solmate/src/tokens/ERC20.sol";

/// @title StateGasERC20
/// @notice ERC20 token that writes fresh storage slots on every transfer. Under EIP-8037, each
///         write costs state gas, and `clear` refills it into the caller's frame.
contract StateGasERC20 is ERC20 {
    /// @notice The number of slots each transfer writes.
    uint256 internal immutable SLOTS;

    /// @notice Slots that transfers write and `clear` zeroes.
    mapping(uint256 => uint256) internal scratch;

    /// @param _slots The number of slots each transfer writes.
    constructor(uint256 _slots) ERC20("State Gas Token", "SGT", 18) {
        SLOTS = _slots;
    }

    /// @notice Transfers tokens and then writes the slots.
    function transfer(address _to, uint256 _amount) public override returns (bool) {
        bool success = super.transfer(_to, _amount);
        for (uint256 i; i < SLOTS; i++) {
            scratch[i] = 1;
        }
        return success;
    }

    /// @notice Zeroes the slots that the last transfer wrote.
    function clear() external {
        for (uint256 i; i < SLOTS; i++) {
            delete scratch[i];
        }
    }
}
