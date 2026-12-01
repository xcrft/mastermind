import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import path from "node:path";
import fs from "node:fs";
import os from "node:os";

const LIMIT = 8192;
const TIMEOUT = 15_000;
const SIGNALS = ["SIGTERM", "SIGINT", "SIGHUP"];

function spawnWithSignals(executable, args, options) {
  let child;
  let cancelled = null;
  const handlers = SIGNALS.map((signal) => {
    const handler = () => { cancelled = signal; child?.kill(signal); };
    process.on(signal, handler);
    return [signal, handler];
  });
  const close = () => { for (const [signal, handler] of handlers) process.off(signal, handler); };
  try {
    child = spawn(executable, args, options);
    if (cancelled) child.kill(cancelled);
  } catch (error) {
    close();
    throw error;
  }
  return { child, cancelled: () => cancelled, close };
}

function pipe(chunk, source, target) {
  if (!target.write(chunk)) {
    source.pause();
    target.once("drain", () => source.resume());
  }
}

export function prepare(source, request, env) {
  return new Promise((resolve, reject) => {
    const helperEnv = { ...env };
    delete helperEnv.MASTERMIND_RUNTIME_KEY;
    delete helperEnv.MASTERMIND_RUNTIME_NONCE;
    const signals = spawnWithSignals(source, ["__runtime_prepare"], { env: helperEnv, stdio: ["pipe", "pipe", "pipe"] });
    const { child } = signals;
    let stdout = "";
    let stderr = "";
    let failure;
    const timer = setTimeout(() => { failure = new Error("native runtime preparation timed out"); child.kill("SIGKILL"); }, TIMEOUT);
    child.on("error", (error) => { failure = error; });
    child.stdin.on("error", (error) => { failure ??= error; });
    const collect = (value, chunk) => {
      if (value.length + chunk.length > LIMIT) {
        failure = new Error("native runtime preparation output exceeded limit");
        child.kill("SIGKILL");
        return value;
      }
      return value + chunk;
    };
    child.stdout.setEncoding("utf8").on("data", (chunk) => { stdout = collect(stdout, chunk); });
    child.stderr.setEncoding("utf8").on("data", (chunk) => { stderr = collect(stderr, chunk); });
    child.on("close", (code, signal) => {
      clearTimeout(timer);
      signals.close();
      if (signals.cancelled()) { reject(Object.assign(new Error("runtime preparation cancelled"), { signal: signals.cancelled() })); return; }
      if (failure || code !== 0 || signal) { reject(failure ?? new Error(`native runtime preparation failed: ${stderr.trim() || signal || code}`)); return; }
      try {
        const value = JSON.parse(stdout);
        if (Object.keys(value).sort().join() !== "executable,key,schema" || value.schema !== 1
          || !/^[a-f0-9]{64}$/.test(value.key) || !path.isAbsolute(value.executable)
          || (request.expected_key && request.expected_key !== value.key)) {
          throw new Error("invalid native runtime preparation response");
        }
        const home = fs.realpathSync.native(env[process.platform === "win32" ? "USERPROFILE" : "HOME"] ?? os.homedir());
        const expected = path.join(home, ".mastermind", "runtimes", "v1", value.key, process.platform === "win32" ? "mmcg.exe" : "mmcg");
        const normalized = (filename) => process.platform === "win32" ? path.toNamespacedPath(filename).toLowerCase() : filename;
        if (normalized(value.executable) !== normalized(expected)) throw new Error("native runtime preparation returned an unexpected executable path");
        if (stderr) process.stderr.write(stderr);
        resolve(value);
      } catch (error) { reject(error); }
    });
    child.stdin.end(JSON.stringify(request));
  });
}

export function runAttempt(executable, args, env, nonce) {
  return new Promise((resolve, reject) => {
    const signals = spawnWithSignals(executable, args, { env: { ...env, MASTERMIND_RUNTIME_NONCE: nonce }, stdio: ["inherit", "inherit", "pipe"] });
    const { child } = signals;
    const prefix = `MMCG_RUNTIME/1 ${nonce} `;
    let pending = Buffer.alloc(0);
    let state = "waiting";
    let ordinary = false;
    let failure;
    const timer = setTimeout(() => {
      failure = new Error("native runtime admission timed out");
      child.kill("SIGKILL");
    }, TIMEOUT);
    child.on("error", (error) => { failure = error; });
    child.stderr.on("data", (chunk) => {
      if (state !== "waiting") {
        ordinary = true;
        pipe(chunk, child.stderr, process.stderr);
        return;
      }
      pending = Buffer.concat([pending, chunk]);
      const newline = pending.indexOf(10);
      if (newline < 0 && pending.length <= 256) return;
      const line = newline < 0 ? "" : pending.subarray(0, newline + 1).toString("utf8");
      if (line === `${prefix}READY\n` || line === `${prefix}RETRY\n`) {
        state = line === `${prefix}READY\n` ? "ready" : "retry";
        if (state === "ready") clearTimeout(timer);
        pending = pending.subarray(newline + 1);
      } else {
        state = "invalid";
      }
      if (pending.length) { ordinary = true; pipe(pending, child.stderr, process.stderr); }
      pending = Buffer.alloc(0);
    });
    child.on("close", (code, signal) => {
      clearTimeout(timer);
      signals.close();
      if (pending.length) { ordinary = true; process.stderr.write(pending); }
      const cancelled = signals.cancelled();
      if (failure?.code === "ENOENT" && !cancelled) {
        resolve({ code, signal, retry: true, ready: false });
        return;
      }
      if (failure && !cancelled) { reject(failure); return; }
      resolve({ code, signal: signal ?? (state === "ready" ? null : cancelled), retry: !cancelled && !signal && code === 75 && state === "retry" && !ordinary,
        ready: state === "ready" });
    });
  });
}

export async function runCached(source, request, args, env) {
  let expected;
  for (let attempt = 0; attempt < 3; attempt++) {
    const prepared = await prepare(source, { ...request, ...(expected ? { expected_key: expected } : {}) }, env);
    expected = prepared.key;
    const result = await runAttempt(prepared.executable, args, { ...env, MASTERMIND_RUNTIME_KEY: prepared.key }, randomBytes(16).toString("hex"));
    if (result.retry) continue;
    if (!result.ready && !result.signal) throw new Error("native runtime rejected startup without a valid admission response");
    return result;
  }
  throw new Error("native runtime was pruned before admission on all three attempts");
}
