"""Shared, explicit fixtures for the `sync-openwebui-capabilities.py` test suite (WP-R6a).

This module carries no `TestCase`s and no `unittest.main()` sentinel -- it is not itself an
executable test module, just the small set of builder functions and fixture-only HTTP doubles
that more than one of `test_sync_declarations.py` / `test_sync_planner.py` /
`test_sync_client.py` / `test_sync_cli.py` needs. Deliberately NOT named `test_*.py`, so
`unittest discover`'s default pattern never mistakes it for a test module.

Two of the builders below (`_policy`, `_vis_doc`) need the coordinator's re-exported schema
constants, so this module loads `sync-openwebui-capabilities.py` itself exactly the way every
test module does (see each test module's own docstring for why: the hyphenated filename is not
importable via a normal `import` statement). Loading it again here is safe and cheap: the real
`openwebui_sync` package underneath is import-cached process-wide (a true singleton), so every
copy of `sync.client` -- whichever module loaded it -- is the same object, which is what makes
patching `sync.client._http_json` from any test module affect every other one.
"""

import importlib.util
import json
import sys
import tempfile
import urllib.parse
from pathlib import Path

MODULE_PATH = Path(__file__).resolve().parent / "sync-openwebui-capabilities.py"
_spec = importlib.util.spec_from_file_location("sync_openwebui_capabilities", MODULE_PATH)
sync = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = sync
_spec.loader.exec_module(sync)  # type: ignore[union-attr]


def _router_entry(router_id="model-a", name="Model A", sampling=None, context_length=131072):
    ls = {
        "input_modalities": ["text"],
        "output_modalities": ["text"],
        "tool_calling": True,
        "reasoning": "none",
        "context_length": context_length,
        "serving": {"quant": "Q4_K_XL", "kv_cache_type": "f16", "flash_attention": False, "mtp": False},
    }
    if sampling is not None:
        ls["sampling"] = sampling
    return {"id": router_id, "name": name, "meta": {"llamaswap": ls}}


def _write_json(doc):
    """Write a JSON fixture to a temp file and return its path (caller unlinks)."""
    handle = tempfile.NamedTemporaryFile("w", suffix=".json", delete=False)
    json.dump(doc, handle)
    handle.close()
    return Path(handle.name)


def _write_json_once(case, doc):
    """Write a JSON fixture registered for cleanup on `case`, and return its path."""
    path = _write_json(doc)
    case.addCleanup(path.unlink)
    return path


def _policy(**overrides):
    """A conforming `openwebui-policy-v1` document, overridable field by field."""
    doc = {
        "schema": sync.POLICY_SCHEMA,
        "arm_tool_ids": ["server:web_fetch", "server:web_search"],
        "arm_feature_ids": ["code_interpreter"],
        "retire_tool_ids": [],
        "retire_feature_ids": [],
        "retire_legacy_ids": [],
    }
    doc.update(overrides)
    return doc


def _gateway(**tables):
    """The effort ladders, {gateway id: effortKwargs}; `_catalog_doc` places each on a catalog
    entry of that id (the provider is never hardcoded by the loader)."""
    return dict(tables)


def _vis_doc(models):
    """`models` is {model key: (consumers, gateway_id)} -> the loader's visibility projection
    under `models` (what `load_visibility` returns); `_catalog_doc` turns it into a catalog."""
    return {
        "models": {
            key: {"gateway_id": gateway_id, "consumers": list(consumers)}
            for key, (consumers, gateway_id) in models.items()
        },
    }


def _catalog_doc(visibility=None, ladders=None):
    """A `model-catalog-v1` document: every visibility key with a gateway id becomes a
    `claude-local` entry (`id` = gateway id, `modelKey`, `consumers`, plus its ladder if any),
    every null-gateway key an `exposures` record, and a ladder whose id no key claims rides on a
    second provider (proving the loader walks every provider)."""
    ladders = dict(ladders or {})
    entries = []
    exposures = {}
    for key, entry in ((visibility or {}).get("models") or {}).items():
        if entry["gateway_id"] is None:
            exposures[key] = {"consumers": list(entry["consumers"])}
            continue
        row = {"id": entry["gateway_id"], "modelKey": key, "consumers": list(entry["consumers"])}
        if entry["gateway_id"] in ladders:
            row["effortKwargs"] = ladders.pop(entry["gateway_id"])
        entries.append(row)
    other = [{"id": gid, "effortKwargs": table} for gid, table in ladders.items()]
    return {
        "schema": sync.CATALOG_SCHEMA,
        "providers": {"claude-local": {"models": entries}, "other": {"models": other}},
        "exposures": exposures,
    }


# ---------------------------------------------------------------------------
# WP-2 (plan open-webui-to-host-c): the two-source join's declaration tree and Open WebUI listing.
# ---------------------------------------------------------------------------

PREFIX = "claude-local/"


def _yaml_scalar(value):
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return repr(value)
    if isinstance(value, list):
        return "[" + ", ".join(_yaml_scalar(v) for v in value) + "]"
    return json.dumps(value)


def _yaml_map(mapping, indent):
    lines = []
    for key, value in mapping.items():
        if isinstance(value, dict):
            lines.append(" " * indent + f"{key}:")
            lines.extend(_yaml_map(value, indent + 2))
        else:
            lines.append(" " * indent + f"{key}: {_yaml_scalar(value)}")
    return lines


def _metadata(context_length=131072, vision=False, sampling=None, quant="Q4_K_XL"):
    """A served-config `metadata` block (the capability contract of docs/model-capabilities.md)."""
    meta = {
        "context_length": context_length,
        "input_modalities": ["text", "image"] if vision else ["text"],
        "output_modalities": ["text"],
        "tool_calling": True,
        "reasoning": "none",
        "serving": {"quant": quant, "kv_cache_type": "f16", "flash_attention": False, "mtp": False},
    }
    if sampling is not None:
        meta["sampling"] = dict(sampling)
    return meta


def _config_text(models):
    """A served config in the fixed llama-swap layout: {model key: (display name, metadata dict or raw metadata text)}."""
    lines = ["# fixture served config", "healthCheckTimeout: 120", "", "models:"]
    for key, (name, metadata) in models.items():
        lines += [f"  {key}:", f"    name: {json.dumps(name)}", "    aliases:", f"      - {key.lower()}", "    metadata:"]
        if isinstance(metadata, str):
            lines += metadata.splitlines()
        else:
            lines += _yaml_map(metadata, 6)
            lines += ["      sources:", '        "sampling.temperature": {url: "https://example.invalid", verified: "2026-12-08"}']
        lines += ["    cmd: |", "      /usr/local/bin/llama-server", "    checkEndpoint: /health", ""]
    return "\n".join(lines) + "\n"


def _chat_entry(gateway_id, model_key, consumers, effort=None):
    entry = {"id": gateway_id, "modelKey": model_key, "consumers": list(consumers)}
    if effort is not None:
        entry["effortKwargs"] = effort
    return entry


def _node_files(chat=(), utility=(), config=None):
    """One node's three declarations: catalog entries, utility entries ({id, kind}), served-config models."""
    return {
        "catalog": {"schema": "model-catalog-v1", "providers": {"claude-local": {"models": list(chat)}}},
        "utility": {"schema": "model-utility-v1", "providers": {"claude-local": {"models": list(utility)}}},
        "config": _config_text(config or {}),
    }


def _decl_tree(case, tower=None, host-c=None, serving_policy=None):
    """Write a repo-root tree with both nodes' declarations at the production relative paths; return the root (cleaned up)."""
    root = Path(tempfile.mkdtemp(prefix="owui-sync-decl-"))
    case.addCleanup(lambda: __import__("shutil").rmtree(root, ignore_errors=True))
    layout = {
        "host-a": ("router/catalog/catalog.json", "router/catalog/utility.json", "llama/config.yaml"),
        "du-host-c": (
            "router/nodes/du-host-c.catalog.json",
            "router/nodes/du-host-c.utility.json",
            "llama/nodes/du-host-c.config.yaml",
        ),
    }
    active = []
    for node, files in (("host-a", tower or _node_files()), ("du-host-c", host-c or _node_files())):
        catalog, utility, config = layout[node]
        for rel, content in ((catalog, files["catalog"]), (utility, files["utility"]), (config, files["config"])):
            path = root / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content if isinstance(content, str) else json.dumps(content), encoding="utf-8")
        cat = files["catalog"]
        for entry in (cat.get("providers", {}).get("claude-local", {}).get("models", []) if isinstance(cat, dict) else []):
            if isinstance(entry, dict) and "openwebui" in (entry.get("consumers") or []):
                active.append(PREFIX + str(entry.get("id")))
    # The serving policy (WP-4): a fixture still states visibility as a catalog `openwebui` tag, and the tree carries that
    # visibility the way the migration does, as `picker.openwebui`, unless the test wrote its own policy.
    policy = serving_policy if serving_policy is not None else _serving_policy(active)
    if policy is not False:
        path = root / "router" / "catalog" / "serving-policy.json"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(policy if isinstance(policy, str) else json.dumps(policy), encoding="utf-8")
    return root


def _serving_policy(openwebui=()):
    """A `serving-policy-v1` document whose `picker.openwebui` is `openwebui`."""
    return {"schema": "serving-policy-v1", "picker": {"cc": [], "openwebui": list(openwebui)}}


def _listing_entry(model_id):
    """One `GET /api/models` entry in the production shape (an OpenAI-connection model as Open WebUI merges it)."""
    return {
        "id": model_id,
        "name": model_id,
        "object": "model",
        "created": 1765152000,
        "owned_by": "openai",
        "connection_type": "external",
        "openai": {"id": model_id, "object": "model", "owned_by": "inference-router"},
        "urlIdx": 0,
        "tags": [],
    }


class _RecordingHttp:
    """Stands in for `sync.client._http_json`; records every call and replays scripted responses.

    Row enumeration is two routes now (`/base` ∪ `/export`) and the single-row re-read is a
    third (`/api/v1/models/model?id=`), so this fixture routes on all three. `rows_by_call` is
    the queue of row-lists served to whichever enumeration/re-read call comes next -- a re-read
    pops one list and answers with the matching row (404 when that list does not carry it),
    exactly as Open WebUI does.
    """

    def __init__(self, rows_by_call, export_rows=None, router_models=None):
        self.calls = []
        self.rows_by_call = list(rows_by_call)
        self.export_rows = list(export_rows) if export_rows is not None else None
        self.router_models = list(router_models) if router_models is not None else []

    def __call__(self, method, url, *, headers=None, body=None, timeout=None):
        self.calls.append((method, url, body))
        if url.endswith("/v1/models"):
            return 200, {"data": [dict(m) for m in self.router_models]}
        if url.endswith("/api/v1/models/base"):
            return 200, self.rows_by_call.pop(0)
        if url.endswith("/api/v1/models/export"):
            return 200, (self.export_rows.pop(0) if self.export_rows else [])
        if "/api/v1/models/model?id=" in url:
            wanted = urllib.parse.unquote(url.split("id=", 1)[1])
            for row in self.rows_by_call.pop(0):
                if row.get("id") == wanted:
                    return 200, row
            return 404, {"detail": "Model not found"}
        return 200, {"ok": True}


class _FakeOpenWebUI:
    """In-memory Open WebUI: serves its own listing (`/api/models`), both enumeration routes, and APPLIES every write.

    Built for the `main()`-level tests, where the point is end-to-end behaviour (including
    idempotence on a second run) rather than one planned body. `/base` answers only rows with
    `base_model_id: null` and `/export` only rows that have one -- the live split this sync's
    union exists for. `toggle` FLIPS, exactly like the real route, so a test that toggles a
    matching row sees it move the wrong way instead of silently passing.
    """

    def __init__(self, offered=(), rows=(), created_active=True, defaults=None):
        self.calls = []
        self.offered = list(offered)
        self.defaults = defaults
        self.rows = {row["id"]: dict(row) for row in rows}
        self.created_active = created_active

    def _id_from(self, url):
        return urllib.parse.unquote(url.split("id=", 1)[1])

    def __call__(self, method, url, *, headers=None, body=None, timeout=None):
        self.calls.append((method, url, body))
        if url.endswith("/api/models"):
            # Production shape: the connection's models, then every ACTIVE derived workspace row (a row WITH a base_model_id;
            # a base-less row only overrides a connection model of the same id and is never listed on its own).
            data = [_listing_entry(i) for i in self.offered]
            data += [
                dict(_listing_entry(r["id"]), info=dict(r))
                for r in self.rows.values()
                if r.get("base_model_id") is not None and r.get("is_active")
            ]
            return 200, {"data": data}
        if url.endswith("/api/v1/configs/models"):
            if self.defaults is None:
                return 404, {"detail": "Not Found"}
            return 200, dict(self.defaults)
        if url.endswith("/api/v1/models/base"):
            return 200, [dict(r) for r in self.rows.values() if r.get("base_model_id") is None]
        if url.endswith("/api/v1/models/export"):
            return 200, [
                dict(r) for r in self.rows.values() if r.get("base_model_id") is not None
            ]
        if url.endswith("/api/v1/models/create"):
            row = dict(body)
            row.setdefault("base_model_id", None)
            row["is_active"] = self.created_active
            self.rows[row["id"]] = row
            return 200, dict(row)
        if "/api/v1/models/model/update?id=" in url:
            row = self.rows[self._id_from(url)]
            row.update(dict(body))
            return 200, dict(row)
        if "/api/v1/models/model/toggle?id=" in url:
            row = self.rows[self._id_from(url)]
            row["is_active"] = not bool(row.get("is_active"))
            return 200, dict(row)
        if "/api/v1/models/model?id=" in url:
            row = self.rows.get(self._id_from(url))
            return (200, dict(row)) if row is not None else (404, {"detail": "Model not found"})
        raise AssertionError(f"unexpected route in a fixture-only test: {method} {url}")
