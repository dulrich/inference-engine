"""The two-source join: Open WebUI's offered router ids joined to the serving node's in-repo declarations.

Offered ids come from Open WebUI itself (`client.fetch_offered_ids`, the `claude-local/` ids of its own model listing). Every
FACT about an id comes from the repo, never from a listing field Open WebUI may or may not relay (`kind`, `node`, `owned_by`):

  * a node's utility file (`model-utility-v1`) declares utility ids (embed/rerank). A utility id is not joined; its row is held
    hidden (`consumers: []`), as the `bge-*` rows always were.
  * a node's catalog (`model-catalog-v1`, its `claude-local` entries) declares chat ids. The catalog that declares an id names
    its serving node; the entry's `modelKey` selects that node's served-config `metadata` (vision, context, sampling, the
    description facts) and its `effortKwargs` the derived ladder.
  * the serving policy (`router/catalog/serving-policy.json`) carries the visibility: an id its `picker.openwebui` lists
    (`claude-local/<id>`) is active (plan `inference-console-serving-views` WP-4; the catalog's `consumers` tags migrated out
    and are no longer read for activity).
  * an id declared by both catalogs, by neither, or as both utility and chat, fails the run before the first write.

Row ids are the router ids (`claude-local/<id>`). Retirement is authorized by these declarations, not by the listing: every
declared chat id the policy lists in `picker.openwebui` stays managed even when the listing lacks it (a peer temporarily down).
"""

from __future__ import annotations

from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Dict, Iterable, List, Optional, Set, Tuple

from .declarations import (
    OPENWEBUI_CONSUMER,
    REPO_ROOT,
    SERVING_POLICY_REL,
    VISIBILITY_PROVIDER,
    CONSUMER_VOCABULARY,
    _catalog_entries,
    load_catalog,
    load_effort_levels,
    load_openwebui_picker,
)
from .errors import SyncError
from .planner import DERIVED_ID_MARKER, derived_row_id
from .served_config import ServedConfig, load_served_config
from .types import EffortLevels, RouterEntry, VisibilityModels

ROUTER_PREFIX = "claude-local/"
UTILITY_SCHEMA = "model-utility-v1"


@dataclass(frozen=True)
class NodeSources:
    """One serving node's declaration files, relative to the repo root."""

    node: str
    catalog: str
    utility: str
    config: str


# The fixed node table: host-a serves `router/catalog/catalog.json` from `llama/config.yaml`, du-host-c serves its node
# catalog from its node config. A new serving node adds one row here.
NODES: Tuple[NodeSources, ...] = (
    NodeSources("host-a", "router/catalog/catalog.json", "router/catalog/utility.json", "llama/config.yaml"),
    NodeSources(
        "du-host-c",
        "router/nodes/du-host-c.catalog.json",
        "router/nodes/du-host-c.utility.json",
        "llama/nodes/du-host-c.config.yaml",
    ),
)


def default_repo_root() -> Path:
    return REPO_ROOT


@dataclass
class ChatDecl:
    node: str
    gateway_id: str
    model_key: Optional[str]
    consumers: List[str]


@dataclass
class Declarations:
    """Every node's declarations, loaded fail-closed before the first HTTP call."""

    chat: Dict[str, List[ChatDecl]] = field(default_factory=dict)  # gateway id -> declarers
    utility: Dict[str, Dict[str, str]] = field(default_factory=dict)  # gateway id -> {node: kind}
    configs: Dict[str, ServedConfig] = field(default_factory=dict)  # node -> served config
    effort_levels: EffortLevels = field(default_factory=dict)  # gateway id -> levels
    paths: Dict[str, NodeSources] = field(default_factory=dict)


@dataclass
class JoinResult:
    router_models: List[RouterEntry]
    visibility: VisibilityModels
    managed_ids: Set[str]


# A catalog entry may also carry the gateway-only `router` tag (`router/catalog/AGENTS.md`); only `openwebui` drives this sync.
CATALOG_CONSUMER_VOCABULARY = CONSUMER_VOCABULARY + ("router",)


def _checked_catalog_consumers(path: Path, gateway_id: str, consumers: Any) -> List[str]:
    if not isinstance(consumers, list):
        raise SyncError(f"model catalog {path}: {gateway_id!r} has no `consumers` list")
    unknown = [c for c in consumers if c not in CATALOG_CONSUMER_VOCABULARY]
    if unknown:
        raise SyncError(
            f"model catalog {path}: {gateway_id!r} carries unknown consumer token(s) "
            f"{', '.join(repr(u) for u in unknown)} -- the closed vocabulary is {', '.join(CATALOG_CONSUMER_VOCABULARY)}"
        )
    return list(consumers)


def load_utility(path: Path) -> Dict[str, str]:
    """{id: kind} from a `model-utility-v1` file. Fail-closed on every malformed shape."""
    import json

    try:
        parsed = json.loads(path.read_text(encoding="utf-8"))
    except OSError as exc:
        raise SyncError(f"cannot read utility declaration {path}: {exc}") from exc
    except ValueError as exc:
        raise SyncError(f"utility declaration {path} is not valid JSON: {exc}") from exc
    if not isinstance(parsed, dict) or parsed.get("schema") != UTILITY_SCHEMA:
        raise SyncError(f"utility declaration {path} is not a {UTILITY_SCHEMA!r} object")
    providers = parsed.get("providers")
    if not isinstance(providers, dict):
        raise SyncError(f"utility declaration {path} has no `providers` mapping")
    out: Dict[str, str] = {}
    block = providers.get(VISIBILITY_PROVIDER)
    models = block.get("models") if isinstance(block, dict) else []
    if not isinstance(models, list):
        raise SyncError(f"utility declaration {path}: `{VISIBILITY_PROVIDER}.models` is not a list")
    for entry in models:
        if not isinstance(entry, dict) or not isinstance(entry.get("id"), str):
            raise SyncError(f"utility declaration {path}: an entry has no string `id`")
        out[entry["id"]] = entry.get("kind") if isinstance(entry.get("kind"), str) else "utility"
    return out


def load_declarations(repo_root: Path, nodes: Iterable[NodeSources] = NODES) -> Declarations:
    decls = Declarations()
    # Activity comes from the policy (WP-4): a ChatDecl's `consumers` is the policy-derived visibility, never the catalog tag.
    active = set(load_openwebui_picker(repo_root / SERVING_POLICY_REL))
    for node in nodes:
        decls.paths[node.node] = node
        catalog_path = repo_root / node.catalog
        catalog = load_catalog(catalog_path)
        for entry in _catalog_entries(catalog, VISIBILITY_PROVIDER):
            gateway_id = entry.get("id")
            if not isinstance(gateway_id, str):
                raise SyncError(f"model catalog {catalog_path}: a {VISIBILITY_PROVIDER} entry has no string `id`")
            model_key = entry.get("modelKey")
            _checked_catalog_consumers(catalog_path, gateway_id, entry.get("consumers", []))
            consumers = [OPENWEBUI_CONSUMER] if ROUTER_PREFIX + gateway_id in active else []
            decls.chat.setdefault(gateway_id, []).append(
                ChatDecl(node.node, gateway_id, model_key if isinstance(model_key, str) else None, consumers)
            )
        local_ids = {e.get("id") for e in _catalog_entries(catalog, VISIBILITY_PROVIDER)}
        for gateway_id, levels in load_effort_levels(catalog_path).items():
            if gateway_id in local_ids:
                decls.effort_levels[gateway_id] = levels
        for gateway_id, kind in load_utility(repo_root / node.utility).items():
            decls.utility.setdefault(gateway_id, {})[node.node] = kind
        decls.configs[node.node] = load_served_config(repo_root / node.config)
    return decls


def _visibility_entry(decl: ChatDecl) -> Dict[str, Any]:
    return {"gateway_id": decl.gateway_id, "consumers": list(decl.consumers)}


def _utility_description(gateway_id: str, kinds: Dict[str, str]) -> str:
    kind = "/".join(sorted(set(kinds.values())))
    nodes = ", ".join(sorted(kinds))
    return (
        f"{gateway_id} — {kind} utility model (served on {nodes}), held hidden from the chat picker. "
        "Synced from inference-engine declarations (router utility files)."
    )


def join(offered: Iterable[str], decls: Declarations) -> JoinResult:
    """Classify and join every offered router id. Raises SyncError (before any write) on the first undeclared, doubly declared
    or unreadable id; the caller runs this over the UNFILTERED listing."""
    router_models: List[RouterEntry] = []
    visibility: VisibilityModels = {}
    errors: List[str] = []
    for row_id in sorted(set(offered)):
        gateway_id = row_id[len(ROUTER_PREFIX):]
        chat = decls.chat.get(gateway_id, [])
        utility = decls.utility.get(gateway_id)
        if utility and chat:
            errors.append(f"{row_id!r} is declared both as a utility id and as a chat id ({', '.join(d.node for d in chat)})")
            continue
        if utility:
            router_models.append(
                {
                    "id": row_id,
                    "name": gateway_id,
                    "utility": {"kind": "/".join(sorted(set(utility.values()))), "description": _utility_description(gateway_id, utility)},
                }
            )
            visibility[row_id] = {"gateway_id": None, "consumers": []}
            continue
        if len(chat) != 1:
            where = "no node's catalog" if not chat else "more than one node's catalog (" + ", ".join(d.node for d in chat) + ")"
            errors.append(f"{row_id!r} is declared by {where} -- exactly one serving node must declare every offered id")
            continue
        decl = chat[0]
        if decl.model_key is None:
            errors.append(f"{row_id!r} ({decl.node} catalog) has no `modelKey` to join to its served config")
            continue
        try:
            name, metadata = decls.configs[decl.node].metadata_for(decl.model_key)
        except SyncError as exc:
            errors.append(f"{row_id!r} ({decl.node}, modelKey {decl.model_key!r}): {exc}")
            continue
        router_models.append({"id": row_id, "name": name or gateway_id, "node": decl.node, "meta": {"llamaswap": dict(metadata)}})
        visibility[row_id] = _visibility_entry(decl)
    if errors:
        raise SyncError("offered-id join failed (no write was made):\n  " + "\n  ".join(errors))

    managed: Set[str] = set()
    for entry in router_models:
        managed.add(entry["id"])
    # Declaration-authorized retention (cycle-2 M1): a chat id still declared with `openwebui` by exactly one node stays managed
    # even when the listing lacks it, so a peer missing from one listing never retires its rows.
    for gateway_id, chat in decls.chat.items():
        if len(chat) == 1 and OPENWEBUI_CONSUMER in chat[0].consumers:
            row_id = ROUTER_PREFIX + gateway_id
            managed.add(row_id)
            visibility.setdefault(row_id, _visibility_entry(chat[0]))
    for row_id in list(managed):
        gateway_id = (visibility.get(row_id) or {}).get("gateway_id")
        for level in decls.effort_levels.get(gateway_id, []) if gateway_id else []:
            managed.add(derived_row_id(row_id, level))
    return JoinResult(router_models, visibility, managed)


def offered_router_ids(listing_ids: Iterable[str]) -> List[str]:
    """The router-offered ids of Open WebUI's listing: ids under `claude-local/`, minus this sync's own derived effort rows
    (Open WebUI lists workspace rows beside connection models; a derived row is not a router id)."""
    return sorted(
        {i for i in listing_ids if i.startswith(ROUTER_PREFIX) and len(i) > len(ROUTER_PREFIX) and DERIVED_ID_MARKER not in i}
    )
