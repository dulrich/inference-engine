# Changelog — router

All notable changes to the inference-engine `router` component, released as `router-vX.Y.Z` tags. Release rule: the `publish` skill's `## Releases` section.

## Unreleased

- Catalog: new `claude-local` rows `qwen4-35b-a3b-iq2xxs-strata-mtp-c256k-kvi8` (model key `Qwen4-35B-A3B-UD-IQ2_XXS-strata`) and `qwen4-35b-a3b-cloudroom4-strata-mtp-c256k-kvi8` (model key `Qwen4-35B-A3B-Cloudroom-4bit-strata`), each `consumers: ["cc", "openwebui"]` with the Qwen4 effort map and `maxOutputTokens` 32000; added after the llama fit gate admitted both models (plan `strata-qwen4-serving` WP-3). The Claude Code picker gains two rows. Existing rows are unchanged.
- Catalog: new `claude-local` row `qwen4-35b-a3b-q4kxl-strata-mtp-c256k-kvi8` (model key `Qwen4-35B-A3B-UD-Q4_K_XL-strata`, `consumers: ["cc", "openwebui"]`, the Qwen4 effort map, `maxOutputTokens` 32000), added after the llama fit gate admitted the model (plan `strata-qwen4-q4kxl-serving` WP-1); the Claude Code picker lineup gains the row.
- Catalog: new `claude-local` row `qwen4-35b-a3b-iq2xxs-mtp-c256k-kvq4` (model key `Qwen4-35B-A3B-UD-IQ2_XXS-coder`, `consumers: ["cc"]`, `maxOutputTokens` 32000) and the Claude Code picker row moved to it; `qwen4-35b-a3b-iq2xxs-kvq8` keeps only `openwebui` (plan `qwen4-coding-recipe-and-replay-trial` WP-1).
- Routing: one id classifier decides both whether this node declares a model id and what the local answer is (plan `tn-review-federation-contract-diet` WP-R1). Which requests stay local and which go to a peer is unchanged. A bare id that only a non-default provider declares still gets its `model_resolution` 400, and the message now names the `provider/model` form that routes it. Peer advertisements match the provider prefix case-insensitively.
- Internal: `relay.rs` split into `relay/{tap,reply,admit}.rs`, `federation.rs` and `listing.rs`, and the gateway tests share one harness (plan `tn-review-federation-contract-diet` WP-R2). No behaviour change. The federation cells of `smoke-router.sh` moved to the new `smoke-federation.sh`, which `smoke-router.sh --federation` calls once with its baseline results; the CLI is unchanged.
- Catalog reload: the catalog and utility files reload as one pair with one status, so a catalog edit that collides with a live utility id is rejected and the last good pair stays live (plan `tn-review-federation-contract-diet` WP-R3). `check-catalog` also validates against `GATEWAY_UTILITY_PATH` when it is set and non-empty. New `inference-router --check-config [--config P --catalog P --utility P]` validates a whole config, catalog and utility triple against a placeholder credential environment, without binding a port or starting telemetry.
- Telemetry: the request-telemetry sink no longer switches off for good after a write error (plan `tn-review-federation-contract-diet` WP-R4). Its queue is bounded and counts what it drops; a failing directory is retried with backoff (1 s doubling to 5 min) and the sink recovers on its own. `/health` adds `telemetry:{state,lastError,droppedLines}`; the top-level `status` is unchanged.
- Installer: `router/install.sh` and `sidecar/install.sh` share one generation library, `scripts/lib/generation.sh` (plan `tn-review-federation-contract-diet` WP-R5). A forward install now runs the new binary's `--check-config` on the staged config, catalog and utility before anything switches, and a failure changes nothing; `--rollback` skips the check. Each generation records its catalog and utility in a `selection` file. The committed configs now name the loopback upstreams (`127.0.0.1:4811`, `127.0.0.1:4877`): the install copies the config byte for byte and refuses a container-only host instead of rewriting it. The `current`/`previous` pointers are written by rename, and the gateway key reaches curl on stdin, never on a command line. The `healthcheck` default sidecar URL is now `http://127.0.0.1:4877/healthz`.
- Docs: the router contracts describe host generations, the loopback `127.0.0.1:4811` upstream, federation first with host-b as a chained client, and case-folded provider prefixes; the `healthcheck` doc comment names the standalone image HEALTHCHECK (plan `tn-review-federation-contract-diet` WP-R12).

## 0.4.0 — 2026-12-06

- Catalog: the `claude-local` row for `gemma-4-12b-qat` is removed (plan `qwen4-serve-retire-gemma` WP-7), following its retirement from llama serving. This is a removal: requests for `claude-local/gemma-4-12b-qat` now fail at model resolution. Its one consumer was the parked Open WebUI stack; the replacement is `qwen4-35b-a3b-iq2xxs-kvq8`.

## 0.3.0 — 2026-12-06

- Catalog: the six `claude-local` rows for the retired llama models (`qwen36-a3b`, `qwen38-27b-iq3s` and its `-off`, `-low`, `-medium` and `-high` effort ids) are removed (plan `qwen4-serve-retire-gemma` WP-6). This is a removal: requests for those ids now fail at model resolution. None had a consumer at removal; the picker label rows stay as label lookups.
- New routed id `claude-local/qwen4-35b-a3b-iq2xxs-kvq8` (plan `qwen4-serve-retire-gemma` WP-3), consumers Claude Code picker and Open WebUI, with an effort map: `low` and `medium` to `reasoning_effort: low`, `high` to `high`, `xhigh` and `max` to `xhigh`, thinking disabled to `enable_thinking: false`; `maxOutputTokens` 32000. `inkling-2-mini-q2kxl-kvq8` leaves the Claude Code picker (`consumers` now empty) and stays routed by id. The `LOCAL_VISION` and `LOCAL_EFFORT` test slots move to the new id.
- The local leg no longer relays `output_config.effort` to a local model (plan `qwen4-serve-retire-gemma` WP-1): effort reaches it only through the catalog row's `effortKwargs`. An `output_config` left empty is dropped; its other keys and `thinking` are forwarded unchanged.

## 0.2.0 — 2026-12-06

- Federation (plan `inference-federation`): a router may list `peers` in its config and relay a model id it does not serve itself to the peer that does. Peer lists are polled every 15 s and treated as stale after 60 s; a peer that is down, stale or over its cap is skipped cleanly. New optional config keys: `nodeName`, `peers`, `peerConcurrencyCap`, `localKeyOffLoopback` (default `true`).
- Peers authenticate with their own keys (`INFERENCE_ROUTER_PEER_KEY_<NODE>`), separate from the local-client key, which can be restricted to loopback. A peer key may list and use only the ids the node serves itself plus the peer's `allowProviders`; anything else is a 403 `peer_scope`. A relayed request carries `x-inference-hop: 1` and is never relayed onward. A peer over `peerConcurrencyCap` gets a 503 with `retry-after: 1` and `error.code` `peer_cap`.
- `/v1/models` merges the peers' ids into one list; entries gain `node`, `kind`, `max_input_tokens` and `nodes[]`. `/health` gains `peers[]` (`name`, `state`, `lastSuccessAgeMs`, `advertised`).
- Utility routes: `/v1/embeddings` and `/v1/rerank` serve the ids declared in a separate utility file (schema `model-utility-v1`, `catalog/utility.json` by default, `GATEWAY_UTILITY_PATH`), local or relayed to a peer.
- Per-node selectors: `INFERENCE_ROUTER_CONFIG_FILE`, `INFERENCE_ROUTER_CATALOG_FILE` and `INFERENCE_ROUTER_UTILITY_FILE` choose a node's config, catalog and utility files; unset keeps the generic defaults.
- `router/install.sh --preflight` prints the node name and its peer names alongside the topology.
- `smoke-router.sh` is node-aware on a bare run and gains `--federation <peer> --peer-local-key accepted|refused` for the two-node acceptance.
- Catalog: the five `consumers: []` exposure rows for the retired llama models (`gemma-4-26B-A4B-it-qat-UD-Q4_K_XL`, `Qwen3.8-27B-UD-IQ3_XXS`, `Qwen3.8-27B-UD-Q3_K_XL`, `Ling-3.0-tiny-UD-Q6_K_XL`, `Ling-3.0-tiny-Q8_0`) are removed (plan `model-store-cleanup`). No picker or launch-profile change.
- The `inference-engine-router` container is retired (plan `live-cutover-router-and-sidecar` WP-6): the router runs only as host generations (`router/install.sh`, `--rollback`); the image build stays a crate gate, and the differential harness's deployed target is the installed generation binary.
- A cut Anthropic-shape SSE stream ends with one terminal `event: error` frame (`api_error`) instead of stopping bare, for an upstream body that fails after headers and for a stream still open at the retire deadline (the deadline cancels each open stream inside the existing 5 s exit bound). A partial frame is terminated with `\n\n` first, a stream that already relayed `message_stop` gets nothing, and SIGTERM cuts, non-SSE bodies and the OpenAI route are unchanged (plan `live-cutover-router-and-sidecar` WP-5).
- Host generations (plan `live-cutover-router-and-sidecar` WP-2): the binary serves on sockets inherited from systemd (`LISTEN_FDS`), declares `READY=1` once serving, and retires on SIGUSR1 (stop accepting, finish in-flight requests, exit 0; exit 3 at `INFERENCE_ROUTER_RETIRE_DEADLINE_MS`, default 30 min). SIGTERM/SIGINT unchanged. `/health` adds `activation` (`INFERENCE_ROUTER_ACTIVATION`, else `unmanaged`) and `build`.
- `INFERENCE_ROUTER_GATEWAY_KEY` is the client key when `AUTH_STATIC_API_KEYS` is unset (the container sets both; unchanged).
- Telemetry: rotation and pruning are overlap-safe for two writers on one directory (state re-read from the directory per batch).
- New `router/install.sh` and units (`inference-router@.service.in`, `inference-router.socket`, `inference-router-hold.service`, opt-in `inference-router-wg.socket.in`): host install with rendered topology, `--preflight`, `--rollback`, `--rust-bin`. The container path is unchanged.
- The serving dispatcher's catalog validator uses the installed generation (`current`) when one exists, else the container.
- Units: `NonBlocking=yes` on the hold unit and the generation template, and `install.sh` starts the sockets before the hold unit. systemd refuses a socket whose hold unit is already active (a first install failed there), and each unit start cleared `O_NONBLOCK` on the listeners a running generation shares, which hung that generation.

- Security: the gateway lockfile moves to rustls-webpki 0.103.16 and webpki-root-certs 1.0.12.
- Security: bump `url` 2.5.8 → 2.5.9 (and `form_urlencoded` 1.2.2 → 1.2.3) for RUSTSEC-2026-0592.
- Models: gpt-6.2-sol (default effort medium, suffix ids `-low`/`-high`) and gpt-6.2-astra (default low, `-medium`/`-high`) route on both codex providers and are picker rows; bare gpt-6.1-sol leaves the picker but stays routable.
- The `--build` / `--version` build id ignores control-plane paths (helper copies, build scripts, vendored packages).
- `smoke-tool-search.sh`: checks 1 and 3 count tools without `mcp__` connector entries, and the codex leg's check-5 threshold is re-baselined to 3910 tokens for Claude Code 2.1.328.

## 0.1.0 — 2026-11-10

- Owned Rust gateway (`router/gateway/`, static `inference-router` binary) serving the Anthropic protocol on a single loopback port.
- Routes `claude-local/*` to the local GPU tier, passes subscription Claude through as a pure OAuth passthrough, and tees to OpenRouter on both the OpenAI-compatible and native Anthropic shapes.
- Routes codex provider ids to the codex sidecar.
- Ships `smoke-router.sh`, `smoke-tool-search.sh` and a model-picker lineup generator, with a Rust test suite under `router/gateway/` and a `router/test` suite.
