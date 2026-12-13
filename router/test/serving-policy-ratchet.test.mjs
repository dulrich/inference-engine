// serving-policy-ratchet.test.mjs — the label ratchet (plan inference-console-serving-views WP-1,
// root AGENTS.md "Consumer labels"): every label id in router/catalog/serving-policy.json at HEAD
// is still present in the working tree, with the same group and effort, and a tombstone is never
// cleared; only the target list may change. A HEAD without the file (or outside a git checkout)
// has nothing to ratchet. The comparison runs on fixtures this file builds (root gate 6: no label
// id or count of the shipped file is pinned). Mirrors `policy::ratchet` in the router crate.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";

const REPO = path.join(import.meta.dirname, "..", "..");
const REL = "router/catalog/serving-policy.json";

/** The ratchet comparison: a list of violations (empty = pass). */
export function ratchet(oldPolicy, newPolicy) {
  const out = [];
  const before = oldPolicy?.labels ?? {};
  const after = newPolicy?.labels ?? {};
  for (const [id, o] of Object.entries(before)) {
    const n = after[id];
    if (!n) { out.push(`label ${id} was removed (tombstone it instead)`); continue; }
    if (n.group !== o.group) out.push(`label ${id} changed group ${o.group} -> ${n.group}`);
    if ((n.effort ?? null) !== (o.effort ?? null)) out.push(`label ${id} changed effort ${o.effort} -> ${n.effort}`);
    if (o.tombstone === true && n.tombstone !== true) out.push(`label ${id} was un-tombstoned`);
  }
  return out;
}

const label = (over = {}) => ({ name: "n", group: "g", effort: "high", targets: [{ node: "a", id: "x" }], ...over });
const pol = labels => ({ schema: "serving-policy-v1", labels });

test("ratchet comparison: retarget passes; removal, regroup, re-effort and un-tombstone fail", () => {
  assert.deepEqual(ratchet(pol({ l: label() }), pol({ l: label({ targets: [{ node: "b", id: "y" }, { node: "a", id: "x" }] }) })), []);
  assert.deepEqual(ratchet(pol({ l: label() }), pol({ l: label(), m: label() })), [], "a new label is free");
  assert.deepEqual(ratchet(pol({ l: label() }), pol({ l: label({ tombstone: true, targets: [] }) })), [], "tombstoning is allowed");
  assert.match(ratchet(pol({ l: label() }), pol({})).join(), /removed/);
  assert.match(ratchet(pol({ l: label() }), pol({ l: label({ group: "h" }) })).join(), /changed group/);
  assert.match(ratchet(pol({ l: label() }), pol({ l: label({ effort: "low" }) })).join(), /changed effort/);
  assert.match(ratchet(pol({ l: label({ effort: null }) }), pol({ l: label({ effort: "low" }) })).join(), /changed effort/);
  assert.match(ratchet(pol({ l: label({ tombstone: true }) }), pol({ l: label() })).join(), /un-tombstoned/);
  assert.deepEqual(ratchet(null, pol({ l: label() })), [], "no HEAD file: nothing to ratchet");
});

test("ratchet gate: the working serving-policy.json keeps every label it had at HEAD", () => {
  const now = path.join(REPO, REL);
  assert.ok(fs.existsSync(now), `${REL} is missing`);
  const head = spawnSync("git", ["-C", REPO, "show", `HEAD:${REL}`], { encoding: "utf8" });
  const before = head.status === 0 ? JSON.parse(head.stdout) : null;
  assert.deepEqual(ratchet(before, JSON.parse(fs.readFileSync(now, "utf8"))), []);
});
