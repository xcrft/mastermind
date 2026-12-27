#!/usr/bin/env node
// Setup needs the npm install mode to register a command the MCP client can run.

import { createRequire } from "node:module";
import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import { printHelp } from "./help.js";

const args = process.argv.slice(2);
const [command] = args;
if (printHelp(args)) process.exit(0);

// Workflow commands must work without the platform binary.
if (command === "install" || command === "list" || (command === "doctor" && args.includes("--workflow"))) {
  const installer = await import("./install.js");
  process.exit(await installer.main(args));
}

const require = createRequire(import.meta.url);
const pkg = require("../package.json");
const pkgRoot = fs.realpathSync(path.dirname(require.resolve("../package.json")));
const installMode = detectInstallMode();

if (command === "update") {
  const updater = await import("./update.js");
  process.exit(await updater.main(args, {
    packageRoot: pkgRoot,
    installMode,
    packageName: pkg.name,
    version: pkg.version,
    nodePath: process.execPath,
  }));
}

// Use the resolved package location. Update rechecks ownership before writing
// and must never treat an unknown installation as global.
function detectInstallMode() {
  if ([pkgRoot, process.argv[1] ?? ""].some((value) => /(?:^|[\\/])_npx(?:[\\/]|$)/.test(value))) {
    return "npx";
  }
  const samePath = (left, right) => process.platform === "win32"
    ? left.toLowerCase() === right.toLowerCase() : left === right;
  const parts = pkg.name.split("/");
  const modules = path.resolve(pkgRoot, ...parts.map(() => ".."));
  if (!samePath(path.basename(modules), "node_modules")
      || !samePath(path.join(modules, ...parts), pkgRoot)) return "unknown";
  const owner = path.dirname(modules);
  const project = projectOwner(owner);
  if (project !== null) return project;

  if (process.platform !== "win32") return path.basename(owner) === "lib" ? "global" : "unknown";
  const prefixes = [
    process.env.npm_config_prefix,
    process.env.NPM_CONFIG_PREFIX,
    process.env.APPDATA && path.join(process.env.APPDATA, "npm"),
    path.dirname(process.execPath),
  ];
  for (const prefix of prefixes) {
    if (!prefix || !path.isAbsolute(prefix)) continue;
    try {
      if (samePath(fs.realpathSync(prefix), owner)) return "global";
    } catch {
      // Unavailable prefix evidence cannot establish an installation scope.
    }
  }
  return "unknown";
}

function projectOwner(owner) {
  const metadata = path.join(owner, "package.json");
  let stat;
  try { stat = fs.lstatSync(metadata); }
  catch (error) { return error.code === "ENOENT" ? null : "unknown"; }
  if (!stat.isFile() || stat.isSymbolicLink() || stat.size > 1024 * 1024) return "unknown";
  try {
    const project = JSON.parse(fs.readFileSync(metadata, "utf8"));
    if ((project.packageManager && !/^npm@/.test(project.packageManager))
        || fs.existsSync(path.join(owner, "pnpm-lock.yaml"))
        || fs.existsSync(path.join(owner, "yarn.lock"))) return "unknown";
    const kinds = ["dependencies", "devDependencies", "optionalDependencies"]
      .filter((kind) => Object.hasOwn(project[kind] ?? {}, pkg.name));
    if (kinds.length === 1) {
      const source = project[kinds[0]][pkg.name];
      if (typeof source === "string" && source.trim() && !/[/:#\\]/.test(source)) return "project";
    }
  } catch {
    // Invalid ownership metadata is handled by the explicit update workflow.
  }
  return "unknown";
}

const { registrationNode, resolveBinary, runBinary } = await import("./resolve.js");
runBinary(resolveBinary(), args, {
  ...process.env,
  MASTERMIND_INSTALL_MODE: installMode,
  MASTERMIND_VERSION: pkg.version,
  MASTERMIND_PACKAGE: pkg.name,
  MASTERMIND_SHARE_DIR: path.join(pkgRoot, "share"),
  MASTERMIND_INSTALLER_JS: path.join(pkgRoot, "bin", "install.js"),
  MASTERMIND_LAUNCHER_JS: path.join(pkgRoot, "bin", "mastermind.js"),
  MASTERMIND_NODE: registrationNode(),
});
