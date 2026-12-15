// Tests for router/install.sh in test-home mode (--home other than $HOME): files only, never
// systemctl, loginctl or curl. The node config, env file and binary are fixtures this test
// builds; no committed config or catalog content is asserted.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";

const INSTALL = path.join(import.meta.dirname, "..", "install.sh");

function fixture(t, { providers, envExtra = "", extra = {}, select = ["catalog", "utility", "policy"], codex = true } = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "router-install-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const cfg = path.join(dir, "node.gateway.config.json");
  fs.writeFileSync(cfg, JSON.stringify({ host: "0.0.0.0", port: 4813, ...extra, providers: providers ?? [
    { name: "local", type: "openai_chat_completions", apikey: "x", baseurl: "http://127.0.0.1:4811/v1" },
    { name: "hosted", type: "anthropic", baseurl: "https://api.example.com" },
    { name: "codex-a", type: "anthropic", apiKeyEnv: "K", baseurl: "http://127.0.0.1:4877/codex-a" },
    { name: "loop", type: "anthropic", baseurl: "http://127.0.0.1:9999" },
  ] }));
  // Fixture catalog and utility files, selected through the env file (`select`), so a successful
  // install never depends on router/catalog/ defaults (catalog.json is stripped from the public tree).
  let selectors = "";
  for (const kind of select) {
    const file = path.join(dir, `node.${kind}.json`);
    fs.writeFileSync(file, JSON.stringify({ schema: `model-${kind}-v1`, providers: {} }));
    selectors += `INFERENCE_ROUTER_${kind.toUpperCase()}_FILE=${file}\n`;
  }
  // The optional codex model file, likewise selected (the router/catalog default may exist).
  const codexFile = path.join(dir, "node.codex-models.json");
  if (codex) {
    fs.writeFileSync(codexFile, JSON.stringify({ schema: "codex-models-v1", personas: {} }));
    selectors += `INFERENCE_ROUTER_CODEX_MODELS_FILE=${codexFile}\n`;
  }
  const env = path.join(dir, "inference-router.env");
  fs.writeFileSync(env, `INFERENCE_ROUTER_GATEWAY_KEY=gk\nINFERENCE_ROUTER_CONFIG_FILE=${cfg}\n${selectors}${envExtra}`);
  // The stub binary records its argv (one line per invocation) so the staged check is observable.
  const argv = path.join(dir, "argv.log");
  const bin = path.join(dir, "stub-router");
  fs.writeFileSync(bin, stubBinary(argv, false), { mode: 0o755 });
  const home = path.join(dir, "home");
  return { dir, env, bin, home, argv, cfg, catalog: path.join(dir, "node.catalog.json"), utility: path.join(dir, "node.utility.json"), policy: path.join(dir, "node.policy.json"), codex: codexFile };
}

function stubBinary(argv, rejectCheck) {
  return `#!/bin/sh\nprintf '%s\\n' "$*" >> '${argv}'\n` +
    (rejectCheck ? `case "$1" in --check-config) echo 'config: first line' >&2; echo 'catalog: provider x is unknown' >&2; exit 1 ;; esac\n` : "") +
    "exit 0\n";
}

function run(args) {
  // HOME stays the caller's: --home differs from it, so the installer runs in test mode.
  const r = spawnSync(INSTALL, args, { encoding: "utf8", env: { ...process.env, PATH: "/usr/bin:/bin" } });
  return { code: r.status, out: r.stdout, err: r.stderr };
}

const lib = home => path.join(home, ".local/lib/inference-router");
const units = home => path.join(home, ".config/systemd/user");
const current = home => fs.readFileSync(path.join(lib(home), "current"), "utf8").trim();
const genFile = (home, id, name) => path.join(lib(home), "generations", id, name);
const libEntries = home => fs.readdirSync(lib(home)).sort();
const genEntries = home => fs.readdirSync(path.join(lib(home), "generations")).sort();

test("the generation config is a byte copy of the committed config; units and selection are written", t => {
  const f = fixture(t);
  // Odd formatting survives: the generation gets the file's bytes, never a re-encoding.
  const raw = `{"host":"0.0.0.0",   "port":4813,\n  "providers":[{"name":"loop","type":"anthropic","baseurl":"http://127.0.0.1:9999"}]}\n`;
  fs.writeFileSync(f.cfg, raw);
  const r = run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]);
  assert.equal(r.code, 0, r.err);
  const cur = current(f.home);
  assert.match(cur, /^\d{8}T\d{6}Z-[0-9a-f]{8}$/);
  assert.equal(fs.readFileSync(genFile(f.home, cur, "gateway.config.json"), "utf8"), raw);
  assert.equal(fs.readFileSync(genFile(f.home, cur, "selection"), "utf8"), `catalog=${f.catalog}\nutility=${f.utility}\npolicy=${f.policy}\n`);
  assert.equal(fs.statSync(genFile(f.home, cur, "selection")).mode & 0o777, 0o644);
  const unit = fs.readFileSync(path.join(units(f.home), "inference-router@.service"), "utf8");
  assert.match(unit, /^Sockets=inference-router\.socket$/m);
  assert.match(unit, new RegExp(`^EnvironmentFile=${f.env}$`, "m"));
  assert.doesNotMatch(unit, /@[A-Z_]+@/);
  assert.ok(fs.existsSync(path.join(units(f.home), "inference-router.socket")));
  assert.ok(!fs.existsSync(path.join(units(f.home), "inference-router-wg.socket")));
  assert.match(r.out, /systemd skipped/);
  assert.deepEqual(libEntries(f.home), ["current", "generations"], "no pointer temp residue");
});

test("container-only provider hosts are refused and nothing is written", t => {
  for (const baseurl of ["http://host.docker.internal:4877/codex-a", "http://inference-engine-llama:4806/v1", "http://some-compose-service:8080/v1"]) {
    const f = fixture(t, { providers: [{ name: "x", type: "anthropic", baseurl }] });
    const r = run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]);
    assert.equal(r.code, 1, baseurl);
    assert.match(r.err, /provider x: container-only upstream host .* commit the loopback host/);
    assert.ok(!fs.existsSync(path.join(lib(f.home), "current")));
    assert.deepEqual(genEntries(f.home), [], "no generation and no .new.* residue");
    assert.ok(!fs.existsSync(units(f.home)));
    const pre = run(["--preflight", "--home", f.home, "--env-file", f.env]);
    assert.equal(pre.code, 1);
  }
});

test("a forward install runs the staged --check-config on the staged config, catalog and utility", t => {
  const f = fixture(t);
  const r = run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]);
  assert.equal(r.code, 0, r.err);
  const cur = current(f.home);
  const staged = fs.readFileSync(f.argv, "utf8").trim().split("\n");
  assert.equal(staged.length, 1);
  assert.match(staged[0], new RegExp(
    `^--check-config --config ${lib(f.home)}/generations/\\.new\\.[A-Za-z0-9]+/gateway\\.config\\.json --catalog ${f.catalog} --utility ${f.utility} --policy ${f.policy} --codex-models ${f.codex}$`));
  assert.match(r.out, /^check {3}--check-config passed \(config, catalog, utility, policy, codex-models\)$/m);
  assert.ok(fs.existsSync(genFile(f.home, cur, "inference-router")));
});

test("a failed staged check fails the install with its reason and changes nothing", t => {
  const f = fixture(t);
  assert.equal(run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]).code, 0);
  assert.equal(run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]).code, 0);
  const before = { cur: current(f.home), prev: fs.readFileSync(path.join(lib(f.home), "previous"), "utf8"), gens: genEntries(f.home) };
  const unitBefore = fs.readFileSync(path.join(units(f.home), "inference-router@.service"), "utf8");
  const bad = path.join(f.dir, "stub-reject");
  fs.writeFileSync(bad, stubBinary(f.argv, true), { mode: 0o755 });
  const r = run(["--home", f.home, "--env-file", f.env, "--rust-bin", bad]);
  assert.equal(r.code, 1);
  assert.match(r.err, /staged check failed: catalog: provider x is unknown$/m);
  assert.equal(current(f.home), before.cur);
  assert.equal(fs.readFileSync(path.join(lib(f.home), "previous"), "utf8"), before.prev);
  assert.deepEqual(genEntries(f.home), before.gens, "no new generation, no .new.* residue");
  assert.equal(fs.readFileSync(path.join(units(f.home), "inference-router@.service"), "utf8"), unitBefore);
  assert.deepEqual(libEntries(f.home), ["current", "generations", "previous"]);
});

test("rollback skips the staged check and completes with a previous binary that rejects it; selection is the current one", t => {
  const f = fixture(t);
  assert.equal(run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]).code, 0);
  assert.equal(run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]).code, 0);
  const prev = fs.readFileSync(path.join(lib(f.home), "previous"), "utf8").trim();
  const was = current(f.home);
  fs.writeFileSync(genFile(f.home, prev, "inference-router"), stubBinary(f.argv, true), { mode: 0o755 });
  // A different selection now: the rollback generation records what the unit points at.
  const cat2 = path.join(f.dir, "other.catalog.json");
  fs.writeFileSync(cat2, "{}");
  fs.appendFileSync(f.env, `INFERENCE_ROUTER_CATALOG_FILE=${cat2}\n`);
  const calls = fs.readFileSync(f.argv, "utf8");
  const rb = run(["--rollback", "--home", f.home, "--env-file", f.env]);
  assert.equal(rb.code, 0, rb.err);
  assert.match(rb.out, /^check {3}skipped: rollback/m);
  assert.equal(fs.readFileSync(f.argv, "utf8"), calls, "no --check-config on rollback");
  const now = current(f.home);
  assert.equal(fs.readFileSync(genFile(f.home, now, "selection"), "utf8"), `catalog=${cat2}\nutility=${f.utility}\npolicy=${f.policy}\n`);
  assert.equal(fs.readFileSync(path.join(lib(f.home), "previous"), "utf8").trim(), was, "previous = the generation that was current");
  assert.deepEqual(libEntries(f.home), ["current", "generations", "previous"], "no pointer temp residue");
});


test("the WireGuard socket is opt-in and refuses a wildcard address", t => {
  const f = fixture(t, { envExtra: "INFERENCE_ROUTER_WG_BIND_ADDRESS=192.0.2.1\nWG_BIND_ADDRESS=198.51.100.9\n" });
  const r = run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]);
  assert.equal(r.code, 0, r.err);
  const sock = fs.readFileSync(path.join(units(f.home), "inference-router-wg.socket"), "utf8");
  assert.match(sock, /^ListenStream=192\.0\.2\.1:4813$/m);
  assert.match(sock, /^FreeBind=yes$/m);
  assert.match(fs.readFileSync(path.join(units(f.home), "inference-router@.service"), "utf8"),
    /^Sockets=inference-router\.socket inference-router-wg\.socket$/m);
  for (const wild of ["0.0.0.0", "::", "*", ""]) {
    const g = fixture(t, { envExtra: `INFERENCE_ROUTER_WG_BIND_ADDRESS=${wild}\n` });
    const w = run(["--home", g.home, "--env-file", g.env, "--rust-bin", g.bin]);
    assert.equal(w.code, 1, `wildcard ${JSON.stringify(wild)} refused`);
    assert.match(w.err, /wildcard or empty address/);
  }
});

test("the bridge socket is opt-in, removed when the env drops it, and required by a bridge client", t => {
  const bridgeEnv = "INFERENCE_ROUTER_BRIDGE_BIND_ADDRESS=198.51.100.1\n";
  const f = fixture(t, { envExtra: bridgeEnv });
  const r = run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]);
  assert.equal(r.code, 0, r.err);
  const sockPath = path.join(units(f.home), "inference-router-bridge.socket");
  const sock = fs.readFileSync(sockPath, "utf8");
  assert.match(sock, /^ListenStream=198\.51\.100\.1:4813$/m);
  assert.match(sock, /^FreeBind=yes$/m);
  assert.match(fs.readFileSync(path.join(units(f.home), "inference-router@.service"), "utf8"),
    /^Sockets=inference-router\.socket inference-router-bridge\.socket$/m);
  assert.equal(fs.readFileSync(genFile(f.home, current(f.home), "capabilities"), "utf8"), "bridge-admission\nserving-policy\n");
  // Opt-out: the env no longer carries the address → the rendered socket is removed.
  fs.writeFileSync(f.env, fs.readFileSync(f.env, "utf8").replace(bridgeEnv, ""));
  const o = run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]);
  assert.equal(o.code, 0, o.err);
  assert.match(o.out, /inference-router-bridge\.socket \(removed/);
  assert.ok(!fs.existsSync(sockPath));
  // A client listed on "bridge" with no bridge address is refused before anything is written.
  const g = fixture(t, { extra: { clients: [{ name: "owui", keyEnv: "K_OWUI", listeners: ["bridge"] }] } });
  const w = run(["--home", g.home, "--env-file", g.env, "--rust-bin", g.bin]);
  assert.equal(w.code, 1);
  assert.match(w.err, /client on the bridge listener .* no INFERENCE_ROUTER_BRIDGE_BIND_ADDRESS/);
  assert.ok(!fs.existsSync(lib(g.home)) || genEntries(g.home).length === 0);
  for (const wild of ["0.0.0.0", "::", ""]) {
    const h = fixture(t, { envExtra: `INFERENCE_ROUTER_BRIDGE_BIND_ADDRESS=${wild}\n` });
    assert.match(run(["--home", h.home, "--env-file", h.env, "--rust-bin", h.bin]).err, /wildcard or empty address/);
  }
});

test("--rollback to a generation that predates bridge admission withholds the bridge socket, keeps loopback and WG", t => {
  const f = fixture(t, { envExtra: "INFERENCE_ROUTER_WG_BIND_ADDRESS=192.0.2.1\nINFERENCE_ROUTER_BRIDGE_BIND_ADDRESS=198.51.100.1\n" });
  assert.equal(run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]).code, 0);
  assert.equal(run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]).code, 0);
  const sockPath = path.join(units(f.home), "inference-router-bridge.socket");
  assert.ok(fs.existsSync(sockPath));
  // The previous generation as an older build would have left it: no capability marker.
  const prev = fs.readFileSync(path.join(lib(f.home), "previous"), "utf8").trim();
  fs.rmSync(genFile(f.home, prev, "capabilities"));
  const rb = run(["--rollback", "--home", f.home, "--env-file", f.env]);
  assert.equal(rb.code, 0, rb.err);
  assert.match(rb.out, /^bridge {2}withheld: the rollback generation predates bridge admission$/m);
  assert.ok(!fs.existsSync(sockPath), "bridge socket removed");
  assert.match(fs.readFileSync(path.join(units(f.home), "inference-router@.service"), "utf8"),
    /^Sockets=inference-router\.socket inference-router-wg\.socket$/m);
  assert.ok(fs.existsSync(path.join(units(f.home), "inference-router.socket")));
  assert.ok(fs.existsSync(path.join(units(f.home), "inference-router-wg.socket")));
  // Rolling back again (to the capable build) renders it again.
  const back = run(["--rollback", "--home", f.home, "--env-file", f.env]);
  assert.equal(back.code, 0, back.err);
  assert.ok(fs.existsSync(sockPath), "capable generation gets the bridge socket back");
});

test("--preflight prints the topology and writes nothing; a missing env file is an error", t => {
  const f = fixture(t);
  const r = run(["--preflight", "--home", f.home, "--env-file", f.env]);
  assert.equal(r.code, 0, r.err);
  assert.match(r.out, /^listen {2}127\.0\.0\.1:4813$/m);
  assert.match(r.out, /^upstream local http:\/\/127\.0\.0\.1:4811\/v1$/m);
  assert.ok(!fs.existsSync(f.home), "preflight wrote nothing");
  const m = run(["--preflight", "--home", f.home, "--env-file", path.join(f.dir, "absent.env")]);
  assert.equal(m.code, 1);
  assert.match(m.err, /env file is missing/);
});

test("generations: current/previous pointers, prune keeps two, --rollback reuses the previous directory", t => {
  const f = fixture(t);
  const ids = [];
  for (let i = 0; i < 3; i++) {
    assert.equal(run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]).code, 0);
    ids.push(fs.readFileSync(path.join(lib(f.home), "current"), "utf8").trim());
  }
  assert.equal(new Set(ids).size, 3, "a fresh activation id per run");
  assert.deepEqual(fs.readdirSync(path.join(lib(f.home), "generations")).sort(), ids.slice(1).sort());
  assert.equal(fs.readFileSync(path.join(lib(f.home), "previous"), "utf8").trim(), ids[1]);
  const prevCfg = fs.readFileSync(path.join(lib(f.home), "generations", ids[1], "gateway.config.json"), "utf8");
  const rb = run(["--rollback", "--home", f.home, "--env-file", f.env]);
  assert.equal(rb.code, 0, rb.err);
  assert.match(rb.out, new RegExp(`rollback to generation ${ids[1]}`));
  const now = fs.readFileSync(path.join(lib(f.home), "current"), "utf8").trim();
  assert.ok(!ids.includes(now), "rollback is a new generation");
  assert.equal(
    fs.readFileSync(path.join(lib(f.home), "generations", now, "gateway.config.json"), "utf8"),
    prevCfg);
  assert.equal(fs.readFileSync(path.join(lib(f.home), "previous"), "utf8").trim(), ids[2]);
});

test("a policy generation selects policy= and GATEWAY_POLICY_PATH; a pre-policy rollback generation gets neither", t => {
  const f = fixture(t);
  const unitOf = () => fs.readFileSync(path.join(units(f.home), "inference-router@.service"), "utf8");
  for (let i = 0; i < 2; i++) assert.equal(run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]).code, 0);
  const cur = current(f.home);
  assert.match(fs.readFileSync(genFile(f.home, cur, "capabilities"), "utf8"), /^serving-policy$/m);
  assert.match(fs.readFileSync(genFile(f.home, cur, "selection"), "utf8"), new RegExp(`^policy=${f.policy}$`, "m"));
  assert.match(unitOf(), new RegExp(`^Environment=GATEWAY_POLICY_PATH=${f.policy}$`, "m"));
  // The previous generation as a pre-policy build left it: bridge admission only.
  const prev = fs.readFileSync(path.join(lib(f.home), "previous"), "utf8").trim();
  fs.writeFileSync(genFile(f.home, prev, "capabilities"), "bridge-admission\n");
  const rb = run(["--rollback", "--home", f.home, "--env-file", f.env]);
  assert.equal(rb.code, 0, rb.err);
  const now = current(f.home);
  assert.equal(fs.readFileSync(genFile(f.home, now, "capabilities"), "utf8"), "bridge-admission\n");
  assert.equal(fs.readFileSync(genFile(f.home, now, "selection"), "utf8"), `catalog=${f.catalog}\nutility=${f.utility}\n`);
  assert.match(unitOf(), /^Environment=GATEWAY_POLICY_PATH=$/m);
  assert.match(rb.out, /^policy {2}none \(the generation predates the serving policy\)$/m);
  // Rolling back again (to the policy build) selects it again.
  const back = run(["--rollback", "--home", f.home, "--env-file", f.env]);
  assert.equal(back.code, 0, back.err);
  assert.match(fs.readFileSync(genFile(f.home, current(f.home), "selection"), "utf8"), /^policy=/m);
  assert.match(unitOf(), new RegExp(`^Environment=GATEWAY_POLICY_PATH=${f.policy}$`, "m"));
});

test("catalog and utility files: per-node selectors, else the router/catalog defaults; rollback keeps them", t => {
  const unitOf = home => fs.readFileSync(path.join(units(home), "inference-router@.service"), "utf8");
  // Default selection, one file kind at a time (the other selected by fixture): the unselected
  // kind resolves to its router/catalog/ default. The default file is operator data that may be
  // absent (catalog.json is stripped from the public tree), so the selection is proven either by
  // the preflight line naming the default path or by the not-found error naming that same path.
  const catalogDir = path.join(import.meta.dirname, "..", "catalog");
  for (const [kind, other] of [["catalog", "utility"], ["utility", "catalog"]]) {
    const def = fixture(t, { select: [other] });
    const want = path.join(catalogDir, `${kind}.json`);
    const pre = run(["--preflight", "--home", def.home, "--env-file", def.env]);
    if (pre.code === 0) assert.match(pre.out, new RegExp(`^${kind} +${want}$`, "m"));
    else assert.match(pre.err, new RegExp(`INFERENCE_ROUTER_${kind.toUpperCase()}_FILE file not found: ${want}$`, "m"));
    assert.equal(pre.code === 0, fs.existsSync(want), pre.err);
  }
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "router-install-node-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const [cat, util] = ["node.catalog.json", "node.utility.json"].map(n => path.join(dir, n));
  fs.writeFileSync(cat, "{}");
  fs.writeFileSync(util, "{}");
  const f = fixture(t, { envExtra: `INFERENCE_ROUTER_CATALOG_FILE=${cat}\nINFERENCE_ROUTER_UTILITY_FILE=${util}\n` });
  const pre = run(["--preflight", "--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]);
  assert.equal(pre.code, 0, pre.err);
  assert.match(pre.out, new RegExp(`^catalog ${cat}$`, "m"));
  assert.match(pre.out, new RegExp(`^utility ${util}$`, "m"));
  for (let i = 0; i < 2; i++) assert.equal(run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]).code, 0);
  assert.match(unitOf(f.home), new RegExp(`^Environment=GATEWAY_CATALOG_PATH=${cat}$`, "m"));
  assert.match(unitOf(f.home), new RegExp(`^Environment=GATEWAY_UTILITY_PATH=${util}$`, "m"));
  // A rollback generation runs the same unit template, so it reads the same node files.
  const rb = run(["--rollback", "--home", f.home, "--env-file", f.env]);
  assert.equal(rb.code, 0, rb.err);
  assert.match(unitOf(f.home), new RegExp(`^Environment=GATEWAY_UTILITY_PATH=${util}$`, "m"));
  const g = fixture(t, { envExtra: `INFERENCE_ROUTER_UTILITY_FILE=${path.join(dir, "missing.json")}\n` });
  const bad = run(["--home", g.home, "--env-file", g.env, "--rust-bin", g.bin]);
  assert.equal(bad.code, 1);
  assert.match(bad.err, /INFERENCE_ROUTER_UTILITY_FILE file not found/);
  assert.ok(!fs.existsSync(path.join(lib(g.home), "current")));
});

test("federation keys are copied unchanged, a peer baseurl is never checked, preflight names node and peers", t => {
  const extra = {
    nodeName: "node-a",
    peerConcurrencyCap: 2,
    localKeyOffLoopback: false,
    peers: [
      { name: "node-b", baseurl: "http://192.0.2.2:4813", outboundKeyEnv: "OUT_B", inboundKeyEnv: "IN_B" },
      { name: "node-c", baseurl: "http://127.0.0.2:4813", outboundKeyEnv: "OUT_C", inboundKeyEnv: "IN_C", allowProviders: ["codex-a"] },
    ],
  };
  const f = fixture(t, { extra });
  const pre = run(["--preflight", "--home", f.home, "--env-file", f.env]);
  assert.equal(pre.code, 0, pre.err);
  assert.match(pre.out, /^node node-a$/m);
  assert.match(pre.out, /^peer node-b$/m);
  assert.match(pre.out, /^peer node-c allow=codex-a$/m);
  const r = run(["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin]);
  assert.equal(r.code, 0, r.err);
  assert.match(r.out, /^render {2}node node-a$/m);
  const cur = fs.readFileSync(path.join(lib(f.home), "current"), "utf8").trim();
  const cfg = JSON.parse(fs.readFileSync(path.join(lib(f.home), "generations", cur, "gateway.config.json"), "utf8"));
  assert.deepEqual({ nodeName: cfg.nodeName, peerConcurrencyCap: cfg.peerConcurrencyCap, localKeyOffLoopback: cfg.localKeyOffLoopback, peers: cfg.peers },
    { nodeName: extra.nodeName, peerConcurrencyCap: extra.peerConcurrencyCap, localKeyOffLoopback: extra.localKeyOffLoopback, peers: extra.peers });
  assert.equal(cfg.providers[0].baseurl, "http://127.0.0.1:4811/v1", "providers are copied unchanged");
  // A container-only provider host is still refused when peers are configured.
  const g = fixture(t, { extra, providers: [{ name: "x", type: "anthropic", baseurl: "http://some-compose-service:8080/v1" }] });
  const bad = run(["--home", g.home, "--env-file", g.env, "--rust-bin", g.bin]);
  assert.equal(bad.code, 1);
  assert.match(bad.err, /container-only upstream host some-compose-service/);
});

// A copy of the installer tree (router/ top-level files + scripts/lib) whose router/catalog/ has
// no codex-models.json, so the absent-default path is exercised whatever the checkout carries.
function installerCopy(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "router-install-tree-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const src = path.join(import.meta.dirname, "..", "..");
  for (const sub of ["router", "scripts/lib"]) {
    fs.mkdirSync(path.join(root, sub), { recursive: true });
    for (const e of fs.readdirSync(path.join(src, sub), { withFileTypes: true })) {
      if (e.isFile()) fs.copyFileSync(path.join(src, sub, e.name), path.join(root, sub, e.name));
    }
  }
  fs.chmodSync(path.join(root, "router", "install.sh"), 0o755);
  fs.mkdirSync(path.join(root, "router", "catalog"));
  return path.join(root, "router", "install.sh");
}

test("codex model file: absent default renders an empty GATEWAY_CODEX_MODELS_PATH; a named missing file refuses", t => {
  const unitOf = home => fs.readFileSync(path.join(units(home), "inference-router@.service"), "utf8");
  const install = installerCopy(t);
  const f = fixture(t, { codex: false });
  const r = spawnSync(install, ["--home", f.home, "--env-file", f.env, "--rust-bin", f.bin], { encoding: "utf8", env: { ...process.env, PATH: "/usr/bin:/bin" } });
  assert.equal(r.status, 0, r.stderr);
  assert.match(unitOf(f.home), /^Environment=GATEWAY_CODEX_MODELS_PATH=$/m);
  assert.match(r.stdout, /^codex-models none/m);
  assert.match(fs.readFileSync(f.argv, "utf8"), / --codex-models $/m);
  // No selection line for it: the generation-selection parser knows only catalog/utility/policy.
  assert.doesNotMatch(fs.readFileSync(genFile(f.home, current(f.home), "selection"), "utf8"), /codex/);
  // Present default: selected.
  const def = path.join(path.dirname(install), "catalog", "codex-models.json");
  fs.writeFileSync(def, "{}");
  const d = fixture(t, { codex: false });
  const rd = spawnSync(install, ["--home", d.home, "--env-file", d.env, "--rust-bin", d.bin], { encoding: "utf8", env: { ...process.env, PATH: "/usr/bin:/bin" } });
  assert.equal(rd.status, 0, rd.stderr);
  assert.match(unitOf(d.home), new RegExp(`^Environment=GATEWAY_CODEX_MODELS_PATH=${def}$`, "m"));
  // Explicitly named and selected.
  const s = fixture(t);
  assert.equal(run(["--home", s.home, "--env-file", s.env, "--rust-bin", s.bin]).code, 0);
  assert.match(unitOf(s.home), new RegExp(`^Environment=GATEWAY_CODEX_MODELS_PATH=${s.codex}$`, "m"));
  // Explicitly named but missing: refused, nothing written.
  const g = fixture(t, { codex: false, envExtra: `INFERENCE_ROUTER_CODEX_MODELS_FILE=${path.join(f.dir, "missing.json")}\n` });
  const bad = run(["--home", g.home, "--env-file", g.env, "--rust-bin", g.bin]);
  assert.equal(bad.code, 1);
  assert.match(bad.err, /INFERENCE_ROUTER_CODEX_MODELS_FILE file not found or unreadable: .*missing\.json$/m);
  assert.ok(!fs.existsSync(path.join(lib(g.home), "current")));
});
