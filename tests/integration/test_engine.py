import pytest

from backend_harness import add_addresses, cidrs, ip, links, stable_state


@pytest.mark.engine
@pytest.mark.tier1
@pytest.mark.apply
@pytest.mark.ipv4
def test_engine_preview_apply_and_reapply(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    ip(namespace, "link", "set", "dev", "a", "mtu", "1500")
    add_addresses(namespace, "198.51.100.1/24", device="u")
    (tmp_path / "static.yaml").write_text(
        "kind: policy\n"
        "name: static\n"
        "match:\n  name: a\n"
        "mtu: 1400\n"
        "ipv4:\n  addresses:\n    - ip: 192.0.2.1/24\n",
        encoding="utf-8",
    )
    options = dict(policy_root=str(tmp_path))
    before = stable_state(namespace)
    preview = probe.request("preview", **options)
    assert preview.get("schema_version") == 1 and preview.get("success"), preview
    assert {operation["kind"] for operation in preview["operations"]} == {"set_mtu", "add_ipv4"}
    assert [outcome["status"] for outcome in preview["outcomes"]] == ["would-write", "would-write"]
    assert stable_state(namespace) == before

    applied = probe.request("apply", **options)
    assert applied.get("schema_version") == 1 and applied.get("success"), applied
    assert applied["operations"] == preview["operations"]
    assert [outcome["status"] for outcome in applied["outcomes"]] == ["succeeded", "succeeded"]
    after = stable_state(namespace)
    assert after["links"]["a"] == dict(before["links"]["a"], mtu=1400)
    assert {name: link for name, link in after["links"].items() if name != "a"} == {
        name: link for name, link in before["links"].items() if name != "a"
    }
    assert [item for item in after["addresses"] if item["ifname"] != "a"] == [
        item for item in before["addresses"] if item["ifname"] != "a"
    ]
    assert [route for route in after["routes"] if route.get("dev") != "a"] == [
        route for route in before["routes"] if route.get("dev") != "a"
    ]
    assert cidrs(namespace) == ["192.0.2.1/24"]

    reapplied = probe.request("apply", **options)
    assert reapplied.get("success"), reapplied
    assert reapplied["operations"] == []
    assert reapplied["outcomes"] == []
    assert stable_state(namespace) == after


@pytest.mark.engine
@pytest.mark.tier2
@pytest.mark.apply
def test_engine_preview_reports_failure_and_apply_continues(environment, tmp_path):
    (namespace,), probe = environment(engine=True)
    ip(namespace, "link", "set", "dev", "a", "mtu", "1500")
    (tmp_path / "static.yaml").write_text(
        "- kind: policy\n"
        "  name: unsupported\n"
        "  match:\n    name: lo\n"
        "  mtu: 1400\n"
        "- kind: policy\n"
        "  name: independent\n"
        "  match:\n    name: a\n"
        "  mtu: 1400\n",
        encoding="utf-8",
    )
    options = dict(policy_root=str(tmp_path))
    before = stable_state(namespace)
    preview_error = probe.request("preview", **options)
    assert preview_error.get("engine_error") == "BackendDryRun", preview_error
    preview = preview_error["report"]
    assert preview.get("success") is False, preview
    assert [outcome["context"]["target"]["name"] for outcome in preview["outcomes"]] == ["lo", "a"]
    failed, independent = preview["outcomes"]
    assert failed["status"] == "failed" and failed["error"]["kind"] == "UnsupportedEntityType"
    assert independent["status"] == "would-write"
    assert stable_state(namespace) == before

    apply_error = probe.request("apply", **options)
    assert apply_error.get("engine_error") == "BackendApply", apply_error
    applied = apply_error["report"]
    assert applied.get("success") is False, applied
    assert applied["operations"] == preview["operations"]
    failed, independent = applied["outcomes"]
    assert failed["status"] == "failed" and failed["error"]["kind"] == "UnsupportedEntityType"
    assert independent["status"] == "succeeded"
    before["links"]["a"]["mtu"] = 1400
    assert stable_state(namespace) == before


@pytest.mark.engine
@pytest.mark.tier1
@pytest.mark.query
@pytest.mark.ipv4
def test_engine_query_matches_kernel_and_selector_contract(environment):
    (namespace,), probe = environment(engine=True)
    ip(namespace, "link", "set", "dev", "a", "mtu", "1472")
    add_addresses(namespace, "192.0.2.7/24", "192.0.2.1/24")
    expected_mtu = links(namespace)["a"]["mtu"]
    expected_addresses = cidrs(namespace)
    result = probe.request("query", selector={"name": "a"})
    assert [item["name"] for item in result.get("interfaces", [])] == ["a"], result
    item = result["interfaces"][0]
    assert item["fields"]["mtu"] == expected_mtu
    assert [entry["ip"] for entry in item["fields"]["ipv4"]["addresses"]] == expected_addresses
    yaml = result["yaml"]
    assert {"name: a", "type: ethernet", f"mtu: {expected_mtu}", "ipv4:"} <= set(yaml.splitlines())
    assert "match:" not in yaml
    assert expected_addresses[0] in yaml and expected_addresses[1] in yaml
    assert yaml.index(expected_addresses[0]) < yaml.index(expected_addresses[1])

    missing = probe.request("query", selector={"name": "nonexistent"})
    assert missing.get("error", {}).get("kind") == "NotFound", missing
    empty = probe.request("query", selector={"driver": "nonexistent"})
    assert empty.get("interfaces") == [] and empty.get("yaml", "").strip() == "[]", empty
