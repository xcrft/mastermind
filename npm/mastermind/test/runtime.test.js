import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { pathToFileURL, fileURLToPath } from "node:url";

const RUNTIME = pathToFileURL(path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../bin/runtime.js")).href;
const NONCE = "1".repeat(32);

async function run(t, program, cached = false, helper = "", onReady = null) {
  const directory = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "mastermind-runtime-protocol-")));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  const cachedBinary = path.join(directory, ".mastermind", "runtimes", "v1", "f".repeat(64), process.platform === "win32" ? "mmcg.exe" : "mmcg");
  fs.mkdirSync(path.dirname(cachedBinary), {recursive:true});
  fs.copyFileSync(process.execPath, cachedBinary);
  fs.chmodSync(cachedBinary, 0o700);
  const script = path.join(directory, "command.cjs");
  fs.writeFileSync(script, program);
  fs.writeFileSync(path.join(directory, "__runtime_prepare"), helper || `
let input=''; process.stdin.on('data', x => input+=x); process.stdin.on('end', () => {
  JSON.parse(input);
  console.log(JSON.stringify({schema:1,key:'f'.repeat(64),executable:process.env.FIXTURE_CACHED}));
});`);
  const invocation = cached
    ? `await runCached(process.execPath, {package:'fixture',version:'1'}, [${JSON.stringify(script)}], process.env)`
    : `await runAttempt(process.execPath, [${JSON.stringify(script)}], process.env, '${NONCE}')`;
  const child = spawn(process.execPath, ["--input-type=module", "-e", `
import {runAttempt,runCached} from ${JSON.stringify(RUNTIME)};
import fs from "node:fs";
import { mock } from "node:test";
const onReady = ${JSON.stringify(onReady)};
if (onReady) {
  if (onReady === "timeout") mock.timers.enable({ apis: ["setTimeout"] });
  const watcher = fs.watch(".", () => {
    if (!fs.existsSync("ready")) return;
    watcher.close();
    if (onReady === "timeout") mock.timers.tick(15_000);
    else process.emit("SIGTERM");
  });
  watcher.unref();
}
try {const result = ${invocation}; console.log('RESULT:'+JSON.stringify(result));}
catch (error) {console.log('FAIL:'+error.message); process.exitCode=1;}
`], { cwd: directory, env:{...process.env,HOME:directory,USERPROFILE:directory,FIXTURE_CACHED:cachedBinary}, stdio: ["ignore", "pipe", "pipe"] });
  t.after(() => child.kill("SIGKILL"));
  let stdout = "";
  let stderr = "";
  child.stdout.on("data", (value) => { stdout += value; });
  child.stderr.on("data", (value) => { stderr += value; });
  const code = await new Promise((resolve, reject) => {
    child.on("error", reject);
    child.on("close", resolve);
  });
  const match = stdout.match(/RESULT:(.+)/);
  return { code, stdout, stderr, result: match ? JSON.parse(match[1]) : null, directory };
}

const prefix = `MMCG_RUNTIME/1 ${NONCE} `;

test("split READY is consumed and the reserved post-dispatch exit never retries", { timeout: 5000 }, async (t) => {
  const output = await run(t, `
process.stderr.write(${JSON.stringify(prefix.slice(0, 15))});
setImmediate(() => {
  process.stderr.write(${JSON.stringify(prefix.slice(15) + "READY\n")});
  process.stdout.write('command-effect\\n');
  process.exitCode=75;
});`);
  assert.deepEqual(output.result, {code:75,signal:null,retry:false,ready:true});
  assert.equal(output.stderr, "");
  assert.equal(output.stdout.split("command-effect").length - 1, 1);
});

for (const [label, output, eligible] of [
  ["exact RETRY", `${prefix}RETRY\n`, true],
  ["wrong nonce", `MMCG_RUNTIME/1 ${"2".repeat(32)} RETRY\n`, false],
  ["ordinary stderr before RETRY", `diagnostic\n${prefix}RETRY\n`, false],
  ["ordinary stderr after RETRY", `${prefix}RETRY\ndiagnostic\n`, false],
  ["oversized prefix", `${"x".repeat(300)}\n${prefix}RETRY\n`, false],
  ["missing prefix", "", false],
]) {
  test(`${label} has the correct retry eligibility`, {timeout:5000}, async (t) => {
    const result = await run(t, `process.stderr.write(${JSON.stringify(output)}); process.exitCode=75;`);
    assert.equal(result.result.retry, eligible);
  });
}

test("nested inherited-nonce output after READY is ordinary stderr", { timeout: 5000 }, async (t) => {
  const nested = `${prefix}READY\n${prefix}RETRY\n`;
  const result = await run(t, `process.stderr.write(${JSON.stringify(prefix + "READY\n" + nested)}); process.exitCode=75;`);
  assert.equal(result.result.ready, true);
  assert.equal(result.result.retry, false);
  assert.equal(result.stderr, nested);
});

test("retry exhaustion is bounded to three closed children", { timeout: 5000 }, async (t) => {
  const result = await run(t, `
const fs=require('node:fs');
fs.appendFileSync('attempts', 'attempt\\n');
process.stderr.write('MMCG_RUNTIME/1 '+process.env.MASTERMIND_RUNTIME_NONCE+' RETRY\\n');
process.exitCode=75;`, true);
  assert.equal(result.code, 1);
  assert.match(result.stdout, /all three attempts/);
  assert.equal(fs.readFileSync(path.join(result.directory, "attempts"), "utf8"), "attempt\nattempt\nattempt\n");
});

test("a changed prepared identity cannot be combined with the first source snapshot", { timeout: 5000 }, async (t) => {
  const result = await run(t, `
process.stderr.write('MMCG_RUNTIME/1 '+process.env.MASTERMIND_RUNTIME_NONCE+' RETRY\\n'); process.exitCode=75;`, true, `
let input=''; process.stdin.on('data',x=>input+=x); process.stdin.on('end',()=>{
const request=JSON.parse(input);console.log(JSON.stringify({schema:1,key:(request.expected_key?'e':'f').repeat(64),executable:process.env.FIXTURE_CACHED}));});`);
  assert.equal(result.code, 1);
  assert.match(result.stdout, /invalid native runtime preparation response/);
});

test("invalid preparation output starts no command", { timeout: 5000 }, async (t) => {
  const result = await run(t, `require('node:fs').writeFileSync('effect','wrong');`, true, `console.log('{}');`);
  assert.equal(result.code, 1);
  assert.equal(fs.existsSync(path.join(result.directory, "effect")), false);
});

test("an absent prepared executable retries before any command starts", { timeout: 5000 }, async (t) => {
  const result = await run(t, `
process.stderr.write('MMCG_RUNTIME/1 '+process.env.MASTERMIND_RUNTIME_NONCE+' READY\\n');
process.stdout.write('command-effect\\n');`, true, `
const fs=require('node:fs');
let input=''; process.stdin.on('data',x=>input+=x); process.stdin.on('end',()=>{
const request=JSON.parse(input);
fs.appendFileSync('preparations','prepare\\n');
if (!request.expected_key) fs.renameSync(process.env.FIXTURE_CACHED,process.env.FIXTURE_CACHED+'.parked');
else fs.renameSync(process.env.FIXTURE_CACHED+'.parked',process.env.FIXTURE_CACHED);
console.log(JSON.stringify({schema:1,key:'f'.repeat(64),executable:process.env.FIXTURE_CACHED}));});`);
  assert.equal(result.code, 0, result.stdout);
  assert.equal(result.stdout.split("command-effect").length - 1, 1);
  assert.equal(fs.readFileSync(path.join(result.directory, "preparations"), "utf8"), "prepare\nprepare\n");
});

const waitingHelper = `
const fs=require('node:fs');
process.stdin.resume();
process.on('SIGTERM', () => process.exit(0));
fs.writeFileSync('pid',String(process.pid));
fs.renameSync('pid','ready');
setInterval(()=>{},1000);`;

for (const [action, label, error] of [
  ["cancel", "cancelling preparation", /cancelled/],
  ["timeout", "preparation timeout", /timed out/],
]) {
  test(`${label} stops its helper before command execution`,
    { timeout: 20_000 }, async (t) => {
      const output = await run(t, `require('node:fs').writeFileSync('effect','wrong');`, true, waitingHelper, action);
      assert.equal(output.code, 1, output.stderr);
      assert.match(output.stdout, error);
      assert.equal(fs.existsSync(path.join(output.directory, "effect")), false);
      const pid = Number(fs.readFileSync(path.join(output.directory, "ready"), "utf8"));
      assert.throws(() => process.kill(pid, 0), { code: "ESRCH" });
    });
}

test("preparation cannot redirect execution outside the identity directory", { timeout: 5000 }, async (t) => {
  const result = await run(t, `require('node:fs').writeFileSync('effect','wrong');`, true, `
console.log(JSON.stringify({schema:1,key:'f'.repeat(64),executable:process.execPath}));`);
  assert.equal(result.code, 1);
  assert.match(result.stdout, /unexpected executable path/);
  assert.equal(fs.existsSync(path.join(result.directory, "effect")), false);
});

test("synchronous spawn errors remove all installed signal handlers", async () => {
  const {prepare,runAttempt} = await import(RUNTIME);
  const signals=["SIGTERM","SIGINT","SIGHUP"];
  const counts=signals.map(signal=>process.listenerCount(signal));
  await assert.rejects(prepare("invalid\0path",{},process.env), /null bytes/);
  assert.deepEqual(signals.map(signal=>process.listenerCount(signal)),counts);
  await assert.rejects(runAttempt("invalid\0path",[],process.env,NONCE), /null bytes/);
  assert.deepEqual(signals.map(signal=>process.listenerCount(signal)),counts);
});
