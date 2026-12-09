#!/usr/bin/env python3
"""Sync serving-node capability metadata into Open WebUI's per-model admin config.

Sources (a two-source join, plan open-webui-to-host-c WP-2; `scripts/openwebui_sync/README.md`): the OFFERED ids are the
`claude-local/<id>` ids of Open WebUI's own listing (`GET {OPENWEBUI_URL}/api/models`, admin Bearer key); every fact about an id
comes from in-repo declarations -- a node utility file marks a utility id (held hidden, not joined), and the one node catalog that
declares a chat id gives its `modelKey`, whose `metadata` block in that node's served config (`llama/config.yaml` for host-a,
`llama/nodes/du-host-c.config.yaml` for du-host-c) carries the capability contract pinned in `docs/model-capabilities.md`.
Row ids are the router ids. An id declared by both catalogs, by neither, or whose joined metadata cannot be read, fails the
run before the first write. (The paragraphs below predate the join: read "router entry" as the joined entry, "router model
key" as the router id, and "the catalog" as the declaring node's catalog.)

Target: Open WebUI's admin "Models" API (`/api/v1/models/*`, live-verified 2026-08-24 against
v0.11.0). This script owns exactly three sub-fields of a model's stored `meta`, plus the
allowlisted numeric sampling keys inside `params` (added by
`plans/overnight-test-matrix-redesign.md` WP-5) — and only those. Everything else already
present on a row (name, the rest of `params`, access_grants, other capability toggles a human
set, tool ids, default features, ...) is read back and round-tripped unchanged, because Open
WebUI's update route replaces `name`/`meta`/`params` wholesale rather than patching:

  * `meta.capabilities.vision`      <- bool, `"image" in input_modalities`
  * `meta.description`              <- human summary (name + tool calling + reasoning level +
                                        quant/KV/flash-attention/MTP + context length)
  * `meta.llamaswap.context_length` <- int, `meta.llamaswap.context_length` on the router
  * `params.<SAMPLING_PARAM_KEYS>`  <- per-key merge from `meta.llamaswap.sampling` on the
                                        router (only the numeric allowlist below; `sampling.source`
                                        is router metadata only and is never written to `params`;
                                        every other `params` key on the row is human-owned and
                                        round-trips untouched)

It also owns `is_active` for every router-served id (user decision 2026-09-14,
`plans/bench-dashboard-serving-control.md` WP-3), driven by the visibility the model catalog
`router/catalog/catalog.json` carries (`--catalog`, default resolved from this file's own
location, never from the cwd; `plans/serving-control-redesign.md` WP-3): each `claude-local`
entry's `modelKey` + `consumers`, and the top-level `exposures` records for the llama keys the
gateway does not route. `is_active` is desired-true exactly when that model key's declared
`consumers` include `openwebui`. The route is a TOGGLE, not a setter, so the script compares the desired
value against the one it already read off `/api/v1/models/base` and posts only on a difference;
a row it had to create is RE-READ first, because a created row's default is not assumed. Every
other Open WebUI setting stays admin-owned.

Rows Open WebUI has never seen (no admin has opened/customized that model yet) don't exist in
its DB at all — this script creates them via `POST .../create` with a minimal body (id, the
router's display name, the three managed `meta` fields, and `params` seeded with whatever
allowlisted sampling keys the router model carries — `{}` for a model with no sampling block).
Existing rows are merge-updated via `POST .../model/update`. A router id with no live
counterpart (a retired/renamed model key — see the alias-contract discussion in
`llama/config.yaml`'s header) is reported and left untouched; this script never deletes —
hiding a model is deactivation, not deletion.

Three further concerns joined this script in `plans/owui-effort-rows-and-arming.md` WP-2, all
driven by repo-owned declarations and all subject to the same "own a named field, round-trip
everything else" rule:

  * **Arming.** Every row this script drives to `is_active: true` (base row or derived row) gets
    `meta.toolIds ⊇ arm_tool_ids` and `meta.defaultFeatureIds ⊇ arm_feature_ids` from
    `scripts/openwebui-policy.json` (`--policy`, default resolved from this file's location),
    minus that policy's `retire_tool_ids`/`retire_feature_ids`. The merge is append-only against
    what the row already carries, so a human-added extra id survives. A row driven INACTIVE gets
    no arming change at all — its lists round-trip untouched.
  * **Derived effort rows.** For every router model whose catalog entry (the `claude-local`
    entry naming it as `modelKey`) carries `effortKwargs`, this script
    owns one Open WebUI row per reasoning level, id `<model key>--effort-<level>`, name
    `<router display name> · <level>`, `base_model_id` = the model key, `params` = the base's
    sampling keys plus `reasoning_effort: <level>`, `meta` = the same three managed fields as the
    base plus arming. The levels are the DISTINCT `reasoning_effort` values in that entry plus
    `none`, in the canonical order `none, low, medium, high, xhigh`; a gateway id with no entry
    gets no derived rows. `params.reasoning_effort` is sync-owned on DERIVED rows only — on a
    base row it stays human-owned and is never read or written.
  * **Retirement.** An Open WebUI row that matches no current router model key and is not a
    currently derivable derived id is a retirement CANDIDATE only if this script provably owns
    it: it carries the `meta.llamaswap` marker, or its id has the `--effort-` derived shape, or
    it is listed in the policy's `retire_legacy_ids`. An active candidate is retired (`RETIRE` —
    `is_active: false` via the toggle route, verified by re-read); an already-inactive one is
    just reported. Any other unmatched row is printed as `UNMANAGED` and never touched: an
    admin's or another connection's row is not this script's to deactivate. Retirement is
    computed against the UNFILTERED router listing even under `--only`, and `--only` never
    retires anything.

Row enumeration needs both admin routes: `GET /api/v1/models/base` returns only rows with
`base_model_id: null` (derived rows are invisible there) and `GET /api/v1/models/export` returns
every workspace row (those WITH a `base_model_id`), including inactive ones. The complete row set
is their union; a single row is re-read via `GET /api/v1/models/model?id=<id>`.

Credentials: `OPENWEBUI_URL` and `OPENWEBUI_API_KEY` come from the environment (or the
`--openwebui-url`/`--openwebui-key` flags) — there is no default and nothing is ever written to
a file or logged. Nothing is ever sent to the router or the llama tier.

Dry-run (the default) prints the intended per-model diff and makes no mutating call. For a
model with NO existing row the dry-run prints `CREATE` plus the INTENDED `is_active` — there is
no observed value to transition from, so it never prints a fabricated transition. `--apply`
performs the sync; running `--apply` twice in a row must show an empty diff on the second run
(the desired state is a pure function of Open WebUI's offered ids plus the in-repo declarations).

Fail-closed: a missing, unparseable or unknown-schema declaration (catalog OR policy), an
entry carrying a consumer token outside the closed vocabulary, or a
router id no entry declares, all stop the run before any mutating call.

Module map (`scripts/openwebui_sync/`, one synchronization domain, four seams):

  * `declarations.py` -- the repo-owned inputs above (catalog visibility + effort ladder, policy) and
                         their fail-closed loaders and default paths.
  * `planner.py`      -- pure decisions: the managed-field contract, the create/update/toggle
                         matrix, arming merges, derived ids, the retirement partition. No I/O.
  * `client.py`       -- Open WebUI/router endpoint shapes, auth, timeouts, read-after-write.
  * `runner.py`       -- one row (base or derived) planned, printed and, under `--apply`, done.
  * `types.py`        -- the shapes that cross those seams.

This file stays the stable entry path (`python3 scripts/sync-openwebui-capabilities.py ...`)
and owns the CLI coordination itself: argument parsing, fetch order, `--only`, dry-run/apply
selection, and the run header/summary.
"""


from __future__ import annotations

import argparse
import os
import sys
from pathlib import Path
from typing import Dict, List

# Import safety (both entry paths, deliberately): when this file is RUN, `scripts/` is already
# `sys.path[0]`; when it is importlib-loaded from an absolute path (its hyphenated filename
# makes a normal `import` impossible, so each `scripts/test_sync_*.py` module loads it
# that way), it is not on the path at all. Putting its own directory on `sys.path` here makes
# the package resolvable from both, with no loader change in the tests and no dependence on cwd.
sys.path.insert(0, str(Path(__file__).resolve().parent))

from openwebui_sync import client, planner, runner  # noqa: E402
from openwebui_sync.client import (  # noqa: E402  (re-exported: stable public names)
    apply_model,
    fetch_offered_ids,
    fetch_openwebui_row,
    fetch_openwebui_rows,
    fetch_saved_defaults,
    retire_row,
    toggle_is_active,
)
from openwebui_sync.declarations import (  # noqa: E402
    CONSUMER_VOCABULARY,
    EFFORT_LEVEL_ORDER,
    OPENWEBUI_CONSUMER,
    POLICY_LIST_FIELDS,
    POLICY_SCHEMA,
    CATALOG_SCHEMA,
    default_catalog_path,
    default_policy_path,
    desired_is_active,
    effort_levels_for,
    gateway_id_for,
    load_catalog,
    load_effort_levels,
    load_policy,
    load_visibility,
)
from openwebui_sync.errors import SyncError  # noqa: E402
from openwebui_sync import sources  # noqa: E402
from openwebui_sync.served_config import parse_served_config  # noqa: E402
from openwebui_sync.planner import (  # noqa: E402
    DERIVED_ID_MARKER,
    DERIVED_NAME_SEPARATOR,
    SAMPLING_PARAM_KEYS,
    build_description,
    compute_desired,
    derived_row_id,
    derived_row_name,
    is_retirement_candidate,
    merge_arming,
    plan_change,
    plan_is_active,
)


# The names this file re-exports are a stable surface: the `scripts/test_sync_*.py` modules
# reach them through the importlib-loaded module, and an operator reading the entry script
# should see the whole vocabulary in one place. They are imports, not wrappers -- the owner
# module above is the single definition site for each.
__all__ = [
    "DERIVED_ID_MARKER",
    "DERIVED_NAME_SEPARATOR",
    "CATALOG_SCHEMA",
    "CONSUMER_VOCABULARY",
    "EFFORT_LEVEL_ORDER",
    "OPENWEBUI_CONSUMER",
    "POLICY_LIST_FIELDS",
    "POLICY_SCHEMA",
    "SAMPLING_PARAM_KEYS",
    "SyncError",
    "apply_model",
    "build_description",
    "client",
    "compute_desired",
    "default_catalog_path",
    "default_policy_path",
    "derived_row_id",
    "derived_row_name",
    "desired_is_active",
    "effort_levels_for",
    "fetch_openwebui_row",
    "fetch_openwebui_rows",
    "fetch_offered_ids",
    "fetch_saved_defaults",
    "parse_served_config",
    "sources",
    "gateway_id_for",
    "is_retirement_candidate",
    "load_catalog",
    "load_effort_levels",
    "load_policy",
    "load_visibility",
    "main",
    "merge_arming",
    "parse_args",
    "plan_change",
    "plan_is_active",
    "planner",
    "retire_row",
    "runner",
    "toggle_is_active",
]


# Retired input flags -> the error naming what replaced them.
RETIRED_FLAGS = {
    "--visibility": "visibility and the effort ladder come from the node catalogs under --repo-root",
    "--gateway-config": "visibility and the effort ladder come from the node catalogs under --repo-root",
    "--catalog": "the declarations (every node's catalog, utility file and served config) are read under --repo-root <path>",
    "--router-url": "the offered ids come from Open WebUI's own listing (--openwebui-url / $OPENWEBUI_URL, GET /api/models)",
}


def parse_args(argv: List[str]) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description=(
            "Sync the router ids Open WebUI is offered (its own /api/models listing) into Open WebUI per-model config, "
            "joined to the serving node's catalog and served-config metadata."
        ),
        epilog=(
            "OPENWEBUI_URL and OPENWEBUI_API_KEY must come from the environment or the "
            "--openwebui-url/--openwebui-key flags -- there is no default. Prefer the "
            "environment variables: a flag value is visible in shell history and process "
            "listings on a shared host."
        ),
    )
    p.add_argument(
        "--openwebui-url",
        default=os.environ.get("OPENWEBUI_URL"),
        help="Open WebUI base URL (default: $OPENWEBUI_URL; required)",
    )
    p.add_argument(
        "--openwebui-key",
        default=os.environ.get("OPENWEBUI_API_KEY"),
        help="Open WebUI admin API key (default: $OPENWEBUI_API_KEY; required, never logged)",
    )
    p.add_argument(
        "--repo-root",
        default=None,
        metavar="PATH",
        help=(
            "repo root the declarations are read under -- each node's catalog, utility file and served config "
            "(default: this script's own repo, never the cwd)"
        ),
    )
    # Retired flags (`--visibility`/`--gateway-config` with router/visibility.json; `--catalog`/`--router-url` with the
    # two-source join, plan open-webui-to-host-c WP-2): still parsed so naming one is a clear error naming the replacement.
    for retired in RETIRED_FLAGS:
        p.add_argument(retired, default=None, metavar="VALUE", help=argparse.SUPPRESS)
    p.add_argument(
        "--policy",
        default=None,
        metavar="PATH",
        help=(
            "arming/retirement policy path (default: <repo>/scripts/openwebui-policy.json, "
            "resolved from this script's own location, never from the cwd)"
        ),
    )
    p.add_argument(
        "--only",
        action="append",
        default=None,
        metavar="MODEL_ID",
        help="restrict the sync to this router id, e.g. claude-local/<id> (repeatable); default is all offered ids",
    )
    p.add_argument(
        "--apply",
        action="store_true",
        help="perform the mutating sync; default is dry-run (print the diff, change nothing)",
    )
    p.add_argument(
        "--quiet",
        action="store_true",
        help=(
            "print only what changed or went wrong: omit the header, no-op model blocks, an "
            "unmatched-rows section with nothing to retire, and an all-zero summary line "
            "(mutations, FAIL lines, warnings and errors are unchanged)"
        ),
    )
    return p.parse_args(argv)


def print_header(
    args: argparse.Namespace,
    repo_root: Path,
    policy_path: Path,
    model_count: int,
) -> None:
    """The run banner: mode plus every input this run resolved, before the first row."""
    print(f"=== sync-openwebui-capabilities: {'APPLY' if args.apply else 'DRY-RUN'} ===")
    print(f"open webui: {args.openwebui_url}")
    print(f"repo root:  {repo_root}")
    print(f"policy:     {policy_path}")
    print(f"models:     {model_count}")
    print()


def main(argv: List[str]) -> int:
    args = parse_args(argv)

    if not args.openwebui_url:
        print(
            "error: Open WebUI base URL not set -- pass --openwebui-url or set $OPENWEBUI_URL",
            file=sys.stderr,
        )
        return 2
    if not args.openwebui_key:
        print(
            "error: Open WebUI API key not set -- pass --openwebui-key or set "
            "$OPENWEBUI_API_KEY",
            file=sys.stderr,
        )
        return 2

    for retired, replacement in RETIRED_FLAGS.items():
        if getattr(args, retired.lstrip("-").replace("-", "_")) is not None:
            print(f"error: {retired} is retired -- {replacement}", file=sys.stderr)
            return 2

    repo_root = Path(args.repo_root) if args.repo_root else sources.default_repo_root()
    policy_path = Path(args.policy) if args.policy else default_policy_path()

    # Fail-closed, and deliberately BEFORE the first HTTP call: a malformed declaration or policy
    # must stop the run without a single mutating request having been possible.
    try:
        declarations = sources.load_declarations(repo_root)
        policy = load_policy(policy_path)
    except SyncError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    try:
        offered = sources.offered_router_ids(fetch_offered_ids(args.openwebui_url, args.openwebui_key))
        existing_rows = fetch_openwebui_rows(args.openwebui_url, args.openwebui_key)
        # The whole UNFILTERED listing is classified and joined before `--only` narrows the walk and before any write: an
        # undeclared, doubly declared or unreadable id stops the run here (and, computed after the filter, every other
        # model's rows would look like orphans).
        joined = sources.join(offered, declarations)
    except SyncError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    router_models = joined.router_models
    visibility_models = joined.visibility
    effort_levels = declarations.effort_levels
    managed_ids = joined.managed_ids

    if args.only:
        wanted = set(args.only)
        router_models = [m for m in router_models if m["id"] in wanted]
        missing = wanted - {m["id"] for m in router_models}
        for mid in sorted(missing):
            print(f"warning: --only {mid} not found in Open WebUI's offered ids", file=sys.stderr)

    router_models = sorted(router_models, key=lambda m: m["id"])
    if not args.quiet:
        print_header(args, repo_root, policy_path, len(router_models))

    counts: Dict[str, int] = {"create": 0, "derive": 0, "update": 0, "toggle": 0, "noop": 0}
    failures = 0
    for entry in router_models:
        model_counts, model_failures = runner.sync_model(
            entry,
            visibility_models=visibility_models,
            effort_levels=effort_levels,
            existing_rows=existing_rows,
            policy=policy,
            apply=args.apply,
            openwebui_url=args.openwebui_url,
            api_key=args.openwebui_key,
            quiet=args.quiet,
        )
        for action, count in model_counts.items():
            counts[action] = counts.get(action, 0) + count
        failures += model_failures

    retirement = planner.classify_unmatched_rows(
        existing_rows, managed_ids, policy["retire_legacy_ids"]
    )
    failures += runner.retire_rows(
        retirement,
        apply=args.apply,
        only=args.only,
        openwebui_url=args.openwebui_url,
        api_key=args.openwebui_key,
        quiet=args.quiet,
    )

    runner.report_saved_defaults(
        retirement, openwebui_url=args.openwebui_url, api_key=args.openwebui_key, quiet=args.quiet
    )

    nothing_done = not failures and not any(
        (counts["create"], counts["derive"], counts["update"], counts["toggle"],
         len(retirement.active))
    )
    if args.quiet and nothing_done:
        return 0
    print(
        f"summary: {counts['create']} create, {counts['derive']} derive, "
        f"{counts['update']} update, {counts['toggle']} visibility toggle, "
        f"{counts['noop']} unchanged, {len(retirement.active)} retire, "
        f"{len(retirement.unmanaged)} unmanaged"
    )
    if failures:
        print(f"error: {failures} model(s) failed -- see the FAIL / APPLY FAILED lines above")
        return 1
    return 0


if __name__ == "__main__":
    import sys

    if not {"-h", "--help"} & set(sys.argv[1:]):
        from build_id import handle_build_flags

        _build_rc = handle_build_flags(sys.argv[1:], __file__)
        if _build_rc is not None:
            sys.exit(_build_rc)
    sys.exit(main(sys.argv[1:]))
