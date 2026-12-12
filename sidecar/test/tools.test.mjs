import test from "node:test";
import assert from "node:assert/strict";
import { withSidecar, req, msgBody, sentTo, waitFor, SIMPLE_TURN } from "./helpers.mjs";

const call = (callId, tool, args) => ({ request: "item/tool/call", params: { callId, tool, arguments: args } });
const toolResponses = h => h.trace().filter(e => e.kind === "in" && e.frame?.result?.contentItems).map(e => e.frame.result);

test("a codex callId round-trips as the tool_use id and the tool_result answers it", async t => {
  const h = await withSidecar({
    scenario: { turns: [[call("call_abc", "Bash", { command: "ls -la" }), { awaitToolResults: 1 }, { text: "done" }, { complete: {} }]] },
  });
  t.after(() => h.close());

  const first = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: [{ name: "Bash", description: "run", input_schema: { type: "object" } }] }) });
  assert.equal(first.status, 200, first.text);
  assert.equal(first.json.stop_reason, "tool_use");
  const block = first.json.content.find(b => b.type === "tool_use");
  assert.deepEqual({ id: block.id, name: block.name, input: block.input }, { id: "call_abc", name: "Bash", input: { command: "ls -la" } });

  const second = await req(h, "/codex-a/v1/messages", {
    body: msgBody({
      tools: [{ name: "Bash", description: "run", input_schema: { type: "object" } }],
      messages: [
        { role: "user", content: "hi" },
        { role: "assistant", content: [block] },
        { role: "user", content: [{ type: "tool_result", tool_use_id: "call_abc", content: "file list" }] },
      ],
    }),
  });
  assert.equal(second.status, 200, second.text);
  assert.equal(second.json.stop_reason, "end_turn");
  assert.equal(second.json.content[0].text, "done");

  const answers = toolResponses(h);
  assert.equal(answers.length, 1);
  assert.deepEqual(answers[0], { contentItems: [{ type: "inputText", text: "file list" }], success: true });
});

test("tool calls inside the batching window are relayed as one message", async t => {
  const h = await withSidecar({
    scenario: { turns: [[call("c1", "Read", { path: "a" }), { delay: 10 }, call("c2", "Read", { path: "b" }), { awaitToolResults: 2 }, { complete: {} }]] },
  });
  t.after(() => h.close());

  const r = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: [{ name: "Read", description: "read", input_schema: { type: "object" } }] }) });
  assert.equal(r.status, 200, r.text);
  assert.equal(r.json.stop_reason, "tool_use");
  const ids = r.json.content.filter(b => b.type === "tool_use").map(b => b.id);
  assert.deepEqual(ids, ["c1", "c2"]);

  const batch = h.log().find(l => l.kind === "parallel-tool-batch");
  assert.equal(batch.n, 2);
});

test("streamed deltas keep their order and precede the tool_use block", async t => {
  const h = await withSidecar({
    scenario: { turns: [[{ text: "a" }, { text: "b" }, { text: "c" }, call("c1", "Bash", {}), { awaitToolResults: 1 }, { complete: {} }]] },
  });
  t.after(() => h.close());

  const r = await req(h, "/codex-a/v1/messages", { body: msgBody({ stream: true, tools: [{ name: "Bash", description: "run", input_schema: { type: "object" } }] }) });
  assert.equal(r.status, 200);

  const names = r.events.map(e => e.event);
  assert.deepEqual(names, [
    "message_start",
    "content_block_start", "content_block_delta", "content_block_delta", "content_block_delta", "content_block_stop",
    "content_block_start", "content_block_delta", "content_block_stop",
    "message_delta", "message_stop",
  ]);
  const text = r.events.filter(e => e.data?.delta?.type === "text_delta").map(e => e.data.delta.text).join("");
  assert.equal(text, "abc");
  const toolStart = r.events.find(e => e.data?.content_block?.type === "tool_use");
  assert.equal(toolStart.data.index, 1);
  assert.equal(toolStart.data.content_block.id, "c1");
  assert.equal(r.events.at(-2).data.delta.stop_reason, "tool_use");
});

const READ = [{ name: "Read", description: "read", input_schema: { type: "object" } }];

test("a tool_result for an unknown id is an orphan, never a fresh turn/start", async t => {
  const h = await withSidecar({
    scenario: { turns: [[call("c1", "Read", { path: "a" }), { awaitToolResults: 1 }, { text: "done" }, { complete: {} }]] },
  });
  t.after(() => h.close());

  const first = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: READ }) });
  assert.equal(first.json.stop_reason, "tool_use");

  const second = await req(h, "/codex-a/v1/messages", {
    body: msgBody({
      tools: READ,
      messages: [
        { role: "user", content: "hi" },
        { role: "assistant", content: first.json.content },
        { role: "user", content: [{ type: "tool_result", tool_use_id: "no-such-call", content: "stale" }] },
      ],
    }),
  });

  assert.equal(second.status, 200, second.text);
  assert.ok(h.log().some(l => l.kind === "orphan-tool-result" && l.tool_use_id === "no-such-call"));
  assert.equal(sentTo(h.trace(), "turn/start").length, 1, "an unmatched tool_result never opens a turn on a blocked thread");
});

test("a call parked after the response boundary survives the next request", async t => {
  const h = await withSidecar({
    scenario: {
      turns: [[
        call("c1", "Read", { path: "a" }), { delay: 400 }, call("c2", "Read", { path: "b" }),
        { awaitToolResults: 2 }, { text: "done" }, { complete: {} },
      ]],
    },
  });
  t.after(() => h.close());

  const first = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: READ }) });
  assert.equal(first.json.stop_reason, "tool_use");
  // c2 is minted while no request is in flight: it has never crossed the boundary
  await waitFor(() => h.trace().some(e => e.kind === "out" && e.frame?.params?.callId === "c2"));

  const second = await req(h, "/codex-a/v1/messages", {
    body: msgBody({
      tools: READ,
      messages: [
        { role: "user", content: "hi" },
        { role: "assistant", content: first.json.content },
        { role: "user", content: [{ type: "tool_result", tool_use_id: "c1", content: "a" }] },
      ],
    }),
  });
  assert.equal(second.status, 200, second.text);
  const block = second.json.content.find(b => b.type === "tool_use");
  assert.equal(block.id, "c2", "the call parked after the boundary is delivered, not abandoned");

  const third = await req(h, "/codex-a/v1/messages", {
    body: msgBody({
      tools: READ,
      messages: [
        { role: "user", content: "hi" },
        { role: "assistant", content: first.json.content },
        { role: "user", content: [{ type: "tool_result", tool_use_id: "c1", content: "a" }] },
        { role: "assistant", content: second.json.content },
        { role: "user", content: [{ type: "tool_result", tool_use_id: "c2", content: "b" }] },
      ],
    }),
  });

  assert.equal(third.status, 200, third.text);
  assert.equal(third.json.stop_reason, "end_turn");
  assert.equal(third.json.content[0].text, "done");
  assert.ok(!h.log().some(l => l.kind === "orphan-tool-result"), "the echoed id still matched its park");
  assert.equal(sentTo(h.trace(), "turn/start").length, 1, "the follow-up was a tool-result, not a turn on a blocked thread");
  assert.deepEqual(toolResponses(h).map(r => r.success), [true, true]);
});

test("three parallel calls spaced beyond batchMs are each delivered exactly once (no dropped outcome)", async t => {
  const h = await withSidecar({
    scenario: {
      turns: [[
        call("c1", "Read", { path: "a" }), { delay: 400 }, call("c2", "Read", { path: "b" }), { delay: 400 }, call("c3", "Read", { path: "c" }),
        { awaitToolResults: 3 }, { text: "done" }, { complete: {} },
      ]],
    },
  });
  t.after(() => h.close());

  const first = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: READ }) });
  assert.equal(first.json.stop_reason, "tool_use");
  // both c2 and c3 settle while no request is attached — the second used to be dropped
  await waitFor(() => h.trace().some(e => e.kind === "out" && e.frame?.params?.callId === "c3"));
  await new Promise(r => setTimeout(r, 300));

  const hist = [{ role: "user", content: "hi" }, { role: "assistant", content: first.json.content },
    { role: "user", content: [{ type: "tool_result", tool_use_id: "c1", content: "a" }] }];
  const second = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: READ, messages: hist }) });
  assert.deepEqual(second.json.content.filter(b => b.type === "tool_use").map(b => b.id), ["c2"]);
  hist.push({ role: "assistant", content: second.json.content }, { role: "user", content: [{ type: "tool_result", tool_use_id: "c2", content: "b" }] });
  const third = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: READ, messages: hist }) });
  assert.equal(third.status, 200, third.text);
  assert.deepEqual(third.json.content.filter(b => b.type === "tool_use").map(b => b.id), ["c3"]);
  assert.ok(!h.log().some(l => l.kind === "http-error"));
});

test("a duplicate second request joins the in-flight turn: both connections get the outcome, no 409, no orphan row", async t => {
  const h = await withSidecar({
    scenario: {
      turns: [[
        call("c1", "Read", { path: "a" }), { awaitToolResults: 1 }, { delay: 1500 }, call("c2", "Read", { path: "b" }),
        { awaitToolResults: 1 }, { text: "done" }, { complete: {} },
      ]],
    },
  });
  t.after(() => h.close());

  const first = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: READ }) });
  assert.equal(first.json.stop_reason, "tool_use");
  const body = msgBody({ tools: READ, messages: [{ role: "user", content: "hi" }, { role: "assistant", content: first.json.content },
    { role: "user", content: [{ type: "tool_result", tool_use_id: "c1", content: "a" }] }] });
  const older = req(h, "/codex-a/v1/messages", { body });
  await new Promise(r => setTimeout(r, 400));
  const newer = req(h, "/codex-a/v1/messages", { body });   // byte-identical: a retry, not a new request

  // Both connections are answered, with the same outcome, when the turn actually produces one.
  for (const [name, p] of [["older", older], ["newer", newer]]) {
    const r = await p;
    assert.equal(r.status, 200, `${name}: ${r.text}`);
    assert.deepEqual(r.json.content.filter(x => x.type === "tool_use").map(x => x.id), ["c2"], name);
  }

  const log = h.log();
  assert.equal(log.filter(l => l.kind === "joined-request").length, 1);
  assert.equal(log.filter(l => l.kind === "superseded-request").length, 0);
  assert.equal(log.filter(l => l.kind === "http-error").length, 0);
  assert.equal(log.filter(l => l.kind === "orphan-tool-result").length, 0, "the duplicate's echo of c1 is absorbed, not reported");
  assert.equal(log.filter(l => l.kind === "http" && l.mode === "tool-result").length, 2, "one http row per request");
  assert.equal(sentTo(h.trace(), "turn/start").length, 1, "no fresh turn/start on the blocked thread");
});

// ---- mid-thread interleaved system text (WP-1 of sidecar-context-signals-and-images) ----

const HOOK = text => ({ role: "system", content: [{ type: "text", text: `PostToolUse:Read hook additional context: ${text}` }] });
const BASH = [{ name: "Bash", description: "run", input_schema: { type: "object" } }];
const wrap = text => `<harness-context>\n${text}\n</harness-context>`;
const toolUse = id => ({ type: "tool_use", id, name: "Bash", input: {} });
const result = id => ({ role: "user", content: [{ type: "tool_result", tool_use_id: id, content: `out-${id}` }] });
const turnTexts = h => sentTo(h.trace(), "turn/start").map(f => f.params.input[0].text);

test("a new interleaved system message rides the tool output as an extra inputText item, once", async t => {
  const h = await withSidecar({
    scenario: { turns: [[call("c1", "Bash", {}), { awaitToolResults: 1 }, call("c2", "Bash", {}), { awaitToolResults: 1 }, { text: "done" }, { complete: {} }]] },
  });
  t.after(() => h.close());
  const first = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: BASH, messages: [{ role: "user", content: "hi" }, HOOK("folded")] }) });
  assert.equal(first.json.stop_reason, "tool_use");
  const hist = [{ role: "user", content: "hi" }, { role: "assistant", content: [toolUse("c1")] }, result("c1")];

  // a repeat of the folded message: nothing new, so the frame is exactly today's
  const second = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: BASH, messages: [...hist, HOOK("folded")] }) });
  assert.equal(second.json.stop_reason, "tool_use");
  assert.deepEqual(toolResponses(h)[0], { contentItems: [{ type: "inputText", text: "out-c1" }], success: true });
  assert.equal(h.log().filter(l => l.kind === "http")[1].nSystemForwarded, 0);

  // a new one rides the next tool output; the folded one is not repeated
  const hist2 = [...hist, { role: "assistant", content: [toolUse("c2")] }, result("c2")];
  const third = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: BASH, messages: [...hist2, HOOK("folded"), HOOK("fresh")] }) });
  assert.equal(third.json.stop_reason, "end_turn");
  const answers = toolResponses(h);
  assert.deepEqual(answers[1], {
    contentItems: [{ type: "inputText", text: "out-c2" }, { type: "inputText", text: wrap("PostToolUse:Read hook additional context: fresh") }],
    success: true,
  });
  assert.equal(h.log().filter(l => l.kind === "http")[2].nSystemForwarded, 1);
});

test("in next-turn mode a new interleaved system message is prepended to the turn input; a repeat is not", async t => {
  const h = await withSidecar({ scenario: { defaultTurn: SIMPLE_TURN } });
  t.after(() => h.close());
  const turn1 = [{ role: "user", content: "one" }, HOOK("a")];
  await req(h, "/codex-a/v1/messages", { body: msgBody({ messages: turn1 }) });
  const carry = [{ role: "user", content: "one" }, { role: "assistant", content: "hello world" }];
  await req(h, "/codex-a/v1/messages", { body: msgBody({ messages: [...carry, { role: "user", content: "two" }, HOOK("a"), HOOK("b")] }) });
  const more = [...carry, { role: "user", content: "two" }, { role: "assistant", content: "hello world" }];
  await req(h, "/codex-a/v1/messages", { body: msgBody({ messages: [...more, { role: "user", content: "three" }, HOOK("a"), HOOK("b")] }) });
  const texts = turnTexts(h);
  assert.equal(texts[0], "one", "a request with nothing new is byte-identical to today's");
  assert.equal(texts[1], `${wrap("PostToolUse:Read hook additional context: b")}\n\ntwo`);
  assert.equal(texts[2], "three", "a repeat is never re-sent");
  assert.deepEqual(h.log().filter(l => l.kind === "http").map(l => l.nSystemForwarded), [0, 1, 0]);
});

test("equal text at a second position is a new occurrence", async t => {
  const h = await withSidecar({ scenario: { defaultTurn: SIMPLE_TURN } });
  t.after(() => h.close());
  await req(h, "/codex-a/v1/messages", { body: msgBody({ messages: [{ role: "user", content: "one" }, HOOK("same")] }) });
  const carry = [{ role: "user", content: "one" }, { role: "assistant", content: "hello world" }];
  await req(h, "/codex-a/v1/messages", { body: msgBody({ messages: [...carry, { role: "user", content: "two" }, HOOK("same"), HOOK("same")] }) });
  assert.equal(turnTexts(h)[1], `${wrap("PostToolUse:Read hook additional context: same")}\n\ntwo`);
});

test("a signal on a replayed request rides the next turn/start", async t => {
  const h = await withSidecar({
    scenario: { turns: [[call("c1", "Bash", {}), { awaitToolResults: 1 }, { text: "done" }, { complete: {} }], SIMPLE_TURN] },
  });
  t.after(() => h.close());
  await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: BASH }) });
  const hist = [{ role: "user", content: "hi" }, { role: "assistant", content: [toolUse("c1")] }, result("c1")];
  const done = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: BASH, messages: hist }) });
  assert.equal(done.json.stop_reason, "end_turn");
  // the straggler retry of that request carries a new signal; it is answered by replay
  const retry = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: BASH, messages: [...hist, HOOK("late")] }) });
  assert.equal(retry.status, 200, retry.text);
  assert.ok(h.log().some(l => l.kind === "replayed-outcome"), "the retry is a replay");
  assert.equal(turnTexts(h).length, 1);
  // the next turn carries it, once
  await req(h, "/codex-a/v1/messages", {
    body: msgBody({ tools: BASH, messages: [...hist, { role: "assistant", content: "done" }, { role: "user", content: "next" }, HOOK("late")] }),
  });
  assert.equal(turnTexts(h)[1], `${wrap("PostToolUse:Read hook additional context: late")}\n\nnext`);
  assert.deepEqual(h.log().filter(l => l.kind === "http").map(l => l.nSystemForwarded), [0, 0, 0, 1]);
});

// ---- SIDECAR_MAX_TOOL_BATCH: per-response parallel tool-call cap ----
const manyCalls = n => Array.from({ length: n }, (_, i) => call(`m${i}`, "Read", { path: String(i) }));
const useIds = r => r.json.content.filter(b => b.type === "tool_use").map(b => b.id);

// Drives a parallel batch round by round, answering every tool_use of each response.
async function drive(h, first) {
  const rounds = [first];
  const hist = [{ role: "user", content: "hi" }];
  let cur = first;
  while (cur.json.stop_reason === "tool_use") {
    hist.push({ role: "assistant", content: cur.json.content },
      { role: "user", content: cur.json.content.filter(b => b.type === "tool_use").map(b => ({ type: "tool_result", tool_use_id: b.id, content: `r-${b.id}` })) });
    cur = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: READ, messages: hist.map(m => ({ ...m })) }) });
    assert.equal(cur.status, 200, cur.text);
    rounds.push(cur);
  }
  return rounds;
}

test("a cap of 8 splits 20 parallel calls into 8, 8 and 4 across three rounds; codex resumes only after all 20 results", async t => {
  const h = await withSidecar({
    env: { SIDECAR_MAX_TOOL_BATCH: "8" },
    scenario: { turns: [[...manyCalls(20), { awaitToolResults: 20 }, { text: "done" }, { complete: {} }]] },
  });
  t.after(() => h.close());

  const first = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: READ }) });
  assert.equal(first.status, 200, first.text);
  const rounds = await drive(h, first);
  assert.deepEqual(rounds.slice(0, 3).map(r => useIds(r).length), [8, 8, 4]);
  assert.deepEqual(rounds.slice(0, 3).flatMap(useIds), manyCalls(20).map(c => c.params.callId));
  assert.equal(rounds.length, 4);
  assert.equal(rounds[3].json.content[0].text, "done");
  assert.equal(toolResponses(h).length, 20, "every result reached the app-server");
  assert.equal(sentTo(h.trace(), "turn/start").length, 1);
  const rows = h.log().filter(l => l.kind === "parallel-tool-batch").map(l => [l.n, l.capped, l.held]);
  assert.deepEqual(rows, [[8, true, 12], [8, true, 4], [4, true, 0]]);
});

test("a cap of 0 is uncapped: one response carries all 20 calls", async t => {
  const h = await withSidecar({
    env: { SIDECAR_MAX_TOOL_BATCH: "0" },
    scenario: { turns: [[...manyCalls(20), { awaitToolResults: 20 }, { text: "done" }, { complete: {} }]] },
  });
  t.after(() => h.close());

  const first = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: READ }) });
  const rounds = await drive(h, first);
  assert.deepEqual(rounds.map(r => useIds(r).length), [20, 0]);
  assert.deepEqual(h.log().filter(l => l.kind === "parallel-tool-batch").map(l => [l.n, l.capped, l.held]), [[20, false, 0]]);
});

test("a batch at or under the cap is unchanged: one response, row not capped", async t => {
  const h = await withSidecar({
    env: { SIDECAR_MAX_TOOL_BATCH: "8" },
    scenario: { turns: [[...manyCalls(8), { awaitToolResults: 8 }, { text: "done" }, { complete: {} }]] },
  });
  t.after(() => h.close());

  const first = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: READ }) });
  const rounds = await drive(h, first);
  assert.deepEqual(rounds.map(r => useIds(r).length), [8, 0]);
  assert.deepEqual(h.log().filter(l => l.kind === "parallel-tool-batch").map(l => [l.n, l.capped, l.held]), [[8, false, 0]]);
});

test("a non-integer SIDECAR_MAX_TOOL_BATCH is rejected at startup", async () => {
  await assert.rejects(withSidecar({ env: { SIDECAR_MAX_TOOL_BATCH: "-1" }, scenario: { turns: [[{ complete: {} }]] } }));
});

test("a harness-context signal queued while slices are held rides the next delivered tool output", async t => {
  const h = await withSidecar({
    env: { SIDECAR_MAX_TOOL_BATCH: "2" },
    scenario: { turns: [[call("c1", "Bash", {}), call("c2", "Bash", {}), call("c3", "Bash", {}), { awaitToolResults: 3 }, { text: "done" }, { complete: {} }]] },
  });
  t.after(() => h.close());
  const first = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: BASH }) });
  assert.deepEqual(useIds(first), ["c1", "c2"]);
  const hist = [{ role: "user", content: "hi" }, { role: "assistant", content: [toolUse("c1"), toolUse("c2")] },
    { role: "user", content: [{ type: "tool_result", tool_use_id: "c1", content: "out-c1" }, { type: "tool_result", tool_use_id: "c2", content: "out-c2" }] }];
  const second = await req(h, "/codex-a/v1/messages", { body: msgBody({ tools: BASH, messages: [...hist, HOOK("held")] }) });
  assert.deepEqual(useIds(second), ["c3"]);
  await waitFor(() => toolResponses(h).length === 2);
  const answers = toolResponses(h);
  assert.deepEqual(answers[0].contentItems, [{ type: "inputText", text: "out-c1" }, { type: "inputText", text: wrap("PostToolUse:Read hook additional context: held") }]);
  assert.equal(answers[1].contentItems.length, 1, "the signal rides once");
});
