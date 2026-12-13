// CONDITIONAL — lives in router/test/conditional/, outside the per-commit
// `bun test router/test/*.test.mjs` glob, because every probe loads the LOCAL_EFFORT slot's model
// on the GPU tier (plans/test-qwen-load-minimization.md). Trigger surface (router/AGENTS.md "Gates"
// trigger table): `router/gateway/src/local_leg.rs` effort handling; `effortKwargs` or `effortDelivery` in
// the node catalog (router/catalog/catalog.json or router/nodes/*.catalog.json); the LOCAL_EFFORT slot model's template or recipe changes in
// llama/config.yaml; this file. Run with EFFORT_MAPPING_LOCAL=1;
// without it the file registers one failing test naming the variable (never skip).
//
// effort-mapping.test.mjs — black-box, render-level gate for the effort map (contract
// 0007/0009, router/gateway/AGENTS.md "Effort map"): the client's reasoning intent (Anthropic
// `output_config.effort` / `thinking`) reaching the local leg's template as
// `chat_template_kwargs` (plans/router-gate-consolidation.md WP-1 rewrote it from a live
// generation ladder), or, for a slot whose catalog entry declares `effortDelivery: "output_config"`
// (Strata; plans/strata-effort-delivery.md), as native `output_config.effort` / `thinking` fields.
// The LOCAL_EFFORT slot is the resident Strata model, so this file no longer evicts it.
//
// MODE-AWARE. The delivery mode is read from the slot's catalog entry (`effortDelivery`, default
// `chat_template_kwargs`). The upstream-direct oracle is built per mode from the same row: kwargs
// mode sends `chat_template_kwargs` to llama's native `/v1/messages`; `output_config` mode sends
// the row's native equivalent (`reasoning_effort: X` -> `output_config.effort: X`,
// `enable_thinking: false` -> `thinking: {type:"disabled"}`) to the same endpoint. In `output_config`
// mode `count_tokens` must report the same number, and the disabled row's routed response must carry
// no thinking block.
//
// BLACK BOX: the gateway is the owned Rust crate router/gateway/, and nothing here imports
// it — every assertion is made over HTTP against a running gateway and the llama-server
// upstream it fronts. When either is unreachable the tests FAIL; they never skip. A gate that
// quietly disappears when its target is down is not a gate.
//
// The oracle. Every probe is ONE pinned short body (`system:"Be brief."`, user `"Say hi."`,
// `max_tokens:1`), so nothing generates beyond one token and the whole file runs in seconds.
// The slot model's chat template renders a different prompt per `chat_template_kwargs`, so the
// PROMPT TOKEN COUNT is a fingerprint of which kwargs reached the template. For each row the
// router's occupancy (`input_tokens + cache_read_input_tokens + cache_creation_input_tokens`,
// absent columns = 0 — the usage-projection contract in
// docs/tool-calling-gateway/codex-sidecar.md "Usage reconciliation, restated") must EQUAL the
// upstream-direct `prompt_tokens` for the kwargs that row is expected to deliver. Both legs are
// measured in the same run; no count is hardcoded.
//
// Coverage (the six-row `effortKwargs` map of the LOCAL_EFFORT slot's catalog row plus the no-op):
//   - low, medium, high, xhigh, max, thinking disabled: router occupancy == upstream prompt_tokens
//     for the kwargs the slot's catalog row maps that level to.
//   - an unknown effort value: the router forwards nothing (no-op invariant), so occupancy ==
//     upstream with NO kwargs — and the upstream-direct negative control proves forwarding it
//     would have mattered: llama refuses the unknown level with an error status and an error body
//     (the template raises; the status and message are whatever the slot model's template gives).
//   - (chat_template_kwargs-mode slots only; Strata has no apply-template, and in output_config mode an
//     upstream-direct negative control stands in: a bogus native effort must be refused)
//     the template renders pairwise-distinct prompt TEXT for the row's distinct mapped kwargs
//     (upstream `apply-template`), so every mapped row means something different to the model; the
//     token counts of those renders and of absent kwargs are logged beside it, not asserted.
//   - the LOCAL_EFFORT slot's catalog row exists and has the shape these cases need (keys a superset of
//     low, medium, high, xhigh, max, disabled; each value a non-empty plain object); every case below
//     reads its expected kwargs from that row, so the row's contents are operator data, never pinned here.
// Count-class limit on this template, in either mode: low/medium/high render to one count and
// xhigh/max/disabled to another (measured on Strata 2026-12-13, plans/strata-effort-delivery.md WP-2:
// 33 vs 34), so the per-level cases prove delivery only across those two classes. Per-level identity
// is owned by the gateway crate tests (router/gateway/tests/local_leg.rs) and node-pairs.test.mjs.
// Limit (measured 2026-12-06 on the Qwen4-35B-A3B slot, plans/qwen4-serve-retire-gemma.md WP-3;
// user decision the same day): the occupancy oracle is a token COUNT. On this template the renders
// differ by one word ("Reasoning effort is set to low|high|xhigh|off"), and low, high and absent
// kwargs (the template default is high) come to the same count (33) while xhigh and
// enable_thinking:false come to another (34). The per-level cases below therefore prove delivery
// only across those two count classes: a dropped or swapped mapping inside one class is invisible
// here. (On the former Qwen3.8 slot, xhigh was the template default and rendered identically to
// absent.) Forwarding identity per level, xhigh and max included, is owned by the crate tests in
// router/gateway/tests/local_leg.rs
// (`uses_the_exact_xhigh_and_max_rows_when_the_model_declares_them`,
// `derives_max_and_xhigh_as_their_own_levels_case_and_whitespace_insensitively`) (audit M2).
// This live check is a TEMPLATE SMOKE: its same-length (one count class) limit above is accepted
// (plan tn-review-federation-contract-diet WP-R3). Per-level delivery of row[level], the xhigh/max
// -> high fallback, the missing-row no-op and caller-key precedence are owned offline by
// the fleet-only node-pair test (every installable node triple, through a recording stub) and
// router/gateway/tests/local_leg.rs. The catalog read here is the node's own (nodeCatalogFile below).
// Whether the model actually FOLLOWS the ladder (medium thinks longer than low) is not gated: the
// live generation gate that tried flaked on identical code and was retired (router/AGENTS.md 0007).
//
// Oracle: llama's NATIVE `/v1/messages` at max_tokens:1 with the expected `chat_template_kwargs`
// in the Anthropic body, occupancy `input_tokens + cache_read_input_tokens +
// cache_creation_input_tokens` — the same path the gateway's local leg uses (Decision 3). Exact
// equality, no tolerance. The bogus-effort Jinja control uses llama's `/v1/chat/completions`.
//
// Auth. The gateway key comes from $GATEWAY_KEY or $ROUTER_ENV_FILE
// (default: `fleet-env path router`) and is never printed. The upstream needs no key.
//
// Env: ROUTER_BASE_URL (default http://127.0.0.1:4813), ROUTER_ENV_FILE, GATEWAY_KEY,
//      LLAMA_UPSTREAM_URL (default http://127.0.0.1:4811 — the host port of the llama container),
//      TEST_SLOT_LOCAL_EFFORT (optional; the model is the LOCAL_EFFORT slot of test-slots.json, which
//      must carry an effortKwargs row; effortDelivery is read from its catalog entry),
//      EFFORT_MAPPING_LOCAL (must be "1": this file loads the slot's model on the GPU).

import { call } from "../gateway-client.mjs";
import { testSlot } from "../../../scripts/lib/test-slots.mjs";
import assert from "node:assert/strict";
import fs from "node:fs";
import test from "node:test";

const OPT_IN = process.env.EFFORT_MAPPING_LOCAL === "1";
const UPSTREAM_URL = (process.env.LLAMA_UPSTREAM_URL || "http://127.0.0.1:4811").replace(/\/$/, "");
// The node's catalog, by smoke-lib.sh's rule (smoke_discover): $SMOKE_CATALOG_FILE, else the installed
// user unit's GATEWAY_CATALOG_PATH (under $SMOKE_INSTALL_HOME, default $HOME), else router/catalog/catalog.json.
function nodeCatalogFile() {
  if (process.env.SMOKE_CATALOG_FILE) return process.env.SMOKE_CATALOG_FILE;
  const home = process.env.SMOKE_INSTALL_HOME || process.env.HOME || "";
  let unit = "";
  try { unit = fs.readFileSync(`${home}/.config/systemd/user/inference-router@.service`, "utf8"); } catch { /* not installed */ }
  const hits = [...unit.matchAll(/^Environment=GATEWAY_CATALOG_PATH=(.*)$/gm)];
  const fromUnit = hits.at(-1)?.[1]?.trim();
  return fromUnit || new URL("../../catalog/catalog.json", import.meta.url).pathname;
}
const CATALOG_FILE = nodeCatalogFile();
const REQUEST_TIMEOUT_MS = 120000;

// Measured cases span two to four live requests, and a Strata prompt-prefix switch can cost seconds, so
// they carry an explicit budget instead of bun's 5000 ms default (the warm-up pattern below).
const CASE_TIMEOUT = { timeout: 2 * REQUEST_TIMEOUT_MS };

const SYSTEM = "Be brief.";
const USER = "Say hi.";

// The levels every case below needs a kwargs object for (the row's keys must be a superset).
const LEVELS = ["low", "medium", "high", "xhigh", "max", "disabled"];
const BOGUS = "bogus-effort-level";

const CATALOG = JSON.parse(fs.readFileSync(CATALOG_FILE, "utf8"));
// claude-local's per-model effortKwargs rows, keyed by gateway id (the catalog's entries).
const EFFORT_ENTRIES = (CATALOG.providers?.["claude-local"]?.models ?? []).filter((e) => e.effortKwargs);
const LOCAL_EFFORT = Object.fromEntries(EFFORT_ENTRIES.map((e) => [e.id, e.effortKwargs]));
const EFFORT_MODELS = Object.keys(LOCAL_EFFORT);
const UPSTREAM_MODEL = testSlot("LOCAL_EFFORT");
// What each client intent must deliver to the template: read from the slot's catalog row.
const ROW = LOCAL_EFFORT[UPSTREAM_MODEL] ?? {};
const ROUTER_MODEL = `claude-local/${UPSTREAM_MODEL}`;
// The slot's declared delivery mode (catalog key effortDelivery; absent = chat_template_kwargs).
const DELIVERY = EFFORT_ENTRIES.find((e) => e.id === UPSTREAM_MODEL)?.effortDelivery ?? "chat_template_kwargs";
const NATIVE = DELIVERY === "output_config";

// Without the flag the file registers exactly one test, and it FAILS naming the variable; the real
// tests are registered through `reg`, which is a no-op in that case.
const reg = OPT_IN ? test : () => {};
if (!OPT_IN) {
  test("local effort mapping loads the LOCAL_EFFORT model and did not run", () => {
    assert.fail("not run — set EFFORT_MAPPING_LOCAL=1 (loads the LOCAL_EFFORT slot's model on the GPU tier)");
  });
}

async function post(url, headers, body, what) {
  const ac = new AbortController();
  const timer = setTimeout(() => ac.abort(), REQUEST_TIMEOUT_MS);
  let res;
  try {
    res = await fetch(url, { method: "POST", headers, body: JSON.stringify(body), signal: ac.signal });
  } catch (err) {
    assert.fail(`${what} at ${url} is unreachable: ${err.name}: ${err.message}. `
      + "This test is a black-box gate and fails rather than skips when its target is down. "
      + "Start it, or point ROUTER_BASE_URL / LLAMA_UPSTREAM_URL elsewhere.");
  } finally {
    clearTimeout(timer);
  }
  const text = await res.text();
  let json = null;
  try { json = JSON.parse(text); } catch { /* not json */ }
  return { status: res.status, text, json };
}

// A leg whose upstream is simply absent (the llama container stopped) returns a generic 502;
// say which upstream, so the red is diagnosable at a glance.
function upstreamHint(text) {
  if (!/upstream_connect|All target providers failed/.test(text)) return "";
  const leg = /"target_provider_names":\["([^"]+)"/.exec(text)?.[1] ?? "unknown";
  return ` — the "${leg}" upstream is not reachable from the gateway (for claude-local/* that is the `
    + "inference-engine-llama container), so this leg cannot be exercised right now. "
    + "This is an environment red, not a mapping red.";
}

function upstreamCall(kwargs) {
  return post(`${UPSTREAM_URL}/v1/chat/completions`, { "content-type": "application/json" }, {
    model: UPSTREAM_MODEL,
    max_tokens: 1,
    temperature: 0,
    messages: [{ role: "system", content: SYSTEM }, { role: "user", content: USER }],
    ...(kwargs ? { chat_template_kwargs: kwargs } : {}),
  }, "llama upstream");
}

// The template's own render of the pinned body for one kwargs object (llama-swap's per-model
// passthrough to llama-server `apply-template`): the prompt TEXT, no generation.
async function upstreamRender(kwargs) {
  const r = await post(`${UPSTREAM_URL}/upstream/${UPSTREAM_MODEL}/apply-template`, { "content-type": "application/json" }, {
    messages: [{ role: "system", content: SYSTEM }, { role: "user", content: USER }],
    ...(kwargs ? { chat_template_kwargs: kwargs } : {}),
  }, "llama upstream apply-template");
  assert.equal(r.status, 200, `apply-template ${JSON.stringify(kwargs ?? null)}: expected 200, got ${r.status}: ${r.text.slice(0, 400)}`);
  assert.ok(typeof r.json?.prompt === "string" && r.json.prompt.length > 0,
    `apply-template ${JSON.stringify(kwargs ?? null)}: no prompt string: ${r.text.slice(0, 400)}`);
  return r.json.prompt;
}

// The upstream-native request fields that deliver one catalog row, per the slot's delivery mode.
// Pure: output_config mode maps reasoning_effort -> output_config.effort and enable_thinking:false ->
// thinking disabled (the same translation the router's local leg performs); kwargs mode wraps the row.
function deliveryFields(row, mode) {
  if (!row) return {};
  if (mode !== "output_config") return { chat_template_kwargs: row };
  const out = {};
  if (typeof row.reasoning_effort === "string") out.output_config = { effort: row.reasoning_effort };
  if (row.enable_thinking === false) out.thinking = { type: "disabled" };
  return out;
}

function upstreamNativeCall(fields) {
  return post(`${UPSTREAM_URL}/v1/messages`, { "content-type": "application/json", "anthropic-version": "2023-06-01" }, {
    model: UPSTREAM_MODEL,
    max_tokens: 1,
    temperature: 0,
    system: SYSTEM,
    messages: [{ role: "user", content: USER }],
    ...fields,
  }, "llama upstream (native /v1/messages)");
}

const occupancy = (u) => u.input_tokens + (u.cache_read_input_tokens ?? 0) + (u.cache_creation_input_tokens ?? 0);

// The upstream-direct oracle (header "Oracle").
const upstreamMemo = new Map();
async function upstreamPromptTokens(kwargs) {
  const k = JSON.stringify(kwargs ?? null);
  if (!upstreamMemo.has(k)) {
    const r = await upstreamNativeCall(deliveryFields(kwargs, DELIVERY));
    assert.equal(r.status, 200, `upstream native ${k}: expected 200, got ${r.status}: ${r.text.slice(0, 400)}`);
    assert.equal(typeof r.json?.usage?.input_tokens, "number", `upstream native ${k}: no usage.input_tokens: ${r.text.slice(0, 400)}`);
    upstreamMemo.set(k, occupancy(r.json.usage));
  }
  return upstreamMemo.get(k);
}

async function routerResponse(extra, label, maxTokens = 1) {
  const r = await call("/v1/messages", {
    model: ROUTER_MODEL,
    max_tokens: maxTokens,
    temperature: 0,
    system: SYSTEM,
    messages: [{ role: "user", content: USER }],
    ...extra,
  }, { timeoutMs: REQUEST_TIMEOUT_MS });
  assert.ok(r.status >= 200 && r.status < 300,
    `${label}: router expected 2xx, got ${r.status}: ${r.text.slice(0, 400)}${upstreamHint(r.text)}`);
  const u = r.json?.usage;
  assert.equal(typeof u?.input_tokens, "number", `${label}: router response carried no usage.input_tokens: ${r.text.slice(0, 400)}`);
  return r;
}
async function routerOccupancy(extra, label) {
  return occupancy((await routerResponse(extra, label)).json.usage);
}
// count_tokens through the router (output_config mode: must equal the routed occupancy).
async function routerCountTokens(extra, label) {
  const r = await call("/v1/messages/count_tokens", {
    model: ROUTER_MODEL,
    system: SYSTEM,
    messages: [{ role: "user", content: USER }],
    ...extra,
  }, { timeoutMs: REQUEST_TIMEOUT_MS });
  assert.ok(r.status >= 200 && r.status < 300, `${label}: count_tokens expected 2xx, got ${r.status}: ${r.text.slice(0, 400)}`);
  assert.equal(typeof r.json?.input_tokens, "number", `${label}: count_tokens carried no input_tokens: ${r.text.slice(0, 400)}`);
  return r.json.input_tokens;
}

reg("catalog: the LOCAL_EFFORT slot's effortKwargs row exists and has the shape the cases need", () => {
  assert.ok(LOCAL_EFFORT[UPSTREAM_MODEL],
    `slot LOCAL_EFFORT=${UPSTREAM_MODEL} has no effortKwargs row in ${CATALOG_FILE} claude-local `
    + `(rows: ${JSON.stringify(EFFORT_MODELS)}) — edit LOCAL_EFFORT in test-slots.json`);
  const row = LOCAL_EFFORT[UPSTREAM_MODEL];
  for (const level of LEVELS) {
    const v = row[level];
    assert.ok(v && typeof v === "object" && !Array.isArray(v) && Object.keys(v).length > 0,
      `effortKwargs of ${UPSTREAM_MODEL} (slot LOCAL_EFFORT, test-slots.json) lacks a non-empty object for '${level}'`);
  }
});

// Warm-up (unmeasured): load the slot's model before any measured case, so its cold
// llama-swap spawn never lands inside a measured case's default 5000 ms budget (3 of 10 cases
// timed out cold on 2026-11-10). It is a TEST, not a before() hook: bun's node:test hooks ignore a
// timeout option and die at 5000 ms (measured, bun 1.4.4). One upstream call loads the model; one
// router call warms the gateway leg. Neither result is compared with anything.
reg("warm-up: the LOCAL_EFFORT model is loaded upstream and reachable through the router (unmeasured)",
  { timeout: 2 * REQUEST_TIMEOUT_MS + 30000 }, async () => {
    const up = NATIVE ? await upstreamNativeCall({}) : await upstreamCall(undefined);
    assert.equal(up.status, 200, `warm-up: upstream ${UPSTREAM_MODEL} returned ${up.status}: ${up.text.slice(0, 400)}`);
    await routerOccupancy({}, "warm-up");
  });

// The slot model's template refuses an unknown level; which 4xx/5xx and which message is that
// template's business (Qwen3.8 and Qwen4 both 500 with a Jinja exception today), so the control
// asserts the response CLASS: an error status and a JSON error object, never a success body.
// Delivery-mode property: the chat/completions Jinja control exists only where the slot takes kwargs.
if (!NATIVE) reg("upstream control (chat_template_kwargs-mode slot): an unknown reasoning_effort is refused at llama (error status, error body)", async () => {
  const r = await upstreamCall({ reasoning_effort: BOGUS });
  console.log(`[effort] bogus upstream: status=${r.status} ${r.text.slice(0, 200).replace(/\s+/g, " ")}`);
  assert.ok(r.status >= 400 && r.status < 600, `upstream bogus effort: expected a 4xx/5xx refusal, got ${r.status}: ${r.text.slice(0, 400)}`);
  assert.ok(r.json && typeof r.json.error === "object" && r.json.error !== null && !r.json.choices,
    `upstream bogus effort: the refusal carries no error object: ${r.text.slice(0, 400)}`);
});

// The row's distinct mapped kwargs must each mean something different to the template: their
// rendered prompt TEXT is pairwise distinct. Token counts need not be (header "Limit"), so the
// counts, and which mapped value absent kwargs render like (the template default), are logged for
// the reader and not asserted.
// Delivery-mode property: only chat_template_kwargs-mode slots expose apply-template (Strata does not).
if (!NATIVE) reg("upstream control (chat_template_kwargs-mode slot): the row's distinct mapped kwargs render pairwise-distinct prompt text", async () => {
  const distinct = [...new Map(LEVELS.map((l) => [JSON.stringify(ROW[l]), ROW[l]])).values()];
  const renders = [];
  for (const kw of distinct) renders.push([JSON.stringify(kw), await upstreamRender(kw), await upstreamPromptTokens(kw)]);
  const absentText = await upstreamRender(undefined);
  const absentCount = await upstreamPromptTokens(undefined);
  const sameAsAbsent = renders.filter(([, text]) => text === absentText).map(([k]) => k);
  console.log(`[effort] oracle=native upstream occupancy ${renders.map(([k, , n]) => `${k}=${n}`).join(" ")} absent=${absentCount}`);
  console.log(`[effort] render text: ${renders.length} distinct mapped kwargs; absent renders like ${sameAsAbsent.join(", ") || "none of them"}`);
  assert.equal(new Set(renders.map(([, text]) => text)).size, renders.length,
    `the template renders the same prompt text for two distinct mapped kwargs (${JSON.stringify(renders.map(([k]) => k))}); `
    + "a row that maps two levels to kwargs the template cannot tell apart is a catalog or template defect");
});

// output_config-mode negative control: the upstream refuses a bogus native effort (status and error
// body only; the message is the server's business).
if (NATIVE) reg("upstream control (output_config-mode slot): a bogus native output_config.effort is refused upstream-direct (error status, error body)", CASE_TIMEOUT, async () => {
  const r = await upstreamNativeCall({ output_config: { effort: BOGUS } });
  console.log(`[effort] bogus native upstream: status=${r.status} ${r.text.slice(0, 200).replace(/\s+/g, " ")}`);
  assert.ok(r.status >= 400 && r.status < 600, `upstream bogus native effort: expected a 4xx/5xx refusal, got ${r.status}: ${r.text.slice(0, 400)}`);
  assert.ok(r.text.trim().length > 0 && r.json?.error, `upstream bogus native effort: the refusal carries no error body: ${r.text.slice(0, 400)}`);
});

for (const level of ["low", "medium", "high", "xhigh", "max"]) {
  reg(`output_config.effort ${level} delivers ${JSON.stringify(ROW[level])}`, CASE_TIMEOUT, async () => {
    const want = await upstreamPromptTokens(ROW[level]);
    const got = await routerOccupancy({ output_config: { effort: level } }, `effort ${level}`);
    console.log(`[effort] ${level}: router occupancy=${got} upstream=${want}`);
    assert.equal(got, want, `effort ${level}: router occupancy ${got} != upstream prompt_tokens ${want} for `
      + `${JSON.stringify(ROW[level])} (${DELIVERY}) — the mapping is not delivering that row to the template.`);
    if (NATIVE) {
      const ct = await routerCountTokens({ output_config: { effort: level } }, `effort ${level}`);
      assert.equal(ct, want, `effort ${level}: count_tokens ${ct} != upstream occupancy ${want}`);
    }
  });
}

reg(`thinking:{type:"disabled"} delivers ${JSON.stringify(ROW.disabled)}`, CASE_TIMEOUT, async () => {
  const want = await upstreamPromptTokens(ROW.disabled);
  const got = await routerOccupancy({ thinking: { type: "disabled" } }, "thinking disabled");
  console.log(`[effort] disabled: router occupancy=${got} upstream=${want}`);
  assert.equal(got, want, `thinking disabled: router occupancy ${got} != upstream prompt_tokens ${want} `
    + "for enable_thinking:false.");
  if (NATIVE) {
    const ct = await routerCountTokens({ thinking: { type: "disabled" } }, "thinking disabled");
    assert.equal(ct, want, `thinking disabled: count_tokens ${ct} != upstream occupancy ${want}`);
  }
  // The disabled row must also mean something to the model: no thinking block comes back.
  const r = await routerResponse({ thinking: { type: "disabled" } }, "thinking disabled (content)", 16);
  const blocks = Array.isArray(r.json?.content) ? r.json.content : [];
  assert.ok(blocks.length > 0, `thinking disabled: empty content: ${r.text.slice(0, 400)}`);
  assert.ok(!blocks.some((b) => b?.type === "thinking" || b?.type === "redacted_thinking"),
    `thinking disabled: the response carries a thinking block: ${r.text.slice(0, 400)}`);
});

reg("an unknown output_config.effort is a no-op (renders as absent kwargs, never a 500)", CASE_TIMEOUT, async () => {
  const want = await upstreamPromptTokens(undefined);
  const got = await routerOccupancy({ output_config: { effort: BOGUS } }, "effort bogus");
  console.log(`[effort] bogus: router occupancy=${got} upstream(absent)=${want}`);
  assert.equal(got, want, `bogus effort: router occupancy ${got} != upstream absent-kwargs prompt_tokens ${want}; `
    + "the router forwarded something for an unmapped level.");
});
