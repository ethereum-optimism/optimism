// SPDX-License-Identifier: MIT
pragma solidity 0.8.25;

// Contracts
import { Ownable } from "@openzeppelin/contracts-v5/access/Ownable.sol";
import { Ownable2Step } from "@openzeppelin/contracts-v5/access/Ownable2Step.sol";
import { Multicallable } from "@solady/utils/Multicallable.sol";

// Libraries
import { BridgeHookHashing } from "src/libraries/BridgeHookHashing.sol";
import { BridgeHookTypes } from "src/libraries/BridgeHookTypes.sol";
import { Predeploys } from "src/libraries/Predeploys.sol";
import { SafeCall } from "src/libraries/SafeCall.sol";

// Interfaces
import { IComplianceModule } from "interfaces/compliance/IComplianceModule.sol";
import { IPolicy } from "interfaces/compliance/IPolicy.sol";
import { ISemver } from "interfaces/universal/ISemver.sol";

/// @title VisionPolicyV1
/// @notice A ComplianceModule policy that screens items against a deny list, an allowlist, a
///         fixed Fee Vault rule and the verdicts its verdict writer records in the module. The
///         rules and their order are fixed. To change a rule, deploy a new policy.
///         multicall preserves msg.sender and applies access checks per call.
///         Any failed call reverts the entire batch while clearAndCompleteBatch skips failed items.
contract VisionPolicyV1 is Ownable2Step, Multicallable, ISemver {
    /// @notice Semantic version.
    /// @custom:semver 1.3.0
    string public constant version = "1.3.0";

    /// @notice The highest value of maxVerdictValidity.
    uint64 internal constant MAX_VERDICT_VALIDITY_CAP = 5 days;

    /// @notice The highest value of holdDelay.
    uint64 internal constant HOLD_DELAY_CAP = 12 hours;

    /// @notice Gas for completing a held deposit in clearAndCompleteBatch, before its data.
    ///         About 1.5x what an escrowed-token deposit measured under EIP-8037 pricing.
    uint256 internal constant DEPOSIT_COMPLETION_GAS = 750_000;

    /// @notice Gas for completing a held withdrawal in clearAndCompleteBatch, on top of its gas
    ///         limit and data. About 1.3x what an escrowed-token withdrawal measured above its
    ///         gas limit, under EIP-8037 pricing.
    uint256 internal constant WITHDRAWAL_COMPLETION_GAS = 750_000;

    /// @notice Gas per byte of an item's data for completing it in clearAndCompleteBatch.
    uint256 internal constant COMPLETION_GAS_PER_BYTE = 32;

    /// @notice Gas clearAndCompleteBatch keeps for itself after each completion call.
    uint256 internal constant BATCH_RESERVE_GAS = 50_000;

    /// @notice Gas clearAndCompleteBatch also keeps after each completion call for each later item,
    ///         to skip it. Assumes that copying an item to memory for its call is cheap, which holds
    ///         for batches that fit in a 128KB transaction.
    uint256 internal constant BATCH_ITEM_GAS = 5_000;

    /// @notice The module this policy screens for and records verdicts in.
    // nosemgrep: sol-safety-no-immutable-variables
    IComplianceModule internal immutable MODULE;

    /// @notice The L1 block this policy was deployed in.
    // nosemgrep: sol-safety-no-immutable-variables
    uint256 internal immutable START_BLOCK;

    /// @notice The only address that can record and revoke verdicts.
    address public verdictWriter;

    /// @notice The maximum validity period, in seconds, for a newly recorded verdict.
    uint64 public maxVerdictValidity;

    /// @notice The time, in seconds, after a withdrawal is finalizable until a withdrawal with
    ///         no verdict is held instead of rejected.
    uint64 public holdDelay;

    /// @notice Senders exempt from entry screening, except for the deny list. One entry covers the
    ///         address both as an L1 deposit sender and as an L2 withdrawal sender, so only list
    ///         an address that the same party controls on both chains. An L1 contract sends
    ///         withdrawals from its aliased address, which needs its own entry.
    mapping(address => bool) public allowlisted;

    /// @notice Parties whose new items are held and whose held items cannot complete. One entry
    ///         covers the address on both chains. Deny an L1 contract's aliased address too, to
    ///         cover the withdrawals it sends.
    mapping(address => bool) public denylisted;

    /// @notice Thrown when a withdrawal with no verdict is finalized before its Holdable Time.
    /// @param holdableAt The time from which the withdrawal is held.
    error VisionPolicyV1_NotYetHoldable(uint256 holdableAt);

    /// @notice Thrown when an expiry is not in the future or is more than maxVerdictValidity
    ///         seconds after the current block timestamp.
    error VisionPolicyV1_InvalidExpiry();

    /// @notice Thrown when a parameter is above its cap.
    error VisionPolicyV1_OutOfBounds();

    /// @notice Thrown when the caller is not the module or the verdict writer, as required.
    error VisionPolicyV1_Unauthorized();

    /// @notice Thrown when the module or verdict writer address is zero.
    error VisionPolicyV1_ZeroAddress();

    /// @notice Thrown when any caller tries to renounce ownership.
    error VisionPolicyV1_OwnershipNotRenounceable();

    /// @notice Thrown when a batch does not have exactly one expiry per item.
    error VisionPolicyV1_LengthMismatch();

    /// @notice Emitted when an address's allowlist status is set.
    /// @param account     The address.
    /// @param allowlisted Whether the address is on the allowlist.
    event AllowlistUpdated(address indexed account, bool allowlisted);

    /// @notice Emitted when an address's deny list status is set.
    /// @param account    The address.
    /// @param denylisted Whether the address is on the deny list.
    event DenylistUpdated(address indexed account, bool denylisted);

    /// @notice Emitted when the verdict writer is set.
    /// @param previousVerdictWriter The previous verdict writer.
    /// @param newVerdictWriter      The new verdict writer.
    event VerdictWriterSet(address indexed previousVerdictWriter, address indexed newVerdictWriter);

    /// @notice Emitted when maxVerdictValidity is set.
    /// @param maxVerdictValidity The new value, in seconds.
    event MaxVerdictValiditySet(uint64 maxVerdictValidity);

    /// @notice Emitted when holdDelay is set.
    /// @param holdDelay The new value, in seconds.
    event HoldDelaySet(uint64 holdDelay);

    /// @notice Emitted when clearAndCompleteBatch does not complete an item. The item keeps its
    ///         verdict, so anyone can complete it later.
    /// @param id The item identifier.
    event CompletionFailed(bytes32 indexed id);

    /// @param _module             The module this policy serves.
    /// @param _owner              The address that can change the lists, the parameters and the
    ///                            verdict writer.
    /// @param _verdictWriter      The address that can record and revoke verdicts.
    /// @param _maxVerdictValidity The initial maxVerdictValidity, in seconds.
    /// @param _holdDelay          The initial holdDelay, in seconds.
    /// @param _allowlist          The initial allowlist.
    /// @param _denylist           The initial deny list.
    constructor(
        IComplianceModule _module,
        address _owner,
        address _verdictWriter,
        uint64 _maxVerdictValidity,
        uint64 _holdDelay,
        address[] memory _allowlist,
        address[] memory _denylist
    )
        Ownable(_owner)
    {
        if (address(_module) == address(0)) revert VisionPolicyV1_ZeroAddress();

        MODULE = _module;
        START_BLOCK = block.number;
        _setVerdictWriter(_verdictWriter);
        _setMaxVerdictValidity(_maxVerdictValidity);
        _setHoldDelay(_holdDelay);
        _updateAllowlist(_allowlist, true);
        _updateDenylist(_denylist, true);
    }

    /// @notice Returns the module this policy serves.
    function module() external view returns (address module_) {
        module_ = address(MODULE);
    }

    /// @notice Returns the L1 block this policy was deployed in. A reader searching for this
    ///         policy's events starts at this block, which holds the constructor's events,
    ///         including the initial allowlist and deny list.
    function startBlock() external view returns (uint256 startBlock_) {
        startBlock_ = START_BLOCK;
    }

    /// @notice Screens a deposit at submission. Only the module can call.
    /// @param _parties The sender and recipient.
    /// @return pass_ True to proceed, or false to hold.
    function screenDeposit(
        BridgeHookTypes.Item calldata,
        IPolicy.Parties calldata _parties
    )
        external
        view
        returns (bool pass_)
    {
        _assertOnlyModule();
        if (_hasDeniedParty(_parties)) return false;

        pass_ = allowlisted[_parties.sender];
    }

    /// @notice Screens a withdrawal at finalization. Only the module can call.
    /// @param _parties       The sender and recipient.
    /// @param _expiresAt     The expiry of the recorded verdict, or zero if there is none.
    /// @param _finalizableAt The time when the withdrawal became finalizable.
    /// @return pass_ True to pay out, or false to hold.
    function screenWithdrawal(
        BridgeHookTypes.Item calldata,
        IPolicy.Parties calldata _parties,
        uint64 _expiresAt,
        uint256 _finalizableAt
    )
        external
        view
        returns (bool pass_)
    {
        _assertOnlyModule();
        if (_hasDeniedParty(_parties)) return false;
        if (allowlisted[_parties.sender] || _isFeeVault(_parties.sender)) return true;
        if (_expiresAt > block.timestamp) return true;

        // Give the writer time to clear the withdrawal without a separate completion transaction.
        uint256 holdableAt = _finalizableAt + holdDelay;
        if (block.timestamp < holdableAt) revert VisionPolicyV1_NotYetHoldable(holdableAt);

        pass_ = false;
    }

    /// @notice Screens a held item at completion. Only the module can call.
    ///         Allowlisted senders and Fee Vaults still need a valid verdict.
    /// @param _parties   The sender and recipient.
    /// @param _expiresAt The expiry of the recorded verdict.
    /// @return pass_ True to allow completion; false makes the module revert.
    function screenRelease(
        BridgeHookTypes.Item calldata,
        IPolicy.Parties calldata _parties,
        uint64 _expiresAt
    )
        external
        view
        returns (bool pass_)
    {
        _assertOnlyModule();
        if (_hasDeniedParty(_parties)) return false;

        pass_ = _expiresAt > block.timestamp;
    }

    /// @notice Records a clear verdict in the module. Only the verdict writer can call. The item
    ///         does not need to exist, and an existing verdict is overwritten.
    /// @param _id        The item identifier.
    /// @param _expiresAt The expiry timestamp, in seconds.
    function clear(bytes32 _id, uint64 _expiresAt) external {
        _recordVerdict(_id, _expiresAt);
    }

    /// @notice Removes a verdict from the module. Only the verdict writer can call.
    /// @param _id The item identifier.
    function revoke(bytes32 _id) external {
        _assertOnlyVerdictWriter();
        MODULE.revokeVerdict(_id);
    }

    /// @notice Records a clear verdict for a held deposit, then completes it. Only the verdict
    ///         writer can call.
    /// @param _item      The deposit as the module emitted it in Held.
    /// @param _expiresAt The expiry timestamp, in seconds.
    function clearAndCompleteDeposit(BridgeHookTypes.Item calldata _item, uint64 _expiresAt) external {
        _recordVerdict(BridgeHookHashing.hashCalldataItem(_item), _expiresAt);
        MODULE.completeDeposit(_item);
    }

    /// @notice Records a clear verdict for a held withdrawal, then completes it. Only the verdict
    ///         writer can call.
    /// @param _item      The withdrawal as the module emitted it in Held.
    /// @param _expiresAt The expiry timestamp, in seconds.
    function clearAndCompleteWithdrawal(BridgeHookTypes.Item calldata _item, uint64 _expiresAt) external {
        _recordVerdict(BridgeHookHashing.hashCalldataItem(_item), _expiresAt);
        MODULE.completeWithdrawal(_item);
    }

    /// @notice Records a clear verdict for each held item, then tries to complete it with a gas
    ///         cap. Only the verdict writer can call. An item that fails, or whose cap does not
    ///         fit in the gas left, emits CompletionFailed and keeps its verdict.
    ///         Set the gas limit to a gas estimate plus batchGas(_items), since an estimate alone
    ///         completes few items or none.
    /// @param _items     The items as the module emitted them in Held.
    /// @param _expiresAt The expiry timestamp, in seconds, of each item's verdict.
    function clearAndCompleteBatch(BridgeHookTypes.Item[] calldata _items, uint64[] calldata _expiresAt) external {
        _assertOnlyVerdictWriter();
        if (_items.length != _expiresAt.length) revert VisionPolicyV1_LengthMismatch();

        // Record the verdicts first.
        bytes32[] memory ids = new bytes32[](_items.length);
        for (uint256 i = 0; i < _items.length; i++) {
            bytes32 id = BridgeHookHashing.hashCalldataItem(_items[i]);
            if (MODULE.items(id).heldAt == 0) continue;
            ids[i] = id;
            _recordVerdict(id, _expiresAt[i]);
        }

        // Then try to complete each item with a gas cap.
        for (uint256 i = 0; i < _items.length; i++) {
            bytes32 id = ids[i];
            if (id == bytes32(0)) continue;
            BridgeHookTypes.Item calldata item = _items[i];
            uint256 gasCap = _completionGas(item);
            // Skip this item if the cap does not fit in the gas left.
            // We still need to keep a reserve to skip later items.
            uint256 itemsLeft = _items.length - i - 1;
            uint256 reserve = BATCH_RESERVE_GAS + itemsLeft * BATCH_ITEM_GAS;
            if (gasleft() < gasCap * 64 / 63 + reserve) {
                emit CompletionFailed(id);
                continue;
            }

            // Only emit CompletionFailed if the module still holds the item.
            // An item that is no longer held has been completed already by this batch or
            // by a call during this batch.
            if (item.direction == BridgeHookTypes.Direction.Deposit) {
                // eip150-safe: an out-of-gas only skips this item, which keeps its verdict.
                try MODULE.completeDeposit{ gas: gasCap }(item) { }
                catch {
                    if (MODULE.items(id).heldAt != 0) emit CompletionFailed(id);
                }
            } else {
                // eip150-safe: an out-of-gas only skips this item, which keeps its verdict.
                try MODULE.completeWithdrawal{ gas: gasCap }(item) { }
                catch {
                    if (MODULE.items(id).heldAt != 0) emit CompletionFailed(id);
                }
            }
        }
    }

    /// @notice Returns the gas clearAndCompleteBatch needs, on top of recording the verdicts, to
    ///         try every item's completion with its whole cap.
    /// @param _items The items as the module emitted them in Held.
    /// @return gas_ The gas.
    function batchGas(BridgeHookTypes.Item[] calldata _items) external pure returns (uint256 gas_) {
        gas_ = BATCH_RESERVE_GAS + _items.length * BATCH_ITEM_GAS;
        for (uint256 i = 0; i < _items.length; i++) {
            gas_ += _completionGas(_items[i]) * 64 / 63;
        }
    }

    /// @notice Adds senders to the allowlist. Only the owner can call.
    /// @param _accounts The addresses to add.
    function addToAllowlist(address[] calldata _accounts) external onlyOwner {
        _updateAllowlist(_accounts, true);
    }

    /// @notice Removes senders from the allowlist. Only the owner can call.
    /// @param _accounts The addresses to remove.
    function removeFromAllowlist(address[] calldata _accounts) external onlyOwner {
        _updateAllowlist(_accounts, false);
    }

    /// @notice Adds parties to the deny list. Only the owner can call.
    /// @param _accounts The addresses to add.
    function addToDenylist(address[] calldata _accounts) external onlyOwner {
        _updateDenylist(_accounts, true);
    }

    /// @notice Removes parties from the deny list. Only the owner can call.
    /// @param _accounts The addresses to remove.
    function removeFromDenylist(address[] calldata _accounts) external onlyOwner {
        _updateDenylist(_accounts, false);
    }

    /// @notice Sets the verdict writer. Only the owner can call. Recorded verdicts stay in the
    ///         module.
    /// @param _verdictWriter The new verdict writer.
    function setVerdictWriter(address _verdictWriter) external onlyOwner {
        _setVerdictWriter(_verdictWriter);
    }

    /// @notice Sets maxVerdictValidity. Only the owner can call. Recorded verdicts keep their
    ///         expiry.
    /// @param _maxVerdictValidity The new value, in seconds.
    function setMaxVerdictValidity(uint64 _maxVerdictValidity) external onlyOwner {
        _setMaxVerdictValidity(_maxVerdictValidity);
    }

    /// @notice Sets holdDelay. Only the owner can call.
    ///         The delay is read at finalization, not fixed when the withdrawal is proved.
    /// @param _holdDelay The new value, in seconds.
    function setHoldDelay(uint64 _holdDelay) external onlyOwner {
        _setHoldDelay(_holdDelay);
    }

    /// @notice Prevents renunciation so the policy configuration remains editable.
    function renounceOwnership() public pure override {
        revert VisionPolicyV1_OwnershipNotRenounceable();
    }

    /// @notice Reverts unless the caller is the module.
    function _assertOnlyModule() internal view {
        if (msg.sender != address(MODULE)) revert VisionPolicyV1_Unauthorized();
    }

    /// @notice Reverts unless the caller is the verdict writer.
    function _assertOnlyVerdictWriter() internal view {
        if (msg.sender != verdictWriter) revert VisionPolicyV1_Unauthorized();
    }

    /// @notice Returns whether the sender or the recipient is on the deny list.
    /// @param _parties The sender and recipient.
    function _hasDeniedParty(IPolicy.Parties calldata _parties) internal view returns (bool) {
        return denylisted[_parties.sender] || denylisted[_parties.recipient];
    }

    /// @notice Identifies Fee Vaults so fee withdrawals do not depend on allowlist entries.
    /// @param _account The withdrawal sender.
    function _isFeeVault(address _account) internal pure returns (bool) {
        return _account == Predeploys.SEQUENCER_FEE_WALLET || _account == Predeploys.BASE_FEE_VAULT
            || _account == Predeploys.L1_FEE_VAULT || _account == Predeploys.OPERATOR_FEE_VAULT;
    }

    /// @notice Returns the gas clearAndCompleteBatch gives an item's completion. A withdrawal's
    ///         gas limit is scaled by 64/63 for each call that forwards it: from the module's
    ///         proxy, the module, the Portal's proxy and the Portal. The new-account cost is only
    ///         needed at the Portal, so it is scaled for the first three. The policy's own cut is
    ///         covered by the gasleft check in clearAndCompleteBatch.
    /// @param _item The deposit or withdrawal item.
    /// @return gas_ The gas cap.
    function _completionGas(BridgeHookTypes.Item calldata _item) internal pure returns (uint256 gas_) {
        gas_ = _item.data.length * COMPLETION_GAS_PER_BYTE;
        if (_item.direction == BridgeHookTypes.Direction.Deposit) return gas_ + DEPOSIT_COMPLETION_GAS;

        // Scaling a gas limit this large could overflow. No transaction can give a target this much
        // gas, so the cap only has to skip the item.
        if (_item.gasLimit > type(uint64).max) return type(uint64).max;
        gas_ += _item.gasLimit * 64 ** 4 / 63 ** 4 + WITHDRAWAL_COMPLETION_GAS;
        if (_item.ethAmount != 0) gas_ += SafeCall.NEW_ACCOUNT_STATE_GAS * 64 ** 3 / 63 ** 3;
    }

    /// @notice Records a clear verdict in the module. Reverts unless the caller is the verdict
    ///         writer and the expiry is after the current block and within maxVerdictValidity.
    /// @param _id        The item identifier.
    /// @param _expiresAt The expiry timestamp, in seconds.
    function _recordVerdict(bytes32 _id, uint64 _expiresAt) internal {
        _assertOnlyVerdictWriter();
        if (_expiresAt <= block.timestamp || _expiresAt > block.timestamp + maxVerdictValidity) {
            revert VisionPolicyV1_InvalidExpiry();
        }

        MODULE.recordVerdict(_id, _expiresAt);
    }

    /// @notice Sets each address on the allowlist or removes it.
    /// @param _accounts    The addresses.
    /// @param _allowlisted Whether to add or remove them.
    function _updateAllowlist(address[] memory _accounts, bool _allowlisted) internal {
        for (uint256 i = 0; i < _accounts.length; i++) {
            allowlisted[_accounts[i]] = _allowlisted;
            emit AllowlistUpdated(_accounts[i], _allowlisted);
        }
    }

    /// @notice Sets each address on the deny list or removes it.
    /// @param _accounts   The addresses.
    /// @param _denylisted Whether to add or remove them.
    function _updateDenylist(address[] memory _accounts, bool _denylisted) internal {
        for (uint256 i = 0; i < _accounts.length; i++) {
            denylisted[_accounts[i]] = _denylisted;
            emit DenylistUpdated(_accounts[i], _denylisted);
        }
    }

    /// @notice Sets the verdict writer. Reverts if it is the zero address.
    /// @param _verdictWriter The new verdict writer.
    function _setVerdictWriter(address _verdictWriter) internal {
        if (_verdictWriter == address(0)) revert VisionPolicyV1_ZeroAddress();

        address previousVerdictWriter = verdictWriter;
        verdictWriter = _verdictWriter;
        emit VerdictWriterSet(previousVerdictWriter, _verdictWriter);
    }

    /// @notice Sets maxVerdictValidity. Reverts if it is above MAX_VERDICT_VALIDITY_CAP.
    /// @param _maxVerdictValidity The new value, in seconds.
    function _setMaxVerdictValidity(uint64 _maxVerdictValidity) internal {
        if (_maxVerdictValidity > MAX_VERDICT_VALIDITY_CAP) revert VisionPolicyV1_OutOfBounds();

        maxVerdictValidity = _maxVerdictValidity;
        emit MaxVerdictValiditySet(_maxVerdictValidity);
    }

    /// @notice Sets holdDelay. Reverts if it is above HOLD_DELAY_CAP.
    /// @param _holdDelay The new value, in seconds.
    function _setHoldDelay(uint64 _holdDelay) internal {
        if (_holdDelay > HOLD_DELAY_CAP) revert VisionPolicyV1_OutOfBounds();

        holdDelay = _holdDelay;
        emit HoldDelaySet(_holdDelay);
    }
}
