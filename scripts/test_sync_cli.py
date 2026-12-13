#!/usr/bin/env python3
"""Unit tests for `sync-openwebui-capabilities.py`'s `main()`: the CLI coordinator -- credential
guards, retired flags, dry-run vs `--apply` selection, `--only` filtering, fail-closed load paths,
and full create/derive/update/toggle/retire runs against an in-memory Open WebUI. These exercise
`openwebui_sync/runner.py`'s row-application path too, since `main()` is the only caller that
drives it. No network, no live Open WebUI, router or llama-tier calls anywhere in this suite --
fixtures only, via `_FakeOpenWebUI`.

Since plan open-webui-to-host-c WP-2 the offered ids are Open WebUI's own `claude-local/` listing
ids and every fact comes from a declaration tree (`--repo-root`, built by `_decl_tree`); the
join itself is covered in `test_sync_sources.py`.

The module under test has a hyphenated filename, so it is loaded via `importlib.util`.

Run all split modules: python3 -m unittest discover -s scripts -p 'test_sync_*.py' -v
This module alone: cd scripts && python3 -m unittest test_sync_cli -v
"""

import contextlib
import importlib.util
import io
import sys
import tempfile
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
    _write_json_once,
)

MODULE_PATH = Path(__file__).resolve().parent / "sync-openwebui-capabilities.py"
_spec = importlib.util.spec_from_file_location("sync_openwebui_capabilities", MODULE_PATH)
sync = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = sync
_spec.loader.exec_module(sync)  # type: ignore[union-attr]

A = PREFIX + "model-a"
B = PREFIX + "model-b"
LOW = {"low": {"reasoning_effort": "low"}}
CONFIG = {
    "Key-A": ("Model A", _metadata(sampling={"temperature": 1.0})),
    "Key-B": ("Model B", _metadata()),
}


def _tower(a_visible=True, b_visible=True, effort=LOW, config=None):
    """Visibility is policy input (`picker.openwebui`), stated per model here, not a catalog tag."""
    return _node_files(
        chat=[
            _chat_entry("model-a", "Key-A", effort),
            _chat_entry("model-b", "Key-B"),
        ],
        config=config or CONFIG,
        openwebui=[gid for gid, visible in (("model-a", a_visible), ("model-b", b_visible)) if visible],
    )


class _MainHarness(unittest.TestCase):
    """Shared plumbing for the `main()`-level tests. No socket is ever opened."""

    def _patch(self, http):
        original = sync.client._http_json
        sync.client._http_json = http
        self.addCleanup(lambda: setattr(sync.client, "_http_json", original))

    def _run(self, fake, tower=None, *, host-c=None, policy=None, extra=()):
        self._patch(fake)
        root = _decl_tree(self, tower or _tower(), host-c)
        policy_path = _write_json_once(self, policy or _policy())
        argv = [
            "--openwebui-url", "http://owui", "--openwebui-key", "k",
            "--repo-root", str(root), "--policy", str(policy_path), *extra,
        ]
        buffer = io.StringIO()
        errors = io.StringIO()
        with contextlib.redirect_stdout(buffer), contextlib.redirect_stderr(errors):
            code = sync.main(argv)
        self.stderr = errors.getvalue()
        return code, buffer.getvalue()


class MainFailClosedTest(unittest.TestCase):
    def _patch(self):
        http = _RecordingHttp([])
        original = sync.client._http_json
        sync.client._http_json = http
        self.addCleanup(lambda: setattr(sync.client, "_http_json", original))
        return http

    def test_a_broken_declaration_stops_the_run_before_any_http_call(self):
        http = self._patch()
        missing = Path(tempfile.gettempdir()) / "definitely-not-a-repo-root-4a71"
        with contextlib.redirect_stderr(io.StringIO()):
            code = sync.main(
                ["--openwebui-url", "http://owui", "--openwebui-key", "k", "--repo-root", str(missing), "--apply"]
            )
        self.assertEqual(code, 1)
        self.assertEqual(http.calls, [], "a fail-closed declaration must make no call at all")

    def test_the_retired_input_flags_are_an_error_naming_the_replacement(self):
        http = self._patch()
        replacements = {
            "--visibility": "--repo-root",
            "--gateway-config": "--repo-root",
            "--catalog": "--repo-root",
            "--router-url": "--openwebui-url",
        }
        for flag, replacement in replacements.items():
            errors = io.StringIO()
            with contextlib.redirect_stderr(errors):
                code = sync.main(["--openwebui-url", "http://owui", "--openwebui-key", "k", flag, "x"])
            self.assertEqual(code, 2)
            self.assertIn(f"{flag} is retired", errors.getvalue())
            self.assertIn(replacement, errors.getvalue())
        self.assertEqual(http.calls, [])


class RetirementAndDerivedRunTest(_MainHarness):
    """End-to-end `main()` runs against the in-memory Open WebUI. Fixtures only, no socket."""

    OFFERED = [A, B]

    def _orphans(self):
        return [
            {"id": PREFIX + "dead-sync-row", "base_model_id": None, "is_active": True,
             "meta": {"llamaswap": {"context_length": 1}}},
            {"id": "somebody-elses-model", "base_model_id": None, "is_active": True,
             "meta": {"description": "hand-made"}},
            {"id": "gemma-4-12B-it-Q4_K_M", "base_model_id": None, "is_active": True,
             "meta": {"description": "annotate-created"}},
            {"id": A + "--effort-max", "base_model_id": A, "is_active": False,
             "meta": {"llamaswap": {"context_length": 1}}},
        ]

    def test_a_full_apply_retires_owned_orphans_and_never_touches_unmanaged_rows(self):
        fake = _FakeOpenWebUI(offered=self.OFFERED, rows=self._orphans())
        code, out = self._run(fake, policy=_policy(retire_legacy_ids=["gemma-4-12B-it-Q4_K_M"]), extra=["--apply"])
        self.assertEqual(code, 0, out + self.stderr)

        for level in ("none", "low"):
            row = fake.rows[f"{A}--effort-{level}"]
            self.assertEqual(row["base_model_id"], A)
            self.assertEqual(row["params"]["reasoning_effort"], level)
            self.assertEqual(row["params"]["temperature"], 1.0)
            self.assertEqual(row["name"], f"Model A · {level}")
            self.assertEqual(row["meta"]["toolIds"], ["server:web_fetch", "server:web_search"])
            self.assertEqual(row["meta"]["defaultFeatureIds"], ["code_interpreter"])
        self.assertIn("DERIVE", out)
        self.assertEqual([r for r in fake.rows if r.startswith(B + "--")], [])

        self.assertFalse(fake.rows[PREFIX + "dead-sync-row"]["is_active"])
        self.assertFalse(fake.rows["gemma-4-12B-it-Q4_K_M"]["is_active"])
        self.assertTrue(fake.rows["somebody-elses-model"]["is_active"])
        self.assertIn("UNMANAGED somebody-elses-model", out)
        self.assertFalse(any("somebody-elses-model" in url for _, url, _ in fake.calls))
        self.assertIn(f"retired (already inactive) {A}--effort-max", out)
        self.assertFalse(fake.rows[A + "--effort-max"]["is_active"])
        self.assertFalse(any("toggle" in url and "effort-max" in url for _, url, _ in fake.calls))
        self.assertFalse(any("/delete" in url for _, url, _ in fake.calls))

    def test_a_second_apply_is_a_total_no_op(self):
        fake = _FakeOpenWebUI(offered=self.OFFERED, rows=self._orphans())
        policy = _policy(retire_legacy_ids=["gemma-4-12B-it-Q4_K_M"])
        code, _ = self._run(fake, policy=policy, extra=["--apply"])
        self.assertEqual(code, 0)
        code, out = self._run(fake, policy=policy, extra=["--apply"])
        self.assertEqual(code, 0, out + self.stderr)
        self.assertIn(
            "summary: 0 create, 0 derive, 0 update, 0 visibility toggle, 4 unchanged, 0 retire, 1 unmanaged",
            out,
        )

    def test_only_never_retires_and_never_orphans_another_models_rows(self):
        rows = self._orphans() + [
            {"id": B, "base_model_id": None, "is_active": True, "meta": {"llamaswap": {"context_length": 131072}}}
        ]
        fake = _FakeOpenWebUI(offered=self.OFFERED, rows=rows)
        code, out = self._run(
            fake, policy=_policy(retire_legacy_ids=["gemma-4-12B-it-Q4_K_M"]), extra=["--apply", "--only", A]
        )
        self.assertEqual(code, 0, out + self.stderr)
        self.assertIn(f"RETIRE {PREFIX}dead-sync-row  (skipped: --only)", out)
        self.assertIn("RETIRE gemma-4-12B-it-Q4_K_M  (skipped: --only)", out)
        self.assertTrue(fake.rows[PREFIX + "dead-sync-row"]["is_active"])
        self.assertTrue(fake.rows["gemma-4-12B-it-Q4_K_M"]["is_active"])
        self.assertNotIn(f"RETIRE {B}", out)
        self.assertNotIn(f"UNMANAGED {B}", out)
        self.assertTrue(fake.rows[B]["is_active"])

    def test_a_level_dropped_from_effortkwargs_retires_its_derived_row(self):
        rows = [
            {"id": A + "--effort-xhigh", "base_model_id": A, "is_active": True,
             "params": {"reasoning_effort": "xhigh"}, "meta": {"llamaswap": {"context_length": 131072}}}
        ]
        fake = _FakeOpenWebUI(offered=self.OFFERED, rows=rows)
        code, out = self._run(fake, extra=["--apply"])
        self.assertEqual(code, 0, out + self.stderr)
        self.assertIn(f"RETIRE {A}--effort-xhigh", out)
        self.assertFalse(fake.rows[A + "--effort-xhigh"]["is_active"])
        self.assertTrue(fake.rows[A + "--effort-low"]["is_active"])

    def test_derived_rows_go_inactive_when_the_base_is_hidden(self):
        rows = [
            {"id": A, "base_model_id": None, "is_active": True, "meta": {"llamaswap": {"context_length": 131072}}, "params": {}},
            {"id": A + "--effort-low", "base_model_id": A, "is_active": True,
             "params": {"reasoning_effort": "low"}, "meta": {"llamaswap": {"context_length": 131072}}},
        ]
        fake = _FakeOpenWebUI(offered=self.OFFERED, rows=rows)
        code, out = self._run(fake, _tower(a_visible=False), extra=["--apply"])
        self.assertEqual(code, 0, out + self.stderr)
        self.assertFalse(fake.rows[A]["is_active"])
        self.assertFalse(fake.rows[A + "--effort-low"]["is_active"])
        self.assertNotIn("toolIds", fake.rows[A + "--effort-low"]["meta"])
        self.assertFalse(fake.rows[A + "--effort-none"]["is_active"])


class CliSelectionTest(_MainHarness):
    """`main()`'s coordination: credential guards, dry-run selection, `--only`, skips, drift."""

    OFFERED = [A, B]

    def test_missing_credentials_exit_2_before_any_call(self):
        fake = _FakeOpenWebUI()
        self._patch(fake)
        buffer = io.StringIO()
        with contextlib.redirect_stderr(buffer):
            self.assertEqual(sync.main(["--openwebui-key", "k"]), 2)
            self.assertEqual(sync.main(["--openwebui-url", "http://owui"]), 2)
        self.assertEqual(fake.calls, [])
        self.assertIn("base URL not set", buffer.getvalue())
        self.assertIn("API key not set", buffer.getvalue())

    def test_the_default_run_is_a_dry_run_that_mutates_nothing(self):
        fake = _FakeOpenWebUI(offered=self.OFFERED)
        code, out = self._run(fake)
        self.assertEqual(code, 0, out + self.stderr)
        self.assertIn("=== sync-openwebui-capabilities: DRY-RUN ===", out)
        self.assertIn("CREATE", out)
        self.assertIn("is_active: (no row yet) -> True", out)
        self.assertEqual(fake.rows, {})
        self.assertEqual([m for m, _, _ in fake.calls], ["GET", "GET", "GET"])
        self.assertEqual(
            [u for _, u, _ in fake.calls],
            ["http://owui/api/models", "http://owui/api/v1/models/base", "http://owui/api/v1/models/export"],
        )

    def test_quiet_prints_nothing_on_a_no_op_run(self):
        fake = _FakeOpenWebUI(offered=self.OFFERED)
        code, _ = self._run(fake, extra=["--apply"])
        self.assertEqual(code, 0)
        code, out = self._run(fake, extra=["--apply", "--quiet"])
        self.assertEqual(code, 0)
        self.assertEqual(out, "")

    def test_quiet_still_prints_a_mutation_and_the_summary(self):
        fake = _FakeOpenWebUI(offered=self.OFFERED)
        code, out = self._run(fake, extra=["--apply", "--quiet"])
        self.assertEqual(code, 0, out + self.stderr)
        self.assertIn(f"[{A}] CREATE", out)
        self.assertIn("applied (status=", out)
        self.assertIn("summary: 2 create", out)
        self.assertNotIn("=== sync-openwebui-capabilities", out)

    def test_without_quiet_a_no_op_run_still_prints_everything(self):
        fake = _FakeOpenWebUI(offered=self.OFFERED)
        self._run(fake, extra=["--apply"])
        code, out = self._run(fake, extra=["--apply"])
        self.assertEqual(code, 0, out + self.stderr)
        self.assertIn("=== sync-openwebui-capabilities: APPLY ===", out)
        self.assertIn("(already in sync)", out)
        self.assertIn("summary: 0 create", out)

    def test_only_narrows_the_walk_and_warns_about_an_unknown_id(self):
        fake = _FakeOpenWebUI(offered=self.OFFERED)
        code, out = self._run(fake, extra=["--only", A, "--only", "nope"])
        self.assertEqual(code, 0, out + self.stderr)
        self.assertIn("models:     1", out)
        self.assertIn(f"[{A}]", out)
        self.assertNotIn(f"[{B}]", out)
        self.assertIn("--only nope not found in Open WebUI's offered ids", self.stderr)

    def test_a_non_model_llamaswap_type_is_skipped_entirely(self):
        meta = dict(_metadata(), type="draft")
        tower = _node_files(chat=[_chat_entry("draft-a", "Key-D")], config={"Key-D": ("Draft A", meta)}, openwebui=["draft-a"])
        fake = _FakeOpenWebUI(offered=[PREFIX + "draft-a"])
        code, out = self._run(fake, tower, extra=["--apply"])
        self.assertEqual(code, 0, out + self.stderr)
        self.assertIn("skip: meta.llamaswap.type='draft', not a model", out)
        self.assertEqual(fake.rows, {})

    def test_an_undeclared_offered_id_fails_the_run_before_any_write(self):
        fake = _FakeOpenWebUI(offered=self.OFFERED + [PREFIX + "model-z"])
        code, out = self._run(fake, extra=["--apply"])
        self.assertEqual(code, 1, out)
        self.assertIn("'claude-local/model-z' is declared by no node's catalog", self.stderr)
        self.assertEqual(fake.rows, {})
        self.assertEqual({m for m, _, _ in fake.calls}, {"GET"}, "no write of any kind")

    def test_ids_outside_the_router_prefix_and_derived_listing_rows_are_not_offered(self):
        fake = _FakeOpenWebUI(offered=self.OFFERED + ["arena-model", "ollama/llama3"])
        code, out = self._run(fake, extra=["--apply"])
        self.assertEqual(code, 0, out + self.stderr)
        # The second run's listing also carries the derived rows the first created; they are not offered router ids.
        code, out = self._run(fake, extra=["--apply"])
        self.assertEqual(code, 0, out + self.stderr)
        self.assertNotIn("arena-model", out)


class FailClosedLoadPathTest(_MainHarness):
    """A malformed policy or declaration stops the run before the first HTTP call."""

    def test_a_malformed_policy_stops_the_run_before_any_http_call(self):
        fake = _FakeOpenWebUI()
        code, _ = self._run(fake, policy=_policy(arm_tool_ids="not-a-list"), extra=["--apply"])
        self.assertEqual(code, 1)
        self.assertIn("must be a list of strings", self.stderr)
        self.assertEqual(fake.calls, [])

    def test_a_malformed_catalog_stops_the_run_before_any_http_call(self):
        fake = _FakeOpenWebUI()
        tower = _tower()
        tower["catalog"] = ["not", "an", "object"]
        code, _ = self._run(fake, tower, extra=["--apply"])
        self.assertEqual(code, 1)
        self.assertIn("not a JSON object", self.stderr)
        self.assertEqual(fake.calls, [])

    def test_a_malformed_utility_file_stops_the_run_before_any_http_call(self):
        fake = _FakeOpenWebUI()
        host-c = _node_files()
        host-c["utility"] = {"schema": "something-else"}
        code, _ = self._run(fake, host-c=host-c, extra=["--apply"])
        self.assertEqual(code, 1)
        self.assertIn("model-utility-v1", self.stderr)
        self.assertEqual(fake.calls, [])


if __name__ == "__main__":
    import sys

    if not {"-h", "--help"} & set(sys.argv[1:]):
        from build_id import handle_build_flags

        _build_rc = handle_build_flags(sys.argv[1:], __file__)
        if _build_rc is not None:
            sys.exit(_build_rc)
    unittest.main()
