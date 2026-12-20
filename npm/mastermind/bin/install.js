#!/usr/bin/env node

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import process from "node:process";
import readline from "node:readline";
import { fileURLToPath } from "node:url";
import { printHelp } from "./help.js";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const DEFAULT_SHARE = path.join(HERE, "..", "share");
const PACKAGE_JSON = path.join(HERE, "..", "package.json");
const PKG = "@xcraftmind/mastermind";
const REPO = "github.com/xcrft/mastermind";
const MANIFEST = ".mastermind-workflow.json";
const MANIFEST_SCHEMA = 2;
const LEGACY_MANIFEST_SCHEMA = 1;
const DEFAULT_PROFILE = "core";

// Core holds every skill the CLAUDE.md router names, so the router never
// points at a skill the default install lacks, plus the general diff review,
// verification and documentation skills.
const CORE_SKILLS = [
  "mastermind-agent-handoff",
  "mastermind-architecture-review",
  "mastermind-browser-verification",
  "mastermind-change-impact",
  "mastermind-codegraph-research",
  "mastermind-comment-audit",
  "mastermind-component-research",
  "mastermind-critical-review",
  "mastermind-diff-review",
  "mastermind-docs-authoring",
  "mastermind-frontend-audit",
  "mastermind-investigation-ledger",
  "mastermind-project-history",
  "mastermind-project-map",
  "mastermind-product-intake",
  "mastermind-runtime-research",
  "mastermind-structured-report-contract",
  "mastermind-task-executor",
  "mastermind-task-planning",
  "mastermind-test-audit",
  "mastermind-test-impact",
  "mastermind-verify-change",
  "no-ai-slop-comments",
];
const FRONTEND_SKILLS = [
  ...CORE_SKILLS,
  "mastermind-design-intake",
].sort();
const SECURITY_SKILLS = [
  ...CORE_SKILLS,
  "mastermind-agent-security-review",
  "mastermind-audit-attestation",
  "mastermind-dependency-upgrade",
  "mastermind-scanner-alert-response",
  "mastermind-security-research",
].sort();

const LAB_SKILLS = [
  ...CORE_SKILLS,
  "mastermind-lab-ledger",
  "mastermind-lab-rescore",
].sort();

export const PROFILE_NAMES = Object.freeze(["core", "frontend", "security", "lab", "full"]);
export const PROFILE_SKILLS = Object.freeze({
  core: Object.freeze(CORE_SKILLS),
  frontend: Object.freeze(FRONTEND_SKILLS),
  security: Object.freeze(SECURITY_SKILLS),
  lab: Object.freeze(LAB_SKILLS),
});

const tty = process.stdout.isTTY && !process.env.NO_COLOR;
const paint = (code, value) => (tty ? `\x1b[${code}m${value}\x1b[0m` : value);
const green = (value) => paint("32", value);
const yellow = (value) => paint("33", value);
const bold = (value) => paint("1", value);
const dim = (value) => paint("2", value);

const CLIENTS = {
  claude: {
    homeDir: ".claude",
    agentsDir: "agents",
    skillsDir: "skills",
    agents: true,
    mcpClient: "claude",
  },
  codex: {
    homeDir: ".codex",
    skillsDir: "skills",
    agents: false,
    mcpClient: "codex",
  },
};

function packageVersion() {
  return JSON.parse(fs.readFileSync(PACKAGE_JSON, "utf8")).version;
}

const WINDOWS_DEVICE_NAME = /^(?:con|prn|aux|nul|com[1-9]|lpt[1-9])(?:\..*)?$/i;
const PORTABLE_NAME_FORBIDDEN = /[<>:"/\\|?*]/;

function safeName(name, kind) {
  if (
    !name
    || name === "."
    || name === ".."
    || path.basename(name) !== name
    || PORTABLE_NAME_FORBIDDEN.test(name)
    || /[. ]$/.test(name)
    || WINDOWS_DEVICE_NAME.test(name)
    || /[\u0000-\u001f\u007f]/.test(name)
  ) {
    throw new Error(`unsafe ${kind} name in workflow bundle: ${JSON.stringify(name)}`);
  }
  return name;
}

function lstatIfPresent(target) {
  try {
    return fs.lstatSync(target);
  } catch (error) {
    if (error?.code === "ENOENT") return null;
    throw error;
  }
}

function layoutError(message, recovery) {
  return Object.assign(new Error(message), { recovery: [recovery] });
}

export function checkedDirectory(target, label, { create = false } = {}) {
  let entry = lstatIfPresent(target);
  if (entry === null && create) {
    fs.mkdirSync(target, { recursive: true, mode: 0o700 });
    entry = fs.lstatSync(target);
  }
  if (entry === null) return false;
  if (entry.isSymbolicLink()) {
    throw layoutError(
      `workflow ${label} cannot be a symbolic link: ${target}`,
      `Replace the symbolic link ${target} with a regular directory, then run again. Mastermind does not write through links`,
    );
  }
  if (!entry.isDirectory()) {
    throw layoutError(
      `workflow ${label} must be a directory: ${target}`,
      `Move ${target} out of the way so Mastermind can create a directory there, then run again`,
    );
  }
  return true;
}

function checkedExistingPath(target, label) {
  const entry = lstatIfPresent(target);
  if (entry?.isSymbolicLink()) {
    throw new Error(`workflow ${label} cannot be a symbolic link: ${target}`);
  }
  return entry;
}

// Finder and Python leave these behind without any user edit. The bundle never
// ships them (see scripts/stage-npm-share.sh), so recorded digests stay valid.
const DEBRIS = /^(?:\.DS_Store|__pycache__|.+\.py[co])$/;

// `code` tells a conflict check which kind of entry stopped the walk.
export function artifactDigest(artifact) {
  const hash = createHash("sha256");
  const visit = (current, relative) => {
    const stat = fs.lstatSync(current);
    if (stat.isSymbolicLink()) {
      throw Object.assign(new Error(`workflow artifact contains a symbolic link: ${current}`), { code: "linked" });
    }
    if (stat.isFile()) {
      hash.update("file\0");
      hash.update(relative.split(path.sep).join("/"));
      hash.update("\0");
      hash.update(fs.readFileSync(current));
      hash.update("\0");
      return;
    }
    if (!stat.isDirectory()) {
      throw Object.assign(new Error(`workflow artifact contains an unsupported entry: ${current}`), { code: "unsupported_entry" });
    }
    const entries = fs.readdirSync(current).filter((entry) => !DEBRIS.test(entry)).sort();
    for (const entry of entries) visit(path.join(current, entry), path.join(relative, entry));
  };
  const stat = fs.lstatSync(artifact);
  visit(artifact, stat.isDirectory() ? "" : path.basename(artifact));
  return hash.digest("hex");
}

export function bundled(share = DEFAULT_SHARE) {
  const agentsDir = path.join(share, "agents");
  const skillsDir = path.join(share, "skills");
  const agentsPresent = checkedDirectory(agentsDir, "bundle agents directory");
  const skillsPresent = checkedDirectory(skillsDir, "bundle skills directory");
  const subagents = agentsPresent
    ? fs
        .readdirSync(agentsDir, { withFileTypes: true })
        .filter((entry) => entry.isFile() && entry.name.endsWith(".md"))
        .map((entry) => safeName(entry.name, "agent"))
        .sort()
    : [];
  const skills = skillsPresent
    ? fs
        .readdirSync(skillsDir, { withFileTypes: true })
        .filter((entry) => entry.isDirectory())
        .map((entry) => safeName(entry.name, "skill"))
        .sort()
    : [];
  if (subagents.length === 0 || skills.length === 0) {
    throw new Error("workflow bundle is incomplete: expected at least one agent and one skill");
  }
  for (const skill of skills) {
    const manifest = checkedExistingPath(
      path.join(skillsDir, skill, "SKILL.md"),
      `bundle skill ${skill} manifest`,
    );
    if (manifest === null || !manifest.isFile()) {
      throw new Error(`workflow bundle skill ${skill} must contain a regular SKILL.md`);
    }
  }
  return { subagents, skills };
}

function assertProfile(profile) {
  if (!PROFILE_NAMES.includes(profile)) {
    throw new Error(`unsupported workflow profile ${JSON.stringify(profile)}; use ${PROFILE_NAMES.join(", ")}`);
  }
  return profile;
}

function linkedSkills(skillPath) {
  const text = fs.readFileSync(path.join(skillPath, "SKILL.md"), "utf8");
  return [...text.matchAll(/\[\[([a-z0-9-]+)\]\]/g)].map((match) => match[1]);
}

export function profileBundle(bundle, profile, share = DEFAULT_SHARE) {
  assertProfile(profile);
  const skills = profile === "full" ? bundle.skills : [...PROFILE_SKILLS[profile]];
  const available = new Set(bundle.skills);
  const selected = new Set(skills);
  const missing = skills.filter((skill) => !available.has(skill));
  if (missing.length > 0) {
    throw new Error(`workflow profile ${profile} references missing skill(s): ${missing.join(", ")}`);
  }
  for (const skill of skills) {
    for (const linked of linkedSkills(path.join(share, "skills", skill))) {
      if (!available.has(linked)) {
        throw new Error(`workflow bundle skill ${skill} references missing skill ${linked}`);
      }
      if (!selected.has(linked)) {
        throw new Error(`workflow profile ${profile} is not closed: ${skill} links to ${linked}`);
      }
    }
  }
  return { subagents: bundle.subagents, skills };
}

function manifestProfile(manifest) {
  if (!manifest) return DEFAULT_PROFILE;
  return manifest.schema_version === LEGACY_MANIFEST_SCHEMA ? "full" : manifest.profile;
}

function expandClients(client) {
  if (client === "all") return Object.keys(CLIENTS);
  if (!Object.hasOwn(CLIENTS, client)) {
    throw new Error(`unsupported workflow client ${JSON.stringify(client)}; use claude, codex, or all`);
  }
  return [client];
}

function targetFor(home, client) {
  if (typeof home !== "string" || !path.isAbsolute(home)) {
    throw new Error("workflow home must be an absolute path");
  }
  const config = CLIENTS[client];
  const root = path.join(home, config.homeDir);
  return {
    client,
    config,
    root,
    manifestPath: path.join(root, MANIFEST),
  };
}

export function readManifest(manifestPath) {
  const manifest = checkedExistingPath(manifestPath, "manifest");
  if (manifest === null) return null;
  if (!manifest.isFile()) {
    throw new Error(`workflow manifest must be a regular file: ${manifestPath}`);
  }
  let value;
  try {
    value = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
  } catch (error) {
    throw new Error(`invalid workflow manifest at ${manifestPath}: ${error.message}`);
  }
  const schema = value?.schema_version;
  const validSchema = schema === LEGACY_MANIFEST_SCHEMA || schema === MANIFEST_SCHEMA;
  const valid =
    validSchema &&
    value?.package === PKG &&
    typeof value?.version === "string" &&
    Object.hasOwn(CLIENTS, value?.client) &&
    Array.isArray(value?.artifacts?.agents) &&
    Array.isArray(value?.artifacts?.skills) &&
    value?.digests &&
    typeof value.digests === "object" &&
    !Array.isArray(value.digests);
  if (!valid) throw new Error(`unsupported workflow manifest at ${manifestPath}`);
  const expectedFields = schema === MANIFEST_SCHEMA
    ? ["artifacts", "client", "digests", "package", "profile", "schema_version", "version"]
    : ["artifacts", "client", "digests", "package", "schema_version", "version"];
  if (
    JSON.stringify(Object.keys(value).sort()) !== JSON.stringify(expectedFields) ||
    JSON.stringify(Object.keys(value.artifacts).sort()) !==
      JSON.stringify(["agents", "skills"])
  ) {
    throw new Error(`unsupported workflow manifest fields at ${manifestPath}`);
  }
  if (schema === MANIFEST_SCHEMA) assertProfile(value.profile);
  for (const name of value.artifacts.agents) safeName(name, "manifest agent");
  for (const name of value.artifacts.skills) safeName(name, "manifest skill");
  const owned = [
    ...value.artifacts.agents.map((name) => `agents/${name}`),
    ...value.artifacts.skills.map((name) => `skills/${name}`),
  ].sort();
  if (
    JSON.stringify(Object.keys(value.digests).sort()) !== JSON.stringify(owned) ||
    Object.values(value.digests).some((digest) => !/^[0-9a-f]{64}$/.test(digest))
  ) {
    throw new Error(`unsupported workflow manifest digests at ${manifestPath}`);
  }
  return value;
}

function artifactPath(target, kind, name) {
  safeName(name, kind);
  const directory = kind === "agents" ? target.config.agentsDir : target.config.skillsDir;
  if (!directory) throw new Error(`${target.client} does not support ${kind}`);
  return path.join(target.root, directory, name);
}

function managedDirectory(target, kind, { create = false } = {}) {
  const directory = kind === "agents" ? target.config.agentsDir : target.config.skillsDir;
  if (!directory) throw new Error(`${target.client} does not support ${kind}`);
  return checkedDirectory(path.join(target.root, directory), `${kind} directory`, { create });
}

function removePath(target) {
  fs.rmSync(target, { recursive: true, force: true });
}

function beginClientInstall({ share, target, client, version, profile, previous, desired }) {
  const rootPresent = checkedDirectory(target.root, "root");
  if (rootPresent) {
    for (const kind of ["agents", "skills"]) {
      if (kind === "agents" && !target.config.agents) continue;
      managedDirectory(target, kind);
    }
  }
  checkedDirectory(target.root, "root", { create: true });
  for (const kind of ["agents", "skills"]) {
    if (kind === "agents" && !target.config.agents) continue;
    managedDirectory(target, kind, { create: true });
  }
  if (previous && previous.client !== client) {
    throw new Error(`workflow manifest client mismatch at ${target.manifestPath}`);
  }
  const digests = Object.fromEntries([
    ...desired.agents.map((name) => [
      `agents/${name}`,
      artifactDigest(path.join(share, "agents", name)),
    ]),
    ...desired.skills.map((name) => [
      `skills/${name}`,
      artifactDigest(path.join(share, "skills", name)),
    ]),
  ]);
  const manifest = {
    schema_version: MANIFEST_SCHEMA,
    package: PKG,
    version,
    client,
    profile,
    artifacts: desired,
    digests,
  };

  const stage = fs.mkdtempSync(path.join(target.root, ".mastermind-stage-"));
  const stagedArtifacts = path.join(stage, "new");
  const backupRoot = path.join(stage, "backup");
  const stagedManifest = path.join(stage, MANIFEST);
  const installed = [];
  const backups = [];

  const rollback = () => {
    for (const destination of installed.reverse()) removePath(destination);
    for (const { destination, backup } of backups.reverse()) {
      if (fs.existsSync(destination)) removePath(destination);
      if (fs.existsSync(backup)) {
        fs.mkdirSync(path.dirname(destination), { recursive: true });
        fs.renameSync(backup, destination);
      }
    }
    removePath(stage);
  };

  try {
    if (target.config.agents) {
      for (const name of desired.agents) {
        const destination = path.join(stagedArtifacts, target.config.agentsDir, name);
        fs.mkdirSync(path.dirname(destination), { recursive: true });
        fs.copyFileSync(path.join(share, "agents", name), destination);
      }
    }
    for (const name of desired.skills) {
      const destination = path.join(stagedArtifacts, target.config.skillsDir, name);
      fs.mkdirSync(path.dirname(destination), { recursive: true });
      fs.cpSync(path.join(share, "skills", name), destination, {
        recursive: true,
        force: false,
        errorOnExist: true,
      });
    }
    fs.writeFileSync(stagedManifest, `${JSON.stringify(manifest, null, 2)}\n`, {
      encoding: "utf8",
      mode: 0o600,
    });

    const moveAside = (destination, label) => {
      if (checkedExistingPath(destination, "managed artifact") === null) return;
      const backup = path.join(backupRoot, label);
      fs.mkdirSync(path.dirname(backup), { recursive: true });
      fs.renameSync(destination, backup);
      backups.push({ destination, backup });
    };
    const replace = (source, destination, label) => {
      fs.mkdirSync(path.dirname(destination), { recursive: true });
      moveAside(destination, label);
      fs.renameSync(source, destination);
      installed.push(destination);
    };

    for (const kind of ["agents", "skills"]) {
      if (kind === "agents" && !target.config.agents) continue;
      for (const name of desired[kind]) {
        replace(
          path.join(stagedArtifacts, target.config[`${kind}Dir`], name),
          artifactPath(target, kind, name),
          path.join(kind, name),
        );
      }
    }

    if (previous) {
      for (const kind of ["agents", "skills"]) {
        if (kind === "agents" && !target.config.agents) continue;
        const retired = previous.artifacts[kind].filter((name) => !desired[kind].includes(name));
        for (const name of retired) {
          moveAside(artifactPath(target, kind, name), path.join("retired", kind, name));
        }
      }
    }

    replace(stagedManifest, target.manifestPath, "manifest.json");
    return {
      result: {
        client,
        root: target.root,
        profile,
        skills: desired.skills.length,
        subagents: desired.agents.length,
        version,
      },
      finalize: () => {
        try {
          removePath(stage);
          return null;
        } catch (error) {
          return {
            cleanup_pending: fs.existsSync(stage) ? stage : null,
            cleanup_error: error instanceof Error ? error.message : String(error),
          };
        }
      },
      rollback,
    };
  } catch (error) {
    rollback();
    throw error;
  }
}

export const PRESERVED = ".mastermind-preserved";

export class WorkflowConflictError extends Error {
  constructor(conflicts) {
    super(`workflow files were left unchanged because they differ from what Mastermind installed: ${
      conflicts.map((conflict) => `${conflict.kind} ${conflict.path}`).join(", ")}`);
    this.conflicts = conflicts;
  }
}

// `share` holds the bundled copies at <share>/agents/<name> and <share>/skills/<name>.
export function moveAsideRecovery(command, share) {
  return `Compare each listed entry with the bundled copy in ${share}, then run ${command} --move-aside `
    + `to move every listed entry into <client root>/${PRESERVED}/<time>/ and install the bundled copies`;
}

function installedState(installed, digest) {
  const entry = lstatIfPresent(installed);
  if (entry === null) return null;
  if (entry.isSymbolicLink()) return { problem: "linked" };
  try {
    return { digest: digest(installed) };
  } catch (error) {
    if (error?.code === "linked" || error?.code === "unsupported_entry") return { problem: error.code };
    throw error;
  }
}

// A local edit, a link and an artifact Mastermind does not own are never
// replaced. Content identical to the bundle is safe to take over: an
// interrupted install and a copy made before manifests existed both look like
// that. `root` is the client directory, `desired` holds the agent and skill names.
export function workflowConflicts(root, previous, desired, share, digest = artifactDigest) {
  const conflicts = [];
  for (const kind of ["agents", "skills"]) {
    const owned = previous?.artifacts[kind] ?? [];
    if (!owned.length && !desired[kind].length) continue;
    checkedDirectory(path.join(root, kind), `${kind} directory`);
    for (const name of [...new Set([...owned, ...desired[kind]])].sort()) {
      const installed = path.join(root, kind, safeName(name, kind));
      const state = installedState(installed, digest);
      if (state === null) continue;
      const bundledPath = desired[kind].includes(name) ? path.join(share, kind, name) : null;
      let problem = state.problem;
      if (!problem) {
        if (bundledPath && state.digest === artifactDigest(bundledPath)) continue;
        if (owned.includes(name) && state.digest === previous.digests[`${kind}/${name}`]) continue;
        problem = owned.includes(name) ? "edited" : "unowned";
      }
      conflicts.push({ kind: problem, artifact: kind, name, path: installed, bundled: bundledPath });
    }
  }
  return conflicts;
}

export function assertPreserved(root, previous, desired, share, digest = artifactDigest) {
  const conflicts = workflowConflicts(root, previous, desired, share, digest);
  if (conflicts.length) throw new WorkflowConflictError(conflicts);
}

// Renames each conflicting entry, never a link target, into a retained
// directory outside skills/ and agents/. Every destination directory level is
// created or checked first, so a linked level stops the run before any move.
// `moved` receives every finished move, so a caller can report them even when
// a later rename fails.
export function preserveConflicts(conflicts, moved, now = new Date()) {
  const stamp = now.toISOString().replace(/[:.]/g, "-");
  const destinations = conflicts.map((conflict) => {
    let directory = path.dirname(path.dirname(conflict.path));
    for (const level of [PRESERVED, stamp, conflict.kind]) {
      directory = path.join(directory, level);
      checkedDirectory(directory, "preserved directory", { create: true });
    }
    return path.join(directory, conflict.name);
  });
  for (const [index, conflict] of conflicts.entries()) {
    const destination = destinations[index];
    if (lstatIfPresent(destination) !== null) {
      throw new Error(`preserved workflow path already exists: ${destination}`);
    }
    fs.renameSync(conflict.path, destination);
    moved.push({ ...conflict, preserved: destination });
  }
}

export function copyAll({
  home = os.homedir(),
  share = DEFAULT_SHARE,
  client = "claude",
  version = packageVersion(),
  profile = null,
} = {}) {
  if (profile !== null) assertProfile(profile);
  const names = expandClients(client);
  const bundle = bundled(share);
  const installs = names.map((name) => {
    const target = targetFor(home, name);
    checkedDirectory(target.root, "root");
    const previous = readManifest(target.manifestPath);
    const selectedProfile = profile ?? manifestProfile(previous);
    const selected = profileBundle(bundle, selectedProfile, share);
    return {
      client: name,
      target,
      previous,
      profile: selectedProfile,
      desired: {
        agents: target.config.agents ? selected.subagents : [],
        skills: selected.skills,
      },
    };
  });

  for (const install of installs) {
    assertPreserved(install.target.root, install.previous, install.desired, share);
    for (const agent of install.desired.agents) {
      artifactDigest(path.join(share, "agents", agent));
    }
    for (const skill of install.desired.skills) {
      artifactDigest(path.join(share, "skills", skill));
    }
  }

  const transactions = [];
  try {
    for (const install of installs) {
      transactions.push(beginClientInstall({
        share,
        version,
        ...install,
      }));
    }
  } catch (error) {
    for (const transaction of transactions.reverse()) transaction.rollback();
    throw error;
  }
  for (const transaction of transactions) {
    const cleanup = transaction.finalize();
    if (cleanup !== null) Object.assign(transaction.result, cleanup);
  }
  return transactions.map((transaction) => transaction.result);
}

export function workflowStatus({
  home = os.homedir(),
  share = DEFAULT_SHARE,
  client = "claude",
  version = packageVersion(),
  profile = null,
} = {}) {
  if (profile !== null) assertProfile(profile);
  const bundle = bundled(share);
  return expandClients(client).map((name) => {
    const target = targetFor(home, name);
    const update = `mastermind update --workflow-only --client ${name}`;
    let manifest;
    let manifestError = null;
    try {
      manifest = readManifest(target.manifestPath);
    } catch (error) {
      manifestError = error.message;
    }
    const selectedProfile = profile ?? manifestProfile(manifest);
    const selected = profileBundle(bundle, selectedProfile, share);
    const expected = {
      agents: target.config.agents ? selected.subagents : [],
      skills: selected.skills,
    };
    const row = {
      client: name,
      root: target.root,
      version,
      profile: selectedProfile,
      installed_version: manifest?.version ?? null,
      manifest: manifestError ? "invalid" : manifest ? "present" : "missing",
      manifest_error: manifestError,
      layout_error: null,
      missing: [],
      drifted: [],
      conflicts: [],
      recovery: [],
      parity: false,
      expected,
    };
    const expectedDigests = {};
    try {
      const rootPresent = checkedDirectory(target.root, "root");
      for (const kind of ["agents", "skills"]) {
        if (kind === "agents" && !target.config.agents) continue;
        const directoryPresent = rootPresent && managedDirectory(target, kind);
        for (const artifact of expected[kind]) {
          const key = `${kind}/${artifact}`;
          expectedDigests[key] = artifactDigest(path.join(share, kind, artifact));
          const installed = directoryPresent
            ? installedState(artifactPath(target, kind, artifact), artifactDigest)
            : null;
          if (installed === null) row.missing.push(key);
          else if (installed.digest !== expectedDigests[key]) row.drifted.push(key);
        }
      }
      if (!manifestError) row.conflicts = workflowConflicts(target.root, manifest, expected, share);
    } catch (error) {
      row.layout_error = error.message;
      row.recovery = error.recovery ?? [];
      return row;
    }
    const manifestMatches =
      manifest?.schema_version === MANIFEST_SCHEMA &&
      manifest?.version === version &&
      manifest?.client === name &&
      manifest?.profile === selectedProfile &&
      JSON.stringify(manifest?.artifacts) === JSON.stringify(expected) &&
      JSON.stringify(manifest?.digests) === JSON.stringify(expectedDigests);
    row.parity = !manifestError && manifestMatches && row.missing.length === 0 && row.drifted.length === 0;
    if (row.conflicts.length) {
      row.recovery = [moveAsideRecovery(update, share)];
    } else if (manifestError) {
      row.recovery = [`Move ${target.manifestPath} out of the way, then run ${update}. Files identical to the bundle are taken over and the others are listed`];
    } else if (!row.parity) {
      row.recovery = [update];
    }
    return row;
  });
}

function registerMcp(client) {
  const wrapper = path.join(HERE, "mastermind.js");
  const result = spawnSync(
    process.execPath,
    [wrapper, "setup", CLIENTS[client].mcpClient, "--scope", "user", "--write"],
    { stdio: "inherit", argv0: process.argv0 },
  );
  return result.status === 0;
}

function completionBox(results, { updated, mcp }) {
  const indent = " ".repeat(10);
  const sep = "    " + dim("─".repeat(60));
  const lines = [
    "",
    `${indent}${green("✓")} ${bold(updated ? "Workflow Update Complete" : "Workflow Installation Complete")}`,
    "",
  ];
  for (const result of results) {
    lines.push(
      `${indent}${result.client}: ${green(result.profile)} profile, ${green(`${result.skills} skills`)} + ${green(`${result.subagents} subagents`)} → ${result.root}`,
    );
    if (result.cleanup_pending) {
      lines.push(
        `${indent}${yellow("⚠")} cleanup pending at ${result.cleanup_pending}: ${result.cleanup_error}`,
      );
    }
    if (!updated && mcp) {
      lines.push(
        `${indent}${mcp[result.client] ? green("✓") : yellow("⚠")} ${result.client} MCP ${mcp[result.client] ? "registered" : "registration failed"}`,
      );
    }
  }
  lines.push(
    "",
    sep,
    "",
    `${indent}${dim("Check parity:")} ${bold("mastermind doctor --workflow --client all")}`,
    `${indent}${dim(REPO)}`,
    "",
  );
  console.log(lines.join("\n"));
}

function listBundled(share = DEFAULT_SHARE, profile = DEFAULT_PROFILE) {
  const selected = profileBundle(bundled(share), profile, share);
  const { subagents, skills } = selected;
  console.log(bold(`\n  ${PKG} — ${profile} profile: ${skills.length} skills + ${subagents.length} Claude subagents\n`));
  console.log(dim("  skills (Claude + Codex)"));
  for (const skill of skills) console.log(`    ${skill}`);
  console.log(dim("\n  subagents (Claude adapter)"));
  for (const agent of subagents) console.log(`    ${agent.replace(/\.md$/, "")}`);
  console.log("");
}

async function confirm(question) {
  if (!process.stdin.isTTY) return true;
  const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
  const answer = await new Promise((resolve) => rl.question(question, resolve));
  rl.close();
  return !/^n/i.test(answer.trim());
}

export function parseArgs(argv) {
  const command = argv[0] ?? "install";
  let client = "claude";
  let json = false;
  let profile = null;
  for (let index = 1; index < argv.length; index += 1) {
    const arg = argv[index];
    if (arg === "--client") {
      client = argv[index + 1];
      if (!client) throw new Error("--client requires claude, codex, or all");
      index += 1;
    } else if (arg === "--profile") {
      profile = argv[index + 1];
      if (!profile) throw new Error(`--profile requires ${PROFILE_NAMES.join(", ")}`);
      assertProfile(profile);
      index += 1;
    } else if (arg === "--json") {
      json = true;
    } else if (arg !== "--workflow") {
      throw new Error(`unknown workflow installer argument: ${arg}`);
    }
  }
  expandClients(client);
  return { command, client, json, profile };
}

export async function main(argv = process.argv.slice(2)) {
  if (argv.length && printHelp(argv[0].startsWith("-") ? ["install", ...argv] : argv)) return 0;
  try {
    const { command, client, json, profile } = parseArgs(argv);
    if (command === "list") {
      listBundled(DEFAULT_SHARE, profile ?? DEFAULT_PROFILE);
      return 0;
    }
    if (command === "doctor") {
      const statuses = workflowStatus({
        client,
        profile,
        home: process.env.MASTERMIND_WORKFLOW_HOME,
      });
      if (json) {
        console.log(JSON.stringify({ schema_version: 1, clients: statuses }, null, 2));
      } else {
        console.log("\nMastermind workflow parity\n");
        for (const status of statuses) {
          console.log(`  ${status.parity ? green("✓") : yellow("⚠")} ${status.client} — ${status.parity ? "current" : "drifted"}`);
          console.log(`    profile ${status.profile}; bundle ${status.version}; installed ${status.installed_version ?? "unknown"}; manifest ${status.manifest}`);
          for (const item of status.missing) console.log(`    missing ${item}`);
          for (const item of status.drifted) console.log(`    drifted ${item}`);
          for (const item of status.conflicts) console.log(`    ${item.kind} ${item.path}`);
          if (status.manifest_error) console.log(`    ${status.manifest_error}`);
          if (status.layout_error) console.log(`    ${status.layout_error}`);
          for (const action of status.recovery) console.log(`    Next: ${action}`);
        }
        console.log("");
      }
      return statuses.every((status) => status.parity) ? 0 : 1;
    }
    if (!new Set(["install", "update"]).has(command)) {
      throw new Error(`unknown workflow command: ${command}`);
    }

    if (command === "install") {
      const names = expandClients(client).join(" + ");
      const profileLabel = profile ?? "installed profile (core when new)";
      const ok = await confirm(
        `\n  Install the ${green(profileLabel)} Mastermind workflow for ${green(names)} and register MCP? ${dim("[Y/n]")} `,
      );
      if (!ok) {
        console.log(dim("  Aborted — nothing written."));
        return 0;
      }
    }

    const results = copyAll({
      client,
      profile,
      home: process.env.MASTERMIND_WORKFLOW_HOME,
    });
    const mcp = {};
    if (command === "install") {
      for (const result of results) mcp[result.client] = registerMcp(result.client);
    }
    completionBox(results, { updated: command === "update", mcp });
    return command === "install" && Object.values(mcp).some((registered) => !registered) ? 1 : 0;
  } catch (error) {
    console.error(`mastermind workflow: ${error.message}`);
    for (const action of error.recovery ?? []) console.error(`Next: ${action}`);
    if (error instanceof WorkflowConflictError) {
      console.error(`Next: ${moveAsideRecovery("mastermind update --workflow-only", DEFAULT_SHARE)}`);
    }
    return 1;
  }
}

if (process.argv[1] && fs.existsSync(process.argv[1]) && fs.realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  process.exit(await main());
}
