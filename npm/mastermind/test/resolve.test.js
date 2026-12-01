import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import test from "node:test";

const RESOLVE = pathToFileURL(path.join(path.dirname(fileURLToPath(import.meta.url)), "..", "bin", "runtime.js"));

// The child prints its pid once its handlers are installed, then waits. With a
// handler it exits with the given code, without one it dies by the signal.
function startWrapper(t, signal, exitCode) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "mastermind-resolve-"));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  const child = path.join(directory, "child.cjs");
  fs.writeFileSync(child, `
${exitCode === null ? "" : `process.on(${JSON.stringify(signal)}, () => process.exit(${exitCode}));`}
process.stderr.write("MMCG_RUNTIME/1 " + process.env.MASTERMIND_RUNTIME_NONCE + " READY\\n");
process.stdout.write(process.pid + "\\n");
setInterval(() => {}, 1000);
`);
  const wrapper = spawn(process.execPath, [
    "--input-type=module", "-e",
    `import(${JSON.stringify(RESOLVE.href)}).then((m) => m.runAttempt(process.execPath, [${JSON.stringify(child)}], process.env, "00000000000000000000000000000000").then(({code, signal}) => signal ? process.kill(process.pid, signal) : process.exit(code ?? 1)));`,
  ], { stdio: ["ignore", "pipe", "inherit"] });
  let childPid = null;
  t.after(() => {
    wrapper.kill("SIGKILL");
    if (childPid !== null) {
      try { process.kill(childPid, "SIGKILL"); } catch {}
    }
  });
  const ready = new Promise((resolve, reject) => {
    let output = "";
    wrapper.stdout.on("data", (chunk) => {
      output += chunk;
      if (output.includes("\n")) {
        childPid = Number(output.trim());
        resolve();
      }
    });
    wrapper.on("exit", () => reject(new Error("wrapper exited before the child was ready")));
  });
  const exited = new Promise((resolve) => {
    wrapper.on("exit", (code, received) => resolve({ code, signal: received }));
  });
  return { wrapper, ready, exited, childPid: () => childPid };
}

function childAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

for (const [index, signal] of ["SIGTERM", "SIGINT", "SIGHUP"].entries()) {
  test(`the wrapper forwards ${signal} and exits with the child's status`,
    { skip: process.platform === "win32" }, async (t) => {
      const exitCode = 40 + index;
      const run = startWrapper(t, signal, exitCode);
      await run.ready;
      run.wrapper.kill(signal);
      assert.deepEqual(await run.exited, { code: exitCode, signal: null });
    });
}

test("the wrapper dies by the signal that killed the child",
  { skip: process.platform === "win32" }, async (t) => {
    const run = startWrapper(t, "SIGTERM", null);
    await run.ready;
    run.wrapper.kill("SIGTERM");
    assert.deepEqual(await run.exited, { code: null, signal: "SIGTERM" });
    assert.equal(childAlive(run.childPid()), false, "the child must not outlive the wrapper");
  });

for (const mismatch of ["oversized metadata", "optional dependency version", "public launcher version"]) {
  test(`native resolution refuses ${mismatch} before spawning`, {timeout:5000}, async (t) => {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), "mastermind-resolution-"));
    t.after(() => fs.rmSync(directory, {recursive:true,force:true}));
    const libc = process.platform === "linux" ? `-${process.report.getReport().header.glibcVersionRuntime ? "gnu" : "musl"}` : "";
    const platform = process.platform === "win32" ? "win32-x64-msvc" : `${process.platform}-${process.arch}${libc}`;
    const name = `@xcraftmind/mmcg-${platform}`;
    const root = path.join(directory, "node_modules", "@xcraftmind", "mastermind");
    const native = path.join(directory, "node_modules", ...name.split("/"));
    fs.mkdirSync(path.join(root,"bin"), {recursive:true});
    fs.mkdirSync(path.join(native,"bin"), {recursive:true});
    for (const file of ["resolve.js","runtime.js"]) fs.copyFileSync(new URL(`../bin/${file}`,import.meta.url),path.join(root,"bin",file));
    fs.writeFileSync(path.join(root,"package.json"),JSON.stringify({type:"module",version:"5.1.0",optionalDependencies:{[name]:"5.1.0"}}));
    fs.writeFileSync(path.join(native,"package.json"), mismatch === "oversized metadata" ? " ".repeat(8193) : JSON.stringify({name,version:mismatch === "optional dependency version" ? "5.1.1" : "5.1.0"}));
    fs.writeFileSync(path.join(native,"bin",process.platform === "win32" ? "mmcg.exe" : "mmcg"), "not executable");
    const wrapper = spawn(process.execPath,["--input-type=module","-e",`import {resolveBinary,runBinary} from ${JSON.stringify(pathToFileURL(path.join(root,"bin/resolve.js")).href)}; runBinary(resolveBinary(),[],{...process.env,MASTERMIND_VERSION:${JSON.stringify(mismatch === "public launcher version" ? "5.0.0" : "5.1.0")}});`],{stdio:["ignore","pipe","pipe"]});
    let stderr="";
    wrapper.stderr.on("data",value=>{stderr+=value;});
    const code=await new Promise((resolve,reject)=>{wrapper.on("error",reject);wrapper.on("close",resolve);});
    assert.equal(code,1);
    assert.match(stderr,mismatch === "oversized metadata" ? /bounded regular file/ : /does not match the launcher snapshot/);
    assert.doesNotMatch(stderr,/EACCES|ENOEXEC|spawn/);
  });
}
