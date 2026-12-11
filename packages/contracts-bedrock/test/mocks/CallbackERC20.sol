// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

// Libraries
import { ERC20 } from "@rari-capital/solmate/src/tokens/ERC20.sol";

/// @title CallbackERC20
/// @notice ERC20 token that makes one configured call during its next transfer or transferFrom,
///         depending on `onTransferFrom` flag.
contract CallbackERC20 is ERC20 {
    /// @notice Target of the call, or the zero address if no call is set.
    address internal callbackTarget;

    /// @notice Calldata of the call.
    bytes internal callbackData;

    /// @notice Whether transferFrom makes the call instead of transfer.
    bool internal onTransferFrom;

    constructor() ERC20("Callback Token", "CBT", 18) { }

    /// @notice Sets the call that the next transfer makes.
    /// @param _target Target of the call.
    /// @param _data   Calldata of the call.
    function setCallback(address _target, bytes memory _data) external {
        _setCallback(_target, _data, false);
    }

    /// @notice Sets the call that the next transferFrom makes.
    /// @param _target Target of the call.
    /// @param _data   Calldata of the call.
    function setTransferFromCallback(address _target, bytes memory _data) external {
        _setCallback(_target, _data, true);
    }

    /// @notice Transfers tokens, then makes the call if transfer is set to make it.
    function transfer(address _to, uint256 _amount) public override returns (bool) {
        bool success = super.transfer(_to, _amount);
        if (!onTransferFrom) _callback();
        return success;
    }

    /// @notice Transfers tokens from an approved owner, then makes the call if transferFrom is set
    ///         to make it.
    function transferFrom(address _from, address _to, uint256 _amount) public override returns (bool) {
        bool success = super.transferFrom(_from, _to, _amount);
        if (onTransferFrom) _callback();
        return success;
    }

    /// @notice Sets the call and the function that makes it.
    function _setCallback(address _target, bytes memory _data, bool _onTransferFrom) internal {
        callbackTarget = _target;
        callbackData = _data;
        onTransferFrom = _onTransferFrom;
    }

    /// @notice Makes the configured call once and bubbles up its revert.
    function _callback() internal {
        address target = callbackTarget;
        if (target == address(0)) return;
        delete callbackTarget;
        (bool ok, bytes memory returnData) = target.call(callbackData);
        if (!ok) {
            assembly {
                revert(add(returnData, 0x20), mload(returnData))
            }
        }
    }
}
