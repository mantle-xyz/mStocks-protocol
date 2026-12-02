// SPDX-License-Identifier: BUSL-1.1
pragma solidity ^0.8.24;

import {Test} from "forge-std/Test.sol";
import {TimelockController} from "@openzeppelin/contracts/governance/TimelockController.sol";
import {TransparentUpgradeableProxy} from "@openzeppelin/contracts/proxy/transparent/TransparentUpgradeableProxy.sol";
import {Bytes} from "@openzeppelin/contracts/utils/Bytes.sol";
import {Rehearse, QueryPause, Pause} from "../script/Rehearse.s.sol";
import {ComplianceRegistry} from "../src/complianceRegistry/ComplianceRegistry.sol";
import {PauseRegistry} from "../src/pauseRegistry/PauseRegistry.sol";
import {ScaledToken} from "../src/scaledToken/ScaledToken.sol";
import {ScaledTokenBeaconDeployer} from "../src/scaledToken/ScaledTokenBeaconDeployer.sol";
import {ScaledTokenFactory} from "../src/scaledToken/ScaledTokenFactory.sol";
import {TokenIssuer} from "../src/tokenIssuer/TokenIssuer.sol";

contract RehearsalSafe {
    function getThreshold() external pure returns (uint256) {
        return 1;
    }
}

contract RehearseTest is Test {
    Rehearse private script;
    address private safe;
    address private operator;
    address private constant ZERO = address(0);
    string private outputPrefix;

    function testGeneratedBatchesExecuteThroughDirectSafeAndTimelockRoutes() external {
        // Foundry runs test functions concurrently and setEnv is process-wide.
        _setUpRoute();
        _pauseUsesSeparateLiveRolesAndBuildsWithoutWritingState();
        _setUpRoute();
        _timelockBatchesFactoryAndTokenCompliance();
        _setUpRoute();
        _timelockSupportsAnExternallyOwnedExecutor();
        _setUpRoute();
        _roleAndBothUpgradePayloadsReachTheirActualAuthorities();
        _setUpRoute();
        _roleBatchesGrantFactoryCreationAndTokenMultiplierSeparately();
        _setUpRoute();
        _configuredPauseUsesFileAddressesAndSafe();
        _setUpRoute();
        _managedTokenBatchesUseFactoryTimelockScope();
    }

    function _setUpRoute() private {
        script = new Rehearse();
        safe = address(new RehearsalSafe());
        operator = makeAddr("operator");
        vm.setEnv("REHEARSAL_SAFE", vm.toString(safe));
        vm.setEnv("REHEARSAL_CHAIN_ID", vm.toString(block.chainid));
        vm.setEnv("REHEARSAL_TIMELOCK", vm.toString(ZERO));
        vm.setEnv("REHEARSAL_EXECUTOR", vm.toString(safe));
        outputPrefix = string.concat("./safe-txs/test-rehearse-", vm.toString(vm.unixTime()));
        vm.setEnv("REHEARSAL_OUTPUT_PREFIX", outputPrefix);
    }

    function _configuredPauseUsesFileAddressesAndSafe() private {
        PauseRegistry registry = new PauseRegistry(address(this));
        address configuredSafe = address(new RehearsalSafe());
        registry.grantRole(registry.PAUSE_ROLE(), configuredSafe);
        string memory scenario = string.concat("test_config_pause_", vm.toString(vm.unixTime()));
        outputPrefix = string.concat("./safe-txs/", scenario);
        string memory path = string.concat(outputPrefix, ".toml");
        vm.writeFile(
            path,
            string.concat(
                "chain_id = ",
                vm.toString(block.chainid),
                '\n[addresses]\nregistry = "',
                vm.toString(address(registry)),
                '"\nconfigured_safe = "',
                vm.toString(configuredSafe),
                '"\n[routes.pause]\nsafe = "configured_safe"\n',
                '[scenarios.pause]\ntarget = "registry"\nroute = "pause"\n'
            )
        );
        vm.setEnv("REHEARSAL_CONFIG_PATH", path);
        vm.setEnv("REHEARSAL_OUTPUT_PREFIX", string.concat(outputPrefix, "-pause"));
        new QueryPause().run();
        new Pause().run();
        assertFalse(registry.globalPaused());
        _execute(configuredSafe, "-pause.json", 0);
        assertTrue(registry.globalPaused());
        vm.removeFile(string.concat(outputPrefix, "-pause.json"));
        vm.removeFile(path);
    }

    function _pauseUsesSeparateLiveRolesAndBuildsWithoutWritingState() private {
        address unpauseSafe = address(new RehearsalSafe());
        PauseRegistry registry = new PauseRegistry(address(this));
        registry.grantRole(registry.PAUSE_ROLE(), safe);
        registry.grantRole(registry.UNPAUSE_ROLE(), unpauseSafe);
        script.queryPause(address(registry), new address[](0));
        script.buildPause(address(registry), true);
        assertFalse(registry.globalPaused());
        _execute(safe, ".json", 0);
        assertTrue(registry.globalPaused());

        vm.setEnv("REHEARSAL_SAFE", vm.toString(unpauseSafe));
        script.buildPause(address(registry), false);
        assertTrue(registry.globalPaused());
        _execute(unpauseSafe, ".json", 0);
        assertFalse(registry.globalPaused());
        vm.removeFile(string.concat(outputPrefix, ".json"));
    }

    function _timelockBatchesFactoryAndTokenCompliance() private {
        address[] memory proposers = _one(safe);
        address executionSafe = address(new RehearsalSafe());
        TimelockController timelock = new TimelockController(60, proposers, _one(executionSafe), ZERO);
        vm.setEnv("REHEARSAL_TIMELOCK", vm.toString(address(timelock)));
        vm.setEnv("REHEARSAL_EXECUTOR", vm.toString(executionSafe));
        ComplianceRegistry original = new ComplianceRegistry(safe);
        ComplianceRegistry replacement = new ComplianceRegistry(safe);
        PauseRegistry pause = new PauseRegistry(safe);
        ScaledTokenFactory factory = _factory(original, pause);
        address[] memory empty = new address[](0);
        bytes32 factoryOps = factory.OPS_ROLE();
        vm.prank(safe);
        factory.grantRole(factoryOps, operator);
        vm.prank(operator);
        ScaledToken token =
            ScaledToken(factory.createToken("Example", "EX", "EX-1", address(timelock), empty, empty, empty));
        bytes32 factoryAdmin = factory.DEFAULT_ADMIN_ROLE();
        vm.prank(safe);
        factory.grantRole(factoryAdmin, address(timelock));
        address[] memory tokens = _one(address(token));

        script.buildCompliance(address(factory), tokens, address(replacement));
        assertEq(factory.defaultCompliance(), address(original));
        assertEq(address(token.compliance()), address(original));
        _executeTimelockBatch(executionSafe, "");
        assertEq(factory.defaultCompliance(), address(replacement));
        assertEq(address(token.compliance()), address(replacement));
        script.queryCompliance(address(factory), tokens, operator);
    }

    function _timelockSupportsAnExternallyOwnedExecutor() private {
        TimelockController timelock = new TimelockController(60, _one(safe), _one(operator), ZERO);
        ComplianceRegistry registry = new ComplianceRegistry(address(timelock));
        vm.setEnv("REHEARSAL_TIMELOCK", vm.toString(address(timelock)));
        vm.setEnv("REHEARSAL_EXECUTOR", vm.toString(operator));
        address grantee = makeAddr("compliance operator");

        script.buildRole(Rehearse.Role.ComplianceOperator, _one(address(registry)), grantee, true);
        _executeTimelockBatch(operator, "");
        assertTrue(registry.hasRole(registry.OPS_ROLE(), grantee));
    }

    function _roleAndBothUpgradePayloadsReachTheirActualAuthorities() private {
        ComplianceRegistry compliance = new ComplianceRegistry(safe);
        PauseRegistry pause = new PauseRegistry(safe);
        ScaledTokenFactory factory = _factory(compliance, pause);
        TokenIssuer initialIssuer = new TokenIssuer();
        address issuer = address(
            new TransparentUpgradeableProxy(
                address(initialIssuer), safe, abi.encodeCall(TokenIssuer.initialize, (safe))
            )
        );
        script.buildRole(Rehearse.Role.IssuerOperator, _one(issuer), operator, true);
        _execute(safe, ".json", 0);
        assertTrue(TokenIssuer(payable(issuer)).hasRole(initialIssuer.OPS_ROLE(), operator));
        script.buildRole(Rehearse.Role.IssuerOperator, _one(issuer), operator, false);
        _execute(safe, ".json", 0);
        assertFalse(TokenIssuer(payable(issuer)).hasRole(initialIssuer.OPS_ROLE(), operator));

        TokenIssuer nextIssuer = new TokenIssuer();
        script.queryTokenIssuerUpgrade(issuer);
        script.buildTokenIssuerUpgrade(issuer, address(nextIssuer), "");
        _execute(safe, ".json", 0);
        assertEq(
            address(uint160(uint256(vm.load(issuer, bytes32(uint256(keccak256("eip1967.proxy.implementation")) - 1))))),
            address(nextIssuer)
        );

        ScaledToken nextToken = new ScaledToken(600);
        script.queryScaledTokenUpgrade(address(factory));
        script.buildScaledTokenUpgrade(address(factory), address(nextToken));
        _execute(safe, ".json", 0);
        assertEq(factory.beacon().implementation(), address(nextToken));
        assertEq(factory.minMultiplierNotice(), 600);
        vm.removeFile(string.concat(outputPrefix, ".json"));
    }

    function _roleBatchesGrantFactoryCreationAndTokenMultiplierSeparately() private {
        ComplianceRegistry compliance = new ComplianceRegistry(safe);
        PauseRegistry pause = new PauseRegistry(safe);
        ScaledTokenFactory factory = _factory(compliance, pause);
        address[] memory factoryTarget = _one(address(factory));

        script.queryRole(Rehearse.Role.FactoryCreator, factoryTarget, operator);
        script.buildRole(Rehearse.Role.FactoryCreator, factoryTarget, operator, true);
        _execute(safe, ".json", 0);
        assertTrue(factory.hasRole(factory.OPS_ROLE(), operator));
        assertFalse(factory.hasRole(factory.DEFAULT_ADMIN_ROLE(), operator));

        address[] memory empty = new address[](0);
        vm.startPrank(operator);
        address first = factory.createToken("Example", "EX", "EX-1", safe, empty, empty, empty);
        address second = factory.createToken("Other", "OT", "OT-1", safe, empty, empty, empty);
        vm.stopPrank();
        address[] memory tokens = new address[](2);
        tokens[0] = first;
        tokens[1] = second;
        script.queryFactoryTokens(address(factory), 0, 2);
        script.buildRole(Rehearse.Role.MultiplierScheduler, tokens, operator, true);
        _execute(safe, ".json", 0);
        _execute(safe, ".json", 1);
        assertTrue(ScaledToken(first).hasRole(ScaledToken(first).MULTIPLIER_SCHEDULER_ROLE(), operator));
        assertTrue(ScaledToken(second).hasRole(ScaledToken(second).MULTIPLIER_SCHEDULER_ROLE(), operator));

        script.buildRole(Rehearse.Role.ComplianceOperator, _one(address(compliance)), operator, true);
        _execute(safe, ".json", 0);
        assertTrue(compliance.hasRole(compliance.OPS_ROLE(), operator));

        script.buildRole(Rehearse.Role.FactoryCreator, factoryTarget, operator, false);
        _execute(safe, ".json", 0);
        assertFalse(factory.hasRole(factory.OPS_ROLE(), operator));
        vm.removeFile(string.concat(outputPrefix, ".json"));
    }

    function _managedTokenBatchesUseFactoryTimelockScope() private {
        ComplianceRegistry original = new ComplianceRegistry(safe);
        ComplianceRegistry replacement = new ComplianceRegistry(safe);
        ScaledTokenFactory factory = _factory(original, new PauseRegistry(safe));
        TimelockController timelock = new TimelockController(60, _one(safe), _one(safe), ZERO);
        address otherAdmin = address(new RehearsalSafe());
        bytes32 factoryOps = factory.OPS_ROLE();
        vm.prank(safe);
        factory.grantRole(factoryOps, operator);
        address[] memory empty = new address[](0);
        vm.startPrank(operator);
        ScaledToken first =
            ScaledToken(factory.createToken("Example", "EX", "EX-1", address(timelock), empty, empty, empty));
        ScaledToken excluded = ScaledToken(factory.createToken("Other", "OT", "OT-1", otherAdmin, empty, empty, empty));
        ScaledToken last =
            ScaledToken(factory.createToken("Third", "TH", "TH-1", address(timelock), empty, empty, empty));
        vm.stopPrank();

        string memory path = string.concat(outputPrefix, ".toml");
        vm.setEnv("REHEARSAL_CONFIG_PATH", path);
        _writeManagedTokenConfig(path, factory, original, replacement, address(timelock));
        script.queryCompliance();
        script.replaceManagedTokenCompliance();
        string memory baseline = vm.readFile(string.concat(outputPrefix, ".baseline.json"));
        address[] memory tokens = vm.parseJsonAddressArray(baseline, ".tokens");
        assertEq(tokens.length, 2);
        assertEq(tokens[0], address(first));
        assertEq(tokens[1], address(last));
        _executeTimelockBatch(safe, "-replace");
        assertEq(address(first.compliance()), address(replacement));
        assertEq(address(last.compliance()), address(replacement));
        assertEq(address(excluded.compliance()), address(original));

        vm.prank(operator);
        factory.createToken("Unmanaged", "UN", "UN-1", otherAdmin, empty, empty, empty);
        script.restoreManagedTokenCompliance();
        _executeTimelockBatch(safe, "-restore");
        assertEq(address(first.compliance()), address(original));
        assertEq(address(last.compliance()), address(original));
        assertEq(address(excluded.compliance()), address(original));
        vm.removeFile(string.concat(outputPrefix, ".baseline.json"));

        outputPrefix = string.concat(outputPrefix, "-multiplier");
        vm.setEnv("REHEARSAL_OUTPUT_PREFIX", outputPrefix);
        bytes32 role = first.MULTIPLIER_SCHEDULER_ROLE();
        vm.prank(otherAdmin);
        excluded.grantRole(role, operator);
        vm.prank(address(timelock));
        first.grantRole(role, operator);
        vm.prank(address(timelock));
        last.grantRole(role, otherAdmin);
        vm.expectRevert(bytes("Rehearse: generate the revoke and grant batches first"));
        script.grantMultiplierScheduler();

        script.revokeMultiplierScheduler();
        assertTrue(vm.exists(string.concat(outputPrefix, "-grant.schedule.json")));
        _executeTimelockBatch(safe, "-revoke");
        assertFalse(first.hasRole(role, operator));
        assertFalse(last.hasRole(role, otherAdmin));
        assertTrue(excluded.hasRole(role, operator));

        vm.expectRevert(bytes("Rehearse: role members changed"));
        script.revokeMultiplierScheduler();
        script.grantMultiplierScheduler();
        _executeTimelockBatch(safe, "-grant");
        assertTrue(first.hasRole(role, operator));
        assertFalse(first.hasRole(role, otherAdmin));
        assertTrue(last.hasRole(role, otherAdmin));
        assertFalse(last.hasRole(role, operator));
        assertTrue(excluded.hasRole(role, operator));

        vm.prank(operator);
        factory.createToken("Managed", "MG", "MG-1", address(timelock), empty, empty, empty);
        vm.expectRevert(bytes("Rehearse: role scope changed since baseline"));
        script.grantMultiplierScheduler();
        vm.removeFile(string.concat(outputPrefix, ".roles-baseline.json"));
        vm.removeFile(path);
    }

    function _executeTimelockBatch(address executor, string memory suffix) private {
        string memory prefix = string.concat(outputPrefix, suffix);
        assertFalse(vm.exists(string.concat(prefix, ".execute.json")));
        assertFalse(vm.exists(string.concat(prefix, ".execute-call.json")));

        (address timelock, bytes memory schedule) = _execute(safe, string.concat(suffix, ".schedule.json"), 0);
        assertEq(bytes4(schedule), TimelockController.scheduleBatch.selector);
        (
            address[] memory targets,
            uint256[] memory values,
            bytes[] memory payloads,
            bytes32 predecessor,
            bytes32 salt,
            uint256 delay
        ) = abi.decode(Bytes.slice(schedule, 4), (address[], uint256[], bytes[], bytes32, bytes32, uint256));

        vm.warp(block.timestamp + delay);
        vm.prank(executor);
        TimelockController(payable(timelock)).executeBatch(targets, values, payloads, predecessor, salt);
        vm.removeFile(string.concat(prefix, ".schedule.json"));
    }

    function _writeManagedTokenConfig(
        string memory path,
        ScaledTokenFactory factory,
        ComplianceRegistry original,
        ComplianceRegistry replacement,
        address timelock
    ) private {
        vm.writeFile(
            path,
            string.concat(
                "chain_id = ",
                vm.toString(block.chainid),
                '\n[addresses]\nfactory = "',
                vm.toString(address(factory)),
                '"\noriginal = "',
                vm.toString(address(original)),
                '"\nreplacement = "',
                vm.toString(address(replacement)),
                '"\nfactory_safe = "',
                vm.toString(safe),
                '"\nfactory_timelock = "',
                vm.toString(timelock),
                '"\n[routes.factory]\nsafe = "factory_safe"\ntimelock = "factory_timelock"\n',
                '[scenarios.compliance]\nfactory = "factory"\nmanaged_tokens_from = "factory"\n',
                '[scenarios.compliance_managed_tokens]\nmanaged_tokens_from = "factory"\noriginal = "original"\n',
                'replacement = "replacement"\n',
                '[scenarios.multiplier_scheduler]\nmanaged_tokens_from = "factory"\nroute = "factory"\n'
            )
        );
    }

    function _factory(ComplianceRegistry compliance, PauseRegistry pause) private returns (ScaledTokenFactory) {
        ScaledTokenFactory implementation = new ScaledTokenFactory(new ScaledTokenBeaconDeployer());
        bytes memory initializer =
            abi.encodeCall(ScaledTokenFactory.initialize, (address(compliance), address(pause), safe, safe, 300));
        return ScaledTokenFactory(address(new TransparentUpgradeableProxy(address(implementation), safe, initializer)));
    }

    function _execute(address sender, string memory suffix, uint256 index)
        private
        returns (address target, bytes memory data)
    {
        string memory json = vm.readFile(string.concat(outputPrefix, suffix));
        assertEq(vm.parseJsonString(json, ".chainId"), vm.toString(block.chainid));
        assertEq(vm.parseJsonAddress(json, ".meta.createdFromSafeAddress"), sender);
        string memory root = string.concat(".transactions[", vm.toString(index), "]");
        target = vm.parseJsonAddress(json, string.concat(root, ".to"));
        data = vm.parseJsonBytes(json, string.concat(root, ".data"));
        vm.prank(sender);
        (bool success, bytes memory result) = target.call(data);
        assertTrue(success, vm.toString(result));
    }

    function _one(address target) private pure returns (address[] memory targets) {
        targets = new address[](1);
        targets[0] = target;
    }
}
