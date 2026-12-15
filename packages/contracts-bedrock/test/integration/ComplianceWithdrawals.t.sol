// SPDX-License-Identifier: MIT
pragma solidity 0.8.15;

// Testing
import { Vm } from "forge-std/Vm.sol";
import { ComplianceIntegration_TestInit } from "test/setup/ComplianceIntegrationTestInit.sol";

// Libraries
import { BridgeHookTypes } from "src/libraries/BridgeHookTypes.sol";
import { Predeploys } from "src/libraries/Predeploys.sol";
import { Types } from "src/libraries/Types.sol";

// Interfaces
import { IComplianceModule } from "interfaces/compliance/IComplianceModule.sol";
import { IVisionPolicyV1 } from "interfaces/compliance/IVisionPolicyV1.sol";
import { IOptimismPortal2 } from "interfaces/L1/IOptimismPortal2.sol";

/// @title ComplianceWithdrawals_CallRecorder
/// @notice A withdrawal target that records the call it receives, so that two runs of the same
///         withdrawal can be compared.
contract ComplianceWithdrawals_CallRecorder {
    IOptimismPortal2 internal immutable PORTAL;

    /// @notice Hash of the caller, the Portal's l2Sender, the value and the calldata of the last call.
    bytes32 public lastCall;
    uint256 public calls;

    constructor(IOptimismPortal2 _portal) {
        PORTAL = _portal;
    }

    receive() external payable {
        _record();
    }

    fallback() external payable {
        _record();
    }

    function _record() internal {
        lastCall = keccak256(abi.encode(msg.sender, PORTAL.l2Sender(), msg.value, msg.data));
        calls++;
    }
}

/// @title ComplianceWithdrawals_ZeroDataCaller
/// @notice Rebuilds a withdrawal's data of zeros from its length and passes the withdrawal on.
contract ComplianceWithdrawals_ZeroDataCaller {
    /// @notice Finalizes the withdrawal with `_dataLength` zero bytes of data.
    function finalize(
        IOptimismPortal2 _portal,
        Types.WithdrawalTransaction memory _tx,
        uint256 _dataLength,
        address _proofSubmitter
    )
        external
    {
        _tx.data = new bytes(_dataLength);
        _portal.finalizeWithdrawalTransactionExternalProof(_tx, _proofSubmitter);
    }

    /// @notice Clears and completes the held item with `_dataLength` zero bytes of data. This
    ///         contract must be the policy's verdict writer.
    function clearAndComplete(
        IVisionPolicyV1 _policy,
        BridgeHookTypes.Item memory _item,
        uint256 _dataLength,
        uint64 _expiresAt
    )
        external
    {
        _item.data = new bytes(_dataLength);
        _policy.clearAndCompleteWithdrawal(_item, _expiresAt);
    }
}

/// @title ComplianceWithdrawals_DepositCompleter
/// @notice A withdrawal target that completes a held deposit through the module when called.
contract ComplianceWithdrawals_DepositCompleter {
    IComplianceModule internal immutable MODULE;
    BridgeHookTypes.Item internal deposit;

    constructor(IComplianceModule _module, BridgeHookTypes.Item memory _deposit) {
        MODULE = _module;
        deposit = _deposit;
    }

    fallback() external payable {
        MODULE.completeDeposit(deposit);
    }
}

/// @title ComplianceWithdrawals_Integration_Test
/// @notice Tests withdrawals proven and finalized through the Portal while the ComplianceModule
///         is its hook and VisionPolicyV1 is its policy.
///
///         VisionPolicyV1 pays a withdrawal that has a valid clear verdict. It rejects one without
///         a valid verdict until HOLD_DELAY after the withdrawal became finalizable, and holds it
///         after.
contract ComplianceWithdrawals_Integration_Test is ComplianceIntegration_TestInit {
    /// @notice Runtime code that always reverts.
    bytes internal constant REVERTING_CODE = hex"60006000fd";

    /// @notice Most withdrawal data that a hooked chain can hold, pay or complete within the
    ///         transaction gas cap.
    uint256 internal constant MAX_HOOKED_WITHDRAWAL_DATA = 360_000;

    /// @notice Runtime code that loops until it runs out of gas, burning all the gas it gets.
    bytes internal constant BURNING_CODE = hex"5b600056";

    /// @notice Runtime code that loops until less than 10_000 gas is left, then stops, spending
    ///         almost all the gas it gets without failing.
    bytes internal constant GREEDY_CODE = hex"5b6127105a10600c576000565b00";

    ComplianceWithdrawals_CallRecorder internal recorder;
    ComplianceWithdrawals_ZeroDataCaller internal zeroDataCaller;

    function setUp() public override {
        super.setUp();
        recorder = new ComplianceWithdrawals_CallRecorder(optimismPortal2);
        zeroDataCaller = new ComplianceWithdrawals_ZeroDataCaller();
    }

    /// @notice Tests that a held ETH withdrawal completes with the same call to its target as a
    ///         withdrawal that is paid at finalization, and that its ETH waits in the module.
    function test_ethWithdrawal_heldThenCompleted_succeeds() external {
        Types.WithdrawalTransaction memory withdrawal = _withdrawal(0, alice, address(recorder), AMOUNT);
        (bytes32 id,) = _itemOf(withdrawal);
        bytes32 withdrawalHash = _proveAndWarpToHoldable(withdrawal);

        uint256 snapshot = vm.snapshotState();
        _clear(id);
        optimismPortal2.finalizeWithdrawalTransaction(withdrawal);
        bytes32 direct = recorder.lastCall();
        vm.revertToState(snapshot);

        (bytes32 heldId, BridgeHookTypes.Item memory item) = _holdWithdrawal(withdrawal);

        assertEq(heldId, id);
        _assertHeldWithdrawal(id);
        assertTrue(optimismPortal2.finalizedWithdrawals(withdrawalHash));
        assertEq(recorder.calls(), 0);
        assertEq(address(module).balance, AMOUNT);

        _clear(id);
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalFinalized(withdrawalHash, true);
        vm.prank(anyone);
        module.completeWithdrawal(item);

        assertEq(recorder.lastCall(), direct);
        assertEq(recorder.calls(), 1);
        assertEq(address(recorder).balance, AMOUNT);
        assertEq(address(module).balance, 0);
        _assertReleased(id);
    }

    /// @notice Tests that a held ETH withdrawal through the bridge completes through the Portal,
    ///         the messenger and the bridge, and pays its recipient the same amount as a
    ///         withdrawal that is paid at finalization.
    function test_bridgeETHWithdrawal_heldThenCompleted_succeeds() external {
        Types.WithdrawalTransaction memory withdrawal = _bridgeETHWithdrawal(0, alice, bob, AMOUNT);
        (bytes32 id,) = _itemOf(withdrawal);
        _proveAndWarpToHoldable(withdrawal);
        uint256 bobBalance = bob.balance;

        uint256 snapshot = vm.snapshotState();
        _clear(id);
        optimismPortal2.finalizeWithdrawalTransaction(withdrawal);
        uint256 direct = bob.balance;
        vm.revertToState(snapshot);

        (bytes32 heldId, BridgeHookTypes.Item memory item) = _holdWithdrawal(withdrawal);

        assertEq(heldId, id);
        _assertHeldWithdrawal(id);
        assertEq(module.parties(item).sender, alice);
        assertEq(module.parties(item).recipient, bob);
        assertEq(address(module).balance, AMOUNT);
        assertEq(bob.balance, bobBalance);

        _clear(id);
        vm.prank(anyone);
        module.completeWithdrawal(item);

        assertEq(bob.balance, direct);
        assertEq(direct, bobBalance + AMOUNT);
        assertEq(address(module).balance, 0);
        assertTrue(l1CrossDomainMessenger.successfulMessages(keccak256(withdrawal.data)));
        _assertReleased(id);
    }

    /// @notice Tests that a held token withdrawal moves its tokens from the bridge's escrow to
    ///         the module and pays its recipient at completion, as a cleared one does at
    ///         finalization.
    function test_erc20Withdrawal_heldThenCompleted_succeeds() external {
        _escrow(AMOUNT);
        Types.WithdrawalTransaction memory withdrawal = _erc20Withdrawal(0, alice, bob, AMOUNT);
        (bytes32 id,) = _tokenItemOf(withdrawal);
        _proveAndWarpToHoldable(withdrawal);

        uint256 snapshot = vm.snapshotState();
        _clear(id);
        optimismPortal2.finalizeWithdrawalTransaction(withdrawal);
        assertEq(L1Token.balanceOf(bob), AMOUNT);
        _assertTokenCustody({ _escrowed: 0, _held: 0 });
        vm.revertToState(snapshot);

        (bytes32 heldId, BridgeHookTypes.Item memory item) = _holdWithdrawal(withdrawal);

        assertEq(heldId, id);
        _assertHeldWithdrawal(id);
        _assertTokenCustody({ _escrowed: 0, _held: AMOUNT });
        assertEq(L1Token.balanceOf(bob), 0);

        _clear(id);
        vm.prank(anyone);
        module.completeWithdrawal(item);

        assertEq(L1Token.balanceOf(bob), AMOUNT);
        _assertTokenCustody({ _escrowed: 0, _held: 0 });
        assertTrue(l1CrossDomainMessenger.successfulMessages(keccak256(withdrawal.data)));
        _assertReleased(id);
    }

    /// @notice Tests that a held message with no value completes with the same call to its
    ///         target as a message that is relayed at finalization.
    function test_messageWithdrawal_heldThenCompleted_succeeds() external {
        Types.WithdrawalTransaction memory withdrawal = _messageWithdrawal(0, alice, address(recorder), 0, hex"1234");
        (bytes32 id,) = _itemOf(withdrawal);
        _proveAndWarpToHoldable(withdrawal);

        uint256 snapshot = vm.snapshotState();
        _clear(id);
        optimismPortal2.finalizeWithdrawalTransaction(withdrawal);
        bytes32 direct = recorder.lastCall();
        vm.revertToState(snapshot);

        (bytes32 heldId, BridgeHookTypes.Item memory item) = _holdWithdrawal(withdrawal);

        assertEq(heldId, id);
        _assertHeldWithdrawal(id);
        assertEq(recorder.calls(), 0);

        _clear(id);
        vm.prank(anyone);
        module.completeWithdrawal(item);

        assertEq(recorder.lastCall(), direct);
        assertEq(recorder.calls(), 1);
        _assertReleased(id);
    }

    /// @notice Tests that the verdict writer clears and completes held ETH and token withdrawals
    ///         in one transaction.
    function test_clearAndCompleteWithdrawal_batch_succeeds() external {
        _escrow(AMOUNT);
        Types.WithdrawalTransaction memory ethWithdrawal = _withdrawal(0, alice, bob, AMOUNT);
        Types.WithdrawalTransaction memory erc20Withdrawal = _erc20Withdrawal(1, alice, bob, AMOUNT);
        bytes[] memory calls = new bytes[](2);
        bytes32[] memory ids = new bytes32[](2);
        BridgeHookTypes.Item memory item;

        _prove(ethWithdrawal);
        _proveAndWarpToHoldable(erc20Withdrawal);
        (ids[0], item) = _holdWithdrawal(ethWithdrawal);
        calls[0] = abi.encodeCall(policy.clearAndCompleteWithdrawal, (item, _expiry()));
        (ids[1], item) = _holdWithdrawal(erc20Withdrawal);
        calls[1] = abi.encodeCall(policy.clearAndCompleteWithdrawal, (item, _expiry()));
        uint256 bobBalance = bob.balance;

        vm.prank(verdictWriter);
        policy.multicall(calls);

        _assertReleased(ids[0]);
        _assertReleased(ids[1]);
        assertEq(bob.balance, bobBalance + AMOUNT);
        assertEq(L1Token.balanceOf(bob), AMOUNT);
        assertEq(address(module).balance, 0);
        _assertTokenCustody({ _escrowed: 0, _held: 0 });
    }

    /// @notice Tests that clearAndCompleteBatch caps the gas of each completion. A target that
    ///         burns all its gas and a target that reverts are skipped with CompletionFailed and
    ///         keep their hold and verdict, while the other withdrawals complete in the same batch:
    ///         a payment to a new account, a call with data and a large gas limit, and a token.
    function test_clearAndCompleteBatch_hostileTargets_succeeds() external {
        _escrow(AMOUNT);
        address burner = makeAddr("burner");
        vm.etch(burner, BURNING_CODE);
        address reverter = makeAddr("reverter");
        vm.etch(reverter, REVERTING_CODE);
        address fresh = makeAddr("fresh");

        Types.WithdrawalTransaction[] memory txs = new Types.WithdrawalTransaction[](5);
        txs[0] = _withdrawal(0, alice, burner, AMOUNT);
        txs[1] = _withdrawal(1, alice, reverter, AMOUNT);
        txs[2] = _withdrawal(2, alice, fresh, AMOUNT);
        txs[3] = _withdrawal(3, alice, address(recorder), AMOUNT);
        txs[3].gasLimit = 1_000_000;
        txs[3].data = new bytes(10_000);
        txs[4] = _erc20Withdrawal(4, alice, bob, AMOUNT);
        for (uint256 i; i < txs.length - 1; i++) {
            _prove(txs[i]);
        }
        _proveAndWarpToHoldable(txs[4]);

        BridgeHookTypes.Item[] memory items = new BridgeHookTypes.Item[](txs.length);
        bytes32[] memory ids = new bytes32[](txs.length);
        for (uint256 i; i < txs.length; i++) {
            (ids[i], items[i]) = _holdWithdrawal(txs[i]);
        }
        uint64 expiry = _expiry();

        vm.expectEmit(address(policy));
        emit CompletionFailed(ids[0]);
        vm.expectEmit(address(policy));
        emit CompletionFailed(ids[1]);
        vm.prank(verdictWriter);
        policy.clearAndCompleteBatch{ gas: 30_000_000 }(items, _expiries(items.length));

        for (uint256 i; i < 2; i++) {
            _assertHeldWithdrawal(ids[i]);
            assertEq(module.items(ids[i]).expiresAt, expiry);
        }
        for (uint256 i = 2; i < ids.length; i++) {
            _assertReleased(ids[i]);
        }
        assertEq(fresh.balance, AMOUNT);
        assertEq(recorder.calls(), 1);
        assertEq(L1Token.balanceOf(bob), AMOUNT);
        assertEq(address(module).balance, 2 * AMOUNT);
    }

    /// @notice Tests that a target that spends almost all its gas and succeeds completes in a
    ///         batch.
    function test_clearAndCompleteBatch_greedyTarget_succeeds() external {
        address greedy = makeAddr("greedy");
        vm.etch(greedy, GREEDY_CODE);

        Types.WithdrawalTransaction[] memory txs = new Types.WithdrawalTransaction[](2);
        txs[0] = _withdrawal(0, alice, greedy, AMOUNT);
        txs[1] = _withdrawal(1, alice, greedy, AMOUNT);
        txs[1].data = new bytes(50_000);
        _prove(txs[0]);
        _proveAndWarpToHoldable(txs[1]);

        BridgeHookTypes.Item[] memory items = new BridgeHookTypes.Item[](txs.length);
        bytes32[] memory ids = new bytes32[](txs.length);
        for (uint256 i; i < txs.length; i++) {
            (ids[i], items[i]) = _holdWithdrawal(txs[i]);
        }

        // Expect both withdrawals to complete successfully.
        vm.expectEmit(address(module));
        emit Completed(ids[0]);
        vm.expectEmit(address(module));
        emit Completed(ids[1]);
        vm.prank(verdictWriter);
        policy.clearAndCompleteBatch{ gas: 30_000_000 }(items, _expiries(items.length));

        _assertReleased(ids[0]);
        _assertReleased(ids[1]);
        assertEq(greedy.balance, 2 * AMOUNT);
    }

    /// @notice Tests that a token withdrawal with a large gas limit completes in a batch that fits
    ///         in one transaction.
    function test_clearAndCompleteBatch_largeGasLimitToken_succeeds() external {
        _escrow(AMOUNT);
        Types.WithdrawalTransaction memory withdrawal = _erc20Withdrawal(0, alice, bob, AMOUNT);
        withdrawal.gasLimit = 13_000_000;
        _proveAndWarpToHoldable(withdrawal);

        BridgeHookTypes.Item[] memory items = new BridgeHookTypes.Item[](1);
        bytes32 id;
        (id, items[0]) = _holdWithdrawal(withdrawal);

        vm.prank(verdictWriter);
        policy.clearAndCompleteBatch{ gas: 2 ** 24 }(items, _expiries(items.length));

        _assertReleased(id);
        assertEq(L1Token.balanceOf(bob), AMOUNT);
    }

    /// @notice Tests that an ETH payment to a new account with a large gas limit completes in a
    ///         batch that fits in one transaction.
    function test_clearAndCompleteBatch_largeGasLimitEth_succeeds() external {
        address fresh = makeAddr("fresh");
        Types.WithdrawalTransaction memory withdrawal = _withdrawal(0, alice, fresh, AMOUNT);
        withdrawal.gasLimit = 14_000_000;
        _proveAndWarpToHoldable(withdrawal);

        BridgeHookTypes.Item[] memory items = new BridgeHookTypes.Item[](1);
        bytes32 id;
        (id, items[0]) = _holdWithdrawal(withdrawal);

        vm.prank(verdictWriter);
        policy.clearAndCompleteBatch{ gas: 2 ** 24 }(items, _expiries(items.length));

        _assertReleased(id);
        assertEq(fresh.balance, AMOUNT);
    }

    /// @notice Tests that a deposit that a withdrawal's target completes during the batch, after
    ///         its verdict is recorded, does not emit CompletionFailed when the batch reaches it.
    function test_clearAndCompleteBatch_completedDuringBatch_succeeds() external {
        _depositETH(alice, bob, AMOUNT);
        (bytes32 depositId, BridgeHookTypes.Item memory deposit) = _heldDeposit();
        ComplianceWithdrawals_DepositCompleter completer = new ComplianceWithdrawals_DepositCompleter(module, deposit);
        Types.WithdrawalTransaction memory withdrawal = _withdrawal(0, alice, address(completer), 0);
        withdrawal.gasLimit = 1_000_000;
        _proveAndWarpToHoldable(withdrawal);

        BridgeHookTypes.Item[] memory items = new BridgeHookTypes.Item[](2);
        bytes32 withdrawalId;
        (withdrawalId, items[0]) = _holdWithdrawal(withdrawal);
        items[1] = deposit;

        vm.prank(verdictWriter);
        policy.clearAndCompleteBatch{ gas: 2 ** 24 }(items, _expiries(items.length));

        Vm.Log[] memory logs = vm.getRecordedLogs();
        (uint256 published,) = _find(logs, address(optimismPortal2), TRANSACTION_DEPOSITED);
        (uint256 failed,) = _find(logs, address(policy), CompletionFailed.selector);
        assertEq(published, 1, "published");
        assertEq(failed, 0, "failed");
        _assertReleased(withdrawalId);
        _assertReleased(depositId);
    }

    /// @notice Tests the path of a clean user: finalizing without a verdict before the hold delay
    ///         has passed reverts and consumes nothing, and the same withdrawal is paid once it
    ///         has a verdict.
    function test_withdrawal_clearedAfterRejection_succeeds() external {
        Types.WithdrawalTransaction memory withdrawal = _withdrawal(0, alice, bob, AMOUNT);
        (bytes32 id,) = _itemOf(withdrawal);
        bytes32 withdrawalHash = _prove(withdrawal);
        uint256 holdableAt = _warpToFinalizable(withdrawalHash) + HOLD_DELAY;
        uint256 bobBalance = bob.balance;

        vm.warp(holdableAt - 1);
        vm.expectRevert(abi.encodeWithSelector(IVisionPolicyV1.VisionPolicyV1_NotYetHoldable.selector, holdableAt));
        optimismPortal2.finalizeWithdrawalTransaction(withdrawal);

        assertFalse(optimismPortal2.finalizedWithdrawals(withdrawalHash));

        _clear(id);
        optimismPortal2.finalizeWithdrawalTransaction(withdrawal);

        assertEq(bob.balance, bobBalance + AMOUNT);
        assertFalse(optimismPortal2.heldWithdrawals(id));
        assertEq(address(module).balance, 0);
    }

    /// @notice Tests that a withdrawal to a denied recipient is held at the first attempt, with no
    ///         hold delay, and completes only once the entry is removed.
    function test_completeWithdrawal_afterRecipientUndenied_succeeds() external {
        Types.WithdrawalTransaction memory withdrawal = _withdrawal(0, alice, bob, AMOUNT);
        _warpToFinalizable(_prove(withdrawal));
        _deny(bob);
        uint256 bobBalance = bob.balance;

        (bytes32 id, BridgeHookTypes.Item memory item) = _holdWithdrawal(withdrawal);
        _assertHeldWithdrawal(id);

        _clear(id);
        vm.expectRevert(IComplianceModule.ComplianceModule_PolicyRefused.selector);
        module.completeWithdrawal(item);

        _assertHeldWithdrawal(id);
        assertEq(address(module).balance, AMOUNT);

        _undeny(bob);
        module.completeWithdrawal(item);

        assertEq(bob.balance, bobBalance + AMOUNT);
        _assertReleased(id);
    }

    /// @notice Tests that the deny list applies to the recipient of a bridge transfer, not to the
    ///         bridge that the Portal calls. A token withdrawal from an allowlisted sender to a
    ///         denied recipient is held at the first attempt, a clear verdict does not complete it,
    ///         and it completes once the entry is removed.
    function test_completeWithdrawal_afterBridgeRecipientUndenied_succeeds() external {
        _escrow(AMOUNT);
        _allowlist(alice);
        _deny(bob);
        Types.WithdrawalTransaction memory withdrawal = _erc20Withdrawal(0, alice, bob, AMOUNT);
        _warpToFinalizable(_prove(withdrawal));

        (bytes32 id, BridgeHookTypes.Item memory item) = _holdWithdrawal(withdrawal);
        _assertHeldWithdrawal(id);
        _assertTokenCustody({ _escrowed: 0, _held: AMOUNT });

        _clear(id);
        vm.expectRevert(IComplianceModule.ComplianceModule_PolicyRefused.selector);
        module.completeWithdrawal(item);

        _assertHeldWithdrawal(id);
        _assertTokenCustody({ _escrowed: 0, _held: AMOUNT });

        _undeny(bob);
        module.completeWithdrawal(item);

        assertEq(L1Token.balanceOf(bob), AMOUNT);
        _assertTokenCustody({ _escrowed: 0, _held: 0 });
        _assertReleased(id);
    }

    /// @notice Tests that a withdrawal whose verdict expired is screened as one without a verdict:
    ///         it is rejected until the hold delay has passed and held after it. Completion is
    ///         refused while the verdict is expired and succeeds on a new verdict.
    function test_completeWithdrawal_afterVerdictRenewed_succeeds() external {
        Types.WithdrawalTransaction memory withdrawal = _withdrawal(0, alice, bob, AMOUNT);
        (bytes32 id,) = _itemOf(withdrawal);
        uint256 holdableAt = _warpToFinalizable(_prove(withdrawal)) + HOLD_DELAY;
        uint256 bobBalance = bob.balance;

        vm.prank(verdictWriter);
        policy.clear(id, uint64(block.timestamp + 1));
        vm.warp(block.timestamp + 1);
        vm.expectRevert(abi.encodeWithSelector(IVisionPolicyV1.VisionPolicyV1_NotYetHoldable.selector, holdableAt));
        optimismPortal2.finalizeWithdrawalTransaction(withdrawal);

        vm.warp(holdableAt);
        (bytes32 heldId, BridgeHookTypes.Item memory item) = _holdWithdrawal(withdrawal);

        assertEq(heldId, id);
        _assertHeldWithdrawal(id);
        assertEq(bob.balance, bobBalance);

        vm.expectRevert(IComplianceModule.ComplianceModule_PolicyRefused.selector);
        module.completeWithdrawal(item);

        _clear(id);
        module.completeWithdrawal(item);

        assertEq(bob.balance, bobBalance + AMOUNT);
        _assertReleased(id);
    }

    /// @notice Tests that a Fee Vault's withdrawal is paid with no verdict and no allowlist entry.
    function test_withdrawal_feeVault_succeeds() external {
        Types.WithdrawalTransaction memory withdrawal = _withdrawal(0, Predeploys.SEQUENCER_FEE_WALLET, bob, AMOUNT);
        _warpToFinalizable(_prove(withdrawal));
        uint256 bobBalance = bob.balance;

        optimismPortal2.finalizeWithdrawalTransaction(withdrawal);

        assertEq(bob.balance, bobBalance + AMOUNT);
        assertEq(address(module).balance, 0);
    }

    /// @notice Tests that a held withdrawal runs once. It cannot be finalized again while held or
    ///         completed again after completion, even with a new verdict.
    function test_completeWithdrawal_twice_reverts() external {
        Types.WithdrawalTransaction memory withdrawal = _withdrawal(0, alice, address(recorder), AMOUNT);
        _proveAndWarpToHoldable(withdrawal);
        (bytes32 id, BridgeHookTypes.Item memory item) = _holdWithdrawal(withdrawal);

        vm.expectRevert(IOptimismPortal2.OptimismPortal_AlreadyFinalized.selector);
        optimismPortal2.finalizeWithdrawalTransaction(withdrawal);

        _clear(id);
        module.completeWithdrawal(item);

        _clear(id);
        vm.expectRevert(IComplianceModule.ComplianceModule_ItemNotHeld.selector);
        module.completeWithdrawal(item);

        assertEq(recorder.calls(), 1);
        assertEq(address(recorder).balance, AMOUNT);
    }

    /// @notice Tests that a completion whose target call fails reverts and changes nothing. The
    ///         withdrawal keeps its hold, its verdict and its ETH, and completes once the target
    ///         accepts the call.
    function test_completeWithdrawal_afterTargetFixed_succeeds() external {
        address target = makeAddr("target");
        vm.etch(target, REVERTING_CODE);
        Types.WithdrawalTransaction memory withdrawal = _withdrawal(0, alice, target, AMOUNT);
        _proveAndWarpToHoldable(withdrawal);
        (bytes32 id, BridgeHookTypes.Item memory item) = _holdWithdrawal(withdrawal);
        _clear(id);
        uint64 expiry = _expiry();

        vm.expectRevert(IOptimismPortal2.OptimismPortal_TargetCallFailed.selector);
        module.completeWithdrawal(item);

        _assertHeldWithdrawal(id);
        assertEq(module.items(id).expiresAt, expiry);
        assertEq(address(module).balance, AMOUNT);

        vm.etch(target, hex"");
        module.completeWithdrawal(item);

        assertEq(target.balance, AMOUNT);
        _assertReleased(id);
    }

    /// @notice Tests that a held withdrawal whose relay fails in the messenger still completes.
    ///         Its ETH moves from the module to the messenger, and anyone can replay the message
    ///         there. The replay does not reach the hook, so the deny list no longer applies.
    function test_completeWithdrawal_messengerRelayFails_succeeds() external {
        address target = makeAddr("target");
        vm.etch(target, REVERTING_CODE);
        Types.WithdrawalTransaction memory withdrawal = _messageWithdrawal(0, alice, target, AMOUNT, hex"");
        bytes32 messageHash = keccak256(withdrawal.data);
        _proveAndWarpToHoldable(withdrawal);
        (bytes32 id, BridgeHookTypes.Item memory item) = _holdWithdrawal(withdrawal);

        _clear(id);
        module.completeWithdrawal(item);

        _assertReleased(id);
        assertTrue(l1CrossDomainMessenger.failedMessages(messageHash));
        assertEq(address(module).balance, 0);
        assertEq(address(l1CrossDomainMessenger).balance, AMOUNT);

        vm.etch(target, hex"");
        _deny(target);
        vm.prank(anyone);
        l1CrossDomainMessenger.relayMessage(withdrawal.nonce, alice, target, AMOUNT, MESSAGE_GAS_LIMIT, hex"");

        assertTrue(l1CrossDomainMessenger.successfulMessages(messageHash));
        assertEq(target.balance, AMOUNT);
    }

    /// @notice Tests that a pause stops the completion of held withdrawals but not of held
    ///         deposits, and that the withdrawal completes after the pause ends.
    function test_completeWithdrawal_afterUnpause_succeeds() external {
        Types.WithdrawalTransaction memory withdrawal = _withdrawal(0, alice, bob, AMOUNT);
        _proveAndWarpToHoldable(withdrawal);
        (bytes32 id, BridgeHookTypes.Item memory item) = _holdWithdrawal(withdrawal);
        _clear(id);
        _depositETH(alice, bob, AMOUNT);
        (bytes32 depositId, BridgeHookTypes.Item memory deposit) = _heldDeposit();
        _clear(depositId);
        uint256 bobBalance = bob.balance;

        vm.prank(superchainConfig.guardian());
        superchainConfig.pause(address(0));

        vm.expectRevert(IComplianceModule.ComplianceModule_Paused.selector);
        module.completeWithdrawal(item);
        _completeDeposit(deposit);
        _assertHeldWithdrawal(id);

        vm.prank(superchainConfig.guardian());
        superchainConfig.unpause(address(0));
        module.completeWithdrawal(item);

        assertEq(bob.balance, bobBalance + AMOUNT);
        _assertReleased(id);
    }

    /// @notice Tests that a flagged withdrawal with MAX_HOOKED_WITHDRAWAL_DATA bytes of data is held
    ///         within the transaction gas cap.
    function test_largeDataWithdrawal_held_succeeds() external {
        Types.WithdrawalTransaction memory withdrawal = _largeDataWithdrawal();
        (bytes32 id,) = _itemOf(withdrawal);
        vm.warp(_warpToFinalizable(_proveWithoutFFI(withdrawal)) + HOLD_DELAY);

        assertTrue(_finalizeWithinTxCap(withdrawal));

        _assertHeldWithdrawal(id);
        assertEq(address(module).balance, AMOUNT);
    }

    /// @notice Tests that a cleared withdrawal with MAX_HOOKED_WITHDRAWAL_DATA bytes of data is
    ///         paid within the transaction gas cap.
    function test_largeDataWithdrawal_paid_succeeds() external {
        Types.WithdrawalTransaction memory withdrawal = _largeDataWithdrawal();
        (bytes32 id,) = _itemOf(withdrawal);
        _warpToFinalizable(_proveWithoutFFI(withdrawal));
        _clear(id);
        uint256 bobBalance = bob.balance;

        assertTrue(_finalizeWithinTxCap(withdrawal));

        assertEq(bob.balance, bobBalance + AMOUNT);
        assertFalse(optimismPortal2.heldWithdrawals(id));
    }

    /// @notice Tests that the verdict writer clears and completes a held withdrawal with
    ///         MAX_HOOKED_WITHDRAWAL_DATA bytes of data within the transaction gas cap.
    function test_largeDataWithdrawal_heldThenCompleted_succeeds() external {
        Types.WithdrawalTransaction memory withdrawal = _largeDataWithdrawal();
        vm.warp(_warpToFinalizable(_proveWithoutFFI(withdrawal)) + HOLD_DELAY);
        (bytes32 id, BridgeHookTypes.Item memory item) = _holdWithdrawal(withdrawal);
        item.data = hex"";
        vm.prank(policyOwner);
        policy.setVerdictWriter(address(zeroDataCaller));
        uint256 bobBalance = bob.balance;

        assertTrue(
            _callWithinTxCap(
                address(zeroDataCaller),
                abi.encodeCall(zeroDataCaller.clearAndComplete, (policy, item, MAX_HOOKED_WITHDRAWAL_DATA, _expiry()))
            )
        );

        assertEq(bob.balance, bobBalance + AMOUNT);
        assertEq(address(module).balance, 0);
        _assertReleased(id);
    }

    /// @notice Builds an ETH withdrawal to bob sent straight to the L2ToL1MessagePasser, whose
    ///         data is MAX_HOOKED_WITHDRAWAL_DATA zero bytes.
    function _largeDataWithdrawal() internal view returns (Types.WithdrawalTransaction memory withdrawal_) {
        withdrawal_ = _withdrawal(0, alice, bob, AMOUNT);
        withdrawal_.data = new bytes(MAX_HOOKED_WITHDRAWAL_DATA);
    }

    /// @notice Finalizes a withdrawal proven by this contract, whose data is all zeros, within the
    ///         transaction gas cap. The call goes through zeroDataCaller, which rebuilds the data.
    function _finalizeWithinTxCap(Types.WithdrawalTransaction memory _tx) internal returns (bool) {
        Types.WithdrawalTransaction memory withoutData = Types.WithdrawalTransaction({
            nonce: _tx.nonce,
            sender: _tx.sender,
            target: _tx.target,
            value: _tx.value,
            gasLimit: _tx.gasLimit,
            data: hex""
        });
        return _callWithinTxCap(
            address(zeroDataCaller),
            abi.encodeCall(zeroDataCaller.finalize, (optimismPortal2, withoutData, _tx.data.length, address(this)))
        );
    }

    /// @notice Escrows L1Token in the bridge with a deposit that proceeds, so that a token
    ///         withdrawal has something to pay from.
    function _escrow(uint256 _amount) internal {
        _allowlist(depositor);
        _depositERC20(depositor, depositor, _amount);
    }
}
