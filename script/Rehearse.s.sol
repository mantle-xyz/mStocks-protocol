// SPDX-License-Identifier: BUSL-1.1
pragma solidity ^0.8.24;

import {Script, console} from "forge-std/Script.sol";
import {stdToml} from "forge-std/StdToml.sol";
import {IAccessControl} from "@openzeppelin/contracts/access/IAccessControl.sol";
import {IAccessControlEnumerable} from "@openzeppelin/contracts/access/extensions/IAccessControlEnumerable.sol";
import {TimelockController} from "@openzeppelin/contracts/governance/TimelockController.sol";
import {UpgradeableBeacon} from "@openzeppelin/contracts/proxy/beacon/UpgradeableBeacon.sol";
import {ProxyAdmin} from "@openzeppelin/contracts/proxy/transparent/ProxyAdmin.sol";
import {ITransparentUpgradeableProxy} from "@openzeppelin/contracts/proxy/transparent/TransparentUpgradeableProxy.sol";

import {ComplianceRegistry} from "../src/complianceRegistry/ComplianceRegistry.sol";
import {PauseRegistry} from "../src/pauseRegistry/PauseRegistry.sol";
import {ScaledToken} from "../src/scaledToken/ScaledToken.sol";
import {ScaledTokenFactory} from "../src/scaledToken/ScaledTokenFactory.sol";
import {TokenIssuer} from "../src/tokenIssuer/TokenIssuer.sol";

interface IRehearsalSafe {
    function getThreshold() external view returns (uint256);
}

/// @notice Reads rehearsal state and writes Safe Transaction Builder JSON without broadcasting.
contract Rehearse is Script {
    using stdToml for string;

    enum Role {
        FactoryCreator,
        IssuerOperator,
        MultiplierScheduler,
        ComplianceOperator,
        GlobalPauser,
        GlobalUnpauser
    }

    struct Route {
        address safe;
        address caller;
        address executor;
        string outputPrefix;
    }

    struct Scenario {
        string toml;
        string key;
        string name;
    }

    struct BatchTransactions {
        string json;
        string checksumInput;
    }

    bytes32 private constant ADMIN_ROLE = 0;
    bytes32 private constant PROXY_ADMIN_SLOT = bytes32(uint256(keccak256("eip1967.proxy.admin")) - 1);
    bytes32 private constant IMPLEMENTATION_SLOT = bytes32(uint256(keccak256("eip1967.proxy.implementation")) - 1);

    // The no-argument entry points read addresses and routes from config.rehearse.toml.
    function queryPause() external view {
        Scenario memory scenario = _loadScenario("pause");
        queryPause(_scenarioAddress(scenario, ".target"), _scenarioTargets(scenario));
    }

    function pause() external {
        _buildConfiguredPause(true);
    }

    function unpause() external {
        _buildConfiguredPause(false);
    }

    function queryCompliance() external view {
        _queryConfiguredCompliance("compliance");
    }

    function queryFactoryCompliance() external view {
        _queryConfiguredCompliance("compliance_factory");
    }

    function replaceFactoryCompliance() external {
        _buildConfiguredCompliance("compliance_factory", false);
    }

    function restoreFactoryCompliance() external {
        _buildConfiguredCompliance("compliance_factory", true);
    }

    function replaceManagedTokenCompliance() external {
        _buildManagedTokenCompliance(false);
    }

    function restoreManagedTokenCompliance() external {
        _buildManagedTokenCompliance(true);
    }

    function queryFactoryTokens() external view {
        Scenario memory scenario = _loadScenario("factory_tokens");
        queryFactoryTokens(
            _scenarioAddress(scenario, ".target"),
            scenario.toml.readUintOr(string.concat(scenario.key, ".offset"), 0),
            scenario.toml.readUintOr(string.concat(scenario.key, ".limit"), 20)
        );
    }

    function queryPauseSafe() external view {
        _queryConfiguredRole("pause_safe", Role.GlobalPauser);
    }

    function grantPauseSafe() external {
        _buildConfiguredRole("pause_safe", Role.GlobalPauser, true);
    }

    function revokePauseSafe() external {
        _buildConfiguredRole("pause_safe", Role.GlobalPauser, false);
    }

    function queryUnpauseSafe() external view {
        _queryConfiguredRole("unpause_safe", Role.GlobalUnpauser);
    }

    function grantUnpauseSafe() external {
        _buildConfiguredRole("unpause_safe", Role.GlobalUnpauser, true);
    }

    function revokeUnpauseSafe() external {
        _buildConfiguredRole("unpause_safe", Role.GlobalUnpauser, false);
    }

    function queryFactoryCreator() external view {
        _queryCurrentRole("factory_creator", Role.FactoryCreator);
    }

    function grantFactoryCreator() external {
        _buildCurrentRole("factory_creator", Role.FactoryCreator, true);
    }

    function revokeFactoryCreator() external {
        _buildCurrentRole("factory_creator", Role.FactoryCreator, false);
    }

    function queryIssuerOperator() external view {
        _queryCurrentRole("issuer_operator", Role.IssuerOperator);
    }

    function grantIssuerOperator() external {
        _buildCurrentRole("issuer_operator", Role.IssuerOperator, true);
    }

    function revokeIssuerOperator() external {
        _buildCurrentRole("issuer_operator", Role.IssuerOperator, false);
    }

    function queryMultiplierScheduler() external view {
        _queryCurrentRole("multiplier_scheduler", Role.MultiplierScheduler);
    }

    function grantMultiplierScheduler() external {
        _buildCurrentRole("multiplier_scheduler", Role.MultiplierScheduler, true);
    }

    function revokeMultiplierScheduler() external {
        _buildCurrentRole("multiplier_scheduler", Role.MultiplierScheduler, false);
    }

    function queryComplianceOperator() external view {
        _queryCurrentRole("compliance_operator", Role.ComplianceOperator);
    }

    function grantComplianceOperator() external {
        _buildCurrentRole("compliance_operator", Role.ComplianceOperator, true);
    }

    function revokeComplianceOperator() external {
        _buildCurrentRole("compliance_operator", Role.ComplianceOperator, false);
    }

    function queryTokenIssuerUpgrade() external view {
        queryTokenIssuerUpgrade(_scenarioAddress(_loadScenario("token_issuer_upgrade"), ".target"));
    }

    function upgradeTokenIssuer() external {
        _buildConfiguredIssuerUpgrade(false);
    }

    function restoreTokenIssuer() external {
        _buildConfiguredIssuerUpgrade(true);
    }

    function queryScaledTokenUpgrade() external view {
        queryScaledTokenUpgrade(_scenarioAddress(_loadScenario("scaled_token_upgrade"), ".target"));
    }

    function upgradeScaledToken() external {
        _buildConfiguredScaledTokenUpgrade(false);
    }

    function restoreScaledToken() external {
        _buildConfiguredScaledTokenUpgrade(true);
    }

    function _loadScenario(string memory name) private view returns (Scenario memory) {
        string memory path = vm.envOr("REHEARSAL_CONFIG_PATH", string("./config.rehearse.toml"));
        string memory toml = vm.readFile(path);
        require(toml.readUint(".chain_id") == block.chainid, "Rehearse: unexpected chain ID");
        return Scenario(toml, string.concat(".scenarios.", name), name);
    }

    function _buildConfiguredPause(bool paused) private {
        Scenario memory scenario = _loadScenario("pause");
        Route memory route =
            _scenarioRoute(scenario, paused ? ".route" : ".unpause_route", paused ? "pause" : "unpause");
        _buildPause(_scenarioAddress(scenario, ".target"), paused, route);
    }

    function _queryConfiguredCompliance(string memory name) private view {
        Scenario memory scenario = _loadScenario(name);
        queryCompliance(
            _scenarioAddressOrZero(scenario, ".factory"),
            _scenarioTargets(scenario),
            _scenarioAddressOrZero(scenario, ".user")
        );
    }

    function _buildConfiguredCompliance(string memory name, bool restore) private {
        Scenario memory scenario = _loadScenario(name);
        address replacement = _scenarioAddress(scenario, restore ? ".original" : ".replacement");
        _buildCompliance(
            _scenarioAddressOrZero(scenario, ".factory"),
            _scenarioTargets(scenario),
            replacement,
            _scenarioRoute(scenario, ".route", restore ? "restore" : "replace")
        );
    }

    function _queryConfiguredRole(string memory name, Role role) private view {
        Scenario memory scenario = _loadScenario(name);
        queryRole(role, _scenarioTargets(scenario), _scenarioAddress(scenario, ".account"));
    }

    function _buildConfiguredRole(string memory name, Role role, bool grant) private {
        Scenario memory scenario = _loadScenario(name);
        _buildRole(
            role,
            _scenarioTargets(scenario),
            _scenarioAddress(scenario, ".account"),
            grant,
            _scenarioRoute(scenario, ".route", grant ? "grant" : "revoke")
        );
    }

    function _buildManagedTokenCompliance(bool restore) private {
        Scenario memory scenario = _loadScenario("compliance_managed_tokens");
        (address factory, address timelock, address[] memory tokens) = _managedTokenScope(scenario);
        address original = _scenarioAddress(scenario, ".original");
        address replacement = _scenarioAddress(scenario, ".replacement");
        require(original != replacement, "Rehearse: compliance registries must differ");

        string memory prefix = _managedTokenOutputPrefix(scenario);
        bytes32 scope =
            keccak256(abi.encode(scenario.name, block.chainid, factory, timelock, tokens, original, replacement));
        bool recorded = _checkTokenBaseline(prefix, scope, restore);
        for (uint256 i; i < tokens.length; ++i) {
            address current = address(ScaledToken(tokens[i]).compliance());
            require(
                current == original || (recorded && current == replacement),
                string.concat("Rehearse: unexpected compliance registry on ", vm.toString(tokens[i]))
            );
        }

        Route memory route = _managedTokenRoute(scenario, timelock, prefix, restore ? "restore" : "replace");
        _buildCompliance(address(0), tokens, restore ? original : replacement, route);
        if (!recorded) _writeTokenBaseline(prefix, scope, factory, timelock, tokens);
    }

    function _queryCurrentRole(string memory name, Role role) private view {
        Scenario memory scenario = _loadScenario(name);
        queryRole(role, _scenarioTargets(scenario), address(0));
    }

    function _buildCurrentRole(string memory name, Role role, bool restore) private {
        Scenario memory scenario = _loadScenario(name);
        address[] memory targets = _scenarioTargets(scenario);
        string memory prefix = _managedTokenOutputPrefix(scenario);
        string memory routeName = scenario.toml.readString(string.concat(scenario.key, ".route"));
        Route memory route = _configuredRoute(scenario.toml, routeName, prefix);
        if (role == Role.MultiplierScheduler) {
            require(
                route.caller == _configuredAddress(scenario.toml, "factory_timelock"),
                "Rehearse: factory route must use the management timelock"
            );
        }

        bytes32[] memory roles = new bytes32[](targets.length);
        for (uint256 i; i < targets.length; ++i) {
            roles[i] = _role(role, targets[i]);
            _requireRole(targets[i], IAccessControl(targets[i]).getRoleAdmin(roles[i]), route.caller);
        }

        bytes32 scope =
            keccak256(abi.encode(name, block.chainid, route.safe, route.caller, route.executor, targets, roles));
        string memory path = string.concat(prefix, ".roles-baseline.json");
        bool recorded = vm.exists(path);
        address[][] memory members;
        if (recorded) {
            string memory baseline = vm.readFile(path);
            require(vm.parseJsonBytes32(baseline, ".scope") == scope, "Rehearse: role scope changed since baseline");
            members = abi.decode(vm.parseJsonBytes(baseline, ".members"), (address[][]));
        } else {
            require(!restore, "Rehearse: generate the revoke and grant batches first");
        }

        if (!restore) {
            address[][] memory current = new address[][](targets.length);
            for (uint256 i; i < targets.length; ++i) {
                IAccessControlEnumerable access = IAccessControlEnumerable(targets[i]);
                uint256 count = access.getRoleMemberCount(roles[i]);
                current[i] = new address[](count);
                for (uint256 j; j < count; ++j) {
                    current[i][j] = access.getRoleMember(roles[i], j);
                }
            }
            if (recorded) {
                require(
                    keccak256(abi.encode(current)) == keccak256(abi.encode(members)), "Rehearse: role members changed"
                );
            }
            members = current;
        }
        _writeCurrentRoleBatches(route, targets, roles, members, restore);
        if (!recorded) {
            vm.serializeUint(path, "chainId", block.chainid);
            vm.serializeAddress(path, "targets", targets);
            vm.serializeBytes(path, "members", abi.encode(members));
            vm.writeJson(vm.serializeBytes32(path, "scope", scope), path);
            console.log("wrote role baseline", path);
        }
    }

    function _writeCurrentRoleBatches(
        Route memory route,
        address[] memory targets,
        bytes32[] memory roles,
        address[][] memory members,
        bool restore
    ) private {
        require(members.length == targets.length, "Rehearse: invalid role baseline");
        uint256 count;
        for (uint256 i; i < members.length; ++i) {
            count += members[i].length;
        }
        require(count != 0, "Rehearse: no current role holders");
        address[] memory batchTargets = new address[](count);
        bytes[] memory grantData = new bytes[](count);
        bytes[] memory revokeData = new bytes[](count);
        uint256 index;
        for (uint256 i; i < targets.length; ++i) {
            for (uint256 j; j < members[i].length; ++j) {
                address member = members[i][j];
                require(member != address(0) && member != route.caller, "Rehearse: role holder cannot be restored");
                console.log("role holder", targets[i], member);
                batchTargets[index] = targets[i];
                grantData[index] = abi.encodeCall(IAccessControl.grantRole, (roles[i], member));
                revokeData[index] = abi.encodeCall(IAccessControl.revokeRole, (roles[i], member));
                ++index;
            }
        }
        string memory prefix = route.outputPrefix;
        route.outputPrefix = string.concat(prefix, "-grant");
        _writeBatch("restore-role-members", route, batchTargets, grantData);
        if (!restore) {
            route.outputPrefix = string.concat(prefix, "-revoke");
            _writeBatch("revoke-role-members", route, batchTargets, revokeData);
        }
    }

    function _managedTokenScope(Scenario memory scenario)
        private
        view
        returns (address factory, address timelock, address[] memory tokens)
    {
        factory = _scenarioAddress(scenario, ".managed_tokens_from");
        timelock = _configuredAddress(scenario.toml, "factory_timelock");
        address[] memory registered = ScaledTokenFactory(factory).getAllTokens();
        address[] memory eligible = new address[](registered.length);
        uint256 count;
        for (uint256 i; i < registered.length; ++i) {
            address token = registered[i];
            if (IAccessControl(token).hasRole(ADMIN_ROLE, timelock)) {
                eligible[count] = token;
                ++count;
            }
        }
        tokens = new address[](count);
        for (uint256 i; i < count; ++i) {
            tokens[i] = eligible[i];
        }

        console.log("Factory token count", registered.length);
        console.log("Management timelock", timelock);
        console.log("Managed token count", count);
    }

    function _managedTokenRoute(Scenario memory scenario, address timelock, string memory prefix, string memory step)
        private
        view
        returns (Route memory route)
    {
        route = _configuredRoute(scenario.toml, "factory", string.concat(prefix, "-", step));
        require(route.caller == timelock, "Rehearse: factory route must use the management timelock");
    }

    function _managedTokenOutputPrefix(Scenario memory scenario) private view returns (string memory) {
        return vm.envOr("REHEARSAL_OUTPUT_PREFIX", string.concat("./safe-txs/", scenario.name));
    }

    function _checkTokenBaseline(string memory prefix, bytes32 scope, bool restoring) private view returns (bool) {
        string memory path = string.concat(prefix, ".baseline.json");
        if (!vm.exists(path)) {
            require(!restoring, "Rehearse: missing managed token baseline");
            return false;
        }
        require(
            vm.parseJsonBytes32(vm.readFile(path), ".scope") == scope,
            "Rehearse: managed tokens or rehearsal config changed since the baseline"
        );
        return true;
    }

    function _writeTokenBaseline(
        string memory prefix,
        bytes32 scope,
        address factory,
        address timelock,
        address[] memory tokens
    ) private {
        string memory path = string.concat(prefix, ".baseline.json");
        vm.serializeUint(path, "chainId", block.chainid);
        vm.serializeUint(path, "blockNumber", block.number);
        vm.serializeAddress(path, "factory", factory);
        vm.serializeAddress(path, "timelock", timelock);
        vm.serializeAddress(path, "tokens", tokens);
        vm.writeJson(vm.serializeBytes32(path, "scope", scope), path);
        console.log("wrote baseline", path);
    }

    function _buildConfiguredIssuerUpgrade(bool restore) private {
        Scenario memory scenario = _loadScenario("token_issuer_upgrade");
        string memory migrationKey =
            string.concat(scenario.key, restore ? ".restore_migration_data" : ".migration_data");
        _buildTokenIssuerUpgrade(
            _scenarioAddress(scenario, ".target"),
            _scenarioAddress(scenario, restore ? ".original" : ".replacement"),
            scenario.toml.readBytesOr(migrationKey, ""),
            _scenarioRoute(scenario, ".route", restore ? "restore" : "upgrade")
        );
    }

    function _buildConfiguredScaledTokenUpgrade(bool restore) private {
        Scenario memory scenario = _loadScenario("scaled_token_upgrade");
        _buildScaledTokenUpgrade(
            _scenarioAddress(scenario, ".target"),
            _scenarioAddress(scenario, restore ? ".original" : ".replacement"),
            _scenarioRoute(scenario, ".route", restore ? "restore" : "upgrade")
        );
    }

    function _scenarioAddress(Scenario memory scenario, string memory field) private pure returns (address) {
        return _configuredAddress(scenario.toml, scenario.toml.readString(string.concat(scenario.key, field)));
    }

    function _scenarioAddressOrZero(Scenario memory scenario, string memory field) private view returns (address) {
        string memory name = scenario.toml.readStringOr(string.concat(scenario.key, field), "");
        return bytes(name).length == 0 ? address(0) : _configuredAddress(scenario.toml, name);
    }

    function _scenarioTargets(Scenario memory scenario) private view returns (address[] memory targets) {
        if (vm.keyExistsToml(scenario.toml, string.concat(scenario.key, ".managed_tokens_from"))) {
            (,, targets) = _managedTokenScope(scenario);
            return targets;
        }
        address factory = _scenarioAddressOrZero(scenario, ".all_tokens_from");
        if (factory != address(0)) return ScaledTokenFactory(factory).getAllTokens();
        string[] memory names =
            scenario.toml.readStringArrayOr(string.concat(scenario.key, ".targets"), new string[](0));
        targets = new address[](names.length);
        for (uint256 i; i < names.length; ++i) {
            targets[i] = _configuredAddress(scenario.toml, names[i]);
        }
    }

    function _configuredAddress(string memory toml, string memory name) private pure returns (address configured) {
        string memory key = string.concat(".addresses.", name);
        configured = toml.readAddress(key);
        require(configured != address(0), string.concat("Rehearse: fill config field ", key));
    }

    function _scenarioRoute(Scenario memory scenario, string memory field, string memory step)
        private
        view
        returns (Route memory)
    {
        string memory routeName = scenario.toml.readString(string.concat(scenario.key, field));
        string memory prefix =
            vm.envOr("REHEARSAL_OUTPUT_PREFIX", string.concat("./safe-txs/", scenario.name, "-", step));
        return _configuredRoute(scenario.toml, routeName, prefix);
    }

    function _configuredRoute(string memory toml, string memory routeName, string memory prefix)
        private
        view
        returns (Route memory)
    {
        string memory key = string.concat(".routes.", routeName);
        address safe = _configuredAddress(toml, toml.readString(string.concat(key, ".safe")));
        string memory timelockName = toml.readStringOr(string.concat(key, ".timelock"), "");
        string memory executorName = toml.readStringOr(string.concat(key, ".executor"), "");
        address timelock = bytes(timelockName).length == 0 ? address(0) : _configuredAddress(toml, timelockName);
        address executor = bytes(executorName).length == 0 ? safe : _configuredAddress(toml, executorName);
        return _makeRoute(safe, timelock, executor, prefix);
    }

    function queryPause(address registry, address[] memory tokens) public view {
        _printBlock();
        PauseRegistry pauseRegistry = PauseRegistry(registry);
        console.log("PauseRegistry", registry);
        console.log("globalPaused", pauseRegistry.globalPaused());
        _printMembers(registry, "PAUSE_ROLE", pauseRegistry.PAUSE_ROLE());
        _printMembers(registry, "UNPAUSE_ROLE", pauseRegistry.UNPAUSE_ROLE());
        for (uint256 i; i < tokens.length; ++i) {
            address token = tokens[i];
            PauseRegistry activeRegistry = PauseRegistry(address(ScaledToken(token).pauseManager()));
            console.log("ScaledToken", token);
            console.log("  active PauseRegistry", address(activeRegistry));
            console.log("  individually paused", activeRegistry.pausedTokens(token));
            console.log("  effectively paused", activeRegistry.isTokenPaused(token));
        }
    }

    function buildPause(address registry, bool paused) external {
        _buildPause(registry, paused, _route());
    }

    function _buildPause(address registry, bool paused, Route memory route) private {
        PauseRegistry target = PauseRegistry(registry);
        _requireRole(registry, paused ? target.PAUSE_ROLE() : target.UNPAUSE_ROLE(), route.caller);
        bytes4 selector = paused ? PauseRegistry.pauseGlobally.selector : PauseRegistry.unpauseGlobally.selector;
        _writeSingle(paused ? "pause-globally" : "unpause-globally", route, registry, abi.encodeWithSelector(selector));
    }

    /// @notice Pass zero for factory to inspect existing tokens only, or zero for user to omit blocklist checks.
    function queryCompliance(address factory, address[] memory tokens, address user) public view {
        _printBlock();
        if (factory != address(0)) {
            console.log("ScaledTokenFactory", factory);
            console.log("  defaultCompliance", ScaledTokenFactory(factory).defaultCompliance());
        }
        console.log("token count", tokens.length);
        for (uint256 i; i < tokens.length; ++i) {
            address token = tokens[i];
            ComplianceRegistry registry = ComplianceRegistry(address(ScaledToken(token).compliance()));
            console.log("ScaledToken", token);
            console.log("  compliance", address(registry));
            if (user != address(0)) {
                console.log("  user", user);
                console.log("  blocked for token", registry.isBlocked(token, user));
                console.log("  globally sanctioned", registry.isSanctioned(user));
            }
        }
    }

    /// @notice A nonzero factory updates the default for future tokens. Listed tokens are updated separately.
    function buildCompliance(address factory, address[] calldata tokens, address replacement) external {
        _buildCompliance(factory, tokens, replacement, _route());
    }

    function _buildCompliance(address factory, address[] memory tokens, address replacement, Route memory route)
        private
    {
        _requireCode(replacement);
        uint256 tokenOffset = factory == address(0) ? 0 : 1;
        address[] memory targets = new address[](tokens.length + tokenOffset);
        bytes[] memory data = new bytes[](targets.length);
        if (tokenOffset != 0) {
            _requireRole(factory, ADMIN_ROLE, route.caller);
            ComplianceRegistry(replacement).checkIsCompliant(factory, factory);
            targets[0] = factory;
            data[0] = abi.encodeCall(ScaledTokenFactory.setDefaultCompliance, (replacement));
        }
        for (uint256 i; i < tokens.length; ++i) {
            address token = tokens[i];
            _requireRole(token, ADMIN_ROLE, route.caller);
            ComplianceRegistry(replacement).checkIsCompliant(token, token);
            targets[i + tokenOffset] = token;
            data[i + tokenOffset] = abi.encodeCall(ScaledToken.updateCompliance, (replacement));
        }
        _writeBatch("replace-compliance", route, targets, data);
    }

    function queryRole(Role action, address[] memory targets, address account) public view {
        _printBlock();
        console.log("target count", targets.length);
        if (account != address(0)) console.log("account", account);
        for (uint256 i; i < targets.length; ++i) {
            address target = targets[i];
            bytes32 role = _role(action, target);
            IAccessControl access = IAccessControl(target);
            console.log("target", target);
            console.log("  role", vm.toString(role));
            if (account == address(0)) _printMembers(target, "  role members", role);
            else console.log("  hasRole", access.hasRole(role, account));
            _printMembers(target, "  role admin accounts", access.getRoleAdmin(role));
        }
    }

    function buildRole(Role action, address[] calldata targets, address account, bool grant) external {
        _buildRole(action, targets, account, grant, _route());
    }

    function _buildRole(Role action, address[] memory targets, address account, bool grant, Route memory route)
        private
    {
        require(account != address(0), "Rehearse: role account is zero");
        require(!grant || account != route.caller, "Rehearse: role grant to caller would revert");
        bytes[] memory data = new bytes[](targets.length);
        for (uint256 i; i < targets.length; ++i) {
            address target = targets[i];
            bytes32 role = _role(action, target);
            _requireRole(target, IAccessControl(target).getRoleAdmin(role), route.caller);
            data[i] = grant
                ? abi.encodeCall(IAccessControl.grantRole, (role, account))
                : abi.encodeCall(IAccessControl.revokeRole, (role, account));
        }
        string memory name = string.concat(grant ? "grant-role-" : "revoke-role-", vm.toString(uint256(action)));
        _writeBatch(name, route, targets, data);
    }

    function queryFactoryTokens(address factory, uint256 offset, uint256 limit) public view {
        _printBlock();
        ScaledTokenFactory target = ScaledTokenFactory(factory);
        console.log("ScaledTokenFactory", factory);
        console.log("total token count", target.tokenCount());
        address[] memory tokens = target.getTokens(offset, limit);
        for (uint256 i; i < tokens.length; ++i) {
            console.log("ScaledToken", offset + i, tokens[i]);
        }
    }

    function queryTokenIssuerUpgrade(address issuer) public view {
        _printBlock();
        ProxyAdmin admin = _proxyAdmin(issuer);
        console.log("TokenIssuer proxy", issuer);
        console.log("implementation", _addressSlot(issuer, IMPLEMENTATION_SLOT));
        console.log("ProxyAdmin", address(admin));
        console.log("ProxyAdmin owner", admin.owner());
        console.log("ProxyAdmin upgrade interface", admin.UPGRADE_INTERFACE_VERSION());
    }

    function buildTokenIssuerUpgrade(address issuer, address replacement, bytes calldata migration) external {
        _buildTokenIssuerUpgrade(issuer, replacement, migration, _route());
    }

    function _buildTokenIssuerUpgrade(address issuer, address replacement, bytes memory migration, Route memory route)
        private
    {
        _requireCode(replacement);
        require(replacement != _addressSlot(issuer, IMPLEMENTATION_SLOT), "Rehearse: implementation already active");
        ProxyAdmin admin = _proxyAdmin(issuer);
        require(admin.owner() == route.caller, "Rehearse: caller is not ProxyAdmin owner");
        require(
            keccak256(bytes(admin.UPGRADE_INTERFACE_VERSION())) == keccak256("5.0.0"),
            "Rehearse: expected ProxyAdmin 5.0.0"
        );
        _writeSingle(
            "upgrade-token-issuer",
            route,
            address(admin),
            abi.encodeCall(ProxyAdmin.upgradeAndCall, (ITransparentUpgradeableProxy(issuer), replacement, migration))
        );
    }

    function queryScaledTokenUpgrade(address factory) public view {
        _printBlock();
        ScaledTokenFactory target = ScaledTokenFactory(factory);
        UpgradeableBeacon beacon = target.beacon();
        console.log("ScaledTokenFactory", factory);
        console.log("UpgradeableBeacon", address(beacon));
        console.log("implementation", beacon.implementation());
        console.log("beacon owner", beacon.owner());
        console.log("tokens using the beacon", target.tokenCount());
        console.log("minMultiplierNotice (seconds)", target.minMultiplierNotice());
    }

    function buildScaledTokenUpgrade(address factory, address replacement) external {
        _buildScaledTokenUpgrade(factory, replacement, _route());
    }

    function _buildScaledTokenUpgrade(address factory, address replacement, Route memory route) private {
        _requireCode(replacement);
        UpgradeableBeacon beacon = ScaledTokenFactory(factory).beacon();
        require(replacement != beacon.implementation(), "Rehearse: implementation already active");
        require(beacon.owner() == route.caller, "Rehearse: caller is not beacon owner");
        console.log("replacement minMultiplierNotice (seconds)", ScaledToken(replacement).minMultiplierNotice());
        _writeSingle(
            "upgrade-scaled-token", route, address(beacon), abi.encodeCall(UpgradeableBeacon.upgradeTo, (replacement))
        );
    }

    function _role(Role action, address target) private view returns (bytes32) {
        if (action == Role.FactoryCreator) return ScaledTokenFactory(target).OPS_ROLE();
        if (action == Role.IssuerOperator) return TokenIssuer(target).OPS_ROLE();
        if (action == Role.MultiplierScheduler) return ScaledToken(target).MULTIPLIER_SCHEDULER_ROLE();
        if (action == Role.ComplianceOperator) return ComplianceRegistry(target).OPS_ROLE();
        if (action == Role.GlobalPauser) return PauseRegistry(target).PAUSE_ROLE();
        return PauseRegistry(target).UNPAUSE_ROLE();
    }

    function _printBlock() private view {
        console.log("chain ID", block.chainid);
        console.log("block number", block.number);
    }

    function _printMembers(address target, string memory label, bytes32 role) private view {
        console.log(label);
        IAccessControlEnumerable access = IAccessControlEnumerable(target);
        uint256 count = access.getRoleMemberCount(role);
        for (uint256 i; i < count; ++i) {
            console.log("   ", access.getRoleMember(role, i));
        }
    }

    function _proxyAdmin(address issuer) private view returns (ProxyAdmin) {
        _requireCode(issuer);
        address admin = _addressSlot(issuer, PROXY_ADMIN_SLOT);
        _requireCode(admin);
        return ProxyAdmin(admin);
    }

    function _addressSlot(address target, bytes32 slot) private view returns (address) {
        return address(uint160(uint256(vm.load(target, slot))));
    }

    function _requireCode(address target) private view {
        require(target.code.length != 0, string.concat("Rehearse: no code at ", vm.toString(target)));
    }

    function _requireRole(address target, bytes32 role, address account) private view {
        require(
            IAccessControl(target).hasRole(role, account),
            string.concat(
                "Rehearse: caller ",
                vm.toString(account),
                " lacks role ",
                vm.toString(role),
                " on ",
                vm.toString(target)
            )
        );
    }

    function _route() private view returns (Route memory) {
        uint256 expectedChain = vm.envOr("REHEARSAL_CHAIN_ID", block.chainid);
        require(block.chainid == expectedChain, "Rehearse: unexpected chain ID");
        address safe = vm.envAddress("REHEARSAL_SAFE");
        address timelock = vm.envOr("REHEARSAL_TIMELOCK", address(0));
        address executor = vm.envOr("REHEARSAL_EXECUTOR", safe);
        return _makeRoute(safe, timelock, executor, vm.envOr("REHEARSAL_OUTPUT_PREFIX", string("")));
    }

    function _makeRoute(address safe, address timelock, address executor, string memory outputPrefix)
        private
        view
        returns (Route memory)
    {
        _requireSafe(safe);
        return Route(safe, timelock == address(0) ? safe : timelock, executor, outputPrefix);
    }

    function _requireSafe(address safe) private view {
        _requireCode(safe);
        require(IRehearsalSafe(safe).getThreshold() != 0, "Rehearse: Safe threshold is zero");
    }

    function _writeSingle(string memory name, Route memory route, address target, bytes memory data) private {
        address[] memory targets = new address[](1);
        bytes[] memory calls = new bytes[](1);
        targets[0] = target;
        calls[0] = data;
        _writeBatch(name, route, targets, calls);
    }

    function _writeBatch(string memory name, Route memory route, address[] memory targets, bytes[] memory data)
        private
    {
        require(targets.length != 0, "Rehearse: no targets");
        string memory prefix =
            bytes(route.outputPrefix).length == 0 ? string.concat("./safe-txs/", name) : route.outputPrefix;
        if (route.safe == route.caller) {
            BatchTransactions memory transactions;
            for (uint256 i; i < targets.length; ++i) {
                _appendTransaction(transactions, targets[i], data[i]);
            }
            _write(string.concat(prefix, ".json"), name, route.safe, transactions);
            return;
        }
        _writeTimelock(name, prefix, route, targets, data);
    }

    function _writeTimelock(
        string memory name,
        string memory prefix,
        Route memory route,
        address[] memory targets,
        bytes[] memory data
    ) private {
        TimelockController timelock = TimelockController(payable(route.caller));
        _requireRole(route.caller, timelock.PROPOSER_ROLE(), route.safe);
        address executor = route.executor;
        require(executor != address(0), "Rehearse: executor is zero");
        bytes32 executorRole = timelock.EXECUTOR_ROLE();
        if (!timelock.hasRole(executorRole, address(0))) _requireRole(route.caller, executorRole, executor);

        uint256[] memory values = new uint256[](targets.length);
        uint256 delay = timelock.getMinDelay();
        bytes32 salt = vm.envOr(
            "REHEARSAL_SALT", keccak256(abi.encode(block.chainid, route, executor, vm.unixTime(), targets, data))
        );
        bytes32 id = timelock.hashOperationBatch(targets, values, data, bytes32(0), salt);
        bytes memory schedule =
            abi.encodeCall(TimelockController.scheduleBatch, (targets, values, data, bytes32(0), salt, delay));
        BatchTransactions memory scheduledTransactions;
        _appendTransaction(scheduledTransactions, route.caller, schedule);
        _write(
            string.concat(prefix, ".schedule.json"), string.concat(name, " schedule"), route.safe, scheduledTransactions
        );

        console.log("TimelockController", route.caller);
        console.log("executor", executor);
        console.log("minimum delay (seconds)", delay);
        console.log("operation ID", vm.toString(id));
    }

    function _appendTransaction(BatchTransactions memory batch, address target, bytes memory data) private pure {
        string memory separator = bytes(batch.json).length == 0 ? "" : ",";
        string memory to = vm.toString(target);
        string memory calldataHex = vm.toString(data);
        batch.json = string.concat(
            batch.json,
            separator,
            '{"to":"',
            to,
            '","value":"0","data":"',
            calldataHex,
            '","contractMethod":null,"contractInputsValues":null}'
        );
        // Safe Transaction Builder hashes sorted keys followed by their serialized values.
        batch.checksumInput = string.concat(
            batch.checksumInput,
            separator,
            '{["contractInputsValues","contractMethod","data","to","value"]null,null,"',
            calldataHex,
            '","',
            to,
            '","0",}'
        );
    }

    function _write(string memory path, string memory name, address safe, BatchTransactions memory transactions)
        private
    {
        string memory chainId = vm.toString(block.chainid);
        string memory createdAt = vm.toString(vm.unixTime());
        string memory safeAddress = vm.toString(safe);
        bytes32 checksum = keccak256(
            bytes(
                string.concat(
                    '{["chainId","createdAt","meta","transactions","version"]"',
                    chainId,
                    '",',
                    createdAt,
                    ',{["createdFromSafeAddress","description","name"]"',
                    safeAddress,
                    '","",null,},[',
                    transactions.checksumInput,
                    '],"1.0",}'
                )
            )
        );

        vm.writeFile(
            path,
            string.concat(
                '{"version":"1.0","chainId":"',
                chainId,
                '","createdAt":',
                createdAt,
                ',"meta":{"name":"',
                name,
                '","description":"","createdFromSafeAddress":"',
                safeAddress,
                '","checksum":"',
                vm.toString(checksum),
                '"},"transactions":[',
                transactions.json,
                "]}"
            )
        );
        console.log("Safe", safe);
        console.log("wrote", path);
    }
}

/// @dev Loads the shared script into the local simulation so each command can expose Forge's default run().
abstract contract RehearsalCommand is Script {
    function run() external {
        Rehearse rehearsal = Rehearse(vm.deployCode("script/Rehearse.s.sol:Rehearse"));
        _run(rehearsal);
    }

    function _run(Rehearse rehearsal) internal virtual;
}

contract QueryPause is RehearsalCommand {
    function _run(Rehearse rehearsal) internal view override {
        rehearsal.queryPause();
    }
}

contract Pause is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.pause();
    }
}

contract Unpause is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.unpause();
    }
}

contract QueryCompliance is RehearsalCommand {
    function _run(Rehearse rehearsal) internal view override {
        rehearsal.queryCompliance();
    }
}

contract QueryFactoryCompliance is RehearsalCommand {
    function _run(Rehearse rehearsal) internal view override {
        rehearsal.queryFactoryCompliance();
    }
}

contract ReplaceFactoryCompliance is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.replaceFactoryCompliance();
    }
}

contract RestoreFactoryCompliance is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.restoreFactoryCompliance();
    }
}

contract ReplaceManagedTokenCompliance is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.replaceManagedTokenCompliance();
    }
}

contract RestoreManagedTokenCompliance is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.restoreManagedTokenCompliance();
    }
}

contract QueryFactoryTokens is RehearsalCommand {
    function _run(Rehearse rehearsal) internal view override {
        rehearsal.queryFactoryTokens();
    }
}

contract QueryPauseSafe is RehearsalCommand {
    function _run(Rehearse rehearsal) internal view override {
        rehearsal.queryPauseSafe();
    }
}

contract GrantPauseSafe is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.grantPauseSafe();
    }
}

contract RevokePauseSafe is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.revokePauseSafe();
    }
}

contract QueryUnpauseSafe is RehearsalCommand {
    function _run(Rehearse rehearsal) internal view override {
        rehearsal.queryUnpauseSafe();
    }
}

contract GrantUnpauseSafe is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.grantUnpauseSafe();
    }
}

contract RevokeUnpauseSafe is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.revokeUnpauseSafe();
    }
}

contract QueryFactoryCreator is RehearsalCommand {
    function _run(Rehearse rehearsal) internal view override {
        rehearsal.queryFactoryCreator();
    }
}

contract GrantFactoryCreator is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.grantFactoryCreator();
    }
}

contract RevokeFactoryCreator is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.revokeFactoryCreator();
    }
}

contract QueryIssuerOperator is RehearsalCommand {
    function _run(Rehearse rehearsal) internal view override {
        rehearsal.queryIssuerOperator();
    }
}

contract GrantIssuerOperator is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.grantIssuerOperator();
    }
}

contract RevokeIssuerOperator is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.revokeIssuerOperator();
    }
}

contract QueryMultiplierScheduler is RehearsalCommand {
    function _run(Rehearse rehearsal) internal view override {
        rehearsal.queryMultiplierScheduler();
    }
}

contract GrantMultiplierScheduler is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.grantMultiplierScheduler();
    }
}

contract RevokeMultiplierScheduler is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.revokeMultiplierScheduler();
    }
}

contract QueryComplianceOperator is RehearsalCommand {
    function _run(Rehearse rehearsal) internal view override {
        rehearsal.queryComplianceOperator();
    }
}

contract GrantComplianceOperator is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.grantComplianceOperator();
    }
}

contract RevokeComplianceOperator is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.revokeComplianceOperator();
    }
}

contract QueryTokenIssuerUpgrade is RehearsalCommand {
    function _run(Rehearse rehearsal) internal view override {
        rehearsal.queryTokenIssuerUpgrade();
    }
}

contract UpgradeTokenIssuer is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.upgradeTokenIssuer();
    }
}

contract RestoreTokenIssuer is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.restoreTokenIssuer();
    }
}

contract QueryScaledTokenUpgrade is RehearsalCommand {
    function _run(Rehearse rehearsal) internal view override {
        rehearsal.queryScaledTokenUpgrade();
    }
}

contract UpgradeScaledToken is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.upgradeScaledToken();
    }
}

contract RestoreScaledToken is RehearsalCommand {
    function _run(Rehearse rehearsal) internal override {
        rehearsal.restoreScaledToken();
    }
}
