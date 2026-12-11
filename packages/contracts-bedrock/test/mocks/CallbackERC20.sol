// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

// Libraries
import { ERC20 } from "@rari-capital/solmate/src/tokens/ERC20.sol";

/// @title CallbackERC20
/// @notice ERC20 token that makes one configured call during its next transfer.
contract CallbackERC20 is ERC20 {
    /// @notice Target of the call, or the zero address if no call is set.
    address internal callbackTarget;

    /// @notice Calldata of the call.
    bytes internal callbackData;

    constructor() ERC20("Callback Token", "CBT", 18) { }

    /// @notice Sets the call that the next transfer makes.
    /// @param _target Target of the call.
    /// @param _data   Calldata of the call.
    function setCallback(address _target, bytes memory _data) external {
        callbackTarget = _target;
        callbackData = _data;
    }

    /// @notice Transfers tokens, then makes the configured call once and bubbles up its revert.
    function transfer(address _to, uint256 _amount) public override returns (bool) {
        bool success = super.transfer(_to, _amount);
        address target = callbackTarget;
        if (target != address(0)) {
            delete callbackTarget;
            (bool ok, bytes memory returnData) = target.call(callbackData);
            if (!ok) {
                assembly {
                    revert(add(returnData, 0x20), mload(returnData))
                }
            }
        }
        return success;
    }
}
