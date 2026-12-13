#!/usr/bin/env python3
"""Unit tests for the two-source join (plan open-webui-to-host-c WP-2): `openwebui_sync/served_config.py` (the stdlib line
parser of a node's served config), `openwebui_sync/sources.py` (classification by in-repo declarations, the join, and
declaration-authorized retention) and `client.fetch_offered_ids`. Fixtures only: the real `llama/config.yaml` and
`llama/nodes/du-host-c.config.yaml` are READ (never written), and Open WebUI is the in-memory `_FakeOpenWebUI`. No call reaches
Open WebUI, the router or the llama tier.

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
TOWER_CONFIG = REPO / "llama" / "config.yaml"
BLUEBOX_CONFIG = REPO / "llama" / "nodes" / "du-host-c.config.yaml"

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


def _production_nodes(lfm3_consumers=("router", "openwebui")):
    """Both nodes' declarations as they stand after WP-1 (own copies of the catalog/utility shapes), with the REAL served
    configs' text, so the joined facts are the ones production would join."""
    tower = _node_files(
        chat=[
            _chat_entry("qwen4-35b-a3b-iq2xxs-kvq8", "Qwen4-35B-A3B-UD-IQ2_XXS", ["openwebui"], QWEN4_EFFORT),
            _chat_entry("qwen4-35b-a3b-iq2xxs-mtp-c256k-kvq4", "Qwen4-35B-A3B-UD-IQ2_XXS-coder", ["cc"], QWEN4_EFFORT),
        ],
        utility=UTILITY,
    )
    tower["config"] = TOWER_CONFIG.read_text(encoding="utf-8")
    host-c = _node_files(
        chat=[_chat_entry("lfm3-1.7b-qadq4-kvf16", "LFM3-1.7B-QAD-Q4_0", list(lfm3_consumers))],
        utility=UTILITY,
    )
    host-c["config"] = BLUEBOX_CONFIG.read_text(encoding="utf-8")
    return tower, host-c


class ServedConfigParserTest(unittest.TestCase):
    """The stdlib line parser on the real served-config shapes (read-only) and on malformed fixtures."""

    def test_every_key_of_both_real_configs_parses_without_error(self):
        for path in (TOWER_CONFIG, BLUEBOX_CONFIG):
            config = sync.sources.load_served_config(path)
            self.assertTrue(config.models, path)
            for key, model in config.models.items():
                self.assertIsNone(model.error, f"{path}: {key}: {model.error}")
                sync_name, meta = config.metadata_for(key)
                self.assertIsInstance(sync_name, str)
                self.assertNotIn("sources", meta, "provenance is skipped, never parsed into facts")

    def test_the_real_lfm3_and_qwen4_facts(self):
        name, lfm3 = sync.sources.load_served_config(BLUEBOX_CONFIG).metadata_for("LFM3-1.7B-QAD-Q4_0")
        self.assertEqual(name, "LiquidAI LFM3 1.7B (QAD-Q4_0, f16 KV)")
        self.assertEqual(lfm3["context_length"], 65536)
        self.assertEqual(lfm3["input_modalities"], ["text"])
        self.assertEqual(lfm3["sampling"], {"temperature": 0.1, "top_k": 50, "repetition_penalty": 1.1})
        self.assertEqual(lfm3["serving"]["reasoning_mode"], "off")
        _, qwen4 = sync.sources.load_served_config(TOWER_CONFIG).metadata_for("Qwen4-35B-A3B-UD-IQ2_XXS")
        self.assertEqual(qwen4["input_modalities"], ["text", "image"])
        self.assertEqual(qwen4["context_length"], 131072)
        self.assertIs(qwen4["tool_calling"], True)
        self.assertEqual(qwen4["sampling"]["top_k"], 20)
        self.assertEqual(qwen4["max_output"]["answer_tokens"], 32000)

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
        by_id = {e["id"]: e for e in joined.router_models}
        self.assertEqual(by_id[LFM3]["node"], "du-host-c")
        self.assertEqual(by_id[QWEN4]["node"], "host-a")
        self.assertIn("utility", by_id[BGE_M3])
        self.assertNotIn("meta", by_id[BGE_M3], "a utility id is not joined")
        self.assertEqual(joined.visibility[BGE_M3]["consumers"], [])
        # Visibility is the serving policy's `picker.openwebui` (WP-4), never the raw catalog tags.
        self.assertEqual(joined.visibility[LFM3]["consumers"], ["openwebui"])
        self.assertEqual(joined.visibility[CODER]["consumers"], [])

    def test_the_serving_policy_not_the_catalog_tag_decides_activity(self):
        tower, host-c = _production_nodes()
        root = _decl_tree(self, tower, host-c, serving_policy=_serving_policy([PREFIX + "qwen4-35b-a3b-iq2xxs-kvq8"]))
        decls = sync.sources.load_declarations(root)
        joined = sync.sources.join([LFM3, QWEN4], decls)
        self.assertEqual(joined.visibility[LFM3]["consumers"], [], "a catalog `openwebui` tag alone is not activity")
        self.assertEqual(joined.visibility[QWEN4]["consumers"], ["openwebui"])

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
            _chat_entry("lfm3-1.7b-qadq4-kvf16", "Qwen4-35B-A3B-UD-IQ2_XXS", ["openwebui"])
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
            chat=[_chat_entry("broken", "Broken-Key", ["openwebui"])],
            config={"Broken-Key": ("Broken", "      context_length: [unterminated\n")},
        )
        with self.assertRaises(sync.SyncError) as ctx:
            sync.sources.join([PREFIX + "broken"], self._decls(tower, None))
        self.assertIn("cannot be read", str(ctx.exception))

    def test_a_peer_missing_from_the_listing_stays_managed_when_declared_with_openwebui(self):
        decls = self._decls(*_production_nodes())
        joined = sync.sources.join([LFM3, BGE_M3], decls)
        self.assertIn(QWEN4, joined.managed_ids)
        self.assertIn(QWEN4 + "--effort-medium", joined.managed_ids)
        self.assertNotIn(CODER, joined.managed_ids, "no `openwebui` consumer: the listing alone keeps it managed")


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
        self.assertEqual(lfm3["name"], "LiquidAI LFM3 1.7B (QAD-Q4_0, f16 KV)")
        self.assertIn("QAD-Q4_0 quant", lfm3["meta"]["description"])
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
        self.assertFalse(fake.rows[CODER]["is_active"], "`cc` only: hidden in Open WebUI")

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
        # The coder row (no `openwebui` consumer) was already inactive; it is reported, never toggled.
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
