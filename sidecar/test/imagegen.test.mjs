// imagegen.test.mjs — SIDECAR_IMAGE_GENERATION: the per-thread declaration, the per-session
// in-band rule for imageGeneration items, and the sandboxed write of a completed item.
import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { withSidecar, req, msgBody, sentTo } from "./helpers.mjs";

// A PNG signature + IHDR (3x2): enough for the sidecar's dimension read.
const PNG = Buffer.concat([
  Buffer.from("89504e470d0a1a0a0000000d49484452", "hex"),
  Buffer.from("000000030000000208020000", "hex"),
  Buffer.alloc(16, 7),
]);
const B64 = PNG.toString("base64");
const SAVED = "{home}/generated_images/{thread}/ig.png";
const billing = sub => `x-anthropic-billing-header: cc_version=2.1.270.1d1; cc_entrypoint=sdk-cli;${sub ? " cc_is_subagent=true;" : ""}`;
const body = (sub = false) => msgBody({ system: [{ type: "text", text: billing(sub) }, { type: "text", text: "You are a helpful coding assistant." }] });
const gen = (fields = {}) => [{ imageGen: { result: B64, savedPath: SAVED, revisedPrompt: "a blue square", ...fields } }, { complete: {} }];

async function run({ setting, turn = gen(), sub = false, headers = {}, env = {}, features } = {}) {
  const h = await withSidecar({
    scenario: { defaultTurn: turn, ...(features ? { features } : {}) },
    env: { ...(setting ? { SIDECAR_IMAGE_GENERATION: setting } : {}), SIDECAR_BACKOFF_MS: "5000", ...env },
  });
  const r = await req(h, "/codex-a/v1/messages", { body: body(sub), headers });
  const declared = sentTo(h.trace(), "thread/start")[0]?.params?.config?.features?.image_generation;
  const codexCopy = path.join(h.dir, ".codex-a", "generated_images", "thread_1", "ig.png");
  const outDir = path.join(h.dir, "state", "generated", "codex-a", "thread_1");
  const text = (r.json?.content ?? []).filter(b => b.type === "text").map(b => b.text).join("");
  return { h, r, declared, codexCopy, outDir, text };
}

const tripped = ({ h, r }) => {
  assert.equal(r.status, 502, r.text);
  assert.match(r.json.error.message, /out-of-band execution attempt \(imageGeneration\)/);
  assert.equal(h.log().find(l => l.kind === "security-event")?.itemType, "imageGeneration");
};

test("off (the default): declared false, the item trips the boundary, nothing is written", async t => {
  const x = await run({});
  t.after(() => x.h.close());
  assert.equal(x.declared, false);
  tripped(x);
  assert.equal(fs.existsSync(x.outDir), false);
  assert.equal(fs.existsSync(x.codexCopy), false, "codex's copy is still cleaned up");
});

test("parent on a parent thread: written 0600 under 0700 dirs, codex copy deleted, text names the path", async t => {
  const x = await run({ setting: "parent" });
  t.after(() => x.h.close());
  assert.equal(x.declared, true);
  assert.equal(x.r.status, 200, x.r.text);
  const file = path.join(x.outDir, "ig_1.png");
  assert.deepEqual(fs.readFileSync(file), PNG);
  assert.equal(fs.statSync(file).mode & 0o777, 0o600);
  assert.equal(fs.statSync(x.outDir).mode & 0o777, 0o700);
  assert.equal(fs.statSync(path.dirname(x.outDir)).mode & 0o777, 0o700);
  assert.equal(fs.existsSync(x.codexCopy), false);
  assert.equal(x.text, `[generated image saved: ${file} (3x2); revised prompt: a blue square]`);
  const row = x.h.log().find(l => l.kind === "image-generated");
  assert.equal(row.bytes, PNG.length);
  assert.ok(!JSON.stringify(x.h.log()).includes(B64), "the base64 is never logged");
  assert.equal(x.h.log().find(l => l.kind === "config-verified").imageGeneration.verified, true);
});

test("parent on a subagent thread: declared false and the item trips", async t => {
  const x = await run({ setting: "parent", sub: true });
  t.after(() => x.h.close());
  assert.equal(x.declared, false);
  tripped(x);
});

test("a peer-marked request is declared false whatever the setting", async t => {
  const x = await run({ setting: "all", headers: { "x-inference-peer-origin": "1" } });
  t.after(() => x.h.close());
  assert.equal(x.declared, false);
  tripped(x);
});

test("a missing or non-boolean oracle reading is treated as off", async t => {
  for (const entry of [null, { name: "image_generation", enabled: "true" }]) {
    const features = [{ name: "multi_agent", enabled: false }, ...(entry ? [entry] : [])];
    const x = await run({ setting: "parent", features });
    try {
      assert.equal(x.declared, true);
      tripped(x);
      assert.equal(x.h.log().find(l => l.kind === "config-verified").features.image_generation, false);
    } finally { await x.h.close(); }
  }
});

test("over the byte cap: no file, a text failure, codex copy deleted", async t => {
  const x = await run({ setting: "parent", env: { SIDECAR_IMAGE_MAX_BYTES: "10" } });
  t.after(() => x.h.close());
  assert.equal(x.r.status, 200, x.r.text);
  assert.equal(fs.existsSync(x.outDir), false);
  assert.match(x.text, /exceeds the 10-byte limit/);
  assert.equal(fs.existsSync(x.codexCopy), false);
  assert.equal(x.h.log().find(l => l.kind === "image-generation-failed").reason, "byte-cap");
});

test("the per-thread count cap stops the second image", async t => {
  const turn = [{ imageGen: { result: B64 } }, { imageGen: { result: B64 } }, { complete: {} }];
  const x = await run({ setting: "parent", turn, env: { SIDECAR_IMAGE_MAX_PER_THREAD: "1" } });
  t.after(() => x.h.close());
  assert.equal(x.r.status, 200, x.r.text);
  assert.deepEqual(fs.readdirSync(x.outDir), ["ig_1.png"]);
  assert.match(x.text, /per-thread limit of 1 images reached/);
});

test("a savedPath outside the trusted root is left in place and logged", async t => {
  const x = await run({ setting: "parent", turn: gen({ savedPath: "{home}/elsewhere/ig.png" }) });
  t.after(() => x.h.close());
  assert.equal(x.r.status, 200, x.r.text);
  assert.ok(fs.existsSync(path.join(x.h.dir, ".codex-a", "elsewhere", "ig.png")));
  assert.ok(x.h.log().find(l => l.kind === "image-cleanup-skipped"));
  assert.ok(fs.existsSync(path.join(x.outDir, "ig_1.png")));
});

test("a failure item becomes text naming the limit and reset", async t => {
  const turn = gen({ result: null, status: "failed", failure: { type: "usageLimitExceeded", message: "image quota", resetsAt: "2026-12-13T00:00:00Z" } });
  const x = await run({ setting: "parent", turn });
  t.after(() => x.h.close());
  assert.equal(x.r.status, 200, x.r.text);
  assert.equal(x.text, "[image generation failed: usageLimitExceeded; image quota; resets at 2026-12-13T00:00:00Z]");
  assert.equal(fs.existsSync(x.codexCopy), false);
});

test("an item id that is not an opaque id writes nothing", async t => {
  const x = await run({ setting: "parent", turn: gen({ id: "../../escape" }) });
  t.after(() => x.h.close());
  assert.equal(x.r.status, 200, x.r.text);
  assert.equal(fs.existsSync(path.join(x.h.dir, "state", "generated")), false);
  assert.equal(x.h.log().find(l => l.kind === "image-generation-failed").reason, "invalid-id");
});
