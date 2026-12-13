// imagepeer.test.mjs — SIDECAR_IMAGE_PEER: the per-request opt-in, the effective image policy
// (off | path | inline) as part of the session identity, and inline delivery of a generated
// image as an `image` content block (owner + attached joiners only; late joiners and replays
// get the marker text, and the base64 never reaches logs, turn text or the replayed outcome).
import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { withSidecar, req, msgBody, sentTo, rawStream, firstByte, sleep, sseEvents, sseText } from "./helpers.mjs";

const PNG = Buffer.concat([
  Buffer.from("89504e470d0a1a0a0000000d49484452", "hex"),
  Buffer.from("000000030000000208020000", "hex"),
  Buffer.alloc(16, 7),
]);
const B64 = PNG.toString("base64");
const SID = "11111111-2222-3333-4444-555555555555";
const SAVED = "{home}/generated_images/{thread}/ig.png";
const MARKER = "[generated image (3x2); revised prompt: a blue square]";
const BLOCK = { type: "image", source: { type: "base64", media_type: "image/png", data: B64 } };
const gen = (fields = {}) => ({ imageGen: { result: B64, savedPath: SAVED, revisedPrompt: "a blue square", ...fields } });

// A body whose metadata.user_id optionally carries `image_generation` (any JSON value).
function body({ opt, stream = false, messages } = {}) {
  const b = msgBody({ stream, ...(messages ? { messages } : {}) });
  const uid = { device_id: "d", account_uuid: "acct-1", session_id: SID };
  if (opt !== undefined) uid.image_generation = opt;
  b.metadata = { user_id: JSON.stringify(uid) };
  return b;
}

async function sidecar(t, { setting = "parent", peer = "inline", turn, turns, env = {} } = {}) {
  const h = await withSidecar({
    scenario: { defaultTurn: turn ?? [{ text: "before " }, gen(), { text: " after" }, { complete: {} }], ...(turns ? { turns } : {}) },
    env: { SIDECAR_IMAGE_GENERATION: setting, ...(peer ? { SIDECAR_IMAGE_PEER: peer } : {}), SIDECAR_BACKOFF_MS: "5000", ...env },
  });
  t.after(() => h.close());
  return h;
}

const cv = h => h.log().filter(l => l.kind === "config-verified");
const noB64 = (h, what) => assert.ok(!JSON.stringify(h.log()).includes(B64), `${what}: the base64 is never logged`);

test("an invalid SIDECAR_IMAGE_PEER fails startup", async () => {
  await assert.rejects(withSidecar({ env: { SIDECAR_IMAGE_PEER: "yes" } }));
});

test("policy matrix over the wire: declared value, config-verified row, delivery", async t => {
  const peerHdr = { "x-inference-peer-origin": "1" };
  const cases = [
    // [setting, peer, peer-marked, opt-in value, expected policy]
    ["parent", null, false, true, "path"],
    ["parent", null, true, true, "off"],
    ["parent", "inline", false, undefined, "path"],
    ["parent", "inline", true, undefined, "off"],
    ["parent", "inline", true, "true", "off"],
    ["parent", "inline", false, 1, "path"],
    ["parent", "inline", false, true, "inline"],
    ["parent", "inline", true, true, "inline"],
    ["off", "inline", false, true, "off"],
  ];
  for (const [setting, peer, marked, opt, want] of cases) {
    const h = await withSidecar({
      scenario: { defaultTurn: [{ text: "x" }, { complete: {} }] },
      env: { SIDECAR_IMAGE_GENERATION: setting, ...(peer ? { SIDECAR_IMAGE_PEER: peer } : {}), SIDECAR_BACKOFF_MS: "5000" },
    });
    try {
      const r = await req(h, "/codex-a/v1/messages", { body: body({ opt }), headers: marked ? peerHdr : {} });
      const label = JSON.stringify({ setting, peer, marked, opt });
      assert.equal(r.status, 200, `${label} ${r.text}`);
      const declared = sentTo(h.trace(), "thread/start")[0].params.config.features.image_generation;
      assert.equal(declared, want !== "off", label);
      const ig = cv(h)[0].imageGeneration;
      assert.equal(ig.policy, want, label);
      assert.equal(ig.optIn, opt === true, label);
      assert.equal(ig.peerSetting, peer ?? "off", label);
      assert.equal(ig.peerOrigin, marked, label);
    } finally { await h.close(); }
  }
});

test("subagent scope under parent: opt-in stays off", async t => {
  const h = await sidecar(t, { turn: [{ text: "x" }, { complete: {} }] });
  const b = body({ opt: true });
  b.system = [{ type: "text", text: "x-anthropic-billing-header: cc_version=2.1.270.1d1; cc_entrypoint=sdk-cli; cc_is_subagent=true;" }, { type: "text", text: "sys" }];
  const r = await req(h, "/codex-a/v1/messages", { body: b });
  assert.equal(r.status, 200, r.text);
  assert.equal(cv(h)[0].imageGeneration.policy, "off");
});

test("SIDECAR_IMAGE_PEER=off: an opted-in request gets today's path text, no block", async t => {
  const h = await sidecar(t, { peer: null });
  const r = await req(h, "/codex-a/v1/messages", { body: body({ opt: true }) });
  assert.equal(r.status, 200, r.text);
  assert.equal(r.json.content.filter(b => b.type === "image").length, 0);
  const file = path.join(h.dir, "state", "generated", "codex-a", "thread_1", "ig_1.png");
  assert.equal(r.json.content.map(b => b.text).join(""), `before [generated image saved: ${file} (3x2); revised prompt: a blue square] after`);
  assert.equal(h.log().find(l => l.kind === "http").key, SID, "the key is unchanged");
});

test("inline, non-streaming: text, image block, marker in content[]; no file; codex copy cleaned", async t => {
  const h = await sidecar(t);
  const r = await req(h, "/codex-a/v1/messages", { body: body({ opt: true }) });
  assert.equal(r.status, 200, r.text);
  assert.deepEqual(r.json.content, [
    { type: "text", text: "before " },
    BLOCK,
    { type: "text", text: `${MARKER} after` },
  ]);
  assert.equal(fs.existsSync(path.join(h.dir, "state", "generated")), false, "the inline path writes no sandbox file");
  assert.equal(fs.existsSync(path.join(h.dir, ".codex-a", "generated_images", "thread_1", "ig.png")), false);
  const row = h.log().find(l => l.kind === "image-generated");
  assert.equal(row.bytes, PNG.length);
  assert.equal(row.width, 3);
  assert.equal(row.delivery, "inline");
  noB64(h, "inline");
});

test("inline, SSE: block start/stop at the next index between text blocks", async t => {
  const h = await sidecar(t);
  const s = rawStream(h, "/codex-a/v1/messages", body({ opt: true, stream: true }));
  const m = await s.done;
  assert.equal(m.status, 200);
  const ev = sseEvents(m).filter(e => e.event?.startsWith("content_block"));
  const starts = ev.filter(e => e.event === "content_block_start").map(e => [e.data.index, e.data.content_block.type]);
  assert.deepEqual(starts, [[0, "text"], [1, "image"], [2, "text"]]);
  const img = ev.find(e => e.event === "content_block_start" && e.data.content_block.type === "image");
  assert.deepEqual(img.data.content_block, BLOCK);
  const i = ev.indexOf(img);
  assert.deepEqual(ev[i + 1], { event: "content_block_stop", data: { type: "content_block_stop", index: 1 } });
  assert.equal(ev[i - 1].event, "content_block_stop", "the open text block closes first");
  assert.equal(sseText(m), `before ${MARKER} after`);
  noB64(h, "sse");
});

test("caps and not-PNG on an inline thread: failure text, no block", async t => {
  for (const [env, fields, re] of [
    [{ SIDECAR_IMAGE_MAX_BYTES: "10" }, {}, /exceeds the 10-byte limit/],
    [{}, { result: Buffer.from("not a png, not at all, no").toString("base64") }, /not a base64 PNG/],
  ]) {
    const h = await withSidecar({
      scenario: { defaultTurn: [gen(fields), { complete: {} }] },
      env: { SIDECAR_IMAGE_GENERATION: "parent", SIDECAR_IMAGE_PEER: "inline", SIDECAR_BACKOFF_MS: "5000", ...env },
    });
    try {
      const r = await req(h, "/codex-a/v1/messages", { body: body({ opt: true }) });
      assert.equal(r.status, 200, r.text);
      assert.equal(r.json.content.filter(b => b.type === "image").length, 0);
      assert.match(r.json.content.map(b => b.text).join(""), re);
    } finally { await h.close(); }
  }
  // the count cap: the second image is refused as text
  const h = await sidecar(t, { turn: [gen(), gen(), { complete: {} }], env: { SIDECAR_IMAGE_MAX_PER_THREAD: "1" } });
  const r = await req(h, "/codex-a/v1/messages", { body: body({ opt: true }) });
  assert.equal(r.json.content.filter(b => b.type === "image").length, 1);
  assert.match(r.json.content.map(b => b.text ?? "").join(""), /per-thread limit of 1 images reached/);
});

// Join and replay ride on `tool-result` mode (a duplicate of a new-turn request supersedes):
// the first request parks a tool call, the second answers it into a slow turn.
const READ = [{ name: "Read", description: "read", input_schema: { type: "object" } }];
const call = { request: "item/tool/call", params: { callId: "c1", tool: "Read", arguments: { path: "a" } } };
async function slowToolTurn(t, h, { opt = true, headers = {} } = {}) {
  const first = await req(h, "/codex-a/v1/messages", { body: { ...body({ opt }), tools: READ }, headers });
  assert.equal(first.json.stop_reason, "tool_use", first.text);
  return (stream, o = opt) => ({
    ...body({ opt: o, stream }), tools: READ,
    messages: [
      { role: "user", content: "hi" },
      { role: "assistant", content: first.json.content },
      { role: "user", content: [{ type: "tool_result", tool_use_id: "c1", content: "a" }] },
    ],
  });
}
const SLOW = [call, { awaitToolResults: 1 }, { delay: 500 }, { text: "before " }, gen(), { delay: 1500 }, { text: " after" }, { complete: {} }];

test("an attached joiner gets the block; a late joiner and a replay get the marker only", async t => {
  const h = await sidecar(t, { turns: [SLOW] });
  const mk = await slowToolTurn(t, h);
  const owner = rawStream(h, "/codex-a/v1/messages", mk(true));
  await firstByte(owner);
  await sleep(150);
  const early = rawStream(h, "/codex-a/v1/messages", mk(true));   // attached before the image
  await sleep(1000);
  const late = rawStream(h, "/codex-a/v1/messages", mk(true));    // attached after it
  const [o, e, l] = await Promise.all([owner.done, early.done, late.done]);
  const images = m => sseEvents(m).filter(x => x.data?.content_block?.type === "image");
  assert.deepEqual(images(o).map(x => x.data.content_block), [BLOCK]);
  assert.deepEqual(images(e).map(x => x.data.content_block), [BLOCK]);
  assert.equal(images(l).length, 0, "a late joiner never gets the block");
  assert.ok(!l.text.includes(B64));
  for (const m of [o, e, l]) assert.equal(sseText(m), `before ${MARKER} after`);
  assert.equal(h.log().filter(x => x.kind === "joined-request").length, 2);
  // a straggler after completion is replayed the outcome: marker only
  const replay = await req(h, "/codex-a/v1/messages", { body: mk(false) });
  assert.equal(replay.status, 200, replay.text);
  assert.equal(h.log().filter(x => x.kind === "replayed-outcome").length, 1);
  assert.ok(!replay.text.includes(B64));
  assert.equal(replay.json.content.filter(x => x.type === "image").length, 0);
  assert.equal(replay.json.content.map(x => x.text).join(""), `before ${MARKER} after`);
  assert.equal(sentTo(h.trace(), "thread/start").length, 1);
  noB64(h, "joiners");
});

test("session isolation: under one session_id, a different policy never joins, replays or reuses", async t => {
  const h = await sidecar(t, { turns: [SLOW] , turn: [{ text: "fresh" }, { complete: {} }] });
  const mk = await slowToolTurn(t, h);
  const owner = rawStream(h, "/codex-a/v1/messages", mk(true));
  await firstByte(owner);
  await sleep(150);
  // the identical body without the opt-in (path), and opted-in but peer-marked under
  // SIDECAR_IMAGE_PEER=inline is still inline — so use the not-opted-in peer request (off)
  const other = await req(h, "/codex-a/v1/messages", { body: mk(false, false) });
  const peerOff = await req(h, "/codex-a/v1/messages", { body: mk(false, false), headers: { "x-inference-peer-origin": "1" } });
  const o = await owner.done;
  assert.equal(o.status, 200);
  assert.deepEqual(sseEvents(o).filter(x => x.data?.content_block?.type === "image").length, 1);
  for (const r of [other, peerOff]) {
    assert.equal(r.status, 200, r.text);
    assert.ok(!r.text.includes(B64));
    assert.ok(!r.text.includes("generated image"), "never the inline thread's output");
  }
  const log = h.log();
  assert.equal(log.filter(x => x.kind === "joined-request").length, 0, "no join across policies");
  assert.equal(log.filter(x => x.kind === "replayed-outcome").length, 0, "no replay across policies");
  assert.equal(log.filter(x => x.kind === "superseded-request").length, 0, "no takeover across policies");
  assert.equal(log.filter(x => x.kind === "session-rekeyed").length, 0);
  const policies = cv(h).map(r => [r.key, r.imageGeneration.policy]);
  assert.deepEqual(policies, [[`${SID}#image=inline`, "inline"], [SID, "path"], [`${SID}#image=off`, "off"]]);
  assert.equal(sentTo(h.trace(), "thread/start").length, 3);
  // after completion, the path body again is served on its own (path) thread, still no replay of inline
  const again = await req(h, "/codex-a/v1/messages", { body: mk(false, false) });
  assert.ok(!again.text.includes(B64));
  assert.equal(h.log().filter(x => x.kind === "config-verified").length, 3, "the path thread is reused, not a new one");
});
