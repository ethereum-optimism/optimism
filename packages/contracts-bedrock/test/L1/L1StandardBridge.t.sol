// SPDX-License-Identifier: MIT
pragma solidity 0.8.15;

// Testing
import { stdStorage, StdStorage } from "forge-std/StdStorage.sol";
import { CommonTest } from "test/setup/CommonTest.sol";
import { ForgeArtifacts, StorageSlot } from "scripts/libraries/ForgeArtifacts.sol";

// Contracts
import { ERC20 } from "@openzeppelin/contracts/token/ERC20/ERC20.sol";
import { StandardBridge } from "src/universal/StandardBridge.sol";

// Libraries
import { Predeploys } from "src/libraries/Predeploys.sol";
import { AddressAliasHelper } from "src/vendor/AddressAliasHelper.sol";
import { EIP1967Helper } from "test/mocks/EIP1967Helper.sol";
import { Features } from "src/libraries/Features.sol";
import { BridgeHookTypes } from "src/libraries/BridgeHookTypes.sol";

// Interfaces
import { IERC165 } from "@openzeppelin/contracts/utils/introspection/IERC165.sol";
import { ICrossDomainMessenger } from "interfaces/universal/ICrossDomainMessenger.sol";
import { IOptimismPortal2 } from "interfaces/L1/IOptimismPortal2.sol";
import { IL1StandardBridge } from "interfaces/L1/IL1StandardBridge.sol";
import { ISystemConfig } from "interfaces/L1/ISystemConfig.sol";
import { IProxyAdminOwnedBase } from "interfaces/universal/IProxyAdminOwnedBase.sol";

/// @title L1StandardBridge_ReentrantERC20_Harness
/// @notice ERC20 that records the bridge's deposits for its pair, and the recorded kind of one held
///         item, when it moves tokens.
contract L1StandardBridge_ReentrantERC20_Harness is ERC20 {
    IL1StandardBridge internal immutable BRIDGE;
    address internal immutable L2_TOKEN;

    /// @notice The pair's deposits seen during the last transfer.
    uint256 public depositsSeen;

    /// @notice The held item whose recorded token kind transfers read.
    bytes32 public watchedId;

    /// @notice The recorded token kind of the watched item seen during the last transfer.
    BridgeHookTypes.TokenKind public kindSeen;

    constructor(IL1StandardBridge _bridge, address _l2Token) ERC20("Reentrant", "RE") {
        BRIDGE = _bridge;
        L2_TOKEN = _l2Token;
    }

    /// @notice Sets the held item whose recorded token kind transfers read.
    function setWatchedId(bytes32 _id) external {
        watchedId = _id;
    }

    function transfer(address _to, uint256 _amount) public override returns (bool) {
        _record();
        return super.transfer(_to, _amount);
    }

    function transferFrom(address _from, address _to, uint256 _amount) public override returns (bool) {
        _record();
        return super.transferFrom(_from, _to, _amount);
    }

    function _record() internal {
        depositsSeen = BRIDGE.deposits(address(this), L2_TOKEN);
        kindSeen = BRIDGE.heldTokenKinds(watchedId);
    }
}

/// @title L1StandardBridge_TestInit
/// @notice Reusable test initialization for `L1StandardBridge` tests.
abstract contract L1StandardBridge_TestInit is CommonTest {
    /// @notice Asserts the expected calls and events for bridging ETH depending on whether the
    ///         bridge call is legacy or not.
    function _preBridgeETH(bool isLegacy, uint256 value) internal {
        if (!isL1ForkTest()) {
            assertEq(address(optimismPortal2).balance, 0, "OptimismPortal2 balance should be 0");
        }
        uint256 nonce = l1CrossDomainMessenger.messageNonce();
        uint256 version = 0; // Internal constant in the OptimismPortal: DEPOSIT_VERSION
        address l1MessengerAliased = AddressAliasHelper.applyL1ToL2Alias(address(l1CrossDomainMessenger));

        bytes memory message = abi.encodeCall(StandardBridge.finalizeBridgeETH, (alice, alice, value, hex"dead"));

        if (isLegacy) {
            vm.expectCall(
                address(l1StandardBridge), value, abi.encodeCall(l1StandardBridge.depositETH, (50000, hex"dead"))
            );
        } else {
            vm.expectCall(
                address(l1StandardBridge), value, abi.encodeCall(l1StandardBridge.bridgeETH, (50000, hex"dead"))
            );
        }
        vm.expectCall(
            address(l1CrossDomainMessenger),
            value,
            abi.encodeCall(ICrossDomainMessenger.sendMessage, (address(l2StandardBridge), message, 50000))
        );

        bytes memory innerMessage = abi.encodeCall(
            ICrossDomainMessenger.relayMessage,
            (nonce, address(l1StandardBridge), address(l2StandardBridge), value, 50000, message)
        );

        uint64 baseGas = l1CrossDomainMessenger.baseGas(message, 50000);
        vm.expectCall(
            address(optimismPortal2),
            value,
            abi.encodeCall(
                IOptimismPortal2.depositTransaction,
                (address(l2CrossDomainMessenger), value, baseGas, false, innerMessage)
            )
        );

        bytes memory opaqueData = abi.encodePacked(uint256(value), uint256(value), baseGas, false, innerMessage);

        vm.expectEmit(address(l1StandardBridge));
        emit ETHDepositInitiated(alice, alice, value, hex"dead");

        vm.expectEmit(address(l1StandardBridge));
        emit ETHBridgeInitiated(alice, alice, value, hex"dead");

        // OptimismPortal emits a TransactionDeposited event on `depositTransaction` call
        vm.expectEmit(address(optimismPortal2));
        emit TransactionDeposited(l1MessengerAliased, address(l2CrossDomainMessenger), version, opaqueData);

        // SentMessage event emitted by the CrossDomainMessenger
        vm.expectEmit(address(l1CrossDomainMessenger));
        emit SentMessage(address(l2StandardBridge), address(l1StandardBridge), message, nonce, 50000);

        // SentMessageExtension1 event emitted by the CrossDomainMessenger
        vm.expectEmit(address(l1CrossDomainMessenger));
        emit SentMessageExtension1(address(l1StandardBridge), value);

        vm.prank(alice, alice);
    }

    /// @notice Asserts the expected calls and events for bridging ETH to a different address
    ///         depending on whether the bridge call is legacy or not.
    function _preBridgeETHTo(bool isLegacy, uint256 value) internal {
        uint256 nonce = l1CrossDomainMessenger.messageNonce();
        uint256 version = 0; // Internal constant in the OptimismPortal: DEPOSIT_VERSION
        address l1MessengerAliased = AddressAliasHelper.applyL1ToL2Alias(address(l1CrossDomainMessenger));

        if (isLegacy) {
            vm.expectCall(
                address(l1StandardBridge), value, abi.encodeCall(l1StandardBridge.depositETHTo, (bob, 60000, hex"dead"))
            );
        } else {
            vm.expectCall(
                address(l1StandardBridge), value, abi.encodeCall(l1StandardBridge.bridgeETHTo, (bob, 60000, hex"dead"))
            );
        }

        bytes memory message = abi.encodeCall(StandardBridge.finalizeBridgeETH, (alice, bob, value, hex"dead"));

        // the L1 bridge should call
        // L1CrossDomainMessenger.sendMessage
        vm.expectCall(
            address(l1CrossDomainMessenger),
            abi.encodeCall(ICrossDomainMessenger.sendMessage, (address(l2StandardBridge), message, 60000))
        );

        bytes memory innerMessage = abi.encodeCall(
            ICrossDomainMessenger.relayMessage,
            (nonce, address(l1StandardBridge), address(l2StandardBridge), value, 60000, message)
        );

        uint64 baseGas = l1CrossDomainMessenger.baseGas(message, 60000);
        vm.expectCall(
            address(optimismPortal2),
            abi.encodeCall(
                IOptimismPortal2.depositTransaction,
                (address(l2CrossDomainMessenger), value, baseGas, false, innerMessage)
            )
        );

        bytes memory opaqueData = abi.encodePacked(uint256(value), uint256(value), baseGas, false, innerMessage);

        vm.expectEmit(address(l1StandardBridge));
        emit ETHDepositInitiated(alice, bob, value, hex"dead");

        vm.expectEmit(address(l1StandardBridge));
        emit ETHBridgeInitiated(alice, bob, value, hex"dead");

        // OptimismPortal emits a TransactionDeposited event on `depositTransaction` call
        vm.expectEmit(address(optimismPortal2));
        emit TransactionDeposited(l1MessengerAliased, address(l2CrossDomainMessenger), version, opaqueData);

        // SentMessage event emitted by the CrossDomainMessenger
        vm.expectEmit(address(l1CrossDomainMessenger));
        emit SentMessage(address(l2StandardBridge), address(l1StandardBridge), message, nonce, 60000);

        // SentMessageExtension1 event emitted by the CrossDomainMessenger
        vm.expectEmit(address(l1CrossDomainMessenger));
        emit SentMessageExtension1(address(l1StandardBridge), value);

        // deposit eth to bob
        vm.prank(alice, alice);
    }
}

/// @title L1StandardBridge_Constructor_Test
/// @notice Tests the `constructor` function of the `L1StandardBridge` contract.
contract L1StandardBridge_Constructor_Test is CommonTest {
    /// @notice Test that the constructor sets the correct values.
    function test_constructor_succeeds() external virtual {
        IL1StandardBridge impl = IL1StandardBridge(payable(EIP1967Helper.getImplementation(address(l1StandardBridge))));
        assertEq(address(impl.systemConfig()), address(0));

        // The constructor now uses _disableInitializers, whereas OP Mainnet has these values in
        // storage.
        returnIfForkTest("L1StandardBridge_Initialize_Test: impl storage differs on forked network");
        assertEq(address(impl.MESSENGER()), address(0));
        assertEq(address(impl.messenger()), address(0));
        assertEq(address(impl.OTHER_BRIDGE()), address(0));
        assertEq(address(impl.otherBridge()), address(0));
        assertEq(address(l2StandardBridge), Predeploys.L2_STANDARD_BRIDGE);
    }
}

/// @title L1StandardBridge_Initialize_Test
/// @notice Tests the `initialize` function of the `L1StandardBridge` contract.
contract L1StandardBridge_Initialize_Test is CommonTest {
    /// @notice Test that the initialize function sets the correct values.
    function test_initialize_succeeds() external view {
        assertEq(address(l1StandardBridge.systemConfig()), address(systemConfig));
        assertEq(address(l1StandardBridge.MESSENGER()), address(l1CrossDomainMessenger));
        assertEq(address(l1StandardBridge.messenger()), address(l1CrossDomainMessenger));
        assertEq(address(l1StandardBridge.OTHER_BRIDGE()), Predeploys.L2_STANDARD_BRIDGE);
        assertEq(address(l1StandardBridge.otherBridge()), Predeploys.L2_STANDARD_BRIDGE);
        assertEq(address(l2StandardBridge), Predeploys.L2_STANDARD_BRIDGE);
    }

    /// @notice Verifies initialize reverts with random unauthorized addresses
    /// @param _sender Random address for access control test
    function testFuzz_initialize_notProxyAdminOrProxyAdminOwner_reverts(address _sender) public {
        vm.assume(_sender != address(proxyAdmin) && _sender != proxyAdminOwner);

        StorageSlot memory slot = ForgeArtifacts.getSlot("L1StandardBridge", "_initialized");
        vm.store(address(l1StandardBridge), bytes32(slot.slot), bytes32(0));

        vm.expectRevert(IProxyAdminOwnedBase.ProxyAdminOwnedBase_NotProxyAdminOrProxyAdminOwner.selector);
        vm.prank(_sender);
        l1StandardBridge.initialize(l1CrossDomainMessenger, systemConfig);
    }

    /// @notice Tests that the initializer value is correct. Trivial test for normal initialization
    ///         but confirms that the initValue is not incremented incorrectly if an upgrade
    ///         function is not present.
    function test_initialize_correctInitializerValue_succeeds() public {
        // Get the slot for _initialized.
        StorageSlot memory slot = ForgeArtifacts.getSlot("L1StandardBridge", "_initialized");

        // Get the initializer value.
        bytes32 slotVal = vm.load(address(l1StandardBridge), bytes32(slot.slot));
        uint8 val = uint8(uint256(slotVal) & 0xFF);

        // Assert that the initializer value matches the expected value.
        assertEq(val, l1StandardBridge.initVersion());
    }
}

/// @title L1StandardBridge_Paused_Test
/// @notice Tests the `paused` function of the `L1StandardBridge` contract.
contract L1StandardBridge_Paused_Test is CommonTest {
    /// @notice Sets up the test by pausing the bridge, giving ether to the bridge and mocking the
    ///         calls to the xDomainMessageSender so that it returns the correct value.
    function _setupPausedBridge() internal {
        vm.startPrank(systemConfig.guardian());
        systemConfig.superchainConfig().pause(address(0));
        vm.stopPrank();
        assertTrue(l1StandardBridge.paused());

        vm.deal(address(l1StandardBridge.messenger()), 1 ether);

        vm.mockCall(
            address(l1StandardBridge.messenger()),
            abi.encodeCall(ICrossDomainMessenger.xDomainMessageSender, ()),
            abi.encode(address(l1StandardBridge.otherBridge()))
        );
    }

    /// @notice Verifies that the `paused` accessor returns the same value as the `paused` function
    ///         of the `superchainConfig`.
    function test_paused_succeeds() external view {
        assertEq(l1StandardBridge.paused(), systemConfig.paused());
    }

    /// @notice Ensures that the `paused` function of the bridge contract actually calls the
    ///         `paused` function of the `superchainConfig`.
    function test_paused_callsSuperchainConfig_succeeds() external {
        vm.expectCall(address(systemConfig), abi.encodeCall(ISystemConfig.paused, ()));
        l1StandardBridge.paused();
    }

    /// @notice Checks that the `paused` state of the bridge matches the `paused` state of the
    ///         `superchainConfig` after it's been changed.
    function test_paused_matchesSuperchainConfig_succeeds() external {
        assertFalse(l1StandardBridge.paused());
        assertEq(l1StandardBridge.paused(), systemConfig.paused());

        vm.prank(superchainConfig.guardian());
        superchainConfig.pause(address(0));

        assertTrue(l1StandardBridge.paused());
        assertEq(l1StandardBridge.paused(), systemConfig.paused());
    }

    /// @notice Confirms that the `finalizeBridgeETH` function reverts when the bridge is paused.
    function test_paused_finalizeBridgeETH_reverts() external {
        _setupPausedBridge();

        vm.prank(address(l1StandardBridge.messenger()));
        vm.expectRevert("StandardBridge: paused");
        l1StandardBridge.finalizeBridgeETH{ value: 100 }({
            _from: address(2), _to: address(3), _amount: 100, _extraData: hex""
        });
    }

    /// @notice Confirms that the `finalizeETHWithdrawal` function reverts when the bridge is
    ///         paused.
    function test_paused_finalizeETHWithdrawal_reverts() external {
        _setupPausedBridge();

        vm.prank(address(l1StandardBridge.messenger()));
        vm.expectRevert("StandardBridge: paused");
        l1StandardBridge.finalizeETHWithdrawal{ value: 100 }({
            _from: address(2), _to: address(3), _amount: 100, _extraData: hex""
        });
    }

    /// @notice Confirms that the `finalizeERC20Withdrawal` function reverts when the bridge is
    ///         paused.
    function test_paused_finalizeERC20Withdrawal_reverts() external {
        _setupPausedBridge();

        vm.prank(address(l1StandardBridge.messenger()));
        vm.expectRevert("StandardBridge: paused");
        l1StandardBridge.finalizeERC20Withdrawal({
            _l1Token: address(0),
            _l2Token: address(0),
            _from: address(0),
            _to: address(0),
            _amount: 0,
            _extraData: hex""
        });
    }

    /// @notice Confirms that the `finalizeBridgeERC20` function reverts when the bridge is paused.
    function test_paused_finalizeBridgeERC20_reverts() external {
        _setupPausedBridge();

        vm.prank(address(l1StandardBridge.messenger()));
        vm.expectRevert("StandardBridge: paused");
        l1StandardBridge.finalizeBridgeERC20({
            _localToken: address(0),
            _remoteToken: address(0),
            _from: address(0),
            _to: address(0),
            _amount: 0,
            _extraData: hex""
        });
    }
}

/// @title L1StandardBridge_Receive_Test
/// @notice Tests the `receive` function of the `L1StandardBridge` contract.
contract L1StandardBridge_Receive_Test is CommonTest {
    /// @notice Tests receive bridges ETH successfully.
    function test_receive_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        uint256 portalBalanceBefore = address(optimismPortal2).balance;
        uint256 ethLockboxBalanceBefore = address(ethLockbox).balance;

        // The legacy event must be emitted for backwards compatibility
        vm.expectEmit(address(l1StandardBridge));
        emit ETHDepositInitiated(alice, alice, 100, hex"");

        vm.expectEmit(address(l1StandardBridge));
        emit ETHBridgeInitiated(alice, alice, 100, hex"");

        vm.expectCall(
            address(l1CrossDomainMessenger),
            abi.encodeCall(
                ICrossDomainMessenger.sendMessage,
                (
                    address(l2StandardBridge),
                    abi.encodeCall(StandardBridge.finalizeBridgeETH, (alice, alice, 100, hex"")),
                    200_000
                )
            )
        );

        vm.prank(alice, alice);
        (bool success,) = address(l1StandardBridge).call{ value: 100 }(hex"");
        assertEq(success, true);

        if (isSysFeatureEnabled(Features.ETH_LOCKBOX)) {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore);
            assertEq(address(ethLockbox).balance, ethLockboxBalanceBefore + 100);
        } else {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore + 100);
        }
    }

    /// @notice Verifies receive function reverts when called by contracts
    function test_receive_notEOA_reverts() external {
        vm.etch(alice, hex"ffff");
        vm.deal(alice, 100);
        vm.prank(alice);
        vm.expectRevert(bytes("StandardBridge: function can only be called from an EOA"));
        (bool revertsAsExpected,) = address(l1StandardBridge).call{ value: 100 }(hex"");
        assertTrue(revertsAsExpected, "expectRevert: call did not revert");
    }

    /// @notice Tests that receive reverts when custom gas token is enabled and value is sent.
    function testFuzz_receive_withCustomGasToken_reverts(uint256 _value) external {
        skipIfSysFeatureDisabled(Features.CUSTOM_GAS_TOKEN);

        _value = bound(_value, 1, type(uint128).max);
        vm.deal(alice, _value);

        vm.prank(alice, alice);
        vm.expectRevert(IOptimismPortal2.OptimismPortal_NotAllowedOnCGTMode.selector);

        (bool revertsAsExpected,) = address(l1StandardBridge).call{ value: _value }(hex"");
        assertTrue(revertsAsExpected, "expectRevert: call did not revert");
    }
}

/// @title L1StandardBridge_DepositETH_Test
/// @notice Tests the `depositETH` function of the `L1StandardBridge` contract.
contract L1StandardBridge_DepositETH_Test is L1StandardBridge_TestInit {
    /// @notice Tests that depositing ETH succeeds.
    ///         Emits ETHDepositInitiated and ETHBridgeInitiated events.
    ///         Calls depositTransaction on the OptimismPortal.
    ///         Only EOA can call depositETH.
    ///         ETH ends up in the optimismPortal.
    function test_depositETH_fromEOA_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        _preBridgeETH({ isLegacy: true, value: 500 });
        uint256 portalBalanceBefore = address(optimismPortal2).balance;
        uint256 ethLockboxBalanceBefore = address(ethLockbox).balance;
        l1StandardBridge.depositETH{ value: 500 }(50000, hex"dead");

        if (isSysFeatureEnabled(Features.ETH_LOCKBOX)) {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore);
            assertEq(address(ethLockbox).balance, ethLockboxBalanceBefore + 500);
        } else {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore + 500);
        }
    }

    /// @notice Tests that depositing ETH succeeds for an EOA using 7702 delegation.
    function test_depositETH_fromEOA7702_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        // Set alice to have 7702 code.
        vm.etch(alice, abi.encodePacked(hex"EF0100", address(0)));

        _preBridgeETH({ isLegacy: true, value: 500 });
        uint256 portalBalanceBefore = address(optimismPortal2).balance;
        uint256 ethLockboxBalanceBefore = address(ethLockbox).balance;
        l1StandardBridge.depositETH{ value: 500 }(50000, hex"dead");

        if (isSysFeatureEnabled(Features.ETH_LOCKBOX)) {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore);
            assertEq(address(ethLockbox).balance, ethLockboxBalanceBefore + 500);
        } else {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore + 500);
        }
    }

    /// @notice Tests that depositing ETH reverts if the call is not from an EOA.
    function test_depositETH_notEoa_reverts() external {
        vm.etch(alice, address(L1Token).code);
        vm.expectRevert("StandardBridge: function can only be called from an EOA");
        vm.prank(alice);
        l1StandardBridge.depositETH{ value: 1 }(300, hex"");
    }

    /// @notice Tests that depositETH reverts when custom gas token is enabled and value is sent.
    function testFuzz_depositETH_withCustomGasToken_reverts(uint256 _value, uint32 _minGasLimit) external {
        skipIfSysFeatureDisabled(Features.CUSTOM_GAS_TOKEN);

        _value = bound(_value, 1, type(uint128).max);
        vm.deal(alice, _value);

        vm.prank(alice, alice);
        vm.expectRevert(IOptimismPortal2.OptimismPortal_NotAllowedOnCGTMode.selector);
        l1StandardBridge.depositETH{ value: _value }(_minGasLimit, hex"dead");
    }

    /// @notice Tests that depositETH reverts when custom gas token is enabled for EOA with 7702 delegation.
    function testFuzz_depositETH_fromEOA7702WithCustomGasToken_reverts(uint256 _value, uint32 _minGasLimit) external {
        skipIfSysFeatureDisabled(Features.CUSTOM_GAS_TOKEN);
        _value = bound(_value, 1, type(uint128).max);

        // Set alice to have 7702 code.
        vm.etch(alice, abi.encodePacked(hex"EF0100", address(0)));

        vm.deal(alice, _value);
        vm.prank(alice, alice);
        vm.expectRevert(IOptimismPortal2.OptimismPortal_NotAllowedOnCGTMode.selector);
        l1StandardBridge.depositETH{ value: _value }(_minGasLimit, hex"dead");
    }
}

/// @title L1StandardBridge_DepositETHTo_Test
/// @notice Tests the `depositETHTo` function of the `L1StandardBridge` contract.
contract L1StandardBridge_DepositETHTo_Test is L1StandardBridge_TestInit {
    /// @notice Tests that depositing ETH to a different address succeeds.
    ///         Emits ETHDepositInitiated event.
    ///         Calls depositTransaction on the OptimismPortal.
    ///         EOA or contract can call depositETHTo.
    ///         ETH ends up in the optimismPortal.
    function test_depositETHTo_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        _preBridgeETHTo({ isLegacy: true, value: 600 });
        uint256 portalBalanceBefore = address(optimismPortal2).balance;
        uint256 ethLockboxBalanceBefore = address(ethLockbox).balance;
        l1StandardBridge.depositETHTo{ value: 600 }(bob, 60000, hex"dead");

        if (isSysFeatureEnabled(Features.ETH_LOCKBOX)) {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore);
            assertEq(address(ethLockbox).balance, ethLockboxBalanceBefore + 600);
        } else {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore + 600);
        }
    }

    /// @notice Verifies depositETHTo succeeds with various recipients and amounts
    /// @param _to Random recipient address
    /// @param _amount Random ETH amount to deposit
    function testFuzz_depositETHTo_randomRecipient_succeeds(address _to, uint256 _amount) external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        vm.assume(_to != address(0));
        _amount = bound(_amount, 1, 10 ether);

        vm.deal(alice, _amount);

        uint256 portalBalanceBefore = address(optimismPortal2).balance;
        uint256 ethLockboxBalanceBefore = address(ethLockbox).balance;

        vm.prank(alice);
        l1StandardBridge.depositETHTo{ value: _amount }(_to, 60000, hex"dead");

        if (isSysFeatureEnabled(Features.ETH_LOCKBOX)) {
            assertEq(address(ethLockbox).balance, ethLockboxBalanceBefore + _amount);
        } else {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore + _amount);
        }
    }

    /// @notice Tests that depositETHTo reverts when custom gas token is enabled and value is sent.
    function testFuzz_depositETHTo_withCustomGasToken_reverts(
        address _to,
        uint256 _value,
        uint32 _minGasLimit
    )
        external
    {
        skipIfSysFeatureDisabled(Features.CUSTOM_GAS_TOKEN);
        vm.assume(_to != address(0));
        _value = bound(_value, 1, type(uint128).max);
        vm.deal(alice, _value);
        vm.prank(alice);
        vm.expectRevert(IOptimismPortal2.OptimismPortal_NotAllowedOnCGTMode.selector);
        l1StandardBridge.depositETHTo{ value: _value }(_to, _minGasLimit, hex"dead");
    }
}

/// @title L1StandardBridge_DepositERC20_Test
/// @notice Tests the `depositERC20` function of the `L1StandardBridge` contract.
contract L1StandardBridge_DepositERC20_Test is CommonTest {
    using stdStorage for StdStorage;

    // depositERC20
    // - updates bridge.deposits
    // - emits ERC20DepositInitiated
    // - calls optimismPortal.depositTransaction
    // - only callable by EOA

    /// @notice Tests that depositing ERC20 to the bridge succeeds.
    ///         Bridge deposits are updated.
    ///         Emits ERC20DepositInitiated event.
    ///         Calls depositTransaction on the OptimismPortal.
    ///         Only EOA can call depositERC20.
    function test_depositERC20_succeeds() external {
        uint256 nonce = l1CrossDomainMessenger.messageNonce();
        uint256 version = 0; // Internal constant in the OptimismPortal: DEPOSIT_VERSION
        address l1MessengerAliased = AddressAliasHelper.applyL1ToL2Alias(address(l1CrossDomainMessenger));

        // Deal Alice's ERC20 State
        deal(address(L1Token), alice, 100000, true);
        vm.prank(alice);
        L1Token.approve(address(l1StandardBridge), type(uint256).max);

        // The l1StandardBridge should transfer alice's tokens to itself
        vm.expectCall(address(L1Token), abi.encodeCall(ERC20.transferFrom, (alice, address(l1StandardBridge), 100)));

        bytes memory message = abi.encodeCall(
            StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, alice, 100, hex"")
        );

        // the L1 bridge should call L1CrossDomainMessenger.sendMessage
        vm.expectCall(
            address(l1CrossDomainMessenger),
            abi.encodeCall(ICrossDomainMessenger.sendMessage, (address(l2StandardBridge), message, 10000))
        );

        bytes memory innerMessage = abi.encodeCall(
            ICrossDomainMessenger.relayMessage,
            (nonce, address(l1StandardBridge), address(l2StandardBridge), 0, 10000, message)
        );

        uint64 baseGas = l1CrossDomainMessenger.baseGas(message, 10000);
        vm.expectCall(
            address(optimismPortal2),
            abi.encodeCall(
                IOptimismPortal2.depositTransaction, (address(l2CrossDomainMessenger), 0, baseGas, false, innerMessage)
            )
        );

        bytes memory opaqueData = abi.encodePacked(uint256(0), uint256(0), baseGas, false, innerMessage);

        // Should emit both the bedrock and legacy events
        vm.expectEmit(address(l1StandardBridge));
        emit ERC20DepositInitiated(address(L1Token), address(L2Token), alice, alice, 100, hex"");

        vm.expectEmit(address(l1StandardBridge));
        emit ERC20BridgeInitiated(address(L1Token), address(L2Token), alice, alice, 100, hex"");

        // OptimismPortal emits a TransactionDeposited event on `depositTransaction` call
        vm.expectEmit(address(optimismPortal2));
        emit TransactionDeposited(l1MessengerAliased, address(l2CrossDomainMessenger), version, opaqueData);

        // SentMessage event emitted by the CrossDomainMessenger
        vm.expectEmit(address(l1CrossDomainMessenger));
        emit SentMessage(address(l2StandardBridge), address(l1StandardBridge), message, nonce, 10000);

        // SentMessageExtension1 event emitted by the CrossDomainMessenger
        vm.expectEmit(address(l1CrossDomainMessenger));
        emit SentMessageExtension1(address(l1StandardBridge), 0);

        vm.prank(alice, alice);
        l1StandardBridge.depositERC20(address(L1Token), address(L2Token), 100, 10000, hex"");
        assertEq(l1StandardBridge.deposits(address(L1Token), address(L2Token)), 100);
    }

    /// @notice Tests that depositing an ERC20 to the bridge reverts if the caller is not an EOA.
    function test_depositERC20_notEoa_reverts() external {
        // Turn alice into a contract
        vm.etch(alice, hex"ffff");

        vm.expectRevert("StandardBridge: function can only be called from an EOA");
        vm.prank(alice);
        l1StandardBridge.depositERC20(address(0), address(0), 100, 100, hex"");
    }

    /// @notice Verifies depositERC20 succeeds with various amounts and gas limits
    /// @param _amount Random ERC20 amount to deposit
    /// @param _gasLimit Random gas limit for L2 execution
    function testFuzz_depositERC20_amountAndGas_succeeds(uint256 _amount, uint32 _gasLimit) external {
        _amount = bound(_amount, 1, 1000000);
        _gasLimit = uint32(bound(uint256(_gasLimit), 21000, 10000000));

        deal(address(L1Token), alice, _amount, true);
        vm.prank(alice);
        L1Token.approve(address(l1StandardBridge), _amount);

        vm.prank(alice, alice);
        l1StandardBridge.depositERC20(address(L1Token), address(L2Token), _amount, _gasLimit, hex"");
        assertEq(l1StandardBridge.deposits(address(L1Token), address(L2Token)), _amount);
    }
}

/// @title L1StandardBridge_DepositERC20To_Test
/// @notice Tests the `depositERC20To` function of the `L1StandardBridge` contract.
contract L1StandardBridge_DepositERC20To_Test is CommonTest {
    /// @notice Tests that depositing ERC20 to the bridge succeeds when sent to a different address.
    ///         Bridge deposits are updated.
    ///         Emits ERC20DepositInitiated event.
    ///         Calls depositTransaction on the OptimismPortal.
    ///         Contracts can call depositERC20.
    function test_depositERC20To_succeeds() external {
        uint256 nonce = l1CrossDomainMessenger.messageNonce();
        uint256 version = 0; // Internal constant in the OptimismPortal: DEPOSIT_VERSION
        address l1MessengerAliased = AddressAliasHelper.applyL1ToL2Alias(address(l1CrossDomainMessenger));

        bytes memory message = abi.encodeCall(
            StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, 1000, hex"")
        );

        bytes memory innerMessage = abi.encodeCall(
            ICrossDomainMessenger.relayMessage,
            (nonce, address(l1StandardBridge), address(l2StandardBridge), 0, 10000, message)
        );

        uint64 baseGas = l1CrossDomainMessenger.baseGas(message, 10000);
        bytes memory opaqueData = abi.encodePacked(uint256(0), uint256(0), baseGas, false, innerMessage);

        deal(address(L1Token), alice, 100000, true);

        vm.prank(alice);
        L1Token.approve(address(l1StandardBridge), type(uint256).max);

        // Should emit both the bedrock and legacy events
        vm.expectEmit(address(l1StandardBridge));
        emit ERC20DepositInitiated(address(L1Token), address(L2Token), alice, bob, 1000, hex"");

        vm.expectEmit(address(l1StandardBridge));
        emit ERC20BridgeInitiated(address(L1Token), address(L2Token), alice, bob, 1000, hex"");

        // OptimismPortal emits a TransactionDeposited event on `depositTransaction` call
        vm.expectEmit(address(optimismPortal2));
        emit TransactionDeposited(l1MessengerAliased, address(l2CrossDomainMessenger), version, opaqueData);

        // SentMessage event emitted by the CrossDomainMessenger
        vm.expectEmit(address(l1CrossDomainMessenger));
        emit SentMessage(address(l2StandardBridge), address(l1StandardBridge), message, nonce, 10000);

        // SentMessageExtension1 event emitted by the CrossDomainMessenger
        vm.expectEmit(address(l1CrossDomainMessenger));
        emit SentMessageExtension1(address(l1StandardBridge), 0);

        // the L1 bridge should call L1CrossDomainMessenger.sendMessage
        vm.expectCall(
            address(l1CrossDomainMessenger),
            abi.encodeCall(ICrossDomainMessenger.sendMessage, (address(l2StandardBridge), message, 10000))
        );
        // The L1 XDM should call OptimismPortal.depositTransaction
        vm.expectCall(
            address(optimismPortal2),
            abi.encodeCall(
                IOptimismPortal2.depositTransaction, (address(l2CrossDomainMessenger), 0, baseGas, false, innerMessage)
            )
        );
        vm.expectCall(address(L1Token), abi.encodeCall(ERC20.transferFrom, (alice, address(l1StandardBridge), 1000)));

        vm.prank(alice);
        l1StandardBridge.depositERC20To(address(L1Token), address(L2Token), bob, 1000, 10000, hex"");

        assertEq(l1StandardBridge.deposits(address(L1Token), address(L2Token)), 1000);
    }

    /// @notice Verifies depositERC20To succeeds with zero amount
    function test_depositERC20To_zeroAmount_succeeds() external {
        deal(address(L1Token), alice, 1000, true);
        vm.prank(alice);
        L1Token.approve(address(l1StandardBridge), 0);

        vm.prank(alice);
        l1StandardBridge.depositERC20To(address(L1Token), address(L2Token), bob, 0, 10000, hex"");
        assertEq(l1StandardBridge.deposits(address(L1Token), address(L2Token)), 0);
    }
}

/// @title L1StandardBridge_FinalizeETHWithdrawal_Test
/// @notice Tests the `finalizeETHWithdrawal` function of the `L1StandardBridge` contract.
contract L1StandardBridge_FinalizeETHWithdrawal_Test is CommonTest {
    using stdStorage for StdStorage;

    /// @notice Tests that finalizing an ETH withdrawal succeeds.
    ///         Emits ETHWithdrawalFinalized event.
    ///         Only callable by the L2 bridge.
    function test_finalizeETHWithdrawal_succeeds() external {
        uint256 aliceBalance = alice.balance;

        vm.expectEmit(address(l1StandardBridge));
        emit ETHWithdrawalFinalized(alice, alice, 100, hex"");

        vm.expectEmit(address(l1StandardBridge));
        emit ETHBridgeFinalized(alice, alice, 100, hex"");

        vm.expectCall(alice, hex"");

        vm.mockCall(
            address(l1StandardBridge.messenger()),
            abi.encodeCall(ICrossDomainMessenger.xDomainMessageSender, ()),
            abi.encode(address(l1StandardBridge.OTHER_BRIDGE()))
        );
        // ensure that the messenger has ETH to call with
        vm.deal(address(l1StandardBridge.messenger()), 100);
        vm.prank(address(l1StandardBridge.messenger()));
        l1StandardBridge.finalizeETHWithdrawal{ value: 100 }(alice, alice, 100, hex"");

        assertEq(address(l1StandardBridge.messenger()).balance, 0);
        assertEq(aliceBalance + 100, alice.balance);
    }
}

/// @title L1StandardBridge_FinalizeERC20Withdrawal_Test
/// @notice Tests the `finalizeERC20Withdrawal` function of the `L1StandardBridge` contract.
contract L1StandardBridge_FinalizeERC20Withdrawal_Test is CommonTest {
    using stdStorage for StdStorage;

    /// @notice Tests that finalizing an ERC20 withdrawal succeeds.
    ///         Bridge deposits are updated.
    ///         Emits ERC20WithdrawalFinalized event.
    ///         Only callable by the L2 bridge.
    function test_finalizeERC20Withdrawal_succeeds() external {
        deal(address(L1Token), address(l1StandardBridge), 100, true);

        uint256 slot = stdstore.target(address(l1StandardBridge))
            .sig("deposits(address,address)")
            .with_key(address(L1Token))
            .with_key(address(L2Token))
            .find();

        // Give the L1 bridge some ERC20 tokens
        vm.store(address(l1StandardBridge), bytes32(slot), bytes32(uint256(100)));
        assertEq(l1StandardBridge.deposits(address(L1Token), address(L2Token)), 100);

        vm.expectEmit(address(l1StandardBridge));
        emit ERC20WithdrawalFinalized(address(L1Token), address(L2Token), alice, alice, 100, hex"");

        vm.expectEmit(address(l1StandardBridge));
        emit ERC20BridgeFinalized(address(L1Token), address(L2Token), alice, alice, 100, hex"");

        vm.expectCall(address(L1Token), abi.encodeCall(ERC20.transfer, (alice, 100)));

        vm.mockCall(
            address(l1StandardBridge.messenger()),
            abi.encodeCall(ICrossDomainMessenger.xDomainMessageSender, ()),
            abi.encode(address(l1StandardBridge.OTHER_BRIDGE()))
        );
        vm.prank(address(l1StandardBridge.messenger()));
        l1StandardBridge.finalizeERC20Withdrawal(address(L1Token), address(L2Token), alice, alice, 100, hex"");

        assertEq(L1Token.balanceOf(address(l1StandardBridge)), 0);
        assertEq(L1Token.balanceOf(address(alice)), 100);
    }

    /// @notice Verifies finalizeERC20Withdrawal reverts with unauthorized messenger
    /// @param _caller Random address that is not the messenger
    function testFuzz_finalizeERC20Withdrawal_notMessenger_reverts(address _caller) external {
        vm.assume(_caller != address(l1StandardBridge.messenger()));

        vm.mockCall(
            address(l1StandardBridge.messenger()),
            abi.encodeCall(ICrossDomainMessenger.xDomainMessageSender, ()),
            abi.encode(address(l1StandardBridge.OTHER_BRIDGE()))
        );
        vm.expectRevert("StandardBridge: function can only be called from the other bridge");
        vm.prank(_caller);
        l1StandardBridge.finalizeERC20Withdrawal(address(L1Token), address(L2Token), alice, alice, 100, hex"");
    }

    /// @notice Tests that finalizing an ERC20 withdrawal reverts if the caller is not the L2
    ///         bridge.
    function test_finalizeERC20Withdrawal_notOtherBridge_reverts() external {
        vm.mockCall(
            address(l1StandardBridge.messenger()),
            abi.encodeCall(ICrossDomainMessenger.xDomainMessageSender, ()),
            abi.encode(address(0))
        );
        vm.prank(address(l1StandardBridge.messenger()));
        vm.expectRevert("StandardBridge: function can only be called from the other bridge");
        l1StandardBridge.finalizeERC20Withdrawal(address(L1Token), address(L2Token), alice, alice, 100, hex"");
    }
}

/// @title L1StandardBridge_BridgeHook_TestInit
/// @notice Reusable test initialization for the bridge hook functions of `L1StandardBridge`.
abstract contract L1StandardBridge_BridgeHook_TestInit is CommonTest {
    using stdStorage for StdStorage;

    event ERC20Held(bytes32 indexed id, address indexed l1Token, address indexed l2Token, uint256 amount);
    event ERC20Restored(bytes32 indexed id, address indexed l1Token, address indexed l2Token, uint256 amount);

    bytes32 internal constant ID = keccak256("id");

    address hook;

    function setUp() public override {
        super.setUp();
        hook = makeAddr("hook");
        vm.mockCall(address(optimismPortal2), abi.encodeCall(IOptimismPortal2.bridgeHook, ()), abi.encode(hook));
    }

    /// @notice Escrows `_amount` of `_l1Token` in the bridge for the pair.
    function _escrow(ERC20 _l1Token, address _l2Token, uint256 _amount) internal {
        address bridge = address(l1StandardBridge);
        deal(address(_l1Token), bridge, _l1Token.balanceOf(bridge) + _amount, true);
        stdstore.target(bridge)
            .sig(l1StandardBridge.deposits.selector)
            .with_key(address(_l1Token))
            .with_key(_l2Token)
            .checked_write(l1StandardBridge.deposits(address(_l1Token), _l2Token) + _amount);
    }
}

/// @title L1StandardBridge_HoldERC20_Test
/// @notice Tests the `holdERC20` function of the `L1StandardBridge` contract.
contract L1StandardBridge_HoldERC20_Test is L1StandardBridge_BridgeHook_TestInit {
    /// @notice Tests that a deposit's hold moves the escrowed amount to the hook.
    function testFuzz_holdERC20_deposit_succeeds(bytes32 _id, uint256 _deposits, uint256 _amount) external {
        _amount = bound(_amount, 0, _deposits);
        _escrow(L1Token, address(L2Token), _deposits);

        vm.expectEmit(address(l1StandardBridge));
        emit ERC20Held(_id, address(L1Token), address(L2Token), _amount);

        vm.prank(address(optimismPortal2));
        l1StandardBridge.holdERC20(
            _id,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, _amount, hex"")
            )
        );

        assertEq(L1Token.balanceOf(address(l1StandardBridge)), _deposits - _amount);
        assertEq(L1Token.balanceOf(hook), _amount);
        assertEq(L1Token.balanceOf(bob), 0);
        assertEq(l1StandardBridge.deposits(address(L1Token), address(L2Token)), _deposits - _amount);
        assertEq(uint256(l1StandardBridge.heldTokenKinds(_id)), uint256(BridgeHookTypes.TokenKind.Escrowed));
    }

    /// @notice Tests that a withdrawal's hold moves the escrowed amount to the hook.
    function testFuzz_holdERC20_withdrawal_succeeds(bytes32 _id, uint256 _deposits, uint256 _amount) external {
        _amount = bound(_amount, 0, _deposits);
        _escrow(L1Token, address(L2Token), _deposits);

        vm.expectEmit(address(l1StandardBridge));
        emit ERC20Held(_id, address(L1Token), address(L2Token), _amount);

        vm.prank(address(optimismPortal2));
        l1StandardBridge.holdERC20(
            _id,
            BridgeHookTypes.Direction.Withdrawal,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L1Token), address(L2Token), alice, bob, _amount, hex"")
            )
        );

        assertEq(L1Token.balanceOf(address(l1StandardBridge)), _deposits - _amount);
        assertEq(L1Token.balanceOf(hook), _amount);
        assertEq(L1Token.balanceOf(bob), 0);
        assertEq(l1StandardBridge.deposits(address(L1Token), address(L2Token)), _deposits - _amount);
        assertEq(uint256(l1StandardBridge.heldTokenKinds(_id)), uint256(BridgeHookTypes.TokenKind.Escrowed));
    }

    /// @notice Tests that a hold reverts when the pair's deposits are short, even though the
    ///         bridge holds enough of the token for another pair.
    function testFuzz_holdERC20_shortPair_reverts(uint256 _deposits, uint256 _amount) external {
        _deposits = bound(_deposits, 0, type(uint256).max / 2 - 1);
        _amount = bound(_amount, _deposits + 1, type(uint256).max / 2);
        _escrow(L1Token, address(L2Token), _deposits);
        _escrow(L1Token, address(LegacyL2Token), _amount);

        vm.expectRevert(IL1StandardBridge.L1StandardBridge_InsufficientDeposits.selector);
        vm.prank(address(optimismPortal2));
        l1StandardBridge.holdERC20(
            ID,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, _amount, hex"")
            )
        );
    }

    /// @notice Tests that a token re-entering during the transfer sees the pair's deposits
    ///         already lowered.
    function test_holdERC20_reentrantToken_succeeds() external {
        L1StandardBridge_ReentrantERC20_Harness token =
            new L1StandardBridge_ReentrantERC20_Harness(l1StandardBridge, address(L2Token));
        _escrow(token, address(L2Token), 100);

        vm.prank(address(optimismPortal2));
        l1StandardBridge.holdERC20(
            ID,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(token), alice, bob, 60, hex"")
            )
        );

        assertEq(token.depositsSeen(), 40);
        assertEq(token.balanceOf(hook), 60);
    }

    /// @notice Tests that a hold of an OptimismMintableERC20 moves nothing in either direction and
    ///         records it as native to L2.
    function test_holdERC20_optimismMintableERC20_succeeds() external {
        vm.recordLogs();
        vm.startPrank(address(optimismPortal2));
        l1StandardBridge.holdERC20(
            keccak256("deposit"),
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20,
                (address(NativeL2Token), address(BadL1Token), alice, bob, 100, hex"")
            )
        );
        l1StandardBridge.holdERC20(
            keccak256("withdrawal"),
            BridgeHookTypes.Direction.Withdrawal,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20,
                (address(BadL1Token), address(NativeL2Token), alice, bob, 100, hex"")
            )
        );
        vm.stopPrank();

        assertEq(vm.getRecordedLogs().length, 0);
        assertEq(BadL1Token.balanceOf(hook), 0);
        assertEq(l1StandardBridge.deposits(address(BadL1Token), address(NativeL2Token)), 0);
        assertEq(
            uint256(l1StandardBridge.heldTokenKinds(keccak256("deposit"))), uint256(BridgeHookTypes.TokenKind.Mintable)
        );
        assertEq(
            uint256(l1StandardBridge.heldTokenKinds(keccak256("withdrawal"))),
            uint256(BridgeHookTypes.TokenKind.Mintable)
        );
    }

    /// @notice Tests that a hold reverts when the caller is not the Portal.
    function testFuzz_holdERC20_notPortal_reverts(address _caller) external {
        vm.assume(_caller != address(optimismPortal2));

        vm.expectRevert(IL1StandardBridge.L1StandardBridge_NotPortal.selector);
        vm.prank(_caller);
        l1StandardBridge.holdERC20(
            ID,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, 100, hex"")
            )
        );
    }

    /// @notice Tests that a hold reverts when the Portal has no bridge hook.
    function test_holdERC20_noBridgeHook_reverts() external {
        _escrow(L1Token, address(L2Token), 100);
        vm.mockCall(address(optimismPortal2), abi.encodeCall(IOptimismPortal2.bridgeHook, ()), abi.encode(address(0)));

        vm.expectRevert(IL1StandardBridge.L1StandardBridge_NoBridgeHook.selector);
        vm.prank(address(optimismPortal2));
        l1StandardBridge.holdERC20(
            ID,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, 100, hex"")
            )
        );
    }

    /// @notice Tests that a hold reverts when the message has another selector.
    function testFuzz_holdERC20_wrongSelector_reverts(bytes4 _selector) external {
        vm.assume(_selector != StandardBridge.finalizeBridgeERC20.selector);

        vm.expectRevert(IL1StandardBridge.L1StandardBridge_InvalidTokenTransfer.selector);
        vm.prank(address(optimismPortal2));
        // nosemgrep: sol-style-use-abi-encodecall
        l1StandardBridge.holdERC20(
            ID,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeWithSelector(_selector, address(L2Token), address(L1Token), alice, bob, 100, hex"")
        );
    }

    /// @notice Tests that a hold reverts when the token transfer reverts.
    function test_holdERC20_transferReverts_reverts() external {
        _escrow(L1Token, address(L2Token), 100);
        vm.mockCallRevert(address(L1Token), abi.encodeCall(ERC20.transfer, (hook, 100)), "transfer reverted");

        vm.expectRevert("transfer reverted");
        vm.prank(address(optimismPortal2));
        l1StandardBridge.holdERC20(
            ID,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, 100, hex"")
            )
        );
    }

    /// @notice Tests that a hold reverts when the token transfer returns false.
    function test_holdERC20_transferReturnsFalse_reverts() external {
        _escrow(L1Token, address(L2Token), 100);
        vm.mockCall(address(L1Token), abi.encodeCall(ERC20.transfer, (hook, 100)), abi.encode(false));

        vm.expectRevert("SafeERC20: ERC20 operation did not succeed");
        vm.prank(address(optimismPortal2));
        l1StandardBridge.holdERC20(
            ID,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, 100, hex"")
            )
        );
    }
}

/// @title L1StandardBridge_HeldTokenKinds_Test
/// @notice Tests the `heldTokenKinds` mapping of the `L1StandardBridge` contract.
contract L1StandardBridge_HeldTokenKinds_Test is CommonTest {
    /// @notice Tests that each token kind keeps its stored value. Items held across an upgrade are
    ///         read with these values, so a later version must not renumber them.
    function test_heldTokenKinds_storedValues_succeeds() external pure {
        assertEq(uint256(BridgeHookTypes.TokenKind.None), 0);
        assertEq(uint256(BridgeHookTypes.TokenKind.Escrowed), 1);
        assertEq(uint256(BridgeHookTypes.TokenKind.Mintable), 2);
    }
}

/// @title L1StandardBridge_RestoreERC20_Test
/// @notice Tests the `restoreERC20` function of the `L1StandardBridge` contract.
contract L1StandardBridge_RestoreERC20_Test is L1StandardBridge_BridgeHook_TestInit {
    using stdStorage for StdStorage;

    /// @notice Tests that a deposit's restore pulls the amount from the hook into escrow.
    function testFuzz_restoreERC20_deposit_succeeds(bytes32 _id, uint256 _deposits, uint256 _amount) external {
        _amount = bound(_amount, 0, type(uint256).max - _deposits);
        _escrow(L1Token, address(L2Token), _deposits);
        stdstore.target(address(l1StandardBridge))
            .sig(l1StandardBridge.heldTokenKinds.selector)
            .with_key(_id)
            .checked_write(uint256(BridgeHookTypes.TokenKind.Escrowed));
        deal(address(L1Token), hook, _amount);
        vm.prank(hook);
        L1Token.approve(address(l1StandardBridge), _amount);

        vm.expectEmit(address(l1StandardBridge));
        emit ERC20Restored(_id, address(L1Token), address(L2Token), _amount);

        vm.prank(address(optimismPortal2));
        l1StandardBridge.restoreERC20(
            _id,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, _amount, hex"")
            )
        );

        assertEq(L1Token.balanceOf(address(l1StandardBridge)), _deposits + _amount);
        assertEq(L1Token.balanceOf(hook), 0);
        assertEq(L1Token.balanceOf(bob), 0);
        assertEq(l1StandardBridge.deposits(address(L1Token), address(L2Token)), _deposits + _amount);
        assertEq(uint256(l1StandardBridge.heldTokenKinds(_id)), uint256(BridgeHookTypes.TokenKind.None));
    }

    /// @notice Tests that a withdrawal's restore pulls the amount from the hook into escrow.
    function testFuzz_restoreERC20_withdrawal_succeeds(bytes32 _id, uint256 _deposits, uint256 _amount) external {
        _amount = bound(_amount, 0, type(uint256).max - _deposits);
        _escrow(L1Token, address(L2Token), _deposits);
        stdstore.target(address(l1StandardBridge))
            .sig(l1StandardBridge.heldTokenKinds.selector)
            .with_key(_id)
            .checked_write(uint256(BridgeHookTypes.TokenKind.Escrowed));
        deal(address(L1Token), hook, _amount);
        vm.prank(hook);
        L1Token.approve(address(l1StandardBridge), _amount);

        vm.expectEmit(address(l1StandardBridge));
        emit ERC20Restored(_id, address(L1Token), address(L2Token), _amount);

        vm.prank(address(optimismPortal2));
        l1StandardBridge.restoreERC20(
            _id,
            BridgeHookTypes.Direction.Withdrawal,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L1Token), address(L2Token), alice, bob, _amount, hex"")
            )
        );

        assertEq(L1Token.balanceOf(address(l1StandardBridge)), _deposits + _amount);
        assertEq(L1Token.balanceOf(hook), 0);
        assertEq(L1Token.balanceOf(bob), 0);
        assertEq(l1StandardBridge.deposits(address(L1Token), address(L2Token)), _deposits + _amount);
        assertEq(uint256(l1StandardBridge.heldTokenKinds(_id)), uint256(BridgeHookTypes.TokenKind.None));
    }

    /// @notice Tests that a hold followed by its restore returns the balances and deposits to
    ///         where they started.
    function testFuzz_restoreERC20_afterHold_succeeds(bytes32 _id, uint256 _amount, bool _withdrawal) external {
        _escrow(L1Token, address(L2Token), _amount);
        BridgeHookTypes.Direction direction =
            _withdrawal ? BridgeHookTypes.Direction.Withdrawal : BridgeHookTypes.Direction.Deposit;
        bytes memory message = _withdrawal
            ? abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L1Token), address(L2Token), alice, bob, _amount, hex"")
            )
            : abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, _amount, hex"")
            );

        vm.prank(address(optimismPortal2));
        l1StandardBridge.holdERC20(_id, direction, message);
        vm.prank(hook);
        L1Token.approve(address(l1StandardBridge), _amount);
        vm.prank(address(optimismPortal2));
        l1StandardBridge.restoreERC20(_id, direction, message);

        assertEq(L1Token.balanceOf(address(l1StandardBridge)), _amount);
        assertEq(L1Token.balanceOf(hook), 0);
        assertEq(l1StandardBridge.deposits(address(L1Token), address(L2Token)), _amount);
    }

    /// @notice Tests that restoring one of two holds of the same message leaves the other held.
    function testFuzz_restoreERC20_otherIdHeld_succeeds(bytes32 _id, bytes32 _otherId, uint256 _amount) external {
        vm.assume(_id != _otherId);
        _amount = bound(_amount, 0, type(uint256).max / 2);
        _escrow(L1Token, address(L2Token), 2 * _amount);
        bytes memory message = abi.encodeCall(
            StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, _amount, hex"")
        );

        vm.startPrank(address(optimismPortal2));
        l1StandardBridge.holdERC20(_id, BridgeHookTypes.Direction.Deposit, message);
        l1StandardBridge.holdERC20(_otherId, BridgeHookTypes.Direction.Deposit, message);
        vm.stopPrank();
        vm.prank(hook);
        L1Token.approve(address(l1StandardBridge), 2 * _amount);

        vm.prank(address(optimismPortal2));
        l1StandardBridge.restoreERC20(_id, BridgeHookTypes.Direction.Deposit, message);

        assertEq(uint256(l1StandardBridge.heldTokenKinds(_otherId)), uint256(BridgeHookTypes.TokenKind.Escrowed));
        assertEq(L1Token.balanceOf(hook), _amount);
        assertEq(l1StandardBridge.deposits(address(L1Token), address(L2Token)), _amount);

        vm.prank(address(optimismPortal2));
        l1StandardBridge.restoreERC20(_otherId, BridgeHookTypes.Direction.Deposit, message);

        assertEq(L1Token.balanceOf(hook), 0);
        assertEq(l1StandardBridge.deposits(address(L1Token), address(L2Token)), 2 * _amount);
    }

    /// @notice Tests that a restore uses the token kind recorded at hold, not the current one.
    function test_restoreERC20_noLongerMintable_succeeds() external {
        bytes memory message = abi.encodeCall(
            StandardBridge.finalizeBridgeERC20, (address(NativeL2Token), address(BadL1Token), alice, bob, 100, hex"")
        );
        vm.prank(address(optimismPortal2));
        l1StandardBridge.holdERC20(ID, BridgeHookTypes.Direction.Deposit, message);

        vm.mockCall(
            address(BadL1Token),
            abi.encodeCall(IERC165.supportsInterface, (type(IERC165).interfaceId)),
            abi.encode(false)
        );

        vm.recordLogs();
        vm.prank(address(optimismPortal2));
        l1StandardBridge.restoreERC20(ID, BridgeHookTypes.Direction.Deposit, message);

        assertEq(vm.getRecordedLogs().length, 0);
        assertEq(l1StandardBridge.deposits(address(BadL1Token), address(NativeL2Token)), 0);
        assertEq(uint256(l1StandardBridge.heldTokenKinds(ID)), uint256(BridgeHookTypes.TokenKind.None));
    }

    /// @notice Tests that a token re-entering during the pull sees the pair's deposits not yet
    ///         raised and the item's recorded kind already deleted.
    function test_restoreERC20_reentrantToken_succeeds() external {
        L1StandardBridge_ReentrantERC20_Harness token =
            new L1StandardBridge_ReentrantERC20_Harness(l1StandardBridge, address(L2Token));
        _escrow(token, address(L2Token), 40);
        token.setWatchedId(ID);
        stdstore.target(address(l1StandardBridge))
            .sig(l1StandardBridge.heldTokenKinds.selector)
            .with_key(ID)
            .checked_write(uint256(BridgeHookTypes.TokenKind.Escrowed));
        deal(address(token), hook, 60);
        vm.prank(hook);
        token.approve(address(l1StandardBridge), 60);

        vm.prank(address(optimismPortal2));
        l1StandardBridge.restoreERC20(
            ID,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(token), alice, bob, 60, hex"")
            )
        );

        assertEq(token.depositsSeen(), 40);
        assertEq(uint256(token.kindSeen()), uint256(BridgeHookTypes.TokenKind.None));
        assertEq(l1StandardBridge.deposits(address(token), address(L2Token)), 100);
    }

    /// @notice Tests that a restore of an OptimismMintableERC20 moves nothing in either direction
    ///         and clears the record.
    function test_restoreERC20_optimismMintableERC20_succeeds() external {
        stdstore.target(address(l1StandardBridge))
            .sig(l1StandardBridge.heldTokenKinds.selector)
            .with_key(keccak256("deposit"))
            .checked_write(uint256(BridgeHookTypes.TokenKind.Mintable));
        stdstore.target(address(l1StandardBridge))
            .sig(l1StandardBridge.heldTokenKinds.selector)
            .with_key(keccak256("withdrawal"))
            .checked_write(uint256(BridgeHookTypes.TokenKind.Mintable));

        vm.recordLogs();
        vm.startPrank(address(optimismPortal2));
        l1StandardBridge.restoreERC20(
            keccak256("deposit"),
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20,
                (address(NativeL2Token), address(BadL1Token), alice, bob, 100, hex"")
            )
        );
        l1StandardBridge.restoreERC20(
            keccak256("withdrawal"),
            BridgeHookTypes.Direction.Withdrawal,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20,
                (address(BadL1Token), address(NativeL2Token), alice, bob, 100, hex"")
            )
        );
        vm.stopPrank();

        assertEq(vm.getRecordedLogs().length, 0);
        assertEq(BadL1Token.balanceOf(address(l1StandardBridge)), 0);
        assertEq(l1StandardBridge.deposits(address(BadL1Token), address(NativeL2Token)), 0);
        assertEq(
            uint256(l1StandardBridge.heldTokenKinds(keccak256("deposit"))), uint256(BridgeHookTypes.TokenKind.None)
        );
        assertEq(
            uint256(l1StandardBridge.heldTokenKinds(keccak256("withdrawal"))), uint256(BridgeHookTypes.TokenKind.None)
        );
    }

    /// @notice Tests that a restore reverts when no hold is recorded for the item.
    function testFuzz_restoreERC20_notHeld_reverts(bytes32 _id) external {
        vm.expectRevert(IL1StandardBridge.L1StandardBridge_TransferNotHeld.selector);
        vm.prank(address(optimismPortal2));
        l1StandardBridge.restoreERC20(
            _id,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, 100, hex"")
            )
        );
    }

    /// @notice Tests that a restore reverts when the caller is not the Portal.
    function testFuzz_restoreERC20_notPortal_reverts(address _caller) external {
        vm.assume(_caller != address(optimismPortal2));

        vm.expectRevert(IL1StandardBridge.L1StandardBridge_NotPortal.selector);
        vm.prank(_caller);
        l1StandardBridge.restoreERC20(
            ID,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, 100, hex"")
            )
        );
    }

    /// @notice Tests that a restore reverts when the Portal has no bridge hook.
    function test_restoreERC20_noBridgeHook_reverts() external {
        vm.mockCall(address(optimismPortal2), abi.encodeCall(IOptimismPortal2.bridgeHook, ()), abi.encode(address(0)));

        vm.expectRevert(IL1StandardBridge.L1StandardBridge_NoBridgeHook.selector);
        vm.prank(address(optimismPortal2));
        l1StandardBridge.restoreERC20(
            ID,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, 100, hex"")
            )
        );
    }

    /// @notice Tests that a restore reverts when the message has another selector.
    function testFuzz_restoreERC20_wrongSelector_reverts(bytes4 _selector) external {
        vm.assume(_selector != StandardBridge.finalizeBridgeERC20.selector);

        vm.expectRevert(IL1StandardBridge.L1StandardBridge_InvalidTokenTransfer.selector);
        vm.prank(address(optimismPortal2));
        // nosemgrep: sol-style-use-abi-encodecall
        l1StandardBridge.restoreERC20(
            ID,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeWithSelector(_selector, address(L2Token), address(L1Token), alice, bob, 100, hex"")
        );
    }

    /// @notice Tests that a restore reverts when the hook's allowance is short.
    function test_restoreERC20_shortAllowance_reverts() external {
        stdstore.target(address(l1StandardBridge))
            .sig(l1StandardBridge.heldTokenKinds.selector)
            .with_key(ID)
            .checked_write(uint256(BridgeHookTypes.TokenKind.Escrowed));
        deal(address(L1Token), hook, 100);
        vm.prank(hook);
        L1Token.approve(address(l1StandardBridge), 99);

        vm.expectRevert("ERC20: insufficient allowance");
        vm.prank(address(optimismPortal2));
        l1StandardBridge.restoreERC20(
            ID,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, 100, hex"")
            )
        );
    }

    /// @notice Tests that a restore reverts when the token transferFrom returns false.
    function test_restoreERC20_transferFromReturnsFalse_reverts() external {
        stdstore.target(address(l1StandardBridge))
            .sig(l1StandardBridge.heldTokenKinds.selector)
            .with_key(ID)
            .checked_write(uint256(BridgeHookTypes.TokenKind.Escrowed));
        vm.mockCall(
            address(L1Token),
            abi.encodeCall(ERC20.transferFrom, (hook, address(l1StandardBridge), 100)),
            abi.encode(false)
        );

        vm.expectRevert("SafeERC20: ERC20 operation did not succeed");
        vm.prank(address(optimismPortal2));
        l1StandardBridge.restoreERC20(
            ID,
            BridgeHookTypes.Direction.Deposit,
            abi.encodeCall(
                StandardBridge.finalizeBridgeERC20, (address(L2Token), address(L1Token), alice, bob, 100, hex"")
            )
        );
    }
}

/// @title L1StandardBridge_Uncategorized_Test
/// @notice General tests that are not testing any function directly of the `L1StandardBridge`
///         contract or are testing multiple functions.
contract L1StandardBridge_Uncategorized_Test is L1StandardBridge_TestInit {
    /// @notice Test that the accessors return the correct initialized values.
    function test_getters_succeeds() external view {
        assert(l1StandardBridge.l2TokenBridge() == address(l2StandardBridge));
        assert(address(l1StandardBridge.OTHER_BRIDGE()) == address(l2StandardBridge));
        assert(address(l1StandardBridge.messenger()) == address(l1CrossDomainMessenger));
        assert(address(l1StandardBridge.MESSENGER()) == address(l1CrossDomainMessenger));
        assert(l1StandardBridge.systemConfig() == systemConfig);
        assert(l1StandardBridge.superchainConfig() == systemConfig.superchainConfig());
    }

    /// @notice Tests that bridging ETH succeeds.
    ///         Emits ETHDepositInitiated and ETHBridgeInitiated events.
    ///         Calls depositTransaction on the OptimismPortal.
    ///         Only EOA can call bridgeETH.
    ///         ETH ends up in the optimismPortal.
    function test_bridgeETH_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        _preBridgeETH({ isLegacy: false, value: 500 });
        uint256 portalBalanceBefore = address(optimismPortal2).balance;
        uint256 ethLockboxBalanceBefore = address(ethLockbox).balance;
        l1StandardBridge.bridgeETH{ value: 500 }(50000, hex"dead");

        if (isSysFeatureEnabled(Features.ETH_LOCKBOX)) {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore);
            assertEq(address(ethLockbox).balance, ethLockboxBalanceBefore + 500);
        } else {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore + 500);
        }
    }

    /// @notice Tests that bridging ETH to a different address succeeds.
    ///         Emits ETHDepositInitiated and ETHBridgeInitiated events.
    ///         Calls depositTransaction on the OptimismPortal.
    ///         Only EOA can call bridgeETHTo.
    ///         ETH ends up in the optimismPortal.
    function test_bridgeETHTo_succeeds() external {
        skipIfSysFeatureEnabled(Features.CUSTOM_GAS_TOKEN);
        _preBridgeETHTo({ isLegacy: false, value: 600 });
        uint256 portalBalanceBefore = address(optimismPortal2).balance;
        uint256 ethLockboxBalanceBefore = address(ethLockbox).balance;
        l1StandardBridge.bridgeETHTo{ value: 600 }(bob, 60000, hex"dead");

        if (isSysFeatureEnabled(Features.ETH_LOCKBOX)) {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore);
            assertEq(address(ethLockbox).balance, ethLockboxBalanceBefore + 600);
        } else {
            assertEq(address(optimismPortal2).balance, portalBalanceBefore + 600);
        }
    }

    /// @notice Tests that finalizing bridged ETH succeeds.
    function test_finalizeBridgeETH_succeeds() external {
        address messenger = address(l1StandardBridge.messenger());
        vm.mockCall(
            messenger,
            abi.encodeCall(ICrossDomainMessenger.xDomainMessageSender, ()),
            abi.encode(address(l1StandardBridge.OTHER_BRIDGE()))
        );
        vm.deal(messenger, 100);
        vm.prank(messenger);

        vm.expectEmit(address(l1StandardBridge));
        emit ETHBridgeFinalized(alice, alice, 100, hex"");

        l1StandardBridge.finalizeBridgeETH{ value: 100 }(alice, alice, 100, hex"");
    }

    /// @notice Tests that finalizing bridged ETH reverts if the amount is incorrect.
    function test_finalizeBridgeETH_incorrectValue_reverts() external {
        address messenger = address(l1StandardBridge.messenger());
        vm.mockCall(
            messenger,
            abi.encodeCall(ICrossDomainMessenger.xDomainMessageSender, ()),
            abi.encode(address(l1StandardBridge.OTHER_BRIDGE()))
        );
        vm.deal(messenger, 100);
        vm.prank(messenger);
        vm.expectRevert("StandardBridge: amount sent does not match amount required");
        l1StandardBridge.finalizeBridgeETH{ value: 50 }(alice, alice, 100, hex"");
    }

    /// @notice Tests that finalizing bridged ETH reverts if the destination is the L1 bridge.
    function test_finalizeBridgeETH_sendToSelf_reverts() external {
        address messenger = address(l1StandardBridge.messenger());
        vm.mockCall(
            messenger,
            abi.encodeCall(ICrossDomainMessenger.xDomainMessageSender, ()),
            abi.encode(address(l1StandardBridge.OTHER_BRIDGE()))
        );
        vm.deal(messenger, 100);
        vm.prank(messenger);
        vm.expectRevert("StandardBridge: cannot send to self");
        l1StandardBridge.finalizeBridgeETH{ value: 100 }(alice, address(l1StandardBridge), 100, hex"");
    }

    /// @notice Tests that finalizing bridged ETH reverts if the destination is the messenger.
    function test_finalizeBridgeETH_sendToMessenger_reverts() external {
        address messenger = address(l1StandardBridge.messenger());
        vm.mockCall(
            messenger,
            abi.encodeCall(ICrossDomainMessenger.xDomainMessageSender, ()),
            abi.encode(address(l1StandardBridge.OTHER_BRIDGE()))
        );
        vm.deal(messenger, 100);
        vm.prank(messenger);
        vm.expectRevert("StandardBridge: cannot send to messenger");
        l1StandardBridge.finalizeBridgeETH{ value: 100 }(alice, messenger, 100, hex"");
    }

    /// @notice Tests that bridgeETH reverts when custom gas token is enabled and value is sent.
    function testFuzz_bridgeETH_withCustomGasToken_reverts(uint256 _value, uint32 _minGasLimit) external {
        skipIfSysFeatureDisabled(Features.CUSTOM_GAS_TOKEN);

        _value = bound(_value, 1, type(uint128).max);
        vm.deal(alice, _value);

        vm.prank(alice, alice);
        vm.expectRevert(IOptimismPortal2.OptimismPortal_NotAllowedOnCGTMode.selector);
        l1StandardBridge.bridgeETH{ value: _value }(_minGasLimit, hex"dead");
    }

    /// @notice Tests that bridgeETHTo reverts when custom gas token is enabled and value is sent.
    function testFuzz_bridgeETHTo_withCustomGasToken_reverts(
        address _to,
        uint256 _value,
        uint32 _minGasLimit
    )
        external
    {
        skipIfSysFeatureDisabled(Features.CUSTOM_GAS_TOKEN);

        vm.assume(_to != address(0));
        _value = bound(_value, 1, type(uint128).max);
        vm.deal(alice, _value);

        vm.prank(alice);
        vm.expectRevert(IOptimismPortal2.OptimismPortal_NotAllowedOnCGTMode.selector);
        l1StandardBridge.bridgeETHTo{ value: _value }(_to, _minGasLimit, hex"dead");
    }
}
