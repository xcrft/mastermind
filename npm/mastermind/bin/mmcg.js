#!/usr/bin/env node
// `mmcg` — compatibility command. Resolves the platform-specific binary from
// the optional dependency installed by npm and execs it with argv pass-through.
//
// Most users should run `mastermind` (the public command). This file exists so
// scripts written against the cargo-installed `mmcg` keep working after npm
// adoption — same binary, same subcommands, same exit codes. Stable launcher
// hints let setup register the public wrapper without changing install mode.

import process from "node:process";
import { fileURLToPath } from "node:url";
import { registrationNode, resolveBinary, runBinary } from "./resolve.js";

runBinary(resolveBinary(), process.argv.slice(2), {
  ...process.env,
  MASTERMIND_LAUNCHER_JS: fileURLToPath(new URL("./mastermind.js", import.meta.url)),
  MASTERMIND_NODE: registrationNode(process.execPath, process.argv0),
});
