#!/usr/bin/env node
// Even when a script calls mmcg, setup registers the public mastermind launcher.

import process from "node:process";
import { fileURLToPath } from "node:url";
import { registrationNode, resolveBinary, runBinary } from "./resolve.js";

runBinary(resolveBinary(), process.argv.slice(2), {
  ...process.env,
  MASTERMIND_LAUNCHER_JS: fileURLToPath(new URL("./mastermind.js", import.meta.url)),
  MASTERMIND_NODE: registrationNode(process.execPath, process.argv0),
});
