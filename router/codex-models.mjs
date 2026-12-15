#!/usr/bin/env bun
// Detect codex models and their effort sets from each persona's app-server `model/list` and
// compare them with the catalog and router/catalog/codex-models.json (plan native-effort-levels
// WP-2). Spawns `codex-<persona> app-server` and sends only `initialize`, `initialized` and
// `model/list` (never a thread or turn: nothing metered).

import fs from "node:fs";
import path from "node:path";
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";
import { handleBuildFlags } from "./build-id.mjs";

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const SCHEMA = "codex-models-v1";
const LEVELS = ["low", "medium", "high", "xhigh", "max"];
const SUFFIXES = ["-low", "-medium", "-high"];
const SIDECAR_ORIGIN = "http://127.0.0.1:4877";
const DEADLINE_MS = 30_000;
const MAX_PAGES = 20;

const USAGE = `usage: codex-models.mjs --check | --write [--config P] [--catalog P] [--file P]
       codex-models.mjs --help | --build | --version

Asks each codex persona's app-server (\`codex-<persona> app-server\`, the codex sidecar
providers of the gateway config, chained providers excluded) for \`model/list\` (initialize +
model/list only; never a thread or turn) and compares the result with the catalog and the
codex model file.

  --check      exit 1 listing (a) discovered ids not in the catalog, (b) catalog codex bare ids
               neither discovered nor in the file's \`unlisted\`, (c) \`models\` drift between the
               file and discovery; exit 0 when none
  --write      rewrite the file's \`models\` from discovery (levels filtered to
               ${LEVELS.join(" ")}); \`unlisted\` and catalog edits stay manual
  --config P   gateway config (default router/gateway.config.json)
  --catalog P  catalog (default router/catalog/catalog.json)
  --file P     codex model file (default router/catalog/codex-models.json)
  -h, --help   print this usage and exit 0
  --build, --version  print the build id and exit 0
`;

function die(msg) {
  process.stderr.write(`codex-models: ${msg}\n`);
  process.exit(2);
}

function parseArgs(argv) {
  const o = {
    mode: null,
    config: path.join(SCRIPT_DIR, "gateway.config.json"),
    catalog: path.join(SCRIPT_DIR, "catalog", "catalog.json"),
    file: path.join(SCRIPT_DIR, "catalog", "codex-models.json"),
  };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === "--check" || a === "--write") {
      if (o.mode) die("give one of --check or --write");
      o.mode = a.slice(2);
    } else if (a === "--config" || a === "--catalog" || a === "--file") {
      const v = argv[i + 1];
      if (!v) die(`${a} needs a value`);
      o[a.slice(2)] = path.resolve(v);
      i += 1;
    } else die(`unknown argument ${JSON.stringify(a)}\n${USAGE}`);
  }
  if (!o.mode) die(`give --check or --write\n${USAGE}`);
  return o;
}

const readJson = (p) => {
  try {
    return JSON.parse(fs.readFileSync(p, "utf8"));
  } catch (e) {
    die(`read ${p}: ${e.message}`);
  }
};

/** The codex sidecar providers of a gateway config (loopback sidecar origin, not chained). */
export function codexProviders(config) {
  return (config.providers ?? [])
    .filter((p) => p.type === "anthropic" && p.credential !== "upstream-gateway")
    .filter((p) => {
      try {
        return new URL(p.baseurl ?? "").origin === SIDECAR_ORIGIN;
      } catch {
        return false;
      }
    })
    .map((p) => p.name);
}

/** One `model/list` row → `{displayName, default, efforts}`, or null when no level survives. */
export function toEntry(row) {
  const listed = (row.supportedReasoningEfforts ?? []).map((e) => e.reasoningEffort ?? e);
  const efforts = LEVELS.filter((l) => listed.includes(l));
  if (efforts.length === 0) return null;
  const def = efforts.includes(row.defaultReasoningEffort) ? row.defaultReasoningEffort : efforts[0];
  return { displayName: row.displayName ?? row.id, default: def, efforts };
}

/** `model/list` from `<bin> app-server` over stdio JSON-RPC lines (follows `nextCursor`). */
function discover(bin) {
  return new Promise((resolve, reject) => {
    const child = spawn(bin, ["app-server"], { stdio: ["pipe", "pipe", "ignore"] });
    const rows = [];
    let buf = "";
    let pages = 0;
    const timer = setTimeout(() => finish(new Error(`${bin} app-server: no model/list answer within ${DEADLINE_MS} ms`)), DEADLINE_MS);
    const finish = (err) => {
      clearTimeout(timer);
      child.kill();
      if (err) reject(err);
      else resolve(rows);
    };
    const send = (m) => child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", ...m })}\n`);
    const list = (cursor) => send({ id: 2 + pages, method: "model/list", params: cursor ? { cursor } : {} });
    child.on("error", (e) => finish(new Error(`${bin}: ${e.message}`)));
    child.on("exit", () => finish(new Error(`${bin} app-server exited before model/list answered`)));
    child.stdout.on("data", (d) => {
      buf += d;
      let nl;
      while ((nl = buf.indexOf("\n")) >= 0) {
        const line = buf.slice(0, nl).trim();
        buf = buf.slice(nl + 1);
        if (!line) continue;
        let m;
        try {
          m = JSON.parse(line);
        } catch {
          continue;
        }
        if (m.id === 1) {
          if (m.error) return finish(new Error(`${bin} initialize: ${JSON.stringify(m.error)}`));
          send({ method: "initialized", params: {} });
          list(null);
        } else if (m.id === 2 + pages) {
          if (m.error) return finish(new Error(`${bin} model/list: ${JSON.stringify(m.error)}`));
          rows.push(...(m.result?.data ?? []));
          pages += 1;
          const next = m.result?.nextCursor;
          if (next && pages < MAX_PAGES) list(next);
          else {
            child.removeAllListeners("exit");
            return finish(null);
          }
        }
      }
    });
    send({ id: 1, method: "initialize", params: { clientInfo: { name: "codex-models", version: "0" }, capabilities: { experimentalApi: true } } });
  });
}

/** Catalog bare ids of `provider` (a suffix id whose base is also listed is not bare). */
export function catalogBare(catalog, provider) {
  const ids = (catalog.providers?.[provider]?.models ?? []).map((m) => m.id);
  return ids.filter((id) => !SUFFIXES.some((s) => id.endsWith(s) && ids.includes(id.slice(0, -s.length))));
}

const sortObj = (o) => Object.fromEntries(Object.keys(o).sort().map((k) => [k, o[k]]));

/** The check's failures for one persona: discovered `models`, catalog, file persona. */
export function personaFailures(persona, discovered, catalog, filePersona) {
  const out = [];
  const allIds = (catalog.providers?.[persona]?.models ?? []).map((m) => m.id);
  const unlisted = filePersona?.unlisted ?? [];
  for (const id of Object.keys(discovered)) {
    if (!allIds.includes(id)) out.push(`${persona}: discovered ${id} is not in the catalog`);
    if (unlisted.includes(id)) out.push(`${persona}: discovered ${id} is listed as unlisted`);
  }
  for (const id of catalogBare(catalog, persona)) {
    if (!(id in discovered) && !unlisted.includes(id)) out.push(`${persona}: catalog ${id} is neither discovered nor unlisted`);
  }
  const have = filePersona?.models ?? {};
  for (const id of new Set([...Object.keys(have), ...Object.keys(discovered)])) {
    if (JSON.stringify(have[id] ?? null) !== JSON.stringify(discovered[id] ?? null)) {
      out.push(`${persona}: models drift on ${id} (file ${JSON.stringify(have[id] ?? null)}, discovered ${JSON.stringify(discovered[id] ?? null)})`);
    }
  }
  return out;
}

async function main() {
  const argv = process.argv.slice(2);
  if (argv.some((a) => a === "--help" || a === "-h")) {
    process.stdout.write(USAGE);
    return 0;
  }
  const rc = handleBuildFlags(argv, { path: import.meta.filename });
  if (rc !== null) return rc;
  const o = parseArgs(argv);
  const config = readJson(o.config);
  const catalog = readJson(o.catalog);
  const file = fs.existsSync(o.file) ? readJson(o.file) : { schema: SCHEMA, personas: {} };
  if (file.schema !== SCHEMA) die(`${o.file}: schema ${JSON.stringify(file.schema)} is not ${SCHEMA}`);
  const personas = codexProviders(config);
  if (personas.length === 0) die(`${o.config} names no codex sidecar provider`);
  const discovered = {};
  for (const p of personas) {
    const rows = await discover(p);
    const models = {};
    for (const r of rows) {
      const e = toEntry(r);
      if (e) models[r.id] = e;
      else process.stderr.write(`codex-models: ${p}: ${r.id} lists no requestable level; skipped\n`);
    }
    discovered[p] = sortObj(models);
  }
  if (o.mode === "write") {
    const out = { schema: SCHEMA, personas: {} };
    for (const p of [...new Set([...Object.keys(file.personas ?? {}), ...personas])].sort()) {
      const prev = file.personas?.[p] ?? {};
      const models = discovered[p] ?? prev.models ?? {};
      const unlisted = (prev.unlisted ?? []).filter((id) => {
        if (!(id in models)) return true;
        process.stderr.write(`codex-models: ${p}: ${id} is discovered now; dropped from unlisted\n`);
        return false;
      });
      out.personas[p] = { models, unlisted };
    }
    fs.writeFileSync(o.file, `${JSON.stringify(out, null, 2)}\n`);
    process.stdout.write(`codex-models: wrote ${o.file} (${personas.map((p) => `${p} ${Object.keys(discovered[p]).length}`).join(", ")})\n`);
    return 0;
  }
  const failures = personas.flatMap((p) => personaFailures(p, discovered[p], catalog, file.personas?.[p]));
  if (failures.length) {
    for (const f of failures) process.stderr.write(`codex-models: ${f}\n`);
    return 1;
  }
  process.stdout.write(`codex-models: ok (${personas.map((p) => `${p} ${Object.keys(discovered[p]).length}`).join(", ")})\n`);
  return 0;
}

if (import.meta.main) {
  main().then((rc) => process.exit(rc), (e) => die(e.message));
}
