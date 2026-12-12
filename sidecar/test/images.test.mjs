import test from "node:test";
import assert from "node:assert/strict";
import { withSidecar, req, msgBody, sentTo, SIMPLE_TURN } from "./helpers.mjs";

const B64 = "iVBORw0KGgo="; // 8 bytes decoded
const png = { type: "image", source: { type: "base64", media_type: "image/png", data: B64 } };
const call = (callId, tool, args) => ({ request: "item/tool/call", params: { callId, tool, arguments: args } });
const TOOLS = [{ name: "Read", description: "read", input_schema: { type: "object" } }];
const answers = h => h.trace().filter(e => e.kind === "in" && e.frame?.result?.contentItems).map(e => e.frame.result);
const turnInput = h => sentTo(h.trace("codex-a"), "turn/start")[0].params.input;

test("a base64 user image becomes an image item with the data URL beside the text", async t => {
  const h = await withSidecar({ scenario: { turns: [SIMPLE_TURN] } });
  t.after(() => h.close());
  const r = await req(h, "/codex-a/v1/messages", {
    body: msgBody({ messages: [{ role: "user", content: [{ type: "text", text: "look" }, png] }] }),
  });
  assert.equal(r.status, 200, r.text);
  assert.deepEqual(turnInput(h), [
    { type: "text", text: "look" },
    { type: "image", url: `data:image/png;base64,${B64}` },
  ]);
});

test("a url image source passes through as the image url", async t => {
  const h = await withSidecar({ scenario: { turns: [SIMPLE_TURN] } });
  t.after(() => h.close());
  const r = await req(h, "/codex-a/v1/messages", {
    body: msgBody({ messages: [{ role: "user", content: [{ type: "image", source: { type: "url", url: "https://example.test/a.png" } }, { type: "text", text: "see" }] }] }),
  });
  assert.equal(r.status, 200, r.text);
  assert.deepEqual(turnInput(h), [
    { type: "text", text: "see" },
    { type: "image", url: "https://example.test/a.png" },
  ]);
});

test("an image-only tool_result answers with an inputImage item and no base64 text", async t => {
  const h = await withSidecar({ scenario: { turns: [[call("c1", "Read", { p: "a.png" }), { awaitToolResults: 1 }, { text: "ok" }, { complete: {} }]] } });
  t.after(() => h.close());
  const first = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: TOOLS }) });
  const block = first.json.content.find(b => b.type === "tool_use");
  const second = await req(h, "/codex-a/v1/messages", {
    body: msgBody({
      tools: TOOLS,
      messages: [
        { role: "user", content: "hi" },
        { role: "assistant", content: [block] },
        { role: "user", content: [{ type: "tool_result", tool_use_id: "c1", content: [png] }] },
      ],
    }),
  });
  assert.equal(second.status, 200, second.text);
  const [a] = answers(h);
  assert.deepEqual(a, {
    contentItems: [{ type: "inputText", text: "(empty)" }, { type: "inputImage", imageUrl: `data:image/png;base64,${B64}` }],
    success: true,
  });
  for (const i of a.contentItems) if (i.type === "inputText") assert.ok(!i.text.includes(B64));
});

test("a mixed text and image tool_result keeps its text and adds the inputImage", async t => {
  const h = await withSidecar({ scenario: { turns: [[call("c1", "Read", {}), { awaitToolResults: 1 }, { complete: {} }]] } });
  t.after(() => h.close());
  const first = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: TOOLS }) });
  const block = first.json.content.find(b => b.type === "tool_use");
  await req(h, "/codex-a/v1/messages", {
    body: msgBody({
      tools: TOOLS,
      messages: [
        { role: "user", content: "hi" },
        { role: "assistant", content: [block] },
        { role: "user", content: [{ type: "tool_result", tool_use_id: "c1", content: [{ type: "text", text: "page 1" }, png] }] },
      ],
    }),
  });
  assert.deepEqual(answers(h)[0].contentItems, [
    { type: "inputText", text: "page 1" },
    { type: "inputImage", imageUrl: `data:image/png;base64,${B64}` },
  ]);
});

test("a rehydrated request keeps the current input's image and renders prior ones as placeholders", async t => {
  const h = await withSidecar({ scenario: { turns: [SIMPLE_TURN] } });
  t.after(() => h.close());
  const r = await req(h, "/codex-a/v1/messages", {
    body: msgBody({
      messages: [
        { role: "user", content: [{ type: "text", text: "first" }, png] },
        { role: "assistant", content: [{ type: "text", text: "seen" }] },
        { role: "user", content: [{ type: "text", text: "again" }, { type: "image", source: { type: "url", url: "https://example.test/b.png" } }] },
      ],
    }),
  });
  assert.equal(r.status, 200, r.text);
  const input = turnInput(h);
  assert.equal(input[0].type, "text");
  assert.ok(input[0].text.includes("[image: image/png, 8 bytes]"), input[0].text);
  assert.ok(!input[0].text.includes(B64));
  assert.deepEqual(input.slice(1), [{ type: "image", url: "https://example.test/b.png" }]);
});

test("unsupported image sources and system images are 400s naming the problem", async t => {
  const h = await withSidecar({ scenario: { turns: [SIMPLE_TURN] } });
  t.after(() => h.close());
  const file = await req(h, "/codex-a/v1/messages", {
    body: msgBody({ messages: [{ role: "user", content: [{ type: "image", source: { type: "file", file_id: "f1" } }] }] }),
  });
  assert.equal(file.status, 400);
  assert.equal(file.json.error.type, "invalid_request_error");
  assert.match(file.json.error.message, /unsupported image source type "file"/);
  const sys = await req(h, "/codex-a/v1/messages", {
    body: msgBody({ system: [{ type: "text", text: "s" }, png] }),
  });
  assert.equal(sys.status, 400);
  assert.match(sys.json.error.message, /system blocks/);
  assert.equal(sentTo(h.trace("codex-a"), "turn/start").length, 0);
});

test("a request with no image sends a text-only input", async t => {
  const h = await withSidecar({ scenario: { turns: [SIMPLE_TURN] } });
  t.after(() => h.close());
  const r = await req(h, "/codex-a/v1/messages", { body: msgBody() });
  assert.equal(r.status, 200, r.text);
  assert.deepEqual(turnInput(h), [{ type: "text", text: "hi" }]);
});
