// SPDX-License-Identifier: MIT
pragma solidity 0.8.15;

// Testing
import { VmSafe } from "forge-std/Vm.sol";
import { Test } from "test/setup/Test.sol";

// Scripts
import { DeployUtils } from "scripts/libraries/DeployUtils.sol";

// Libraries
import { BridgeHookHashing } from "src/libraries/BridgeHookHashing.sol";
import { BridgeHookTypes } from "src/libraries/BridgeHookTypes.sol";
import { Predeploys } from "src/libraries/Predeploys.sol";

// Interfaces
import { IComplianceModule } from "interfaces/compliance/IComplianceModule.sol";
import { IPolicy } from "interfaces/compliance/IPolicy.sol";
import { IVisionPolicyV1 } from "interfaces/compliance/IVisionPolicyV1.sol";

/// @title VisionPolicyV1_TestInit
/// @notice Deploys the policy with mocked module and Portal calls.
abstract contract VisionPolicyV1_TestInit is Test {
    event AllowlistUpdated(address indexed account, bool allowlisted);
    event DenylistUpdated(address indexed account, bool denylisted);
    event VerdictWriterSet(address indexed previousVerdictWriter, address indexed newVerdictWriter);
    event MaxVerdictValiditySet(uint64 maxVerdictValidity);
    event HoldDelaySet(uint64 holdDelay);
    event CompletionFailed(bytes32 indexed id);
    event OwnershipTransferStarted(address indexed previousOwner, address indexed newOwner);
    event OwnershipTransferred(address indexed previousOwner, address indexed newOwner);

    /// @notice Fixed expected limits. These tests must detect changes to the policy's caps.
    uint64 internal constant MAX_VERDICT_VALIDITY_CAP = 5 days;
    uint64 internal constant HOLD_DELAY_CAP = 12 hours;

    /// @notice Fixed expected gas caps. These tests must detect changes to them.
    uint256 internal constant DEPOSIT_COMPLETION_GAS = 750_000;
    uint256 internal constant WITHDRAWAL_COMPLETION_GAS = 750_000;
    uint256 internal constant COMPLETION_GAS_PER_BYTE = 32;
    uint256 internal constant NEW_ACCOUNT_STATE_GAS = 183_600;
    uint256 internal constant BATCH_RESERVE_GAS = 50_000;
    uint256 internal constant BATCH_ITEM_GAS = 5_000;

    address internal module = makeAddr("module");
    address internal owner = makeAddr("owner");
    address internal verdictWriter = makeAddr("verdictWriter");
    address internal allowlistedSender = makeAddr("allowlistedSender");
    address internal deniedParty = makeAddr("deniedParty");
    address internal sender = makeAddr("sender");
    address internal recipient = makeAddr("recipient");

    IVisionPolicyV1 internal policy;

    function setUp() public virtual {
        // Move the block number away from the timestamp so tests catch one used in place of the
        // other. The timestamp stays at 1, so `block.timestamp - 1` still tests a zero expiry.
        vm.roll(1_000_000);

        // Lets void module calls succeed without a mock.
        vm.etch(module, hex"00");

        address[] memory allowlist = new address[](1);
        allowlist[0] = allowlistedSender;
        address[] memory denylist = new address[](1);
        denylist[0] = deniedParty;

        policy = IVisionPolicyV1(
            DeployUtils.create1({
                _name: "VisionPolicyV1",
                _args: DeployUtils.encodeConstructor(
                    abi.encodeCall(
                        IVisionPolicyV1.__constructor__,
                        (IComplianceModule(module), owner, verdictWriter, 3 days, 1 hours, allowlist, denylist)
                    )
                )
            })
        );
    }

    /// @notice Returns a held ETH item in the given direction.
    function _item(
        BridgeHookTypes.Direction _direction,
        uint256 _nonce
    )
        internal
        view
        returns (BridgeHookTypes.Item memory)
    {
        return BridgeHookTypes.Item({
            direction: _direction,
            asset: BridgeHookTypes.Asset.ETH,
            from: sender,
            aliased: false,
            to: recipient,
            ethAmount: 1 ether,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"",
            nonce: _nonce
        });
    }

    /// @notice Returns the gas a withdrawal needs above the Portal to give its target the gas limit.
    function _scaled(uint256 _gasLimit) internal pure returns (uint256) {
        return _gasLimit * 64 ** 4 / 63 ** 4;
    }
}

/// @title VisionPolicyV1_Constructor_Test
/// @notice Tests the constructor of the `VisionPolicyV1` contract.
contract VisionPolicyV1_Constructor_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that the constructor sets the state and emits the setters' events.
    function test_constructor_succeeds() external {
        address[] memory allowlist = new address[](2);
        allowlist[0] = allowlistedSender;
        allowlist[1] = sender;
        address[] memory denylist = new address[](2);
        denylist[0] = deniedParty;
        denylist[1] = recipient;
        address expected = vm.computeCreateAddress(address(this), vm.getNonce(address(this)));

        vm.expectEmit(expected);
        emit OwnershipTransferred(address(0), owner);
        vm.expectEmit(expected);
        emit VerdictWriterSet(address(0), verdictWriter);
        vm.expectEmit(expected);
        emit MaxVerdictValiditySet(3 days);
        vm.expectEmit(expected);
        emit HoldDelaySet(1 hours);
        vm.expectEmit(expected);
        emit AllowlistUpdated(allowlistedSender, true);
        vm.expectEmit(expected);
        emit AllowlistUpdated(sender, true);
        vm.expectEmit(expected);
        emit DenylistUpdated(deniedParty, true);
        vm.expectEmit(expected);
        emit DenylistUpdated(recipient, true);

        IVisionPolicyV1 deployed = IVisionPolicyV1(
            DeployUtils.create1({
                _name: "VisionPolicyV1",
                _args: DeployUtils.encodeConstructor(
                    abi.encodeCall(
                        IVisionPolicyV1.__constructor__,
                        (IComplianceModule(module), owner, verdictWriter, 3 days, 1 hours, allowlist, denylist)
                    )
                )
            })
        );

        assertEq(address(deployed), expected);
        assertEq(deployed.module(), module);
        assertEq(deployed.startBlock(), block.number);
        assertEq(deployed.owner(), owner);
        assertEq(deployed.verdictWriter(), verdictWriter);
        assertEq(deployed.maxVerdictValidity(), 3 days);
        assertEq(deployed.holdDelay(), 1 hours);
        assertTrue(deployed.allowlisted(allowlistedSender), "allowlistedSender");
        assertTrue(deployed.allowlisted(sender), "sender");
        assertTrue(deployed.denylisted(deniedParty), "deniedParty");
        assertTrue(deployed.denylisted(recipient), "recipient");
    }

    /// @notice Tests that the constructor reverts for a zero module, owner or verdict writer.
    function test_constructor_zeroAddress_reverts() external {
        address[3][3] memory args =
            [[address(0), owner, verdictWriter], [module, address(0), verdictWriter], [module, owner, address(0)]];
        bytes[3] memory errors = [
            abi.encodePacked(IVisionPolicyV1.VisionPolicyV1_ZeroAddress.selector),
            bytes.concat(IVisionPolicyV1.OwnableInvalidOwner.selector, abi.encode(address(0))),
            abi.encodePacked(IVisionPolicyV1.VisionPolicyV1_ZeroAddress.selector)
        ];
        for (uint256 i; i < args.length; i++) {
            vm.expectRevert(errors[i]);
            DeployUtils.create1({
                _name: "VisionPolicyV1",
                _args: DeployUtils.encodeConstructor(
                    abi.encodeCall(
                        IVisionPolicyV1.__constructor__,
                        (
                            IComplianceModule(args[i][0]),
                            args[i][1],
                            args[i][2],
                            3 days,
                            1 hours,
                            new address[](0),
                            new address[](0)
                        )
                    )
                )
            });
        }
    }

    /// @notice Tests that the constructor applies the setters' bounds to the parameters.
    function test_constructor_parameterOutOfBounds_reverts() external {
        uint64[2][2] memory args =
            [[MAX_VERDICT_VALIDITY_CAP + 1, uint64(1 hours)], [uint64(3 days), HOLD_DELAY_CAP + 1]];
        for (uint256 i; i < args.length; i++) {
            vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_OutOfBounds.selector);
            DeployUtils.create1({
                _name: "VisionPolicyV1",
                _args: DeployUtils.encodeConstructor(
                    abi.encodeCall(
                        IVisionPolicyV1.__constructor__,
                        (
                            IComplianceModule(module),
                            owner,
                            verdictWriter,
                            args[i][0],
                            args[i][1],
                            new address[](0),
                            new address[](0)
                        )
                    )
                )
            });
        }
    }
}

/// @title VisionPolicyV1_StartBlock_Test
/// @notice Tests the `startBlock` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_StartBlock_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that startBlock returns the block the policy was deployed in when read in a
    ///         later block.
    function testFuzz_startBlock_deploymentBlock_succeeds(uint256 _blockNumber, uint256 _blocksLater) external {
        _blockNumber = bound(_blockNumber, 0, type(uint64).max);
        _blocksLater = bound(_blocksLater, 1, type(uint32).max);
        vm.roll(_blockNumber);

        IVisionPolicyV1 deployed = IVisionPolicyV1(
            DeployUtils.create1({
                _name: "VisionPolicyV1",
                _args: DeployUtils.encodeConstructor(
                    abi.encodeCall(
                        IVisionPolicyV1.__constructor__,
                        (
                            IComplianceModule(module),
                            owner,
                            verdictWriter,
                            3 days,
                            1 hours,
                            new address[](0),
                            new address[](0)
                        )
                    )
                )
            })
        );

        vm.roll(_blockNumber + _blocksLater);
        assertEq(deployed.startBlock(), _blockNumber);
    }

    /// @notice Tests that startBlock does not change in later blocks or after owner calls.
    function test_startBlock_laterCalls_succeeds() external {
        uint256 deploymentBlock = block.number;
        assertEq(policy.startBlock(), deploymentBlock);

        vm.roll(deploymentBlock + 100);
        address[] memory accounts = new address[](1);
        accounts[0] = sender;
        vm.startPrank(owner);
        policy.addToAllowlist(accounts);
        policy.setHoldDelay(0);
        vm.stopPrank();

        assertEq(policy.startBlock(), deploymentBlock);
    }
}

/// @title VisionPolicyV1_RenounceOwnership_Test
/// @notice Tests the `renounceOwnership` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_RenounceOwnership_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that renounceOwnership reverts for the owner.
    function test_renounceOwnership_owner_reverts() external {
        vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_OwnershipNotRenounceable.selector);
        vm.prank(owner);
        policy.renounceOwnership();
    }
}

/// @title VisionPolicyV1_TransferOwnership_Test
/// @notice Tests the `transferOwnership` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_TransferOwnership_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that the owner role moves to the new owner only when it accepts.
    function test_transferOwnership_succeeds() external {
        address newOwner = makeAddr("newOwner");

        vm.expectEmit(address(policy));
        emit OwnershipTransferStarted(owner, newOwner);
        vm.prank(owner);
        policy.transferOwnership(newOwner);

        assertEq(policy.owner(), owner);
        assertEq(policy.pendingOwner(), newOwner);
        vm.expectRevert(bytes.concat(IVisionPolicyV1.OwnableUnauthorizedAccount.selector, abi.encode(newOwner)));
        vm.prank(newOwner);
        policy.setHoldDelay(0);

        vm.expectEmit(address(policy));
        emit OwnershipTransferred(owner, newOwner);
        vm.prank(newOwner);
        policy.acceptOwnership();

        assertEq(policy.owner(), newOwner);
        vm.prank(newOwner);
        policy.setHoldDelay(0);
        assertEq(policy.holdDelay(), 0);
        vm.expectRevert(bytes.concat(IVisionPolicyV1.OwnableUnauthorizedAccount.selector, abi.encode(owner)));
        vm.prank(owner);
        policy.setHoldDelay(0);
    }
}

/// @title VisionPolicyV1_ScreenDeposit_Test
/// @notice Tests the `screenDeposit` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_ScreenDeposit_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that a caller other than the module causes Unauthorized.
    function testFuzz_screenDeposit_notModule_reverts(address _caller) external {
        vm.assume(_caller != module);
        BridgeHookTypes.Item memory item;

        vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_Unauthorized.selector);
        vm.prank(_caller);
        policy.screenDeposit(item, IPolicy.Parties(address(0), address(0)));
    }

    /// @notice Tests that a deny list entry takes priority over an allowlisted sender.
    function test_screenDeposit_deniedParty_succeeds() external {
        BridgeHookTypes.Item memory item;
        address[] memory allowlist = new address[](1);
        allowlist[0] = deniedParty;
        vm.prank(owner);
        policy.addToAllowlist(allowlist);

        IPolicy.Parties memory deniedSender;
        deniedSender.sender = deniedParty;
        deniedSender.recipient = recipient;
        IPolicy.Parties memory deniedRecipient;
        deniedRecipient.sender = allowlistedSender;
        deniedRecipient.recipient = deniedParty;

        vm.startPrank(module);
        assertFalse(policy.screenDeposit(item, deniedSender), "denied sender");
        assertFalse(policy.screenDeposit(item, deniedRecipient), "denied recipient");
    }

    /// @notice Tests that an allowlisted sender gives true.
    function test_screenDeposit_allowlistedSender_succeeds() external {
        BridgeHookTypes.Item memory item;
        IPolicy.Parties memory parties;
        parties.sender = allowlistedSender;
        parties.recipient = recipient;

        vm.prank(module);
        assertTrue(policy.screenDeposit(item, parties));
    }

    /// @notice Tests that a sender off the allowlist gives false, also with an allowlisted
    ///         recipient.
    function test_screenDeposit_notAllowlisted_succeeds() external {
        BridgeHookTypes.Item memory item;
        IPolicy.Parties memory unlisted;
        unlisted.sender = sender;
        unlisted.recipient = recipient;
        IPolicy.Parties memory allowlistedRecipient;
        allowlistedRecipient.sender = sender;
        allowlistedRecipient.recipient = allowlistedSender;

        vm.startPrank(module);
        assertFalse(policy.screenDeposit(item, unlisted), "unlisted");
        assertFalse(policy.screenDeposit(item, allowlistedRecipient), "allowlisted recipient");
    }

    /// @notice Tests that the Fee Vault exemption does not apply to deposits.
    function test_screenDeposit_feeVault_succeeds() external {
        BridgeHookTypes.Item memory item;
        address[4] memory vaults = [
            Predeploys.SEQUENCER_FEE_WALLET,
            Predeploys.BASE_FEE_VAULT,
            Predeploys.L1_FEE_VAULT,
            Predeploys.OPERATOR_FEE_VAULT
        ];
        IPolicy.Parties memory parties;
        parties.recipient = recipient;

        vm.startPrank(module);
        for (uint256 i; i < vaults.length; i++) {
            parties.sender = vaults[i];
            assertFalse(policy.screenDeposit(item, parties), vm.toString(vaults[i]));
        }
    }

    /// @notice Tests that screenDeposit gives false when either party is denied.
    function testFuzz_screenDeposit_anyDeniedParty_succeeds(
        uint256 _otherIndex,
        bool _deniedRecipient,
        bool _deniedAllowlisted
    )
        external
    {
        BridgeHookTypes.Item memory item;
        address[4] memory accounts = [sender, allowlistedSender, deniedParty, Predeploys.BASE_FEE_VAULT];
        address other = accounts[bound(_otherIndex, 0, 3)];
        IPolicy.Parties memory parties;
        (parties.sender, parties.recipient) = _deniedRecipient ? (other, deniedParty) : (deniedParty, other);
        if (_deniedAllowlisted) {
            address[] memory allowlist = new address[](1);
            allowlist[0] = deniedParty;
            vm.prank(owner);
            policy.addToAllowlist(allowlist);
        }

        vm.prank(module);
        assertFalse(policy.screenDeposit(item, parties));
    }

    /// @notice Tests that screenDeposit never reverts for the module.
    function testFuzz_screenDeposit_anyParties_succeeds(
        address _sender,
        address _recipient,
        bool _allowlistSender,
        bool _denySender,
        bool _denyRecipient
    )
        external
    {
        BridgeHookTypes.Item memory item;
        address[] memory accounts = new address[](1);
        vm.startPrank(owner);
        accounts[0] = _sender;
        if (_allowlistSender) policy.addToAllowlist(accounts);
        if (_denySender) policy.addToDenylist(accounts);
        accounts[0] = _recipient;
        if (_denyRecipient) policy.addToDenylist(accounts);
        vm.stopPrank();
        IPolicy.Parties memory parties;
        parties.sender = _sender;
        parties.recipient = _recipient;

        vm.prank(module);
        policy.screenDeposit(item, parties);
    }
}

/// @title VisionPolicyV1_ScreenWithdrawal_Test
/// @notice Tests the `screenWithdrawal` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_ScreenWithdrawal_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that a caller other than the module causes Unauthorized.
    function testFuzz_screenWithdrawal_notModule_reverts(address _caller) external {
        vm.assume(_caller != module);
        BridgeHookTypes.Item memory item;

        vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_Unauthorized.selector);
        vm.prank(_caller);
        policy.screenWithdrawal(item, IPolicy.Parties(address(0), address(0)), 0, block.timestamp);
    }

    /// @notice Tests that the deny list takes priority over sender exemptions and valid verdicts.
    ///         A denied withdrawal returns false even before the Holdable Time.
    function test_screenWithdrawal_deniedParty_succeeds() external {
        BridgeHookTypes.Item memory item;
        address[] memory allowlist = new address[](1);
        allowlist[0] = deniedParty;
        vm.prank(owner);
        policy.addToAllowlist(allowlist);
        IPolicy.Parties memory parties;
        uint64 live = uint64(block.timestamp + 1);

        vm.startPrank(module);
        (parties.sender, parties.recipient) = (deniedParty, recipient);
        assertFalse(policy.screenWithdrawal(item, parties, live, block.timestamp), "denied sender");
        (parties.sender, parties.recipient) = (allowlistedSender, deniedParty);
        assertFalse(policy.screenWithdrawal(item, parties, 0, block.timestamp), "allowlisted sender");
        (parties.sender, parties.recipient) = (Predeploys.BASE_FEE_VAULT, deniedParty);
        assertFalse(policy.screenWithdrawal(item, parties, 0, block.timestamp), "Fee Vault sender");
        (parties.sender, parties.recipient) = (sender, deniedParty);
        assertFalse(policy.screenWithdrawal(item, parties, live, block.timestamp), "live verdict");
        assertFalse(policy.screenWithdrawal(item, parties, 0, block.timestamp), "before Holdable Time");
    }

    /// @notice Tests that an allowlisted sender gives true before the Holdable Time, with no
    ///         verdict or an expired one.
    function test_screenWithdrawal_allowlistedSender_succeeds() external {
        BridgeHookTypes.Item memory item;
        IPolicy.Parties memory parties;
        parties.sender = allowlistedSender;
        parties.recipient = recipient;

        vm.startPrank(module);
        assertTrue(policy.screenWithdrawal(item, parties, 0, block.timestamp), "no verdict");
        assertTrue(policy.screenWithdrawal(item, parties, uint64(block.timestamp), block.timestamp), "expired");
    }

    /// @notice Tests that each Fee Vault sender gives true before the Holdable Time, with no
    ///         verdict or an expired one.
    function test_screenWithdrawal_feeVault_succeeds() external {
        BridgeHookTypes.Item memory item;
        address[4] memory vaults = [
            Predeploys.SEQUENCER_FEE_WALLET,
            Predeploys.BASE_FEE_VAULT,
            Predeploys.L1_FEE_VAULT,
            Predeploys.OPERATOR_FEE_VAULT
        ];
        IPolicy.Parties memory parties;
        parties.recipient = recipient;

        vm.startPrank(module);
        for (uint256 i; i < vaults.length; i++) {
            parties.sender = vaults[i];
            assertTrue(policy.screenWithdrawal(item, parties, 0, block.timestamp), vm.toString(vaults[i]));
            assertTrue(
                policy.screenWithdrawal(item, parties, uint64(block.timestamp), block.timestamp),
                string.concat(vm.toString(vaults[i]), " expired")
            );
        }
    }

    /// @notice Tests that a sender other than a Fee Vault gets no exemption.
    function testFuzz_screenWithdrawal_notFeeVault_succeeds(address _sender) external {
        vm.assume(_sender != allowlistedSender && _sender != deniedParty);
        vm.assume(_sender != Predeploys.SEQUENCER_FEE_WALLET && _sender != Predeploys.BASE_FEE_VAULT);
        vm.assume(_sender != Predeploys.L1_FEE_VAULT && _sender != Predeploys.OPERATOR_FEE_VAULT);
        BridgeHookTypes.Item memory item;
        IPolicy.Parties memory parties;
        parties.sender = _sender;
        parties.recipient = recipient;
        uint256 finalizableAt = block.timestamp;
        vm.warp(finalizableAt + policy.holdDelay());

        vm.prank(module);
        assertFalse(policy.screenWithdrawal(item, parties, 0, finalizableAt));
    }

    /// @notice Tests that a verdict permits withdrawal one second before expiry, and that an
    ///         expired one reverts before the Holdable Time and gives false at it.
    function test_screenWithdrawal_verdictExpiry_succeeds() external {
        BridgeHookTypes.Item memory item;
        IPolicy.Parties memory parties;
        parties.sender = sender;
        parties.recipient = recipient;
        uint256 finalizableAt = block.timestamp;
        uint256 holdableAt = finalizableAt + policy.holdDelay();

        vm.startPrank(module);
        assertTrue(policy.screenWithdrawal(item, parties, uint64(block.timestamp + 1), finalizableAt), "live");
        vm.expectRevert(bytes.concat(IVisionPolicyV1.VisionPolicyV1_NotYetHoldable.selector, abi.encode(holdableAt)));
        policy.screenWithdrawal(item, parties, uint64(block.timestamp), finalizableAt);
        vm.warp(holdableAt);
        assertFalse(policy.screenWithdrawal(item, parties, uint64(finalizableAt), finalizableAt), "expired");
    }

    /// @notice Tests that a withdrawal with no verdict reverts before the Holdable Time and gives
    ///         false at and after it.
    function testFuzz_screenWithdrawal_holdableTime_succeeds(uint256 _finalizableAt, uint64 _holdDelay) external {
        BridgeHookTypes.Item memory item;
        IPolicy.Parties memory parties;
        parties.sender = sender;
        parties.recipient = recipient;
        _holdDelay = uint64(bound(_holdDelay, 0, HOLD_DELAY_CAP));
        // Reserve room for any permitted hold delay so overflow cannot mask the screening rule.
        // Keep holdableAt between the limits so the test can check one second before and after it.
        _finalizableAt = bound(_finalizableAt, 1, type(uint256).max - HOLD_DELAY_CAP - 1);
        vm.prank(owner);
        policy.setHoldDelay(_holdDelay);
        uint256 holdableAt = _finalizableAt + _holdDelay;

        vm.startPrank(module);
        vm.warp(holdableAt - 1);
        vm.expectRevert(bytes.concat(IVisionPolicyV1.VisionPolicyV1_NotYetHoldable.selector, abi.encode(holdableAt)));
        policy.screenWithdrawal(item, parties, 0, _finalizableAt);
        vm.warp(holdableAt);
        assertFalse(policy.screenWithdrawal(item, parties, 0, _finalizableAt), "at");
        vm.warp(holdableAt + 1);
        assertFalse(policy.screenWithdrawal(item, parties, 0, _finalizableAt), "after");
    }

    /// @notice Tests that a zero holdDelay holds a withdrawal with no verdict at its Finalizable
    ///         Time.
    function test_screenWithdrawal_zeroHoldDelay_succeeds() external {
        BridgeHookTypes.Item memory item;
        IPolicy.Parties memory parties;
        parties.sender = sender;
        parties.recipient = recipient;
        vm.prank(owner);
        policy.setHoldDelay(0);

        vm.prank(module);
        assertFalse(policy.screenWithdrawal(item, parties, 0, block.timestamp));
    }

    /// @notice Tests that screenWithdrawal gives false when either party is denied.
    function testFuzz_screenWithdrawal_anyDeniedParty_succeeds(
        uint256 _otherIndex,
        bool _deniedRecipient,
        bool _deniedAllowlisted,
        uint64 _expiresAt,
        uint256 _finalizableAt,
        uint64 _holdDelay,
        uint256 _timestamp
    )
        external
    {
        BridgeHookTypes.Item memory item;
        address[4] memory accounts = [sender, allowlistedSender, deniedParty, Predeploys.BASE_FEE_VAULT];
        address other = accounts[bound(_otherIndex, 0, 3)];
        IPolicy.Parties memory parties;
        (parties.sender, parties.recipient) = _deniedRecipient ? (other, deniedParty) : (deniedParty, other);
        vm.startPrank(owner);
        if (_deniedAllowlisted) {
            address[] memory allowlist = new address[](1);
            allowlist[0] = deniedParty;
            policy.addToAllowlist(allowlist);
        }
        policy.setHoldDelay(uint64(bound(_holdDelay, 0, HOLD_DELAY_CAP)));
        vm.stopPrank();
        vm.warp(_timestamp);

        vm.prank(module);
        assertFalse(policy.screenWithdrawal(item, parties, _expiresAt, _finalizableAt));
    }

    /// @notice Tests that screenWithdrawal gives true without a bypass only for a live verdict.
    function testFuzz_screenWithdrawal_passWithoutBypass_succeeds(
        uint256 _senderIndex,
        uint256 _recipientIndex,
        uint64 _expiresAt,
        uint256 _finalizableAt,
        uint64 _holdDelay,
        uint256 _timestamp
    )
        external
    {
        BridgeHookTypes.Item memory item;
        address[4] memory accounts = [sender, allowlistedSender, deniedParty, Predeploys.BASE_FEE_VAULT];
        IPolicy.Parties memory parties;
        parties.sender = accounts[bound(_senderIndex, 0, 3)];
        parties.recipient = accounts[bound(_recipientIndex, 0, 3)];
        // Reserve room for any permitted hold delay so overflow cannot mask the screening rule.
        _finalizableAt = bound(_finalizableAt, 0, type(uint256).max - HOLD_DELAY_CAP);
        vm.prank(owner);
        policy.setHoldDelay(uint64(bound(_holdDelay, 0, HOLD_DELAY_CAP)));
        vm.warp(_timestamp);

        vm.prank(module);
        try policy.screenWithdrawal(item, parties, _expiresAt, _finalizableAt) returns (bool pass_) {
            if (pass_ && parties.sender != allowlistedSender && parties.sender != Predeploys.BASE_FEE_VAULT) {
                assertGt(_expiresAt, block.timestamp);
            }
        } catch { }
    }

    /// @notice Tests that screenWithdrawal reverts only with NotYetHoldable, for no live verdict
    ///         before the Holdable Time.
    function testFuzz_screenWithdrawal_revertsOnlyBeforeHoldableTime_succeeds(
        uint256 _senderIndex,
        uint256 _recipientIndex,
        uint64 _expiresAt,
        uint256 _finalizableAt,
        uint64 _holdDelay,
        uint256 _timestamp
    )
        external
    {
        BridgeHookTypes.Item memory item;
        address[4] memory accounts = [sender, allowlistedSender, deniedParty, Predeploys.BASE_FEE_VAULT];
        IPolicy.Parties memory parties;
        parties.sender = accounts[bound(_senderIndex, 0, 3)];
        parties.recipient = accounts[bound(_recipientIndex, 0, 3)];
        _holdDelay = uint64(bound(_holdDelay, 0, HOLD_DELAY_CAP));
        // Reserve room for any permitted hold delay so overflow cannot mask the screening rule.
        _finalizableAt = bound(_finalizableAt, 0, type(uint256).max - HOLD_DELAY_CAP);
        vm.prank(owner);
        policy.setHoldDelay(_holdDelay);
        vm.warp(_timestamp);

        uint256 holdableAt = _finalizableAt + _holdDelay;
        vm.prank(module);
        try policy.screenWithdrawal(item, parties, _expiresAt, _finalizableAt) returns (bool) { }
        catch (bytes memory reason) {
            assertEq(
                reason, bytes.concat(IVisionPolicyV1.VisionPolicyV1_NotYetHoldable.selector, abi.encode(holdableAt))
            );
            assertLe(_expiresAt, block.timestamp, "verdict");
            assertLt(block.timestamp, holdableAt, "holdable");
        }
    }
}

/// @title VisionPolicyV1_ScreenRelease_Test
/// @notice Tests the `screenRelease` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_ScreenRelease_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that a caller other than the module causes Unauthorized.
    function testFuzz_screenRelease_notModule_reverts(address _caller) external {
        vm.assume(_caller != module);
        BridgeHookTypes.Item memory item;

        vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_Unauthorized.selector);
        vm.prank(_caller);
        policy.screenRelease(item, IPolicy.Parties(address(0), address(0)), uint64(block.timestamp + 1));
    }

    /// @notice Tests that a deny list entry prevents release even with a valid verdict.
    function test_screenRelease_deniedParty_succeeds() external {
        BridgeHookTypes.Item memory item;
        IPolicy.Parties memory deniedSender;
        deniedSender.sender = deniedParty;
        deniedSender.recipient = recipient;
        IPolicy.Parties memory deniedRecipient;
        deniedRecipient.sender = sender;
        deniedRecipient.recipient = deniedParty;
        uint64 live = uint64(block.timestamp + 1);

        vm.startPrank(module);
        assertFalse(policy.screenRelease(item, deniedSender, live), "denied sender");
        assertFalse(policy.screenRelease(item, deniedRecipient, live), "denied recipient");
    }

    /// @notice Tests that release is permitted one second before verdict expiry and denied at
    ///         expiry.
    function test_screenRelease_verdictExpiry_succeeds() external {
        BridgeHookTypes.Item memory item;
        IPolicy.Parties memory parties;
        parties.sender = sender;
        parties.recipient = recipient;

        vm.startPrank(module);
        assertTrue(policy.screenRelease(item, parties, uint64(block.timestamp + 1)), "live");
        assertFalse(policy.screenRelease(item, parties, uint64(block.timestamp)), "expired");
    }

    /// @notice Tests that an allowlisted or Fee Vault sender with an expired verdict gives false.
    function test_screenRelease_bypassSender_succeeds() external {
        BridgeHookTypes.Item memory item;
        IPolicy.Parties memory parties;
        parties.recipient = recipient;
        uint64 expired = uint64(block.timestamp);

        vm.startPrank(module);
        parties.sender = allowlistedSender;
        assertFalse(policy.screenRelease(item, parties, expired), "allowlisted sender");
        parties.sender = Predeploys.BASE_FEE_VAULT;
        assertFalse(policy.screenRelease(item, parties, expired), "Fee Vault sender");
    }

    /// @notice Tests that screenRelease gives false when either party is denied.
    function testFuzz_screenRelease_anyDeniedParty_succeeds(
        uint256 _otherIndex,
        bool _deniedRecipient,
        bool _deniedAllowlisted,
        uint64 _expiresAt,
        uint256 _timestamp
    )
        external
    {
        BridgeHookTypes.Item memory item;
        address[4] memory accounts = [sender, allowlistedSender, deniedParty, Predeploys.BASE_FEE_VAULT];
        address other = accounts[bound(_otherIndex, 0, 3)];
        IPolicy.Parties memory parties;
        (parties.sender, parties.recipient) = _deniedRecipient ? (other, deniedParty) : (deniedParty, other);
        if (_deniedAllowlisted) {
            address[] memory allowlist = new address[](1);
            allowlist[0] = deniedParty;
            vm.prank(owner);
            policy.addToAllowlist(allowlist);
        }
        vm.warp(_timestamp);

        vm.prank(module);
        assertFalse(policy.screenRelease(item, parties, _expiresAt));
    }

    /// @notice Tests that screenRelease gives true only for a live verdict, whatever the sender.
    function testFuzz_screenRelease_passOnlyWithVerdict_succeeds(
        uint256 _senderIndex,
        uint256 _recipientIndex,
        uint64 _expiresAt,
        uint256 _timestamp
    )
        external
    {
        BridgeHookTypes.Item memory item;
        address[4] memory accounts = [sender, allowlistedSender, deniedParty, Predeploys.BASE_FEE_VAULT];
        IPolicy.Parties memory parties;
        parties.sender = accounts[bound(_senderIndex, 0, 3)];
        parties.recipient = accounts[bound(_recipientIndex, 0, 3)];
        vm.warp(_timestamp);

        vm.prank(module);
        if (policy.screenRelease(item, parties, _expiresAt)) assertGt(_expiresAt, block.timestamp);
    }
}

/// @title VisionPolicyV1_Clear_Test
/// @notice Tests the `clear` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_Clear_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that clear reverts for a caller other than the verdict writer.
    function testFuzz_clear_notVerdictWriter_reverts(address _caller) external {
        vm.assume(_caller != verdictWriter);
        address[2] memory callers = [_caller, owner];
        for (uint256 i; i < callers.length; i++) {
            vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_Unauthorized.selector);
            vm.prank(callers[i]);
            policy.clear(keccak256("item"), uint64(block.timestamp + 1));
        }
    }

    /// @notice Tests that clear calls recordVerdict at both permitted expiry limits:
    ///         one second after the current timestamp and maxVerdictValidity seconds after it.
    function testFuzz_clear_expiryBounds_succeeds(uint64 _maxVerdictValidity) external {
        _maxVerdictValidity = uint64(bound(_maxVerdictValidity, 1, MAX_VERDICT_VALIDITY_CAP));
        vm.prank(owner);
        policy.setMaxVerdictValidity(_maxVerdictValidity);
        bytes32 id = keccak256("item");
        uint64 earliest = uint64(block.timestamp + 1);
        uint64 latest = uint64(block.timestamp + _maxVerdictValidity);

        vm.expectCall(module, abi.encodeCall(IComplianceModule.recordVerdict, (id, earliest)));
        vm.expectCall(module, abi.encodeCall(IComplianceModule.recordVerdict, (id, latest)));
        vm.startPrank(verdictWriter);
        policy.clear(id, earliest);
        policy.clear(id, latest);
    }

    /// @notice Tests that clear rejects expiry at or before the current timestamp, or more than
    ///         maxVerdictValidity seconds after it. Covers zero, one day, and the validity cap.
    function test_clear_invalidExpiry_reverts() external {
        uint64[3] memory validities = [0, 1 days, MAX_VERDICT_VALIDITY_CAP];
        for (uint256 i; i < validities.length; i++) {
            vm.prank(owner);
            policy.setMaxVerdictValidity(validities[i]);
            uint64[3] memory expiries =
                [uint64(block.timestamp), uint64(block.timestamp - 1), uint64(block.timestamp + validities[i] + 1)];
            for (uint256 j; j < expiries.length; j++) {
                vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_InvalidExpiry.selector);
                vm.prank(verdictWriter);
                policy.clear(keccak256("item"), expiries[j]);
            }
        }
    }

    /// @notice Tests that only the new verdict writer can clear after setVerdictWriter.
    function test_clear_replacedVerdictWriter_succeeds() external {
        address newVerdictWriter = makeAddr("newVerdictWriter");
        bytes32 id = keccak256("item");
        uint64 expiresAt = uint64(block.timestamp + 1);
        vm.prank(owner);
        policy.setVerdictWriter(newVerdictWriter);

        vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_Unauthorized.selector);
        vm.prank(verdictWriter);
        policy.clear(id, expiresAt);

        vm.expectCall(module, abi.encodeCall(IComplianceModule.recordVerdict, (id, expiresAt)), 1);
        vm.prank(newVerdictWriter);
        policy.clear(id, expiresAt);
    }

    /// @notice Tests that a recordVerdict revert bubbles up unchanged.
    function test_clear_moduleReverts_reverts() external {
        vm.mockCallRevert(module, abi.encodePacked(IComplianceModule.recordVerdict.selector), hex"c0ffee");

        vm.expectRevert(bytes(hex"c0ffee"));
        vm.prank(verdictWriter);
        policy.clear(keccak256("item"), uint64(block.timestamp + 1));
    }
}

/// @title VisionPolicyV1_Revoke_Test
/// @notice Tests the `revoke` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_Revoke_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that revoke reverts for a caller other than the verdict writer.
    function testFuzz_revoke_notVerdictWriter_reverts(address _caller) external {
        vm.assume(_caller != verdictWriter);
        address[2] memory callers = [_caller, owner];
        for (uint256 i; i < callers.length; i++) {
            vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_Unauthorized.selector);
            vm.prank(callers[i]);
            policy.revoke(keccak256("item"));
        }
    }

    function test_revoke_succeeds() external {
        bytes32 id = keccak256("item");

        vm.expectCall(module, abi.encodeCall(IComplianceModule.revokeVerdict, (id)), 1);
        vm.prank(verdictWriter);
        policy.revoke(id);
    }
}

/// @title VisionPolicyV1_ClearAndCompleteDeposit_Test
/// @notice Tests the `clearAndCompleteDeposit` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_ClearAndCompleteDeposit_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that clearAndCompleteDeposit reverts for a caller other than the verdict
    ///         writer.
    function testFuzz_clearAndCompleteDeposit_notVerdictWriter_reverts(address _caller) external {
        vm.assume(_caller != verdictWriter);
        BridgeHookTypes.Item memory item;
        address[2] memory callers = [_caller, owner];
        for (uint256 i; i < callers.length; i++) {
            vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_Unauthorized.selector);
            vm.prank(callers[i]);
            policy.clearAndCompleteDeposit(item, uint64(block.timestamp + 1));
        }
    }

    /// @notice Tests that recordVerdict receives the item's hash before completeDeposit
    ///         receives the item.
    function test_clearAndCompleteDeposit_succeeds() external {
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: sender,
            aliased: false,
            to: recipient,
            ethAmount: 1 ether,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"",
            nonce: 0
        });
        uint64 expiresAt = uint64(block.timestamp + 1);
        bytes[2] memory expected = [
            abi.encodeCall(IComplianceModule.recordVerdict, (BridgeHookHashing.hashItem(item), expiresAt)),
            abi.encodeCall(IComplianceModule.completeDeposit, (item))
        ];

        vm.startStateDiffRecording();
        vm.prank(verdictWriter);
        policy.clearAndCompleteDeposit(item, expiresAt);
        VmSafe.AccountAccess[] memory accesses = vm.stopAndReturnStateDiff();

        uint256 calls;
        for (uint256 i; i < accesses.length; i++) {
            if (accesses[i].account != module || accesses[i].kind != VmSafe.AccountAccessKind.Call) continue;
            assertLt(calls, expected.length, "extra call");
            assertEq(accesses[i].data, expected[calls], vm.toString(calls));
            calls++;
        }
        assertEq(calls, expected.length, "calls");
    }

    /// @notice Tests that clearAndCompleteDeposit rejects expiry at or before the current
    ///         timestamp, or more than maxVerdictValidity seconds after it.
    function test_clearAndCompleteDeposit_invalidExpiry_reverts() external {
        BridgeHookTypes.Item memory item;
        uint64[3] memory expiries = [
            uint64(block.timestamp),
            uint64(block.timestamp - 1),
            uint64(block.timestamp + policy.maxVerdictValidity() + 1)
        ];
        vm.startPrank(verdictWriter);
        for (uint256 i; i < expiries.length; i++) {
            vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_InvalidExpiry.selector);
            policy.clearAndCompleteDeposit(item, expiries[i]);
        }
    }

    /// @notice Tests that a completeDeposit revert bubbles up unchanged.
    function test_clearAndCompleteDeposit_moduleReverts_reverts() external {
        BridgeHookTypes.Item memory item;
        vm.mockCallRevert(module, abi.encodePacked(IComplianceModule.completeDeposit.selector), hex"c0ffee");

        vm.expectRevert(bytes(hex"c0ffee"));
        vm.prank(verdictWriter);
        policy.clearAndCompleteDeposit(item, uint64(block.timestamp + 1));
    }
}

/// @title VisionPolicyV1_ClearAndCompleteWithdrawal_Test
/// @notice Tests the `clearAndCompleteWithdrawal` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_ClearAndCompleteWithdrawal_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that clearAndCompleteWithdrawal reverts for a caller other than the verdict
    ///         writer.
    function testFuzz_clearAndCompleteWithdrawal_notVerdictWriter_reverts(address _caller) external {
        vm.assume(_caller != verdictWriter);
        BridgeHookTypes.Item memory item;
        address[2] memory callers = [_caller, owner];
        for (uint256 i; i < callers.length; i++) {
            vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_Unauthorized.selector);
            vm.prank(callers[i]);
            policy.clearAndCompleteWithdrawal(item, uint64(block.timestamp + 1));
        }
    }

    /// @notice Tests that recordVerdict receives the item's hash before completeWithdrawal
    ///         receives the item.
    function test_clearAndCompleteWithdrawal_succeeds() external {
        BridgeHookTypes.Item memory item = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: sender,
            aliased: false,
            to: recipient,
            ethAmount: 1 ether,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"",
            nonce: 0
        });
        uint64 expiresAt = uint64(block.timestamp + 1);
        bytes[2] memory expected = [
            abi.encodeCall(IComplianceModule.recordVerdict, (BridgeHookHashing.hashItem(item), expiresAt)),
            abi.encodeCall(IComplianceModule.completeWithdrawal, (item))
        ];

        vm.startStateDiffRecording();
        vm.prank(verdictWriter);
        policy.clearAndCompleteWithdrawal(item, expiresAt);
        VmSafe.AccountAccess[] memory accesses = vm.stopAndReturnStateDiff();

        uint256 calls;
        for (uint256 i; i < accesses.length; i++) {
            if (accesses[i].account != module || accesses[i].kind != VmSafe.AccountAccessKind.Call) continue;
            assertLt(calls, expected.length, "extra call");
            assertEq(accesses[i].data, expected[calls], vm.toString(calls));
            calls++;
        }
        assertEq(calls, expected.length, "calls");
    }

    /// @notice Tests that clearAndCompleteWithdrawal rejects expiry at or before the current
    ///         timestamp, or more than maxVerdictValidity seconds after it.
    function test_clearAndCompleteWithdrawal_invalidExpiry_reverts() external {
        BridgeHookTypes.Item memory item;
        uint64[3] memory expiries = [
            uint64(block.timestamp),
            uint64(block.timestamp - 1),
            uint64(block.timestamp + policy.maxVerdictValidity() + 1)
        ];
        vm.startPrank(verdictWriter);
        for (uint256 i; i < expiries.length; i++) {
            vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_InvalidExpiry.selector);
            policy.clearAndCompleteWithdrawal(item, expiries[i]);
        }
    }

    /// @notice Tests that a completeWithdrawal revert bubbles up unchanged.
    function test_clearAndCompleteWithdrawal_moduleReverts_reverts() external {
        BridgeHookTypes.Item memory item;
        vm.mockCallRevert(module, abi.encodePacked(IComplianceModule.completeWithdrawal.selector), hex"c0ffee");

        vm.expectRevert(bytes(hex"c0ffee"));
        vm.prank(verdictWriter);
        policy.clearAndCompleteWithdrawal(item, uint64(block.timestamp + 1));
    }
}

/// @title VisionPolicyV1_ClearAndCompleteBatch_Test
/// @notice Tests the `clearAndCompleteBatch` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_ClearAndCompleteBatch_Test is VisionPolicyV1_TestInit {
    function setUp() public override {
        super.setUp();
        // Reports every item as held.
        vm.mockCall(
            module,
            abi.encodePacked(IComplianceModule.items.selector),
            abi.encode(IComplianceModule.Record({ heldAt: 1, expiresAt: 0 }))
        );
    }

    /// @notice Returns one expiry per item, all the same.
    function _expiries(uint256 _count, uint64 _expiresAt) internal pure returns (uint64[] memory expiries_) {
        expiries_ = new uint64[](_count);
        for (uint256 i; i < _count; i++) {
            expiries_[i] = _expiresAt;
        }
    }

    /// @notice Returns a held deposit followed by a held withdrawal.
    function _items() internal view returns (BridgeHookTypes.Item[] memory items_) {
        items_ = new BridgeHookTypes.Item[](2);
        items_[0] = _item(BridgeHookTypes.Direction.Deposit, 0);
        items_[1] = _item(BridgeHookTypes.Direction.Withdrawal, 1);
    }

    /// @notice Returns the smallest gas limit at which clearAndCompleteBatch calls the module to
    ///         complete the first item, a deposit.
    function _minGasToTryCompletion(
        BridgeHookTypes.Item[] memory _batchItems,
        uint64[] memory _expiresAt
    )
        internal
        returns (uint256 gas_)
    {
        uint256 low;
        gas_ = 10_000_000;
        while (low + 1 < gas_) {
            uint256 mid = (low + gas_) / 2;
            if (_triesCompletion(_batchItems, _expiresAt, mid)) gas_ = mid;
            else low = mid;
        }
    }

    /// @notice Returns whether clearAndCompleteBatch, given `_gas`, calls the module to complete the
    ///         first item, a deposit, even if the batch then reverts. Leaves no state behind.
    function _triesCompletion(
        BridgeHookTypes.Item[] memory _batchItems,
        uint64[] memory _expiresAt,
        uint256 _gas
    )
        internal
        returns (bool tries_)
    {
        uint256 snapshot = vm.snapshotState();
        vm.startStateDiffRecording();
        vm.prank(verdictWriter);
        try policy.clearAndCompleteBatch{ gas: _gas }(_batchItems, _expiresAt) { } catch { }
        VmSafe.AccountAccess[] memory accesses = vm.stopAndReturnStateDiff();
        vm.revertToState(snapshot);

        bytes32 completion = keccak256(abi.encodeCall(IComplianceModule.completeDeposit, (_batchItems[0])));
        for (uint256 i; i < accesses.length; i++) {
            if (
                accesses[i].account == module && accesses[i].kind == VmSafe.AccountAccessKind.Call
                    && keccak256(accesses[i].data) == completion
            ) return true;
        }
    }

    /// @notice Asserts that, at the smallest gas limit that tries to complete the first of
    ///         `_count` held deposits, a completion that uses its whole cap leaves the batch
    ///         enough gas to skip the later items, and every item keeps its verdict.
    function _assertCompletionUsesAllGas(uint256 _count) internal {
        vm.etch(module, address(new VisionPolicyV1_GasBurningModule_Harness()).code);
        BridgeHookTypes.Item[] memory items = new BridgeHookTypes.Item[](_count);
        for (uint256 i; i < items.length; i++) {
            items[i] = _item(BridgeHookTypes.Direction.Deposit, i);
        }
        uint64 expiresAt = uint64(block.timestamp + 1);
        uint64[] memory expiries = _expiries(items.length, expiresAt);
        uint256 gasLimit = _minGasToTryCompletion(items, expiries);

        // The first item gets its whole cap and uses it.
        vm.expectCall(
            module, 0, uint64(DEPOSIT_COMPLETION_GAS), abi.encodeCall(IComplianceModule.completeDeposit, (items[0]))
        );
        for (uint256 i = 1; i < items.length; i++) {
            // The later items should skip completion since there is not enough gas.
            vm.expectCall(module, abi.encodeCall(IComplianceModule.completeDeposit, (items[i])), 0);
        }
        for (uint256 i; i < items.length; i++) {
            vm.expectEmit(address(policy));
            emit CompletionFailed(BridgeHookHashing.hashItem(items[i]));
        }
        vm.prank(verdictWriter);
        policy.clearAndCompleteBatch{ gas: gasLimit }(items, expiries);

        for (uint256 i; i < items.length; i++) {
            bytes32 id = BridgeHookHashing.hashItem(items[i]);
            assertEq(VisionPolicyV1_GasBurningModule_Harness(module).verdicts(id), expiresAt, vm.toString(i));
        }
    }

    /// @notice Tests that clearAndCompleteBatch reverts for a caller other than the verdict
    ///         writer.
    function testFuzz_clearAndCompleteBatch_notVerdictWriter_reverts(address _caller) external {
        vm.assume(_caller != verdictWriter);
        BridgeHookTypes.Item[] memory items = _items();
        address[2] memory callers = [_caller, owner];
        for (uint256 i; i < callers.length; i++) {
            vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_Unauthorized.selector);
            vm.prank(callers[i]);
            policy.clearAndCompleteBatch(items, _expiries(items.length, uint64(block.timestamp + 1)));
        }
    }

    /// @notice Tests that clearAndCompleteBatch rejects an item's expiry at or before the current
    ///         timestamp, or more than maxVerdictValidity seconds after it, even when the other
    ///         items' expiries are valid.
    function test_clearAndCompleteBatch_invalidExpiry_reverts() external {
        BridgeHookTypes.Item[] memory items = _items();
        uint64[3] memory invalid = [
            uint64(block.timestamp),
            uint64(block.timestamp - 1),
            uint64(block.timestamp + policy.maxVerdictValidity() + 1)
        ];
        vm.startPrank(verdictWriter);
        for (uint256 i; i < invalid.length; i++) {
            uint64[] memory expiries = _expiries(items.length, uint64(block.timestamp + 1));
            expiries[1] = invalid[i];
            vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_InvalidExpiry.selector);
            policy.clearAndCompleteBatch(items, expiries);
        }
    }

    /// @notice Tests that clearAndCompleteBatch reverts unless there is exactly one expiry per
    ///         item.
    function test_clearAndCompleteBatch_lengthMismatch_reverts() external {
        BridgeHookTypes.Item[] memory items = _items();
        uint256[2] memory lengths = [items.length - 1, items.length + 1];
        vm.startPrank(verdictWriter);
        for (uint256 i; i < lengths.length; i++) {
            vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_LengthMismatch.selector);
            policy.clearAndCompleteBatch(items, _expiries(lengths[i], uint64(block.timestamp + 1)));
        }
    }

    /// @notice Tests that every item's verdict is recorded with its own expiry before any item is
    ///         completed, in item order, and that each item completes through the function for its
    ///         direction.
    function test_clearAndCompleteBatch_succeeds() external {
        BridgeHookTypes.Item[] memory items = _items();
        uint64[] memory expiries = new uint64[](2);
        expiries[0] = uint64(block.timestamp + 1);
        expiries[1] = uint64(block.timestamp + 2);
        bytes[4] memory expected = [
            abi.encodeCall(IComplianceModule.recordVerdict, (BridgeHookHashing.hashItem(items[0]), expiries[0])),
            abi.encodeCall(IComplianceModule.recordVerdict, (BridgeHookHashing.hashItem(items[1]), expiries[1])),
            abi.encodeCall(IComplianceModule.completeDeposit, (items[0])),
            abi.encodeCall(IComplianceModule.completeWithdrawal, (items[1]))
        ];

        vm.startStateDiffRecording();
        vm.prank(verdictWriter);
        policy.clearAndCompleteBatch(items, expiries);
        VmSafe.AccountAccess[] memory accesses = vm.stopAndReturnStateDiff();

        uint256 calls;
        for (uint256 i; i < accesses.length; i++) {
            if (accesses[i].account != module || accesses[i].kind != VmSafe.AccountAccessKind.Call) continue;
            assertLt(calls, expected.length, "extra call");
            assertEq(accesses[i].data, expected[calls], vm.toString(calls));
            calls++;
        }
        assertEq(calls, expected.length, "calls");
    }

    /// @notice Tests that an item that is not held is skipped and the next item completes.
    function test_clearAndCompleteBatch_notHeld_succeeds() external {
        BridgeHookTypes.Item[] memory items = _items();
        bytes32[2] memory ids = [BridgeHookHashing.hashItem(items[0]), BridgeHookHashing.hashItem(items[1])];
        uint64 expiresAt = uint64(block.timestamp + 1);
        vm.mockCall(
            module,
            abi.encodeCall(IComplianceModule.items, (ids[0])),
            abi.encode(IComplianceModule.Record({ heldAt: 0, expiresAt: 0 }))
        );

        vm.expectCall(module, abi.encodeCall(IComplianceModule.recordVerdict, (ids[0], expiresAt)), 0);
        vm.expectCall(module, abi.encodeCall(IComplianceModule.completeDeposit, (items[0])), 0);
        vm.expectCall(module, abi.encodeCall(IComplianceModule.recordVerdict, (ids[1], expiresAt)));
        vm.expectCall(module, abi.encodeCall(IComplianceModule.completeWithdrawal, (items[1])));
        vm.recordLogs();
        vm.prank(verdictWriter);
        policy.clearAndCompleteBatch(items, _expiries(items.length, expiresAt));

        assertEq(vm.getRecordedLogs().length, 0, "CompletionFailed emitted");
    }

    /// @notice Tests that a completion that reverts emits CompletionFailed, keeps its verdict
    ///         and does not stop the next item from completing.
    function test_clearAndCompleteBatch_completionReverts_succeeds() external {
        BridgeHookTypes.Item[] memory items = _items();
        bytes32 id = BridgeHookHashing.hashItem(items[0]);
        uint64 expiresAt = uint64(block.timestamp + 1);
        vm.mockCallRevert(module, abi.encodeCall(IComplianceModule.completeDeposit, (items[0])), hex"c0ffee");

        vm.expectCall(module, abi.encodeCall(IComplianceModule.recordVerdict, (id, expiresAt)));
        vm.expectEmit(address(policy));
        emit CompletionFailed(id);
        vm.expectCall(module, abi.encodeCall(IComplianceModule.completeWithdrawal, (items[1])));
        vm.prank(verdictWriter);
        policy.clearAndCompleteBatch(items, _expiries(items.length, expiresAt));
    }

    /// @notice Tests that an item whose gas cap does not fit in the gas left is skipped with
    ///         CompletionFailed, without a call to complete it, and keeps its verdict.
    function test_clearAndCompleteBatch_gasBelowCap_succeeds() external {
        BridgeHookTypes.Item[] memory items = new BridgeHookTypes.Item[](1);
        items[0] = _item(BridgeHookTypes.Direction.Deposit, 0);
        bytes32 id = BridgeHookHashing.hashItem(items[0]);
        uint64 expiresAt = uint64(block.timestamp + 1);

        vm.expectCall(module, abi.encodeCall(IComplianceModule.recordVerdict, (id, expiresAt)));
        vm.expectCall(module, abi.encodeCall(IComplianceModule.completeDeposit, (items[0])), 0);
        vm.expectEmit(address(policy));
        emit CompletionFailed(id);
        vm.prank(verdictWriter);
        policy.clearAndCompleteBatch{ gas: 100_000 }(items, _expiries(items.length, expiresAt));
    }

    /// @notice Tests that a completion that uses its whole gas cap does not revert the batch.
    function test_clearAndCompleteBatch_completionUsesAllGas_succeeds() external {
        _assertCompletionUsesAllGas(4);
    }

    /// @notice Tests that the reserve left after a completion that uses its whole gas cap covers
    ///         skipping many later items.
    function test_clearAndCompleteBatch_completionUsesAllGasManyItems_succeeds() external {
        _assertCompletionUsesAllGas(40);
    }

    /// @notice Tests the gas each completion gets: a fixed amount and an allowance per byte of
    ///         data, plus, for a withdrawal, its gas limit across the four calls that forward it and
    ///         the cost of paying a new account when it carries ETH.
    function test_clearAndCompleteBatch_gasCap_succeeds() external {
        BridgeHookTypes.Item[] memory items = new BridgeHookTypes.Item[](3);
        items[0] = _item(BridgeHookTypes.Direction.Deposit, 0);
        items[0].data = new bytes(100);
        items[1] = _item(BridgeHookTypes.Direction.Withdrawal, 1);
        items[1].gasLimit = 1_000_000;
        items[1].data = new bytes(100);
        items[2] = _item(BridgeHookTypes.Direction.Withdrawal, 2);
        items[2].ethAmount = 0;
        uint256 dataGas = 100 * COMPLETION_GAS_PER_BYTE;
        uint256 newAccountGas = NEW_ACCOUNT_STATE_GAS * 64 ** 3 / 63 ** 3;
        uint64[3] memory caps = [
            uint64(DEPOSIT_COMPLETION_GAS + dataGas),
            uint64(_scaled(items[1].gasLimit) + WITHDRAWAL_COMPLETION_GAS + dataGas + newAccountGas),
            uint64(_scaled(items[2].gasLimit) + WITHDRAWAL_COMPLETION_GAS)
        ];

        vm.expectCall(module, 0, caps[0], abi.encodeCall(IComplianceModule.completeDeposit, (items[0])));
        vm.expectCall(module, 0, caps[1], abi.encodeCall(IComplianceModule.completeWithdrawal, (items[1])));
        vm.expectCall(module, 0, caps[2], abi.encodeCall(IComplianceModule.completeWithdrawal, (items[2])));
        vm.prank(verdictWriter);
        policy.clearAndCompleteBatch(items, _expiries(items.length, uint64(block.timestamp + 1)));
    }

    /// @notice Tests that a withdrawal whose gas limit is too large to ever complete is skipped
    ///         instead of reverting the batch.
    function test_clearAndCompleteBatch_maxGasLimit_succeeds() external {
        BridgeHookTypes.Item[] memory items = _items();
        items[1].gasLimit = type(uint256).max;
        items[0] = items[1];
        items[1] = _item(BridgeHookTypes.Direction.Deposit, 0);

        vm.expectCall(module, abi.encodeCall(IComplianceModule.completeWithdrawal, (items[0])), 0);
        vm.expectEmit(address(policy));
        emit CompletionFailed(BridgeHookHashing.hashItem(items[0]));
        vm.expectCall(module, abi.encodeCall(IComplianceModule.completeDeposit, (items[1])));
        vm.prank(verdictWriter);
        policy.clearAndCompleteBatch(items, _expiries(items.length, uint64(block.timestamp + 1)));
    }

    /// @notice Tests that a withdrawal with any gas limit from type(uint64).max up is skipped
    ///         instead of overflowing and reverting the batch.
    function testFuzz_clearAndCompleteBatch_hugeGasLimit_succeeds(uint256 _gasLimit) external {
        BridgeHookTypes.Item[] memory items = _items();
        (items[0], items[1]) = (items[1], items[0]);
        items[0].gasLimit = bound(_gasLimit, type(uint64).max, type(uint256).max);

        vm.expectCall(module, abi.encodeCall(IComplianceModule.completeWithdrawal, (items[0])), 0);
        vm.expectEmit(address(policy));
        emit CompletionFailed(BridgeHookHashing.hashItem(items[0]));
        vm.expectCall(module, abi.encodeCall(IComplianceModule.completeDeposit, (items[1])));
        vm.prank(verdictWriter);
        policy.clearAndCompleteBatch(items, _expiries(items.length, uint64(block.timestamp + 1)));
    }
}

/// @title VisionPolicyV1_BatchGas_Test
/// @notice Tests the `batchGas` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_BatchGas_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that batchGas adds up each item's gas cap, scaled for the policy's own call,
    ///         and the gas the batch keeps for itself and for each item.
    function test_batchGas_succeeds() external view {
        BridgeHookTypes.Item[] memory items = new BridgeHookTypes.Item[](3);
        items[0] = _item(BridgeHookTypes.Direction.Deposit, 0);
        items[0].data = new bytes(100);
        items[1] = _item(BridgeHookTypes.Direction.Withdrawal, 1);
        items[1].gasLimit = 10_000_000;
        items[1].data = new bytes(100);
        items[2] = _item(BridgeHookTypes.Direction.Withdrawal, 2);
        items[2].ethAmount = 0;
        uint256 dataGas = 100 * COMPLETION_GAS_PER_BYTE;
        uint256 newAccountGas = NEW_ACCOUNT_STATE_GAS * 64 ** 3 / 63 ** 3;
        uint256[3] memory caps = [
            DEPOSIT_COMPLETION_GAS + dataGas,
            _scaled(items[1].gasLimit) + WITHDRAWAL_COMPLETION_GAS + dataGas + newAccountGas,
            _scaled(items[2].gasLimit) + WITHDRAWAL_COMPLETION_GAS
        ];
        uint256 expected = BATCH_RESERVE_GAS + items.length * BATCH_ITEM_GAS;
        for (uint256 i; i < caps.length; i++) {
            expected += caps[i] * 64 / 63;
        }

        assertEq(policy.batchGas(items), expected, "batch");
        assertEq(policy.batchGas(new BridgeHookTypes.Item[](0)), BATCH_RESERVE_GAS, "empty batch");
    }
}

/// @title VisionPolicyV1_AddToAllowlist_Test
/// @notice Tests the `addToAllowlist` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_AddToAllowlist_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that addToAllowlist reverts for a caller other than the owner.
    function testFuzz_addToAllowlist_notOwner_reverts(address _caller) external {
        vm.assume(_caller != owner);
        address[2] memory callers = [_caller, verdictWriter];
        for (uint256 i; i < callers.length; i++) {
            vm.expectRevert(bytes.concat(IVisionPolicyV1.OwnableUnauthorizedAccount.selector, abi.encode(callers[i])));
            vm.prank(callers[i]);
            policy.addToAllowlist(new address[](0));
        }
    }

    /// @notice Tests that adding allowlist entries emits an event for each input entry,
    ///         including duplicates and addresses already on the list.
    function test_addToAllowlist_succeeds() external {
        address[] memory accounts = new address[](3);
        accounts[0] = sender;
        accounts[1] = sender;
        accounts[2] = allowlistedSender;

        for (uint256 i; i < accounts.length; i++) {
            vm.expectEmit(address(policy));
            emit AllowlistUpdated(accounts[i], true);
        }
        vm.prank(owner);
        policy.addToAllowlist(accounts);

        assertTrue(policy.allowlisted(sender), "sender");
        assertTrue(policy.allowlisted(allowlistedSender), "allowlistedSender");
    }
}

/// @title VisionPolicyV1_RemoveFromAllowlist_Test
/// @notice Tests the `removeFromAllowlist` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_RemoveFromAllowlist_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that removeFromAllowlist reverts for a caller other than the owner.
    function testFuzz_removeFromAllowlist_notOwner_reverts(address _caller) external {
        vm.assume(_caller != owner);
        address[2] memory callers = [_caller, verdictWriter];
        for (uint256 i; i < callers.length; i++) {
            vm.expectRevert(bytes.concat(IVisionPolicyV1.OwnableUnauthorizedAccount.selector, abi.encode(callers[i])));
            vm.prank(callers[i]);
            policy.removeFromAllowlist(new address[](0));
        }
    }

    /// @notice Tests that removing allowlist entries emits an event for each input entry,
    ///         including duplicates and addresses already absent from the list.
    function test_removeFromAllowlist_succeeds() external {
        address[] memory accounts = new address[](3);
        accounts[0] = allowlistedSender;
        accounts[1] = allowlistedSender;
        accounts[2] = sender;

        for (uint256 i; i < accounts.length; i++) {
            vm.expectEmit(address(policy));
            emit AllowlistUpdated(accounts[i], false);
        }
        vm.prank(owner);
        policy.removeFromAllowlist(accounts);

        assertFalse(policy.allowlisted(allowlistedSender), "allowlistedSender");
        assertFalse(policy.allowlisted(sender), "sender");
    }
}

/// @title VisionPolicyV1_AddToDenylist_Test
/// @notice Tests the `addToDenylist` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_AddToDenylist_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that addToDenylist reverts for a caller other than the owner.
    function testFuzz_addToDenylist_notOwner_reverts(address _caller) external {
        vm.assume(_caller != owner);
        address[2] memory callers = [_caller, verdictWriter];
        for (uint256 i; i < callers.length; i++) {
            vm.expectRevert(bytes.concat(IVisionPolicyV1.OwnableUnauthorizedAccount.selector, abi.encode(callers[i])));
            vm.prank(callers[i]);
            policy.addToDenylist(new address[](0));
        }
    }

    /// @notice Tests that adding deny list entries emits an event for each input entry,
    ///         including duplicates and addresses already on the list.
    function test_addToDenylist_succeeds() external {
        address[] memory accounts = new address[](3);
        accounts[0] = recipient;
        accounts[1] = recipient;
        accounts[2] = deniedParty;

        for (uint256 i; i < accounts.length; i++) {
            vm.expectEmit(address(policy));
            emit DenylistUpdated(accounts[i], true);
        }
        vm.prank(owner);
        policy.addToDenylist(accounts);

        assertTrue(policy.denylisted(recipient), "recipient");
        assertTrue(policy.denylisted(deniedParty), "deniedParty");
    }
}

/// @title VisionPolicyV1_RemoveFromDenylist_Test
/// @notice Tests the `removeFromDenylist` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_RemoveFromDenylist_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that removeFromDenylist reverts for a caller other than the owner.
    function testFuzz_removeFromDenylist_notOwner_reverts(address _caller) external {
        vm.assume(_caller != owner);
        address[2] memory callers = [_caller, verdictWriter];
        for (uint256 i; i < callers.length; i++) {
            vm.expectRevert(bytes.concat(IVisionPolicyV1.OwnableUnauthorizedAccount.selector, abi.encode(callers[i])));
            vm.prank(callers[i]);
            policy.removeFromDenylist(new address[](0));
        }
    }

    /// @notice Tests that removing deny list entries emits an event for each input entry,
    ///         including duplicates and addresses already absent from the list.
    function test_removeFromDenylist_succeeds() external {
        address[] memory accounts = new address[](3);
        accounts[0] = deniedParty;
        accounts[1] = deniedParty;
        accounts[2] = recipient;

        for (uint256 i; i < accounts.length; i++) {
            vm.expectEmit(address(policy));
            emit DenylistUpdated(accounts[i], false);
        }
        vm.prank(owner);
        policy.removeFromDenylist(accounts);

        assertFalse(policy.denylisted(deniedParty), "deniedParty");
        assertFalse(policy.denylisted(recipient), "recipient");
    }
}

/// @title VisionPolicyV1_SetVerdictWriter_Test
/// @notice Tests the `setVerdictWriter` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_SetVerdictWriter_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that setVerdictWriter reverts for a caller other than the owner.
    function testFuzz_setVerdictWriter_notOwner_reverts(address _caller) external {
        vm.assume(_caller != owner);
        address[2] memory callers = [_caller, verdictWriter];
        for (uint256 i; i < callers.length; i++) {
            vm.expectRevert(bytes.concat(IVisionPolicyV1.OwnableUnauthorizedAccount.selector, abi.encode(callers[i])));
            vm.prank(callers[i]);
            policy.setVerdictWriter(makeAddr("newVerdictWriter"));
        }
    }

    /// @notice Tests that setVerdictWriter sets the writer and emits, also for an unchanged value.
    function test_setVerdictWriter_succeeds() external {
        address newVerdictWriter = makeAddr("newVerdictWriter");

        vm.expectEmit(address(policy));
        emit VerdictWriterSet(verdictWriter, newVerdictWriter);
        vm.prank(owner);
        policy.setVerdictWriter(newVerdictWriter);
        assertEq(policy.verdictWriter(), newVerdictWriter);

        vm.expectEmit(address(policy));
        emit VerdictWriterSet(newVerdictWriter, newVerdictWriter);
        vm.prank(owner);
        policy.setVerdictWriter(newVerdictWriter);
    }
}

/// @title VisionPolicyV1_SetMaxVerdictValidity_Test
/// @notice Tests the `setMaxVerdictValidity` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_SetMaxVerdictValidity_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that setMaxVerdictValidity reverts for a caller other than the owner.
    function testFuzz_setMaxVerdictValidity_notOwner_reverts(address _caller) external {
        vm.assume(_caller != owner);
        address[2] memory callers = [_caller, verdictWriter];
        for (uint256 i; i < callers.length; i++) {
            vm.expectRevert(bytes.concat(IVisionPolicyV1.OwnableUnauthorizedAccount.selector, abi.encode(callers[i])));
            vm.prank(callers[i]);
            policy.setMaxVerdictValidity(1 days);
        }
    }

    /// @notice Tests that setMaxVerdictValidity sets the value and emits at zero and at the cap,
    ///         also for an unchanged value.
    function test_setMaxVerdictValidity_succeeds() external {
        uint64[3] memory values = [0, MAX_VERDICT_VALIDITY_CAP, MAX_VERDICT_VALIDITY_CAP];
        vm.startPrank(owner);
        for (uint256 i; i < values.length; i++) {
            vm.expectEmit(address(policy));
            emit MaxVerdictValiditySet(values[i]);
            policy.setMaxVerdictValidity(values[i]);
            assertEq(policy.maxVerdictValidity(), values[i]);
        }
    }

    /// @notice Tests that setMaxVerdictValidity reverts above the cap.
    function test_setMaxVerdictValidity_aboveCap_reverts() external {
        vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_OutOfBounds.selector);
        vm.prank(owner);
        policy.setMaxVerdictValidity(MAX_VERDICT_VALIDITY_CAP + 1);
    }
}

/// @title VisionPolicyV1_SetHoldDelay_Test
/// @notice Tests the `setHoldDelay` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_SetHoldDelay_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that setHoldDelay reverts for a caller other than the owner.
    function testFuzz_setHoldDelay_notOwner_reverts(address _caller) external {
        vm.assume(_caller != owner);
        address[2] memory callers = [_caller, verdictWriter];
        for (uint256 i; i < callers.length; i++) {
            vm.expectRevert(bytes.concat(IVisionPolicyV1.OwnableUnauthorizedAccount.selector, abi.encode(callers[i])));
            vm.prank(callers[i]);
            policy.setHoldDelay(0);
        }
    }

    /// @notice Tests that setHoldDelay accepts zero and the cap, and emits even for an unchanged
    ///         value.
    function test_setHoldDelay_succeeds() external {
        uint64[3] memory values = [0, HOLD_DELAY_CAP, HOLD_DELAY_CAP];
        vm.startPrank(owner);
        for (uint256 i; i < values.length; i++) {
            vm.expectEmit(address(policy));
            emit HoldDelaySet(values[i]);
            policy.setHoldDelay(values[i]);
            assertEq(policy.holdDelay(), values[i]);
        }
    }

    /// @notice Tests that setHoldDelay reverts above the cap.
    function test_setHoldDelay_aboveCap_reverts() external {
        vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_OutOfBounds.selector);
        vm.prank(owner);
        policy.setHoldDelay(HOLD_DELAY_CAP + 1);
    }
}

/// @title VisionPolicyV1_Multicall_Test
/// @notice Tests the `multicall` function of the `VisionPolicyV1` contract.
contract VisionPolicyV1_Multicall_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that a verdict writer's batch of the verdict functions calls the module for
    ///         each entry.
    function test_multicall_verdictWriter_succeeds() external {
        BridgeHookTypes.Item memory deposit = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Deposit,
            asset: BridgeHookTypes.Asset.ETH,
            from: sender,
            aliased: false,
            to: recipient,
            ethAmount: 1 ether,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"",
            nonce: 0
        });
        BridgeHookTypes.Item memory withdrawal = BridgeHookTypes.Item({
            direction: BridgeHookTypes.Direction.Withdrawal,
            asset: BridgeHookTypes.Asset.ETH,
            from: sender,
            aliased: false,
            to: recipient,
            ethAmount: 1 ether,
            l2Value: 0,
            gasLimit: 100_000,
            isCreation: false,
            data: hex"",
            nonce: 0
        });
        bytes32 id = keccak256("item");
        uint64 expiresAt = uint64(block.timestamp + 1);
        bytes[] memory data = new bytes[](4);
        data[0] = abi.encodeCall(IVisionPolicyV1.clear, (id, expiresAt));
        data[1] = abi.encodeCall(IVisionPolicyV1.revoke, (id));
        data[2] = abi.encodeCall(IVisionPolicyV1.clearAndCompleteDeposit, (deposit, expiresAt));
        data[3] = abi.encodeCall(IVisionPolicyV1.clearAndCompleteWithdrawal, (withdrawal, expiresAt));

        vm.expectCall(module, abi.encodeCall(IComplianceModule.recordVerdict, (id, expiresAt)), 1);
        vm.expectCall(module, abi.encodeCall(IComplianceModule.revokeVerdict, (id)), 1);
        vm.expectCall(
            module, abi.encodeCall(IComplianceModule.recordVerdict, (BridgeHookHashing.hashItem(deposit), expiresAt)), 1
        );
        vm.expectCall(module, abi.encodeCall(IComplianceModule.completeDeposit, (deposit)), 1);
        vm.expectCall(
            module,
            abi.encodeCall(IComplianceModule.recordVerdict, (BridgeHookHashing.hashItem(withdrawal), expiresAt)),
            1
        );
        vm.expectCall(module, abi.encodeCall(IComplianceModule.completeWithdrawal, (withdrawal)), 1);
        vm.prank(verdictWriter);
        policy.multicall(data);
    }

    /// @notice Tests that a batch of the verdict functions reverts for a caller other than the
    ///         verdict writer.
    function testFuzz_multicall_notVerdictWriter_reverts(address _caller) external {
        vm.assume(_caller != verdictWriter);
        BridgeHookTypes.Item memory item;
        bytes32 id = keccak256("item");
        uint64 expiresAt = uint64(block.timestamp + 1);
        bytes[] memory data = new bytes[](4);
        data[0] = abi.encodeCall(IVisionPolicyV1.clear, (id, expiresAt));
        data[1] = abi.encodeCall(IVisionPolicyV1.revoke, (id));
        data[2] = abi.encodeCall(IVisionPolicyV1.clearAndCompleteDeposit, (item, expiresAt));
        data[3] = abi.encodeCall(IVisionPolicyV1.clearAndCompleteWithdrawal, (item, expiresAt));

        vm.expectRevert(IVisionPolicyV1.VisionPolicyV1_Unauthorized.selector);
        vm.prank(_caller);
        policy.multicall(data);
    }

    /// @notice Tests that a failing entry reverts the batch with that entry's revert data.
    function test_multicall_failingEntry_reverts() external {
        vm.mockCallRevert(module, abi.encodePacked(IComplianceModule.revokeVerdict.selector), hex"c0ffee");
        bytes[] memory data = new bytes[](2);
        data[0] = abi.encodeCall(IVisionPolicyV1.clear, (keccak256("item"), uint64(block.timestamp + 1)));
        data[1] = abi.encodeCall(IVisionPolicyV1.revoke, (keccak256("item")));

        vm.expectRevert(bytes(hex"c0ffee"));
        vm.prank(verdictWriter);
        policy.multicall(data);
    }

    /// @notice Tests that owner functions in a batch pass for the owner and run in order.
    function test_multicall_ownerFunction_succeeds() external {
        address[] memory accounts = new address[](1);
        accounts[0] = sender;
        bytes[] memory data = new bytes[](2);
        data[0] = abi.encodeCall(IVisionPolicyV1.addToAllowlist, (accounts));
        data[1] = abi.encodeCall(IVisionPolicyV1.removeFromAllowlist, (accounts));

        vm.expectEmit(address(policy));
        emit AllowlistUpdated(sender, true);
        vm.expectEmit(address(policy));
        emit AllowlistUpdated(sender, false);
        vm.prank(owner);
        policy.multicall(data);
        assertFalse(policy.allowlisted(sender));
    }

    /// @notice Tests that multicall rejects ETH.
    function test_multicall_withValue_reverts() external {
        bytes[] memory data = new bytes[](1);
        data[0] = abi.encodeCall(IVisionPolicyV1.revoke, (keccak256("item")));
        vm.deal(verdictWriter, 1);

        vm.prank(verdictWriter);
        (bool success,) = address(policy).call{ value: 1 }(abi.encodeCall(IVisionPolicyV1.multicall, (data)));
        assertFalse(success);
    }
}

/// @title VisionPolicyV1_Uncategorized_Test
/// @notice General tests that are not testing any function directly of the `VisionPolicyV1`
///         contract.
contract VisionPolicyV1_Uncategorized_Test is VisionPolicyV1_TestInit {
    /// @notice Tests that a plain ETH transfer to the policy reverts.
    function test_receive_ethTransfer_reverts() external {
        vm.deal(sender, 1);

        vm.prank(sender);
        (bool success,) = address(policy).call{ value: 1 }("");
        assertFalse(success);
    }
}

/// @title VisionPolicyV1_GasBurningModule_Harness
/// @notice Module that writes storage to record a verdict, as a real module does, and uses
///         all the gas it gets to complete a deposit.
contract VisionPolicyV1_GasBurningModule_Harness {
    /// @notice The recorded verdict expiry of each item.
    mapping(bytes32 => uint64) public verdicts;

    /// @notice Records a verdict.
    function recordVerdict(bytes32 _id, uint64 _expiresAt) external {
        verdicts[_id] = _expiresAt;
    }

    /// @notice Uses all the gas the call gets.
    function completeDeposit(BridgeHookTypes.Item calldata) external pure {
        assembly {
            // Consume all the gas.
            invalid()
        }
    }
}
