import test from "node:test";
import assert from "node:assert/strict";
import { withSidecar, req, msgBody, SIMPLE_TURN, waitFor } from "./helpers.mjs";

// Native effort: the sidecar learns each persona's models from `model/list` (bounded, per
// child generation) and resolves effort against them; without a list it is today's fallback.

const lvl = (...xs) => xs.map(reasoningEffort => ({ reasoningEffort }));
const ALL = lvl("low", "medium", "high", "xhigh", "max", "ultra");
const LIST = [
  { id: "gpt-6.2-sol", defaultReasoningEffort: "medium", supportedReasoningEfforts: ALL },
  { id: "gpt-6-luna", defaultReasoningEffort: "medium", supportedReasoningEfforts: lvl("low", "medium", "high") },
];
const NOVA = { id: "gpt-7-nova", defaultReasoningEffort: "high", supportedReasoningEfforts: lvl("low", "high", "xhigh", "persistent") };

const efforts = h => h.trace("codex-a").filter(e => e.kind === "turn-effort").map(e => e.effort);
const discovered = h => waitFor(() => h.log().find(l => l.kind === "model-discovery" && l.persona === "codex-a"));
const send = (h, model, extra = {}, sessionId) =>
  req(h, "/codex-a/v1/messages", { body: msgBody({ model, extra, ...(sessionId ? { sessionId } : {}) }) });
let n = 0;
const sid = () => `11111111-2222-3333-4444-${String(++n).padStart(12, "0")}`;

test("discovered models: xhigh/max pass through, unlisted levels clamp down, listed default", async t => {
  const h = await withSidecar({ scenario: { defaultTurn: SIMPLE_TURN, modelList: { pages: [LIST, [NOVA]] } } });
  t.after(() => h.close());
  assert.equal((await send(h, "gpt-6.2-sol", {}, sid())).status, 200);
  const d = await discovered(h);
  assert.equal(d.ok, true);
  assert.deepEqual(d.models, ["gpt-6-luna", "gpt-6.2-sol", "gpt-7-nova"], "both pages followed");

  for (const [model, effort] of [["gpt-6.2-sol", "xhigh"], ["gpt-6.2-sol", "max"], ["gpt-6-luna", "max"], ["gpt-6-luna", undefined]]) {
    const extra = effort ? { output_config: { effort } } : {};
    const r = await send(h, model, extra, sid());
    assert.equal(r.status, 200, r.text);
  }
  // the first turn may have raced the discovery (fallback medium default either way)
  assert.deepEqual(efforts(h).slice(1), ["xhigh", "max", "high", "medium"]);
  const clamp = h.log().find(l => l.kind === "effort-clamped");
  assert.equal(clamp.requested, "max");
  assert.equal(clamp.delivered, "high");
});

test("discovery failure keeps today's fallback exactly, and gpt-6.3-astra is admitted", async t => {
  const h = await withSidecar({ scenario: { defaultTurn: SIMPLE_TURN, modelList: { error: { code: -32601, message: "no such method" } } } });
  t.after(() => h.close());
  assert.equal((await send(h, "gpt-6-luna", {}, sid())).status, 200);
  assert.equal((await discovered(h)).ok, false);
  for (const [model, effort] of [["gpt-6.2-sol", "xhigh"], ["gpt-6.2-sol", "max"], ["gpt-6.3-astra", undefined]]) {
    const r = await send(h, model, effort ? { output_config: { effort } } : {}, sid());
    assert.equal(r.status, 200, r.text);
  }
  assert.deepEqual(efforts(h), ["low", "high", "high", "low"]);
  const bad = await send(h, "gpt-7-nova", {}, sid());
  assert.equal(bad.status, 400);
  assert.match(bad.json.error.message, /unknown model id/);
});

test("a cold first request for a discovered-only id is admitted; an unknown id still 400s", async t => {
  const h = await withSidecar({ scenario: { defaultTurn: SIMPLE_TURN, modelList: { delay: 300, data: [...LIST, NOVA] } } });
  t.after(() => h.close());
  const cold = await send(h, "gpt-7-nova", { output_config: { effort: "max" } }, sid());
  assert.equal(cold.status, 200, cold.text);
  assert.deepEqual(efforts(h), ["xhigh"], "max clamps to the highest listed level below it");
  const dflt = await send(h, "codex-a/gpt-7-nova", {}, sid());
  assert.equal(dflt.status, 200, dflt.text);
  assert.equal(efforts(h).at(-1), "high", "the listed default");
  const bad = await send(h, "gpt-7-other", {}, sid());
  assert.equal(bad.status, 400);
  assert.equal(bad.json.error.type, "invalid_request_error");
});

test("a hung discovery hits its deadline: fallback, the discovered-only id refused", async t => {
  const h = await withSidecar({
    scenario: { defaultTurn: SIMPLE_TURN, modelList: { hang: true } },
    env: { SIDECAR_MODEL_LIST_TIMEOUT_MS: "400" },
  });
  t.after(() => h.close());
  // a table id is not held by the discovery
  const t0 = Date.now();
  assert.equal((await send(h, "gpt-6.2-sol", { output_config: { effort: "xhigh" } }, sid())).status, 200);
  assert.ok(Date.now() - t0 < 2000);
  const cold = await send(h, "gpt-7-nova", {}, sid());
  assert.equal(cold.status, 400);
  const d = await discovered(h);
  assert.equal(d.ok, false);
  assert.match(d.err, /timed out/);
  assert.deepEqual(efforts(h), ["high"]);
  assert.equal(h.trace("codex-a").filter(e => e.kind === "model-list").length, 1, "no retry within the generation");
});

test("a replaced child re-discovers", async t => {
  const h = await withSidecar({
    scenario: { defaultTurn: [{ exitOnce: 1 }, ...SIMPLE_TURN], modelList: { data: [...LIST, NOVA] } },
  });
  t.after(() => h.close());
  const first = await send(h, "gpt-7-nova", {}, sid());
  assert.notEqual(first.status, 200);
  const again = await waitFor(async () => {
    const r = await send(h, "gpt-7-nova", { output_config: { effort: "xhigh" } }, sid());
    return r.status === 200 ? r : null;
  }, 6000);
  assert.equal(again.status, 200);
  assert.equal(h.trace("codex-a").filter(e => e.kind === "model-list").length, 2);
  assert.equal(efforts(h).at(-1), "xhigh");
});
