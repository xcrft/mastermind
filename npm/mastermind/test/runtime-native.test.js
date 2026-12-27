import assert from "node:assert/strict";
import { execFile, execFileSync, spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { promisify } from "node:util";

const exec = promisify(execFile);
const SOURCE = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const RUNTIME = pathToFileURL(path.join(SOURCE, "bin", "runtime.js")).href;
const NATIVE = process.env.MMCG_TEST_BINARY;
const LIMIT = 4 * 1024 * 1024;

function npmCli() {
  const candidates = [
    process.env.npm_execpath,
    path.join(path.dirname(process.execPath), "node_modules/npm/bin/npm-cli.js"),
    path.resolve(path.dirname(process.execPath), "../lib/node_modules/npm/bin/npm-cli.js"),
  ];
  const found = candidates.find((candidate) => candidate && path.isAbsolute(candidate)
    && fs.existsSync(candidate) && path.basename(fs.realpathSync(candidate)) === "npm-cli.js");
  assert.ok(found, "a real npm-cli.js must accompany Node or be supplied by npm_execpath");
  return fs.realpathSync(found);
}

function platformPackage() {
  if (process.platform === "win32") return `win32-${process.arch}-msvc`;
  if (process.platform === "darwin") return `darwin-${process.arch}`;
  assert.equal(process.platform, "linux");
  const libc = process.report.getReport().header.glibcVersionRuntime ? "gnu" : "musl";
  return `linux-${process.arch}-${libc}`;
}

function stopTree(child) {
  if (child.exitCode !== null || child.signalCode !== null) return;
  if (process.platform === "win32") {
    spawnSync("taskkill", ["/pid", String(child.pid), "/T", "/F"], { timeout: 5000, windowsHide: true });
  } else {
    try { process.kill(-child.pid, "SIGKILL"); }
    catch (error) { if (error.code !== "ESRCH") throw error; }
  }
}

function run(command, args, { signal, ...options }) {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, {
      ...options, stdio: ["ignore", "pipe", "pipe"], windowsHide: true,
      detached: process.platform !== "win32",
    });
    let stdout = "";
    let stderr = "";
    let failure;
    const cancel = () => {
      failure = new Error(`${path.basename(command)} was cancelled`);
      stopTree(child);
    };
    signal.addEventListener("abort", cancel, { once: true });
    const timeout = setTimeout(() => {
      failure = new Error(`${path.basename(command)} timed out`);
      stopTree(child);
    }, 90_000);
    const append = (current, value) => {
      if (current.length + value.length > LIMIT) {
        failure = new Error(`${path.basename(command)} output exceeded limit`);
        stopTree(child);
        return current;
      }
      return current + value;
    };
    child.stdout.setEncoding("utf8").on("data", (value) => { stdout = append(stdout, value); });
    child.stderr.setEncoding("utf8").on("data", (value) => { stderr = append(stderr, value); });
    child.on("error", (error) => { failure = error; });
    child.on("close", (code, exitSignal) => {
      clearTimeout(timeout);
      signal.removeEventListener("abort", cancel);
      if (failure) reject(failure);
      else if (code !== 0) reject(new Error(`${path.basename(command)} exited ${code ?? exitSignal}\n${stdout}\n${stderr}`));
      else resolve({ stdout, stderr });
    });
  });
}

async function executablePaths(sessions) {
  if (process.platform !== "win32") {
    return Promise.all(sessions.map(({ child }) => unixExecutableFor(child)));
  }
  // Windows PowerShell's CIM query can stall on ARM64. PowerShell 7 exposes the parent directly.
  const parents = sessions.map(({ child }) => child.pid).join(",");
  const query = `Get-Process -Name mmcg -ErrorAction Stop | ForEach-Object {
    $parentId = $_.Parent.Id
    if ($parentId -in @(${parents})) {
      [pscustomobject]@{ ParentProcessId = $parentId; ExecutablePath = $_.Path }
    }
  } | ConvertTo-Json -Compress`;
  const stdout = execFileSync("pwsh.exe", ["-NoProfile", "-NonInteractive", "-Command", query], {
    encoding: "utf8", stdio: ["ignore", "pipe", "pipe"], timeout: 15_000, maxBuffer: LIMIT, windowsHide: true,
  });
  const processes = stdout.trim() ? [JSON.parse(stdout)].flat() : [];
  return sessions.map(({ child }) => {
    const native = processes.filter((p) => p.ParentProcessId === child.pid && /[\\/]mmcg\.exe$/i.test(p.ExecutablePath));
    assert.equal(native.length, 1, `expected one native child of ${child.pid}: ${stdout}`);
    return native[0].ExecutablePath;
  });
}

async function linuxChildPids(pid) {
  try {
    return fs.readFileSync(`/proc/${pid}/task/${pid}/children`, "utf8").trim();
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
    const { stdout } = await exec("ps", ["--ppid", String(pid), "-o", "pid="], { timeout: 15_000, maxBuffer: LIMIT });
    return stdout.trim();
  }
}

async function unixExecutableFor(child) {
  if (process.platform === "linux") {
    const children = await linuxChildPids(child.pid);
    const paths = children ? children.split(/\s+/).map((pid) => fs.readlinkSync(`/proc/${pid}/exe`)) : [];
    const native = paths.filter((value) => path.basename(value) === "mmcg");
    assert.equal(native.length, 1, `expected one native mmcg child of ${child.pid}: ${paths}`);
    return native[0];
  }
  const { stdout } = await exec("ps", ["-ax", "-o", "pid=,ppid=,comm="], { timeout: 15_000, maxBuffer: LIMIT });
  const children = stdout.split("\n").map((line) => line.match(/^\s*(\d+)\s+(\d+)\s+(.+)$/))
    .filter((match) => match && Number(match[2]) === child.pid && /\/mmcg$/.test(match[3]));
  assert.equal(children.length, 1, `expected one native mmcg child of ${child.pid}`);
  return children[0][3];
}

function session(cleanup, launcher, root, env, direct = false) {
  const child = spawn(direct ? launcher : process.execPath, direct ? ["serve", "--root", root] : [launcher, "serve", "--root", root], {
    cwd: root, env, stdio: ["pipe", "pipe", "pipe"], windowsHide: true,
    detached: process.platform !== "win32",
  });
  let id = 0;
  let stderr = "";
  let stdoutBytes = 0;
  let failure;
  const pending = new Map();
  const lines = readline.createInterface({ input: child.stdout });
  const fail = (error) => {
    failure = error;
    for (const request of pending.values()) request.reject(error);
    pending.clear();
  };
  child.stdout.on("data", (value) => {
    stdoutBytes += value.length;
    if (stdoutBytes > LIMIT) { fail(new Error("native stdout exceeded limit")); stopTree(child); }
  });
  child.stderr.setEncoding("utf8").on("data", (value) => {
    stderr += value;
    if (stderr.length > LIMIT) { fail(new Error("native stderr exceeded limit")); stopTree(child); }
  });
  child.on("error", fail);
  child.on("close", (code, signal) => fail(new Error(`MCP exited ${code ?? signal}: ${stderr}`)));
  child.stdin.on("error", fail);
  lines.on("line", (line) => {
    try {
      assert.ok(line.length <= LIMIT, "MCP response exceeded limit");
      const message = JSON.parse(line);
      if (!pending.has(message.id)) return;
      const request = pending.get(message.id);
      pending.delete(message.id);
      if (message.error) request.reject(new Error(JSON.stringify(message.error)));
      else request.resolve(message.result);
    } catch (error) { fail(error); }
  });
  cleanup.push(async () => {
    lines.close();
    if (child.exitCode !== null || child.signalCode !== null) return;
    await new Promise((resolve, reject) => {
      const timeout = setTimeout(() => { stopTree(child); }, 5000);
      const deadline = setTimeout(() => reject(new Error(`MCP process ${child.pid} did not close`)), 10_000);
      child.once("close", () => { clearTimeout(timeout); clearTimeout(deadline); resolve(); });
      child.stdin.end();
    });
  });
  return {
    child,
    request(method, params = {}) {
      if (failure) return Promise.reject(failure);
      const requestId = ++id;
      return new Promise((resolve, reject) => {
        const timeout = setTimeout(() => {
          pending.delete(requestId);
          reject(new Error(`${method} timed out: ${stderr}`));
        }, 20_000);
        pending.set(requestId, {
          resolve: (value) => { clearTimeout(timeout); resolve(value); },
          reject: (error) => { clearTimeout(timeout); reject(error); },
        });
        child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id: requestId, method, params })}\n`);
      });
    },
    initialized() { child.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n'); },
  };
}

async function ready(server) {
  const result = await server.request("initialize", {
    protocolVersion: "2025-11-25", capabilities: {}, clientInfo: { name: "native-update-test", version: "1" },
  });
  assert.ok(result.serverInfo.name);
  server.initialized();
  const listed = await server.request("tools/list");
  assert.ok(listed.tools.some((tool) => tool.name === "mmcg_read"));
  return listed.tools.map((tool) => tool.name).sort();
}

test("preparation accepts a native canonical path for a Windows short home alias", {
  skip: process.platform !== "win32", timeout: 10_000,
}, (t) => {
  const directory = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "mastermind-runtime-long-home-")));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  const shortPath = execFileSync(path.join(process.env.SystemRoot, "System32", "cmd.exe"),
    ["/d", "/c", `for %I in ("${directory}") do @echo "%~sI"`],
    { encoding: "utf8", timeout: 5000, windowsHide: true, windowsVerbatimArguments: true }).trim();
  assert.ok(shortPath.startsWith('"') && shortPath.endsWith('"'), shortPath);
  const home = shortPath.slice(1, -1);
  const canonicalHome = fs.realpathSync.native(home);
  if (fs.realpathSync(home).toLowerCase() === canonicalHome.toLowerCase()) {
    t.skip("the fixture filesystem does not expose a distinct Windows short path alias");
    return;
  }
  const key = "f".repeat(64);
  const executable = path.join(canonicalHome, ".mastermind", "runtimes", "v1", key, "mmcg.exe");
  fs.writeFileSync(path.join(directory, "__runtime_prepare"), `
process.stdin.resume(); process.stdin.on('end', () => {
  console.log(JSON.stringify({schema:1,key:${JSON.stringify(key)},executable:${JSON.stringify(executable)}}));
});`);
  const output = execFileSync(process.execPath, ["--input-type=module", "-e", `
import {prepare} from ${JSON.stringify(RUNTIME)};
console.log(JSON.stringify(await prepare(process.execPath, {}, process.env)));`], {
    cwd: directory, env: { ...process.env, HOME: home, USERPROFILE: home },
    encoding: "utf8", timeout: 5000, windowsHide: true,
  });
  assert.equal(JSON.parse(output).executable, executable);
});

test("real npm update preserves seven ready native MCP sessions and replaces both packages", {
  skip: NATIVE ? false : "set MMCG_TEST_BINARY to run the real-native npm update regression",
  timeout: 240_000,
}, async (t) => {
  assert.equal(path.isAbsolute(NATIVE), true, "MMCG_TEST_BINARY must be absolute");
  assert.equal(fs.statSync(NATIVE).isFile(), true);
  const original = JSON.parse(fs.readFileSync(path.join(SOURCE, "package.json"), "utf8"));
  const version = original.version;
  const before = `${version}-native-update-before.0`;
  const variant = platformPackage();
  const native = JSON.parse(fs.readFileSync(path.join(SOURCE, "../platforms", variant, "package.json"), "utf8"));
  const nativeName = native.name;
  assert.equal(original.optionalDependencies[nativeName], version);
  assert.equal(native.version, version);
  const executable = process.platform === "win32" ? "mmcg.exe" : "mmcg";
  const nativeVersion = await exec(NATIVE, ["--version"], { timeout: 15_000 });
  assert.match(nativeVersion.stdout.trim(), new RegExp(`^(?:mmcg|mastermind) ${version.replaceAll(".", "\\.")}$`));
  const temporary = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "mastermind-native-update-")));
  const home = path.join(temporary, "home");
  const project = path.join(temporary, "project with spaces");
  const packs = path.join(temporary, "packs");
  for (const directory of [home, project, packs]) fs.mkdirSync(directory);
  if (process.platform === "win32") {
    t.diagnostic(`Windows runtime home paths: ${JSON.stringify({
      configured: home.slice(0, 512), javascript: fs.realpathSync(home).slice(0, 512),
      native: fs.realpathSync.native(home).slice(0, 512),
    })}`);
  }
  const cleanup = [() => fs.rmSync(temporary, { recursive: true, force: true })];
  t.after(async () => {
    const errors = [];
    for (const close of cleanup.reverse()) {
      try { await close(); } catch (error) { errors.push(error); }
    }
    if (errors.length) throw new AggregateError(errors, "native update fixture cleanup failed");
  });
  const npm = npmCli();
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) =>
    !/^(?:npm_config_|mastermind_|mmcg_|node_|git_|https?_proxy$|all_proxy$|no_proxy$|npm_token$|node_auth_token$)/i.test(key)));
  Object.assign(env, {
    HOME: home, USERPROFILE: home, XDG_CONFIG_HOME: path.join(home, ".config"),
    XDG_CACHE_HOME: path.join(home, ".cache"), XDG_DATA_HOME: path.join(home, ".local", "share"),
    XDG_STATE_HOME: path.join(home, ".local", "state"),
    CODEX_HOME: path.join(home, ".codex"), CLAUDE_CONFIG_DIR: path.join(home, ".claude"),
    APPDATA: path.join(home, "AppData", "Roaming"), LOCALAPPDATA: path.join(home, "AppData", "Local"),
    GIT_CONFIG_NOSYSTEM: "1", GIT_CONFIG_GLOBAL: path.join(temporary, "gitconfig"),
    MASTERMIND_WORKFLOW_HOME: home, npm_execpath: npm, NO_COLOR: "1", NO_PROXY: "127.0.0.1,localhost",
    npm_config_cache: path.join(temporary, "npm-cache"),
    npm_config_userconfig: path.join(temporary, "npmrc"),
    npm_config_globalconfig: path.join(temporary, "global-npmrc"),
    npm_config_fetch_retries: "0", npm_config_fetch_timeout: "15000",
    npm_config_audit: "false", npm_config_fund: "false", npm_config_update_notifier: "false",
    npm_config_ignore_scripts: "true", npm_config_prefer_online: "true",
    npm_config_proxy: "", npm_config_https_proxy: "",
  });
  for (const key of ["XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME",
    "CODEX_HOME", "CLAUDE_CONFIG_DIR", "APPDATA", "LOCALAPPDATA"]) {
    fs.mkdirSync(env[key], { recursive: true });
  }
  fs.writeFileSync(env.GIT_CONFIG_GLOBAL, "");
  fs.writeFileSync(env.npm_config_userconfig, "");
  fs.writeFileSync(env.npm_config_globalconfig, "");
  const artifacts = new Map();
  for (const revision of [before, version]) {
    for (const name of [nativeName, original.name]) {
      const directory = path.join(temporary, `${name === nativeName ? "native" : "root"}-${revision}`);
      fs.mkdirSync(directory);
      const pkg = name === nativeName
        ? { ...native, version: revision }
        : { ...original, version: revision, scripts: {}, optionalDependencies: { [nativeName]: revision } };
      fs.writeFileSync(path.join(directory, "package.json"), JSON.stringify(pkg));
      if (name === nativeName) {
        fs.mkdirSync(path.join(directory, "bin"));
        // Both npm revisions carry the same compiled native bytes; this tests replacement and file locks.
        fs.copyFileSync(NATIVE, path.join(directory, "bin", executable));
        fs.chmodSync(path.join(directory, "bin", executable), 0o755);
      } else {
        fs.cpSync(path.join(SOURCE, "bin"), path.join(directory, "bin"), { recursive: true });
      }
      const packed = await run(process.execPath, [npm, "pack", "--json", "--pack-destination", packs], { cwd: directory, env, signal: t.signal });
      const manifest = JSON.parse(packed.stdout);
      const info = Array.isArray(manifest) ? manifest[0] : manifest[name];
      assert.ok(info, `npm pack returned no artifact: ${packed.stdout}`);
      const bytes = fs.readFileSync(path.join(packs, info.filename));
      artifacts.set(`${name}@${revision}`, { bytes, integrity: `sha512-${createHash("sha512").update(bytes).digest("base64")}` });
    }
  }
  let latest = before;
  let registryUrl;
  const requests = [];
  const registry = http.createServer((request, response) => {
    const resource = decodeURIComponent(new URL(request.url, "http://localhost").pathname).slice(1);
    requests.push(resource);
    if (request.method !== "GET") { response.writeHead(405).end(); return; }
    if (resource.startsWith("tarballs/")) {
      const artifact = artifacts.get(resource.slice("tarballs/".length));
      if (!artifact) { response.writeHead(404).end(); return; }
      response.writeHead(200, { "content-type": "application/octet-stream" }).end(artifact.bytes);
      return;
    }
    if (![original.name, nativeName].includes(resource)) { response.writeHead(404).end(); return; }
    const versions = Object.fromEntries([before, version].map((revision) => {
      const artifact = artifacts.get(`${resource}@${revision}`);
      return [revision, {
        name: resource, version: revision,
        ...(resource === original.name ? { optionalDependencies: { [nativeName]: revision } } : {}),
        dist: { tarball: `${registryUrl}/tarballs/${encodeURIComponent(`${resource}@${revision}`)}`, integrity: artifact.integrity },
      }];
    }));
    response.writeHead(200, { "content-type": "application/json", "cache-control": "no-store" })
      .end(JSON.stringify({ name: resource, "dist-tags": { latest }, versions }));
  });
  await new Promise((resolve, reject) => { registry.once("error", reject); registry.listen(0, "127.0.0.1", resolve); });
  cleanup.push(() => new Promise((resolve) => { registry.closeAllConnections(); registry.close(resolve); }));
  registryUrl = `http://127.0.0.1:${registry.address().port}`;
  env.npm_config_registry = registryUrl;
  fs.writeFileSync(path.join(project, "package.json"), JSON.stringify({
    name: "native-update-fixture", private: true, devDependencies: { [original.name]: before },
  }));
  await run(process.execPath, [npm, "install", "--include=optional", "--no-audit", "--no-fund"], { cwd: project, env, signal: t.signal });
  const scope = path.join(project, "node_modules", "@xcraftmind");
  const installed = path.join(scope, "mastermind");
  const platform = path.join(scope, `mmcg-${variant}`);
  const packageVersion = (directory) => JSON.parse(fs.readFileSync(path.join(directory, "package.json"), "utf8")).version;
  assert.equal(packageVersion(installed), before);
  assert.equal(packageVersion(platform), before);
  const launcher = path.join(installed, "bin", "mastermind.js");
  const compat = await run(process.execPath, [path.join(installed, "bin", "mmcg.js"), "--version"],
    { cwd: project, env, signal: t.signal });
  assert.equal(compat.stdout.trim(), nativeVersion.stdout.trim());
  const repository = path.join(temporary, "repository");
  fs.mkdirSync(repository);
  fs.writeFileSync(path.join(repository, "fixture.txt"), "native update fixture\n");
  await run("git", ["init", "--quiet", "--template=", repository], { cwd: temporary, env, signal: t.signal });
  await run(process.execPath, [launcher, "index", repository], { cwd: repository, env, signal: t.signal });
  if (process.platform === "win32") {
    const directCleanup = [];
    try {
      const direct = Array.from({ length: 7 }, () => session(directCleanup, path.join(platform, "bin", executable), repository, env, true));
      await Promise.all(direct.map(ready));
      latest = version;
      let outcome = "npm completed";
      try {
        await run(process.execPath, [npm, "install", `${original.name}@latest`, "--include=optional", "--no-audit", "--no-fund"], { cwd: project, env, signal: t.signal });
      } catch (error) { outcome = error.message; }
      const leftovers = fs.readdirSync(scope).filter((entry) => !["mastermind", `mmcg-${variant}`].includes(entry));
      t.diagnostic(`Windows direct-native control: ${outcome}; cleanup entries: ${JSON.stringify(leftovers)}`);
    } finally {
      for (const close of directCleanup.reverse()) await close();
    }
    fs.rmSync(path.join(project, "node_modules"), { recursive: true, force: true });
    fs.rmSync(path.join(project, "package-lock.json"), { force: true });
    fs.writeFileSync(path.join(project, "package.json"), JSON.stringify({
      name: "native-update-fixture", private: true, devDependencies: { [original.name]: before },
    }));
    fs.rmSync(path.join(env.npm_config_cache, "_logs"), { recursive: true, force: true });
    latest = before;
    await run(process.execPath, [npm, "install", "--include=optional", "--no-audit", "--no-fund"], { cwd: project, env, signal: t.signal });
  }
  const sessions = Array.from({ length: 7 }, () => session(cleanup, launcher, repository, env));
  const toolsBefore = await Promise.all(sessions.map(ready));
  const pathsBefore = await executablePaths(sessions);
  t.diagnostic(`Seven native MCP sessions are ready; replacing ${before} with ${version}. Both npm revisions use the same compiled native bytes.`);
  latest = version;
  const update = await run(process.execPath, [launcher, "update", "--json"], { cwd: project, env, signal: t.signal });
  const report = JSON.parse(update.stdout);
  assert.equal(report.status, "complete");
  assert.equal(report.package.binary.status, "verified");
  const entries = fs.readdirSync(scope).sort();
  assert.deepEqual(entries, ["mastermind", `mmcg-${variant}`].sort(), `npm left package cleanup/backup entries: ${entries}`);
  const logs = path.join(env.npm_config_cache, "_logs");
  const npmLogs = fs.readdirSync(logs).filter((name) => name.endsWith(".log"))
    .map((name) => fs.readFileSync(path.join(logs, name), "utf8")).join("\n");
  assert.doesNotMatch(npmLogs, /warn cleanup/i, "npm reported incomplete package cleanup");
  assert.equal(packageVersion(installed), version);
  assert.equal(packageVersion(platform), version);
  for (const [index, server] of sessions.entries()) {
    const listed = await server.request("tools/list");
    assert.deepEqual(listed.tools.map((tool) => tool.name).sort(), toolsBefore[index]);
    const read = await server.request("tools/call", {
      name: "mmcg_read", arguments: { file: "fixture.txt", task: "verify update", start_line: 1, end_line: 1 },
    });
    assert.notEqual(read.isError, true, JSON.stringify(read));
    const delivery = JSON.parse(read.content[0].text);
    assert.deepEqual(delivery.segments[0].lines, [{ line: 1, text: "native update fixture" }]);
  }
  const fresh = session(cleanup, launcher, repository, env);
  assert.deepEqual(await ready(fresh), toolsBefore[0]);
  const [freshPath] = await executablePaths([fresh]);
  const inside = (parent, child) => {
    const relative = path.relative(path.toNamespacedPath(parent), path.toNamespacedPath(child));
    return relative === "" || (!relative.startsWith(`..${path.sep}`) && relative !== ".." && !path.isAbsolute(relative));
  };
  assert.ok(requests.includes(`tarballs/${nativeName}@${version}`), "npm must fetch the new platform package");
  assert.ok(requests.includes(`tarballs/${original.name}@${version}`), "npm must fetch the new root package");
  const runtimes = path.join(fs.realpathSync.native(home), ".mastermind", "runtimes", "v1");
  const canonicalProject = fs.realpathSync.native(project);
  for (const executablePath of [...pathsBefore, freshPath]) {
    assert.equal(inside(canonicalProject, executablePath), false, `native process still executes from npm installation: ${executablePath}`);
    assert.equal(inside(runtimes, executablePath), true, `native process is outside its isolated runtime root: ${executablePath}`);
  }
  assert.equal(pathsBefore.includes(freshPath), false, "updated package must select a new runtime identity");
});
