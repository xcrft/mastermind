import fs from "node:fs";
import path from "node:path";
import { runCached } from "./runtime.js";
import { createRequire } from "node:module";
import process from "node:process";

const require = createRequire(import.meta.url);

export function registrationNode(execPath, argv0) {
  // mise resolves node/24 to a patch directory that can disappear on upgrade.
  const versionDir = path.dirname(path.dirname(execPath));
  if (path.basename(versionDir) !== process.versions.node) return execPath;
  const major = process.versions.node.split(".")[0];
  const alias = path.join(path.dirname(versionDir), major, "bin", "node");
  if (argv0 !== alias) return execPath;
  try {
    return fs.realpathSync.native(alias) === execPath ? alias : execPath;
  } catch (error) {
    if (error.code === "ENOENT") return execPath;
    throw error;
  }
}

// Prefer a failed musl package lookup to silently selecting an incompatible binary.
function detectLibc() {
  if (process.platform !== "linux") return null;
  const report = process.report?.getReport?.();
  if (report?.header?.glibcVersionRuntime) return "gnu";
  return "musl";
}

function packageName() {
  const platform = process.platform;
  const arch = process.arch;

  if (platform === "darwin" && arch === "arm64") return "@xcraftmind/mmcg-darwin-arm64";
  if (platform === "darwin" && arch === "x64") return "@xcraftmind/mmcg-darwin-x64";
  if (platform === "win32" && (arch === "x64" || arch === "arm64")) {
    return `@xcraftmind/mmcg-win32-${arch}-msvc`;
  }

  if (platform === "linux") {
    const libc = detectLibc();
    if (arch === "x64") return `@xcraftmind/mmcg-linux-x64-${libc}`;
    if (arch === "arm64") return `@xcraftmind/mmcg-linux-arm64-${libc}`;
  }

  throw new Error(`unsupported platform: ${platform}-${arch}`);
}

export function resolveBinary() {
  const pkgName = packageName();
  const exe = process.platform === "win32" ? "mmcg.exe" : "mmcg";
  try {
    for (const modules of require.resolve.paths(pkgName) ?? []) {
      const directory = path.join(modules, ...pkgName.split("/"));
      if (!fs.existsSync(path.join(directory, "package.json"))) continue;
      packageMetadata(path.join(directory, "package.json"));
      const binary = path.join(directory, "bin", exe);
      if (fs.statSync(binary).isFile()) return binary;
    }
    throw new Error(`package ${pkgName} is missing`);
  } catch (err) {
    const lines = [
      `Could not locate the native mmcg binary for ${process.platform}-${process.arch}.`,
      "",
      "The platform-specific package was not installed. This usually means:",
      `  - npm skipped \`${pkgName}\` because optional-dependency install failed`,
      "  - your platform is not in the supported set (see README)",
      "",
      "Fixes:",
      "  - npm install --include=optional @xcraftmind/mastermind   # force optional install",
      "  - cargo install mmcg                                      # build from source (needs Rust)",
      "",
      `(underlying error: ${String(err?.message ?? err)})`,
    ];
    console.error(lines.join("\n"));
    process.exit(1);
  }
}

function packageMetadata(filename) {
  const entry = fs.lstatSync(filename);
  if (!entry.isFile() || entry.isSymbolicLink() || entry.size > 8192) throw new Error("native package metadata is not a bounded regular file");
  const fd = fs.openSync(filename, fs.constants.O_RDONLY | (fs.constants.O_NOFOLLOW ?? 0) | (fs.constants.O_NONBLOCK ?? 0));
  try {
    const before = fs.fstatSync(fd);
    if (!before.isFile() || before.size > 8192) throw new Error("native package metadata is not a bounded regular file");
    const buffer = Buffer.alloc(8193);
    let size = 0;
    while (size < buffer.length) {
      const count = fs.readSync(fd, buffer, size, buffer.length - size, null);
      if (!count) break;
      size += count;
    }
    const after = fs.fstatSync(fd);
    const current = fs.lstatSync(filename);
    if (!current.isFile() || current.isSymbolicLink() || current.ino !== after.ino || current.dev !== after.dev
      || size > 8192 || before.size !== after.size || before.mtimeMs !== after.mtimeMs || size !== after.size) {
      throw new Error("native package metadata changed while reading");
    }
    return JSON.parse(buffer.subarray(0, size).toString("utf8"));
  } finally { fs.closeSync(fd); }
}

// The source helper exits before the immutable runtime starts.
export function runBinary(bin, args, env = process.env) {
  void Promise.resolve().then(() => {
    const metadata = packageMetadata(path.resolve(path.dirname(bin), "..", "package.json"));
    const root = packageMetadata(new URL("../package.json", import.meta.url));
    const expected = packageName();
    if (metadata.name !== expected || typeof metadata.version !== "string"
      || typeof root.optionalDependencies?.[expected] !== "string" || root.optionalDependencies[expected] !== metadata.version
      || (env.MASTERMIND_VERSION && env.MASTERMIND_VERSION !== root.version)) {
      throw new Error("native package version does not match the launcher snapshot");
    }
    return runCached(bin, { package: metadata.name, version: metadata.version }, args, env);
  }).then(({ code, signal }) => {
    if (signal) process.kill(process.pid, signal);
    else process.exit(code ?? 1);
  }).catch((error) => {
    if (error.signal) process.kill(process.pid, error.signal);
    else { console.error(`failed to launch native runtime: ${error.message}`); process.exit(1); }
  });
}
