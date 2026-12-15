# codex-sidecar

An Anthropic-Messages front end over `codex app-server`. Claude Code talks to the router at `:4813`; the router's `codex-<persona>` providers talk to this sidecar; the sidecar drives one long-lived `<persona> app-server` child per persona over JSON-RPC on the child's stdio pipe.

A single Rust binary (`rs/`, binary `codex-sidecar`). The black-box test suite under `test/` runs under bun (`bun test ./test`), `node:*` built-ins only, zero npm dependencies.

```
Claude Code ──► router :4813 ──► codex-sidecar :4877 ──► codex-a app-server  (Luna / Sol / Astra)
                                                    └──► codex-b app-server
```

## Shape

- **One child per persona.** The persona name is the provider name, the URL path segment, the `SIDECAR_PERSONAS` entry and the executable spawned (`codex-a app-server`) — all the same string. The wrappers are resolved from `PATH`; no codex path is ever hard-coded.
- **The adapter never intermediates the codex credential.** No `auth.json` read, no token in the environment, no login flow: the child owns its own `$CODEX_HOME` and refreshes OAuth itself. The child's stdin pipe stays open for its lifetime (all JSON-RPC travels over it); only the *service's* inherited stdin is detached (`StandardInput=null` in the unit).
- **Session identity is one codex thread per (`session_id`, agent scope)**, where `session_id` is parsed from the `metadata.user_id` JSON string. Two concurrent sessions never share a codex thread — and neither do a parent and its subagents, which Claude Code gives the *same* `session_id` by design. The scope witness is the `cc_is_subagent=true;` token in the billing line that leads `system`: the `x-claude-code-agent-id` header would be the better discriminator but the gateway's header allowlist strips every `x-claude-code-*` header before the sidecar sees the request, so the sidecar keys on body-level fields only (it will prefer the header if one ever arrives). The parent's key stays the bare `session_id`, so a mid-session system-prompt change cannot fragment its thread; a subagent's key is `<session_id>:sha256(system-minus-billing-line + first user text)[:16]`, both of which are byte-identical across that subagent's own turns. Known limit: two *concurrent* subagents of one parent with an identical system prompt **and** an identical first prompt still share a key. When no `session_id` is present the key falls back to `sha256(system + first user text)` and a `weak-session-key` warning is logged — warned, never silent. A weak key shares a session only with a byte-identical in-flight twin (it joins) or a strict history extension whose assistant message is the answer that session emitted; any other request gets a fresh session and thread (`weak-session-isolated`), and the displaced session finishes its in-flight work, never superseded, then is retired (`session-retired`).
- **Working directory** comes from the `Primary working directory:` line of the `role:"system"` environment message, parsed *before* those entries are filtered out of the conversation. Fallbacks: `SIDECAR_CWD`, then an empty state directory (so no stray `AGENTS.md` is loaded).
- **Interleaved `role:"system"` messages are dropped from the *turn* but their text is kept.** They are never a new turn, so `normalize_request()` moves them into `Normalized.other_msgs`, out of the conversational `msgs` — but Claude Code advertises the deferred-tool name list (`ENABLE_TOOL_SEARCH`), the agent-type listing and the installed-skills listing **only** there, never in top-level `system`. `interleaved_system_text()` collects them in message order and `base_instructions_of()` folds them into the thread's `baseInstructions` after the preamble and the client's system text. With nothing interleaved the result is byte-identical to the old preamble + system string. That fold happens at `thread/start`; later ones are forwarded mid-thread (`sysctx.rs`). Each entry is an *occurrence* in the ordered input (trimmed text plus how many equal entries precede it, so equal text at two positions is two), and the session tracks which occurrences the thread has been given: those folded at `thread/start` count as delivered, and a rewind or rehydration (a new thread) recomputes the set from the transcript it starts with. Every request offers its occurrences to the session, including a request that joins an in-flight owner or is answered by replay; unseen ones are queued and leave on the next delivery boundary, whichever comes first, marked delivered only as the frame is sent: in `tool-result` mode an extra `inputText` item on the first answered tool output (once per request), otherwise prepended to the `turn/start` input text. The text is wrapped in `<harness-context>\n…\n</harness-context>` so the model reads it as harness context, not tool output. A request with nothing new produces byte-identical frames; `turn/steer` is not used (results are delivered inside the parked turn). The dedupe/join/replay digest and the subagent discriminator hash top-level `system` only and are unaffected. `config-verified` carries `interleavedSystemChars`; the `http` row's `nSystemRole` still counts the dropped entries and `nSystemForwarded` counts the occurrences that request's own frames carried (0 when none).
- **The security boundary is a runtime item-type filter, not thread config.** Any `item/started` whose `item.type` is not `agentMessage | reasoning | dynamicToolCall | userMessage | contextCompaction` (compaction is codex's own context management, not execution, so it is in band) — and any approval request, since `approvalPolicy` is `never` — triggers `turn/interrupt`, an HTTP 502, a `security-event` log line, and marks the persona `degraded`; the child is then killed so the normal restart path brings it back. The filter and the pinned `features.*` flags are **not** env-overridable. Native web search is disabled by thread config (top-level `web_search: "disabled"` in `thread-config.json`, sent unchanged on `thread/start`), so a native search no longer trips the boundary in normal use; a `webSearch` item that still arrives trips it as before (the filter stays the backstop; the string mode is not read back, the app-server does not report it). One exception is per thread, not global: `imageGeneration` is in band **only** on a thread whose verified `image_generation` reading is on (below); everywhere else it trips the boundary as before.
- **Image generation is off unless `SIDECAR_IMAGE_GENERATION` turns it on, and only for co-located clients.** `off` (default) declares `features.image_generation: false` on every thread exactly as the pinned file does; `parent` declares it true on parent-scope threads only; `all` on every thread. A request carrying the router-set `x-inference-peer-origin` mark (a peer-link caller; the router never forwards an inbound copy) is declared false whatever the setting (unless it opts in to inline delivery under `SIDECAR_IMAGE_PEER=inline`, next bullet): a tower-local path is useless to a chained client. Verified on requires an explicit boolean `true` readback from the oracle; a missing or non-boolean reading is verified off (and the item then trips), an explicit `false` is a mismatch. On `item/completed` the sidecar checks, in order, the verified reading, the persona/thread/item ids (`[A-Za-z0-9_-]{1,128}`), the per-thread count cap and the byte cap (on the base64 length, before decoding), then writes the inline `result` to the **sandbox tree** `<SIDECAR_STATE_DIR>/generated/<persona>/<threadId>/<itemId>.png` (dirs 0700, file 0600, `create_new`, no symlink follow) and hands the client `[generated image saved: <abs path> (<W>x<H>); revised prompt: …]`; a `failure` becomes text naming the limit and reset; a `fileId`-only item is reported and logged, never fetched. No model- or client-supplied path or name is ever written. **Codex writes its own copy** to `savedPath` (`<CODEX_HOME>/generated_images/<threadId>/`) before the sidecar sees the item; on every terminal path the sidecar deletes it only if it canonicalises inside that per-thread root of this persona's `SIDECAR_CODEX_HOME`, else leaves it and logs `image-cleanup-skipped`. The log-retention pass also ages out `generated/<persona>/<threadId>/` and `generated_images/<threadId>/` residue by `SIDECAR_LOG_KEEP_DAYS` (mtime, no symlink follow). Rows: `image-generated`, `image-generation-failed` (never the base64). App-server stdout lines over 48 MiB are discarded unparsed (`frame-oversize`) and the child restarted.
- **Inline delivery is a per-request opt-in under `SIDECAR_IMAGE_PEER=inline`.** A request opts in with `"image_generation": true` (a JSON boolean; anything else is no opt-in) in its `metadata.user_id` JSON. The effective image policy is `off` (the base setting does not declare for the scope, or a peer-marked request without both `SIDECAR_IMAGE_PEER=inline` and the opt-in), `path` (the text above: a non-peer request without the opt-in, or any opt-in while `SIDECAR_IMAGE_PEER=off`) or `inline` (base declares for the scope, `SIDECAR_IMAGE_PEER=inline` and the opt-in, peer-marked or not); with the default `off` every request behaves as before. The policy is fixed at `thread/start` and is part of the session identity: under `inline` the session key gains `#image=inline` (or `#image=off` for a peer-marked `off` whose scope the base declares), so a request of another policy never reuses, rekeys onto, forks, joins or replays that thread. On an `inline` thread the same checks run (verified reading, ids, count cap, byte cap on the base64 length, decode, PNG signature and IHDR), no sandbox file is written, and the client gets one `{"type":"image","source":{"type":"base64","media_type":"image/png","data":…}}` block (SSE `content_block_start` + `content_block_stop`, or in `content[]`) followed by the text `[generated image (<W>x<H>); revised prompt: …]`. The block goes to the owner and every joiner attached at that moment; a late joiner and a replayed outcome get the text only. The base64 never enters the turn text, transcript, log or outbox rows, the replayed outcome or any digest (`image-generated` carries `delivery: "inline"`, bytes and dims). The `config-verified` row's `imageGeneration` carries `optIn`, `peerSetting` and `policy`; `status.sh` prints them.
- **`thread-config.json` sets `model_auto_compact_token_limit: 200000`.** With autocompact off, Claude Code hard-blocks a session at window − 23,000 = 235,400 tokens; compacting the codex thread at 200,000 leaves ~35k headroom below that block. It is a lever, not a guarantee. The `contextCompaction` items codex emits while compacting are in band, and an all-input-zero `thread/tokenUsage/updated` interim during compaction never replaces the last non-zero usage figure.
- **The prefix trim is verified, not assumed.** `thread/start` sends the pinned `thread-config.json` (`project_doc_max_bytes: 0`, `web_search: "disabled"`, plus twenty `features.*` flags set `false`, `standalone_web_search` among them); the response's `instructionSources` must contain at most the persona `AGENTS.md`, and no hook or MCP-server startup may have fired. Anything else fails closed with a 502 and a `config-unverified` line, because `config` silently ignores unknown keys.
- **The declared feature posture is read back and verified too** (2026-09-14). After those checks, `thread/start` reads `experimentalFeature/list {threadId}` — the app-server's per-thread flag oracle — and any declared key the thread reports with the other value fails the thread closed the same way (`features not honoured: multi_agent=true (declared false)`); so does an oracle that errors (`feature oracle unavailable: …`), never a warning. `unified_exec` is exempt (catalog-pinned true), and a key this binary does not report at all is counted on `unknownFeatures` rather than treated as drift. `config-verified` carries `features`, `unknownFeatures` and `multiAgentMode`. This verifies *config*: WP-1 measured that on codex-cli 0.154.0 these flags do not remove the collab tools or code mode, so the runtime item-type filter above stays the enforcement line and `status.sh` probes the posture at install time.
- **The astra fix is a pinned preamble** (`preamble.txt`, 306 chars) prepended to `baseInstructions` ahead of the client's system text. Not a knob.

## Modules

All modules live under `rs/src/`. `main.rs` is the entry point and `sidecar.rs` the composition root; it holds no request logic. Everything else is a focused owner:

| Module | Owns |
| --- | --- |
| `codex` | The typed codex app-server boundary: ids, the usage figure and the frames the sidecar consumes, normalized once at the frame edge (off-schema ids stringified, bad counts read as 0). |
| `config` | The pinned inputs (`preamble.txt`, `thread-config.json`, the in-band item-type allowlist), the strict environment reading, and the thread's cwd resolution. |
| `disposition` | Phase 2 of the request path: classify the request against the persona's sessions, re-key or fork when the history allows, else open a new session. |
| `emission` | Phase 4: the client-facing blocks and finish, the stored last outcome, and the one `http`/`http-error` row per request with its outbox rows. |
| `errors` | `SidecarError` and the upstream `CodexErrorInfo` / `TurnError` / rate-limit-snapshot mapping onto Anthropic error shapes. |
| `http` | Auth (before any body byte is read), the closed route table, the 32 MiB body cap, the bind-aware `/healthz` payload, and the close guard that fires a sink's close hook. |
| `lib` | The crate root: declares the modules. |
| `logging` | The day-rolled JSONL log, its retention prune, and the header-redaction rule. |
| `main` | The binary: boot (inherited sockets and `NOTIFY_SOCKET` taken first), print the listening line, `READY=1`, graceful shutdown on SIGTERM/SIGINT, the SIGUSR1 retire; any boot failure exits 1. |
| `messages` | `POST /<persona>/v1/messages` as the explicit sequence normalization → session disposition → turn execution → outcome emission, plus the owner/joiner close handling. |
| `outbox` | The event-outbox writer itself: the pinned line format, appended to JSONL day-files. |
| `outbox_events` | The tracker rows one completed turn produces (`turn.completed`, `child.spawned`, `usage`, `rate_limit`). |
| `persona` | The app-server child: spawn, the newline-framed JSON-RPC codec, pending requests, the thread bus, the sessions map, rate-limit posture, the `trip_boundary` security response, and backoff restart. |
| `protocol` | The Anthropic wire boundary as pure functions: model/effort identity, message and system-prompt reading, the session key, the title signature, the codex → Anthropic usage projection and its window clamp. |
| `request` | Phase 1, all pure: the typed request parse (malformed shapes are a 400), `normalize_request`, `request_token` (the digest that is a request's identity), `disposition_of` (the single `replay` / `join` / `drive` decision site), and the transcript rendering. |
| `session` | One codex thread's state — thread/turn ids, parked calls, delivered ids, joiners, replayable last outcome, token figures — and the outcome protocol (`wait_outcome` / `settle` / `drain`) the request path awaits. |
| `sidecar` | The composition root: the process-wide `World` behind one mutex, boot (one `Persona` per configured name), the two binds with the docker0 retry budget, and shutdown. |
| `sinks` | The response transport (`Sink`, buffered or SSE), the message envelope and the one-shot writers. Nothing else writes to a client. |
| `sysctx` | Mid-thread interleaved `role:"system"` text: occurrence tracking (delivered set, queue to the next delivery boundary) and the `<harness-context>` wrapper. |
| `imagegen` | `SIDECAR_IMAGE_GENERATION` policy and the sandboxed write, cleanup and retention of generated images. |
| `thread_config` | Whether the thread the app-server actually started is the one declared: the instruction-source trim and the declared-vs-reported feature comparison. |
| `turn` | Phase 3: `start_thread` (with its fail-closed verification), `deliver_tool_results`, `start_turn`, and the `still_mine` supersession check. |

## Routes

All routes are authenticated with `authorization: Bearer <SIDECAR_KEY>` **or** `x-api-key: <SIDECAR_KEY>` — including `/healthz` and `/api/hello`. The shared key, not the bind address, is the authorization boundary for bridge peers. The key is never logged. Routes match on the path only, so `?beta=true` is tolerated.

| Route | Behaviour |
| --- | --- |
| `POST /<persona>/v1/messages` | Anthropic Messages, streaming and `stream:false`. `max_tokens` is accepted and ignored. |
| `POST /<persona>/v1/messages/count_tokens` | `ceil(totalChars / 4)` estimate, always 200. Claude Code never calls it in practice. |
| `HEAD\|GET /<persona>/api/hello` | 200 `{}` (Claude Code's pre-flight). |
| `GET /healthz` | `{status, version, activation, build, retiring, personas:{<persona>:{alive,degraded}}, binds:{expected,bound,missing}, degraded}` (`activation` = the generation's activation id, `unmanaged` for a process started without one; `build` = the tool-scoped build id; `retiring` = SIGUSR1 received, readable only on a connection opened before it); **503** when any persona is degraded **or any expected bind is missing** (`binds.missing` non-empty) — a sidecar the router cannot reach must not read `ok`. |

Errors are Anthropic-shaped `{"type":"error","error":{"type":…,"message":…}}`: 400 `invalid_request_error` (bad JSON, unknown model id, an image block with an unsupported source or in `system`), 401 `authentication_error` (bad key, upstream auth failure), 404 `not_found_error` (unknown persona or path), 413 (body over 32 MiB), 429 `rate_limit_error` (+ `retry-after` when derivable from `resetsAt`), 502 `api_error`, 503 (degraded persona). In streaming mode an error *after* `message_start` is sent as an `event: error` frame and the stream ends; before it, as an HTTP status.

**Context overflow.** A codex `contextWindowExceeded` error, or any app-server error whose message contains `Input exceeds the maximum length`, becomes 400 `invalid_request_error` with message `prompt is too long: N tokens > M maximum` — the shape Claude Code's reactive compaction recognises. M is the thread's `modelContextWindow`, else `SIDECAR_CONTEXT_WINDOW_TOKENS`; N is the request's `count_tokens` estimate, floored at M+1. After `message_start` the same error object goes out as the `event: error` frame. Not retried; the original codex text is kept in the `http-error` row as `upstreamMessage`.

**Rehydration cap.** The transcript a new thread is seeded with (`rehydrated`) is capped at 240,000 UTF-16 code units, wrapper and marker included. Over budget, prior messages are dropped oldest-first and `<prior-conversation>` opens with `[K earlier message(s) omitted: transcript capped at 240000 characters]`; the final message is always whole (if it alone exceeds the cap, every prior message is elided and the overflow mapping above covers codex's rejection). Under budget the render is unchanged.

Streaming emits `message_start`, `content_block_start/delta/stop`, `message_delta`, `message_stop`, plus `event: ping` (`{"type":"ping"}`) after every 15 s of silence, repeating — native anthropic legs are raw byte relays, so the sidecar must keep itself inside Claude Code's 300 s watchdog. `stop_reason` is `tool_use` when tool calls are relayed, otherwise `end_turn`.

Usage on the wire is **this turn's context occupancy, never cumulative spend** (2026-09-14): the final `message_delta` carries the latest `tokenUsage.last` codex reported for the turn, and `message_start` carries the same quantity one call lagged (the previous call's `last` is all that is known when the message opens, so a session's first message reports `0`). What leaves is the Anthropic projection (`input_tokens` is the *uncached* prompt share, clamped at 0), backstopped by a clamp: if the three input columns would sum above the thread's window — `modelContextWindow` when the app-server reports one, else `SIDECAR_CONTEXT_WINDOW_TOKENS` (default 258,400) — they are scaled down proportionally to sum to exactly the window, `output_tokens` untouched, and a `usage-clamped` row is logged. **Cumulative spend leaves by two other doors only:** the outbox `kind: "usage"` row and the `http` log row's `usageTotalCodex` (`usageCodex` beside it is the raw per-turn figure). See `docs/tool-calling-gateway/codex-sidecar.md` "Usage reconciliation, restated".

## Model ids

`models` on the router provider lists what the router routes. The sidecar admits an id in its fallback table below (or with a suffix) at once; any other id waits for the persona's boot plus its one bounded `model/list` discovery and is admitted iff the persona lists it — else a 400.

**Discovery.** After `initialize`, each child is asked `model/list` (follows `nextCursor`, 10 s per call — `SIDECAR_MODEL_LIST_TIMEOUT_MS` is the test seam —, at most 10 pages). Each listed model keeps `defaultReasoningEffort` and the `supportedReasoningEfforts` within `low medium high xhigh max` (`ultra`, `persistent`, `none`, `minimal` are dropped); a model whose kept set is empty or whose default falls outside it is treated as unlisted. The result belongs to that child generation only: a restarted child re-discovers, and a timeout, error, malformed entry or the page cap marks discovery failed for the generation (one `model-discovery` row, `ok:false`, no retry). A success logs `model-discovery` with the `models` kept.

**Fallback table** (used when discovery failed or does not list the model, e.g. `gpt-5.6-sol`; it admits, it never implies discovered capabilities):

| id | model | effort |
| --- | --- | --- |
| `gpt-5.6-luna`, `gpt-6-luna`, `gpt-6.1-terra`, `gpt-6.2-astra`, `gpt-6.3-astra` | luna / terra / astra 6.2–6.3 | low (family default — only when the request carries no `output_config.effort`) |
| `gpt-5.6-sol`, `gpt-6-astra`, `gpt-6-sol`, `gpt-6.1-sol`, `gpt-6.2-sol` | sol / astra | medium (family default — only when the request carries no `output_config.effort`) |
| `…-low`, `…-medium`, `…-high` | as named | as named (an explicit suffix wins over the request) |

**Effort precedence**, per turn, highest first: the id suffix (`effortSource: "suffix"`) → the request's `output_config.effort` (`"request"`) → `thinking:{"type":"disabled"}` → `low`, the app-server's floor (`"request"`) → the default (`"default"`). With a discovered list for the model, `low`/`medium`/`high`/`xhigh`/`max` pass through as named; a level the model does not list clamps down to the highest listed level below it (never above; the lowest listed level when none is below), logged as `effort-clamped` (`requested`, `delivered`); the default is the listed `defaultReasoningEffort`. Without one (discovery failed, model unlisted) it is the fallback: `max`/`xhigh` → `high` and the table's family default. An unrecognised value or an absent field falls to the default and is never a 400. The resolved value rides on every `turn/start` and applies to that turn only; a change mid-thread is logged as `effort-changed` and costs one prefix-cache miss. Full rule and the measurement: `../docs/tool-calling-gateway/codex-sidecar.md` "Effort precedence".

## Environment

Integer variables (ports, `*_MS`, days, tokens, here and under Test seams) are strict: surrounding whitespace is trimmed, unset or empty takes the default, and anything other than plain decimal digits in range (a sign, fraction, exponent, hex, overflow) stops startup with `codex-sidecar: <VAR>: invalid integer "…"`.

| Variable | Default | Meaning |
| --- | --- | --- |
| `SIDECAR_KEY` | *(required)* | Shared bridge key. Startup fails without it. Never logged. |
| `SIDECAR_PORT` | `4877` | Loopback listen port. |
| `SIDECAR_BIND_EXTRA` | `172.17.0.1` | Second bind, used only by a hand start (`config.rs` default; empty string skips it, a failed bind is retried in the background and `/healthz` reports `degraded` until it lands). Deployed generations serve only the inherited `127.0.0.1:4877` socket (`codex-sidecar.socket`) and ignore it; nothing consumes the docker0 address any more. |
| `SIDECAR_BIND_RETRY_MS` | `500` | First retry delay for the extra bind; doubles per attempt to a 5 s cap. |
| `SIDECAR_BIND_RETRY_BUDGET_MS` | `60000` | Total wall-clock the extra-bind retry may spend before giving up (`bind-extra-failed`); health stays `degraded` after a give-up. |
| `SIDECAR_PERSONAS` | `codex` | Personas to serve; each is spawned as `<persona> app-server`. `install.sh --personas` writes it into the unit. |
| `SIDECAR_CWD` | *(unset)* | Fallback working directory when the request carries no environment block. |
| `SIDECAR_LOG_DIR` | `~/.local/state/codex-sidecar/logs` | JSONL log directory (`0700`, files `0600`). |
| `SIDECAR_LOG_KEEP_DAYS` | `14` | Log retention; pruned at startup and at each UTC day rollover. |
| `SIDECAR_STATE_DIR` | `~/.local/state/codex-sidecar` | State root (holds `empty-cwd/`). |
| `SIDECAR_OUTBOX_PATH` | *(unset)* | Legacy event-outbox path for an initiative tracker; rows are appended to `<dirname>/log/<YYYY-MM-DD>.jsonl` day-files beside it (the `events.db` itself is never written). Unset = off. |
| `SIDECAR_ACTIVATION` | `unmanaged` | The generation's activation id; the unit sets it to its instance name (`%i`). Reported by `/healthz` and the `listen` log row. Unset or empty reports the placeholder `unmanaged` (a plain or containerized start). |
| `SIDECAR_RETIRE_DEADLINE_MS` | `1800000` | How long a retire (SIGUSR1) waits for in-flight requests before cutting them (exit 3). |
| `SIDECAR_CONTEXT_WINDOW_TOKENS` | `258400` | Fallback window for the wire-usage clamp (catalog 272,000 at the 95% auto-compact scope limit). Used only when the app-server reports no `modelContextWindow` for the thread. |

`LISTEN_FDS` / `LISTEN_PID` (systemd socket activation, see [Generations](#generations)) override `SIDECAR_PORT` and `SIDECAR_BIND_EXTRA` when they name this process; `NOTIFY_SOCKET` receives `READY=1`. All three are removed from the environment at startup, so no codex child inherits them. `ANTHROPIC_API_KEY` is never read, set or forwarded. The execution-boundary item filter and the pinned `features.*` flags have no environment override by design.

### Test seams

These exist only so the suite can run without a real codex binary and without waiting on wall-clock intervals. None of them weakens an invariant — the item-type filter, the fail-closed config check and the auth check are unaffected by every one of them.

| Variable | Default | Purpose |
| --- | --- | --- |
| `SIDECAR_APP_SERVER_CMD` | *(unset)* | Command line substituted for the persona wrapper; `{persona}` is replaced with the persona name and `app-server` is still appended, so the real spawn path is exercised. Used to point at `test/fake-app-server.mjs`. |
| `SIDECAR_PING_MS` | `15000` | SSE silence-ping interval. |
| `SIDECAR_BATCH_MS` | `200` | Window for collecting parallel tool calls into one message. |
| `SIDECAR_IMAGE_GENERATION` | `off` | `off` \| `parent` \| `all` (anything else fails startup); see the security-boundary bullets. |
| `SIDECAR_IMAGE_PEER` | `off` | `off` \| `inline` (anything else fails startup). `inline` returns a generated image as an `image` content block to a request that opts in (`"image_generation": true` in `metadata.user_id`), peer-marked or not; see the security-boundary bullets. |
| `SIDECAR_CODEX_HOME` | `$HOME/.{persona}` | Each persona's CODEX_HOME (`{persona}` substituted); only its `generated_images/` is touched (cleanup, retention). |
| `SIDECAR_IMAGE_MAX_BYTES` | `16777216` | Per-image decoded byte cap. |
| `SIDECAR_IMAGE_MAX_PER_THREAD` | `8` | Saved images per thread. |
| `SIDECAR_MAX_TOOL_BATCH` | `8` | Most parallel tool calls per client response; `0` = uncapped. The rest stay parked and leave one slice per later request; codex resumes only after every result. |
| `SIDECAR_TURN_TIMEOUT_MS` | `300000` | How long a turn may run before the request fails 502. It bounds the `thread/start` and `turn/start` JSON-RPC awaits too, so an app-server that accepts a request and never answers it fails the HTTP request at the same deadline instead of stalling it forever. |
| `SIDECAR_BACKOFF_MS` | `1000` | Child restart backoff floor (doubles to a 30 s cap; resets after the child survives 60 s). |
| `SIDECAR_MODEL_LIST_TIMEOUT_MS` | `10000` | Per-call `model/list` discovery deadline. |

## Rust binary

`rs/` is the implementation (`codex-sidecar` binary). `sidecar/install.sh` runs `cargo build --release --manifest-path sidecar/rs/Cargo.toml` from this checkout (`--rust-bin <path>` or `SIDECAR_RUST_BIN` takes a prebuilt binary instead) and writes it, with the pinned files, into a new generation directory (see [Generations](#generations)); the binary reads `preamble.txt` and `thread-config.json` from the nearest ancestor of its own path that holds both, which is that directory. Rollback is `sidecar/install.sh --rollback`.

## Generations

On a fleet node the sidecar runs as **generations**: instances `codex-sidecar@<activation>.service` of the template `codex-sidecar@.service.in`, which inherit their listeners from socket units instead of binding.

- **Units.** `codex-sidecar.socket` listens on `127.0.0.1:4877`, the only listener (the docker0 listener `codex-sidecar-docker0.socket` retired with the router container; no node carries it any more). It names `codex-sidecar-hold.service` (`Type=oneshot`, `RemainAfterExit=yes`, runs `/bin/true`) as their `Service=`, so traffic never activates a generation: with none running, connections queue. The template lists it in `Sockets=`, is `Type=notify`, sets `SIDECAR_ACTIVATION=%i` and `RestartPreventExitStatus=3`.
- **Inherited sockets.** When `LISTEN_PID` is this process and `LISTEN_FDS` is n > 0, the binary serves on fds 3..3+n and ignores `SIDECAR_PORT` and `SIDECAR_BIND_EXTRA`; otherwise it binds exactly as before (a containerized or hand start is unchanged). The `listen` log row carries `inherited`, `activation` and `build`.
- **Readiness.** `READY=1` (with `STATUS=accepting`) goes to `NOTIFY_SOCKET` only after the configuration, pinned files, key and random-source checks passed and every listener is serving; `systemctl start` returns then.
- **Retire (SIGUSR1).** The generation stops admitting HTTP requests: every accept loop ends, idle keep-alive connections are closed, and a connection with a request in flight is closed after its response (hyper graceful shutdown), so a kept-alive connection never admits a further request. **Stated window:** a client that writes its next request on an idle kept-alive connection at the instant it is closed gets a connection-level error with no response byte (the race every HTTP/1.1 keep-alive close has); nothing was processed, and clients retry it. No in-flight request or stream is cut, and no fresh connection fails. Persona children are not stopped: every in-flight request runs to its own end. Once no listener is held it **acknowledges**: a `retiring` log row, `STATUS=retiring` to systemd (`systemctl --user show -p StatusText codex-sidecar@<id>`; this is what `install.sh` waits for) and `codex-sidecar: retiring (stopped accepting)` on stderr. When nothing is in flight it logs `retired`, stops its personas and **exits 0**. If `SIDECAR_RETIRE_DEADLINE_MS` (default 30 min) passes first, it logs `retire-deadline`, cuts every open stream (the shutdown path) and **exits 3** within the same 5 s bound SIGTERM has; the unit result then reads `exit-code` / status 3, and `RestartPreventExitStatus=3` keeps it from restarting. A second SIGUSR1 is ignored.
- **SIGTERM / SIGINT** are unchanged at every point, a retire included: end streams, exit 0 within 5 s (fleet shutdown contract).
- **Layout.** `~/.local/lib/codex-sidecar/generations/<activation>/` holds `codex-sidecar`, `preamble.txt` and `thread-config.json`; `current` and `previous` beside `generations/` name the boot generation and its predecessor. The activation id is minted per install run (`<UTC yyyymmddThhmmssZ>-<8 hex>`), never the build id: reinstalling the same build, a settings-only redeploy and a rollback each produce a new generation. The installer keeps `current` and `previous` (and any generation still running) and prunes the rest.
- **Continuity boundary.** Only in-flight requests stay on the old generation. A request that arrives on a new generation for a session the old one served is answered on a **new thread seeded from the transcript** (`rehydrated`), including a request carrying the result of a tool the old generation delivered: the old thread, its delivered-tool bookkeeping and its tool-result continuation mode stay behind in the old process. That is recovery, not native-thread continuity.
- **Credentials.** Two generations overlap safely only when both accept the same `SIDECAR_KEY`. A key rotation is not a live cutover; the installer says so when the running generation refuses the projected key (`AGENTS.md` Key rotation).

## Logs

One JSONL file per UTC day, `codex-sidecar-YYYY-MM-DD.jsonl`, mode `0600` inside a `0700` directory. Bearer and `x-api-key` headers are redacted to `<redacted>`. Line kinds worth grepping: `listen` (`binds` = what is bound now, `expected` = what must be; `inherited`, `activation`, `build`), `retiring` / `retired` / `retire-deadline` (a generation's retire: acknowledged, clean exit 0, deadline exit 3), `bind-extra-retrying` / `bind-extra-recovered` / `bind-extra-failed` (the docker0 bind race — one line at first failure, one on success, or one on give-up), `child-started`, `child-exit`, `initialized`, `model-discovery` (`ok`, `models` kept or `err`), `model-admitted` (a discovered-only id admitted after waiting on discovery), `effort-clamped` (`requested`, `delivered`), `config-verified`, `config-unverified`, `security-event`, `rate-limited`, `weak-session-key`, `rewind` (a diverged history: `seen`/`now`, plus `at` = first differing message index or `step` = growth size), `fork-local` (a subagent's non-streaming strict-prefix side query answered locally, session untouched: `n`, `seen`), `session-rekeyed` (a subagent session adopted under a new key on lineage proof: `from`, `to`, `threadId`), `rehydrated` (a new thread seeded mid-conversation with the rendered transcript: `nMessages`, `chars`), `title-local`, `parallel-tool-batch` (`n` calls in the response; `capped` = a cap split is in flight, `held` = calls still held after this response), `effort-changed`, `http-start`, `superseded-request`, `joined-request` (a duplicate request attached to the in-flight turn — a duplicate is one whose SHA-256 digest over model id, effort, system text, tools and all messages matches the owner's, never merely the same shape — computed on the *undecorated* body: `cache_control` keys and harness `text` blocks trailing a `tool_result` are not identity (phase 4, 2026-09-14); `reqDigest` is that digest's first 12 hex chars), `replayed-outcome` (a straggler retry answered from the last completed outcome), `http` (per request; `usage` is the Anthropic projection, `usageCodex` the raw codex delta beside it, and `joinedTo` names the owning request on a joiner's row), `http-error`.

## Running it by hand

```sh
cargo build --release --manifest-path sidecar/rs/Cargo.toml
SIDECAR_KEY=$(openssl rand -hex 32) sidecar/rs/target/release/codex-sidecar
curl -sS -H "authorization: Bearer $SIDECAR_KEY" http://127.0.0.1:4877/healthz
```

Without a real codex binary (no metered turns), point it at the fake app-server:

```sh
printf '%s' '{"defaultTurn":[{"text":"hi"},{"complete":{}}]}' > /tmp/scn.json
SIDECAR_KEY=x SIDECAR_PORT=4899 SIDECAR_BIND_EXTRA= SIDECAR_LOG_DIR=/tmp/sclogs \
  SIDECAR_APP_SERVER_CMD="bun sidecar/test/fake-app-server.mjs /tmp/scn.json" \
  sidecar/rs/target/release/codex-sidecar
```

## Tests

```sh
cargo build --release --manifest-path sidecar/rs/Cargo.toml
cd sidecar && bun run test      # bun test ./test
```

The suite spawns `rs/target/release/codex-sidecar` out-of-process by default (a missing binary is a loud error, never a skip); `SIDECAR_TARGET` (a command line, relative to `sidecar/`) overrides it. Pure-function and serialization cases live in the crate's own tests (`rs/tests/*.rs`, `cargo test`).

`test/fake-app-server.mjs` is a scripted stdio JSON-RPC stand-in for `codex app-server`: it answers `initialize` / `thread/start` / `turn/start` / `turn/interrupt`, plays per-turn action scripts (deltas, tool-call requests, token usage, delays, `turn/completed`), can forge a `hook/started`, an extra `instructionSources` entry or an out-of-band `commandExecution` item, and can exit mid-turn for the child-death path. Every frame it sees is appended to a trace file so tests can assert on what the sidecar actually sent. No test binds `4877`, spawns a real codex, or touches `~/.config/codex-sidecar`.

## Launch

The sidecar runs as `systemd --user` generations ([Generations](#generations)). The units live here (`codex-sidecar@.service.in`, `codex-sidecar.socket`, `codex-sidecar-hold.service`); `install.sh` renders the template with absolute paths, because the systemd user PATH may not contain the persona-wrapper dir.

**Install = deploy** (safe to re-run at any time; each run is a new generation and a live cutover):

```sh
sidecar/install.sh --env-file ~/.config/codex-sidecar/env        # stock `codex`, key from your own file
sidecar/install.sh --personas codex-a,codex-b --env-file …       # several accounts, via wrapper scripts
sidecar/install.sh --home /tmp/x --env-file …                    # test render into a throwaway root; never touches systemd
sidecar/install.sh --rollback                                    # new generation from the previous generation's directory
```

- `--personas a,b` (or `SIDECAR_PERSONAS`; default `codex`) names the personas to serve. `codex` is the stock binary with the default `~/.codex` login. Any other persona must be called `codex-<name>` and be an executable of that name on `PATH`, normally a one-line wrapper that sets `CODEX_HOME=~/.codex-<name>` and execs `codex "$@"` (log in once with that wrapper). The unit gets `SIDECAR_PERSONAS=…` and a writable `%h/.codex` / `%h/.codex-<name>` path per persona.
- `--env-file <path>` reads the key from your own file: an absolute path, mode `0600`, containing `SIDECAR_KEY=<secret>` (and optionally the other variables in the table above). The unit's `EnvironmentFile=` points at it; the installer neither copies nor prints the key. `status.sh` reads the same file when `SIDECAR_ENV_FILE=<path>` is set.
- Without `--env-file` the installer uses a `fleet-env` credential store instead: the `fleet-env` binary is found through `PATH` (`FLEET_ENV_BIN` overrides), the unit reads its tmpfs projection `%t/fleet-env/codex-sidecar.env` ordered after `fleet-env-project.service`, and a missing binary or projection fails loudly. There is no silent fallback between the two modes.

In a real home the installer then does the cutover end to end: daemon-reload; starts the hold unit and enables both sockets; starts `codex-sidecar@<activation>` and polls `/healthz` on loopback until the body names that activation with `"status":"ok"` (a failed start or verify retires the new generation, removes its directory and leaves the old one serving, exit 1); enables the new generation (the boot generation) and disables the old; sends every older generation SIGUSR1 and waits for its `StatusText=retiring` acknowledgment; prunes. A test home (`--home` other than `$HOME`) writes the files only and never calls `systemctl`. It reports `linger NOT enabled` when generations would not start at boot.

**Verify:**

```sh
sidecar/status.sh
```

`status.sh` prints the generations — the socket units, the boot generation, and each running `codex-sidecar@` instance as `accepting` or `retiring` with its activation id and build id (`<generation>/codex-sidecar --build`) — or, before the migration, `systemctl --user status codex-sidecar`; then an authenticated `GET /healthz` on the loopback listener (the only one) — status code and body, never the key. It asserts on the body (`"status":"ok"`), and exits non-zero on a 503 (a degraded persona or a missing bind), a non-`ok` body, or a refused connection. It then runs one fixture turn as a posture probe, not tied to a fixed account: it tries the personas loopback `/healthz` lists, in order, reports and skips any whose turn does not complete (e.g. a persona not logged in on that node), probes the first that does, and fails only when none completes; `SIDECAR_PROBE_PERSONA="<name> [<name>…]"` replaces that list (tried in the order given).

**Rotate the key:** replace `SIDECAR_KEY` in the env file (or the store entry in fleet-env mode), run `install.sh` (it reports the key rotation: a short failure window, not a zero-failure cutover), and give the router the same value.

**Router side:** the router reaches the sidecar with the same shared key; point its codex provider entries at `http://<sidecar-host>:4877/<persona>`.

## Multi-node

- A sidecar runs per machine that holds codex logins; a router on another machine can route the personas logged in there to its local sidecar and send the rest to the sidecar elsewhere.
- Logins are independent per machine: `codex login --device-auth` on each, never a copied `auth.json` (see `docs/codex-multi-node-login-spike.md`).
- A node router whose config points a provider at the local sidecar (`http://127.0.0.1:4877/<persona>`) health-checks it, so that router's health depends on the local sidecar.
- On a machine where only some personas are logged in, all configured personas still start; one that is not logged in is simply unauthenticated and never routed to. The outbox writer creates its `log/` directory on first use and writes node-local day-files.

## Images

Image input is forwarded to the app-server; nothing is written to disk. An Anthropic `image` block in a user message becomes an app-server `{type:"image", url}` input item beside the turn's text item (`source.type:"base64"` becomes a `data:<media_type>;base64,<data>` URL, `source.type:"url"` passes its URL through). Images inside a `tool_result` become `{type:"inputImage", imageUrl}` content items after the text item of the parked-call answer; an image-only result answers with the text `(empty)` plus the image items, never the base64 as text. On a rehydrated thread the current (last) input keeps its images as input items, while images in earlier messages render in the transcript as `[image: <media type>, <bytes> bytes]` (`?` bytes for a url source), so the 240,000-character cap stays meaningful. Any other source (`file`, missing `data`, a non-`image/*` media type) and any image in `system` is a 400 `invalid_request_error` naming the problem. Remote `http(s)` URLs are unmeasured against codex: they are passed as given and work only if codex fetches them.
