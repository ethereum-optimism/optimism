// SPDX-License-Identifier: MIT
pragma solidity 0.8.15;

// Forge
import { VmSafe } from "forge-std/Vm.sol";
import { stdStorage, StdStorage } from "forge-std/StdStorage.sol";

// Testing
import { CommonTest } from "test/setup/CommonTest.sol";
import { NextImpl } from "test/mocks/NextImpl.sol";
import { EIP1967Helper } from "test/mocks/EIP1967Helper.sol";
import { OptimismPortal2_TestInit } from "test/setup/OptimismPortal2TestInit.sol";
import { DisputeGames } from "test/setup/DisputeGames.sol";

// Scripts
import { ForgeArtifacts, StorageSlot } from "scripts/libraries/ForgeArtifacts.sol";
import { DeployUtils } from "scripts/libraries/DeployUtils.sol";

// Libraries
import { Types } from "src/libraries/Types.sol";
import { Hashing } from "src/libraries/Hashing.sol";
import { Encoding } from "src/libraries/Encoding.sol";
import { Constants } from "src/libraries/Constants.sol";
import { Predeploys } from "src/libraries/Predeploys.sol";
import { AddressAliasHelper } from "src/vendor/AddressAliasHelper.sol";
import { Features } from "src/libraries/Features.sol";
import { BridgeHookTypes } from "src/libraries/BridgeHookTypes.sol";
import { BridgeHookHashing } from "src/libraries/BridgeHookHashing.sol";
import { Math } from "@openzeppelin/contracts/utils/math/Math.sol";
import "src/dispute/lib/Types.sol";
import { UnknownChainId } from "src/dispute/lib/Errors.sol";

// Interfaces
import { IResourceMetering } from "interfaces/L1/IResourceMetering.sol";
import { IOptimismPortal2 as IOptimismPortal } from "interfaces/L1/IOptimismPortal2.sol";
import { IDisputeGame } from "interfaces/dispute/IDisputeGame.sol";

import { IProxy } from "interfaces/universal/IProxy.sol";
import { Proxy } from "src/universal/Proxy.sol";
import { IAnchorStateRegistry } from "interfaces/dispute/IAnchorStateRegistry.sol";
import { IFaultDisputeGame } from "interfaces/dispute/IFaultDisputeGame.sol";
import { IETHLockbox } from "interfaces/L1/IETHLockbox.sol";
import { IBridgeHook } from "interfaces/L1/IBridgeHook.sol";
import { IProxyAdminOwnedBase } from "interfaces/universal/IProxyAdminOwnedBase.sol";
import { ICrossDomainMessenger } from "interfaces/universal/ICrossDomainMessenger.sol";
import { IStandardBridge } from "interfaces/universal/IStandardBridge.sol";
import { IL1StandardBridge } from "interfaces/L1/IL1StandardBridge.sol";

/// @title OptimismPortal2_GasKeepingTarget_Harness
/// @notice Withdrawal target that uses almost all the gas it gets and then returns normally.
contract OptimismPortal2_GasKeepingTarget_Harness {
    fallback() external payable {
        while (gasleft() > 2_000) { }
    }
}

/// @title OptimismPortal2_Reentrancy_TestInit
/// @notice Gives the test contract hook and bridge callbacks that can re-enter the Portal.
abstract contract OptimismPortal2_Reentrancy_TestInit is OptimismPortal2_TestInit {
    /// @notice Verdict that screenDeposit and screenWithdrawal return.
    bool internal pass;

    /// @notice Selector of the one callback that re-enters.
    bytes4 internal reenterFrom;

    /// @notice Portal call that the re-entering callback makes.
    bytes internal reentry;

    /// @notice Whether screenWithdrawal runs out of gas.
    bool internal screenOutOfGas;

    function screenDeposit(BridgeHookTypes.Item calldata) external returns (bool) {
        _reenter();
        return pass;
    }

    function holdDeposit(BridgeHookTypes.Item calldata) external payable {
        _reenter();
    }

    function screenWithdrawal(BridgeHookTypes.Item calldata, uint256) external returns (bool) {
        while (screenOutOfGas) { }
        _reenter();
        return pass;
    }

    function holdWithdrawal(BridgeHookTypes.Item calldata) external payable {
        _reenter();
    }

    function holdERC20(bytes32, BridgeHookTypes.Direction, bytes calldata) external {
        _reenter();
    }

    function restoreERC20(bytes32, BridgeHookTypes.Direction, bytes calldata) external {
        _reenter();
    }

    /// @notice Makes the re-entry if this callback is the one set, and bubbles up its revert.
    function _reenter() internal {
        if (msg.sig != reenterFrom) return;
        delete reenterFrom;
        (bool success, bytes memory returnData) = address(optimismPortal2).call(reentry);
        if (!success) {
            assembly {
                revert(add(returnData, 0x20), mload(returnData))
            }
        }
    }
}

/// @title OptimismPortal2_Version_Test
/// @notice Test contract for OptimismPortal2 `version` function.
contract OptimismPortal2_Version_Test is OptimismPortal2_TestInit {
    /// @notice Tests that the version function returns a valid string. We avoid testing the
    ///         specific value of the string as it changes frequently.
    function test_version_succeeds() external view {
        assert(bytes(optimismPortal2.version()).length > 0);
    }
}

/// @title OptimismPortal2_Constructor_Test
/// @notice Test contract for OptimismPortal2 `constructor` function.
contract OptimismPortal2_Constructor_Test is OptimismPortal2_TestInit {
    /// @notice Tests that the constructor sets the correct values.
    function test_constructor_succeeds() external virtual {
        IOptimismPortal opImpl = IOptimismPortal(payable(EIP1967Helper.getImplementation(address(optimismPortal2))));
        assertEq(address(opImpl.anchorStateRegistry()), address(0));
        assertEq(address(opImpl.systemConfig()), address(0));
        assertEq(opImpl.l2Sender(), address(0));
        assertEq(address(opImpl.anchorStateRegistry()), address(0));
        assertEq(address(opImpl.ethLockbox()), address(0));
        // The delay lives in proxy storage; only its bounds are set on the implementation.
        assertEq(opImpl.proofMaturityDelaySeconds(), 0);
        assertEq(opImpl.minProofMaturityDelaySeconds(), deploy.cfg().minProofMaturityDelaySeconds());
        assertEq(opImpl.maxProofMaturityDelaySeconds(), deploy.cfg().maxProofMaturityDelaySeconds());
    }

    /// @notice Tests that the constructor rejects a zero lower bound.
    function test_constructor_zeroMinBound_reverts() external {
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidProofMaturityDelayBounds.selector);
        DeployUtils.create1({
            _name: "OptimismPortal2",
            _args: DeployUtils.encodeConstructor(abi.encodeCall(IOptimismPortal.__constructor__, (0, 1)))
        });
    }

    /// @notice Tests that the constructor rejects inverted bounds.
    function test_constructor_invertedBounds_reverts() external {
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidProofMaturityDelayBounds.selector);
        DeployUtils.create1({
            _name: "OptimismPortal2",
            _args: DeployUtils.encodeConstructor(abi.encodeCall(IOptimismPortal.__constructor__, (2, 1)))
        });
    }
}

/// @title OptimismPortal2_Initialize_Test
/// @notice Test contract for OptimismPortal2 `initialize` function.
contract OptimismPortal2_Initialize_Test is OptimismPortal2_TestInit {
    /// @notice Tests that the initializer sets the correct values.
    function test_initialize_succeeds() public virtual {
        assertEq(address(optimismPortal2.anchorStateRegistry()), address(anchorStateRegistry));
        assertEq(address(optimismPortal2.disputeGameFactory()), address(disputeGameFactory));
        assertEq(address(optimismPortal2.superchainConfig()), address(superchainConfig));
        assertEq(optimismPortal2.l2Sender(), Constants.DEFAULT_L2_SENDER);
        assertEq(optimismPortal2.paused(), false);
        assertEq(address(optimismPortal2.systemConfig()), address(systemConfig));

        if (isUsingLockbox()) {
            assertEq(address(optimismPortal2.ethLockbox()), address(ethLockbox));
        } else {
            assertEq(address(optimismPortal2.ethLockbox()), address(0));
        }

        if (isUsingCustomGasToken()) {
            assertTrue(optimismPortal2.systemConfig().isFeatureEnabled(Features.CUSTOM_GAS_TOKEN));
        } else if (!isUsingLockbox()) {
            assertFalse(optimismPortal2.systemConfig().isFeatureEnabled(Features.CUSTOM_GAS_TOKEN));
        }

        returnIfForkTest(
            "OptimismPortal2_Initialize_Test: Do not check guardian and respectedGameType on forked networks"
        );
        address guardian = superchainConfig.guardian();

        // This check is not valid for forked tests, as the guardian is not the same as the one in hardhat.json
        assertEq(guardian, deploy.cfg().superchainConfigGuardian());

        // This check is not valid on forked tests as the respectedGameType varies between OP Chains.
        assertEq(optimismPortal2.respectedGameType().raw(), deploy.cfg().respectedGameType());
    }

    /// @notice Tests that the initializer value is correct. Trivial test for normal
    ///         initialization but confirms that the initValue is not incremented incorrectly if
    ///         an upgrade function is not present.
    function test_initialize_correctInitializerValue_succeeds() public {
        // Get the slot for _initialized.
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "_initialized");

        // Get the initializer value.
        bytes32 slotVal = vm.load(address(optimismPortal2), bytes32(slot.slot));
        uint8 val = uint8(uint256(slotVal) & 0xFF);

        // Assert that the initializer value matches the expected value.
        assertEq(val, optimismPortal2.initVersion());
    }
    /// @notice Tests that the initialize function reverts if called by a non-proxy admin or owner.
    /// @param _sender The address of the sender to test.

    function testFuzz_initialize_interopNotProxyAdminOrProxyAdminOwner_reverts(address _sender) public {
        // Prank as the not ProxyAdmin or ProxyAdmin owner.
        vm.assume(_sender != address(proxyAdmin) && _sender != proxyAdminOwner);

        // Get the slot for _initialized.
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "_initialized");

        // Set the initialized slot to 0.
        vm.store(address(optimismPortal2), bytes32(slot.slot), bytes32(0));

        // Expect the revert with `ProxyAdminOwnedBase_NotProxyAdminOrProxyAdminOwner` selector.
        vm.expectRevert(IProxyAdminOwnedBase.ProxyAdminOwnedBase_NotProxyAdminOrProxyAdminOwner.selector);

        // Call the `initialize` function with the sender
        vm.prank(_sender);
        optimismPortal2.initialize(
            systemConfig, anchorStateRegistry, ethLockbox, portalProofMaturityDelay, IBridgeHook(address(0))
        );
    }

    /// @notice Tests that the initialize function reverts when lockbox state is invalid.
    function test_initialize_invalidLockboxState_reverts() external {
        // Get the slot for _initialized.
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "_initialized");

        // Set the initialized slot to 0.
        vm.store(address(optimismPortal2), bytes32(slot.slot), bytes32(0));

        // Enable ETH_LOCKBOX feature but clear the lockbox address to create invalid state.
        if (!systemConfig.isFeatureEnabled(Features.ETH_LOCKBOX)) {
            vm.prank(address(proxyAdmin));
            systemConfig.setFeature(Features.ETH_LOCKBOX, true);
        }

        // Clear the lockbox address.
        StorageSlot memory lockboxSlot = ForgeArtifacts.getSlot("OptimismPortal2", "ethLockbox");
        vm.store(address(optimismPortal2), bytes32(lockboxSlot.slot), bytes32(0));

        // Expect the revert with `OptimismPortal_InvalidLockboxState` selector.
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidLockboxState.selector);

        // Call the `initialize` function
        vm.prank(address(proxyAdmin));
        optimismPortal2.initialize(
            systemConfig,
            anchorStateRegistry,
            IETHLockbox(address(0)),
            portalProofMaturityDelay,
            IBridgeHook(address(0))
        );
    }

    /// @notice Tests that the initialize function reverts if called by a non-proxy admin or owner.
    /// @param _sender The address of the sender to test.
    function testFuzz_initialize_notProxyAdminOrProxyAdminOwner_reverts(address _sender) public {
        // Prank as the not ProxyAdmin or ProxyAdmin owner.
        vm.assume(_sender != address(proxyAdmin) && _sender != proxyAdminOwner);

        // Get the slot for _initialized.
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "_initialized");

        // Set the initialized slot to 0.
        vm.store(address(optimismPortal2), bytes32(slot.slot), bytes32(0));

        // Expect the revert with `ProxyAdminOwnedBase_NotProxyAdminOrProxyAdminOwner` selector.
        vm.expectRevert(IProxyAdminOwnedBase.ProxyAdminOwnedBase_NotProxyAdminOrProxyAdminOwner.selector);

        // Call the `initialize` function with the sender
        vm.prank(_sender);
        optimismPortal2.initialize(
            systemConfig,
            anchorStateRegistry,
            IETHLockbox(address(0)),
            portalProofMaturityDelay,
            IBridgeHook(address(0))
        );
    }

    /// @notice Tests that the initializer stores the proof maturity delay and emits the event.
    function test_initialize_setsProofMaturityDelay_succeeds() external {
        uint256 newDelay = optimismPortal2.minProofMaturityDelaySeconds();

        // Reset the initialized slot so initialize() can run again.
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "_initialized");
        vm.store(address(optimismPortal2), bytes32(slot.slot), bytes32(0));

        // Passing a zero lockbox keeps the current one, so this works in every feature mode.
        vm.expectEmit(address(optimismPortal2));
        emit ProofMaturityDelaySecondsSet(newDelay);
        vm.prank(address(proxyAdmin));
        optimismPortal2.initialize(
            systemConfig, anchorStateRegistry, IETHLockbox(address(0)), newDelay, IBridgeHook(address(0))
        );

        assertEq(optimismPortal2.proofMaturityDelaySeconds(), newDelay);
    }

    /// @notice Tests that the initializer rejects a proof maturity delay outside the bounds.
    function test_initialize_proofMaturityDelayOutOfBounds_reverts() external {
        uint256 tooHigh = optimismPortal2.maxProofMaturityDelaySeconds() + 1;

        // Reset the initialized slot so initialize() can run again.
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "_initialized");
        vm.store(address(optimismPortal2), bytes32(slot.slot), bytes32(0));

        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidProofMaturityDelay.selector);
        vm.prank(address(proxyAdmin));
        optimismPortal2.initialize(
            systemConfig, anchorStateRegistry, IETHLockbox(address(0)), tooHigh, IBridgeHook(address(0))
        );
    }
}

/// @title OptimismPortal2_MinimumGasLimit_Test
/// @notice Test contract for OptimismPortal2 `minimumGasLimit` function.
contract OptimismPortal2_MinimumGasLimit_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `minimumGasLimit` succeeds for various calldata sizes.
    /// @dev The gas limit should be 21k for 0 calldata and increase linearly for larger calldata
    ///      sizes.
    function test_minimumGasLimit_zeroCalldata_succeeds() external view {
        assertEq(optimismPortal2.minimumGasLimit(0), 21_000);
    }

    /// @notice Tests that `minimumGasLimit` increases linearly with calldata size.
    function testFuzz_minimumGasLimit_increasesLinearly_succeeds(uint64 _byteCount) external view {
        // Bound to prevent overflow: ensure _byteCount * 40 + 21000 fits in uint64
        // Max safe value: (type(uint64).max - 21000) / 40
        _byteCount = uint64(bound(_byteCount, 1, (type(uint64).max - 21_000) / 40 - 1));

        uint64 gasLimit1 = optimismPortal2.minimumGasLimit(_byteCount);
        uint64 gasLimit2 = optimismPortal2.minimumGasLimit(_byteCount + 1);

        // Should increase by exactly 40 gas per byte
        assertEq(gasLimit2, gasLimit1 + 40);

        // Should always be at least 21k base cost + linear increase
        assertEq(gasLimit1, 21_000 + (_byteCount * 40));
    }
}

/// @title OptimismPortal2_Paused_Test
/// @notice Test contract for OptimismPortal2 `paused` function.
contract OptimismPortal2_Paused_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `paused` returns the correct paused status.
    function test_paused_succeeds() external view {
        assertEq(optimismPortal2.paused(), systemConfig.paused());
    }
}

/// @title OptimismPortal2_ProofMaturityDelaySeconds_Test
/// @notice Test contract for OptimismPortal2 `proofMaturityDelaySeconds` function.
contract OptimismPortal2_ProofMaturityDelaySeconds_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `proofMaturityDelaySeconds` returns a delay within the configured bounds.
    function test_proofMaturityDelaySeconds_succeeds() external view {
        uint256 delay = optimismPortal2.proofMaturityDelaySeconds();
        assertTrue(delay > 0);
        assertGe(delay, optimismPortal2.minProofMaturityDelaySeconds());
        assertLe(delay, optimismPortal2.maxProofMaturityDelaySeconds());
    }
}

/// @title OptimismPortal2_MinProofMaturityDelaySeconds_Test
/// @notice Test contract for OptimismPortal2 `minProofMaturityDelaySeconds` function.
contract OptimismPortal2_MinProofMaturityDelaySeconds_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `minProofMaturityDelaySeconds` returns the configured lower bound.
    function test_minProofMaturityDelaySeconds_succeeds() external view {
        assertEq(optimismPortal2.minProofMaturityDelaySeconds(), deploy.cfg().minProofMaturityDelaySeconds());
    }
}

/// @title OptimismPortal2_MaxProofMaturityDelaySeconds_Test
/// @notice Test contract for OptimismPortal2 `maxProofMaturityDelaySeconds` function.
contract OptimismPortal2_MaxProofMaturityDelaySeconds_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `maxProofMaturityDelaySeconds` returns the configured upper bound.
    function test_maxProofMaturityDelaySeconds_succeeds() external view {
        assertEq(optimismPortal2.maxProofMaturityDelaySeconds(), deploy.cfg().maxProofMaturityDelaySeconds());
    }
}

/// @title OptimismPortal2_SetProofMaturityDelaySeconds_Test
/// @notice Test contract for OptimismPortal2 `setProofMaturityDelaySeconds` function.
contract OptimismPortal2_SetProofMaturityDelaySeconds_Test is OptimismPortal2_TestInit {
    /// @notice Tests that the ProxyAdmin owner can set any in-range delay and the event is emitted.
    /// @param _delay The new proof maturity delay.
    function testFuzz_setProofMaturityDelaySeconds_succeeds(uint256 _delay) external {
        _delay = bound(
            _delay, optimismPortal2.minProofMaturityDelaySeconds(), optimismPortal2.maxProofMaturityDelaySeconds()
        );

        vm.expectEmit(address(optimismPortal2));
        emit ProofMaturityDelaySecondsSet(_delay);
        vm.prank(proxyAdminOwner);
        optimismPortal2.setProofMaturityDelaySeconds(_delay);

        assertEq(optimismPortal2.proofMaturityDelaySeconds(), _delay);
    }

    /// @notice Tests that only the ProxyAdmin owner can set the delay.
    /// @param _caller The address attempting the call.
    function testFuzz_setProofMaturityDelaySeconds_notProxyAdminOwner_reverts(address _caller) external {
        vm.assume(_caller != proxyAdminOwner);
        uint256 delay = optimismPortal2.minProofMaturityDelaySeconds();

        vm.expectRevert(IProxyAdminOwnedBase.ProxyAdminOwnedBase_NotProxyAdminOwner.selector);
        vm.prank(_caller);
        optimismPortal2.setProofMaturityDelaySeconds(delay);
    }

    /// @notice Tests that a delay below the lower bound is rejected.
    function test_setProofMaturityDelaySeconds_belowMin_reverts() external {
        uint256 tooLow = optimismPortal2.minProofMaturityDelaySeconds() - 1;

        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidProofMaturityDelay.selector);
        vm.prank(proxyAdminOwner);
        optimismPortal2.setProofMaturityDelaySeconds(tooLow);
    }

    /// @notice Tests that a delay above the upper bound is rejected.
    function test_setProofMaturityDelaySeconds_aboveMax_reverts() external {
        uint256 tooHigh = optimismPortal2.maxProofMaturityDelaySeconds() + 1;

        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidProofMaturityDelay.selector);
        vm.prank(proxyAdminOwner);
        optimismPortal2.setProofMaturityDelaySeconds(tooHigh);
    }

    /// @notice Tests that lowering the delay applies to withdrawals that were already proven: a
    ///         withdrawal blocked under the old delay becomes finalizable as soon as the delay drops.
    function test_setProofMaturityDelaySeconds_lowerAppliesToProvenWithdrawal_succeeds() external {
        uint256 oldDelay = optimismPortal2.proofMaturityDelaySeconds();
        uint256 newDelay = optimismPortal2.minProofMaturityDelaySeconds();
        uint256 finalityDelay = anchorStateRegistry.disputeGameFinalityDelaySeconds();
        uint256 waitTime = newDelay > finalityDelay ? newDelay : finalityDelay;
        // The scenario needs room between the new delay (plus finality) and the old delay.
        assertLt(waitTime, oldDelay);

        // Prove the withdrawal.
        optimismPortal2.proveWithdrawalTransaction(_defaultTx, _proposedGameIndex, _outputRootProof, _withdrawalProof);
        uint256 provenAt = block.timestamp;

        // Treat the game as resolved for the defender at creation so only the delays gate finalization.
        vm.mockCall(address(game), abi.encodeCall(game.resolvedAt, ()), abi.encode(game.createdAt()));
        vm.mockCall(address(game), abi.encodeCall(game.status, ()), abi.encode(GameStatus.DEFENDER_WINS));

        // Past the new delay and the finality delay, but not the old delay: still blocked.
        vm.warp(provenAt + waitTime + 1);
        vm.expectRevert(IOptimismPortal.OptimismPortal_ProofNotOldEnough.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        // Lower the delay; the already-proven withdrawal is finalizable immediately.
        vm.prank(proxyAdminOwner);
        optimismPortal2.setProofMaturityDelaySeconds(newDelay);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
        assertTrue(optimismPortal2.finalizedWithdrawals(_withdrawalHash));
    }

    /// @notice Tests that raising the delay applies to withdrawals that were already proven: a
    ///         withdrawal that was finalizable under the old delay is blocked until the new one.
    function test_setProofMaturityDelaySeconds_raiseAppliesToProvenWithdrawal_succeeds() external {
        uint256 lowDelay = optimismPortal2.minProofMaturityDelaySeconds();
        uint256 highDelay = optimismPortal2.maxProofMaturityDelaySeconds();
        uint256 finalityDelay = anchorStateRegistry.disputeGameFinalityDelaySeconds();
        uint256 waitTime = lowDelay > finalityDelay ? lowDelay : finalityDelay;
        // The scenario needs room between the low delay (plus finality) and the high delay.
        assertLt(waitTime, highDelay);

        // Start from the low delay.
        vm.prank(proxyAdminOwner);
        optimismPortal2.setProofMaturityDelaySeconds(lowDelay);

        // Prove the withdrawal.
        optimismPortal2.proveWithdrawalTransaction(_defaultTx, _proposedGameIndex, _outputRootProof, _withdrawalProof);
        uint256 provenAt = block.timestamp;

        // Treat the game as resolved for the defender at creation so only the delays gate finalization.
        vm.mockCall(address(game), abi.encodeCall(game.resolvedAt, ()), abi.encode(game.createdAt()));
        vm.mockCall(address(game), abi.encodeCall(game.status, ()), abi.encode(GameStatus.DEFENDER_WINS));

        // Finalizable under the low delay.
        vm.warp(provenAt + waitTime + 1);
        optimismPortal2.checkWithdrawal(_withdrawalHash, address(this));

        // Raise the delay; the same withdrawal is blocked again.
        vm.prank(proxyAdminOwner);
        optimismPortal2.setProofMaturityDelaySeconds(highDelay);
        vm.expectRevert(IOptimismPortal.OptimismPortal_ProofNotOldEnough.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        // Once the new delay has passed it finalizes.
        vm.warp(provenAt + highDelay + 1);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
        assertTrue(optimismPortal2.finalizedWithdrawals(_withdrawalHash));
    }
}

/// @title OptimismPortal2_DisputeGameFactory_Test
/// @notice Test contract for OptimismPortal2 `disputeGameFactory` function.
contract OptimismPortal2_DisputeGameFactory_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `disputeGameFactory` returns the correct address.
    function test_disputeGameFactory_succeeds() external view {
        assertEq(address(optimismPortal2.disputeGameFactory()), address(disputeGameFactory));
    }
}

/// @title OptimismPortal2_SuperchainConfig_Test
/// @notice Test contract for OptimismPortal2 `superchainConfig` function.
contract OptimismPortal2_SuperchainConfig_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `superchainConfig` returns the correct address.
    function test_superchainConfig_succeeds() external view {
        assertEq(address(optimismPortal2.superchainConfig()), address(superchainConfig));
    }
}

/// @title OptimismPortal2_Guardian_Test
/// @notice Test contract for OptimismPortal2 `guardian` function.
contract OptimismPortal2_Guardian_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `guardian` returns the correct address.
    function test_guardian_succeeds() external view {
        assertEq(optimismPortal2.guardian(), systemConfig.guardian());
    }
}

/// @title OptimismPortal2_DisputeGameFinalityDelaySeconds_Test
/// @notice Test contract for OptimismPortal2 `disputeGameFinalityDelaySeconds` function.
contract OptimismPortal2_DisputeGameFinalityDelaySeconds_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `disputeGameFinalityDelaySeconds` returns the correct delay.
    function test_disputeGameFinalityDelaySeconds_succeeds() external view {
        assertEq(
            optimismPortal2.disputeGameFinalityDelaySeconds(), anchorStateRegistry.disputeGameFinalityDelaySeconds()
        );
    }
}

/// @title OptimismPortal2_RespectedGameType_Test
/// @notice Test contract for OptimismPortal2 `respectedGameType` function.
contract OptimismPortal2_RespectedGameType_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `respectedGameType` returns the correct game type.
    function test_respectedGameType_succeeds() external view {
        assertEq(optimismPortal2.respectedGameType().raw(), anchorStateRegistry.respectedGameType().raw());
    }
}

/// @title OptimismPortal2_RespectedGameTypeUpdatedAt_Test
/// @notice Test contract for OptimismPortal2 `respectedGameTypeUpdatedAt` function.
contract OptimismPortal2_RespectedGameTypeUpdatedAt_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `respectedGameTypeUpdatedAt` returns the correct timestamp.
    function test_respectedGameTypeUpdatedAt_succeeds() external view {
        assertEq(optimismPortal2.respectedGameTypeUpdatedAt(), anchorStateRegistry.retirementTimestamp());
    }
}

/// @title OptimismPortal2_DisputeGameBlacklist_Test
/// @notice Test contract for OptimismPortal2 `disputeGameBlacklist` function.
contract OptimismPortal2_DisputeGameBlacklist_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `disputeGameBlacklist` returns false for non-blacklisted games.
    function test_disputeGameBlacklist_nonBlacklisted_succeeds() external view {
        assertFalse(optimismPortal2.disputeGameBlacklist(game));
    }

    /// @notice Tests that `disputeGameBlacklist` returns the correct status for any game.
    function testFuzz_disputeGameBlacklist_succeeds(IDisputeGame _game) external view {
        bool expected = anchorStateRegistry.disputeGameBlacklist(_game);
        assertEq(optimismPortal2.disputeGameBlacklist(_game), expected);
    }
}

/// @title OptimismPortal2_NumProofSubmitters_Test
/// @notice Test contract for OptimismPortal2 `numProofSubmitters` function.
contract OptimismPortal2_NumProofSubmitters_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `numProofSubmitters` returns zero for unproven withdrawals.
    function test_numProofSubmitters_unprovenWithdrawal_succeeds() external view {
        bytes32 withdrawalHash = Hashing.hashWithdrawal(_defaultTx);
        assertEq(optimismPortal2.numProofSubmitters(withdrawalHash), 0);
    }

    /// @notice Tests that `numProofSubmitters` returns the correct count after proving.
    function test_numProofSubmitters_provenWithdrawal_succeeds() external {
        bytes32 withdrawalHash = Hashing.hashWithdrawal(_defaultTx);

        // Prove the withdrawal
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        assertEq(optimismPortal2.numProofSubmitters(withdrawalHash), 1);
    }

    /// @notice Tests that `numProofSubmitters` increases with multiple proofs.
    function testFuzz_numProofSubmitters_multipleProofs_succeeds(address _prover) external {
        vm.assume(_prover != address(0) && _prover != address(this));
        bytes32 withdrawalHash = Hashing.hashWithdrawal(_defaultTx);

        // First proof by this contract
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Second proof by different prover
        vm.prank(_prover);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        assertEq(optimismPortal2.numProofSubmitters(withdrawalHash), 2);
    }
}

/// @title OptimismPortal2_Receive_Test
/// @notice Test contract for OptimismPortal2 `receive` function.
contract OptimismPortal2_Receive_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `receive` successfully deposits ETH.
    function testFuzz_receive_succeeds(uint256 _value) external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        // Prevent overflow on an upgrade context
        _value = bound(_value, 0, type(uint256).max - address(ethLockbox).balance);
        uint256 balanceBefore = address(optimismPortal2).balance;
        uint256 lockboxBalanceBefore = address(ethLockbox).balance;
        _value = bound(_value, 0, type(uint256).max - balanceBefore);

        vm.expectEmit(address(optimismPortal2));
        emitTransactionDeposited({
            _from: alice,
            _to: alice,
            _value: _value,
            _mint: _value,
            _gasLimit: 100_000,
            _isCreation: false,
            _data: hex""
        });

        if (isUsingLockbox()) {
            // Expect call to the ETHLockbox to lock the funds only if the value is greater than 0.
            vm.expectCall(address(ethLockbox), _value, abi.encodeCall(ethLockbox.lockETH, ()), _value > 0 ? 1 : 0);
        }

        // give alice money and send as an eoa
        vm.deal(alice, _value);
        vm.prank(alice, alice);
        (bool s,) = address(optimismPortal2).call{ value: _value }(hex"");

        assertTrue(s);

        if (isUsingLockbox()) {
            assertEq(address(optimismPortal2).balance, balanceBefore);
            assertEq(address(ethLockbox).balance, lockboxBalanceBefore + _value);
        } else {
            assertEq(address(optimismPortal2).balance, balanceBefore + _value);
        }
    }

    function testFuzz_receive_withLockbox_succeeds(uint256 _value) external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        // Prevent overflow on an upgrade context.
        // We use a dummy lockbox here because the real one won't work for upgrade tests.
        address dummyLockbox = address(0xdeadbeef);
        _value = bound(_value, 0, type(uint256).max - address(dummyLockbox).balance);
        uint256 balanceBefore = address(optimismPortal2).balance;
        uint256 lockboxBalanceBefore = address(dummyLockbox).balance;
        _value = bound(_value, 0, type(uint256).max - balanceBefore);

        // Enable the lockbox.
        forceEnableLockbox(dummyLockbox);

        // Expect the transaction deposited event.
        vm.expectEmit(address(optimismPortal2));
        emitTransactionDeposited({
            _from: alice,
            _to: alice,
            _value: _value,
            _mint: _value,
            _gasLimit: 100_000,
            _isCreation: false,
            _data: hex""
        });

        // Expect call to the ETHLockbox to lock the funds only if the value is greater than 0.
        vm.expectCall(address(dummyLockbox), _value, abi.encodeCall(ethLockbox.lockETH, ()), _value > 0 ? 1 : 0);

        // give alice money and send as an eoa
        vm.deal(alice, _value);
        vm.prank(alice, alice);
        (bool s,) = address(optimismPortal2).call{ value: _value }(hex"");

        assertTrue(s);
        assertEq(address(optimismPortal2).balance, balanceBefore);
        assertEq(address(dummyLockbox).balance, lockboxBalanceBefore + _value);
    }

    /// @notice Tests that `receive` reverts when custom gas token is enabled
    function testFuzz_receive_customGasToken_reverts(uint256 _value) external {
        skipIfSysFeatureDisabled(Features.CUSTOM_GAS_TOKEN);

        _value = bound(_value, 1, type(uint128).max);
        vm.deal(alice, _value);

        vm.prank(alice);
        vm.expectRevert(IOptimismPortal.OptimismPortal_NotAllowedOnCGTMode.selector);
        (bool revertsAsExpected,) = address(optimismPortal2).call{ value: _value }(hex"");
        assertTrue(revertsAsExpected, "expectRevert: call did not revert");
    }
}

/// @title OptimismPortal2_DonateETH_Test
/// @notice Test contract for OptimismPortal2 `donateETH` function.
contract OptimismPortal2_DonateETH_Test is OptimismPortal2_TestInit {
    /// @notice Tests that the donateETH function donates ETH and does no state read/write.
    function test_donateETH_succeeds(uint256 _amount) external {
        vm.startPrank(alice);
        vm.deal(alice, _amount);

        uint256 preBalance = address(optimismPortal2).balance;
        uint256 lockboxBalanceBefore = address(ethLockbox).balance;
        _amount = bound(_amount, 0, type(uint256).max - preBalance);

        vm.startStateDiffRecording();
        optimismPortal2.donateETH{ value: _amount }();
        VmSafe.AccountAccess[] memory accountAccesses = vm.stopAndReturnStateDiff();

        // not necessary since it's checked below
        assertEq(address(optimismPortal2).balance, preBalance + _amount);

        // check that the ETHLockbox balance is unchanged
        assertEq(address(ethLockbox).balance, lockboxBalanceBefore);

        // 0 for extcodesize of proxy before being called by this test,
        // 1 for the call to the proxy by the pranked address
        // 2 for the delegate call to the impl by the proxy
        assertEq(accountAccesses.length, 3);
        assertEq(uint8(accountAccesses[1].kind), uint8(VmSafe.AccountAccessKind.Call));
        assertEq(uint8(accountAccesses[2].kind), uint8(VmSafe.AccountAccessKind.DelegateCall));

        // to of 1 is the optimism portal proxy
        assertEq(accountAccesses[1].account, address(optimismPortal2));

        // accessor is the pranked address
        assertEq(accountAccesses[1].accessor, alice);

        // value is the amount of ETH donated
        assertEq(accountAccesses[1].value, _amount);

        // old balance is the balance of the optimism portal before the donation
        assertEq(accountAccesses[1].oldBalance, preBalance);

        // new balance is the balance of the optimism portal after the donation
        assertEq(accountAccesses[1].newBalance, preBalance + _amount);

        // data is the selector of the donateETH function
        assertEq(accountAccesses[1].data, abi.encodePacked(optimismPortal2.donateETH.selector));

        // reverted of alice call to proxy is false
        assertEq(accountAccesses[1].reverted, false);

        // reverted of delegate call of proxy to impl is false
        assertEq(accountAccesses[2].reverted, false);

        // storage accesses of delegate call of proxy to impl is empty (No storage read or write!)
        assertEq(accountAccesses[2].storageAccesses.length, 0);
    }
}

/// @title OptimismPortal2_MigrateLiquidity_Test
/// @notice Test contract for OptimismPortal2 `migrateLiquidity` function.
contract OptimismPortal2_MigrateLiquidity_Test is OptimismPortal2_TestInit {
    /// @notice Tests that liquidity migration requires a configured lockbox.
    function test_migrateLiquidity_noLockbox_reverts() external {
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "ethLockbox");
        vm.store(address(optimismPortal2), bytes32(slot.slot), bytes32(0));
        address proxyAdminOwner = optimismPortal2.proxyAdminOwner();

        vm.expectRevert(IOptimismPortal.OptimismPortal_NotUsingLockbox.selector);
        vm.prank(proxyAdminOwner);
        optimismPortal2.migrateLiquidity();
    }

    /// @notice Tests the liquidity migration from the portal to the lockbox reverts if not called
    ///         by the admin owner.
    function testFuzz_migrateLiquidity_notProxyAdminOwner_reverts(address _caller) external {
        vm.assume(_caller != optimismPortal2.proxyAdminOwner());
        vm.expectRevert(IProxyAdminOwnedBase.ProxyAdminOwnedBase_NotProxyAdminOwner.selector);
        vm.prank(_caller);
        optimismPortal2.migrateLiquidity();
    }

    /// @notice Tests that the liquidity migration from the portal to the lockbox succeeds.
    function test_migrateLiquidity_succeeds(uint256 _portalBalance) external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        _portalBalance = uint256(bound(_portalBalance, 0, type(uint256).max - address(ethLockbox).balance));
        vm.deal(address(optimismPortal2), _portalBalance);

        uint256 lockboxBalanceBefore = address(ethLockbox).balance;
        address proxyAdminOwner = optimismPortal2.proxyAdminOwner();

        vm.expectCall(address(ethLockbox), _portalBalance, abi.encodeCall(ethLockbox.lockETH, ()));

        vm.expectEmit(address(optimismPortal2));
        emit ETHMigrated(address(ethLockbox), _portalBalance);

        vm.prank(proxyAdminOwner);
        optimismPortal2.migrateLiquidity();

        assertEq(address(optimismPortal2).balance, 0);
        assertEq(address(ethLockbox).balance, lockboxBalanceBefore + _portalBalance);
    }

    /// @notice Tests that the ProxyAdmin owner cannot migrate ETH on a custom gas token chain.
    function test_migrateLiquidity_customGasToken_reverts() external {
        skipIfSysFeatureDisabled(Features.CUSTOM_GAS_TOKEN);
        assertTrue(systemConfig.isFeatureEnabled(Features.ETH_LOCKBOX));
        assertTrue(ethLockbox.authorizedPortals(optimismPortal2));
        vm.deal(address(optimismPortal2), 1 ether);
        uint256 lockboxBalanceBefore = address(ethLockbox).balance;
        address proxyAdminOwner = optimismPortal2.proxyAdminOwner();

        vm.expectRevert(IOptimismPortal.OptimismPortal_NotAllowedOnCGTMode.selector);
        vm.prank(proxyAdminOwner);
        optimismPortal2.migrateLiquidity();

        assertEq(address(optimismPortal2).balance, 1 ether);
        assertEq(address(ethLockbox).balance, lockboxBalanceBefore);
    }
}

/// @title OptimismPortal2_migrateToSharedDisputeGame_Test
/// @notice Test contract for OptimismPortal2 `migrateToSharedDisputeGame` function.
contract OptimismPortal2_migrateToSharedDisputeGame_Test is OptimismPortal2_TestInit {
    function setUp() public override {
        super.setUp();
        forceEnableInterop();
    }

    /// @notice Deploys a fresh ETHLockbox proxy pointed at the same implementation as the existing
    ///         `ethLockbox` and initializes it with `optimismPortal2` optionally authorized.
    function _deployLockbox(bool _authorizePortal) internal returns (IETHLockbox lockbox_) {
        address proxyAdminAddr = address(proxyAdmin);

        address impl = EIP1967Helper.getImplementation(address(ethLockbox));

        address newProxy = address(new Proxy(proxyAdminAddr));
        IOptimismPortal[] memory portals = new IOptimismPortal[](_authorizePortal ? 1 : 0);
        if (_authorizePortal) portals[0] = IOptimismPortal(payable(address(optimismPortal2)));

        vm.prank(proxyAdminAddr);
        Proxy(payable(newProxy))
            .upgradeToAndCall(impl, abi.encodeCall(IETHLockbox.initialize, (superchainConfig, portals)));

        lockbox_ = IETHLockbox(payable(newProxy));
    }

    /// @notice Deploys a fresh AnchorStateRegistry proxy pointed at the same implementation as the
    ///         existing `anchorStateRegistry` and initializes it with a dummy anchor root.
    /// @param _ethLockbox The destination lockbox used to resolve the registry's pause state.
    function _deployAnchorStateRegistry(IETHLockbox _ethLockbox) internal returns (IAnchorStateRegistry registry_) {
        address proxyAdminAddr = address(proxyAdmin);

        address impl = EIP1967Helper.getImplementation(address(anchorStateRegistry));

        address newProxy = address(new Proxy(proxyAdminAddr));
        Proposal memory startingAnchorRoot =
            Proposal({ root: Hash.wrap(keccak256("starting-anchor-root")), l2SequenceNumber: 1 });

        // Read before the prank so the external call does not consume it.
        uint256 finalityDelay = anchorStateRegistry.disputeGameFinalityDelaySeconds();

        vm.prank(proxyAdminAddr);
        Proxy(payable(newProxy))
            .upgradeToAndCall(
                impl,
                abi.encodeCall(
                    IAnchorStateRegistry.initialize,
                    (_ethLockbox, disputeGameFactory, startingAnchorRoot, GameTypes.SUPER_PERMISSIONED, finalityDelay)
                )
            );

        registry_ = IAnchorStateRegistry(newProxy);
    }

    /// @notice Tests that `migrateToSharedDisputeGame` reverts if the caller is not the proxy admin
    ///         owner.
    function testFuzz_migrateToSharedDisputeGame_notProxyAdminOwner_reverts(address _caller) external {
        vm.assume(_caller != optimismPortal2.proxyAdminOwner());
        vm.expectRevert(IProxyAdminOwnedBase.ProxyAdminOwnedBase_NotProxyAdminOwner.selector);

        vm.prank(_caller);
        optimismPortal2.migrateToSharedDisputeGame(IETHLockbox(address(1)), IAnchorStateRegistry(address(1)));
    }

    /// @notice Tests that `migrateToSharedDisputeGame` reverts if the new registry is the same as the
    ///         current one.
    /// @param _newLockbox The new ETHLockbox to migrate to.
    function testFuzz_migrateToSharedDisputeGame_usingSameRegistry_reverts(address _newLockbox) external {
        vm.assume(_newLockbox != address(optimismPortal2.ethLockbox()));

        // Use the same registry as the current one.
        IAnchorStateRegistry newAnchorStateRegistry = optimismPortal2.anchorStateRegistry();

        // Trigger the call from the right address.
        address caller = optimismPortal2.proxyAdminOwner();

        // Expect the migration to revert.
        vm.expectRevert(IOptimismPortal.OptimismPortal_MigratingToSameRegistry.selector);
        vm.prank(caller);
        optimismPortal2.migrateToSharedDisputeGame(IETHLockbox(_newLockbox), newAnchorStateRegistry);
    }

    /// @notice Tests that `migrateToSharedDisputeGame` reverts when the new lockbox is the zero
    ///         address.
    function test_migrateToSharedDisputeGame_zeroLockbox_reverts() external {
        address caller = optimismPortal2.proxyAdminOwner();
        IAnchorStateRegistry registry = _deployAnchorStateRegistry(ethLockbox);
        vm.expectRevert(IOptimismPortal.OptimismPortal_ZeroAddress.selector);
        vm.prank(caller);
        optimismPortal2.migrateToSharedDisputeGame(IETHLockbox(address(0)), registry);
    }

    /// @notice Tests that `migrateToSharedDisputeGame` reverts when the new registry is the zero
    ///         address.
    function test_migrateToSharedDisputeGame_zeroRegistry_reverts() external {
        address caller = optimismPortal2.proxyAdminOwner();
        IETHLockbox lockbox = _deployLockbox({ _authorizePortal: true });
        vm.expectRevert(IOptimismPortal.OptimismPortal_ZeroAddress.selector);
        vm.prank(caller);
        optimismPortal2.migrateToSharedDisputeGame(lockbox, IAnchorStateRegistry(address(0)));
    }

    /// @notice Tests that `migrateToSharedDisputeGame` reverts when the new lockbox has not
    ///         authorized this portal.
    function test_migrateToSharedDisputeGame_lockboxNotAuthorizingPortal_reverts() external {
        address caller = optimismPortal2.proxyAdminOwner();
        IETHLockbox lockbox = _deployLockbox({ _authorizePortal: false });
        IAnchorStateRegistry registry = _deployAnchorStateRegistry(lockbox);

        vm.expectRevert(IOptimismPortal.OptimismPortal_LockboxNotAuthorizedForPortal.selector);
        vm.prank(caller);
        optimismPortal2.migrateToSharedDisputeGame(lockbox, registry);
    }

    /// @notice Tests that `migrateToSharedDisputeGame` updates the ETHLockbox and
    ///         AnchorStateRegistry references on the portal when given real, freshly-deployed and
    ///         initialized lockbox + registry proxies (mirroring the OPCM migrator setup).
    function test_migrateToSharedDisputeGame_succeeds() external {
        address oldLockbox = address(optimismPortal2.ethLockbox());
        address oldAnchorStateRegistry = address(optimismPortal2.anchorStateRegistry());

        IETHLockbox newLockbox = _deployLockbox({ _authorizePortal: true });
        IAnchorStateRegistry newAnchorStateRegistry = _deployAnchorStateRegistry(newLockbox);
        assertTrue(
            newLockbox.authorizedPortals(IOptimismPortal(payable(address(optimismPortal2)))),
            "test setup: portal not authorized on new lockbox"
        );

        vm.expectEmit(address(optimismPortal2));
        emit PortalMigrated(oldLockbox, address(newLockbox), oldAnchorStateRegistry, address(newAnchorStateRegistry));

        vm.prank(optimismPortal2.proxyAdminOwner());
        optimismPortal2.migrateToSharedDisputeGame(newLockbox, newAnchorStateRegistry);

        assertEq(address(optimismPortal2.ethLockbox()), address(newLockbox));
        assertEq(address(optimismPortal2.anchorStateRegistry()), address(newAnchorStateRegistry));
        assertEq(address(newAnchorStateRegistry.ethLockbox()), address(newLockbox));
        assertTrue(systemConfig.isFeatureEnabled(Features.INTEROP));

        vm.prank(superchainConfig.guardian());
        superchainConfig.pause(oldLockbox);
        assertFalse(optimismPortal2.paused());
        assertFalse(newAnchorStateRegistry.paused());

        vm.prank(superchainConfig.guardian());
        superchainConfig.pause(address(newLockbox));
        assertTrue(optimismPortal2.paused());
        assertTrue(newAnchorStateRegistry.paused());
    }

    /// @notice Tests that `migrateToSharedDisputeGame` reverts when the system is paused.
    function test_migrateToSharedDisputeGame_paused_reverts() external {
        vm.startPrank(optimismPortal2.guardian());
        systemConfig.superchainConfig().pause(address(0));
        vm.stopPrank();

        address caller = optimismPortal2.proxyAdminOwner();
        vm.expectRevert(IOptimismPortal.OptimismPortal_CallPaused.selector);
        vm.prank(caller);
        optimismPortal2.migrateToSharedDisputeGame(IETHLockbox(address(1)), IAnchorStateRegistry(address(1)));
    }
}

/// @title OptimismPortal2_ProveWithdrawalTransaction_Test
/// @notice Test contract for OptimismPortal2 `proveWithdrawalTransaction` function.
contract OptimismPortal2_ProveWithdrawalTransaction_Test is OptimismPortal2_TestInit {
    /// @notice Enables super root behavior on the portal for testing.
    function _enableSuperRoots() internal {
        // OptimismPortal2 uses stateless GameTypes.isSuperGame() check.
        vm.mockCall(address(game), abi.encodeCall(game.gameType, ()), abi.encode(GameTypes.SUPER_CANNON_KONA));
    }

    /// @notice Tests that `proveWithdrawalTransaction` reverts when paused.
    function test_proveWithdrawalTransaction_paused_reverts() external {
        vm.startPrank(optimismPortal2.guardian());
        systemConfig.superchainConfig().pause(address(0));
        vm.stopPrank();

        vm.expectRevert(IOptimismPortal.OptimismPortal_CallPaused.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` reverts when the target is the portal
    ///         contract.
    function test_proveWithdrawalTransaction_onSelfCall_reverts() external {
        _defaultTx.target = address(optimismPortal2);
        vm.expectRevert(IOptimismPortal.OptimismPortal_BadTarget.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        if (isUsingLockbox()) {
            _defaultTx.target = address(ethLockbox);
            vm.expectRevert(IOptimismPortal.OptimismPortal_BadTarget.selector);
            optimismPortal2.proveWithdrawalTransaction({
                _tx: _defaultTx,
                _disputeGameIndex: _proposedGameIndex,
                _outputRootProof: _outputRootProof,
                _withdrawalProof: _withdrawalProof
            });
        }
    }

    /// @notice Tests that the L1StandardBridge is an unsafe withdrawal target while a hook is set.
    function test_proveWithdrawalTransaction_standardBridgeTargetWithHook_reverts() external {
        forceSetBridgeHook(hook);

        _defaultTx.target = address(l1StandardBridge);
        vm.expectRevert(IOptimismPortal.OptimismPortal_BadTarget.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that a configured hook is an unsafe withdrawal target.
    function test_proveWithdrawalTransaction_bridgeHookTarget_reverts() external {
        forceSetBridgeHook(hook);

        _defaultTx.target = hook;
        vm.expectRevert(IOptimismPortal.OptimismPortal_BadTarget.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that address(0) is not an **unsafe target**, by proving a
    ///         withdrawal that targets it.
    function test_proveWithdrawalTransaction_zeroTargetWithNoHook_succeeds() external {
        skipIfForkTest("Skipping because of the L2ToL1MessagePasser call below");
        assertEq(address(optimismPortal2.bridgeHook()), address(0));

        Types.WithdrawalTransaction memory _tx = Types.WithdrawalTransaction({
            nonce: l2ToL1MessagePasser.messageNonce(),
            sender: alice,
            target: address(0),
            value: 0,
            gasLimit: 100_000,
            data: hex""
        });
        (
            bytes32 stateRoot,
            bytes32 storageRoot,
            bytes32 outputRoot,
            bytes32 withdrawalHash,
            bytes[] memory withdrawalProof
        ) = ffi.getProveWithdrawalTransactionInputs(_tx);
        Types.OutputRootProof memory proof = Types.OutputRootProof({
            version: bytes32(uint256(0)),
            stateRoot: stateRoot,
            messagePasserStorageRoot: storageRoot,
            latestBlockhash: bytes32(uint256(0))
        });
        vm.mockCall(address(game), abi.encodeCall(game.rootClaim, ()), abi.encode(outputRoot));

        optimismPortal2.proveWithdrawalTransaction(_tx, _proposedGameIndex, proof, withdrawalProof);

        (IDisputeGame provenGame,) = optimismPortal2.provenWithdrawals(withdrawalHash, address(this));
        assertEq(address(provenGame), address(game));
    }

    /// @notice Tests that `proveWithdrawalTransaction` reverts when the current timestamp is less
    ///         than or equal to the creation timestamp of the dispute game.
    function testFuzz_proveWithdrawalTransaction_timestampLessThanOrEqualToCreation_reverts(uint64 _timestamp)
        external
    {
        // Set the timestamp to be less than or equal to the creation timestamp of the dispute game.
        _timestamp = uint64(bound(_timestamp, 0, game.createdAt().raw()));
        vm.warp(_timestamp);

        // Should revert.
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidProofTimestamp.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` reverts when the outputRootProof does not
    ///         match the output root.
    function test_proveWithdrawalTransaction_onInvalidOutputRootProof_reverts() external {
        // Modify the version to invalidate the withdrawal proof.
        _outputRootProof.version = bytes32(uint256(1));
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidOutputRootProof.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` reverts when the withdrawal is missing.
    function test_proveWithdrawalTransaction_onInvalidWithdrawalProof_reverts() external {
        // modify the default test values to invalidate the proof.
        _defaultTx.data = hex"abcd";
        vm.expectRevert("MerkleTrie: path remainder must share all nibbles with key");
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` reverts when the withdrawal has already
    ///         been proven, and the new game has the `CHALLENGER_WINS` status.
    function test_proveWithdrawalTransaction_replayProveDifferentGameChallengerWins_reverts() external {
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Create a new dispute game, and mock both games to be CHALLENGER_WINS.
        IDisputeGame game2 =
            _createDisputeGame(optimismPortal2.respectedGameType(), _outputRoot, _proposedBlockNumber + 1);
        _proposedGameIndex = disputeGameFactory.gameCount() - 1;
        vm.mockCall(address(game), abi.encodeCall(game.status, ()), abi.encode(GameStatus.CHALLENGER_WINS));
        vm.mockCall(address(game2), abi.encodeCall(game.status, ()), abi.encode(GameStatus.CHALLENGER_WINS));

        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidDisputeGame.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` reverts if the game was not the respected
    ///         game type when created.
    function test_proveWithdrawalTransaction_wasNotRespectedGameTypeWhenCreated_reverts() external {
        vm.mockCall(address(game), abi.encodeCall(game.wasRespectedGameTypeWhenCreated, ()), abi.encode(false));
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidDisputeGame.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` reverts if the game is a legacy game that
    ///         does not implement `wasRespectedGameTypeWhenCreated`.
    function test_proveWithdrawalTransaction_legacyGame_reverts() external {
        vm.mockCallRevert(address(game), abi.encodeCall(game.wasRespectedGameTypeWhenCreated, ()), "");
        vm.expectRevert(); // nosemgrep: sol-safety-expectrevert-no-args
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` succeeds if the game was created after the
    ///         game retirement timestamp.
    function testFuzz_proveWithdrawalTransaction_createdAfterRetirementTimestamp_succeeds(uint64 _createdAt) external {
        _createdAt = uint64(bound(_createdAt, optimismPortal2.respectedGameTypeUpdatedAt() + 1, type(uint64).max - 1));
        vm.warp(_createdAt + 1);
        vm.mockCall(address(game), abi.encodeCall(game.createdAt, ()), abi.encode(uint64(_createdAt)));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` reverts if the game was created before or
    ///         at the game retirement timestamp.
    function testFuzz_proveWithdrawalTransaction_createdBeforeOrAtRetirementTimestamp_reverts(uint64 _createdAt)
        external
    {
        _createdAt = uint64(bound(_createdAt, 0, optimismPortal2.respectedGameTypeUpdatedAt()));
        vm.mockCall(address(game), abi.encodeCall(game.createdAt, ()), abi.encode(uint64(_createdAt)));
        vm.expectRevert(IOptimismPortal.OptimismPortal_ImproperDisputeGame.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` can be re-executed if the dispute game
    ///         proven against has resolved against the favor of the root claim.
    function test_proveWithdrawalTransaction_replayProveBadProposal_succeeds() external {
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension2(_withdrawalHash, address(this), IDisputeGame(address(game)));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Mock the status of the dispute game we just proved against to be CHALLENGER_WINS.
        vm.mockCall(address(game), abi.encodeCall(game.status, ()), abi.encode(GameStatus.CHALLENGER_WINS));

        // Create a new game to re-prove against
        IDisputeGame newGame = _createDisputeGame(respectedGameType, _outputRoot, _proposedBlockNumber + 1);
        _proposedGameIndex = disputeGameFactory.gameCount() - 1;

        // Warp 1 second into the future so we're not in the same block as the dispute game.
        vm.warp(block.timestamp + 1 seconds);

        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension2(_withdrawalHash, address(this), newGame);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` can be re-executed if the dispute game
    ///         proven against is no longer of the respected game type.
    function test_proveWithdrawalTransaction_replayRespectedGameTypeChanged_succeeds() external {
        // Prove the withdrawal against a game with the current respected game type.
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension2(_withdrawalHash, address(this), IDisputeGame(address(game)));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Create a new game with the current respected type.
        IDisputeGame newGame = _createDisputeGame(respectedGameType, _outputRoot, _proposedBlockNumber + 1);

        // Update the respected game type to 0xbeef.
        vm.prank(optimismPortal2.guardian());
        anchorStateRegistry.setRespectedGameType(GameType.wrap(0xbeef));

        // Create a new game and mock the game type as 0xbeef in the factory.
        vm.mockCall(
            address(disputeGameFactory),
            abi.encodeCall(disputeGameFactory.gameAtIndex, (_proposedGameIndex + 1)),
            abi.encode(GameType.wrap(0xbeef), Timestamp.wrap(uint64(block.timestamp)), IDisputeGame(address(newGame)))
        );

        // Warp 1 second into the future so we're not in the same block as the dispute game.
        vm.warp(block.timestamp + 1 seconds);

        // Re-proving should be successful against the new game.
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension2(_withdrawalHash, address(this), newGame);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex + 1,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` reverts when super roots are active
    ///         and the game's rootClaimByChainId reverts with UnknownChainId.
    function test_proveWithdrawalTransaction_superRootsVersionBadChainId_reverts() external {
        _enableSuperRoots();

        // Mock rootClaimByChainId to revert with UnknownChainId.
        vm.mockCallRevert(
            address(game),
            abi.encodeCall(game.rootClaimByChainId, (systemConfig.l2ChainId())),
            abi.encodePacked(UnknownChainId.selector)
        );

        // Should revert because chainId not found in super root.
        vm.expectRevert(UnknownChainId.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` reverts when super roots are active
    ///         and the output root proof doesn't match the game's rootClaimByChainId.
    function test_proveWithdrawalTransaction_superRootsVersionBadOutputRootProof_reverts() external {
        _enableSuperRoots();

        // Mock rootClaimByChainId to return a different output root (wrong one).
        bytes32 wrongOutputRoot = keccak256(abi.encode(_outputRoot));
        vm.mockCall(
            address(game),
            abi.encodeCall(game.rootClaimByChainId, (systemConfig.l2ChainId())),
            abi.encode(Claim.wrap(wrongOutputRoot))
        );

        // Should revert because the output root proof doesn't match.
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidOutputRootProof.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` succeeds when super roots are active
    ///         and all parameters are valid.
    function test_proveWithdrawalTransaction_superRootsVersion_succeeds() external {
        _enableSuperRoots();

        // Mock rootClaimByChainId to return the correct output root.
        vm.mockCall(
            address(game),
            abi.encodeCall(game.rootClaimByChainId, (systemConfig.l2ChainId())),
            abi.encode(Claim.wrap(_outputRoot))
        );

        // Should succeed.
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` uses rootClaimByChainId for super game types
    ///         via the stateless _isSuperGameType check in OptimismPortal2.
    function test_proveWithdrawalTransaction_superGameType_succeeds() external {
        // Mock the game type to be SUPER_CANNON_KONA.
        vm.mockCall(address(game), abi.encodeCall(game.gameType, ()), abi.encode(GameTypes.SUPER_CANNON_KONA));

        // Mock rootClaimByChainId to return the correct output root.
        vm.mockCall(
            address(game),
            abi.encodeCall(game.rootClaimByChainId, (systemConfig.l2ChainId())),
            abi.encode(Claim.wrap(_outputRoot))
        );

        // Should succeed using rootClaimByChainId and name the game in the event.
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension2(_withdrawalHash, address(this), IDisputeGame(address(game)));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` uses rootClaim for legacy game types.
    function test_proveWithdrawalTransaction_legacyGameType_succeeds() external {
        // Default game type is legacy (PERMISSIONED_CANNON or CANNON). Just prove normally.
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` reverts when a super game type's
    ///         rootClaimByChainId reverts with UnknownChainId.
    function test_proveWithdrawalTransaction_superGameTypeWrongChainId_reverts() external {
        // Mock the game type to be SUPER_CANNON_KONA.
        vm.mockCall(address(game), abi.encodeCall(game.gameType, ()), abi.encode(GameTypes.SUPER_CANNON_KONA));

        // Mock rootClaimByChainId to revert with UnknownChainId.
        vm.mockCallRevert(
            address(game),
            abi.encodeCall(game.rootClaimByChainId, (systemConfig.l2ChainId())),
            abi.encodePacked(UnknownChainId.selector)
        );

        // Should revert because chainId not found in super root.
        vm.expectRevert(UnknownChainId.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` succeeds.
    function test_proveWithdrawalTransaction_validWithdrawalProof_succeeds() external {
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension2(_withdrawalHash, address(this), IDisputeGame(address(game)));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `proveWithdrawalTransaction` reverts when the custom gas token mode
    ///         is enabled and the withdrawal transaction has a value.
    function test_proveWithdrawalTransaction_withValueAndCustomGasToken_reverts() external {
        skipIfSysFeatureDisabled(Features.CUSTOM_GAS_TOKEN);
        // Set the withdrawal transaction value to a non-zero value.
        _defaultTx.value = bound(uint256(1), 1, type(uint256).max);

        // Prove the withdrawal transaction. This should revert.
        vm.expectRevert(IOptimismPortal.OptimismPortal_NotAllowedOnCGTMode.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }
}

/// @title OptimismPortal2_FinalizeWithdrawalTransaction_Test
/// @notice Test contract for OptimismPortal2 `finalizeWithdrawalTransaction` function.
contract OptimismPortal2_FinalizeWithdrawalTransaction_Test is OptimismPortal2_Reentrancy_TestInit {
    using stdStorage for StdStorage;

    event WithdrawalHeld(bytes32 indexed id, bytes32 indexed withdrawalHash);

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts when the target is the portal
    ///         contract or the lockbox.
    function test_finalizeWithdrawalTransaction_badTarget_reverts() external {
        _defaultTx.target = address(optimismPortal2);
        vm.expectRevert(IOptimismPortal.OptimismPortal_BadTarget.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        if (isUsingLockbox()) {
            _defaultTx.target = address(ethLockbox);
            vm.expectRevert(IOptimismPortal.OptimismPortal_BadTarget.selector);
            optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
        }
    }

    /// @notice Tests that the L1StandardBridge is an unsafe withdrawal target while a hook is set.
    function test_finalizeWithdrawalTransaction_standardBridgeTargetWithHook_reverts() external {
        forceSetBridgeHook(hook);

        _defaultTx.target = address(l1StandardBridge);
        vm.expectRevert(IOptimismPortal.OptimismPortal_BadTarget.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that a withdrawal can call the L1StandardBridge while no hook is set, by
    ///         finalizing one that bridges its ETH back to L2.
    function test_finalizeWithdrawalTransaction_standardBridgeTargetWithNoHook_succeeds() external {
        skipIfForkTest("Skipping because of the L2ToL1MessagePasser call below");
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        assertEq(address(optimismPortal2.bridgeHook()), address(0));

        uint256 value = 1 ether;
        vm.deal(address(optimismPortal2), value);
        if (isUsingLockbox()) {
            vm.deal(address(ethLockbox), value);
        }

        Types.WithdrawalTransaction memory _tx = Types.WithdrawalTransaction({
            nonce: l2ToL1MessagePasser.messageNonce(),
            sender: alice,
            target: address(l1StandardBridge),
            value: value,
            gasLimit: 500_000,
            data: abi.encodeCall(IL1StandardBridge.depositETHTo, (alice, 200_000, hex""))
        });
        (
            bytes32 stateRoot,
            bytes32 storageRoot,
            bytes32 outputRoot,
            bytes32 withdrawalHash,
            bytes[] memory withdrawalProof
        ) = ffi.getProveWithdrawalTransactionInputs(_tx);
        Types.OutputRootProof memory proof = Types.OutputRootProof({
            version: bytes32(uint256(0)),
            stateRoot: stateRoot,
            messagePasserStorageRoot: storageRoot,
            latestBlockhash: bytes32(uint256(0))
        });
        vm.mockCall(address(game), abi.encodeCall(game.rootClaim, ()), abi.encode(outputRoot));

        optimismPortal2.proveWithdrawalTransaction(_tx, _proposedGameIndex, proof, withdrawalProof);
        game.resolveClaim(0, 0);
        game.resolve();
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        vm.expectCall(address(l1StandardBridge), value, _tx.data);
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalFinalized(withdrawalHash, true);
        optimismPortal2.finalizeWithdrawalTransaction(_tx);
    }

    /// @notice Tests that a configured hook is an unsafe withdrawal target.
    function test_finalizeWithdrawalTransaction_bridgeHookTarget_reverts() external {
        forceSetBridgeHook(hook);

        _defaultTx.target = hook;
        vm.expectRevert(IOptimismPortal.OptimismPortal_BadTarget.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the target reverts and caller
    ///         is the ESTIMATION_ADDRESS.
    function test_finalizeWithdrawalTransaction_targetFailsAndCallerIsEstimationAddress_reverts() external {
        vm.etch(bob, hex"fe"); // Contract with just the invalid opcode.

        vm.prank(alice);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        optimismPortal2.proveWithdrawalTransaction(_defaultTx, _proposedGameIndex, _outputRootProof, _withdrawalProof);

        // Warp and resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1 seconds);

        vm.startPrank(alice, Constants.ESTIMATION_ADDRESS);
        vm.expectRevert(IOptimismPortal.OptimismPortal_GasEstimation.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` succeeds when _tx.data is empty.
    function test_finalizeWithdrawalTransaction_noTxData_succeeds() external {
        _defaultTx.data = hex"";

        // Get withdrawal proof data we can use for testing.
        (
            bytes32 _stateRoot_noData,
            bytes32 _storageRoot_noData,
            bytes32 _outputRoot_noData,
            bytes32 _withdrawalHash_noData,
            bytes[] memory _withdrawalProof_noData
        ) = ffi.getProveWithdrawalTransactionInputs(_defaultTx);

        // Setup a dummy output root proof for reuse.
        Types.OutputRootProof memory _outputRootProof_noData = Types.OutputRootProof({
            version: bytes32(uint256(0)),
            stateRoot: _stateRoot_noData,
            messagePasserStorageRoot: _storageRoot_noData,
            latestBlockhash: bytes32(uint256(0))
        });

        IFaultDisputeGame game_noData = IFaultDisputeGame(
            payable(address(_createDisputeGame(respectedGameType, _outputRoot_noData, _proposedBlockNumber)))
        );

        uint256 _proposedGameIndex_noData = disputeGameFactory.gameCount() - 1;

        // Warp beyond the chess clocks and finalize the game.
        vm.warp(block.timestamp + game_noData.maxClockDuration().raw() + 1 seconds);

        // Fund the portal so that we can withdraw ETH.
        vm.store(address(optimismPortal2), bytes32(uint256(61)), bytes32(uint256(0xFFFFFFFF)));
        vm.deal(address(optimismPortal2), 0xFFFFFFFF);
        if (isUsingLockbox()) {
            vm.deal(address(ethLockbox), 0xFFFFFFFF);
        }

        uint256 bobBalanceBefore = bob.balance;

        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalProven(_withdrawalHash_noData, alice, bob);
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalProvenExtension1(_withdrawalHash_noData, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex_noData,
            _outputRootProof: _outputRootProof_noData,
            _withdrawalProof: _withdrawalProof_noData
        });

        // Warp and resolve the dispute game.
        game_noData.resolveClaim(0, 0);
        game_noData.resolve();
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1 seconds);

        vm.expectEmit(true, true, false, true);
        emit WithdrawalFinalized(_withdrawalHash_noData, true);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        assert(bob.balance == bobBalanceBefore + _defaultTx.value);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` succeeds.
    function test_finalizeWithdrawalTransaction_provenWithdrawalHashEther_succeeds() external {
        uint256 bobBalanceBefore = address(bob).balance;

        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Warp and resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1 seconds);

        vm.expectEmit(true, true, false, true);
        emit WithdrawalFinalized(_withdrawalHash, true);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        assert(address(bob).balance == bobBalanceBefore + _defaultTx.value);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` succeeds using a different proof than an
    ///         earlier one by another party.
    function test_finalizeWithdrawalTransaction_secondaryProof_succeeds() external {
        uint256 bobBalanceBefore = address(bob).balance;

        // Create a secondary dispute game.
        IDisputeGame secondGame =
            _createDisputeGame(optimismPortal2.respectedGameType(), _outputRoot, _proposedBlockNumber + 1);

        // Warp 1 second into the future so that the proof is submitted after the timestamp of game creation.
        vm.warp(block.timestamp + 1);

        // Prove the withdrawal transaction against the invalid dispute game, as 0xb0b.
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(0xb0b));
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension2(_withdrawalHash, address(0xb0b), secondGame);
        vm.prank(address(0xb0b));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex + 1,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Mock the status of the dispute game 0xb0b proves against to be CHALLENGER_WINS.
        vm.mockCall(address(secondGame), abi.encodeCall(game.status, ()), abi.encode(GameStatus.CHALLENGER_WINS));

        // Prove the withdrawal transaction against the invalid dispute game, as the test contract, against the original
        // game.
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Warp and resolve the original dispute game.
        game.resolveClaim(0, 0);
        game.resolve();
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1 seconds);

        // Ensure both proofs are registered successfully.
        assertEq(optimismPortal2.numProofSubmitters(_withdrawalHash), 2);

        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidRootClaim.selector);
        vm.prank(address(0xb0b));
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        vm.expectEmit(true, true, false, true);
        emit WithdrawalFinalized(_withdrawalHash, true);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        assert(address(bob).balance == bobBalanceBefore + _defaultTx.value);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the contract is paused.
    function test_finalizeWithdrawalTransaction_paused_reverts() external {
        vm.prank(optimismPortal2.guardian());
        superchainConfig.pause(address(0));

        vm.expectRevert(IOptimismPortal.OptimismPortal_CallPaused.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the withdrawal has not been
    ///         proven.
    function test_finalizeWithdrawalTransaction_ifWithdrawalNotProven_reverts() external {
        uint256 bobBalanceBefore = address(bob).balance;

        vm.expectRevert(IOptimismPortal.OptimismPortal_Unproven.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        assert(address(bob).balance == bobBalanceBefore);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the withdrawal has not been
    ///         proven long enough ago.
    function test_finalizeWithdrawalTransaction_ifWithdrawalProofNotOldEnough_reverts() external {
        uint256 bobBalanceBefore = address(bob).balance;

        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        vm.expectRevert(IOptimismPortal.OptimismPortal_ProofNotOldEnough.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        assert(address(bob).balance == bobBalanceBefore);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the provenWithdrawal's
    ///         timestamp is less than the dispute game's creation timestamp.
    function test_finalizeWithdrawalTransaction_timestampLessThanGameCreation_reverts() external {
        uint256 bobBalanceBefore = address(bob).balance;

        // Prove our withdrawal
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Warp to after the finalization period
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        // Mock a createdAt change in the dispute game.
        vm.mockCall(address(game), abi.encodeCall(game.createdAt, ()), abi.encode(block.timestamp + 1));

        // Attempt to finalize the withdrawal
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidProofTimestamp.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        // Ensure that bob's balance has remained the same
        assertEq(bobBalanceBefore, address(bob).balance);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the dispute game has not
    ///         resolved in favor of the root claim.
    function test_finalizeWithdrawalTransaction_ifDisputeGameNotResolved_reverts() external {
        uint256 bobBalanceBefore = address(bob).balance;

        // Prove our withdrawal
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Warp to after the finalization period
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        // Attempt to finalize the withdrawal
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidRootClaim.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        // Ensure that bob's balance has remained the same
        assertEq(bobBalanceBefore, address(bob).balance);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the target reverts.
    function test_finalizeWithdrawalTransaction_targetFails_fails() external {
        if (isSysFeatureEnabled(Features.ETH_LOCKBOX)) {
            vm.deal(address(optimismPortal2), 0); // no balance
        }

        uint256 bobBalanceBefore = address(bob).balance;
        vm.etch(bob, hex"fe"); // Contract with just the invalid opcode.

        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();

        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalFinalized(_withdrawalHash, false);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        // Bob's balance should not have changed.
        assertEq(address(bob).balance, bobBalanceBefore);

        if (isSysFeatureEnabled(Features.ETH_LOCKBOX)) {
            // OptimismPortal2 should not have any stuck ETH.
            assertEq(address(optimismPortal2).balance, 0);
        }
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the target reverts when
    ///         using the ETHLockbox.
    function test_finalizeWithdrawalTransaction_lockboxAndTargetFails_fails() external {
        vm.deal(address(ethLockbox), 0xFFFFFFFF);
        vm.deal(address(optimismPortal2), 0);

        uint256 bobBalanceBefore = address(bob).balance;
        vm.etch(bob, hex"fe"); // Contract with just the invalid opcode.

        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();

        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalFinalized(_withdrawalHash, false);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        // Bob's balance should not have changed.
        assertEq(address(bob).balance, bobBalanceBefore);

        // OptimismPortal2 should not have any stuck ETH.
        assertEq(address(optimismPortal2).balance, 0);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the withdrawal has already
    ///         been finalized.
    function test_finalizeWithdrawalTransaction_onReplay_reverts() external {
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();

        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalFinalized(_withdrawalHash, true);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        vm.expectRevert(IOptimismPortal.OptimismPortal_AlreadyFinalized.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the withdrawal transaction
    ///         does not have enough gas to execute.
    function test_finalizeWithdrawalTransaction_onInsufficientGas_reverts() external {
        // Allow withdrawal validation and ETH unlocking to reach the SafeCall gas check.
        _defaultTx.gasLimit = 400_000;
        _defaultTx.data = hex"";

        // Get updated proof inputs.
        (bytes32 stateRoot, bytes32 storageRoot,,, bytes[] memory withdrawalProof) =
            ffi.getProveWithdrawalTransactionInputs(_defaultTx);
        Types.OutputRootProof memory outputRootProof = Types.OutputRootProof({
            version: bytes32(0),
            stateRoot: stateRoot,
            messagePasserStorageRoot: storageRoot,
            latestBlockhash: bytes32(0)
        });

        // Mock the root claim. Super games use rootClaimByChainId, regular games use rootClaim.
        if (DisputeGames.isSuperGame(game.gameType())) {
            vm.mockCall(
                address(game),
                abi.encodeCall(game.rootClaimByChainId, (systemConfig.l2ChainId())),
                abi.encode(Claim.wrap(Hashing.hashOutputRootProof(outputRootProof)))
            );
        } else {
            vm.mockCall(
                address(game),
                abi.encodeCall(game.rootClaim, ()),
                abi.encode(Hashing.hashOutputRootProof(outputRootProof))
            );
        }

        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: outputRootProof,
            _withdrawalProof: withdrawalProof
        });

        // Resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();

        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);
        vm.expectRevert("SafeCall: Not enough gas");
        optimismPortal2.finalizeWithdrawalTransaction{ gas: _defaultTx.gasLimit }(_defaultTx);
    }

    /// @notice Returns a withdrawal that relays a message from the L2CrossDomainMessenger to `_to`.
    function _messengerWithdrawal(
        address _from,
        address _to
    )
        internal
        view
        returns (Types.WithdrawalTransaction memory tx_)
    {
        tx_ = _defaultTx;
        tx_.sender = Predeploys.L2_CROSS_DOMAIN_MESSENGER;
        tx_.target = address(l1CrossDomainMessenger);
        tx_.gasLimit = l1CrossDomainMessenger.baseGas(hex"", 0);
        tx_.data =
            Encoding.encodeCrossDomainMessageV1(Encoding.encodeVersionedNonce(0, 1), _from, _to, tx_.value, 0, hex"");
    }

    /// @notice Skips fuzz runs where `_addr` is not a plain account: an address with code, a
    ///         precompile or a Forge address.
    function _assumePlainAccount(address _addr) internal view {
        assumeNotForgeAddress(_addr);
        assumeNotPrecompile(_addr);
        // assumeNotPrecompile stops at 0xff, which misses the P256VERIFY precompile (EIP-7951).
        vm.assume(_addr != address(0x100));
        vm.assume(_addr.code.length == 0);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts when the L1CrossDomainMessenger
    ///         fails to relay a withdrawal from the L2CrossDomainMessenger, so the withdrawal is
    ///         not finalized without the messenger recording it as successful or failed.
    function testFuzz_finalizeWithdrawalTransaction_l1CrossDomainMessengerCallFails_reverts(
        address _from,
        address _to
    )
        external
    {
        Types.WithdrawalTransaction memory messengerTx = _messengerWithdrawal(_from, _to);
        bytes32 withdrawalHash = _prepareWithdrawalForFinalization(messengerTx);
        uint256 portalBalanceBefore = address(optimismPortal2).balance;
        uint256 lockboxBalanceBefore = address(ethLockbox).balance;

        // Model the messenger reverting before it records the message, e.g. by running out of gas.
        vm.mockCallRevert(address(l1CrossDomainMessenger), messengerTx.data, hex"");

        vm.expectRevert(IOptimismPortal.OptimismPortal_L1CDMCallFailed.selector);
        optimismPortal2.finalizeWithdrawalTransaction(messengerTx);

        assertFalse(optimismPortal2.finalizedWithdrawals(withdrawalHash));
        assertEq(address(optimismPortal2).balance, portalBalanceBefore);
        assertEq(address(ethLockbox).balance, lockboxBalanceBefore);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts with the gas estimation error
    ///         when the L1CrossDomainMessenger fails to relay a withdrawal from the
    ///         L2CrossDomainMessenger and the caller is the ESTIMATION_ADDRESS.
    function testFuzz_finalizeWithdrawalTransaction_l1CrossDomainMessengerCallFailsAndCallerIsEstimationAddress_reverts(
        address _from,
        address _to
    )
        external
    {
        Types.WithdrawalTransaction memory messengerTx = _messengerWithdrawal(_from, _to);
        bytes32 withdrawalHash = _prepareWithdrawalForFinalization(messengerTx);

        vm.mockCallRevert(address(l1CrossDomainMessenger), messengerTx.data, hex"");

        // Keep this contract, which proved the withdrawal, as the sender.
        vm.prank(address(this), Constants.ESTIMATION_ADDRESS);
        vm.expectRevert(IOptimismPortal.OptimismPortal_GasEstimation.selector);
        optimismPortal2.finalizeWithdrawalTransaction(messengerTx);

        assertFalse(optimismPortal2.finalizedWithdrawals(withdrawalHash));
    }

    /// @notice Tests that a withdrawal from the L2CrossDomainMessenger can be finalized after an
    ///         earlier attempt failed in the L1CrossDomainMessenger.
    function testFuzz_finalizeWithdrawalTransaction_l1CrossDomainMessengerCallFailsThenSucceeds_succeeds(
        address _from,
        address _to
    )
        external
    {
        // The messenger must be able to deliver ETH with empty calldata to the recipient.
        _assumePlainAccount(_to);

        Types.WithdrawalTransaction memory messengerTx = _messengerWithdrawal(_from, _to);
        bytes32 withdrawalHash = _prepareWithdrawalForFinalization(messengerTx);
        uint256 recipientBalanceBefore = _to.balance;

        vm.mockCallRevert(address(l1CrossDomainMessenger), messengerTx.data, hex"");
        (bool success,) =
            address(optimismPortal2).call(abi.encodeCall(optimismPortal2.finalizeWithdrawalTransaction, (messengerTx)));
        assertFalse(success);
        vm.clearMockedCalls();

        optimismPortal2.finalizeWithdrawalTransaction(messengerTx);

        assertTrue(optimismPortal2.finalizedWithdrawals(withdrawalHash));
        assertTrue(l1CrossDomainMessenger.successfulMessages(keccak256(messengerTx.data)));
        assertEq(_to.balance, recipientBalanceBefore + messengerTx.value);
    }

    /// @notice Tests that a failed withdrawal to the L1CrossDomainMessenger from a sender other than
    ///         the L2CrossDomainMessenger is still finalized.
    function testFuzz_finalizeWithdrawalTransaction_otherSenderL1CrossDomainMessengerFails_succeeds(
        address _from,
        address _to
    )
        external
    {
        vm.assume(_from != Predeploys.L2_CROSS_DOMAIN_MESSENGER);

        Types.WithdrawalTransaction memory messengerTx = _messengerWithdrawal(_from, _to);
        messengerTx.sender = _from;
        bytes32 withdrawalHash = _prepareWithdrawalForFinalization(messengerTx);

        // The messenger rejects messages that do not come from the L2CrossDomainMessenger.
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalFinalized(withdrawalHash, false);
        optimismPortal2.finalizeWithdrawalTransaction(messengerTx);

        assertTrue(optimismPortal2.finalizedWithdrawals(withdrawalHash));
        assertFalse(l1CrossDomainMessenger.successfulMessages(keccak256(messengerTx.data)));
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if a sub-call attempts to
    ///         finalize another withdrawal.
    function test_finalizeWithdrawalTransaction_onReentrancy_reverts() external {
        uint256 bobBalanceBefore = address(bob).balance;

        // Copy and modify the default test values to attempt a reentrant call by first calling to
        // this contract's callPortalAndExpectRevert() function above.
        Types.WithdrawalTransaction memory _testTx = _defaultTx;
        _testTx.target = address(this);
        _testTx.data = abi.encodeCall(this.callPortalAndExpectRevert, ());

        // Get modified proof inputs.
        (
            bytes32 stateRoot,
            bytes32 storageRoot,
            bytes32 outputRoot,
            bytes32 withdrawalHash,
            bytes[] memory withdrawalProof
        ) = ffi.getProveWithdrawalTransactionInputs(_testTx);
        Types.OutputRootProof memory outputRootProof = Types.OutputRootProof({
            version: bytes32(0),
            stateRoot: stateRoot,
            messagePasserStorageRoot: storageRoot,
            latestBlockhash: bytes32(0)
        });

        // Return a mock output root from the game. Super games use rootClaimByChainId.
        if (DisputeGames.isSuperGame(game.gameType())) {
            vm.mockCall(
                address(game),
                abi.encodeCall(game.rootClaimByChainId, (systemConfig.l2ChainId())),
                abi.encode(Claim.wrap(outputRoot))
            );
        } else {
            vm.mockCall(address(game), abi.encodeCall(game.rootClaim, ()), abi.encode(outputRoot));
        }

        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(withdrawalHash, alice, address(this));
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction(_testTx, _proposedGameIndex, outputRootProof, withdrawalProof);

        // Resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();

        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);
        vm.expectCall(address(this), _testTx.data);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalFinalized(withdrawalHash, true);
        optimismPortal2.finalizeWithdrawalTransaction(_testTx);

        // Ensure that bob's balance was not changed by the reentrant call.
        assert(address(bob).balance == bobBalanceBefore);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts when the custom gas token mode
    ///         is enabled and the withdrawal transaction has a value.
    function test_finalizeWithdrawalTransaction_withValueAndCustomGasToken_reverts() external {
        skipIfSysFeatureDisabled(Features.CUSTOM_GAS_TOKEN);
        // Set the withdrawal transaction value to a non-zero value.
        _defaultTx.value = bound(uint256(1), 1, type(uint256).max);

        // Finalize the withdrawal transaction. This should revert.
        vm.expectRevert(IOptimismPortal.OptimismPortal_NotAllowedOnCGTMode.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` succeeds.
    function testDiff_finalizeWithdrawalTransaction_succeeds(
        address _sender,
        address _target,
        uint256 _value,
        uint256 _gasLimit,
        bytes memory _data
    )
        external
    {
        skipIfForkTest("Skipping on forked tests because of the L2ToL1MessageParser call below");
        if (isUsingCustomGasToken()) {
            _value = 0;
        }

        vm.assume(
            _sender != Predeploys.L2_CROSS_DOMAIN_MESSENGER // L2CrossDomainMessenger withdrawals revert on failure
                && _target != address(optimismPortal2) // Cannot call the optimism portal or a contract
                && _target.code.length == 0 // No accounts with code
                && _target != CONSOLE // The console has no code but behaves like a contract
                && _target != address(0)
        );
        assumeNotPrecompile(_target);

        // Total ETH supply is currently about 120M ETH.
        uint256 value = bound(_value, 0, 200_000_000 ether);
        vm.deal(address(optimismPortal2), value);
        if (isUsingLockbox()) {
            vm.deal(address(ethLockbox), value);
        }

        uint256 gasLimit = bound(_gasLimit, 0, 50_000_000);
        uint256 nonce = l2ToL1MessagePasser.messageNonce();

        // Get a withdrawal transaction and mock proof from the differential testing script.
        Types.WithdrawalTransaction memory _tx = Types.WithdrawalTransaction({
            nonce: nonce, sender: _sender, target: _target, value: value, gasLimit: gasLimit, data: _data
        });
        (
            bytes32 stateRoot,
            bytes32 storageRoot,
            bytes32 outputRoot,
            bytes32 withdrawalHash,
            bytes[] memory withdrawalProof
        ) = ffi.getProveWithdrawalTransactionInputs(_tx);

        // Create the output root proof
        Types.OutputRootProof memory proof = Types.OutputRootProof({
            version: bytes32(uint256(0)),
            stateRoot: stateRoot,
            messagePasserStorageRoot: storageRoot,
            latestBlockhash: bytes32(uint256(0))
        });

        // Ensure the values returned from ffi are correct
        assertEq(outputRoot, Hashing.hashOutputRootProof(proof));
        assertEq(withdrawalHash, Hashing.hashWithdrawal(_tx));

        // Setup the dispute game to return the output root
        vm.mockCall(address(game), abi.encodeCall(game.rootClaim, ()), abi.encode(outputRoot));

        // Prove the withdrawal transaction
        optimismPortal2.proveWithdrawalTransaction(_tx, _proposedGameIndex, proof, withdrawalProof);
        (IDisputeGame _game,) = optimismPortal2.provenWithdrawals(withdrawalHash, address(this));
        assertTrue(_game.rootClaim().raw() != bytes32(0));

        // Resolve the dispute game
        game.resolveClaim(0, 0);
        game.resolve();

        // Warp past the finalization period
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        // Finalize the withdrawal transaction
        vm.expectCallMinGas(_tx.target, _tx.value, uint64(_tx.gasLimit), _tx.data);
        optimismPortal2.finalizeWithdrawalTransaction(_tx);
        assertTrue(optimismPortal2.finalizedWithdrawals(withdrawalHash));
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` succeeds even if the respected game type
    ///         is changed.
    function test_finalizeWithdrawalTransaction_wasRespectedGameType_succeeds(
        address _sender,
        address _target,
        uint256 _value,
        uint256 _gasLimit,
        bytes memory _data,
        GameType _newGameType
    )
        external
    {
        skipIfForkTest("Skipping on forked tests because of the L2ToL1MessageParser call below");
        if (isUsingCustomGasToken()) {
            _value = 0;
        }

        vm.assume(
            _sender != Predeploys.L2_CROSS_DOMAIN_MESSENGER // L2CrossDomainMessenger withdrawals revert on failure
                && _target != address(optimismPortal2) // Cannot call the optimism portal or a contract
                && _target.code.length == 0 // No accounts with code
                && _target != CONSOLE // The console has no code but behaves like a contract
                && _target != address(0)
        );
        assumeNotPrecompile(_target);

        // Bound to prevent changes in retirementTimestamp
        _newGameType = GameType.wrap(uint32(bound(_newGameType.raw(), 0, type(uint32).max - 1)));

        // Total ETH supply is currently about 120M ETH.
        uint256 value = bound(_value, 0, 200_000_000 ether);
        vm.deal(address(optimismPortal2), value);
        if (isUsingLockbox()) {
            vm.deal(address(ethLockbox), value);
        }

        uint256 gasLimit = bound(_gasLimit, 0, 50_000_000);
        uint256 nonce = l2ToL1MessagePasser.messageNonce();

        // Get a withdrawal transaction and mock proof from the differential testing script.
        Types.WithdrawalTransaction memory _tx = Types.WithdrawalTransaction({
            nonce: nonce, sender: _sender, target: _target, value: value, gasLimit: gasLimit, data: _data
        });
        (
            bytes32 stateRoot,
            bytes32 storageRoot,
            bytes32 outputRoot,
            bytes32 withdrawalHash,
            bytes[] memory withdrawalProof
        ) = ffi.getProveWithdrawalTransactionInputs(_tx);

        // Create the output root proof
        Types.OutputRootProof memory proof = Types.OutputRootProof({
            version: bytes32(uint256(0)),
            stateRoot: stateRoot,
            messagePasserStorageRoot: storageRoot,
            latestBlockhash: bytes32(uint256(0))
        });

        // Ensure the values returned from ffi are correct
        assertEq(outputRoot, Hashing.hashOutputRootProof(proof));
        assertEq(withdrawalHash, Hashing.hashWithdrawal(_tx));

        // Setup the dispute game to return the output root
        vm.mockCall(address(game), abi.encodeCall(game.rootClaim, ()), abi.encode(outputRoot));

        // Prove the withdrawal transaction
        optimismPortal2.proveWithdrawalTransaction(_tx, _proposedGameIndex, proof, withdrawalProof);
        (IDisputeGame _game,) = optimismPortal2.provenWithdrawals(withdrawalHash, address(this));
        assertTrue(_game.rootClaim().raw() != bytes32(0));

        // Resolve the dispute game
        game.resolveClaim(0, 0);
        game.resolve();

        // Warp past the finalization period
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        // Change the respectedGameType
        vm.prank(optimismPortal2.guardian());
        anchorStateRegistry.setRespectedGameType(_newGameType);

        // Withdrawal transaction still finalizable
        vm.expectCallMinGas(_tx.target, _tx.value, uint64(_tx.gasLimit), _tx.data);
        optimismPortal2.finalizeWithdrawalTransaction(_tx);
        assertTrue(optimismPortal2.finalizedWithdrawals(withdrawalHash));
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the withdrawal's dispute game
    ///         has been blacklisted.
    function test_finalizeWithdrawalTransaction_blacklisted_reverts() external {
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();

        vm.prank(optimismPortal2.guardian());
        anchorStateRegistry.blacklistDisputeGame(IDisputeGame(address(game)));

        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidRootClaim.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the withdrawal's dispute game
    ///         is still in the air gap.
    function test_finalizeWithdrawalTransaction_gameInAirGap_reverts() external {
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Warp past the finalization period.
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        // Resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();

        // Attempt to finalize the withdrawal directly after the game resolves. This should fail.
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidRootClaim.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        // Finalize the withdrawal transaction. This should succeed.
        vm.warp(block.timestamp + optimismPortal2.disputeGameFinalityDelaySeconds() + 1);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
        assertTrue(optimismPortal2.finalizedWithdrawals(_withdrawalHash));
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the AnchorStateRegistry's
    ///         finality delay is zero, as it is when its proxy is upgraded without calling
    ///         `initialize`.
    function test_finalizeWithdrawalTransaction_zeroFinalityDelay_reverts() external {
        uint256 delay = anchorStateRegistry.disputeGameFinalityDelaySeconds();

        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();

        // Warp past both the proof maturity delay and the finality delay.
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + delay + 1);

        // Clear the AnchorStateRegistry's finality delay.
        StorageSlot memory slot = ForgeArtifacts.getSlot("AnchorStateRegistry", "disputeGameFinalityDelaySeconds");
        vm.store(address(anchorStateRegistry), bytes32(slot.slot), bytes32(0));

        // Attempt to finalize the withdrawal. This should fail.
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidRootClaim.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        // Set the delay again and finalize the withdrawal. This should succeed.
        vm.prank(anchorStateRegistry.proxyAdminOwner());
        anchorStateRegistry.setDisputeGameFinalityDelaySeconds(delay);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
        assertTrue(optimismPortal2.finalizedWithdrawals(_withdrawalHash));
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the proof maturity delay is
    ///         zero, as it is when the portal proxy is upgraded without calling `initialize`.
    function test_finalizeWithdrawalTransaction_zeroProofMaturityDelay_reverts() external {
        uint256 delay = optimismPortal2.proofMaturityDelaySeconds();

        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();

        // Warp past both the proof maturity delay and the finality delay.
        vm.warp(block.timestamp + delay + optimismPortal2.disputeGameFinalityDelaySeconds() + 1);

        // Clear the proof maturity delay.
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "proofMaturityDelaySeconds");
        vm.store(address(optimismPortal2), bytes32(slot.slot), bytes32(0));
        assertEq(optimismPortal2.proofMaturityDelaySeconds(), 0);

        // Attempt to finalize the withdrawal. This should fail.
        vm.expectRevert(IOptimismPortal.OptimismPortal_ProofNotOldEnough.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        // Set the delay again and finalize the withdrawal. This should succeed.
        vm.prank(optimismPortal2.proxyAdminOwner());
        optimismPortal2.setProofMaturityDelaySeconds(delay);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
        assertTrue(optimismPortal2.finalizedWithdrawals(_withdrawalHash));
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the respected game type was
    ///         updated after the dispute game was created.
    function test_finalizeWithdrawalTransaction_gameOlderThanRespectedGameTypeUpdate_reverts() external {
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Warp past the finalization period.
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        // Resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();

        // Warp past the dispute game finality delay.
        vm.warp(block.timestamp + optimismPortal2.disputeGameFinalityDelaySeconds() + 1);

        // Set retirement timestamp.
        vm.prank(optimismPortal2.guardian());
        anchorStateRegistry.updateRetirementTimestamp();

        // Should revert.
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidRootClaim.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the game was not the
    ///         respected game type when it was created. `proveWithdrawalTransaction` should
    ///         already prevent this, but we remove that assumption here.
    function test_finalizeWithdrawalTransaction_gameWasNotRespectedGameType_reverts() external {
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Warp past the finalization period.
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        // Resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();

        // Warp past the dispute game finality delay.
        vm.warp(block.timestamp + optimismPortal2.disputeGameFinalityDelaySeconds() + 1);

        vm.mockCall(address(game), abi.encodeCall(game.wasRespectedGameTypeWhenCreated, ()), abi.encode(false));

        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidRootClaim.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that `finalizeWithdrawalTransaction` reverts if the game is a legacy game
    ///         that does not implement `wasRespectedGameTypeWhenCreated`.
    ///         `proveWithdrawalTransaction` should already prevent this, but we remove that
    ///         assumption here.
    function test_finalizeWithdrawalTransaction_legacyGame_reverts() external {
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Warp past the finalization period.
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        // Resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();

        // Warp past the dispute game finality delay.
        vm.warp(block.timestamp + optimismPortal2.disputeGameFinalityDelaySeconds() + 1);

        // Mock the wasRespectedGameTypeWhenCreated call to revert.
        vm.mockCallRevert(address(game), abi.encodeCall(game.wasRespectedGameTypeWhenCreated, ()), "");

        // Should revert.
        vm.expectRevert(); // nosemgrep: sol-safety-expectrevert-no-args
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests an e2e prove -> finalize path, checking the edges of each delay for
    ///         correctness.
    function test_finalizeWithdrawalTransaction_delayEdges_succeeds() external {
        // Prove the withdrawal transaction.
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Attempt to finalize the withdrawal transaction 1 second before the proof has matured.
        // This should fail.
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds());
        vm.expectRevert(IOptimismPortal.OptimismPortal_ProofNotOldEnough.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        // Warp 1 second in the future, past the proof maturity delay, and attempt to finalize the
        // withdrawal. This should also fail, since the dispute game has not resolved yet.
        vm.warp(block.timestamp + 1 seconds);
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidRootClaim.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        // Finalize the dispute game and attempt to finalize the withdrawal again. This should
        // also fail, since the air gap dispute game delay has not elapsed.
        game.resolveClaim(0, 0);
        game.resolve();
        vm.warp(block.timestamp + optimismPortal2.disputeGameFinalityDelaySeconds());
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidRootClaim.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        // Warp 1 second in the future, past the air gap dispute game delay, and attempt to
        // finalize the withdrawal. This should succeed.
        vm.warp(block.timestamp + 1 seconds);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
        assertTrue(optimismPortal2.finalizedWithdrawals(_withdrawalHash));
    }

    /// @notice Tests that the hook screens the withdrawal on its terms and a pass runs its call.
    function test_finalizeWithdrawalTransaction_hookPasses_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        _defaultTx.nonce = Encoding.encodeVersionedNonce(1, 1);
        // _prepareWithdrawalForFinalization proves and resolves the game at this time.
        uint256 finalizableAt = block.timestamp
            + Math.max(optimismPortal2.proofMaturityDelaySeconds(), optimismPortal2.disputeGameFinalityDelaySeconds())
            + 1;
        bytes32 withdrawalHash = _prepareWithdrawalForFinalization(_defaultTx);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 100,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: Encoding.encodeVersionedNonce(1, 1)
        });
        bytes memory screenCall = abi.encodeCall(IBridgeHook.screenWithdrawal, (item, finalizableAt));
        vm.mockCall(hook, screenCall, abi.encode(true));
        vm.expectCall(hook, screenCall, 1);
        vm.expectCall(bob, 100, hex"aa");

        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalFinalized(withdrawalHash, true);

        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that each submitter's proof finalizes at its own finalizable time and not before.
    function test_finalizeWithdrawalTransaction_finalizableAtFromChosenProof_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        game.resolveClaim(0, 0);
        game.resolve();
        // The game delay ends first, so each proof's time sets the finalizable time.
        vm.warp(block.timestamp + optimismPortal2.disputeGameFinalityDelaySeconds());
        uint256 provenAt = block.timestamp;
        optimismPortal2.proveWithdrawalTransaction(_defaultTx, _proposedGameIndex, _outputRootProof, _withdrawalProof);
        // Prove again one second later, so the two proofs mature at different times.
        vm.warp(block.timestamp + 1);
        vm.prank(depositor);
        optimismPortal2.proveWithdrawalTransaction(_defaultTx, _proposedGameIndex, _outputRootProof, _withdrawalProof);
        uint256 maturity = optimismPortal2.proofMaturityDelaySeconds();
        vm.warp(provenAt + maturity + 1);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 100,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        vm.mockCall(hook, abi.encodePacked(IBridgeHook.screenWithdrawal.selector), abi.encode(true));
        uint256 snapshot = vm.snapshotState();

        vm.expectCall(hook, abi.encodeCall(IBridgeHook.screenWithdrawal, (item, provenAt + maturity + 1)));
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        vm.revertToState(snapshot);
        // The second proof is one second before its finalizable time.
        vm.expectRevert(IOptimismPortal.OptimismPortal_ProofNotOldEnough.selector);
        optimismPortal2.finalizeWithdrawalTransactionExternalProof(_defaultTx, depositor);

        vm.warp(provenAt + maturity + 2);
        vm.expectCall(hook, abi.encodeCall(IBridgeHook.screenWithdrawal, (item, provenAt + maturity + 2)));
        optimismPortal2.finalizeWithdrawalTransactionExternalProof(_defaultTx, depositor);
    }

    /// @notice Tests that the game's delay sets the finalizable time when it ends last, and not before.
    function test_finalizeWithdrawalTransaction_finalizableAtFromGameFinality_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        optimismPortal2.proveWithdrawalTransaction(_defaultTx, _proposedGameIndex, _outputRootProof, _withdrawalProof);
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);
        game.resolveClaim(0, 0);
        game.resolve();
        uint256 finalizableAt = block.timestamp + optimismPortal2.disputeGameFinalityDelaySeconds() + 1;
        vm.warp(finalizableAt - 1);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 100,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        vm.mockCall(hook, abi.encodePacked(IBridgeHook.screenWithdrawal.selector), abi.encode(true));
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidRootClaim.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        vm.warp(finalizableAt);
        vm.expectCall(hook, abi.encodeCall(IBridgeHook.screenWithdrawal, (item, finalizableAt)));
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that the hook's revert data reaches the caller and nothing is finalized.
    function testFuzz_finalizeWithdrawalTransaction_hookReverts_reverts(bytes memory _revertData) external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceEnableLockbox(address(ethLockbox));
        forceSetBridgeHook(hook);
        bytes32 withdrawalHash = _prepareWithdrawalForFinalization(_defaultTx);
        vm.mockCallRevert(hook, abi.encodePacked(IBridgeHook.screenWithdrawal.selector), _revertData);
        uint256 lockboxBalanceBefore = address(ethLockbox).balance;

        vm.expectRevert(_revertData);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        assertFalse(optimismPortal2.finalizedWithdrawals(withdrawalHash), "finalized");
        assertEq(address(ethLockbox).balance, lockboxBalanceBefore, "lockbox balance");
    }

    /// @notice Tests that a hold commits the withdrawal and pays the hook without running its call.
    function test_finalizeWithdrawalTransaction_hookHolds_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceEnableLockbox(address(ethLockbox));
        forceSetBridgeHook(hook);
        bytes32 withdrawalHash = _prepareWithdrawalForFinalization(_defaultTx);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 100,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        vm.mockCall(hook, abi.encodePacked(IBridgeHook.screenWithdrawal.selector), abi.encode(false));
        vm.expectCall(hook, 100, abi.encodeCall(IBridgeHook.holdWithdrawal, (item)));
        vm.expectCall(bob, hex"aa", 0);
        uint256 portalBalanceBefore = address(optimismPortal2).balance;
        uint256 lockboxBalanceBefore = address(ethLockbox).balance;

        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalHeld(BridgeHookHashing.hashItem(item), withdrawalHash);

        // On Amsterdam, each ETH transfer also emits a log (EIP-7708). Count only the Portal's logs.
        vm.recordLogs();
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        VmSafe.Log[] memory logs = vm.getRecordedLogs();
        uint256 portalLogs;
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].emitter == address(optimismPortal2)) portalLogs++;
        }
        assertEq(portalLogs, 1, "portal logs");
        assertTrue(optimismPortal2.heldWithdrawals(BridgeHookHashing.hashItem(item)), "held");
        assertTrue(optimismPortal2.finalizedWithdrawals(withdrawalHash), "finalized");
        assertEq(optimismPortal2.l2Sender(), Constants.DEFAULT_L2_SENDER, "l2Sender");
        assertEq(hook.balance, 100, "hook balance");
        assertEq(address(ethLockbox).balance, lockboxBalanceBefore - 100, "lockbox balance");
        assertEq(address(optimismPortal2).balance, portalBalanceBefore, "portal balance");
    }

    /// @notice Tests that a held token withdrawal calls holdERC20 before holdWithdrawal.
    function test_finalizeWithdrawalTransaction_tokenTransferHolds_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        bytes memory message = abi.encodeCall(
            IStandardBridge.finalizeBridgeERC20, (address(L1Token), address(L2Token), alice, bob, 100, hex"")
        );
        stdstore.target(address(l1StandardBridge))
            .sig(l1StandardBridge.deposits.selector)
            .with_key(address(L1Token))
            .with_key(address(L2Token))
            .checked_write(100);
        deal(address(L1Token), address(l1StandardBridge), 100);
        _defaultTx.sender = Predeploys.L2_CROSS_DOMAIN_MESSENGER;
        _defaultTx.target = address(l1CrossDomainMessenger);
        _defaultTx.value = 0;
        _defaultTx.gasLimit = 500_000;
        _defaultTx.data = abi.encodeCall(
            ICrossDomainMessenger.relayMessage,
            (
                Encoding.encodeVersionedNonce(0, 1),
                Predeploys.L2_STANDARD_BRIDGE,
                address(l1StandardBridge),
                0,
                200_000,
                message
            )
        );
        _prepareWithdrawalForFinalization(_defaultTx);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ERC20,
            from: Predeploys.L2_CROSS_DOMAIN_MESSENGER,
            aliased: false,
            to: address(l1CrossDomainMessenger),
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 500_000,
            isCreation: false,
            data: _defaultTx.data,
            nonce: 0
        });
        vm.mockCall(hook, abi.encodePacked(IBridgeHook.screenWithdrawal.selector), abi.encode(false));
        bytes memory holdERC20Call = abi.encodeCall(
            IL1StandardBridge.holdERC20,
            (BridgeHookHashing.hashItem(item), BridgeHookTypes.Direction.Withdrawal, message)
        );
        bytes memory holdWithdrawalCall = abi.encodeCall(IBridgeHook.holdWithdrawal, (item));
        vm.expectCall(address(l1StandardBridge), holdERC20Call);
        vm.expectCall(hook, holdWithdrawalCall);

        vm.startStateDiffRecording();
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
        VmSafe.AccountAccess[] memory accesses = vm.stopAndReturnStateDiff();

        bool tokensHeld;
        bool holdCalled;
        for (uint256 i; i < accesses.length; i++) {
            if (
                accesses[i].account == address(l1StandardBridge)
                    && keccak256(accesses[i].data) == keccak256(holdERC20Call)
            ) {
                tokensHeld = true;
            }
            if (accesses[i].account == hook && keccak256(accesses[i].data) == keccak256(holdWithdrawalCall)) {
                assertTrue(tokensHeld, "holdWithdrawal before holdERC20");
                holdCalled = true;
            }
        }
        assertTrue(holdCalled, "holdWithdrawal not called");
    }

    /// @notice Tests that a held withdrawal cannot be finalized again.
    function test_finalizeWithdrawalTransaction_replayAfterHold_reverts() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        _prepareWithdrawalForFinalization(_defaultTx);
        vm.mockCall(hook, abi.encodePacked(IBridgeHook.screenWithdrawal.selector), abi.encode(false));
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        vm.expectRevert(IOptimismPortal.OptimismPortal_AlreadyFinalized.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that the hook is not asked about a withdrawal whose proof is not old enough.
    function test_finalizeWithdrawalTransaction_hookProofNotOldEnough_reverts() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        optimismPortal2.proveWithdrawalTransaction(_defaultTx, _proposedGameIndex, _outputRootProof, _withdrawalProof);
        vm.expectCall(hook, abi.encodePacked(IBridgeHook.screenWithdrawal.selector), 0);

        vm.expectRevert(IOptimismPortal.OptimismPortal_ProofNotOldEnough.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that a withdrawal cannot finalize once its target becomes the hook.
    function test_finalizeWithdrawalTransaction_targetBecameHook_reverts() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        _prepareWithdrawalForFinalization(_defaultTx);
        forceSetBridgeHook(bob);

        vm.expectRevert(IOptimismPortal.OptimismPortal_BadTarget.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that a removed hook is an ordinary withdrawal target.
    function test_finalizeWithdrawalTransaction_formerHookTarget_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        bytes32 withdrawalHash = _prepareWithdrawalForFinalization(_defaultTx);
        forceSetBridgeHook(bob);
        vm.prank(proxyAdminOwner);
        optimismPortal2.removeHook();
        vm.expectCall(bob, 100, hex"aa");

        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalFinalized(withdrawalHash, true);

        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that the hook cannot complete a withdrawal while it screens it.
    function test_finalizeWithdrawalTransaction_hookCompletesWhileScreening_reverts() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(address(this));
        _prepareWithdrawalForFinalization(_defaultTx);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 100,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        reenterFrom = IBridgeHook.screenWithdrawal.selector;
        reentry = abi.encodeCall(IOptimismPortal.completeWithdrawalTransaction, (item));

        vm.expectRevert(IOptimismPortal.OptimismPortal_NotHeld.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that the hook cannot finalize a withdrawal again while it screens it.
    function test_finalizeWithdrawalTransaction_hookFinalizesWhileScreening_reverts() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(address(this));
        _prepareWithdrawalForFinalization(_defaultTx);
        reenterFrom = IBridgeHook.screenWithdrawal.selector;
        reentry = abi.encodeCall(IOptimismPortal.finalizeWithdrawalTransaction, (_defaultTx));

        vm.expectRevert(IOptimismPortal.OptimismPortal_AlreadyFinalized.selector);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);
    }

    /// @notice Tests that a withdrawal the hook completes while holding it runs its call once.
    function test_finalizeWithdrawalTransaction_hookCompletesWhileHolding_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(address(this));
        // The re-entry sends no ETH, so the withdrawal must have no ETH.
        _defaultTx.value = 0;
        bytes32 withdrawalHash = _prepareWithdrawalForFinalization(_defaultTx);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        reenterFrom = IBridgeHook.holdWithdrawal.selector;
        reentry = abi.encodeCall(IOptimismPortal.completeWithdrawalTransaction, (item));
        vm.expectCall(bob, 0, hex"aa", 1);

        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalHeld(BridgeHookHashing.hashItem(item), withdrawalHash);
        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalFinalized(withdrawalHash, true);

        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        assertFalse(optimismPortal2.heldWithdrawals(BridgeHookHashing.hashItem(item)));
    }

    /// @notice Tests that a hook running out of gas reverts the whole finalization.
    function test_finalizeWithdrawalTransaction_hookOutOfGas_reverts() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(address(this));
        pass = true;
        // Screening runs out of gas, but holding stays cheap.
        screenOutOfGas = true;
        bytes32 withdrawalHash = _prepareWithdrawalForFinalization(_defaultTx);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 100,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });

        // Send enough gas that the 1/64 the Portal keeps can pay for a hold or a payout after the hook
        // runs out of gas. The test then fails if the Portal holds or pays after the hook fails. The
        // Portal passes on the hook's failure, which has no revert data.
        vm.expectRevert(bytes(""));
        optimismPortal2.finalizeWithdrawalTransaction{ gas: 20_000_000 }(_defaultTx);

        assertFalse(optimismPortal2.finalizedWithdrawals(withdrawalHash), "finalized");
        assertFalse(optimismPortal2.heldWithdrawals(BridgeHookHashing.hashItem(item)), "held");
    }
}

/// @title OptimismPortal2_FinalizeWithdrawalTransactionExternalProof_Test
/// @notice Test contract for OptimismPortal2 `finalizeWithdrawalTransactionExternalProof` function.
contract OptimismPortal2_FinalizeWithdrawalTransactionExternalProof_Test is OptimismPortal2_TestInit {
    /// @notice Tests that `finalizeWithdrawalTransaction` reverts when attempting to replay using
    ///         a secondary proof submitter.
    function test_finalizeWithdrawalTransaction_secondProofReplay_reverts() external {
        uint256 bobBalanceBefore = address(bob).balance;

        // Submit the first proof for the withdrawal hash.
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Submit a second proof for the same withdrawal hash.
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(0xb0b));
        vm.prank(address(0xb0b));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Warp and resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1 seconds);

        vm.expectEmit(true, true, false, true);
        emit WithdrawalFinalized(_withdrawalHash, true);
        optimismPortal2.finalizeWithdrawalTransactionExternalProof(_defaultTx, address(0xb0b));

        vm.expectRevert(IOptimismPortal.OptimismPortal_AlreadyFinalized.selector);
        optimismPortal2.finalizeWithdrawalTransactionExternalProof(_defaultTx, address(this));

        assert(address(bob).balance == bobBalanceBefore + _defaultTx.value);
    }
}

/// @title OptimismPortal2_CheckWithdrawal_Test
/// @notice Test contract for OptimismPortal2 `checkWithdrawal` function.
contract OptimismPortal2_CheckWithdrawal_Test is OptimismPortal2_TestInit {
    /// @notice Tests that checkWithdrawal succeeds if the withdrawal has been proven, the dispute
    ///         game has been finalized, and the root claim is valid.
    function test_checkWithdrawal_succeeds() external {
        // Prove the withdrawal transaction.
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Warp past the finalization period.
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        // Mark the dispute game as CHALLENGER_WINS.
        vm.mockCall(address(game), abi.encodeCall(game.status, ()), abi.encode(GameStatus.CHALLENGER_WINS));

        // Mock isGameClaimValid to return true.
        vm.mockCall(
            address(anchorStateRegistry), abi.encodeCall(anchorStateRegistry.isGameClaimValid, (game)), abi.encode(true)
        );

        // Should succeed.
        optimismPortal2.checkWithdrawal(_withdrawalHash, address(this));
    }

    /// @notice Tests that checkWithdrawal reverts if the withdrawal has already been finalized.
    function test_checkWithdrawal_ifAlreadyFinalized_reverts() external {
        // Prove the withdrawal transaction.
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProven(_withdrawalHash, alice, bob);
        vm.expectEmit(true, true, true, true);
        emit WithdrawalProvenExtension1(_withdrawalHash, address(this));
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Warp and resolve the dispute game.
        game.resolveClaim(0, 0);
        game.resolve();
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        // Finalize the withdrawal.
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        // Should revert.
        vm.expectRevert(IOptimismPortal.OptimismPortal_AlreadyFinalized.selector);
        optimismPortal2.checkWithdrawal(_withdrawalHash, address(this));
    }

    /// @notice Tests that checkWithdrawal reverts if the withdrawal has not been proven.
    function test_checkWithdrawal_ifUnproven_reverts() external {
        // Don't prove the withdrawal transaction.
        // Should revert.
        vm.expectRevert(IOptimismPortal.OptimismPortal_Unproven.selector);
        optimismPortal2.checkWithdrawal(_withdrawalHash, address(this));
    }

    /// @notice Tests that checkWithdrawal reverts if the proof timestamp is greater than the game
    ///         creation timestamp.
    function testFuzz_checkWithdrawal_ifInvalidProofTimestamp_reverts(uint64 _createdAt) external {
        // Prove the withdrawal transaction.
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Mock the game creation timestamp to be greater than the proof timestamp.
        _createdAt = uint64(bound(_createdAt, block.timestamp, type(uint64).max));
        vm.mockCall(address(game), abi.encodeCall(game.createdAt, ()), abi.encode(_createdAt));

        // Warp beyond the proof maturity delay.
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        // Mark the dispute game as CHALLENGER_WINS.
        vm.mockCall(address(game), abi.encodeCall(game.status, ()), abi.encode(GameStatus.CHALLENGER_WINS));

        // Mock isGameClaimValid to return true.
        vm.mockCall(
            address(anchorStateRegistry), abi.encodeCall(anchorStateRegistry.isGameClaimValid, (game)), abi.encode(true)
        );

        // Should revert.
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidProofTimestamp.selector);
        optimismPortal2.checkWithdrawal(_withdrawalHash, address(this));
    }

    /// @notice Tests that checkWithdrawal reverts if the proof timestamp is less than the proof
    ///         maturity delay.
    function test_checkWithdrawal_ifProofNotOldEnough_reverts() external {
        // Prove but don't warp ahead past the proof maturity delay.
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Should revert.
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() - 1);
        vm.expectRevert(IOptimismPortal.OptimismPortal_ProofNotOldEnough.selector);
        optimismPortal2.checkWithdrawal(_withdrawalHash, address(this));
    }

    /// @notice Tests that checkWithdrawal reverts if the root claim is invalid.
    function test_checkWithdrawal_ifInvalidRootClaim_reverts() external {
        // Prove the withdrawal.
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        // Warp past the proof maturity delay.
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        // Mock the game to have CHALLENGER_WINS status
        vm.mockCall(address(game), abi.encodeCall(game.status, ()), abi.encode(GameStatus.CHALLENGER_WINS));

        // Should revert.
        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidRootClaim.selector);
        optimismPortal2.checkWithdrawal(_withdrawalHash, address(this));
    }
}

/// @title OptimismPortal2_DeleteProvenWithdrawal_Test
/// @notice Test contract for OptimismPortal2 `deleteProvenWithdrawal` function.
contract OptimismPortal2_DeleteProvenWithdrawal_Test is OptimismPortal2_TestInit {
    function setUp() public virtual override {
        super.setUp();
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });
    }

    /// @notice Tests that `deleteProvenWithdrawal` succeeds when the dispute game resolved in
    ///         favor of the challenger.
    function test_deleteProvenWithdrawal_challengerWins_succeeds() external {
        vm.mockCall(address(game), abi.encodeCall(game.status, ()), abi.encode(GameStatus.CHALLENGER_WINS));

        vm.expectEmit(true, true, true, true);
        emit WithdrawalProofDeleted(_withdrawalHash, address(this));
        optimismPortal2.deleteProvenWithdrawal(_withdrawalHash, address(this));

        (IDisputeGame disputeGameProxy, uint64 timestamp) =
            optimismPortal2.provenWithdrawals(_withdrawalHash, address(this));
        assertEq(address(disputeGameProxy), address(0));
        assertEq(timestamp, 0);
    }

    /// @notice Tests that `deleteProvenWithdrawal` succeeds when the dispute game is blacklisted.
    function test_deleteProvenWithdrawal_blacklistedGame_succeeds() external {
        vm.prank(optimismPortal2.guardian());
        anchorStateRegistry.blacklistDisputeGame(IDisputeGame(address(game)));

        vm.expectEmit(true, true, true, true);
        emit WithdrawalProofDeleted(_withdrawalHash, address(this));
        optimismPortal2.deleteProvenWithdrawal(_withdrawalHash, address(this));

        (, uint64 timestamp) = optimismPortal2.provenWithdrawals(_withdrawalHash, address(this));
        assertEq(timestamp, 0);
    }

    /// @notice Tests that `deleteProvenWithdrawal` can be called by any address.
    function testFuzz_deleteProvenWithdrawal_anyCaller_succeeds(address _caller) external {
        assumeNotForgeAddress(_caller);
        vm.assume(_caller != EIP1967Helper.getAdmin(address(optimismPortal2)));
        vm.mockCall(address(game), abi.encodeCall(game.status, ()), abi.encode(GameStatus.CHALLENGER_WINS));

        vm.prank(_caller);
        optimismPortal2.deleteProvenWithdrawal(_withdrawalHash, address(this));

        (, uint64 timestamp) = optimismPortal2.provenWithdrawals(_withdrawalHash, address(this));
        assertEq(timestamp, 0);
    }

    /// @notice Tests that `deleteProvenWithdrawal` reverts if the withdrawal has not been proven
    ///         by the given proof submitter.
    function test_deleteProvenWithdrawal_ifUnproven_reverts() external {
        vm.expectRevert(IOptimismPortal.OptimismPortal_Unproven.selector);
        optimismPortal2.deleteProvenWithdrawal(_withdrawalHash, address(0xb0b));
    }

    /// @notice Tests that `deleteProvenWithdrawal` reverts if the dispute game is still in
    ///         progress.
    function test_deleteProvenWithdrawal_ifGameInProgress_reverts() external {
        vm.expectRevert(IOptimismPortal.OptimismPortal_DisputeGameNotInvalidated.selector);
        optimismPortal2.deleteProvenWithdrawal(_withdrawalHash, address(this));
    }

    /// @notice Tests that `deleteProvenWithdrawal` reverts if the dispute game resolved in favor
    ///         of the defender.
    function test_deleteProvenWithdrawal_ifDefenderWins_reverts() external {
        game.resolveClaim(0, 0);
        game.resolve();
        assertEq(uint256(game.status()), uint256(GameStatus.DEFENDER_WINS));

        vm.expectRevert(IOptimismPortal.OptimismPortal_DisputeGameNotInvalidated.selector);
        optimismPortal2.deleteProvenWithdrawal(_withdrawalHash, address(this));
    }

    /// @notice Tests that a deleted withdrawal proof can no longer be used to finalize.
    function test_deleteProvenWithdrawal_thenFinalize_reverts() external {
        vm.mockCall(address(game), abi.encodeCall(game.status, ()), abi.encode(GameStatus.CHALLENGER_WINS));
        optimismPortal2.deleteProvenWithdrawal(_withdrawalHash, address(this));

        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);

        vm.expectRevert(IOptimismPortal.OptimismPortal_Unproven.selector);
        optimismPortal2.checkWithdrawal(_withdrawalHash, address(this));

        vm.expectRevert(IOptimismPortal.OptimismPortal_Unproven.selector);
        optimismPortal2.finalizeWithdrawalTransactionExternalProof(_defaultTx, address(this));
    }

    /// @notice Tests that a withdrawal cannot be re-proven against the same game after the proof
    ///         was deleted because the game resolved in favor of the challenger. Deletion is only
    ///         safe to make permissionless because `proveWithdrawalTransaction` rejects that game.
    function test_deleteProvenWithdrawal_thenReproveChallengerWinsGame_reverts() external {
        _resolveGameAgainstDefender();
        optimismPortal2.deleteProvenWithdrawal(_withdrawalHash, address(this));

        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidDisputeGame.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        (, uint64 timestamp) = optimismPortal2.provenWithdrawals(_withdrawalHash, address(this));
        assertEq(timestamp, 0);
    }

    /// @notice Tests that a withdrawal cannot be re-proven against the same game after the proof
    ///         was deleted because the game was blacklisted. Deletion is only safe to make
    ///         permissionless because `proveWithdrawalTransaction` rejects that game.
    function test_deleteProvenWithdrawal_thenReproveBlacklistedGame_reverts() external {
        vm.prank(optimismPortal2.guardian());
        anchorStateRegistry.blacklistDisputeGame(IDisputeGame(address(game)));
        optimismPortal2.deleteProvenWithdrawal(_withdrawalHash, address(this));

        vm.expectRevert(IOptimismPortal.OptimismPortal_ImproperDisputeGame.selector);
        optimismPortal2.proveWithdrawalTransaction({
            _tx: _defaultTx,
            _disputeGameIndex: _proposedGameIndex,
            _outputRootProof: _outputRootProof,
            _withdrawalProof: _withdrawalProof
        });

        (, uint64 timestamp) = optimismPortal2.provenWithdrawals(_withdrawalHash, address(this));
        assertEq(timestamp, 0);
    }

    /// @notice Stores a CHALLENGER_WINS status in the dispute game. The status lives in slot 0 at
    ///         offset 16. A real stored status is used instead of `vm.mockCall` so that a revert
    ///         on re-prove cannot be an artefact of the mock.
    function _resolveGameAgainstDefender() internal {
        uint256 offset = 16 << 3;
        uint256 slot = uint256(vm.load(address(game), bytes32(0)));
        slot = (slot & ~(0xFF << offset)) | (uint256(GameStatus.CHALLENGER_WINS) << offset);
        vm.store(address(game), bytes32(0), bytes32(slot));

        assertEq(uint256(game.status()), uint256(GameStatus.CHALLENGER_WINS));
    }

    /// @notice Tests that `deleteProvenWithdrawal` does not clear the replay protection applied to
    ///         a finalized withdrawal.
    function test_deleteProvenWithdrawal_finalizedWithdrawal_succeeds() external {
        game.resolveClaim(0, 0);
        game.resolve();
        vm.warp(block.timestamp + optimismPortal2.proofMaturityDelaySeconds() + 1);
        optimismPortal2.finalizeWithdrawalTransaction(_defaultTx);

        vm.prank(optimismPortal2.guardian());
        anchorStateRegistry.blacklistDisputeGame(IDisputeGame(address(game)));
        optimismPortal2.deleteProvenWithdrawal(_withdrawalHash, address(this));

        assertTrue(optimismPortal2.finalizedWithdrawals(_withdrawalHash));
    }
}

/// @title OptimismPortal2_DepositTransaction_Test
/// @notice Test contract for OptimismPortal2 `depositTransaction` function.
contract OptimismPortal2_DepositTransaction_Test is OptimismPortal2_Reentrancy_TestInit {
    using stdStorage for StdStorage;

    event DepositHeld(bytes32 indexed id);

    function setUp() public override {
        super.setUp();
        // In a fork test, the fork block's deposits already count toward its maxResourceLimit.
        vm.roll(block.number + 1);
    }

    /// @notice Tests that setUp leaves the block the Portal last metered, so no gas is bought yet.
    function test_setUp_startsInUnmeteredBlock_succeeds() external view {
        (,, uint64 prevBlockNum) = optimismPortal2.params();
        assertLt(prevBlockNum, block.number);
    }

    /// @notice Tests that `depositTransaction` reverts when the destination address is non-zero
    ///         for a contract creation deposit.
    function test_depositTransaction_contractCreation_reverts() external {
        // contract creation must have a target of address(0)
        vm.expectRevert(IOptimismPortal.OptimismPortal_BadTarget.selector);
        optimismPortal2.depositTransaction(address(1), 1, 0, true, hex"");
    }

    /// @notice Tests that `depositTransaction` reverts when the data is too large.
    ///         This places an upper bound on unsafe blocks sent over p2p.
    function test_depositTransaction_largeData_reverts() external {
        uint256 size = 120_001;
        uint64 gasLimit = optimismPortal2.minimumGasLimit(uint64(size));
        vm.expectRevert(IOptimismPortal.OptimismPortal_CalldataTooLarge.selector);
        optimismPortal2.depositTransaction({
            _to: address(0), _value: 0, _gasLimit: gasLimit, _isCreation: false, _data: new bytes(size)
        });
    }

    /// @notice Tests that `depositTransaction` reverts when the gas limit is too small.
    function test_depositTransaction_smallGasLimit_reverts() external {
        vm.expectRevert(IOptimismPortal.OptimismPortal_GasLimitTooLow.selector);
        optimismPortal2.depositTransaction({
            _to: address(1), _value: 0, _gasLimit: 0, _isCreation: false, _data: hex""
        });
    }

    /// @notice Tests that `depositTransaction` reverts when the value is greater than 0 and the
    ///         custom gas token is active.
    function test_depositTransaction_withCustomGasTokenAndValue_reverts(bytes memory _data, uint256 _value) external {
        skipIfSysFeatureDisabled(Features.CUSTOM_GAS_TOKEN);

        // Prevent overflow on an upgrade context
        _value = bound(_value, 1, type(uint256).max - address(optimismPortal2).balance);
        uint64 gasLimit = optimismPortal2.minimumGasLimit(uint64(_data.length));

        vm.deal(alice, _value);
        vm.prank(alice);
        vm.expectRevert(IOptimismPortal.OptimismPortal_NotAllowedOnCGTMode.selector);
        optimismPortal2.depositTransaction{ value: _value }({
            _to: address(0x40), _value: _value, _gasLimit: gasLimit, _isCreation: false, _data: _data
        });
    }

    /// @notice Tests that `depositTransaction` succeeds for small, but sufficient, gas limits.
    function testFuzz_depositTransaction_smallGasLimit_succeeds(bytes memory _data, bool _shouldFail) external {
        uint64 gasLimit = optimismPortal2.minimumGasLimit(uint64(_data.length));
        if (_shouldFail) {
            gasLimit = uint64(bound(gasLimit, 0, gasLimit - 1));
            vm.expectRevert(IOptimismPortal.OptimismPortal_GasLimitTooLow.selector);
        }

        optimismPortal2.depositTransaction({
            _to: address(0x40), _value: 0, _gasLimit: gasLimit, _isCreation: false, _data: _data
        });
    }

    /// @notice Tests that `depositTransaction` succeeds for an EOA.
    function testFuzz_depositTransaction_eoa_succeeds(
        address _to,
        uint64 _gasLimit,
        uint256 _value,
        uint256 _mint,
        bool _isCreation,
        bytes memory _data
    )
        external
    {
        // Prevent overflow on an upgrade context
        // Since the value always goes through the portal
        _mint = bound(_mint, 0, type(uint256).max - address(optimismPortal2).balance);

        if (isUsingLockbox() && address(optimismPortal2).balance > address(ethLockbox).balance) {
            _mint = bound(_mint, 0, type(uint256).max - address(ethLockbox).balance);
        }

        if (isUsingCustomGasToken()) {
            _mint = 0;
        }

        _gasLimit = uint64(
            bound(
                _gasLimit,
                optimismPortal2.minimumGasLimit(uint64(_data.length)),
                systemConfig.resourceConfig().maxResourceLimit
            )
        );
        if (_isCreation) _to = address(0);

        uint256 balanceBefore = address(optimismPortal2).balance;
        uint256 lockboxBalanceBefore = address(ethLockbox).balance;

        // EOA emulation
        vm.expectEmit(address(optimismPortal2));
        emitTransactionDeposited({
            _from: depositor,
            _to: _to,
            _value: _value,
            _mint: _mint,
            _gasLimit: _gasLimit,
            _isCreation: _isCreation,
            _data: _data
        });

        if (isSysFeatureEnabled(Features.ETH_LOCKBOX)) {
            // Expect call to the ETHLockbox to lock the funds only if the value is greater than 0.
            vm.expectCall(address(ethLockbox), _mint, abi.encodeCall(ethLockbox.lockETH, ()), _mint > 0 ? 1 : 0);
        }

        vm.deal(depositor, _mint);
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction{ value: _mint }({
            _to: _to, _value: _value, _gasLimit: _gasLimit, _isCreation: _isCreation, _data: _data
        });

        if (isSysFeatureEnabled(Features.ETH_LOCKBOX)) {
            assertEq(address(optimismPortal2).balance, balanceBefore);
            assertEq(address(ethLockbox).balance, lockboxBalanceBefore + _mint);
        } else {
            assertEq(address(optimismPortal2).balance, balanceBefore + _mint);
        }
    }

    /// @notice Tests that the hook screens a deposit from an EOA with 7702 delegation, sent through a
    ///         relayer, as unaliased from the EOA itself.
    function test_depositTransaction_hookEoa7702ViaRelayer_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        vm.etch(depositor, abi.encodePacked(hex"EF0100", address(0xbeef)));
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: depositor,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"",
            nonce: 0
        });
        vm.mockCall(hook, abi.encodeCall(IBridgeHook.screenDeposit, (item)), abi.encode(true));
        vm.expectCall(hook, abi.encodeCall(IBridgeHook.screenDeposit, (item)), 1);

        vm.expectEmit(address(optimismPortal2));
        emitTransactionDeposited(depositor, bob, 0, 0, 100_000, false, hex"");

        vm.prank(depositor, address(0x0420));
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"");
    }

    /// @notice Tests that a deposit without ETH does not call the ETHLockbox.
    function test_depositTransaction_zeroValueWithLockbox_succeeds() external {
        address dummyLockbox = address(0xdeadbeef);
        forceEnableLockbox(dummyLockbox);
        vm.expectCall(address(dummyLockbox), abi.encodeCall(ethLockbox.lockETH, ()), 0);

        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"");
    }

    /// @notice Tests that `depositTransaction` succeeds for an EOA using 7702 delegation.
    function testFuzz_depositTransaction_eoa7702_succeeds(
        address _to,
        uint64 _gasLimit,
        uint256 _value,
        uint256 _mint,
        bool _isCreation,
        bytes memory _data,
        address _7702Target
    )
        external
    {
        assumeNotForgeAddress(_7702Target);

        // Prevent overflow on an upgrade context
        _mint = bound(_mint, 0, type(uint256).max - address(ethLockbox).balance);

        if (isUsingCustomGasToken()) {
            _mint = 0;
        }

        _gasLimit = uint64(
            bound(
                _gasLimit,
                optimismPortal2.minimumGasLimit(uint64(_data.length)),
                systemConfig.resourceConfig().maxResourceLimit
            )
        );
        if (_isCreation) _to = address(0);

        uint256 portalBalanceBefore = address(optimismPortal2).balance;
        uint256 lockboxBalanceBefore = address(ethLockbox).balance;
        _mint = bound(_mint, 0, type(uint256).max - portalBalanceBefore);

        // EOA emulation
        vm.expectEmit(address(optimismPortal2));
        emitTransactionDeposited({
            _from: depositor,
            _to: _to,
            _value: _value,
            _mint: _mint,
            _gasLimit: _gasLimit,
            _isCreation: _isCreation,
            _data: _data
        });

        // 7702 delegation using the 7702 prefix
        vm.etch(depositor, abi.encodePacked(hex"EF0100", _7702Target));

        vm.deal(depositor, _mint);
        vm.prank(depositor, address(0x0420));
        optimismPortal2.depositTransaction{ value: _mint }({
            _to: _to, _value: _value, _gasLimit: _gasLimit, _isCreation: _isCreation, _data: _data
        });

        if (isSysFeatureEnabled(Features.ETH_LOCKBOX)) {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore);
            assertEq(address(ethLockbox).balance, lockboxBalanceBefore + _mint);
        } else {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore + _mint);
        }
    }

    /// @notice Tests that `depositTransaction` succeeds for a contract.
    function testFuzz_depositTransaction_contract_succeeds(
        address _to,
        uint64 _gasLimit,
        uint256 _value,
        uint256 _mint,
        bool _isCreation,
        bytes memory _data
    )
        external
    {
        // Prevent overflow on an upgrade context
        _mint = bound(_mint, 0, type(uint256).max - address(ethLockbox).balance);
        if (isUsingCustomGasToken()) {
            _mint = 0;
        }
        _gasLimit = uint64(
            bound(
                _gasLimit,
                optimismPortal2.minimumGasLimit(uint64(_data.length)),
                systemConfig.resourceConfig().maxResourceLimit
            )
        );
        if (_isCreation) _to = address(0);

        uint256 balanceBefore = address(optimismPortal2).balance;
        uint256 lockboxBalanceBefore = address(ethLockbox).balance;
        _mint = bound(_mint, 0, type(uint256).max - balanceBefore);

        vm.expectEmit(address(optimismPortal2));
        emitTransactionDeposited({
            _from: AddressAliasHelper.applyL1ToL2Alias(address(this)),
            _to: _to,
            _value: _value,
            _mint: _mint,
            _gasLimit: _gasLimit,
            _isCreation: _isCreation,
            _data: _data
        });

        if (isSysFeatureEnabled(Features.ETH_LOCKBOX)) {
            // Expect call to the ETHLockbox to lock the funds only if the value is greater than 0.
            vm.expectCall(address(ethLockbox), _mint, abi.encodeCall(ethLockbox.lockETH, ()), _mint > 0 ? 1 : 0);
        }

        vm.deal(address(this), _mint);
        vm.prank(address(this));
        optimismPortal2.depositTransaction{ value: _mint }({
            _to: _to, _value: _value, _gasLimit: _gasLimit, _isCreation: _isCreation, _data: _data
        });

        if (isSysFeatureEnabled(Features.ETH_LOCKBOX)) {
            assertEq(address(optimismPortal2).balance, balanceBefore);
            assertEq(address(ethLockbox).balance, lockboxBalanceBefore + _mint);
        } else {
            assertEq(address(optimismPortal2).balance, balanceBefore + _mint);
        }
    }

    /// @notice Tests that the hook screens a deposit on its terms and a passed deposit reaches L2.
    function testFuzz_depositTransaction_hookPasses_succeeds(
        address _to,
        uint256 _value,
        uint64 _gasLimit,
        uint256 _mint,
        bool _isCreation,
        bytes memory _data,
        bool _isContract
    )
        external
    {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        _gasLimit = uint64(
            bound(
                _gasLimit,
                optimismPortal2.minimumGasLimit(uint64(_data.length)),
                systemConfig.resourceConfig().maxResourceLimit
            )
        );
        _mint = bound(_mint, 0, type(uint256).max - address(ethLockbox).balance);
        if (_isCreation) _to = address(0);
        address from = _isContract ? AddressAliasHelper.applyL1ToL2Alias(depositor) : depositor;
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: from,
            aliased: _isContract,
            to: _to,
            ethAmount: _mint,
            l2Value: _value,
            gasLimit: _gasLimit,
            isCreation: _isCreation,
            data: _data,
            nonce: 0
        });
        vm.mockCall(hook, abi.encodeCall(IBridgeHook.screenDeposit, (item)), abi.encode(true));
        uint256 lockboxBalanceBefore = address(ethLockbox).balance;

        vm.expectEmit(address(optimismPortal2));
        emitTransactionDeposited(from, _to, _mint, _value, _gasLimit, _isCreation, _data);

        vm.deal(depositor, _mint);
        vm.prank(depositor, _isContract ? address(this) : depositor);
        optimismPortal2.depositTransaction{ value: _mint }(_to, _value, _gasLimit, _isCreation, _data);

        IResourceMetering.PublishedParams memory published = optimismPortal2.publishedParams();
        assertEq(published.prevPublishedGas, _gasLimit, "published gas");
        assertEq(published.prevBlockNum, block.number, "published block");
        if (isUsingLockbox()) {
            assertEq(address(ethLockbox).balance, lockboxBalanceBefore + _mint, "lockbox balance");
        }
    }

    /// @notice Tests that a held deposit is committed, its ETH goes to the hook and only DepositHeld is
    ///         emitted.
    function testFuzz_depositTransaction_hookHolds_succeeds(
        address _to,
        uint256 _value,
        uint64 _gasLimit,
        uint256 _mint,
        bool _isCreation,
        bytes memory _data
    )
        external
    {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        _gasLimit = uint64(
            bound(
                _gasLimit,
                optimismPortal2.minimumGasLimit(uint64(_data.length)),
                systemConfig.resourceConfig().maxResourceLimit
            )
        );
        _mint = bound(_mint, 0, type(uint256).max - address(ethLockbox).balance);
        if (_isCreation) _to = address(0);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: depositor,
            aliased: false,
            to: _to,
            ethAmount: _mint,
            l2Value: _value,
            gasLimit: _gasLimit,
            isCreation: _isCreation,
            data: _data,
            nonce: 0
        });
        vm.mockCall(hook, abi.encodeCall(IBridgeHook.screenDeposit, (item)), abi.encode(false));
        vm.expectCall(hook, _mint, abi.encodeCall(IBridgeHook.holdDeposit, (item)));

        vm.expectEmit(address(optimismPortal2));
        emit DepositHeld(BridgeHookHashing.hashItem(item));

        vm.deal(depositor, _mint);
        // On Amsterdam, each ETH transfer also emits a log (EIP-7708). Count only the Portal's logs.
        vm.recordLogs();
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction{ value: _mint }(_to, _value, _gasLimit, _isCreation, _data);

        VmSafe.Log[] memory logs = vm.getRecordedLogs();
        uint256 portalLogs;
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].emitter == address(optimismPortal2)) portalLogs++;
        }
        assertEq(portalLogs, 1, "portal logs");
        assertTrue(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)), "held");
        assertEq(hook.balance, _mint, "hook balance");
        (, uint64 prevBoughtGas, uint64 prevBlockNum) = optimismPortal2.params();
        assertEq(prevBoughtGas, _gasLimit, "bought gas");
        assertEq(prevBlockNum, block.number, "bought block");
        IResourceMetering.PublishedParams memory published = optimismPortal2.publishedParams();
        assertEq(published.prevPublishedGas, 0, "published gas");
        assertEq(published.prevBlockNum, 0, "published block");
    }

    /// @notice Tests that the hook's revert data reaches the caller unchanged.
    function testFuzz_depositTransaction_hookReverts_reverts(bytes memory _revertData) external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        vm.mockCallRevert(hook, abi.encodePacked(IBridgeHook.screenDeposit.selector), _revertData);

        vm.expectRevert(_revertData);
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"");
    }

    /// @notice Tests that a held deposit without ETH still calls holdDeposit.
    function test_depositTransaction_hookHoldsZeroValue_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: depositor,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        vm.mockCall(hook, abi.encodeCall(IBridgeHook.screenDeposit, (item)), abi.encode(false));
        vm.expectCall(hook, 0, abi.encodeCall(IBridgeHook.holdDeposit, (item)));

        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");
    }

    /// @notice Tests that two identical held deposits get different nonces and IDs.
    function test_depositTransaction_identicalDeposits_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        vm.mockCall(hook, abi.encodePacked(IBridgeHook.screenDeposit.selector), abi.encode(false));

        vm.startPrank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");
        vm.stopPrank();

        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: depositor,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        assertTrue(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)), "nonce 0");
        item.nonce = 1;
        assertTrue(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)), "nonce 1");
    }

    /// @notice Tests that the L1PAO's deposit skips the hook and the nonce and reaches L2.
    function test_depositTransaction_l1paoBypassesHook_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        vm.expectCall(hook, abi.encodePacked(IBridgeHook.screenDeposit.selector), 0);

        vm.expectEmit(address(optimismPortal2));
        emitTransactionDeposited(proxyAdminOwner, bob, 0, 0, 100_000, false, hex"aa");

        vm.prank(proxyAdminOwner, proxyAdminOwner);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");

        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "depositNonce");
        assertEq(vm.load(address(optimismPortal2), bytes32(slot.slot)), bytes32(0));
        assertEq(optimismPortal2.publishedParams().prevPublishedGas, 100_000);
    }

    /// @notice Tests that the L1PAO's message through the messenger is screened.
    function test_depositTransaction_l1paoThroughMessenger_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        vm.mockCall(hook, abi.encodePacked(IBridgeHook.screenDeposit.selector), abi.encode(true));
        vm.expectCall(hook, abi.encodePacked(IBridgeHook.screenDeposit.selector), 1);

        vm.prank(proxyAdminOwner, proxyAdminOwner);
        l1CrossDomainMessenger.sendMessage(bob, hex"aa", 100_000);
    }

    /// @notice Tests that the published gas count restarts in each block.
    function test_depositTransaction_countResetsPerBlock_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        vm.mockCall(hook, abi.encodePacked(IBridgeHook.screenDeposit.selector), abi.encode(true));

        vm.startPrank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"");
        vm.roll(block.number + 1);
        optimismPortal2.depositTransaction(bob, 0, 200_000, false, hex"");
        vm.stopPrank();

        IResourceMetering.PublishedParams memory published = optimismPortal2.publishedParams();
        assertEq(published.prevPublishedGas, 200_000);
        assertEq(published.prevBlockNum, block.number);
    }

    /// @notice Tests that a deposit past the block's published gas limit reverts.
    function testFuzz_depositTransaction_overPublishedLimit_reverts(uint64 _published) external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        vm.mockCall(hook, abi.encodePacked(IBridgeHook.screenDeposit.selector), abi.encode(true));
        uint64 max = systemConfig.resourceConfig().maxResourceLimit;
        _published = uint64(bound(_published, max - 100_000 + 1, max));
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "_publishedParams");
        vm.store(address(optimismPortal2), bytes32(slot.slot), bytes32(block.number << 64 | _published));

        vm.expectRevert(IOptimismPortal.OutOfGas.selector);
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"");
    }

    /// @notice Tests that a deposit filling the block's published gas exactly to the limit succeeds.
    function test_depositTransaction_atPublishedLimit_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        vm.mockCall(hook, abi.encodePacked(IBridgeHook.screenDeposit.selector), abi.encode(true));
        uint64 max = systemConfig.resourceConfig().maxResourceLimit;
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "_publishedParams");
        vm.store(address(optimismPortal2), bytes32(slot.slot), bytes32(block.number << 64 | (max - 100_000)));

        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"");

        assertEq(optimismPortal2.publishedParams().prevPublishedGas, max);
    }

    /// @notice Tests that after the hook is removed, deposits are counted only until the block ends.
    function test_depositTransaction_countAfterRemoval_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        vm.mockCall(hook, abi.encodePacked(IBridgeHook.screenDeposit.selector), abi.encode(true));
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"");
        vm.prank(proxyAdminOwner);
        optimismPortal2.removeHook();

        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"");
        assertEq(optimismPortal2.publishedParams().prevPublishedGas, 200_000, "same block");

        vm.roll(block.number + 1);
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"");
        IResourceMetering.PublishedParams memory published = optimismPortal2.publishedParams();
        assertEq(published.prevPublishedGas, 200_000, "next block");
        assertEq(published.prevBlockNum, block.number - 1, "next block");
    }

    /// @notice Tests that without a hook a deposit never reads the L1PAO and writes only the meter.
    function test_depositTransaction_noHook_succeeds() external {
        vm.expectCall(address(proxyAdmin), abi.encodeCall(proxyAdmin.owner, ()), 0);

        vm.startStateDiffRecording();
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");
        VmSafe.AccountAccess[] memory accesses = vm.stopAndReturnStateDiff();

        StorageSlot memory params = ForgeArtifacts.getSlot("OptimismPortal2", "params");
        for (uint256 i; i < accesses.length; i++) {
            for (uint256 j; j < accesses[i].storageAccesses.length; j++) {
                VmSafe.StorageAccess memory access = accesses[i].storageAccesses[j];
                if (access.account != address(optimismPortal2) || !access.isWrite) continue;
                assertEq(access.slot, bytes32(params.slot), "write outside the meter");
            }
        }
    }

    /// @notice Tests that a held token transfer is screened as ERC20, then committed before the
    ///         bridge moves its tokens to the hook.
    function test_depositTransaction_tokenTransferHolds_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        bytes memory message = abi.encodeCall(
            IStandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, 100, hex"")
        );
        stdstore.target(address(l1StandardBridge))
            .sig(l1StandardBridge.deposits.selector)
            .with_key(address(L1Token))
            .with_key(address(L2Token))
            .checked_write(100);
        deal(address(L1Token), address(l1StandardBridge), 100);
        bytes memory data = abi.encodeCall(
            ICrossDomainMessenger.relayMessage,
            (0, address(l1StandardBridge), Predeploys.L2_STANDARD_BRIDGE, 0, 200_000, message)
        );
        address from = AddressAliasHelper.applyL1ToL2Alias(address(l1CrossDomainMessenger));
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ERC20,
            from: from,
            aliased: true,
            to: Predeploys.L2_CROSS_DOMAIN_MESSENGER,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 500_000,
            isCreation: false,
            data: data,
            nonce: 0
        });
        vm.mockCall(hook, abi.encodeCall(IBridgeHook.screenDeposit, (item)), abi.encode(false));
        bytes memory holdCall = abi.encodeCall(
            IL1StandardBridge.holdERC20, (BridgeHookHashing.hashItem(item), BridgeHookTypes.Direction.Deposit, message)
        );
        vm.expectCall(address(l1StandardBridge), holdCall);

        vm.startStateDiffRecording();
        vm.prank(address(l1CrossDomainMessenger));
        optimismPortal2.depositTransaction(Predeploys.L2_CROSS_DOMAIN_MESSENGER, 0, 500_000, false, data);
        VmSafe.AccountAccess[] memory accesses = vm.stopAndReturnStateDiff();

        StorageSlot memory held = ForgeArtifacts.getSlot("OptimismPortal2", "heldDeposits");
        bytes32 heldSlot = keccak256(abi.encode(BridgeHookHashing.hashItem(item), held.slot));
        bool committed;
        bool holdCalled;
        for (uint256 i; i < accesses.length; i++) {
            for (uint256 j; j < accesses[i].storageAccesses.length; j++) {
                VmSafe.StorageAccess memory access = accesses[i].storageAccesses[j];
                if (access.isWrite && access.slot == heldSlot) committed = true;
            }
            if (accesses[i].account == address(l1StandardBridge) && keccak256(accesses[i].data) == keccak256(holdCall))
            {
                assertTrue(committed, "holdERC20 before commit");
                holdCalled = true;
            }
        }
        assertTrue(holdCalled, "holdERC20 not called");
        (, uint64 prevBoughtGas, uint64 prevBlockNum) = optimismPortal2.params();
        assertEq(prevBoughtGas, 500_000, "bought gas");
        assertEq(prevBlockNum, block.number, "bought block");
        IResourceMetering.PublishedParams memory published = optimismPortal2.publishedParams();
        assertEq(published.prevPublishedGas, 0, "published gas");
        assertEq(published.prevBlockNum, 0, "published block");
    }

    /// @notice Tests that a deposit the hook makes while screening gets its own nonce.
    function test_depositTransaction_hookDepositsWhileScreening_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(address(this));
        reenterFrom = IBridgeHook.screenDeposit.selector;
        reentry = abi.encodeCall(IOptimismPortal.depositTransaction, (bob, 0, 100_000, false, hex"aa"));

        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");

        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: AddressAliasHelper.applyL1ToL2Alias(address(this)),
            aliased: true,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        assertTrue(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)), "nonce 0");
        item.nonce = 1;
        assertTrue(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)), "nonce 1");
    }

    /// @notice Tests that the hook can complete a held deposit while it screens another.
    function test_depositTransaction_hookCompletesWhileScreening_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(address(this));
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: depositor,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        reenterFrom = IBridgeHook.screenDeposit.selector;
        reentry = abi.encodeCall(IOptimismPortal.completeDepositTransaction, (item));

        vm.expectEmit(address(optimismPortal2));
        emitTransactionDeposited(depositor, bob, 0, 0, 100_000, false, hex"aa");

        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");

        assertFalse(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)), "completed");
        item.nonce = 1;
        assertTrue(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)), "screened");
    }

    /// @notice Tests that a deposit made while the bridge escrows held tokens gets its own nonce.
    function test_depositTransaction_depositWhileHoldingTokens_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(address(this));
        vm.mockCall(address(systemConfig), abi.encodeCall(systemConfig.l1StandardBridge, ()), abi.encode(address(this)));
        bytes memory message = abi.encodeCall(
            IStandardBridge.finalizeBridgeERC20, (address(0x1001), address(0x1002), alice, bob, 100, hex"")
        );
        bytes memory data = abi.encodeCall(
            ICrossDomainMessenger.relayMessage, (0, address(this), Predeploys.L2_STANDARD_BRIDGE, 0, 200_000, message)
        );
        reenterFrom = IL1StandardBridge.holdERC20.selector;
        reentry = abi.encodeCall(IOptimismPortal.depositTransaction, (bob, 0, 100_000, false, hex"aa"));

        vm.prank(address(l1CrossDomainMessenger));
        optimismPortal2.depositTransaction(Predeploys.L2_CROSS_DOMAIN_MESSENGER, 0, 500_000, false, data);

        BridgeHookTypes.Item memory tokenItem = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ERC20,
            from: AddressAliasHelper.applyL1ToL2Alias(address(l1CrossDomainMessenger)),
            aliased: true,
            to: Predeploys.L2_CROSS_DOMAIN_MESSENGER,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 500_000,
            isCreation: false,
            data: data,
            nonce: 0
        });
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: AddressAliasHelper.applyL1ToL2Alias(address(this)),
            aliased: true,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 1
        });
        assertTrue(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(tokenItem)), "token");
        assertTrue(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)), "re-entered");
    }

    /// @notice Tests that the hook can complete a deposit while it holds it, after DepositHeld.
    function test_depositTransaction_hookCompletesWhileHolding_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(address(this));
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: depositor,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        reenterFrom = IBridgeHook.holdDeposit.selector;
        reentry = abi.encodeCall(IOptimismPortal.completeDepositTransaction, (item));

        vm.expectEmit(address(optimismPortal2));
        emit DepositHeld(BridgeHookHashing.hashItem(item));
        vm.expectEmit(address(optimismPortal2));
        emitTransactionDeposited(depositor, bob, 0, 0, 100_000, false, hex"aa");

        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");

        assertFalse(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)));
    }
}

/// @title OptimismPortal2_CompleteDepositTransaction_Test
/// @notice Test contract for OptimismPortal2 `completeDepositTransaction` function.
contract OptimismPortal2_CompleteDepositTransaction_Test is OptimismPortal2_Reentrancy_TestInit {
    using stdStorage for StdStorage;

    function setUp() public override {
        super.setUp();
        // A bridge hook is not supported alongside a custom gas token.
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
        vm.mockCall(hook, abi.encodePacked(IBridgeHook.screenDeposit.selector), abi.encode(false));
        // Fresh block, as in OptimismPortal2_DepositTransaction_Test.setUp.
        vm.roll(block.number + 1);
    }

    /// @notice Tests that setUp leaves the block the Portal last metered, so no gas is bought yet.
    function test_setUp_startsInUnmeteredBlock_succeeds() external view {
        (,, uint64 prevBlockNum) = optimismPortal2.params();
        assertLt(prevBlockNum, block.number);
    }

    /// @notice Tests that a completed deposit is locked and emitted exactly as if it had passed.
    function testFuzz_completeDepositTransaction_succeeds(
        address _to,
        uint256 _value,
        uint64 _gasLimit,
        uint256 _mint,
        bool _isCreation,
        bytes memory _data
    )
        external
    {
        _gasLimit = uint64(
            bound(
                _gasLimit,
                optimismPortal2.minimumGasLimit(uint64(_data.length)),
                systemConfig.resourceConfig().maxResourceLimit
            )
        );
        _mint = bound(_mint, 0, type(uint256).max - address(ethLockbox).balance);
        if (_isCreation) _to = address(0);
        vm.deal(depositor, _mint);
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction{ value: _mint }(_to, _value, _gasLimit, _isCreation, _data);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: depositor,
            aliased: false,
            to: _to,
            ethAmount: _mint,
            l2Value: _value,
            gasLimit: _gasLimit,
            isCreation: _isCreation,
            data: _data,
            nonce: 0
        });
        uint256 balanceBefore = address(optimismPortal2).balance;
        uint256 lockboxBalanceBefore = address(ethLockbox).balance;
        (uint128 baseFee, uint64 boughtGas, uint64 meteredBlockNum) = optimismPortal2.params();

        vm.expectEmit(address(optimismPortal2));
        emitTransactionDeposited(depositor, _to, _mint, _value, _gasLimit, _isCreation, _data);

        vm.prank(hook);
        optimismPortal2.completeDepositTransaction{ value: _mint }(item);

        assertFalse(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)));
        assertEq(address(optimismPortal2).balance, balanceBefore);
        assertEq(address(ethLockbox).balance, lockboxBalanceBefore + _mint);
        assertEq(optimismPortal2.publishedParams().prevPublishedGas, _gasLimit, "published");
        (uint128 baseFeeAfter, uint64 boughtGasAfter, uint64 meteredBlockNumAfter) = optimismPortal2.params();
        assertEq(baseFeeAfter, baseFee, "base fee");
        assertEq(boughtGasAfter, boughtGas, "bought gas");
        assertEq(meteredBlockNumAfter, meteredBlockNum, "metered block");
    }

    /// @notice Tests that a held deposit completes only once.
    function test_completeDepositTransaction_twice_reverts() external {
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: depositor,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });

        vm.startPrank(hook);
        optimismPortal2.completeDepositTransaction(item);
        vm.expectRevert(IOptimismPortal.OptimismPortal_NotHeld.selector);
        optimismPortal2.completeDepositTransaction(item);
        vm.stopPrank();
    }

    /// @notice Tests that a completion reverts unless it sends exactly the held deposit's ETH.
    function testFuzz_completeDepositTransaction_valueMismatch_reverts(uint256 _value) external {
        vm.deal(depositor, 1 ether);
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction{ value: 1 ether }(bob, 0, 100_000, false, hex"aa");
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: depositor,
            aliased: false,
            to: bob,
            ethAmount: 1 ether,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });

        _value = bound(_value, 0, type(uint256).max - address(optimismPortal2).balance);
        vm.assume(_value != 1 ether);
        vm.deal(hook, _value);
        vm.prank(hook);
        vm.expectRevert(IOptimismPortal.OptimismPortal_ValueMismatch.selector);
        optimismPortal2.completeDepositTransaction{ value: _value }(item);
    }

    /// @notice Tests that only the current hook can complete a held deposit.
    function testFuzz_completeDepositTransaction_notHook_reverts(address _caller) external {
        vm.assume(_caller != hook);
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: depositor,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });

        vm.prank(_caller);
        vm.expectRevert(IOptimismPortal.OptimismPortal_NotBridgeHook.selector);
        optimismPortal2.completeDepositTransaction(item);
    }

    /// @notice Tests that a held token transfer's commitment is deleted before the bridge returns
    ///         its tokens.
    function test_completeDepositTransaction_tokenTransfer_succeeds() external {
        bytes memory message = abi.encodeCall(
            IStandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, 100, hex"")
        );
        stdstore.target(address(l1StandardBridge))
            .sig(l1StandardBridge.deposits.selector)
            .with_key(address(L1Token))
            .with_key(address(L2Token))
            .checked_write(100);
        deal(address(L1Token), address(l1StandardBridge), 100);
        bytes memory data = abi.encodeCall(
            ICrossDomainMessenger.relayMessage,
            (0, address(l1StandardBridge), Predeploys.L2_STANDARD_BRIDGE, 0, 200_000, message)
        );
        vm.prank(address(l1CrossDomainMessenger));
        optimismPortal2.depositTransaction(Predeploys.L2_CROSS_DOMAIN_MESSENGER, 0, 500_000, false, data);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ERC20,
            from: AddressAliasHelper.applyL1ToL2Alias(address(l1CrossDomainMessenger)),
            aliased: true,
            to: Predeploys.L2_CROSS_DOMAIN_MESSENGER,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 500_000,
            isCreation: false,
            data: data,
            nonce: 0
        });
        vm.prank(hook);
        L1Token.approve(address(l1StandardBridge), 100);
        bytes memory restoreCall = abi.encodeCall(
            IL1StandardBridge.restoreERC20,
            (BridgeHookHashing.hashItem(item), BridgeHookTypes.Direction.Deposit, message)
        );
        vm.expectCall(address(l1StandardBridge), restoreCall);

        vm.startStateDiffRecording();
        vm.prank(hook);
        optimismPortal2.completeDepositTransaction(item);
        VmSafe.AccountAccess[] memory accesses = vm.stopAndReturnStateDiff();

        StorageSlot memory held = ForgeArtifacts.getSlot("OptimismPortal2", "heldDeposits");
        bytes32 heldSlot = keccak256(abi.encode(BridgeHookHashing.hashItem(item), held.slot));
        bool deleted;
        bool restored;
        for (uint256 i; i < accesses.length; i++) {
            for (uint256 j; j < accesses[i].storageAccesses.length; j++) {
                VmSafe.StorageAccess memory access = accesses[i].storageAccesses[j];
                if (access.isWrite && access.slot == heldSlot && access.newValue == 0) deleted = true;
            }
            if (
                accesses[i].account == address(l1StandardBridge)
                    && keccak256(accesses[i].data) == keccak256(restoreCall)
            ) {
                assertTrue(deleted, "restoreERC20 before delete");
                restored = true;
            }
        }
        assertTrue(restored, "not restored");
    }

    /// @notice Tests that a completion reverts and the deposit stays held when the bridge cannot
    ///         return its tokens.
    function test_completeDepositTransaction_restoreFails_reverts() external {
        bytes memory message = abi.encodeCall(
            IStandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, 100, hex"")
        );
        stdstore.target(address(l1StandardBridge))
            .sig(l1StandardBridge.deposits.selector)
            .with_key(address(L1Token))
            .with_key(address(L2Token))
            .checked_write(100);
        deal(address(L1Token), address(l1StandardBridge), 100);
        bytes memory data = abi.encodeCall(
            ICrossDomainMessenger.relayMessage,
            (0, address(l1StandardBridge), Predeploys.L2_STANDARD_BRIDGE, 0, 200_000, message)
        );
        vm.prank(address(l1CrossDomainMessenger));
        optimismPortal2.depositTransaction(Predeploys.L2_CROSS_DOMAIN_MESSENGER, 0, 500_000, false, data);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ERC20,
            from: AddressAliasHelper.applyL1ToL2Alias(address(l1CrossDomainMessenger)),
            aliased: true,
            to: Predeploys.L2_CROSS_DOMAIN_MESSENGER,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 500_000,
            isCreation: false,
            data: data,
            nonce: 0
        });
        vm.mockCallRevert(address(l1StandardBridge), abi.encodePacked(IL1StandardBridge.restoreERC20.selector), "");

        vm.prank(hook);
        vm.expectRevert(bytes(""));
        optimismPortal2.completeDepositTransaction(item);

        assertTrue(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)));
    }

    /// @notice Tests that the hook can complete a held deposit while the Portal is paused.
    function test_completeDepositTransaction_paused_succeeds() external {
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: depositor,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        vm.prank(superchainConfig.guardian());
        superchainConfig.pause(address(0));
        assertTrue(optimismPortal2.paused());

        vm.expectEmit(address(optimismPortal2));
        emitTransactionDeposited(depositor, bob, 0, 0, 100_000, false, hex"aa");

        vm.prank(hook);
        optimismPortal2.completeDepositTransaction(item);
    }

    /// @notice Tests that a completion past the block's published gas limit reverts and the deposit
    ///         stays held.
    function test_completeDepositTransaction_overPublishedLimit_reverts() external {
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: depositor,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        uint64 max = systemConfig.resourceConfig().maxResourceLimit;
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "_publishedParams");
        vm.store(address(optimismPortal2), bytes32(slot.slot), bytes32(block.number << 64 | (max - 50_000)));

        vm.prank(hook);
        vm.expectRevert(IOptimismPortal.OutOfGas.selector);
        optimismPortal2.completeDepositTransaction(item);

        assertTrue(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)));
    }

    /// @notice Tests that changing any field prevents completion but leaves the original deposit valid.
    function testFuzz_completeDepositTransaction_changedField_reverts(uint256 _field, uint256 _value) external {
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: depositor,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        uint256 f = bound(_field, 0, 10);
        BridgeHookTypes.Item memory changed = BridgeHookTypes.Item({
            direction: f == 0 ? BridgeHookTypes.Direction.Withdrawal : item.direction,
            asset: f == 1 ? BridgeHookTypes.Asset.ERC20 : item.asset,
            from: f == 2 ? address(uint160(_value)) : item.from,
            aliased: f == 3 ? !item.aliased : item.aliased,
            to: f == 4 ? address(uint160(_value)) : item.to,
            ethAmount: f == 5 ? bound(_value, 1, type(uint128).max) : item.ethAmount,
            l2Value: f == 6 ? _value : item.l2Value,
            gasLimit: f == 7 ? _value : item.gasLimit,
            isCreation: f == 8 ? !item.isCreation : item.isCreation,
            data: f == 9 ? abi.encode(_value) : item.data,
            nonce: f == 10 ? _value : item.nonce
        });
        // Use the spec's identifier to keep this check independent of the hashing library.
        vm.assume(keccak256(abi.encode(changed)) != keccak256(abi.encode(item)));

        vm.deal(hook, changed.ethAmount);
        vm.prank(hook);
        vm.expectRevert(IOptimismPortal.OptimismPortal_NotHeld.selector);
        optimismPortal2.completeDepositTransaction{ value: changed.ethAmount }(changed);

        vm.prank(hook);
        optimismPortal2.completeDepositTransaction(item);
        assertFalse(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)));
    }

    /// @notice Tests that lowering maxResourceLimit blocks completion until the limit is restored.
    function test_completeDepositTransaction_limitLoweredBelowGasLimit_reverts() external {
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"aa");
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: depositor,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        IResourceMetering.ResourceConfig memory rcfg = systemConfig.resourceConfig();
        IResourceMetering.ResourceConfig memory lowered = systemConfig.resourceConfig();
        lowered.maxResourceLimit = 90_000;
        vm.mockCall(address(systemConfig), abi.encodeCall(systemConfig.resourceConfig, ()), abi.encode(lowered));
        vm.roll(block.number + 1);

        vm.prank(hook);
        vm.expectRevert(IOptimismPortal.OutOfGas.selector);
        optimismPortal2.completeDepositTransaction(item);
        assertTrue(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)), "held");

        vm.mockCall(address(systemConfig), abi.encodeCall(systemConfig.resourceConfig, ()), abi.encode(rcfg));
        vm.prank(hook);
        optimismPortal2.completeDepositTransaction(item);
        assertFalse(optimismPortal2.heldDeposits(BridgeHookHashing.hashItem(item)), "completed");
    }

    /// @notice Tests that a completion made while the bridge restores the same deposit's tokens
    ///         reverts as not held.
    function test_completeDepositTransaction_completeWhileRestoringTokens_reverts() external {
        forceSetBridgeHook(address(this));
        vm.mockCall(address(systemConfig), abi.encodeCall(systemConfig.l1StandardBridge, ()), abi.encode(address(this)));
        bytes memory message = abi.encodeCall(
            IStandardBridge.finalizeBridgeERC20, (address(0x1001), address(0x1002), alice, bob, 100, hex"")
        );
        bytes memory data = abi.encodeCall(
            ICrossDomainMessenger.relayMessage, (0, address(this), Predeploys.L2_STANDARD_BRIDGE, 0, 200_000, message)
        );
        vm.prank(address(l1CrossDomainMessenger));
        optimismPortal2.depositTransaction(Predeploys.L2_CROSS_DOMAIN_MESSENGER, 0, 500_000, false, data);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ERC20,
            from: AddressAliasHelper.applyL1ToL2Alias(address(l1CrossDomainMessenger)),
            aliased: true,
            to: Predeploys.L2_CROSS_DOMAIN_MESSENGER,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 500_000,
            isCreation: false,
            data: data,
            nonce: 0
        });
        reenterFrom = IL1StandardBridge.restoreERC20.selector;
        reentry = abi.encodeCall(IOptimismPortal.completeDepositTransaction, (item));

        vm.expectRevert(IOptimismPortal.OptimismPortal_NotHeld.selector);
        optimismPortal2.completeDepositTransaction(item);
    }
}

/// @title OptimismPortal2_CompleteWithdrawalTransaction_Test
/// @notice Test contract for OptimismPortal2 `completeWithdrawalTransaction` function.
contract OptimismPortal2_CompleteWithdrawalTransaction_Test is OptimismPortal2_Reentrancy_TestInit {
    using stdStorage for StdStorage;

    /// @notice L2 sender that onWithdrawal recorded.
    address internal sender;

    function setUp() public override {
        super.setUp();
        // A bridge hook is not supported alongside a custom gas token.
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        forceSetBridgeHook(hook);
    }

    /// @notice Records the L2 sender that the Portal reports while it calls this target. If set to
    ///         re-enter, it completes as the hook and expects NoReentrancy.
    function onWithdrawal(bytes calldata) external payable {
        sender = optimismPortal2.l2Sender();
        if (msg.sig != reenterFrom) return;
        vm.prank(hook);
        vm.expectRevert(IOptimismPortal.OptimismPortal_NoReentrancy.selector);
        _reenter();
    }

    /// @notice Tests that a completion runs the held call on its terms and as its L2 sender.
    function testFuzz_completeWithdrawalTransaction_succeeds(uint256 _value, bytes memory _data) external {
        _value = bound(_value, 0, type(uint256).max - address(this).balance);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: address(this),
            ethAmount: _value,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: abi.encodeCall(this.onWithdrawal, (_data)),
            nonce: Encoding.encodeVersionedNonce(1, 1)
        });
        stdstore.target(address(optimismPortal2))
            .sig(optimismPortal2.heldWithdrawals.selector)
            .with_key(BridgeHookHashing.hashItem(item))
            .checked_write(true);
        vm.deal(hook, _value);
        vm.expectCall(address(this), _value, item.data);

        vm.expectEmit(address(optimismPortal2));
        emit WithdrawalFinalized(
            Hashing.hashWithdrawal(
                Types.WithdrawalTransaction({
                    nonce: Encoding.encodeVersionedNonce(1, 1),
                    sender: alice,
                    target: address(this),
                    value: _value,
                    gasLimit: 100_000,
                    data: item.data
                })
            ),
            true
        );

        vm.prank(hook);
        optimismPortal2.completeWithdrawalTransaction{ value: _value }(item);

        assertEq(sender, alice, "l2Sender");
        assertFalse(optimismPortal2.heldWithdrawals(BridgeHookHashing.hashItem(item)), "held");
    }

    /// @notice Tests that a token completion returns its tokens to the bridge before its call runs.
    function test_completeWithdrawalTransaction_tokenTransfer_succeeds() external {
        bytes memory message = abi.encodeCall(
            IStandardBridge.finalizeBridgeERC20, (address(L1Token), address(L2Token), alice, bob, 100, hex"")
        );
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ERC20,
            from: Predeploys.L2_CROSS_DOMAIN_MESSENGER,
            aliased: false,
            to: address(l1CrossDomainMessenger),
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 500_000,
            isCreation: false,
            data: abi.encodeCall(
                ICrossDomainMessenger.relayMessage,
                (
                    Encoding.encodeVersionedNonce(0, 1),
                    Predeploys.L2_STANDARD_BRIDGE,
                    address(l1StandardBridge),
                    0,
                    200_000,
                    message
                )
            ),
            nonce: 0
        });
        stdstore.target(address(optimismPortal2))
            .sig(optimismPortal2.heldWithdrawals.selector)
            .with_key(BridgeHookHashing.hashItem(item))
            .checked_write(true);
        stdstore.target(address(l1StandardBridge))
            .sig(l1StandardBridge.heldTokenKinds.selector)
            .with_key(BridgeHookHashing.hashItem(item))
            .checked_write(uint256(BridgeHookTypes.TokenKind.Escrowed));
        deal(address(L1Token), hook, 100);
        vm.prank(hook);
        L1Token.approve(address(l1StandardBridge), 100);
        bytes memory restoreCall = abi.encodeCall(
            IL1StandardBridge.restoreERC20,
            (BridgeHookHashing.hashItem(item), BridgeHookTypes.Direction.Withdrawal, message)
        );
        vm.expectCall(address(l1StandardBridge), restoreCall);

        vm.startStateDiffRecording();
        vm.prank(hook);
        optimismPortal2.completeWithdrawalTransaction(item);
        VmSafe.AccountAccess[] memory accesses = vm.stopAndReturnStateDiff();

        bool restored;
        bool called;
        for (uint256 i; i < accesses.length; i++) {
            if (
                accesses[i].account == address(l1StandardBridge)
                    && keccak256(accesses[i].data) == keccak256(restoreCall)
            ) {
                restored = true;
            }
            if (
                accesses[i].account == address(l1CrossDomainMessenger)
                    && keccak256(accesses[i].data) == keccak256(item.data)
            ) {
                assertTrue(restored, "call before restoreERC20");
                called = true;
            }
        }
        assertTrue(called, "call not run");
    }

    /// @notice Tests that only the current hook can complete a held withdrawal.
    function testFuzz_completeWithdrawalTransaction_notHook_reverts(address _caller) external {
        vm.assume(_caller != hook);
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        stdstore.target(address(optimismPortal2))
            .sig(optimismPortal2.heldWithdrawals.selector)
            .with_key(BridgeHookHashing.hashItem(item))
            .checked_write(true);

        vm.prank(_caller);
        vm.expectRevert(IOptimismPortal.OptimismPortal_NotBridgeHook.selector);
        optimismPortal2.completeWithdrawalTransaction(item);
    }

    /// @notice Tests that changing any field prevents completion but leaves the original withdrawal valid.
    function testFuzz_completeWithdrawalTransaction_changedField_reverts(uint256 _field, uint256 _value) external {
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        stdstore.target(address(optimismPortal2))
            .sig(optimismPortal2.heldWithdrawals.selector)
            .with_key(BridgeHookHashing.hashItem(item))
            .checked_write(true);
        uint256 f = bound(_field, 0, 10);
        BridgeHookTypes.Item memory changed = BridgeHookTypes.Item({
            direction: f == 0 ? BridgeHookTypes.Direction.Deposit : item.direction,
            asset: f == 1 ? BridgeHookTypes.Asset.ERC20 : item.asset,
            from: f == 2 ? address(uint160(_value)) : item.from,
            aliased: f == 3 ? !item.aliased : item.aliased,
            to: f == 4 ? address(uint160(_value)) : item.to,
            ethAmount: f == 5 ? bound(_value, 1, type(uint128).max) : item.ethAmount,
            l2Value: f == 6 ? _value : item.l2Value,
            gasLimit: f == 7 ? _value : item.gasLimit,
            isCreation: f == 8 ? !item.isCreation : item.isCreation,
            data: f == 9 ? abi.encode(_value) : item.data,
            nonce: f == 10 ? _value : item.nonce
        });
        // Use the spec's identifier to keep this check independent of the hashing library.
        vm.assume(keccak256(abi.encode(changed)) != keccak256(abi.encode(item)));
        // Exclude targets that revert with BadTarget before the held-withdrawal check.
        // This test must reach that check to verify that the changed item reverts with NotHeld.
        vm.assume(
            changed.to != address(optimismPortal2) && changed.to != address(ethLockbox)
                && changed.to != address(l1StandardBridge) && changed.to != hook
        );

        vm.deal(hook, changed.ethAmount);
        vm.prank(hook);
        vm.expectRevert(IOptimismPortal.OptimismPortal_NotHeld.selector);
        optimismPortal2.completeWithdrawalTransaction{ value: changed.ethAmount }(changed);

        vm.prank(hook);
        optimismPortal2.completeWithdrawalTransaction(item);
        assertFalse(optimismPortal2.heldWithdrawals(BridgeHookHashing.hashItem(item)));
    }

    /// @notice Tests that a completion reverts unless it sends exactly the held withdrawal's ETH.
    function testFuzz_completeWithdrawalTransaction_valueMismatch_reverts(uint256 _value) external {
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 1 ether,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        stdstore.target(address(optimismPortal2))
            .sig(optimismPortal2.heldWithdrawals.selector)
            .with_key(BridgeHookHashing.hashItem(item))
            .checked_write(true);
        _value = bound(_value, 0, type(uint256).max - address(optimismPortal2).balance);
        vm.assume(_value != 1 ether);
        vm.deal(hook, _value);

        vm.prank(hook);
        vm.expectRevert(IOptimismPortal.OptimismPortal_ValueMismatch.selector);
        optimismPortal2.completeWithdrawalTransaction{ value: _value }(item);
    }

    /// @notice Tests that the hook cannot complete a held withdrawal while the Portal is paused.
    function test_completeWithdrawalTransaction_paused_reverts() external {
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        stdstore.target(address(optimismPortal2))
            .sig(optimismPortal2.heldWithdrawals.selector)
            .with_key(BridgeHookHashing.hashItem(item))
            .checked_write(true);
        vm.prank(superchainConfig.guardian());
        superchainConfig.pause(address(0));

        vm.prank(hook);
        vm.expectRevert(IOptimismPortal.OptimismPortal_CallPaused.selector);
        optimismPortal2.completeWithdrawalTransaction(item);
    }

    /// @notice Tests that a held withdrawal completes only once.
    function test_completeWithdrawalTransaction_twice_reverts() external {
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        stdstore.target(address(optimismPortal2))
            .sig(optimismPortal2.heldWithdrawals.selector)
            .with_key(BridgeHookHashing.hashItem(item))
            .checked_write(true);

        vm.startPrank(hook);
        optimismPortal2.completeWithdrawalTransaction(item);
        vm.expectRevert(IOptimismPortal.OptimismPortal_NotHeld.selector);
        optimismPortal2.completeWithdrawalTransaction(item);
        vm.stopPrank();
    }

    /// @notice Tests that the hook cannot complete a withdrawal whose target became the hook.
    function test_completeWithdrawalTransaction_targetBecameHook_reverts() external {
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        stdstore.target(address(optimismPortal2))
            .sig(optimismPortal2.heldWithdrawals.selector)
            .with_key(BridgeHookHashing.hashItem(item))
            .checked_write(true);
        forceSetBridgeHook(bob);

        vm.prank(bob);
        vm.expectRevert(IOptimismPortal.OptimismPortal_BadTarget.selector);
        optimismPortal2.completeWithdrawalTransaction(item);

        assertTrue(optimismPortal2.heldWithdrawals(BridgeHookHashing.hashItem(item)));
    }

    /// @notice Tests that a completion's call cannot complete a withdrawal as the hook.
    function test_completeWithdrawalTransaction_onReentrancy_reverts() external {
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: address(this),
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: abi.encodeCall(this.onWithdrawal, (hex"")),
            nonce: 0
        });
        stdstore.target(address(optimismPortal2))
            .sig(optimismPortal2.heldWithdrawals.selector)
            .with_key(BridgeHookHashing.hashItem(item))
            .checked_write(true);
        reenterFrom = this.onWithdrawal.selector;
        reentry = abi.encodeCall(IOptimismPortal.completeWithdrawalTransaction, (item));

        // onWithdrawal expects the re-entry to revert. If it does not, the call fails and this
        // completion reverts.
        vm.prank(hook);
        optimismPortal2.completeWithdrawalTransaction(item);
    }

    /// @notice Tests that a completion without enough gas for its call reverts and the withdrawal
    ///         stays held.
    function test_completeWithdrawalTransaction_insufficientGas_reverts() external {
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"",
            nonce: 0
        });
        stdstore.target(address(optimismPortal2))
            .sig(optimismPortal2.heldWithdrawals.selector)
            .with_key(BridgeHookHashing.hashItem(item))
            .checked_write(true);

        vm.prank(hook);
        vm.expectRevert("SafeCall: Not enough gas");
        optimismPortal2.completeWithdrawalTransaction{ gas: item.gasLimit }(item);

        assertTrue(optimismPortal2.heldWithdrawals(BridgeHookHashing.hashItem(item)));
    }

    /// @notice Tests that a completion with 100 KB of data to a target that keeps its gas succeeds
    ///         with 2M gas. The Portal keeps only 1/64 of its gas through the call, which is not
    ///         enough to hash that data after the call.
    function test_completeWithdrawalTransaction_targetKeepsGas_succeeds() external {
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: address(new OptimismPortal2_GasKeepingTarget_Harness()),
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: new bytes(100_000),
            nonce: 0
        });
        stdstore.target(address(optimismPortal2))
            .sig(optimismPortal2.heldWithdrawals.selector)
            .with_key(BridgeHookHashing.hashItem(item))
            .checked_write(true);

        vm.prank(hook);
        optimismPortal2.completeWithdrawalTransaction{ gas: 2_000_000 }(item);

        assertFalse(optimismPortal2.heldWithdrawals(BridgeHookHashing.hashItem(item)));
    }

    /// @notice Tests that a completion whose call fails reverts and the withdrawal stays held.
    function test_completeWithdrawalTransaction_targetFails_reverts() external {
        vm.etch(bob, hex"fe");
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: alice,
            aliased: false,
            to: bob,
            ethAmount: 0,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"aa",
            nonce: 0
        });
        stdstore.target(address(optimismPortal2))
            .sig(optimismPortal2.heldWithdrawals.selector)
            .with_key(BridgeHookHashing.hashItem(item))
            .checked_write(true);

        vm.prank(hook);
        vm.expectRevert(IOptimismPortal.OptimismPortal_TargetCallFailed.selector);
        optimismPortal2.completeWithdrawalTransaction(item);

        assertTrue(optimismPortal2.heldWithdrawals(BridgeHookHashing.hashItem(item)));
    }
}

/// @title OptimismPortal2_Params_Test
/// @notice Test various values of the resource metering config to ensure that deposits cannot be
///         broken by changing the config.
contract OptimismPortal2_Params_Test is CommonTest {
    /// @notice The max gas limit observed throughout this test. Setting this too high can cause
    ///         the test to take too long to run.
    uint256 constant MAX_GAS_LIMIT = 30_000_000;

    /// @notice Test that various values of the resource metering config will not break deposits.
    function testFuzz_params_validValues_succeeds(
        uint32 _maxResourceLimit,
        uint8 _elasticityMultiplier,
        uint8 _baseFeeMaxChangeDenominator,
        uint32 _minimumBaseFee,
        uint32 _systemTxMaxGas,
        uint128 _maximumBaseFee,
        uint64 _gasLimit,
        uint64 _prevBoughtGas,
        uint128 _prevBaseFee,
        uint8 _blockDiff
    )
        external
    {
        // Get the set system gas limit
        uint64 gasLimit = systemConfig.gasLimit();

        // Bind _elasticityMultiplier first so we can round _maxResourceLimit by construction
        // rather than filtering with vm.assume (which previously rejected ~97.6% of inputs).
        _elasticityMultiplier = uint8(bound(_elasticityMultiplier, 1, type(uint8).max));
        _baseFeeMaxChangeDenominator = uint8(bound(_baseFeeMaxChangeDenominator, 2, type(uint8).max));

        // Bound resource config
        _systemTxMaxGas = uint32(bound(_systemTxMaxGas, 0, gasLimit - 21000));
        _maxResourceLimit = uint32(bound(_maxResourceLimit, 21000, MAX_GAS_LIMIT / 8));
        _maxResourceLimit = uint32(bound(_maxResourceLimit, 21000, gasLimit - _systemTxMaxGas));
        _maximumBaseFee = uint128(bound(_maximumBaseFee, 1, type(uint128).max));
        _minimumBaseFee = uint32(bound(_minimumBaseFee, 0, _maximumBaseFee - 1));

        // Round _maxResourceLimit to the nearest multiple of _elasticityMultiplier.
        // This guarantees divisibility by construction, replacing the vm.assume filter.
        // Formal equivalence proof: https://gist.github.com/smartcontracts/b0030421b51e305066abacfec0c0b57b
        _maxResourceLimit = uint32((_maxResourceLimit / _elasticityMultiplier) * _elasticityMultiplier);

        // Rounding can push _maxResourceLimit below 21000 in rare edge cases (e.g., e=255,
        // r_pre=21000 → r=20910). Filter those out with a targeted vm.assume.
        vm.assume(_maxResourceLimit >= 21000);

        // Re-bound _gasLimit and _prevBoughtGas from the rounded _maxResourceLimit so that
        // the invariants _gasLimit ≤ _maxResourceLimit and _prevBoughtGas ≤ _maxResourceLimit - _gasLimit
        // are preserved after rounding.
        _gasLimit = uint64(bound(_gasLimit, 21000, _maxResourceLimit));
        _gasLimit = uint64(bound(_gasLimit, 0, gasLimit));
        _prevBoughtGas = uint64(bound(_prevBoughtGas, 0, _maxResourceLimit - _gasLimit));
        _blockDiff = uint8(bound(_blockDiff, 0, 3));

        // Prevent values that would cause reverts
        vm.assume(uint256(_maxResourceLimit) + uint256(_systemTxMaxGas) <= gasLimit);
        vm.assume(gasLimit >= _gasLimit);
        vm.assume(_minimumBaseFee < _maximumBaseFee);

        // Base fee can increase quickly and mean that we can't buy the amount of gas we want.
        // Replace the gas burn vm.assume with a direct bound on _prevBaseFee.
        // For m > 0: p*m/100 < T ↔ p ≤ (100*T - 1)/m  (proved in FuzzProof.lean, GasBurnEquivalence).
        // For m = 0: gas burn is always 0 < T, so no cap needed.
        // Scoped to free stack slots for the assertions below (lite profile, no via-IR).
        {
            uint256 maxPercentIncrease =
                uint256(_elasticityMultiplier - 1) * 100 / uint256(_baseFeeMaxChangeDenominator);
            uint256 gasBurnDenom = maxPercentIncrease * uint256(_gasLimit);
            uint256 gasBurnCap = gasBurnDenom == 0 ? 3 gwei : (uint256(MAX_GAS_LIMIT) * 4 / 5 * 100 - 1) / gasBurnDenom;
            _prevBaseFee = uint128(bound(_prevBaseFee, 0, gasBurnCap < 3 gwei ? gasBurnCap : 3 gwei));
        }

        // Pick a pseudorandom block number
        vm.roll(uint256(keccak256(abi.encode(_blockDiff))) % uint256(type(uint16).max) + uint256(_blockDiff));

        // Create a resource config to mock the call to the system config with.
        // Scoped to free stack slots before the params() destructuring below.
        {
            IResourceMetering.ResourceConfig memory rcfg = IResourceMetering.ResourceConfig({
                maxResourceLimit: _maxResourceLimit,
                elasticityMultiplier: _elasticityMultiplier,
                baseFeeMaxChangeDenominator: _baseFeeMaxChangeDenominator,
                minimumBaseFee: _minimumBaseFee,
                systemTxMaxGas: _systemTxMaxGas,
                maximumBaseFee: _maximumBaseFee
            });
            vm.mockCall(address(systemConfig), abi.encodeCall(systemConfig.resourceConfig, ()), abi.encode(rcfg));
        }

        // Set the resource params and verify storage is correct.
        // Scoped to keep _prevBlockNum and the params() tuple off the outer stack.
        {
            uint256 _prevBlockNum = block.number - _blockDiff;
            vm.store(
                address(optimismPortal2),
                bytes32(uint256(1)),
                bytes32((_prevBlockNum << 192) | (uint256(_prevBoughtGas) << 128) | _prevBaseFee)
            );
            (uint128 prevBaseFee, uint64 prevBoughtGas, uint64 prevBlockNum) = optimismPortal2.params();
            assertEq(prevBaseFee, _prevBaseFee);
            assertEq(prevBoughtGas, _prevBoughtGas);
            assertEq(prevBlockNum, _prevBlockNum);
        }

        // Do a deposit, should not revert
        optimismPortal2.depositTransaction{ gas: MAX_GAS_LIMIT }({
            _to: address(0x20), _value: 0x40, _gasLimit: _gasLimit, _isCreation: false, _data: hex""
        });
    }

    /// @notice Tests that the proxy is initialized correctly.
    function test_params_initValuesOnProxy_succeeds() external {
        skipIfForkTest("OptimismPortal2_Test: resource config varies on mainnet");
        (uint128 prevBaseFee, uint64 prevBoughtGas, uint64 prevBlockNum) = optimismPortal2.params();
        IResourceMetering.ResourceConfig memory rcfg = systemConfig.resourceConfig();

        assertEq(prevBaseFee, rcfg.minimumBaseFee);
        assertEq(prevBoughtGas, 0);
        assertEq(prevBlockNum, block.number);
    }

    /// @notice Tests that the proxy can be upgraded.
    function test_upgradeToAndCall_upgrading_succeeds() external {
        // Check an unused slot before upgrading.
        bytes32 slot21Before = vm.load(address(optimismPortal2), bytes32(uint256(21)));
        assertEq(bytes32(0), slot21Before);

        NextImpl nextImpl = new NextImpl();

        vm.startPrank(EIP1967Helper.getAdmin(address(optimismPortal2)));

        // The value passed to the initialize must be larger than the last value
        // that initialize was called with.
        IProxy(payable(address(optimismPortal2)))
            .upgradeToAndCall(
                address(nextImpl), abi.encodeCall(NextImpl.initialize, (optimismPortal2.initVersion() + 1))
            );
        assertEq(IProxy(payable(address(optimismPortal2))).implementation(), address(nextImpl));

        // Verify that the NextImpl contract initialized its values according as expected
        bytes32 slot21After = vm.load(address(optimismPortal2), bytes32(uint256(21)));
        bytes32 slot21Expected = NextImpl(address(optimismPortal2)).slot21Init();
        assertEq(slot21Expected, slot21After);
    }
}

/// @title OptimismPortal2_BridgeHook_Test
/// @notice Test contract for OptimismPortal2 bridge hook configuration.
contract OptimismPortal2_BridgeHook_Test is OptimismPortal2_TestInit {
    event BridgeHookSet(address indexed bridgeHook);
    event BridgeHookRemoved(address indexed bridgeHook);

    function setUp() public override {
        super.setUp();
        // A bridge hook is not supported alongside a custom gas token.
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
    }

    /// @notice Clears the initialized slot so the Portal can be initialized again.
    function _allowReinitialize() internal {
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "_initialized");
        vm.store(address(optimismPortal2), bytes32(slot.slot), bytes32(0));
    }

    /// @notice Initializes the Portal with the given hook, keeping every other value.
    function _initialize(address _hook) internal {
        vm.prank(proxyAdminOwner);
        optimismPortal2.initialize(
            systemConfig, anchorStateRegistry, IETHLockbox(address(0)), portalProofMaturityDelay, IBridgeHook(_hook)
        );
    }

    /// @notice Marks an item as held by writing its bit directly.
    /// @param _mapping Either "heldDeposits" or "heldWithdrawals".
    /// @param _key The item ID.
    function _mockHeld(string memory _mapping, bytes32 _key) internal {
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", _mapping);
        vm.store(address(optimismPortal2), keccak256(abi.encode(_key, slot.slot)), bytes32(uint256(1)));
    }

    /// @notice Tests that no hook is configured by default.
    function test_bridgeHook_unsetByDefault_succeeds() external view {
        assertEq(address(optimismPortal2.bridgeHook()), address(0));
    }

    /// @notice Tests that initialize sets a nonzero hook.
    function test_initialize_setsBridgeHook_succeeds() external {
        _allowReinitialize();

        vm.expectEmit(address(optimismPortal2));
        emit BridgeHookSet(hook);
        _initialize(hook);

        assertEq(address(optimismPortal2.bridgeHook()), hook);
    }

    /// @notice Tests that initializing with a zero hook keeps the hook and its held items.
    function test_initialize_zeroBridgeHookKeepsCurrent_succeeds() external {
        forceSetBridgeHook(hook);
        bytes32 depositId = keccak256("deposit");
        bytes32 withdrawalId = keccak256("withdrawal");
        _mockHeld("heldDeposits", depositId);
        _mockHeld("heldWithdrawals", withdrawalId);

        _allowReinitialize();
        vm.recordLogs();
        _initialize(address(0));

        VmSafe.Log[] memory logs = vm.getRecordedLogs();
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].emitter == address(optimismPortal2) && logs[i].topics.length > 0) {
                assertTrue(logs[i].topics[0] != BridgeHookSet.selector, "BridgeHookSet emitted");
            }
        }
        assertEq(address(optimismPortal2.bridgeHook()), hook);
        assertTrue(optimismPortal2.heldDeposits(depositId));
        assertTrue(optimismPortal2.heldWithdrawals(withdrawalId));
    }

    /// @notice Tests that initializing with another nonzero hook replaces the current one and
    ///         leaves held items untouched.
    function test_initialize_replacesBridgeHook_succeeds() external {
        forceSetBridgeHook(hook);
        bytes32 depositId = keccak256("deposit");
        bytes32 withdrawalId = keccak256("withdrawal");
        _mockHeld("heldDeposits", depositId);
        _mockHeld("heldWithdrawals", withdrawalId);
        address newHook = makeAddr("newBridgeHook");
        _allowReinitialize();

        vm.expectEmit(address(optimismPortal2));
        emit BridgeHookSet(newHook);
        _initialize(newHook);

        assertEq(address(optimismPortal2.bridgeHook()), newHook);
        assertTrue(optimismPortal2.heldDeposits(depositId));
        assertTrue(optimismPortal2.heldWithdrawals(withdrawalId));
    }

    /// @notice Tests that the ProxyAdmin owner can remove the hook.
    function test_removeHook_succeeds() external {
        forceSetBridgeHook(hook);

        vm.expectEmit(address(optimismPortal2));
        emit BridgeHookRemoved(hook);
        vm.prank(proxyAdminOwner);
        optimismPortal2.removeHook();

        assertEq(address(optimismPortal2.bridgeHook()), address(0));
    }

    /// @notice Tests that removing the hook while items are held succeeds.
    function test_removeHook_withHeldItems_succeeds() external {
        forceSetBridgeHook(hook);
        bytes32 depositId = keccak256("deposit");
        bytes32 withdrawalId = keccak256("withdrawal");
        _mockHeld("heldDeposits", depositId);
        _mockHeld("heldWithdrawals", withdrawalId);

        vm.prank(proxyAdminOwner);
        optimismPortal2.removeHook();

        assertEq(address(optimismPortal2.bridgeHook()), address(0));
        assertTrue(optimismPortal2.heldDeposits(depositId));
        assertTrue(optimismPortal2.heldWithdrawals(withdrawalId));
    }

    /// @notice Tests that only the ProxyAdmin owner can remove the hook.
    /// @param _caller The address attempting the call.
    function testFuzz_removeHook_notProxyAdminOwner_reverts(address _caller) external {
        vm.assume(_caller != proxyAdminOwner && _caller != address(proxyAdmin));
        forceSetBridgeHook(hook);

        vm.expectRevert(IProxyAdminOwnedBase.ProxyAdminOwnedBase_NotProxyAdminOwner.selector);
        vm.prank(_caller);
        optimismPortal2.removeHook();
    }

    /// @notice Tests that removeHook reverts when no hook is set.
    function test_removeHook_noHook_reverts() external {
        assertEq(address(optimismPortal2.bridgeHook()), address(0));

        vm.expectRevert(IOptimismPortal.OptimismPortal_InvalidBridgeHookState.selector);
        vm.prank(proxyAdminOwner);
        optimismPortal2.removeHook();
    }

    /// @notice Tests that setting a hook counts the gas this block published before it.
    function test_initialize_countsAlreadyPublished_succeeds() external {
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"");
        (, uint64 boughtGas,) = optimismPortal2.params();

        _allowReinitialize();
        _initialize(hook);

        IResourceMetering.PublishedParams memory published = optimismPortal2.publishedParams();
        assertEq(published.prevPublishedGas, boughtGas);
        assertEq(published.prevBlockNum, block.number);
    }

    /// @notice Tests that removing the hook counts the gas this block bought before it.
    function test_removeHook_countsAlreadyPublished_succeeds() external {
        forceSetBridgeHook(hook);
        vm.mockCall(hook, abi.encodePacked(IBridgeHook.screenDeposit.selector), abi.encode(false));
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"");
        (, uint64 boughtGas,) = optimismPortal2.params();

        vm.prank(proxyAdminOwner);
        optimismPortal2.removeHook();

        IResourceMetering.PublishedParams memory published = optimismPortal2.publishedParams();
        assertEq(published.prevPublishedGas, boughtGas);
        assertEq(published.prevBlockNum, block.number);
    }

    /// @notice Tests that setting a hook in a later block than the last deposit starts the count at zero.
    function test_initialize_boughtInEarlierBlock_succeeds() external {
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"");
        vm.roll(block.number + 1);

        _allowReinitialize();
        _initialize(hook);

        IResourceMetering.PublishedParams memory published = optimismPortal2.publishedParams();
        assertEq(published.prevPublishedGas, 0);
        assertEq(published.prevBlockNum, block.number);
    }

    /// @notice Tests that removing the hook in a later block than the last deposit starts the count at
    ///         zero.
    function test_removeHook_boughtInEarlierBlock_succeeds() external {
        forceSetBridgeHook(hook);
        vm.mockCall(hook, abi.encodePacked(IBridgeHook.screenDeposit.selector), abi.encode(false));
        vm.prank(depositor, depositor);
        optimismPortal2.depositTransaction(bob, 0, 100_000, false, hex"");
        vm.roll(block.number + 1);

        vm.prank(proxyAdminOwner);
        optimismPortal2.removeHook();

        IResourceMetering.PublishedParams memory published = optimismPortal2.publishedParams();
        assertEq(published.prevPublishedGas, 0);
        assertEq(published.prevBlockNum, block.number);
    }

    /// @notice Tests that setting a hook keeps a count that already started in this block.
    function test_initialize_countStarted_succeeds() external {
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "_publishedParams");
        vm.store(address(optimismPortal2), bytes32(slot.slot), bytes32(block.number << 64 | 300_000));

        _allowReinitialize();
        _initialize(hook);

        assertEq(optimismPortal2.publishedParams().prevPublishedGas, 300_000);
    }

    /// @notice Tests that a hook removed and set again in the same block keeps the block's count.
    function test_removeHook_setAgainSameBlock_succeeds() external {
        forceSetBridgeHook(hook);
        StorageSlot memory slot = ForgeArtifacts.getSlot("OptimismPortal2", "_publishedParams");
        vm.store(address(optimismPortal2), bytes32(slot.slot), bytes32(block.number << 64 | 300_000));
        vm.prank(proxyAdminOwner);
        optimismPortal2.removeHook();

        _allowReinitialize();
        _initialize(hook);

        assertEq(optimismPortal2.publishedParams().prevPublishedGas, 300_000);
    }
}
