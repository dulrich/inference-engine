# fleet-status-v1 fixtures

Shared fixtures for the router's status API (plan `inference-console-serving-views` WP-2), consumed by the crate tests and by the console (WP-5).

- `node-status-v1.json` — one node's view (`GET /v1/serving/node`), and `fleet-status-v1.json` — the fleet document (`GET /v1/serving/status` and `<ROUTER_TELEMETRY_DIR>/fleet-status.json`). Both are **generated** by `router/gateway/tests/status.rs` `committed_documents_match_the_generator`, which fails when they drift; regenerate with `UPDATE_FIXTURES=1 cargo test --manifest-path router/gateway/Cargo.toml --test status`. Never hand-edit them. The live documents add `ageMs` beside each view (the fixture's own view carries a fixed one).
- `llama-swap/running.json`, `llama-swap/running-empty.json`, `llama-swap/models.json` — captured-shape llama-swap payloads (sanitized names) that pin the key → alias join: `/running` names model keys, passive `/v1/models` maps each key to `meta.llamaswap.aliases`. `fx-orphan-key` is a resident key `/v1/models` does not list (reported in `unmatched`, never dropped); the empty `running[]` means nothing resident, not runtime down.
- `sidecar/healthz-degraded.json` — the codex sidecar's 503 `/healthz` body with one persona down and one up: only the down persona's targets are `runtime-unreachable`.

The fixture fleet: `fx-tower` (llama tier with a disabled group, two sidecar personas, a hosted passthrough and a chained provider), a fresh peer `fx-host-c`, a `stale` peer (targets Unknown) and a pre-status `status-unsupported` peer.
