import json

import aiohttp
import pytest

from event_bus_test_client import BusControlRejected, Interest, worker_bus

from owned_utility_tests import ALPHA_BODY, ALPHA_FILE, BETA_BODY, BETA_FILE, utility_engine

EXPECTED_DOCS = {"kg-alpha": "doc_code", "kg-beta": "doc_decision"}


def doc_nodes(data):
    nodes = {n["id"]: n for n in data["nodes"] if n["node_type"].startswith("doc")}
    assert {k: v["node_type"] for k, v in nodes.items()} == EXPECTED_DOCS, data["nodes"]
    return nodes


@pytest.mark.asyncio
async def test_seeded_graph_structure(utility_engine):
    data = await utility_engine.graph()
    stats = data["stats"]
    assert stats["doc_count"] == 2 and stats["active_docs"] == 2, stats
    nodes = doc_nodes(data)
    assert nodes["kg-alpha"]["title"] == "Utility Alpha Knowledge"
    assert nodes["kg-alpha"]["file_path"] == str(utility_engine.knowledge / "alpha.md")
    edges = {(e["source"], e["target"], e["edge_type"]) for e in data["edges"]}
    assert ("kg-alpha", "kg-beta", "links_to") in edges, edges
    assert ("kg-alpha", "tag:component:utility-shared", "tagged_with") in edges, edges
    assert ("kg-beta", "tag:component:utility-shared", "tagged_with") in edges, edges
    assert ("kg-alpha", "entity:UtilityAlphaEntity", "mentions") in edges, edges
    assert ("kg-beta", "entity:UtilityBetaEntity", "mentions") in edges, edges
    assert ("kg-alpha", f"file:{ALPHA_FILE}", "references_file") in edges, edges
    assert ("kg-beta", f"file:{BETA_FILE}", "references_file") in edges, edges
    assert stats["edge_count"] == len(data["edges"]), stats


@pytest.mark.asyncio
async def test_knowledge_graph_without_content(utility_engine):
    data = await utility_engine.graph()
    for node in doc_nodes(data).values():
        assert "content" not in node, f"Node {node['id']} should not have content by default"


@pytest.mark.asyncio
async def test_retired_graph_route_rejects_content_query(utility_engine):
    async with utility_engine.client() as client:
        for selector in ("0", "1", "yes"):
            response = await client.get("/knowledge-graph", params={"include_content": selector})
            assert response.status_code == 404, response.text
            assert "KG_ALPHA_BODY_MARKER" not in response.text


@pytest.mark.asyncio
async def test_document_bodies_are_available_through_read_memory(utility_engine):
    nodes = doc_nodes(await utility_engine.graph())
    async with utility_engine.client() as client:
        for identifier, expected in [("kg-alpha", ALPHA_BODY), ("kg-beta", BETA_BODY)]:
            response = await client.post("/knowledge/read-memory", json={"file_path": nodes[identifier]["file_path"]})
            assert response.status_code == 200, response.text
            assert response.json()["content"].strip() == expected


@pytest.mark.asyncio
async def test_graph_subscription_rejects_an_inline_content_selector(utility_engine):
    async with aiohttp.ClientSession() as session:
        async with worker_bus(session, utility_engine.base_url) as bus:
            with pytest.raises(BusControlRejected) as error:
                await bus.subscribe(Interest("codeintel.status", variant="knowledge-graph-eyJpbmNsdWRlX2NvbnRlbnQiOnRydWV9"))
    assert "invalid_scope" in str(error.value)


@pytest.mark.asyncio
async def test_metadata_snapshot_does_not_transfer_document_bodies(utility_engine):
    graph = await utility_engine.graph()
    nodes = doc_nodes(graph)
    payload = json.dumps(graph)
    assert all("content" not in node for node in graph["nodes"])
    assert "KG_ALPHA_BODY_MARKER" not in payload and "KG_BETA_BODY_MARKER" not in payload
    assert all(node["file_path"] for node in nodes.values())
