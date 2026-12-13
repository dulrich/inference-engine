// thread-config.test.mjs — the pinned thread-config.json reaches thread/start unchanged: native web
// search is off by config (`web_search: "disabled"`), so a native search never trips the boundary
// in normal use (the in-band trip stays the backstop).
import test from "node:test";
import assert from "node:assert/strict";
import { withSidecar, req, msgBody, sentTo, SIMPLE_TURN } from "./helpers.mjs";

test("thread/start carries the pinned top-level web_search: disabled", async t => {
  const h = await withSidecar({ scenario: { defaultTurn: SIMPLE_TURN } });
  t.after(() => h.close());
  const r = await req(h, "/codex-a/v1/messages", { body: msgBody({}) });
  assert.equal(r.status, 200, r.text);
  const config = sentTo(h.trace(), "thread/start")[0]?.params?.config;
  assert.equal(config?.web_search, "disabled");
  assert.equal(config?.features?.standalone_web_search, false);
});
