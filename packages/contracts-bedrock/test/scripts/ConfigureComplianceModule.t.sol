// SPDX-License-Identifier: MIT
pragma solidity 0.8.15;

// Testing
import { CommonTest } from "test/setup/CommonTest.sol";

// Scripts
import { ConfigureComplianceModule } from "scripts/deploy/compliance/ConfigureComplianceModule.s.sol";
import { DeployComplianceModule } from "scripts/deploy/compliance/DeployComplianceModule.s.sol";

// Libraries
import { DeployUtils } from "scripts/libraries/DeployUtils.sol";

// Interfaces
import { IOptimismPortal2 } from "interfaces/L1/IOptimismPortal2.sol";
import { IComplianceModule } from "interfaces/compliance/IComplianceModule.sol";
import { IVisionPolicyV1 } from "interfaces/compliance/IVisionPolicyV1.sol";
import { IProxy } from "interfaces/universal/IProxy.sol";
import { IProxyAdmin } from "interfaces/universal/IProxyAdmin.sol";

/// @title ConfigureComplianceModule_LongOwner
/// @notice An account whose owner() returns its owner followed by a second word.
contract ConfigureComplianceModule_LongOwner {
    address internal immutable OWNER;

    constructor(address _owner) {
        OWNER = _owner;
    }

    function owner() external view returns (address, uint256) {
        return (OWNER, 1);
    }
}

/// @title ConfigureComplianceModule_TestInit
/// @notice Shared setup: a module proxy whose admin is this contract, which acts as the temporary
///         admin.
contract ConfigureComplianceModule_TestInit is CommonTest {
    ConfigureComplianceModule internal script;

    IComplianceModule internal module;

    address internal custodyAdmin = makeAddr("custodyAdmin");
    address internal moduleOwner = makeAddr("moduleOwner");
    address internal policyOwner = makeAddr("policyOwner");
    address internal verdictWriter = makeAddr("verdictWriter");
    address internal allowed = makeAddr("allowed");
    address internal denied = makeAddr("denied");

    function setUp() public virtual override {
        super.setUp();
        script = new ConfigureComplianceModule();

        module = IComplianceModule(
            DeployUtils.create1({
                _name: "Proxy",
                _args: DeployUtils.encodeConstructor(abi.encodeCall(IProxy.__constructor__, (address(this))))
            })
        );
    }

    /// @notice Returns the module proxy's admin.
    function _adminOf(IComplianceModule _module) internal returns (address) {
        vm.prank(address(0));
        return IProxy(payable(address(_module))).admin();
    }

    /// @notice Deploys a ProxyAdmin owned by `_owner`.
    function _deployProxyAdmin(address _owner) internal returns (address) {
        return DeployUtils.create1({
            _name: "ProxyAdmin",
            _args: DeployUtils.encodeConstructor(abi.encodeCall(IProxyAdmin.__constructor__, (_owner)))
        });
    }

    /// @notice A valid input. Any contract passes the implementation's code check, and the input
    ///         tests revert before it is used.
    function _input() internal view returns (ConfigureComplianceModule.Input memory input_) {
        input_.module = module;
        input_.moduleImpl = IComplianceModule(address(optimismPortal2));
        input_.portal = IOptimismPortal2(payable(address(optimismPortal2)));
        input_.custodyAdmin = custodyAdmin;
        input_.moduleOwner = moduleOwner;
        input_.policyOwner = policyOwner;
        input_.verdictWriter = verdictWriter;
        input_.maxVerdictValidity = 1 days;
        // Within VisionPolicyV1's cap.
        input_.holdDelay = 1 hours;
        input_.allowlist = new address[](1);
        input_.allowlist[0] = allowed;
        input_.denylist = new address[](1);
        input_.denylist[0] = denied;
    }

    /// @notice A valid input with one role, by its index in the script's role list, set to
    ///         `_account`.
    function _inputWithRole(
        uint256 _role,
        address _account
    )
        internal
        view
        returns (ConfigureComplianceModule.Input memory input_)
    {
        input_ = _input();
        if (_role == 0) input_.custodyAdmin = _account;
        else if (_role == 1) input_.moduleOwner = _account;
        else if (_role == 2) input_.policyOwner = _account;
        else input_.verdictWriter = _account;
    }

    /// @notice Deploys the module with DeployComplianceModule and configures it.
    function _deployAndConfigure()
        internal
        returns (ConfigureComplianceModule.Input memory input_, IVisionPolicyV1 policy_)
    {
        DeployComplianceModule.Output memory deployed = new DeployComplianceModule().run();

        input_ = _input();
        input_.module = deployed.module;
        input_.moduleImpl = deployed.moduleImpl;
        policy_ = script.run(input_);
    }
}

/// @title ConfigureComplianceModule_Run_Test
/// @notice Tests the configuration and handover of the ComplianceModule.
contract ConfigureComplianceModule_Run_Test is ConfigureComplianceModule_TestInit {
    /// @notice Tests the full flow: deploy before the chain, then configure and hand over.
    function test_run_succeeds() public {
        (ConfigureComplianceModule.Input memory input, IVisionPolicyV1 policy) = _deployAndConfigure();
        IComplianceModule deployed = input.module;

        assertEq(_adminOf(deployed), custodyAdmin, "module admin");
        assertEq(deployed.owner(), moduleOwner, "module owner");
        assertEq(address(deployed.portal()), address(optimismPortal2), "module portal");
        assertEq(address(deployed.l1CrossDomainMessenger()), address(l1CrossDomainMessenger), "module messenger");
        assertEq(address(deployed.bridge()), address(l1StandardBridge), "module bridge");
        assertEq(address(deployed.policy()), address(policy), "module policy");

        assertEq(policy.module(), address(deployed), "policy module");
        assertEq(policy.owner(), policyOwner, "policy owner");
        assertEq(policy.verdictWriter(), verdictWriter, "policy verdict writer");
        assertEq(policy.maxVerdictValidity(), input.maxVerdictValidity, "policy max verdict validity");
        assertEq(policy.holdDelay(), input.holdDelay, "policy hold delay");
        assertTrue(policy.allowlisted(allowed), "allowlist");
        assertTrue(policy.denylisted(denied), "denylist");
    }

    /// @notice Tests that the custody admin can upgrade the module.
    function test_run_custodyAdminUpgrades_succeeds() public {
        (ConfigureComplianceModule.Input memory input,) = _deployAndConfigure();
        address newImpl = DeployUtils.create1({
            _name: "ComplianceModule",
            _args: DeployUtils.encodeConstructor(abi.encodeCall(IComplianceModule.__constructor__, ()))
        });

        vm.prank(custodyAdmin);
        IProxy(payable(address(input.module))).upgradeTo(newImpl);

        vm.prank(address(0));
        assertEq(IProxy(payable(address(input.module))).implementation(), newImpl, "module implementation");
        // Storage is kept across the upgrade.
        assertEq(address(input.module.portal()), address(optimismPortal2), "module portal");
    }

    /// @notice Tests that the module can be configured while the chain has no hook, so an
    ///         existing chain can configure it before the upgrade that sets it as the hook.
    function test_run_noBridgeHook_succeeds() public {
        assertEq(address(optimismPortal2.bridgeHook()), address(0), "bridge hook");

        (ConfigureComplianceModule.Input memory input, IVisionPolicyV1 policy) = _deployAndConfigure();

        assertEq(_adminOf(input.module), custodyAdmin, "module admin");
        assertEq(address(input.module.portal()), address(optimismPortal2), "module portal");
        assertEq(address(input.module.policy()), address(policy), "module policy");
    }

    /// @notice Tests that only the module proxy's admin can configure the module.
    function test_run_broadcasterNotModuleAdmin_reverts() public {
        IProxy(payable(address(module))).changeAdmin(custodyAdmin);
        vm.expectRevert("ConfigureComplianceModule: broadcaster is not the module admin");
        script.run(_input());
    }

    /// @notice Tests that the custody admin cannot be the chain's ProxyAdmin owner.
    function test_run_custodyAdminIsChainProxyAdminOwner_reverts() public {
        ConfigureComplianceModule.Input memory input = _input();
        input.custodyAdmin = optimismPortal2.proxyAdminOwner();
        vm.expectRevert("ConfigureComplianceModule: custodyAdmin must not be the chain ProxyAdmin owner");
        script.run(input);
    }

    /// @notice Tests that the custody admin cannot be the chain's ProxyAdmin, whose owner could
    ///         then upgrade the module through it.
    function test_run_custodyAdminIsChainProxyAdmin_reverts() public {
        ConfigureComplianceModule.Input memory input = _input();
        input.custodyAdmin = address(optimismPortal2.proxyAdmin());
        vm.expectRevert("ConfigureComplianceModule: custodyAdmin must not be the chain ProxyAdmin");
        script.run(input);
    }

    /// @notice Tests that the custody admin cannot be another ProxyAdmin owned by the chain's
    ///         ProxyAdmin owner.
    function test_run_custodyAdminOwnedByChainProxyAdminOwner_reverts() public {
        ConfigureComplianceModule.Input memory input = _input();
        input.custodyAdmin = _deployProxyAdmin(optimismPortal2.proxyAdminOwner());
        vm.expectRevert("ConfigureComplianceModule: custodyAdmin must not be owned by the chain ProxyAdmin owner");
        script.run(input);
    }

    /// @notice Tests that the custody admin can be a separate ProxyAdmin with its own owner.
    function test_run_custodyAdminIsSeparateProxyAdmin_succeeds() public {
        custodyAdmin = _deployProxyAdmin(makeAddr("custodyOwner"));

        (ConfigureComplianceModule.Input memory input,) = _deployAndConfigure();

        assertEq(_adminOf(input.module), custodyAdmin, "module admin");
    }

    /// @notice Tests that custody cannot stay with the temporary key.
    function test_run_custodyAdminIsBroadcaster_reverts() public {
        ConfigureComplianceModule.Input memory input = _input();
        input.custodyAdmin = address(this);
        vm.expectRevert("ConfigureComplianceModule: role is, or is owned by, the broadcaster: custodyAdmin");
        script.run(input);
    }

    /// @notice Tests that the module cannot stay with the temporary key.
    function test_run_moduleOwnerIsBroadcaster_reverts() public {
        ConfigureComplianceModule.Input memory input = _input();
        input.moduleOwner = address(this);
        vm.expectRevert("ConfigureComplianceModule: role is, or is owned by, the broadcaster: moduleOwner");
        script.run(input);
    }

    /// @notice Tests that the policy's roles cannot stay with the temporary key.
    function test_run_broadcasterPolicyRole_reverts() public {
        ConfigureComplianceModule.Input memory input = _input();
        input.policyOwner = address(this);
        vm.expectRevert("ConfigureComplianceModule: role is, or is owned by, the broadcaster: policyOwner");
        script.run(input);

        input = _input();
        input.verdictWriter = address(this);
        vm.expectRevert("ConfigureComplianceModule: role is, or is owned by, the broadcaster: verdictWriter");
        script.run(input);
    }

    /// @notice Tests that no role can be the Portal or the L1 messenger.
    function test_run_l2ReachableRole_reverts() public {
        address[2] memory reachable = [address(optimismPortal2), address(l1CrossDomainMessenger)];
        string[4] memory roles = ["custodyAdmin", "moduleOwner", "policyOwner", "verdictWriter"];
        for (uint256 i; i < reachable.length; i++) {
            for (uint256 j; j < roles.length; j++) {
                ConfigureComplianceModule.Input memory input = _input();
                if (j == 0) input.custodyAdmin = reachable[i];
                else if (j == 1) input.moduleOwner = reachable[i];
                else if (j == 2) input.policyOwner = reachable[i];
                else input.verdictWriter = reachable[i];
                vm.expectRevert(
                    bytes(
                        string.concat(
                            "ConfigureComplianceModule: role is, or is owned by, the Portal or the L1 messenger: ",
                            roles[j]
                        )
                    )
                );
                script.run(input);
            }
        }
    }

    /// @notice Tests that no role can be owned by the Portal or the L1 messenger, which could then
    ///         act through it from L2.
    function test_run_roleOwnedByL2ReachableAccount_reverts() public {
        address[2] memory reachable = [address(optimismPortal2), address(l1CrossDomainMessenger)];
        string[4] memory roles = ["custodyAdmin", "moduleOwner", "policyOwner", "verdictWriter"];
        for (uint256 i; i < reachable.length; i++) {
            address owned = _deployProxyAdmin(reachable[i]);
            for (uint256 j; j < roles.length; j++) {
                vm.expectRevert(
                    bytes(
                        string.concat(
                            "ConfigureComplianceModule: role is, or is owned by, the Portal or the L1 messenger: ",
                            roles[j]
                        )
                    )
                );
                script.run(_inputWithRole(j, owned));
            }
        }
    }

    /// @notice Tests that no role can be owned by the temporary key.
    function test_run_roleOwnedByBroadcaster_reverts() public {
        address owned = _deployProxyAdmin(address(this));
        string[4] memory roles = ["custodyAdmin", "moduleOwner", "policyOwner", "verdictWriter"];
        for (uint256 j; j < roles.length; j++) {
            vm.expectRevert(
                bytes(string.concat("ConfigureComplianceModule: role is, or is owned by, the broadcaster: ", roles[j]))
            );
            script.run(_inputWithRole(j, owned));
        }
    }

    /// @notice Tests that an owner() return longer than one word is still checked.
    function test_run_custodyAdminLongOwnerReturn_reverts() public {
        ConfigureComplianceModule.Input memory input = _input();
        input.custodyAdmin = address(new ConfigureComplianceModule_LongOwner(address(this)));
        vm.expectRevert("ConfigureComplianceModule: role is, or is owned by, the broadcaster: custodyAdmin");
        script.run(input);
    }

    /// @notice Tests that a zero maxVerdictValidity, which an unset input holds and which makes
    ///         every verdict write revert, is rejected.
    function test_run_zeroMaxVerdictValidity_reverts() public {
        ConfigureComplianceModule.Input memory input = _input();
        input.maxVerdictValidity = 0;
        vm.expectRevert("ConfigureComplianceModule: maxVerdictValidity not set");
        script.run(input);
    }

    /// @notice Tests that every role must be set.
    function test_run_zeroRole_reverts() public {
        ConfigureComplianceModule.Input memory input = _input();
        input.custodyAdmin = address(0);
        vm.expectRevert("ConfigureComplianceModule: custodyAdmin not set");
        script.run(input);

        input = _input();
        input.moduleOwner = address(0);
        vm.expectRevert("ConfigureComplianceModule: moduleOwner not set");
        script.run(input);

        input = _input();
        input.policyOwner = address(0);
        vm.expectRevert("ConfigureComplianceModule: policyOwner not set");
        script.run(input);

        input = _input();
        input.verdictWriter = address(0);
        vm.expectRevert("ConfigureComplianceModule: verdictWriter not set");
        script.run(input);
    }

    /// @notice Tests that an implementation without code is rejected.
    function test_run_implementationWithoutCode_reverts() public {
        ConfigureComplianceModule.Input memory input = _input();
        input.moduleImpl = IComplianceModule(makeAddr("noCode"));
        vm.expectRevert("ConfigureComplianceModule: moduleImpl has no code");
        script.run(input);
    }
}
