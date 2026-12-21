from configparser import ConfigParser
import errno
import json
import re
import selectors
import shutil
import subprocess
import sys
import time

import pytest

from backend_harness import (
    add_addresses,
    address_entry,
    cidrs,
    ip,
    links,
    run,
    set_promote_secondaries,
    stable_state,
)


pytestmark = [pytest.mark.engine, pytest.mark.apply]


def request_options(tmp_path, yaml, **options):
    return dict(name="one-shot", policy_root=str(tmp_path), yaml=yaml, **options)


def operation_arguments(report):
    assert report.get("success"), report
    return [(operation["kind"], operation["arguments"]) for operation in report["operations"]]


def assert_route_diagnostics(report, *routes):
    messages = [
        diagnostic["message"] for diagnostic in report["backend_diagnostics"]
        if diagnostic["field"] == "ipv4.routes" and diagnostic["target"]["name"] == "a"
    ]
    for prefix, table in routes:
        assert any(f"route {prefix} in table {table}" in message for message in messages), messages


def kernel_routes(namespace, prefix, table):
    return json.loads(ip(
        namespace, "-4", "-j", "route", "show", "table", str(table), "exact", prefix, "dev", "a",
    ))


def ipv4_neighbors(namespace, *selection):
    return json.loads(ip(namespace, "-4", "-j", "neigh", "show", *selection, "dev", "a"))


def ipv4_route_entries(namespace):
    output = ip(namespace, "-4", "-j", "route", "show", "table", "all", "dev", "a")
    tables = {"main": 254, "local": 255}
    entries = set()
    for route in json.loads(output):
        destination = route["dst"]
        if "/" not in destination:
            destination += "/32"
        table = route.get("table", "main")
        entries.add((
            route.get("type", "unicast"), destination, int(tables.get(table, table)),
            route.get("metric", 0), route.get("prefsrc"),
        ))
    return entries


ROUTE_EFFECT = re.compile(
    r"(Adding|Removing) (\S+) (installs|withdraws) the generated IPv4 "
    r"(unicast|local|broadcast) route (\S+) in table (\d+) with metric (\d+) "
    r"and preferred source (\S+)"
)


def assert_ipv4_route_projection(environment, tmp_path, initial, desired, operations, configured_route=None):
    (namespace,), probe = environment(engine=True)
    (oracle_namespace,), _ = environment()
    for fixture in (namespace, oracle_namespace):
        add_addresses(fixture, *initial)
        if configured_route:
            ip(fixture, "-4", "route", "add", configured_route, "dev", "a")
    options = request_options(
        tmp_path, "match: {name: a}\nipv4:\n  addresses:\n"
        + "".join(f"    - ip: {address}\n" for address in desired),
    )
    before = stable_state(namespace)
    before_routes = ipv4_route_entries(namespace)
    assert before_routes == ipv4_route_entries(oracle_namespace)
    preview = probe.request("preview_partial", **options)
    assert [(kind, args["ip"]) for kind, args in operation_arguments(preview)] == operations
    assert stable_state(namespace) == before

    # Use an independent kernel fixture to measure each operation's route effects.
    oracle_routes = before_routes
    effects = set()
    for index, (kind, address) in enumerate(operations):
        ip(oracle_namespace, "addr", "add" if kind == "add_ipv4" else "del", address, "dev", "a")
        current = ipv4_route_entries(oracle_namespace)
        effects.update((index, "installs", *route) for route in current - oracle_routes)
        effects.update((index, "withdraws", *route) for route in oracle_routes - current)
        oracle_routes = current

    ifindex = before["links"]["a"]["ifindex"]
    announced = []
    for diagnostic in preview["backend_diagnostics"]:
        if diagnostic["field"] != "ipv4.routes":
            continue
        assert diagnostic["target"]["index"] == ifindex, diagnostic
        effect = ROUTE_EFFECT.fullmatch(diagnostic["message"])
        assert effect, diagnostic
        verb, address, action, kind, destination, table, metric, source = effect.groups()
        cause = "add_ipv4" if verb == "Adding" else "remove_ipv4"
        index = operations.index((cause, address))
        announced.append((index, action, kind, destination, int(table), int(metric), source))
    assert [entry[0] for entry in announced] == sorted(entry[0] for entry in announced)
    assert len(set(announced)) == len(announced)
    assert set(announced) == effects

    applied = probe.request("apply_partial", **options)
    assert applied.get("success"), applied
    assert applied["operations"] == preview["operations"]
    assert applied["backend_diagnostics"] == preview["backend_diagnostics"]
    assert ipv4_route_entries(namespace) == oracle_routes
    assert cidrs(namespace) == cidrs(oracle_namespace)
    assert operation_arguments(probe.request("apply_partial", **options)) == []
    return before_routes, oracle_routes, effects


def dependency_errors(result):
    report = result["report"]
    assert not report["success"] and all(
        outcome["status"] != "succeeded" for outcome in report["outcomes"]
    ), result
    errors = []
    if report["request_error"]:
        errors.append(report["request_error"])
    errors.extend(outcome["error"] for outcome in report["outcomes"] if outcome["error"])
    assert errors and all(error["kind"] == "UnsupportedOperation" for error in errors), result
    return " ".join(error["message"] for error in errors)


@pytest.mark.tier1
@pytest.mark.ipv4
@pytest.mark.parametrize("ipv4", ["", "ipv4: {}\n"], ids=["ipv4-omitted", "ipv4-empty-map"])
def test_partial_satisfied_mtu_preserves_addresses(environment, tmp_path, ipv4):
    (namespace,), probe = environment(engine=True)
    add_addresses(namespace, "192.0.2.10/24", "192.0.2.11/24")
    add_addresses(namespace, "198.51.100.10/24", device="u")
    stored = tmp_path / "office.yaml"
    stored.write_text("match: {name: a}\nmtu: 1500\n", encoding="utf-8")
    stored_bytes = stored.read_bytes()
    before = stable_state(namespace)

    options = request_options(tmp_path, f"match: {{name: a}}\nmtu: 1500\n{ipv4}", priority=200)
    for command in ("preview_partial", "apply_partial"):
        result = probe.request(command, **options)
        assert operation_arguments(result) == []
        update = result["partial_update"]
        assert update["name"] == "one-shot" and update["interface"]["name"] == "a"
        assert update["fields"].get("mtu") == 1500
        assert stable_state(namespace) == before
    assert stored.read_bytes() == stored_bytes
    assert list(tmp_path.iterdir()) == [stored]


@pytest.fixture
def external_profile(tmp_path):
    assert shutil.which("nmcli"), "missing prerequisite: nmcli with offline keyfile support"
    profile = tmp_path / "external.nmconnection"
    key_reference = "pkcs11:object=netfyr-acceptance-key;type=private"
    profile.write_text(
        run(
            "nmcli", "--offline", "connection", "add", "type", "ethernet", "con-name", "external",
            "ifname", "a", "connection.autoconnect", "no", "ipv4.method", "manual",
            "ipv4.addresses", "192.0.2.10/24", "ipv4.dns", "192.0.2.53",
            "ipv4.dns-search", "example.test", "802-1x.eap", "tls",
            "802-1x.identity", "acceptance",
            "802-1x.client-cert", "pkcs11:object=netfyr-acceptance-cert;type=cert",
            "802-1x.private-key", key_reference, "802-1x.private-key-password-flags", "2",
        ),
        encoding="utf-8",
    )

    def read_profile():
        # Ask NetworkManager to parse and normalize the stored keyfile.
        result = subprocess.run(
            ["nmcli", "--offline", "connection", "modify", "connection.autoconnect", "no"],
            input=profile.read_text(encoding="utf-8"),
            capture_output=True, text=True, timeout=20,
        )
        assert result.returncode == 0, result.stderr
        settings = ConfigParser(interpolation=None)
        settings.read_string(result.stdout)
        return settings

    before = profile.read_bytes()
    settings = read_profile()
    assert settings["connection"]["interface-name"] == "a"
    assert settings["ipv4"]["dns"].rstrip(";") == "192.0.2.53"
    assert settings["ipv4"]["dns-search"].rstrip(";") == "example.test"
    assert settings["802-1x"]["eap"].rstrip(";") == "tls"
    assert settings["802-1x"]["identity"] == "acceptance"
    assert settings["802-1x"]["private-key"] == key_reference
    assert "private-key-password" not in settings["802-1x"]

    def assert_unchanged():
        assert profile.read_bytes() == before
        assert read_profile() == settings

    return assert_unchanged


@pytest.mark.tier1
def test_partial_preserves_external_profile_settings(environment, tmp_path, external_profile):
    (namespace,), probe = environment(engine=True)
    add_addresses(namespace, "192.0.2.10/24")
    policy_root = tmp_path / "policies"
    policy_root.mkdir()
    applied = probe.request(
        "apply_partial",
        **request_options(
            policy_root, "match: {name: a}\nmtu: 1500\nipv4: {addresses: [{ip: 192.0.2.11/24}]}\n",
        ),
    )
    assert {kind for kind, _ in operation_arguments(applied)} == {"add_ipv4", "remove_ipv4"}
    assert links(namespace)["a"]["mtu"] == 1500
    assert cidrs(namespace) == ["192.0.2.11/24"]
    external_profile()


@pytest.mark.tier1
@pytest.mark.mtu_topology
@pytest.mark.parametrize("ipv6_mtu", [1400, 1500], ids=["ipv6-unchanged", "ipv6-mtu-effect"])
def test_partial_changes_mtu_and_preserves_external_settings(
    environment, tmp_path, external_profile, ipv6_mtu,
):
    (namespace,), probe = environment(engine=True, mtu_topology=True)
    add_addresses(namespace, "192.0.2.10/24")
    add_addresses(namespace, "198.51.100.10/24", device="u")
    ip(namespace, "-6", "addr", "add", "2001:db8::10/64", "dev", "a", "nodad")
    run("ip", "netns", "exec", namespace, "sysctl", "-q", "-w", f"net.ipv6.conf.a.mtu={ipv6_mtu}")

    def observed_ipv6_mtu():
        return int(run("ip", "netns", "exec", namespace, "sysctl", "-n", "net.ipv6.conf.a.mtu"))

    def global_ipv6_addresses():
        output = ip(namespace, "-6", "-j", "addr", "show", "dev", "a", "scope", "global")
        return json.loads(output)[0]["addr_info"]

    before = stable_state(namespace)
    ipv6_before = global_ipv6_addresses()
    assert observed_ipv6_mtu() == ipv6_mtu
    policy_root = tmp_path / "policies"
    policy_root.mkdir()
    options = request_options(policy_root, "match: {name: a}\nmtu: 1400\n")
    preview = probe.request("preview_partial", **options)
    assert operation_arguments(preview) == [("set_mtu", {"mtu": 1400})]
    ipv6_effects = [
        diagnostic for diagnostic in preview["backend_diagnostics"]
        if diagnostic["field"] == "ipv6.mtu"
    ]
    if ipv6_mtu == 1500:
        (effect,) = ipv6_effects
        assert effect["target"]["name"] == "a"
        assert "1500" in effect["message"] and "1400" in effect["message"]
    else:
        assert ipv6_effects == []
    assert stable_state(namespace) == before
    assert observed_ipv6_mtu() == ipv6_mtu
    assert global_ipv6_addresses() == ipv6_before

    applied = probe.request("apply_partial", **options)
    assert applied.get("success"), applied
    assert applied["operations"] == preview["operations"]
    assert [outcome["status"] for outcome in applied["outcomes"]] == ["succeeded"]
    before["links"]["a"]["mtu"] = 1400
    for device in before["addresses"]:
        if device["ifname"] == "a" and "mtu" in device:
            device["mtu"] = 1400
    assert stable_state(namespace) == before
    assert observed_ipv6_mtu() == 1400
    assert global_ipv6_addresses() == ipv6_before
    assert operation_arguments(probe.request("apply_partial", **options)) == []
    assert stable_state(namespace) == before
    external_profile()


@pytest.mark.tier1
@pytest.mark.ipv4
@pytest.mark.mtu_topology
def test_partial_changes_mtu_and_manages_ipv4_together(environment, tmp_path):
    (namespace,), probe = environment(engine=True, mtu_topology=True)
    add_addresses(namespace, "192.0.2.10/24")
    add_addresses(namespace, "203.0.113.10/24", device="u")
    before = stable_state(namespace)
    options = request_options(
        tmp_path, "match: {name: a}\nmtu: 1400\nipv4: {addresses: [{ip: 198.51.100.10/24}]}\n",
    )
    preview = probe.request("preview_partial", **options)
    operations = dict(operation_arguments(preview))
    assert len(preview["operations"]) == 3 and set(operations) == {"set_mtu", "remove_ipv4", "add_ipv4"}
    assert operations["set_mtu"] == {"mtu": 1400}
    assert operations["remove_ipv4"]["ip"] == "192.0.2.10/24"
    assert operations["add_ipv4"]["ip"] == "198.51.100.10/24"
    assert stable_state(namespace) == before

    applied = probe.request("apply_partial", **options)
    assert applied.get("success"), applied
    assert applied["operations"] == preview["operations"]
    assert [outcome["status"] for outcome in applied["outcomes"]] == ["succeeded"] * 3
    after = stable_state(namespace)
    before["links"]["a"]["mtu"] = 1400
    assert after["links"] == before["links"]
    assert cidrs(namespace) == ["198.51.100.10/24"]
    assert cidrs(namespace, "u") == ["203.0.113.10/24"]
    assert operation_arguments(probe.request("apply_partial", **options)) == []
    assert stable_state(namespace) == after


@pytest.mark.tier1
@pytest.mark.ipv4
def test_partial_empty_addresses_clears_only_the_target(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    ip(namespace, "addr", "add", "192.0.2.10/24", "dev", "a", "metric", "50")
    add_addresses(namespace, "192.0.2.11/24")
    add_addresses(namespace, "198.51.100.10/24", device="u")
    before = stable_state(namespace)
    assert any(
        route.get("dst") == "192.0.2.0/24" and route.get("dev") == "a" and route.get("metric") == 50
        for route in before["routes"]
    ), before["routes"]
    routes = [("192.0.2.0/24", 254), ("192.0.2.10/32", 255)]
    for route in routes:
        assert kernel_routes(namespace, *route)
    options = request_options(tmp_path, "match: {name: a}\nipv4: {addresses: []}\n")
    preview = probe.request("preview_partial", **options)
    assert {(kind, args["ip"]) for kind, args in operation_arguments(preview)} == {
        ("remove_ipv4", "192.0.2.10/24"),
        ("remove_ipv4", "192.0.2.11/24"),
    }
    assert_route_diagnostics(preview, *routes)
    assert stable_state(namespace) == before

    applied = probe.request("apply_partial", **options)
    assert applied.get("success"), applied
    assert applied["operations"] == preview["operations"]
    after = stable_state(namespace)
    assert after["links"] == before["links"]
    for route in routes:
        assert kernel_routes(namespace, *route) == []
    assert cidrs(namespace) == []
    assert cidrs(namespace, "u") == ["198.51.100.10/24"]
    assert operation_arguments(probe.request("apply_partial", **options)) == []
    assert stable_state(namespace) == after


@pytest.mark.tier2
@pytest.mark.ipv4
@pytest.mark.parametrize("promote_secondaries", [0, 1])
def test_partial_rebuild_orders_one_prefix_and_preserves_another(
    environment, tmp_path, promote_secondaries,
):
    (namespace,), probe = environment(engine=True)
    run("ip", "netns", "exec", namespace, "sysctl", "-q", "-w", "net.ipv4.conf.all.promote_secondaries=0")
    set_promote_secondaries(namespace, promote_secondaries)
    add_addresses(
        namespace, "192.0.2.10/24", "192.0.2.11/24", "192.0.2.12/24", "198.51.100.10/24",
    )
    other_address = address_entry(namespace, "198.51.100.10/24")
    other_routes = kernel_routes(namespace, "198.51.100.0/24", 254)
    assert other_routes
    before = stable_state(namespace)
    options = request_options(
        tmp_path,
        "match: {name: a}\nipv4: {addresses: ["
        "{ip: 192.0.2.10/24}, {ip: 192.0.2.12/24}, {ip: 192.0.2.11/24}, {ip: 198.51.100.10/24}]}\n",
    )
    preview = probe.request("preview_partial", **options)
    assert [(kind, args["ip"]) for kind, args in operation_arguments(preview)] == [
        ("remove_ipv4", "192.0.2.11/24"),
        ("remove_ipv4", "192.0.2.12/24"),
        ("remove_ipv4", "192.0.2.10/24"),
        ("add_ipv4", "192.0.2.10/24"),
        ("add_ipv4", "192.0.2.12/24"),
        ("add_ipv4", "192.0.2.11/24"),
    ]
    assert stable_state(namespace) == before

    applied = probe.request("apply_partial", **options)
    assert applied.get("success"), applied
    assert applied["operations"] == preview["operations"]
    assert [cidr for cidr in cidrs(namespace) if cidr.startswith("192.0.2.")] == [
        "192.0.2.10/24", "192.0.2.12/24", "192.0.2.11/24",
    ]
    assert address_entry(namespace, "198.51.100.10/24") == other_address
    assert kernel_routes(namespace, "198.51.100.0/24", 254) == other_routes
    assert operation_arguments(probe.request("apply_partial", **options)) == []


@pytest.mark.tier2
@pytest.mark.ipv4
@pytest.mark.parametrize(("old_prefix", "new_prefix"), [(25, 24), (24, 25)])
def test_partial_prefix_change_preserves_same_ip_local_route(environment, tmp_path, old_prefix, new_prefix):
    address = "192.0.2.129"
    old = f"{address}/{old_prefix}"
    new = f"{address}/{new_prefix}"
    before, after, effects = assert_ipv4_route_projection(
        environment, tmp_path, [old], [new], [("add_ipv4", new), ("remove_ipv4", old)],
    )
    local_route = ("local", f"{address}/32", 255, 0, address)
    assert local_route in before & after
    assert all(effect[2:] != local_route for effect in effects)
    networks = {24: "192.0.2.0/24", 25: "192.0.2.128/25"}
    assert (0, "installs", "unicast", networks[new_prefix], 254, 0, address) in effects
    assert (1, "withdraws", "unicast", networks[old_prefix], 254, 0, address) in effects


@pytest.mark.tier2
@pytest.mark.ipv4
def test_partial_projects_addition_before_removing_previous_address(environment, tmp_path):
    before, after, effects = assert_ipv4_route_projection(
        environment, tmp_path, ["192.0.2.10/24"], ["198.51.100.10/24"],
        [("add_ipv4", "198.51.100.10/24"), ("remove_ipv4", "192.0.2.10/24")],
        configured_route="203.0.113.0/24",
    )
    assert ("unicast", "203.0.113.0/24", 254, 0, None) in before & after
    assert (0, "installs", "local", "198.51.100.10/32", 255, 0, "198.51.100.10") in effects
    assert (1, "withdraws", "local", "192.0.2.10/32", 255, 0, "192.0.2.10") in effects


@pytest.mark.tier2
@pytest.mark.ipv4
def test_partial_rebuild_reports_connected_route_preferred_source_change(environment, tmp_path):
    before, after, effects = assert_ipv4_route_projection(
        environment, tmp_path, ["192.0.2.10/24", "192.0.2.11/24"],
        ["192.0.2.11/24", "192.0.2.10/24"],
        [
            ("remove_ipv4", "192.0.2.11/24"),
            ("remove_ipv4", "192.0.2.10/24"),
            ("add_ipv4", "192.0.2.11/24"),
            ("add_ipv4", "192.0.2.10/24"),
        ],
    )
    old_connected = ("unicast", "192.0.2.0/24", 254, 0, "192.0.2.10")
    new_connected = ("unicast", "192.0.2.0/24", 254, 0, "192.0.2.11")
    assert old_connected in before - after and new_connected in after - before
    assert (1, "withdraws", *old_connected) in effects
    assert (2, "installs", *new_connected) in effects


@pytest.mark.tier2
@pytest.mark.ipv4
@pytest.mark.parametrize(
    ("extra", "attribute"),
    [
        pytest.param(("metric", "50"), "prefix route metric", id="prefix-route-metric"),
        pytest.param(("broadcast", "192.0.2.126"), "broadcast address", id="broadcast"),
        pytest.param(("label", "a:extra"), "address label", id="label"),
        pytest.param(("proto", "100"), "address protocol", id="protocol"),
    ],
)
def test_partial_rebuild_rejects_loss_of_retained_address_attributes(
    environment, tmp_path, extra, attribute,
):
    (namespace,), probe = environment(engine=True)
    ip(namespace, "addr", "add", "192.0.2.10/24", "dev", "a", *extra)
    add_addresses(namespace, "192.0.2.11/24", "192.0.2.12/24")
    before = stable_state(namespace)
    options = request_options(
        tmp_path,
        "match: {name: a}\nipv4: {addresses: ["
        "{ip: 192.0.2.10/24}, {ip: 192.0.2.12/24}, {ip: 192.0.2.11/24}]}\n",
    )
    for command, error_kind in (("preview_partial", "BackendDryRun"), ("apply_partial", "BackendApply")):
        result = probe.request(command, **options)
        assert result.get("engine_error") == error_kind, result
        message = dependency_errors(result)
        assert "192.0.2.10/24" in message and attribute in message, result
        assert stable_state(namespace) == before


@pytest.mark.tier1
@pytest.mark.ipv4
def test_partial_empty_addresses_retains_policy_address_and_removes_external_address(
    environment, tmp_path,
):
    (namespace,), probe = environment(engine=True)
    add_addresses(namespace, "192.0.2.10/24")
    (tmp_path / "office.yaml").write_text(
        "match: {name: a}\nipv4: {addresses: [{ip: 192.0.2.10/24}]}\n",
        encoding="utf-8",
    )
    options = request_options(tmp_path, "match: {name: a}\nipv4: {addresses: []}\n", priority=200)
    before = stable_state(namespace)
    retained = probe.request("preview_partial", **options)
    assert operation_arguments(retained) == []
    assert stable_state(namespace) == before
    (diagnostic,) = retained["diagnostics"]
    assert diagnostic["kind"] == "retained-ipv4-address", diagnostic
    assert diagnostic["interface"]["name"] == "a"
    assert diagnostic["address"] == "192.0.2.10/24"
    assert diagnostic["source"] == "office"

    # An independent writer installed this address. Its lifetime is finite.
    ip(
        namespace, "addr", "add", "198.51.100.5/24", "dev", "a",
        "valid_lft", "3600", "preferred_lft", "3600",
    )
    preview = probe.request("preview_partial", **options)
    assert [(kind, args["ip"]) for kind, args in operation_arguments(preview)] == [
        ("remove_ipv4", "198.51.100.5/24"),
    ]
    assert preview["diagnostics"] == retained["diagnostics"]
    assert set(cidrs(namespace)) == {"192.0.2.10/24", "198.51.100.5/24"}

    applied = probe.request("apply_partial", **options)
    assert applied.get("success"), applied
    assert [outcome["status"] for outcome in applied["outcomes"]] == ["succeeded"]
    assert cidrs(namespace) == ["192.0.2.10/24"]
    assert operation_arguments(probe.request("apply_partial", **options)) == []
    assert stable_state(namespace) == before


@pytest.mark.tier1
@pytest.mark.ipv4
def test_partial_address_contribution_does_not_persist(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    add_addresses(namespace, "192.0.2.10/24")
    stored = tmp_path / "office.yaml"
    stored.write_text(
        "match: {name: a}\nipv4: {addresses: [{ip: 192.0.2.10/24}]}\n",
        encoding="utf-8",
    )
    stored_bytes = stored.read_bytes()
    options = request_options(
        tmp_path, "match: {name: a}\nipv4: {addresses: [{ip: 198.51.100.10/24}]}\n",
    )
    routes = [("198.51.100.0/24", 254), ("198.51.100.10/32", 255)]
    preview = probe.request("preview_partial", **options)
    assert preview.get("success"), preview
    assert_route_diagnostics(preview, *routes)
    for route in routes:
        assert kernel_routes(namespace, *route) == []

    applied = probe.request("apply_partial", **options)
    assert [(kind, args["ip"]) for kind, args in operation_arguments(applied)] == [
        ("add_ipv4", "198.51.100.10/24"),
    ]
    assert applied["operations"] == preview["operations"]
    for route in routes:
        assert kernel_routes(namespace, *route)
    assert set(cidrs(namespace)) == {"192.0.2.10/24", "198.51.100.10/24"}
    assert operation_arguments(probe.request("apply_partial", **options)) == []
    assert stored.read_bytes() == stored_bytes
    assert list(tmp_path.iterdir()) == [stored]

    restored = probe.request("apply", policy_root=str(tmp_path))
    assert [(kind, args["ip"]) for kind, args in operation_arguments(restored)] == [
        ("remove_ipv4", "198.51.100.10/24"),
    ]
    assert cidrs(namespace) == ["192.0.2.10/24"]
    for route in routes:
        assert kernel_routes(namespace, *route) == []


@pytest.mark.tier2
def test_partial_rejects_changed_mtu_without_topology_observation(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    before = stable_state(namespace)
    options = request_options(tmp_path, "match: {name: a}\nmtu: 1400\n")
    for command, error_kind in (("preview_partial", "BackendDryRun"), ("apply_partial", "BackendApply")):
        result = probe.request(command, **options)
        assert result.get("engine_error") == error_kind, result
        message = dependency_errors(result)
        assert "MTU" in message and "topology" in message.lower(), result
        assert stable_state(namespace) == before


@pytest.mark.tier2
@pytest.mark.parametrize(
    ("dependency", "mtu", "affected_device"),
    [("IPv6", 1200, "a:"), ("VLAN", 1400, "vlan13")],
)
def test_partial_mtu_rejects_unhandled_dependencies(environment, tmp_path, dependency, mtu, affected_device):
    (namespace,), probe = environment(engine=True)
    if dependency == "IPv6":
        ip(namespace, "-6", "addr", "add", "2001:db8::10/64", "dev", "a", "nodad")
    else:
        ip(namespace, "link", "add", "link", "a", "name", "vlan13", "type", "vlan", "id", "13")
        run("ip", "netns", "exec", namespace, "sysctl", "-q", "-w", "net.ipv6.conf.vlan13.disable_ipv6=1")
        assert links(namespace)["vlan13"]["mtu"] == 1500
    before = stable_state(namespace)
    ipv6_before = json.loads(ip(namespace, "-6", "-j", "addr", "show", "dev", "a", "scope", "global"))
    options = request_options(tmp_path, f"match: {{name: a}}\nmtu: {mtu}\n")
    for command, error_kind in (("preview_partial", "BackendDryRun"), ("apply_partial", "BackendApply")):
        result = probe.request(command, **options)
        assert result.get("engine_error") == error_kind, result
        message = dependency_errors(result)
        assert dependency in message and affected_device in message, result
        assert stable_state(namespace) == before
        assert json.loads(ip(namespace, "-6", "-j", "addr", "show", "dev", "a", "scope", "global")) == ipv6_before


@pytest.mark.tier2
@pytest.mark.mtu_topology
@pytest.mark.parametrize("configured", ["interface", "route"])
def test_partial_preserves_independently_configured_ipv6_mtu(environment, tmp_path, configured):
    (namespace,), probe = environment(engine=True, mtu_topology=True)
    route = "2001:db8:ffff::/64"
    if configured == "interface":
        run("ip", "netns", "exec", namespace, "sysctl", "-q", "-w", "net.ipv6.conf.a.mtu=1450")
    else:
        ip(namespace, "-6", "route", "add", route, "dev", "a", "mtu", "1450")

    def observed_ipv6():
        mtu = run("ip", "netns", "exec", namespace, "sysctl", "-n", "net.ipv6.conf.a.mtu")
        routes = ip(namespace, "-6", "-j", "route", "show", "exact", route, "dev", "a")
        return mtu.strip(), json.loads(routes)

    before = stable_state(namespace)
    ipv6_before = observed_ipv6()
    if configured == "interface":
        assert ipv6_before == ("1450", [])
    else:
        assert ipv6_before[1] and ipv6_before[1][0]["dst"] == route
    options = request_options(tmp_path, "match: {name: a}\nmtu: 1400\n")
    for command, error_kind in (("preview_partial", "BackendDryRun"), ("apply_partial", "BackendApply")):
        result = probe.request(command, **options)
        assert result.get("engine_error") == error_kind, result
        message = dependency_errors(result)
        assert "IPv6" in message and "1450" in message, result
        if configured == "route":
            assert route in message, result
        assert stable_state(namespace) == before
        assert observed_ipv6() == ipv6_before


def attach_foreign_link(parent_namespace, child_namespace, kind, *link_options):
    ip(
        parent_namespace, "link", "add", "link", "a", "name", "upper",
        "netns", child_namespace, "type", kind, *link_options,
    )
    assert "upper" not in links(parent_namespace)
    assert links(child_namespace)["upper"]["mtu"] == 1500
    assert run("ip", "netns", "exec", parent_namespace, "ip", "netns", "list-id").strip() == ""


@pytest.mark.tier2
@pytest.mark.mtu_topology
@pytest.mark.parametrize(
    ("kind", "link_options", "mtu"),
    [("vlan", ("id", "13"), 1400), ("ipvlan", ("mode", "l2"), 1600)],
)
def test_partial_rejects_mtu_that_could_affect_other_namespaces(
    environment, tmp_path, kind, link_options, mtu,
):
    (parent_namespace,), probe = environment(engine=True, mtu_topology=True)
    (child_namespace,), _ = environment()
    attach_foreign_link(parent_namespace, child_namespace, kind, *link_options)
    parent_before = stable_state(parent_namespace)
    child_before = stable_state(child_namespace)
    options = request_options(tmp_path, f"match: {{name: a}}\nmtu: {mtu}\n")
    for command, error_kind in (("preview_partial", "BackendDryRun"), ("apply_partial", "BackendApply")):
        result = probe.request(command, **options)
        assert result.get("engine_error") == error_kind, result
        message = dependency_errors(result)
        assert "The kernel reports an upper or lower link for a." in message, result
        assert stable_state(parent_namespace) == parent_before
        assert stable_state(child_namespace) == child_before


@pytest.mark.tier2
@pytest.mark.mtu_topology
def test_partial_mtu_preserves_device_bound_packet_socket(environment, tmp_path):
    (namespace,), probe = environment(engine=True, mtu_topology=True)

    def ipv6_mtu():
        return int(run("ip", "netns", "exec", namespace, "sysctl", "-n", "net.ipv6.conf.a.mtu"))

    before = stable_state(namespace)
    assert before["links"]["a"]["mtu"] == ipv6_mtu() == 1500
    options = request_options(tmp_path, "match: {name: a}\nmtu: 1400\n")
    without_socket = probe.request("preview_partial", **options)
    assert operation_arguments(without_socket) == [("set_mtu", {"mtu": 1400})]

    consumer_code = """\
import socket
import sys

protocol = 0x88B5
with socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(protocol)) as packet:
    packet.bind(("a", protocol))
    assert packet.getsockname()[:2] == ("a", protocol)
    print("ready", flush=True)
    for _ in sys.stdin:
        assert packet.getsockname()[:2] == ("a", protocol)
        print("bound", flush=True)
"""
    with subprocess.Popen(
        ["ip", "netns", "exec", namespace, sys.executable, "-c", consumer_code],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    ) as consumer:
        try:
            with selectors.DefaultSelector() as waiter:
                waiter.register(consumer.stdout, selectors.EVENT_READ)

                def expect_reply(expected):
                    assert waiter.select(timeout=15), f"packet socket process did not report {expected}"
                    assert consumer.stdout.readline().strip() == expected, consumer.stderr.read()

                expect_reply("ready")
                preview = probe.request("preview_partial", **options)
                assert operation_arguments(preview) == [("set_mtu", {"mtu": 1400})]
                assert preview["operations"] == without_socket["operations"]
                assert stable_state(namespace) == before
                assert ipv6_mtu() == 1500

                applied = probe.request("apply_partial", **options)
                assert applied.get("success"), applied
                assert applied["operations"] == preview["operations"]
                before["links"]["a"]["mtu"] = 1400
                assert stable_state(namespace) == before
                assert ipv6_mtu() == 1400

                assert operation_arguments(probe.request("apply_partial", **options)) == []
                assert stable_state(namespace) == before
                assert ipv6_mtu() == 1400
                consumer.stdin.write("check\n")
                consumer.stdin.flush()
                expect_reply("bound")
        finally:
            consumer.stdin.close()
            try:
                assert consumer.wait(timeout=5) == 0, consumer.stderr.read()
            except subprocess.TimeoutExpired:
                consumer.kill()
                consumer.wait(timeout=5)
                raise AssertionError("packet protocol consumer did not stop after stdin closed")


@pytest.mark.tier2
@pytest.mark.mtu_topology
def test_saved_partial_mtu_plan_rechecks_new_foreign_ipvlan(environment, tmp_path):
    (parent_namespace,), probe = environment(engine=True, mtu_topology=True)
    (child_namespace,), _ = environment()
    options = request_options(tmp_path, "match: {name: a}\nmtu: 1600\n")
    before_preview = stable_state(parent_namespace)
    preview = probe.request("preview_partial", **options)
    assert operation_arguments(preview) == [("set_mtu", {"mtu": 1600})]
    assert [outcome["status"] for outcome in preview["outcomes"]] == ["would-write"]
    assert stable_state(parent_namespace) == before_preview

    attach_foreign_link(parent_namespace, child_namespace, "ipvlan", "mode", "l2")
    parent_before = stable_state(parent_namespace)
    child_before = stable_state(child_namespace)
    assert parent_before["links"]["a"]["mtu"] == child_before["links"]["upper"]["mtu"] == 1500
    rejected = probe.request("execute_saved_partial")
    assert rejected.get("success") is False, rejected
    assert rejected["succeeded"] == [] and rejected["request_error"] is None, rejected
    (failure,) = rejected["failed"]
    assert failure["context"]["kind"] == "set_mtu"
    assert failure["error"]["kind"] == "UnsupportedOperation"
    assert "The kernel reports an upper or lower link for a." in failure["error"]["message"]
    assert stable_state(parent_namespace) == parent_before
    assert stable_state(child_namespace) == child_before


@pytest.mark.tier2
@pytest.mark.mtu_topology
def test_partial_mtu_requires_network_administration_privilege(environment, tmp_path):
    (namespace,), probe = environment(engine=True, mtu_topology=True, read_only=True)
    before = stable_state(namespace)
    ipv6_before = run("ip", "netns", "exec", namespace, "sysctl", "-n", "net.ipv6.conf.a.mtu")
    options = request_options(tmp_path, "match: {name: a}\nmtu: 1400\n")
    preview = probe.request("preview_partial", **options)
    assert operation_arguments(preview) == [("set_mtu", {"mtu": 1400})]
    assert [outcome["status"] for outcome in preview["outcomes"]] == ["would-write"]
    assert stable_state(namespace) == before

    result = probe.request("apply_partial", **options)
    assert result.get("engine_error") == "BackendApply", result
    report = result["report"]
    assert report["success"] is False and report["request_error"] is None, report
    assert report["operations"] == preview["operations"]
    (outcome,) = report["outcomes"]
    assert outcome["status"] == "failed"
    assert outcome["context"]["kind"] == "set_mtu"
    assert outcome["context"]["target"]["name"] == "a"
    assert outcome["error"]["kind"] == "PermissionDenied"
    assert outcome["error"]["errno"] == errno.EPERM
    assert stable_state(namespace) == before
    assert run("ip", "netns", "exec", namespace, "sysctl", "-n", "net.ipv6.conf.a.mtu") == ipv6_before


@pytest.mark.tier2
def test_partial_rejects_unrelated_policy_drift(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    (tmp_path / "office.yaml").write_text(
        "match: {name: u}\nipv4: {addresses: [{ip: 198.51.100.10/24}]}\n",
        encoding="utf-8",
    )
    before = stable_state(namespace)
    options = request_options(
        tmp_path, "match: {name: a}\nipv4: {addresses: [{ip: 192.0.2.10/24}]}\n",
    )
    for command in ("preview_partial", "apply_partial"):
        result = probe.request(command, **options)
        message = result["error"]["message"]
        assert "u ipv4.addresses" in message, result
        assert stable_state(namespace) == before


@pytest.mark.tier2
@pytest.mark.ipv4
@pytest.mark.parametrize(
    ("destination", "metric", "route_options"),
    [
        pytest.param("203.0.113.0/24", 0, (), id="distinct-route"),
        pytest.param("192.0.2.0/24", 100, ("proto", "kernel", "scope", "link"), id="different-metric"),
    ],
)
def test_partial_address_removal_rejects_configured_route_loss(
    environment, tmp_path, destination, metric, route_options,
):
    (namespace,), probe = environment(engine=True)
    add_addresses(namespace, "192.0.2.10/24", "198.51.100.10/24")
    ip(
        namespace, "-4", "route", "add", destination, "dev", "a", "src", "192.0.2.10",
        "metric", str(metric), *route_options,
    )
    before = stable_state(namespace)
    assert any(
        route.get("dst") == destination and route.get("dev") == "a"
        and route.get("prefsrc") == "192.0.2.10" and route.get("metric", 0) == metric
        for route in before["routes"]
    ), before["routes"]
    options = request_options(
        tmp_path,
        "match: {name: a}\nipv4: {addresses: [{ip: 198.51.100.10/24}, {ip: 198.51.100.11/24}]}\n",
    )
    for command, error_kind in (("preview_partial", "BackendDryRun"), ("apply_partial", "BackendApply")):
        result = probe.request(command, **options)
        assert result.get("engine_error") == error_kind, result
        message = dependency_errors(result)
        assert "route" in message and destination in message, result
        if command == "apply_partial":
            report = result["report"]
            assert report["request_error"] is None, report
            assert len(report["outcomes"]) == 2, report
            outcomes = {outcome["context"]["kind"]: outcome for outcome in report["outcomes"]}
            assert set(outcomes) == {"remove_ipv4", "add_ipv4"}, report
            assert outcomes["remove_ipv4"]["status"] == "failed", report
            assert outcomes["add_ipv4"]["status"] == "skipped", report
            assert outcomes["add_ipv4"]["reason"]["kind"] == "preflight-failed", report
            assert outcomes["add_ipv4"]["error"] is None, report
        assert stable_state(namespace) == before


@pytest.mark.tier2
@pytest.mark.ipv4
@pytest.mark.parametrize("neighbor_kind", ["permanent", "proxy"])
def test_partial_last_ipv4_clear_rejects_configured_neighbor_loss(environment, tmp_path, neighbor_kind):
    (namespace,), probe = environment(engine=True)
    add_addresses(namespace, "192.0.2.10/24")
    neighbor = "192.0.2.99"
    if neighbor_kind == "proxy":
        ip(namespace, "-4", "neigh", "add", "proxy", neighbor, "dev", "a")
        selection = ("proxy",)
    else:
        ip(
            namespace, "-4", "neigh", "replace", neighbor, "lladdr", "02:00:00:00:00:99",
            "nud", "permanent", "dev", "a",
        )
        selection = ()
    configured = ipv4_neighbors(namespace, *selection)
    (entry,) = configured
    assert entry["dst"] == neighbor
    if neighbor_kind == "permanent":
        assert entry["lladdr"] == "02:00:00:00:00:99" and "PERMANENT" in entry["state"]

    before = stable_state(namespace)
    options = request_options(tmp_path, "match: {name: a}\nipv4: {addresses: []}\n")
    for command, error_kind in (("preview_partial", "BackendDryRun"), ("apply_partial", "BackendApply")):
        result = probe.request(command, **options)
        assert result.get("engine_error") == error_kind, result
        message = dependency_errors(result).lower()
        assert neighbor in message and "arp" in message, result
        if neighbor_kind == "proxy":
            assert "proxy" in message, result
        assert stable_state(namespace) == before
        assert ipv4_neighbors(namespace, *selection) == configured


@pytest.mark.tier2
@pytest.mark.ipv4
def test_partial_removing_one_address_preserves_permanent_neighbor(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    add_addresses(namespace, "192.0.2.10/24", "198.51.100.10/24")
    ip(
        namespace, "-4", "neigh", "replace", "192.0.2.99", "lladdr", "02:00:00:00:00:99",
        "nud", "permanent", "dev", "a",
    )
    configured = ipv4_neighbors(namespace)
    (entry,) = configured
    assert entry["dst"] == "192.0.2.99" and "PERMANENT" in entry["state"]
    options = request_options(tmp_path, "match: {name: a}\nipv4: {addresses: [{ip: 198.51.100.10/24}]}\n")
    before = stable_state(namespace)
    preview = probe.request("preview_partial", **options)
    assert [(kind, args["ip"]) for kind, args in operation_arguments(preview)] == [
        ("remove_ipv4", "192.0.2.10/24"),
    ]
    assert stable_state(namespace) == before
    assert ipv4_neighbors(namespace) == configured

    applied = probe.request("apply_partial", **options)
    assert applied.get("success"), applied
    assert applied["operations"] == preview["operations"]
    assert cidrs(namespace) == ["198.51.100.10/24"]
    assert ipv4_neighbors(namespace) == configured


@pytest.mark.tier2
@pytest.mark.ipv4
@pytest.mark.parametrize("other_prefix", [False, True])
def test_partial_last_address_clear_allows_kernel_broadcast_neighbor(
    environment, tmp_path, other_prefix,
):
    (namespace,), probe = environment(engine=True)
    address = "192.0.2.10/24"
    broadcast = "192.0.2.255"
    ip(namespace, "-4", "addr", "add", address, "broadcast", "+", "dev", "a")
    if other_prefix:
        add_addresses(namespace, "198.51.100.10/24")
    send_broadcast = """\
import socket

with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sender:
    sender.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
    sender.bind(("192.0.2.10", 0))
    sender.sendto(b"netfyr test", ("192.0.2.255", 49152))
"""
    run("ip", "netns", "exec", namespace, sys.executable, "-c", send_broadcast)
    neighbors = ipv4_neighbors(namespace, "nud", "all")
    (entry,) = [item for item in neighbors if item["dst"] == broadcast]
    assert entry["lladdr"] == "ff:ff:ff:ff:ff:ff" and "NOARP" in entry["state"]
    before = stable_state(namespace)
    options = request_options(tmp_path, "match: {name: a}\nipv4: {addresses: []}\n")
    preview = probe.request("preview_partial", **options)
    removals = [("remove_ipv4", address)]
    if other_prefix:
        removals.append(("remove_ipv4", "198.51.100.10/24"))
    assert [(kind, args["ip"]) for kind, args in operation_arguments(preview)] == removals
    assert any(
        diagnostic["field"] == "ipv4.arp" and "flushes its ARP cache" in diagnostic["message"]
        for diagnostic in preview["backend_diagnostics"]
    ), preview
    assert stable_state(namespace) == before
    assert ipv4_neighbors(namespace, "nud", "all") == neighbors

    applied = probe.request("apply_partial", **options)
    assert applied.get("success"), applied
    assert applied["operations"] == preview["operations"]
    assert cidrs(namespace) == []
    assert ipv4_neighbors(namespace, "nud", "all") == []


def finite_ipv4_replacement(tmp_path):
    return request_options(
        tmp_path,
        "match: {name: a}\nipv4:\n  addresses:\n"
        "    - ip: 192.0.2.10/24\n      valid_lft: 4\n      preferred_lft: 4\n",
    )


@pytest.mark.tier2
@pytest.mark.ipv4
def test_partial_rejects_interacting_address_expiries_before_writing(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    add_addresses(namespace, "192.0.2.10/24", "198.51.100.10/24")
    before = stable_state(namespace)
    options = request_options(
        tmp_path,
        "match: {name: a}\nipv4:\n  addresses:\n"
        "    - {ip: 192.0.2.10/24, valid_lft: 600, preferred_lft: 600}\n"
        "    - {ip: 198.51.100.10/24, valid_lft: 600, preferred_lft: 600}\n",
    )
    for command, error_kind in (("preview_partial", "BackendDryRun"), ("apply_partial", "BackendApply")):
        result = probe.request(command, **options)
        assert result.get("engine_error") == error_kind, result
        message = dependency_errors(result)
        assert "Cannot schedule expiry" in message and "could change the route or ARP effects" in message
        assert stable_state(namespace) == before


@pytest.mark.tier2
@pytest.mark.ipv4
@pytest.mark.parametrize("dependent", ["default-route", "permanent-arp"])
def test_partial_rejects_address_expiry_with_configured_dependents(environment, tmp_path, dependent):
    (namespace,), probe = environment(engine=True)
    add_addresses(namespace, "192.0.2.10/24")
    if dependent == "default-route":
        ip(namespace, "-4", "route", "add", "default", "via", "192.0.2.1", "dev", "a")
        assert any(route["dst"] == "default" for route in stable_state(namespace)["routes"])
    else:
        ip(
            namespace, "-4", "neigh", "replace", "192.0.2.99", "lladdr", "02:00:00:00:00:99",
            "nud", "permanent", "dev", "a",
        )
        (entry,) = ipv4_neighbors(namespace)
        assert entry["dst"] == "192.0.2.99" and "PERMANENT" in entry["state"]

    before = stable_state(namespace)
    neighbors = ipv4_neighbors(namespace, "nud", "all")
    options = finite_ipv4_replacement(tmp_path)
    for command, error_kind in (("preview_partial", "BackendDryRun"), ("apply_partial", "BackendApply")):
        result = probe.request(command, **options)
        assert result.get("engine_error") == error_kind, result
        message = dependency_errors(result).lower()
        assert "expir" in message, result
        if dependent == "default-route":
            assert "route" in message and ("0.0.0.0/0" in message or "default" in message), result
        else:
            assert "arp" in message and "192.0.2.99" in message, result
        assert stable_state(namespace) == before
        assert ipv4_neighbors(namespace, "nud", "all") == neighbors


@pytest.mark.tier2
@pytest.mark.ipv4
def test_partial_previews_scheduled_ipv4_expiry_and_cache_effects(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    address = "192.0.2.10/24"
    add_addresses(namespace, address)
    ip(
        namespace, "-4", "neigh", "replace", "192.0.2.99", "lladdr", "02:00:00:00:00:99",
        "nud", "stale", "dev", "a",
    )
    before = stable_state(namespace)
    neighbors = ipv4_neighbors(namespace, "nud", "all")
    (entry,) = neighbors
    assert entry["dst"] == "192.0.2.99" and "STALE" in entry["state"]
    options = finite_ipv4_replacement(tmp_path)
    preview = probe.request("preview_partial", **options)
    assert operation_arguments(preview) == [
        ("replace_ipv4", {"ip": address, "valid_lft": 4, "preferred_lft": 4}),
    ]
    messages = [
        diagnostic["message"].lower() for diagnostic in preview["backend_diagnostics"]
        if diagnostic["target"]["name"] == "a"
    ]
    for route in ("192.0.2.0/24", "192.0.2.10/32"):
        assert any(
            "expir" in message and "withdraw" in message and route in message for message in messages
        ), messages
    assert any("expir" in message and "arp cache" in message for message in messages), messages
    assert stable_state(namespace) == before
    assert ipv4_neighbors(namespace, "nud", "all") == neighbors

    applied = probe.request("apply_partial", **options)
    assert applied.get("success"), applied
    assert applied["operations"] == preview["operations"]
    assert 0 < address_entry(namespace, address)["valid_life_time"] <= 4
    started = time.monotonic()
    deadline = started + 10
    while True:
        observed = (cidrs(namespace), ipv4_route_entries(namespace), ipv4_neighbors(namespace, "nud", "all"))
        if observed == ([], set(), []):
            break
        now = time.monotonic()
        assert now < deadline, (
            f"Expected IPv4 expiry to clear address, routes and ARP cache after {now - started:.2f}s. "
            f"Last observation was {observed}"
        )
        time.sleep(0.1)
    assert links(namespace)["a"]["mtu"] == before["links"]["a"]["mtu"]


@pytest.mark.tier2
@pytest.mark.ipv4
def test_partial_rejects_finite_preferred_lifetime_on_permanent_ipv4_address(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    before = stable_state(namespace)
    invalid = "198.51.100.10/24"
    options = request_options(
        tmp_path,
        "match: {name: a}\nipv4:\n  addresses:\n"
        "    - ip: 192.0.2.10/24\n"
        f"    - ip: {invalid}\n      valid_lft: 4294967295\n      preferred_lft: 120\n",
    )
    for command, error_kind in (("preview_partial", "BackendDryRun"), ("apply_partial", "BackendApply")):
        result = probe.request(command, **options)
        assert result.get("engine_error") == error_kind, result
        message = dependency_errors(result)
        assert invalid in message and "preferred lifetime" in message and "infinite" in message, result
        assert stable_state(namespace) == before


@pytest.mark.tier2
@pytest.mark.ipv4
def test_partial_adds_loopback_prefix_ipv4_with_global_scope_on_veth(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    address = "127.0.0.2/32"
    before = stable_state(namespace)
    options = request_options(tmp_path, f"match: {{name: a}}\nipv4: {{addresses: [{{ip: {address}}}]}}\n")
    preview = probe.request("preview_partial", **options)
    assert [(kind, args["ip"]) for kind, args in operation_arguments(preview)] == [
        ("add_ipv4", address),
    ]
    assert stable_state(namespace) == before
    local_route = ("local", address, 255, 0, "127.0.0.2")
    assert local_route not in ipv4_route_entries(namespace)

    applied = probe.request("apply_partial", **options)
    assert applied.get("success"), applied
    assert applied["operations"] == preview["operations"]
    assert cidrs(namespace) == [address]
    assert address_entry(namespace, address)["scope"] == "global"
    assert local_route in ipv4_route_entries(namespace)
    after = stable_state(namespace)
    assert operation_arguments(probe.request("apply_partial", **options)) == []
    assert stable_state(namespace) == after


@pytest.mark.tier2
@pytest.mark.ipv4
def test_partial_query_document_keeps_explicit_addresses_managed(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    add_addresses(namespace, "192.0.2.10/24")
    query = probe.request("query", selector={"name": "a"})
    assert "yaml" in query, query
    add_addresses(namespace, "198.51.100.5/24")

    applied = probe.request("apply_partial", **request_options(tmp_path, query["yaml"]))
    assert [(kind, args["ip"]) for kind, args in operation_arguments(applied)] == [
        ("remove_ipv4", "198.51.100.5/24"),
    ]
    assert links(namespace)["a"]["mtu"] == 1500
    assert cidrs(namespace) == ["192.0.2.10/24"]


@pytest.mark.tier2
@pytest.mark.ipv4
def test_partial_previewed_removal_rejects_replacement_target(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    add_addresses(namespace, "192.0.2.10/24")
    options = request_options(tmp_path, "match: {name: a}\nipv4: {addresses: []}\n")
    preview = probe.request("preview_partial", **options)
    assert [kind for kind, _ in operation_arguments(preview)] == ["remove_ipv4"]

    original = links(namespace)["a"]
    ip(namespace, "link", "del", "dev", "a")
    ip(
        namespace, "link", "add", "name", "a", "index", str(original["ifindex"]),
        "address", original["address"], "type", "veth", "peer", "name", "b",
    )
    replacement = links(namespace)["a"]
    assert (replacement["ifindex"], replacement["address"]) == (original["ifindex"], original["address"])
    add_addresses(namespace, "192.0.2.10/24")
    before = stable_state(namespace)
    report = probe.request("execute_saved_partial")
    assert report.get("success") is False, report
    assert report["succeeded"] == []
    errors = [entry["error"] for entry in report["failed"]]
    if report["request_error"]:
        errors.append(report["request_error"])
    assert {error["kind"] for error in errors} == {"StaleState"}, report
    assert stable_state(namespace) == before


@pytest.mark.tier2
@pytest.mark.ipv4
@pytest.mark.parametrize("attributes", [
    ("broadcast", "192.0.2.254"),
    ("metric", "99"),
], ids=["broadcast", "metric"])
def test_saved_partial_removal_rejects_recreated_address_attributes(environment, tmp_path, attributes):
    (namespace,), probe = environment(engine=True)
    address = "192.0.2.10/24"
    add_addresses(namespace, address)
    options = request_options(tmp_path, "match: {name: a}\nipv4: {addresses: []}\n")
    preview = probe.request("preview_partial", **options)
    assert [(kind, args["ip"]) for kind, args in operation_arguments(preview)] == [
        ("remove_ipv4", address),
    ]

    ip(namespace, "addr", "del", address, "dev", "a")
    ip(namespace, "addr", "add", address, *attributes, "dev", "a")
    before = stable_state(namespace)
    report = probe.request("execute_saved_partial")
    assert report.get("success") is False, report
    assert report["succeeded"] == [] and report["request_error"]["kind"] == "StaleState", report
    assert stable_state(namespace) == before


@pytest.mark.tier2
@pytest.mark.ipv4
@pytest.mark.mtu_topology
def test_saved_partial_mtu_revalidates_initially_satisfied_address_clear(environment, tmp_path):
    (namespace,), probe = environment(engine=True, mtu_topology=True)
    options = request_options(tmp_path, "match: {name: a}\nmtu: 1600\nipv4: {addresses: []}\n")
    preview = probe.request("preview_partial", **options)
    assert operation_arguments(preview) == [("set_mtu", {"mtu": 1600})]

    add_addresses(namespace, "192.0.2.10/24")
    before = stable_state(namespace)
    report = probe.request("execute_saved_partial")
    assert report.get("success") is False, report
    assert report["succeeded"] == [] and report["request_error"]["kind"] == "StaleState", report
    assert stable_state(namespace) == before


@pytest.mark.tier2
@pytest.mark.ipv4
@pytest.mark.parametrize("change", ["remove-permanent", "add-secondary"])
def test_partial_revalidates_existing_ipv4_expiry(environment, tmp_path, change):
    (namespace,), probe = environment(engine=True)
    lease = "192.0.2.10/24"
    ip(namespace, "addr", "add", lease, "dev", "a", "valid_lft", "600", "preferred_lft", "600")
    if change == "remove-permanent":
        add_addresses(namespace, "198.51.100.10/24")
        ip(namespace, "-4", "route", "add", "default", "via", "192.0.2.1", "dev", "a")
        ip(namespace, "neigh", "add", "192.0.2.99", "lladdr", "02:00:00:00:00:99", "nud", "permanent", "dev", "a")
        wanted_secondary = ""
    else:
        wanted_secondary = "    - ip: 192.0.2.11/24\n"

    before = (cidrs(namespace), ipv4_route_entries(namespace), ipv4_neighbors(namespace))
    for command, error_kind in (("preview_partial", "BackendDryRun"), ("apply_partial", "BackendApply")):
        lifetime = address_entry(namespace, lease)["valid_life_time"]
        options = request_options(
            tmp_path,
            "match: {name: a}\nipv4:\n  addresses:\n"
            f"    - {{ip: {lease}, valid_lft: {lifetime}, preferred_lft: {lifetime}}}\n"
            + wanted_secondary,
        )
        result = probe.request(command, **options)
        assert result.get("engine_error") == error_kind, result
        assert "expir" in dependency_errors(result).lower(), result
        assert (cidrs(namespace), ipv4_route_entries(namespace), ipv4_neighbors(namespace)) == before


@pytest.mark.tier2
@pytest.mark.ipv4
def test_partial_expiry_preserves_preexisting_kernel_protocol_route(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    address = "192.0.2.10"
    route = "192.0.2.0/24"
    add_addresses(namespace, f"{address}/32")
    ip(namespace, "-4", "route", "add", route, "dev", "a", "proto", "kernel", "scope", "link", "src", address)
    before = stable_state(namespace)
    assert len(kernel_routes(namespace, route, "main")) == 1
    options = request_options(
        tmp_path,
        "match: {name: a}\nipv4:\n  addresses:\n"
        f"    - ip: {address}/32\n"
        f"    - {{ip: {address}/24, valid_lft: 600, preferred_lft: 600}}\n",
    )
    for command, error_kind in (("preview_partial", "BackendDryRun"), ("apply_partial", "BackendApply")):
        result = probe.request(command, **options)
        assert result.get("engine_error") == error_kind, result
        message = dependency_errors(result).lower()
        assert f"configured ipv4 route {route}" in message, result
        assert stable_state(namespace) == before


@pytest.mark.tier2
@pytest.mark.ipv4
def test_partial_rejects_linkdown_rebuild_before_removal(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    add_addresses(namespace, "192.0.2.10/24", "192.0.2.11/24")
    ip(namespace, "link", "set", "dev", "b", "down")
    run("ip", "netns", "exec", namespace, "sysctl", "-qw", "net.ipv4.conf.a.ignore_routes_with_linkdown=1")
    assert "LOWER_UP" not in links(namespace)["a"]["flags"]
    before = stable_state(namespace)
    options = request_options(
        tmp_path,
        "match: {name: a}\nipv4:\n  addresses:\n    - ip: 192.0.2.11/24\n    - ip: 192.0.2.10/24\n",
    )
    for command, error_kind in (("preview_partial", "BackendDryRun"), ("apply_partial", "BackendApply")):
        result = probe.request(command, **options)
        assert result.get("engine_error") == error_kind, result
        assert "carrier" in dependency_errors(result).lower(), result
        assert stable_state(namespace) == before


@pytest.mark.tier2
@pytest.mark.ipv4
def test_partial_replaces_one_address_when_carrier_is_down(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    old = "192.0.2.10/24"
    new = "192.0.2.11/24"
    add_addresses(namespace, old)
    ip(namespace, "link", "set", "dev", "b", "down")
    run(
        "ip", "netns", "exec", namespace, "sysctl", "-qw",
        "net.ipv4.conf.all.ignore_routes_with_linkdown=0",
        "net.ipv4.conf.a.ignore_routes_with_linkdown=0",
    )
    flags = links(namespace)["a"]["flags"]
    assert "UP" in flags and "LOWER_UP" not in flags
    before = stable_state(namespace)
    options = request_options(tmp_path, f"match: {{name: a}}\nipv4:\n  addresses:\n    - ip: {new}\n")
    preview = probe.request("preview_partial", **options)
    assert [(kind, args["ip"]) for kind, args in operation_arguments(preview)] == [
        ("remove_ipv4", old), ("add_ipv4", new),
    ]
    assert stable_state(namespace) == before

    applied = probe.request("apply_partial", **options)
    assert applied.get("success"), applied
    assert applied["operations"] == preview["operations"]
    assert cidrs(namespace) == [new]
    (route,) = kernel_routes(namespace, "192.0.2.0/24", "main")
    assert route["prefsrc"] == "192.0.2.11"
    assert links(namespace)["a"]["flags"] == flags


@pytest.mark.tier2
@pytest.mark.ipv4
def test_partial_zero_first_octet_projects_connected_and_broadcast_routes(environment, tmp_path):
    address = "0.1.2.3/24"
    _, routes, _ = assert_ipv4_route_projection(
        environment, tmp_path, [], [address], [("add_ipv4", address)],
    )
    assert ("unicast", "0.1.2.0/24", 254, 0, "0.1.2.3") in routes
    assert ("broadcast", "0.1.2.255/32", 255, 0, "0.1.2.3") in routes


@pytest.mark.tier2
@pytest.mark.ipv4
@pytest.mark.parametrize("command,error_kind", [
    ("preview_partial", "BackendDryRun"),
    ("apply_partial", "BackendApply"),
])
def test_partial_rejects_making_secondary_permanent_under_finite_primary(
    environment, tmp_path, command, error_kind,
):
    (namespace,), probe = environment(engine=True)
    primary = "192.0.2.10/24"
    secondary = "192.0.2.11/24"
    run("ip", "netns", "exec", namespace, "sysctl", "-qw", "net.ipv4.conf.all.promote_secondaries=0")
    set_promote_secondaries(namespace, 0)
    ip(namespace, "addr", "add", primary, "dev", "a", "valid_lft", "600", "preferred_lft", "600")
    ip(namespace, "addr", "add", secondary, "dev", "a", "valid_lft", "60", "preferred_lft", "60")
    assert address_entry(namespace, secondary)["secondary"]
    before = (cidrs(namespace), ipv4_route_entries(namespace))
    lifetime = address_entry(namespace, primary)["valid_life_time"]
    options = request_options(
        tmp_path,
        "match: {name: a}\nipv4:\n  addresses:\n"
        f"    - {{ip: {primary}, valid_lft: {lifetime}, preferred_lft: {lifetime}}}\n"
        f"    - ip: {secondary}\n",
    )
    result = probe.request(command, **options)
    assert result.get("engine_error") == error_kind, result
    message = dependency_errors(result).lower()
    assert "expir" in message and primary in message, result
    assert (cidrs(namespace), ipv4_route_entries(namespace)) == before
    assert 0 < address_entry(namespace, secondary)["valid_life_time"] <= 60
