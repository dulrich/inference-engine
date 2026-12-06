// install.sh, store-only (no switch, no legacy env file): stubbed fleet-env, systemctl and persona
// wrappers on PATH, a mkdtemp --home. Never touches the real home, units or store.
import test, { after } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

const INSTALL = path.join(import.meta.dirname, "..", "install.sh");
const DUMMY = "fixture-sidecar-key-not-a-secret";

// Every setup() root is removed once the file finishes (they used to leak into $TMPDIR, /dev/shm,
// on every run). A plain rmSync fits well inside bun's 5000 ms hook cap.
const ROOTS = [];
after(() => {
  for (const root of ROOTS) fs.rmSync(root, { recursive: true, force: true });
});

function setup({ projection = true, args = [], prepare, fleetEnvBin, noPersonas = false, noRun = false } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "sidecar-install-"));
  ROOTS.push(root);
  const bin = path.join(root, "bin");
  const home = path.join(root, "home");
  fs.mkdirSync(bin);
  fs.mkdirSync(home);
  const calls = path.join(root, "calls");
  const stub = (name, body) => {
    fs.writeFileSync(path.join(bin, name), `#!/usr/bin/env bash\n${body}\n`);
    fs.chmodSync(path.join(bin, name), 0o755);
  };
  for (const p of ["codex", "codex-a", "codex-b"]) stub(p, "exit 0");
  stub("systemctl", `echo "systemctl $*" >> "${calls}"`);
  stub("loginctl", `echo "loginctl $*" >> "${calls}"`);
  const proj = path.join(root, "xdg", "fleet-env", "codex-sidecar.env");
  if (projection) {
    fs.mkdirSync(path.dirname(proj), { recursive: true });
    fs.writeFileSync(proj, "", { mode: 0o600 });
  }
  stub("fleet-env", `echo "fleet-env $1 $2" >> "${calls}"
case "$1" in
  path) echo "${proj}" ;;
  run) shift 3; CODEX_SIDECAR_KEY=${DUMMY} exec "$@" ;;
  *) exit 2 ;;
esac`);
  if (prepare) prepare({ root, home });
  // A stub "binary" stands in for the release build (no cargo in tests) unless args pass one.
  const binArgs = args.includes("--rust-bin") ? [] : ["--rust-bin", rustStub(root, "v0")];
  const personaArgs = args.some((a) => a.startsWith("--personas")) || noPersonas ? [] : ["--personas", "codex-a,codex-b"];
  const run = () => spawnSync("bash", [INSTALL, "--home", home, ...binArgs, ...personaArgs, ...args], {
    encoding: "utf8",
    env: { PATH: `${bin}:${path.dirname(process.execPath)}:/usr/bin:/bin`, HOME: root, FLEET_ENV_BIN: fleetEnvBin ?? path.join(bin, "fleet-env") },
  });
  const r = noRun ? {} : run();
  const unit = path.join(home, ".config", "systemd", "user", "codex-sidecar@.service");
  return {
    ...r,
    root,
    home,
    run,
    readCalls: () => (fs.existsSync(calls) ? fs.readFileSync(calls, "utf8") : ""),
    unit: fs.existsSync(unit) ? fs.readFileSync(unit, "utf8") : "",
    legacyEnv: path.join(home, ".config", "codex-sidecar", "env"),
    calls: fs.existsSync(calls) ? fs.readFileSync(calls, "utf8") : "",
  };
}

test("store-only: projection EnvironmentFile + After/Requires, no legacy file, no key printed", () => {
  const r = setup();
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.unit, /^EnvironmentFile=%t\/fleet-env\/codex-sidecar\.env$/m);
  assert.match(r.unit, /^After=fleet-env-project\.service$/m);
  assert.match(r.unit, /^Requires=fleet-env-project\.service$/m);
  assert.ok(!fs.existsSync(r.legacyEnv), "no legacy env file is created");
  assert.ok(!fs.existsSync(path.dirname(r.legacyEnv)), "legacy config dir untouched");
  assert.ok(!(r.stdout + r.stderr).includes(DUMMY));
  assert.doesNotMatch(r.stdout, /Generated SIDECAR_KEY/);
  assert.match(r.calls, /fleet-env run sidecar-install/);
  assert.doesNotMatch(r.calls, /systemctl/, "test home never reloads systemd");
});

test("store-only: the projection missing fails closed", () => {
  const r = setup({ projection: false });
  assert.notEqual(r.status, 0);
  assert.match(r.stderr, /is missing; run fleet-env project/);
  assert.ok(!fs.existsSync(r.legacyEnv));
  assert.equal(r.unit, "", "no unit written");
  assert.ok(!fs.existsSync(path.join(r.home, ".config", "systemd", "user", "codex-sidecar@.service")), "no unit file");
  assert.ok(!fs.existsSync(path.join(r.home, ".local", "lib", "codex-sidecar", "codex-sidecar")), "no binary written");
  assert.deepEqual(fs.readdirSync(r.home), [], "nothing written under the install home");
});

test("store-only: a missing fleet-env binary fails closed, nothing written", () => {
  const r = setup({ fleetEnvBin: "/nonexistent/fleet-env" });
  assert.notEqual(r.status, 0);
  assert.match(r.stderr, /not found on PATH/);
  assert.equal(r.unit, "", "no unit written");
  assert.ok(!fs.existsSync(path.dirname(r.legacyEnv)), "no legacy config dir");
});

test("personas: default is stock codex; ReadWritePaths and SIDECAR_PERSONAS render from the list", () => {
  const d = setup({ noPersonas: true });
  assert.equal(d.status, 0, d.stderr);
  assert.match(d.unit, /^ReadWritePaths=%h\/\.codex %h\/\.local\/state\/codex-sidecar$/m);
  assert.match(d.unit, /^Environment=SIDECAR_PERSONAS=codex$/m);
  const two = setup({ args: ["--personas", "codex-a,codex-b"] });
  assert.equal(two.status, 0, two.stderr);
  assert.match(two.unit, /^ReadWritePaths=%h\/\.codex-a %h\/\.codex-b %h\/\.local\/state\/codex-sidecar$/m);
  assert.match(two.unit, /^Environment=SIDECAR_PERSONAS=codex-a,codex-b$/m);
  assert.doesNotMatch(two.unit, /@[A-Z_]+@/);
});

test("personas: invalid, duplicate and missing-wrapper personas fail loudly", () => {
  for (const bad of ["bob", "codex-", "codex-a,codex-a", "codex-a/../x", " , "]) {
    const r = setup({ args: ["--personas", bad] });
    assert.notEqual(r.status, 0, bad);
    assert.equal(r.unit, "", `no unit for ${bad}`);
  }
  const r = setup({ args: ["--personas", "codex-nowrapper"] });
  assert.notEqual(r.status, 0);
  assert.match(r.stderr, /persona wrapper 'codex-nowrapper' not found on PATH/);
});

test("--env-file: mode 0600 enforced, EnvironmentFile points at it, no fleet-env use or ordering", () => {
  let good, loose, nokey;
  const prep = ({ root }) => {
    good = path.join(root, "good.env"); fs.writeFileSync(good, "SIDECAR_KEY=" + DUMMY + "\n", { mode: 0o600 });
    loose = path.join(root, "loose.env"); fs.writeFileSync(loose, "SIDECAR_KEY=" + DUMMY + "\n"); fs.chmodSync(loose, 0o644);
    nokey = path.join(root, "nokey.env"); fs.writeFileSync(nokey, "OTHER=1\n", { mode: 0o600 });
  };
  const ok = setup({ prepare: prep, fleetEnvBin: "/nonexistent/fleet-env", args: [], noRun: true });
  const run = (file) => spawnSync("bash", [INSTALL, "--home", ok.home, "--personas", "codex-a", "--rust-bin", rustStub(ok.root, "e"), "--env-file", file], {
    encoding: "utf8",
    env: { PATH: `${path.join(ok.root, "bin")}:/usr/bin:/bin`, HOME: ok.root, FLEET_ENV_BIN: "/nonexistent/fleet-env" },
  });
  const r = run(good);
  assert.equal(r.status, 0, r.stderr);
  const unit = fs.readFileSync(path.join(ok.home, ".config", "systemd", "user", "codex-sidecar@.service"), "utf8");
  assert.ok(unit.split("\n").includes(`EnvironmentFile=${good}`));
  assert.doesNotMatch(unit, /^(After|Requires)=fleet-env/m);
  assert.ok(!(r.stdout + r.stderr).includes(DUMMY));
  const l = run(loose);
  assert.notEqual(l.status, 0);
  assert.match(l.stderr, /mode 0600/);
  assert.notEqual(run(nokey).status, 0);
  assert.notEqual(run("relative.env").status, 0);
  assert.notEqual(run(path.join(ok.root, "absent.env")).status, 0);
  assert.doesNotMatch(ok.readCalls(), /fleet-env/, "no fleet-env call across all runs");
});

// A stub "binary" stands in for the release build (no cargo in tests).
function rustStub(root, tag) {
  const p = path.join(root, `stub-${tag}`);
  fs.writeFileSync(p, `#!/bin/sh\n# ${tag}\nexit 0\n`);
  fs.chmodSync(p, 0o755);
  return p;
}

const esc = s => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
const genDirs = home => {
  const root = path.join(home, ".local", "lib", "codex-sidecar", "generations");
  return fs.existsSync(root) ? fs.readdirSync(root).sort() : [];
};
const pointer = (home, name) => fs.readFileSync(path.join(home, ".local", "lib", "codex-sidecar", name), "utf8").trim();

test("render: the generation template, sockets and hold unit; ExecStart is the generation's binary", () => {
  let stub;
  const r = setup({ prepare: ({ root }) => { stub = rustStub(root, "v1"); }, args: [] });
  // first run above installed the v0 stub; re-run with v1 against the same home
  const rr = spawnSync("bash", [INSTALL, "--home", r.home, "--rust-bin", stub], {
    encoding: "utf8",
    env: { PATH: `${path.join(r.root, "bin")}:/usr/bin:/bin`, HOME: r.root, FLEET_ENV_BIN: path.join(r.root, "bin", "fleet-env") },
  });
  assert.equal(rr.status, 0, rr.stderr);
  const units = path.join(r.home, ".config", "systemd", "user");
  const unit = fs.readFileSync(path.join(units, "codex-sidecar@.service"), "utf8");
  const lib = path.join(r.home, ".local", "lib", "codex-sidecar");
  assert.match(unit, new RegExp(`^ExecStart=${esc(lib)}/generations/%i/codex-sidecar$`, "m"));
  assert.match(unit, /^Type=notify$/m);
  assert.match(unit, /^Environment=SIDECAR_ACTIVATION=%i$/m);
  assert.match(unit, /^Sockets=codex-sidecar\.socket$/m, "generations no longer inherit the docker0 listener");
  assert.match(unit, new RegExp(`^Environment=PATH=${esc(path.join(r.root, "bin"))}:/usr/local/bin:/usr/bin:/bin$`, "m"));
  assert.doesNotMatch(unit, /\.nvm|node|@[A-Z_]+@/);
  assert.ok(!fs.existsSync(path.join(units, "codex-sidecar-docker0.socket")), "docker0 socket is not rendered");
  for (const u of ["codex-sidecar.socket", "codex-sidecar-hold.service"]) {
    assert.equal(fs.readFileSync(path.join(units, u), "utf8"), fs.readFileSync(path.join(import.meta.dirname, "..", u), "utf8"), u);
  }
  const cur = pointer(r.home, "current");
  assert.match(cur, /^\d{8}T\d{6}Z-[0-9a-f]{8}$/, "activation id: timestamp + random suffix");
  const gen = path.join(lib, "generations", cur);
  assert.equal(fs.statSync(path.join(gen, "codex-sidecar")).mode & 0o777, 0o755);
  assert.match(fs.readFileSync(path.join(gen, "codex-sidecar"), "utf8"), /# v1/);
  for (const f of ["preamble.txt", "thread-config.json"]) {
    assert.equal(fs.readFileSync(path.join(gen, f), "utf8"), fs.readFileSync(path.join(import.meta.dirname, "..", f), "utf8"), f);
  }
  assert.doesNotMatch(rr.stdout, /cargo build/);
  assert.doesNotMatch(r.readCalls(), /systemctl|loginctl/, "a test home never touches systemd");
});

test("generations: current + previous kept, older pruned; --rollback starts a new generation from the previous one", () => {
  let v1, v2, v3;
  const r = setup({ args: ["--rust-bin", "PLACEHOLDER"], prepare: ({ root }) => { v1 = rustStub(root, "v1"); v2 = rustStub(root, "v2"); v3 = rustStub(root, "v3"); } });
  assert.notEqual(r.status, 0, "placeholder path is rejected");
  assert.match(r.stderr, /--rust-bin is not an executable file/);
  const env = { PATH: `${path.join(r.root, "bin")}:/usr/bin:/bin`, HOME: r.root, FLEET_ENV_BIN: path.join(r.root, "bin", "fleet-env") };
  const ids = [];
  for (const b of [v1, v2, v3]) {
    const x = spawnSync("bash", [INSTALL, "--home", r.home, "--rust-bin", b], { encoding: "utf8", env });
    assert.equal(x.status, 0, x.stderr);
    ids.push(pointer(r.home, "current"));
  }
  assert.equal(new Set(ids).size, 3, "a new activation id per run, even for the same tree");
  assert.deepEqual(genDirs(r.home), [ids[1], ids[2]].sort(), "only current and previous are kept");
  assert.equal(pointer(r.home, "previous"), ids[1]);

  assert.notEqual(spawnSync("bash", [INSTALL, "--home", r.home, "--rollback", "--rust-bin", v1], { encoding: "utf8", env }).status, 0, "--rollback refuses --rust-bin");
  const rb = spawnSync("bash", [INSTALL, "--home", r.home, "--rollback"], { encoding: "utf8", env });
  assert.equal(rb.status, 0, rb.stderr);
  const now = pointer(r.home, "current");
  assert.ok(!ids.includes(now), "a rollback is a new generation");
  const lib = path.join(r.home, ".local", "lib", "codex-sidecar", "generations");
  assert.match(fs.readFileSync(path.join(lib, now, "codex-sidecar"), "utf8"), /# v2/, "the previous generation's binary");
  assert.equal(pointer(r.home, "previous"), ids[2]);
  assert.deepEqual(genDirs(r.home), [ids[2], now].sort());
  assert.ok(!fs.readdirSync(lib).some(n => n.startsWith(".")), "no temp dirs left behind");
});

test("a failed staging leaves no .new.* residue (trap) and no generation", () => {
  const r = setup({ noRun: true });
  // Executable but unreadable: the -x check passes, the copy into the staged directory fails.
  const bad = path.join(r.root, "unreadable-sidecar");
  fs.writeFileSync(bad, "#!/bin/sh\nexit 0\n", { mode: 0o111 });
  const out = spawnSync("bash", [INSTALL, "--home", r.home, "--rust-bin", bad, "--personas", "codex-a"], {
    encoding: "utf8",
    env: { PATH: `${path.join(r.root, "bin")}:/usr/bin:/bin`, HOME: r.root, FLEET_ENV_BIN: path.join(r.root, "bin", "fleet-env") },
  });
  assert.notEqual(out.status, 0, out.stdout);
  const lib = path.join(r.home, ".local", "lib", "codex-sidecar");
  assert.deepEqual(fs.readdirSync(path.join(lib, "generations")), []);
  assert.ok(!fs.existsSync(path.join(lib, "current")));
});

test("docker0: a test home deletes a leftover codex-sidecar-docker0.socket file and touches no systemd", () => {
  const units = (home) => path.join(home, ".config", "systemd", "user");
  const r = setup({
    prepare: ({ home }) => {
      fs.mkdirSync(units(home), { recursive: true });
      fs.writeFileSync(path.join(units(home), "codex-sidecar-docker0.socket"), "[Socket]\nListenStream=203.0.113.1:4877\n");
    },
  });
  assert.equal(r.status, 0, r.stderr);
  assert.ok(!fs.existsSync(path.join(units(r.home), "codex-sidecar-docker0.socket")));
  assert.match(r.stdout, /^docker0 .*codex-sidecar-docker0\.socket removed \(file only\)$/m);
  assert.doesNotMatch(r.readCalls(), /systemctl|loginctl/);
  // Absent file: not an error, no docker0 line.
  const again = r.run();
  assert.equal(again.status, 0, again.stderr);
  assert.doesNotMatch(again.stdout, /^docker0 /m);
});

test("docker0 (real home, stubbed systemd): kept while an old generation still runs, removed once none does; the loopback socket and hold unit are never restarted", () => {
  const OLD = "codex-sidecar@20261101T000000Z-00000000.service";
  const ACT = "20261118T000000Z-deadbeef";
  const live = (oldActive) => {
    const r = setup({ noRun: true });
    const units = path.join(r.root, ".config", "systemd", "user");
    fs.mkdirSync(units, { recursive: true });
    fs.writeFileSync(path.join(units, "codex-sidecar-docker0.socket"), "[Socket]\nListenStream=203.0.113.1:4877\n");
    fs.writeFileSync(path.join(r.root, "xdg", "fleet-env", "codex-sidecar.env"), `SIDECAR_KEY=${DUMMY}\n`, { mode: 0o600 });
    const bin = path.join(r.root, "bin");
    const calls = path.join(r.root, "calls");
    const stub = (name, body) => fs.writeFileSync(path.join(bin, name), `#!/usr/bin/env bash\n${body}\n`, { mode: 0o755 });
    stub("systemctl", `echo "systemctl $*" >> "${calls}"
shift
case "$1 $2" in
  "is-active --quiet")
    case "$3" in codex-sidecar.socket) exit 0 ;; ${OLD}) exit ${oldActive ? 0 : 1} ;; *) exit 1 ;; esac ;;
esac
case "$1" in
  list-units) echo "${OLD} loaded active running x" ;;
  show) case "$*" in *StatusText*) echo retiring ;; *LoadState*) echo loaded ;; esac ;;
esac
exit 0`);
    // curl records its argv and its stdin: the key must reach it on stdin (-H @-), never argv.
    stub("curl", `printf "%s\\n" "$*" >> "${r.root}/curl.argv"
cat >> "${r.root}/curl.stdin"
case "$*" in *http_code*) echo 200 ;; *) echo '{"status":"ok","activation":"${ACT}"}' ;; esac`);
    stub("date", `echo 20261118T000000Z`);
    stub("od", `echo " de ad be ef"`);
    stub("sleep", "exit 0");
    stub("loginctl", "echo yes");
    const out = spawnSync("bash", [INSTALL, "--home", r.root, "--rust-bin", rustStub(r.root, "v1"), "--personas", "codex-a,codex-b"], {
      encoding: "utf8",
      env: { PATH: `${bin}:/usr/bin:/bin`, HOME: r.root, FLEET_ENV_BIN: path.join(bin, "fleet-env"), SIDECAR_DOCKER0_WAIT_TRIES: "2" },
    });
    const read = (n) => (fs.existsSync(path.join(r.root, n)) ? fs.readFileSync(path.join(r.root, n), "utf8") : "");
    return { ...out, calls: r.readCalls(), curlArgv: read("curl.argv"), curlStdin: read("curl.stdin"), lib: path.join(r.root, ".local", "lib", "codex-sidecar"), file: path.join(units, "codex-sidecar-docker0.socket") };
  };
  for (const oldActive of [true, false]) {
    const r = live(oldActive);
    assert.equal(r.status, 0, r.stderr + r.stdout);
    assert.match(r.stdout, new RegExp(`verify  /healthz answered ok from activation ${ACT}`));
    assert.doesNotMatch(r.calls, /(restart|stop|reload-or-restart) codex-sidecar\.socket|(restart|stop) codex-sidecar-hold\.service/);
    assert.doesNotMatch(r.calls, /enable --now codex-sidecar\.socket codex-sidecar-docker0/);
    assert.match(r.curlArgv, /-H @-/);
    assert.ok(!r.curlArgv.includes(DUMMY), "the key is never on curl's argv");
    assert.match(r.curlStdin, new RegExp(`^authorization: Bearer ${DUMMY}$`, "m"));
    assert.deepEqual(fs.readdirSync(r.lib).sort(), ["current", "generations"], "no pointer temp residue");
    if (oldActive) {
      assert.ok(fs.existsSync(r.file), "kept while a generation that inherited it runs");
      assert.match(r.stdout, /^docker0 codex-sidecar-docker0\.socket kept: .*still running/m);
      assert.doesNotMatch(r.calls, /codex-sidecar-docker0\.socket/);
    } else {
      assert.ok(!fs.existsSync(r.file));
      assert.match(r.calls, /systemctl --user disable --now codex-sidecar-docker0\.socket\nsystemctl --user daemon-reload/);
      assert.match(r.stdout, /^docker0 codex-sidecar-docker0\.socket stopped, disabled and removed$/m);
    }
  }
});
