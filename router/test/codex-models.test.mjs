// Tests for router/codex-models.mjs pure helpers (fixtures only; no app-server is spawned).

import assert from "node:assert/strict";
import test from "node:test";
import { catalogBare, codexProviders, personaFailures, toEntry } from "../codex-models.mjs";

const catalog = { providers: { "codex-a": { models: [
  { id: "m" }, { id: "m-high" }, { id: "old" }, { id: "old-low" }, { id: "fresh" },
] } } };

test("codex providers are the non-chained sidecar providers", () => {
  const config = { providers: [
    { name: "claude-local", type: "openai_chat_completions", baseurl: "http://127.0.0.1:4811/v1" },
    { name: "codex-a", type: "anthropic", baseurl: "http://127.0.0.1:4877/codex-a" },
    { name: "chain", type: "anthropic", credential: "upstream-gateway", baseurl: "http://127.0.0.1:4877/x" },
    { name: "hosted", type: "anthropic", baseurl: "https://api.example.com" },
  ] };
  assert.deepEqual(codexProviders(config), ["codex-a"]);
});

test("levels are filtered to the canonical five and the default kept inside them", () => {
  const row = { id: "m", displayName: "M", defaultReasoningEffort: "medium",
    supportedReasoningEfforts: ["max", "ultra", "low", "medium"].map((reasoningEffort) => ({ reasoningEffort })) };
  assert.deepEqual(toEntry(row), { displayName: "M", default: "medium", efforts: ["low", "medium", "max"] });
  assert.equal(toEntry({ ...row, defaultReasoningEffort: "ultra" }).default, "low");
  assert.equal(toEntry({ id: "x", supportedReasoningEfforts: [{ reasoningEffort: "ultra" }] }), null);
});

test("check failures: undiscovered catalog ids, uncatalogued discoveries and drift", () => {
  assert.deepEqual(catalogBare(catalog, "codex-a"), ["m", "old", "fresh"]);
  const e = { displayName: "M", default: "low", efforts: ["low"] };
  const ok = personaFailures("codex-a", { m: e, fresh: e }, catalog, { models: { m: e, fresh: e }, unlisted: ["old"] });
  assert.deepEqual(ok, []);
  const bad = personaFailures("codex-a", { m: e, novel: e }, catalog, { models: { m: { ...e, default: "high" } }, unlisted: [] });
  assert.ok(bad.some((f) => /discovered novel is not in the catalog/.test(f)), bad.join("\n"));
  assert.ok(bad.some((f) => /catalog old is neither discovered nor unlisted/.test(f)));
  assert.ok(bad.some((f) => /models drift on m/.test(f)));
  assert.ok(bad.some((f) => /models drift on novel/.test(f)));
});
