#!/usr/bin/env python3
"""Unit tests for the two-source join (plan open-webui-to-host-c WP-2): `openwebui_sync/served_config.py` (the stdlib line
parser of a node's served config), `openwebui_sync/sources.py` (classification by in-repo declarations, the join, and
declaration-authorized retention) and `client.fetch_offered_ids`. Fixtures only: every declaration and served config is built by the test (the one live read is a
shape-only parse of the real served configs), and Open WebUI is the in-memory `_FakeOpenWebUI`. No call reaches Open WebUI, the
router or the llama tier.

Run all split modules: python3 -m unittest discover -s scripts -p 'test_sync_*.py' -v
This module alone: cd scripts && python3 -m unittest test_sync_sources -v
"""

import contextlib
import importlib.util
import io
import sys
import unittest
from pathlib import Path

from sync_test_helpers import (
    PREFIX,
    _FakeOpenWebUI,
    _RecordingHttp,
    _chat_entry,
    _decl_tree,
    _metadata,
    _node_files,
    _policy,
    _serving_policy,
    _write_json_once,
)

MODULE_PATH = Path(__file__).resolve().parent / "sync-openwebui-capabilities.py"
_spec = importlib.util.spec_from_file_location("sync_openwebui_capabilities", MODULE_PATH)
sync = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = sync
_spec.loader.exec_module(sync)  # type: ignore[union-attr]

REPO = Path(__file__).resolve().parent.parent

LFM3 = PREFIX + "lfm3-1.7b-qadq4-kvf16"
QWEN4 = PREFIX + "qwen4-35b-a3b-iq2xxs-kvq8"
CODER = PREFIX + "qwen4-35b-a3b-iq2xxs-mtp-c256k-kvq4"
BGE_M3 = PREFIX + "bge-m3"
UTILITY = [
    {"id": "bge-m3", "kind": "embedding", "maxInputTokens": 8192},
    {"id": "bge-reranker-v2", "kind": "rerank", "maxInputTokens": 8192},
    {"id": "bge-small", "kind": "embedding", "maxInputTokens": 512},
]
QWEN4_EFFORT = {"low": {"reasoning_effort": "low"}, "high": {"reasoning_effort": "medium"}}


TOWER_CONFIG_MODELS = {
    "Qwen4-35B-A3B-UD-IQ2_XXS": (
        "Fixture Qwen4 35B",
        _metadata(context_length=131072, vision=True, sampling={"temperature": 0.7, "top_k": 20}, quant="IQ2_XXS"),
    ),
    "Qwen4-35B-A3B-UD-IQ2_XXS-coder": ("Fixture Qwen4 coder", _metadata(context_length=262144, sampling={"temperature": 0.2})),
}
BLUEBOX_CONFIG_MODELS = {
    "LFM3-1.7B-QAD-Q4_0": (
        "Fixture LFM3 1.7B",
        _metadata(context_length=65536, sampling={"temperature": 0.1, "top_k": 50, "repetition_penalty": 1.1}, quant="Q4_0"),
    ),
}


def _production_nodes(lfm3_visible=True):
    """Both nodes' declarations in the production shape, every fact stated here: the chat ids, a utility set and served configs
    built by `_node_files`. Visibility is policy input (`openwebui=`), not a catalog tag."""
    tower = _node_files(
        chat=[
            _chat_entry("qwen4-35b-a3b-iq2xxs-kvq8", "Qwen4-35B-A3B-UD-IQ2_XXS", QWEN4_EFFORT),
            _chat_entry("qwen4-35b-a3b-iq2xxs-mtp-c256k-kvq4", "Qwen4-35B-A3B-UD-IQ2_XXS-coder", QWEN4_EFFORT),
        ],
        utility=UTILITY,
        config=TOWER_CONFIG_MODELS,
        openwebui=["qwen4-35b-a3b-iq2xxs-kvq8"],
    )
    host-c = _node_files(
        chat=[_chat_entry("lfm3-1.7b-qadq4-kvf16", "LFM3-1.7B-QAD-Q4_0")],
        utility=UTILITY,
        config=BLUEBOX_CONFIG_MODELS,
        openwebui=["lfm3-1.7b-qadq4-kvf16"] if lfm3_visible else [],
    )
    return tower, host-c


class ServedConfigParserTest(unittest.TestCase):
    """The stdlib line parser: a shape-only parse of the real configs, and malformed fixtures."""

    def test_both_real_served_configs_parse_to_a_non_empty_mapping(self):
        # Shape only: no model id or value of the live configs is named or pinned.
        for node in sync.sources.NODES:
            with self.subTest(node=node.node):
                self.assertTrue(sync.sources.load_served_config(REPO / node.config).models)

    def test_a_malformed_block_is_recorded_on_its_key_and_raises_only_when_joined(self):
        text = "\n".join([
            "models:",
            "  Good:",
            '    name: "Good"',
            "    metadata:",
            "      context_length: 4096",
            '      input_modalities: ["text"]',
            "  Bad:",
            '    name: "Bad"',
            "    metadata:",
            "      context_length: 4096",
            "      input_modalities: {text: yes}",
            "  NoContext:",
            "    metadata:",
            '      input_modalities: ["text"]',
            "  NoMetadata:",
            '    name: "x"',
            "",
        ])
        config = sync.parse_served_config(text, "fixture.yaml")
        self.assertEqual(config.metadata_for("Good")[1]["context_length"], 4096)
        self.assertIsNotNone(config.models["Bad"].error)
        for key, needle in (
            ("Bad", "cannot be read"),
            ("NoContext", "integer `context_length`"),
            ("NoMetadata", "no `metadata:` block"),
            ("Absent", "not served there"),
        ):
            with self.assertRaises(sync.SyncError) as ctx:
                config.metadata_for(key)
            self.assertIn(needle, str(ctx.exception))


    def test_sources_alone_tolerates_an_anchor_or_an_alias_after_the_key(self):
        def fixture(first_sources, second_sources, extra=""):
            return "\n".join([
                "models:",
                "  A:",
                '    name: "A"',
                "    metadata:",
                "      context_length: 4096",
                '      input_modalities: ["text"]',
                *extra.splitlines(),
                *first_sources,
                "  B:",
                '    name: "B"',
                "    metadata:",
                "      context_length: 4096",
                '      input_modalities: ["text"]',
                *second_sources,
                "",
            ])

        block = ["        a: 1", "        b: {url: none}"]
        plain = sync.parse_served_config(fixture(["      sources:", *block], ["      sources:", *block]), "plain.yaml")
        anchored = sync.parse_served_config(fixture(["      sources: &src", *block], ["      sources: *src"]), "anchored.yaml")
        for key in ("A", "B"):
            self.assertIsNone(anchored.models[key].error)
            self.assertEqual(anchored.models[key].metadata, plain.models[key].metadata)
            self.assertEqual(anchored.models[key].metadata, {"context_length": 4096, "input_modalities": ["text"]})
        # Only `sources` gains the tolerance: an anchor or alias on any other key is still an unrecognised value.
        for line in ("      tool_calling: &flag true", "      tool_calling: *flag"):
            config = sync.parse_served_config(fixture(["      sources:", *block], ["      sources:", *block], line), "other.yaml")
            self.assertIn("unrecognised value", config.models["A"].error)


class OfferedIdsTest(unittest.TestCase):
    def test_fetch_offered_ids_reads_open_webuis_own_listing_with_the_bearer_key(self):
        seen = []

        def http(method, url, *, headers=None, body=None, timeout=None):
            seen.append((method, url, headers))
            return 200, {"data": [{"id": LFM3, "owned_by": "openai"}, {"name": "no id"}, {"id": "arena"}]}

        original = sync.client._http_json
        sync.client._http_json = http
        self.addCleanup(lambda: setattr(sync.client, "_http_json", original))
        self.assertEqual(sync.fetch_offered_ids("http://owui/", "secret"), [LFM3, "arena"])
        self.assertEqual(seen, [("GET", "http://owui/api/models", {"Authorization": "Bearer secret"})])

    def test_a_listing_of_the_wrong_shape_is_an_error(self):
        original = sync.client._http_json
        sync.client._http_json = lambda *a, **k: (401, {"detail": "Not authenticated"})
        self.addCleanup(lambda: setattr(sync.client, "_http_json", original))
        with self.assertRaises(sync.SyncError):
            sync.fetch_offered_ids("http://owui", "k")

    def test_only_router_prefixed_non_derived_ids_are_offered(self):
        ids = [LFM3, LFM3 + "--effort-low", "claude-local/", "gpt-4o", "Ling-3.0-tiny-UD-Q4_K_XL", BGE_M3, LFM3]
        self.assertEqual(sync.sources.offered_router_ids(ids), [BGE_M3, LFM3])


class JoinClassificationTest(unittest.TestCase):
    """Classification by in-repo declarations only (cycle-2 B3) and the join itself."""

    def _decls(self, tower, host-c):
        return sync.sources.load_declarations(_decl_tree(self, tower, host-c))

    def test_production_shape_classifies_host-c_chat_tower_chat_and_utility(self):
        decls = self._decls(*_production_nodes())
        joined = sync.sources.join([LFM3, QWEN4, CODER, BGE_M3], decls)
        by_id = {row.row_id: row for row in joined.rows}
        self.assertEqual({row_id: row.kind for row_id, row in by_id.items()}, {LFM3: "chat", QWEN4: "chat", CODER: "chat", BGE_M3: "utility"})
        self.assertEqual(by_id[LFM3].gateway_id, "lfm3-1.7b-qadq4-kvf16")
        self.assertEqual(by_id[LFM3].name, "Fixture LFM3 1.7B")
        self.assertEqual(by_id[LFM3].desired["context_length"], 65536)
        self.assertEqual(by_id[LFM3].desired["sampling_params"], {"temperature": 0.1, "top_k": 50, "repetition_penalty": 1.1})
        self.assertIn("Q4_0 quant", by_id[LFM3].desired["description"])
        self.assertTrue(by_id[QWEN4].desired["vision"])
        self.assertEqual(by_id[QWEN4].levels, ("none", "low", "medium"))
        self.assertEqual(by_id[BGE_M3].levels, ())
        self.assertIsNone(by_id[BGE_M3].gateway_id)
        self.assertIn("embedding utility model", by_id[BGE_M3].desired["description"])
        # Visibility is the serving policy's `picker.openwebui` (WP-4), never a catalog tag.
        self.assertFalse(by_id[BGE_M3].active, "a utility id is held hidden")
        self.assertTrue(by_id[LFM3].active)
        self.assertFalse(by_id[CODER].active)

    def test_the_serving_policy_not_the_catalog_tag_decides_activity(self):
        tower, host-c = _production_nodes()
        root = _decl_tree(self, tower, host-c, serving_policy=_serving_policy([PREFIX + "qwen4-35b-a3b-iq2xxs-kvq8"]))
        decls = sync.sources.load_declarations(root)
        joined = {row.row_id: row for row in sync.sources.join([LFM3, QWEN4], decls).rows}
        self.assertFalse(joined[LFM3].active, "the policy omits it, whatever the node's own visibility input says")
        self.assertTrue(joined[QWEN4].active)

    def test_a_malformed_catalog_consumers_tag_no_longer_fails_the_join(self):
        # Intended change (WP-R11): the gateway's `check-catalog` owns the `consumers` vocabulary; this sync no longer checks it.
        tower, host-c = _production_nodes()
        tower["catalog"]["providers"]["claude-local"]["models"][0]["consumers"] = ["slack", 7]
        joined = sync.sources.join([QWEN4], self._decls(tower, host-c))
        self.assertEqual([row.row_id for row in joined.rows], [QWEN4])

    def test_a_missing_or_malformed_serving_policy_fails_closed(self):
        tower, host-c = _production_nodes()
        for policy in (False, "{not json", {"schema": "serving-policy-v0"}, {"schema": "serving-policy-v1", "picker": {"openwebui": "x"}}):
            with self.subTest(policy=policy):
                root = _decl_tree(self, tower, host-c, serving_policy=policy)
                with self.assertRaises(sync.SyncError):
                    sync.sources.load_declarations(root)

    def test_an_id_declared_by_both_catalogs_fails(self):
        tower, host-c = _production_nodes()
        tower["catalog"]["providers"]["claude-local"]["models"].append(
            _chat_entry("lfm3-1.7b-qadq4-kvf16", "Qwen4-35B-A3B-UD-IQ2_XXS")
        )
        with self.assertRaises(sync.SyncError) as ctx:
            sync.sources.join([LFM3], self._decls(tower, host-c))
        self.assertIn("more than one node's catalog (host-a, du-host-c)", str(ctx.exception))

    def test_an_id_declared_by_neither_fails(self):
        with self.assertRaises(sync.SyncError) as ctx:
            sync.sources.join([PREFIX + "nemotron-4b"], self._decls(*_production_nodes()))
        self.assertIn("declared by no node's catalog", str(ctx.exception))

    def test_an_id_declared_as_utility_and_chat_fails(self):
        tower, host-c = _production_nodes()
        host-c["utility"]["providers"]["claude-local"]["models"].append({"id": "lfm3-1.7b-qadq4-kvf16", "kind": "embedding"})
        with self.assertRaises(sync.SyncError) as ctx:
            sync.sources.join([LFM3], self._decls(tower, host-c))
        self.assertIn("both as a utility id and as a chat id", str(ctx.exception))

    def test_a_joined_key_whose_metadata_cannot_be_read_fails(self):
        tower = _node_files(
            chat=[_chat_entry("broken", "Broken-Key")],
            config={"Broken-Key": ("Broken", "      context_length: [unterminated\n")},
            openwebui=["broken"],
        )
        with self.assertRaises(sync.SyncError) as ctx:
            sync.sources.join([PREFIX + "broken"], self._decls(tower, None))
        self.assertIn("cannot be read", str(ctx.exception))

    def test_a_peer_missing_from_the_listing_stays_managed_when_declared_with_openwebui(self):
        decls = self._decls(*_production_nodes())
        joined = sync.sources.join([LFM3, BGE_M3], decls)
        self.assertIn(QWEN4, joined.managed_ids)
        self.assertIn(QWEN4 + "--effort-medium", joined.managed_ids)
        self.assertNotIn(CODER, joined.managed_ids, "not in `picker.openwebui`: the listing alone keeps it managed")


class ProductionShapeRunTest(unittest.TestCase):
    """`main()` end to end on the production listing shape: one du-host-c chat row, one host-a chat row, one utility id."""

    LISTING = [LFM3, QWEN4, CODER, BGE_M3, PREFIX + "bge-reranker-v2", PREFIX + "bge-small", "arena-model"]

    def _run(self, fake, nodes, extra=()):
        original = sync.client._http_json
        sync.client._http_json = fake
        self.addCleanup(lambda: setattr(sync.client, "_http_json", original))
        root = _decl_tree(self, *nodes)
        policy = _write_json_once(self, _policy())
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = sync.main(["--openwebui-url", "http://owui", "--openwebui-key", "k", "--repo-root", str(root),
                              "--policy", str(policy), *extra])
        return code, out.getvalue() + err.getvalue()

    def _old_raw_rows(self):
        return [
            {"id": "Ling-3.0-tiny-UD-Q4_K_XL", "name": "Ling", "base_model_id": None, "is_active": True,
             "meta": {"llamaswap": {"context_length": 131072}}, "params": {}},
            {"id": "Qwen4-35B-A3B-UD-IQ2_XXS--effort-low", "base_model_id": "Qwen4-35B-A3B-UD-IQ2_XXS", "is_active": True,
             "meta": {"llamaswap": {"context_length": 131072}}, "params": {"reasoning_effort": "low"}},
            {"id": "bge-m3-f16", "base_model_id": None, "is_active": False, "meta": {"llamaswap": {"context_length": 8192}}},
            {"id": "admin-made", "base_model_id": None, "is_active": True, "meta": {"description": "by hand"}},
        ]

    def test_capability_facts_policy_and_retirement_of_the_old_raw_ids(self):
        fake = _FakeOpenWebUI(
            offered=self.LISTING,
            rows=self._old_raw_rows(),
            defaults={"DEFAULT_MODELS": "Ling-3.0-tiny-UD-Q4_K_XL", "DEFAULT_PINNED_MODELS": [LFM3]},
        )
        code, out = self._run(fake, _production_nodes(), ["--apply"])
        self.assertEqual(code, 0, out)

        lfm3 = fake.rows[LFM3]
        self.assertTrue(lfm3["is_active"])
        self.assertFalse(lfm3["meta"]["capabilities"]["vision"])
        self.assertEqual(lfm3["meta"]["llamaswap"]["context_length"], 65536)
        self.assertEqual(lfm3["params"], {"temperature": 0.1, "top_k": 50, "repetition_penalty": 1.1})
        self.assertEqual(lfm3["name"], "Fixture LFM3 1.7B")
        self.assertIn("Q4_0 quant", lfm3["meta"]["description"])
        self.assertEqual(lfm3["meta"]["toolIds"], ["server:web_fetch", "server:web_search"])

        qwen4 = fake.rows[QWEN4]
        self.assertTrue(qwen4["is_active"])
        self.assertTrue(qwen4["meta"]["capabilities"]["vision"])
        self.assertEqual(qwen4["meta"]["llamaswap"]["context_length"], 131072)
        self.assertEqual(qwen4["params"]["top_k"], 20)
        self.assertNotIn("source", qwen4["params"])
        for level in ("none", "low", "medium"):
            derived = fake.rows[f"{QWEN4}--effort-{level}"]
            self.assertEqual(derived["base_model_id"], QWEN4)
            self.assertTrue(derived["is_active"])
        self.assertFalse(fake.rows[CODER]["is_active"], "not in `picker.openwebui`: hidden in Open WebUI")

        bge = fake.rows[BGE_M3]
        self.assertFalse(bge["is_active"], "utility ids are held hidden")
        self.assertIn("embedding utility model", bge["meta"]["description"])
        self.assertEqual(bge["params"], {})

        # Old raw-id managed rows are deactivated, never deleted; the admin's row is untouched.
        self.assertFalse(fake.rows["Ling-3.0-tiny-UD-Q4_K_XL"]["is_active"])
        self.assertFalse(fake.rows["Qwen4-35B-A3B-UD-IQ2_XXS--effort-low"]["is_active"])
        self.assertIn("retired (already inactive) bge-m3-f16", out)
        self.assertTrue(fake.rows["admin-made"]["is_active"])
        self.assertIn("UNMANAGED admin-made", out)
        self.assertFalse(any("/delete" in url for _, url, _ in fake.calls))
        # A saved default pointing at a deactivated id is reported, never rewritten.
        self.assertIn("saved default DEFAULT_MODELS points at deactivated Ling-3.0-tiny-UD-Q4_K_XL", out)
        self.assertNotIn(f"points at deactivated {LFM3}", out)
        self.assertFalse(any("configs" in url for m, url, _ in fake.calls if m == "POST"))

        code, out = self._run(fake, _production_nodes(), ["--apply"])
        self.assertEqual(code, 0, out)
        self.assertIn("0 create, 0 derive, 0 update, 0 visibility toggle", out)

    def test_a_listing_missing_the_peers_ids_retires_nothing(self):
        fake = _FakeOpenWebUI(offered=self.LISTING)
        code, out = self._run(fake, _production_nodes(), ["--apply"])
        self.assertEqual(code, 0, out)
        before = {row_id: row["is_active"] for row_id, row in fake.rows.items()}

        # host-a is down: Open WebUI lists only du-host-c's ids.
        fake.offered = [LFM3, BGE_M3, PREFIX + "bge-reranker-v2", PREFIX + "bge-small"]
        mark = len(fake.calls)
        code, out = self._run(fake, _production_nodes(), ["--apply"])
        self.assertEqual(code, 0, out)
        self.assertNotIn("RETIRE " + QWEN4, out)
        for row_id in (QWEN4, QWEN4 + "--effort-none", QWEN4 + "--effort-low", QWEN4 + "--effort-medium"):
            self.assertTrue(fake.rows[row_id]["is_active"], row_id)
        # The coder row (not in `picker.openwebui`) was already inactive; it is reported, never toggled.
        self.assertIn(f"retired (already inactive) {CODER}", out)
        self.assertEqual(before[CODER], fake.rows[CODER]["is_active"])
        self.assertFalse(any(m == "POST" for m, _, _ in fake.calls[mark:]), "a peer outage writes nothing")

    def test_a_dry_run_against_the_fixture_listing_names_both_nodes_rows(self):
        fake = _FakeOpenWebUI(offered=[LFM3, QWEN4])
        code, out = self._run(fake, _production_nodes())
        self.assertEqual(code, 0, out)
        self.assertIn(f"[{LFM3}] CREATE", out)
        self.assertIn(f"[{QWEN4}] CREATE", out)
        self.assertEqual(fake.rows, {})
        self.assertEqual({m for m, _, _ in fake.calls}, {"GET"})


if __name__ == "__main__":
    import sys

    if not {"-h", "--help"} & set(sys.argv[1:]):
        from build_id import handle_build_flags

        _build_rc = handle_build_flags(sys.argv[1:], __file__)
        if _build_rc is not None:
            sys.exit(_build_rc)
    unittest.main()
