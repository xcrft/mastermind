import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  PROFILE_NAMES,
  bundled,
  copyAll,
  parseArgs,
  profileBundle,
  readManifest,
  workflowStatus,
} from "../bin/install.js";

const TEST_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(TEST_DIR, "../../..");

function fixture() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mastermind-installer-"));
  const home = path.join(root, "home");
  const share = path.join(root, "share");
  fs.mkdirSync(path.join(share, "agents"), { recursive: true });
  fs.mkdirSync(path.join(share, "skills", "alpha"), { recursive: true });
  fs.writeFileSync(path.join(share, "agents", "mastermind-one.md"), "one\n");
  fs.writeFileSync(path.join(share, "skills", "alpha", "SKILL.md"), "alpha\n");
  return {
    root,
    home,
    share,
    cleanup() {
      fs.rmSync(root, { recursive: true, force: true });
    },
  };
}

function findSkillDirs(root) {
  const found = [];
  for (const entry of fs.readdirSync(root, { withFileTypes: true })) {
    if (!entry.isDirectory()) continue;
    const directory = path.join(root, entry.name);
    if (fs.existsSync(path.join(directory, "SKILL.md"))) found.push(directory);
    else found.push(...findSkillDirs(directory));
  }
  return found;
}

function completeFixture() {
  const f = fixture();
  fs.rmSync(f.share, { recursive: true, force: true });
  fs.mkdirSync(path.join(f.share, "agents"), { recursive: true });
  fs.mkdirSync(path.join(f.share, "skills"), { recursive: true });
  for (const entry of fs.readdirSync(path.join(REPO_ROOT, "agents", "subagents"))) {
    if (!entry.endsWith(".md")) continue;
    fs.copyFileSync(
      path.join(REPO_ROOT, "agents", "subagents", entry),
      path.join(f.share, "agents", entry),
    );
  }
  for (const source of findSkillDirs(path.join(REPO_ROOT, "skills"))) {
    fs.cpSync(source, path.join(f.share, "skills", path.basename(source)), {
      recursive: true,
    });
  }
  return f;
}

function manifestPath(f, client) {
  return path.join(f.home, client === "claude" ? ".claude" : ".codex", ".mastermind-workflow.json");
}

test("update reconciles owned artifacts and preserves unrelated client files", () => {
  const f = fixture();
  try {
    copyAll({ home: f.home, share: f.share, client: "claude", version: "1.0.0", profile: "full" });
    const claude = path.join(f.home, ".claude");
    fs.mkdirSync(path.join(claude, "skills", "user-skill"), { recursive: true });
    fs.writeFileSync(path.join(claude, "skills", "user-skill", "SKILL.md"), "user\n");
    fs.writeFileSync(path.join(claude, "agents", "user-agent.md"), "user\n");

    fs.rmSync(path.join(f.share, "agents", "mastermind-one.md"));
    fs.writeFileSync(path.join(f.share, "agents", "mastermind-two.md"), "two\n");
    fs.writeFileSync(path.join(f.share, "skills", "alpha", "SKILL.md"), "alpha v2\n");
    copyAll({ home: f.home, share: f.share, client: "claude", version: "2.0.0" });

    assert.equal(fs.existsSync(path.join(claude, "agents", "mastermind-one.md")), false);
    assert.equal(fs.readFileSync(path.join(claude, "agents", "mastermind-two.md"), "utf8"), "two\n");
    assert.equal(fs.readFileSync(path.join(claude, "skills", "alpha", "SKILL.md"), "utf8"), "alpha v2\n");
    assert.equal(fs.readFileSync(path.join(claude, "skills", "user-skill", "SKILL.md"), "utf8"), "user\n");
    assert.equal(fs.readFileSync(path.join(claude, "agents", "user-agent.md"), "utf8"), "user\n");

    const manifest = readManifest(path.join(claude, ".mastermind-workflow.json"));
    assert.deepEqual(manifest.artifacts.agents, ["mastermind-two.md"]);
    assert.deepEqual(manifest.artifacts.skills, ["alpha"]);
    assert.equal(manifest.schema_version, 2);
    assert.equal(manifest.profile, "full");
    assert.match(manifest.digests["skills/alpha"], /^[0-9a-f]{64}$/);
    assert.equal(workflowStatus({ home: f.home, share: f.share, client: "claude", version: "2.0.0" })[0].parity, true);
  } finally {
    f.cleanup();
  }
});

test("Codex adapter installs skills without Claude subagents", () => {
  const f = fixture();
  try {
    const [result] = copyAll({ home: f.home, share: f.share, client: "codex", version: "1.0.0", profile: "full" });
    assert.equal(result.subagents, 0);
    assert.equal(fs.existsSync(path.join(f.home, ".codex", "skills", "alpha", "SKILL.md")), true);
    assert.equal(fs.existsSync(path.join(f.home, ".codex", "agents")), false);
    assert.equal(workflowStatus({ home: f.home, share: f.share, client: "codex", version: "1.0.0" })[0].parity, true);
  } finally {
    f.cleanup();
  }
});

test("document graph helper and reference ship to both clients and participate in drift checks", () => {
  const f = completeFixture();
  try {
    for (const client of ["claude", "codex"]) {
      copyAll({ home: f.home, share: f.share, client, version: "1.0.0", profile: "core" });
      const relative = "skills/mastermind-project-history";
      const installed = path.join(f.home, `.${client}`, relative);
      const source = path.join(f.share, relative);
      for (const file of ["scripts/document_graph.py", "references/document-evidence-graph.md"]) {
        assert.equal(
          fs.readFileSync(path.join(installed, file), "utf8"),
          fs.readFileSync(path.join(source, file), "utf8"),
        );
      }
      fs.appendFileSync(path.join(installed, "scripts/document_graph.py"), "\n# local edit\n");
      assert.deepEqual(
        workflowStatus({ home: f.home, share: f.share, client, version: "1.0.0" })[0].drifted,
        [relative],
      );
    }
  } finally {
    f.cleanup();
  }
});

test("invalid ownership manifest fails before replacing installed files", () => {
  const f = fixture();
  try {
    copyAll({ home: f.home, share: f.share, client: "claude", version: "1.0.0", profile: "full" });
    const claude = path.join(f.home, ".claude");
    fs.writeFileSync(path.join(claude, ".mastermind-workflow.json"), "not json\n");
    fs.writeFileSync(path.join(f.share, "agents", "mastermind-one.md"), "replacement\n");
    assert.throws(
      () => copyAll({ home: f.home, share: f.share, client: "claude", version: "2.0.0" }),
      /invalid workflow manifest/,
    );
    assert.equal(fs.readFileSync(path.join(claude, "agents", "mastermind-one.md"), "utf8"), "one\n");
  } finally {
    f.cleanup();
  }
});

test("installer rejects a symlinked managed directory without touching its target", () => {
  const f = fixture();
  try {
    const claude = path.join(f.home, ".claude");
    const outside = path.join(f.root, "outside-skills");
    fs.mkdirSync(path.join(outside, "alpha"), { recursive: true });
    fs.writeFileSync(path.join(outside, "alpha", "SKILL.md"), "external\n");
    fs.mkdirSync(claude, { recursive: true });
    fs.symlinkSync(outside, path.join(claude, "skills"), "dir");

    assert.throws(
      () => copyAll({ home: f.home, share: f.share, client: "claude", version: "1.0.0", profile: "full" }),
      /skills directory cannot be a symbolic link/,
    );
    assert.equal(fs.readFileSync(path.join(outside, "alpha", "SKILL.md"), "utf8"), "external\n");
    assert.equal(fs.existsSync(path.join(claude, ".mastermind-workflow.json")), false);
    assert.equal(fs.existsSync(path.join(claude, "agents")), false);
  } finally {
    f.cleanup();
  }
});

test("installer rejects a bundle skill without a regular SKILL manifest before writing", () => {
  const f = fixture();
  try {
    fs.mkdirSync(path.join(f.share, "skills", "incomplete"));

    assert.throws(
      () => copyAll({ home: f.home, share: f.share, client: "claude", version: "1.0.0", profile: "full" }),
      /workflow bundle skill incomplete must contain a regular SKILL\.md/,
    );
    assert.equal(fs.existsSync(path.join(f.home, ".claude")), false);
  } finally {
    f.cleanup();
  }
});

test("bundle rejects names that are unsafe on another supported platform", () => {
  for (const name of ["back\\slash", "aux", "skill:bad", "trailing."]) {
    const f = fixture();
    try {
      fs.mkdirSync(path.join(f.share, "skills", name));

      assert.throws(
        () => bundled(f.share),
        /unsafe skill name in workflow bundle/,
        name,
      );
    } finally {
      f.cleanup();
    }
  }
});

test("workflow profiles reject linked skills absent from the bundle", () => {
  const f = fixture();
  try {
    fs.writeFileSync(path.join(f.share, "skills", "alpha", "SKILL.md"), "[[missing-skill]]\n");

    assert.throws(
      () => profileBundle(bundled(f.share), "full", f.share),
      /workflow bundle skill alpha references missing skill missing-skill/,
    );
  } finally {
    f.cleanup();
  }
});

test("newer manifest schemas fail before replacing installed files", () => {
  const f = fixture();
  try {
    copyAll({ home: f.home, share: f.share, client: "claude", version: "1.0.0", profile: "full" });
    const claude = path.join(f.home, ".claude");
    const manifest = JSON.parse(
      fs.readFileSync(path.join(claude, ".mastermind-workflow.json"), "utf8"),
    );
    manifest.schema_version = 3;
    fs.writeFileSync(
      path.join(claude, ".mastermind-workflow.json"),
      `${JSON.stringify(manifest, null, 2)}\n`,
    );
    fs.writeFileSync(path.join(f.share, "agents", "mastermind-one.md"), "replacement\n");

    assert.throws(
      () => copyAll({ home: f.home, share: f.share, client: "claude", version: "2.0.0" }),
      /unsupported workflow manifest/,
    );
    assert.equal(fs.readFileSync(path.join(claude, "agents", "mastermind-one.md"), "utf8"), "one\n");
  } finally {
    f.cleanup();
  }
});

test("doctor detects installed content tampering", () => {
  const f = fixture();
  try {
    copyAll({ home: f.home, share: f.share, client: "codex", version: "1.0.0", profile: "full" });
    fs.writeFileSync(
      path.join(f.home, ".codex", "skills", "alpha", "SKILL.md"),
      "tampered\n",
    );
    const [status] = workflowStatus({
      home: f.home,
      share: f.share,
      client: "codex",
      version: "1.0.0",
    });
    assert.equal(status.parity, false);
    assert.deepEqual(status.drifted, ["skills/alpha"]);
  } finally {
    f.cleanup();
  }
});

test("workflow profiles are bounded and closed over linked skills", () => {
  const f = completeFixture();
  try {
    const bundle = bundled(f.share);
    const profiles = Object.fromEntries(
      PROFILE_NAMES.map((profile) => [profile, profileBundle(bundle, profile, f.share)]),
    );

    const labSkills = ["mastermind-lab-ledger", "mastermind-lab-rescore"];
    assert.deepEqual(PROFILE_NAMES, ["core", "frontend", "security", "lab", "full"]);
    assert.equal(bundle.skills.length, 34);
    assert.equal(profiles.core.skills.length, 23);
    assert.equal(profiles.frontend.skills.length, 24);
    assert.equal(profiles.security.skills.length, 28);
    assert.equal(profiles.lab.skills.length, 25);
    assert.equal(profiles.full.skills.length, 34);
    assert.deepEqual(profiles.full.skills, bundle.skills);
    assert.deepEqual(profiles.frontend.subagents, bundle.subagents);
    assert.deepEqual(profiles.security.subagents, bundle.subagents);
    assert.deepEqual(profiles.lab.subagents, bundle.subagents);
    for (const skill of profiles.core.skills) {
      assert.equal(profiles.frontend.skills.includes(skill), true, skill);
      assert.equal(profiles.security.skills.includes(skill), true, skill);
      assert.equal(profiles.lab.skills.includes(skill), true, skill);
    }
    for (const skill of labSkills) {
      assert.equal(profiles.lab.skills.includes(skill), true, skill);
      assert.equal(profiles.full.skills.includes(skill), true, skill);
      for (const profile of ["core", "frontend", "security"]) {
        assert.equal(profiles[profile].skills.includes(skill), false, `${profile} installs ${skill}`);
      }
    }
    const router = fs.readFileSync(
      path.join(REPO_ROOT, "agents", "claude-md", "mastermind-workflow.md"),
      "utf8",
    );
    for (const [, skill] of router.matchAll(/\[\[([a-z0-9-]+)\]\]/g)) {
      assert.equal(profiles.core.skills.includes(skill), true, `router links ${skill} outside core`);
    }

    fs.appendFileSync(
      path.join(f.share, "skills", "mastermind-project-map", "SKILL.md"),
      "\n[[mastermind-prompt-refiner]]\n",
    );
    assert.throws(
      () => profileBundle(bundle, "core", f.share),
      /profile core is not closed.*mastermind-prompt-refiner/,
    );
  } finally {
    f.cleanup();
  }
});

test("fresh installs ship the core handoff and doctor resolves both client profiles", () => {
  const f = completeFixture();
  try {
    for (const client of ["claude", "codex"]) {
      const options = { home: f.home, share: f.share, client, version: "1.0.0" };
      const [result] = copyAll(options);
      const manifest = readManifest(manifestPath(f, client));
      const [status] = workflowStatus(options);

      assert.equal(result.profile, "core");
      assert.equal(result.skills, 23);
      assert.equal(manifest.schema_version, 2);
      assert.equal(manifest.profile, "core");
      assert.equal(manifest.artifacts.skills.includes("mastermind-agent-handoff"), true);
      const relative = path.join("skills", "mastermind-agent-handoff");
      for (const file of ["SKILL.md", "agents/openai.yaml"]) {
        assert.equal(
          fs.readFileSync(path.join(f.home, `.${client}`, relative, file), "utf8"),
          fs.readFileSync(path.join(f.share, relative, file), "utf8"),
        );
      }
      assert.equal(
        fs.existsSync(path.join(f.home, `.${client}`, "skills", "mastermind-product-intake")),
        true,
      );
      assert.equal(
        fs.existsSync(path.join(f.home, `.${client}`, "skills", "mastermind-prompt-refiner")),
        false,
      );
      assert.equal(status.profile, "core");
      assert.equal(status.parity, true);
    }
  } finally {
    f.cleanup();
  }
});

test("legacy manifests migrate as full without silently dropping skills", () => {
  const f = completeFixture();
  try {
    copyAll({
      home: f.home,
      share: f.share,
      client: "claude",
      version: "1.0.0",
      profile: "full",
    });
    const current = readManifest(manifestPath(f, "claude"));
    const { profile: _profile, ...legacy } = current;
    legacy.schema_version = 1;
    fs.writeFileSync(manifestPath(f, "claude"), `${JSON.stringify(legacy, null, 2)}\n`);

    const [result] = copyAll({
      home: f.home,
      share: f.share,
      client: "claude",
      version: "2.0.0",
    });
    const migrated = readManifest(manifestPath(f, "claude"));

    assert.equal(result.profile, "full");
    assert.equal(result.skills, 34);
    assert.equal(migrated.schema_version, 2);
    assert.equal(migrated.profile, "full");
    assert.equal(migrated.artifacts.skills.length, 34);
  } finally {
    f.cleanup();
  }
});

test("explicit profile switches reconcile owned skills and preserve user files", () => {
  const f = completeFixture();
  try {
    copyAll({
      home: f.home,
      share: f.share,
      client: "claude",
      version: "1.0.0",
      profile: "full",
    });
    const userSkill = path.join(f.home, ".claude", "skills", "user-skill");
    fs.mkdirSync(userSkill, { recursive: true });
    fs.writeFileSync(path.join(userSkill, "SKILL.md"), "user\n");

    const [core] = copyAll({
      home: f.home,
      share: f.share,
      client: "claude",
      version: "2.0.0",
      profile: "core",
    });
    assert.equal(core.skills, 23);
    assert.equal(
      fs.existsSync(path.join(f.home, ".claude", "skills", "mastermind-prompt-refiner")),
      false,
    );
    assert.equal(fs.readFileSync(path.join(userSkill, "SKILL.md"), "utf8"), "user\n");

    const [frontend] = copyAll({
      home: f.home,
      share: f.share,
      client: "claude",
      version: "3.0.0",
      profile: "frontend",
    });
    assert.equal(frontend.skills, 24);
    assert.equal(
      fs.existsSync(
        path.join(f.home, ".claude", "skills", "mastermind-design-intake"),
      ),
      true,
    );

    const [security] = copyAll({
      home: f.home,
      share: f.share,
      client: "claude",
      version: "4.0.0",
      profile: "security",
    });
    assert.equal(security.skills, 28);
    assert.equal(readManifest(manifestPath(f, "claude")).profile, "security");
    assert.equal(
      fs.existsSync(
        path.join(f.home, ".claude", "skills", "mastermind-design-intake"),
      ),
      false,
    );
    assert.equal(
      fs.existsSync(
        path.join(f.home, ".claude", "skills", "mastermind-agent-security-review"),
      ),
      true,
    );
    assert.equal(fs.readFileSync(path.join(userSkill, "SKILL.md"), "utf8"), "user\n");

    const skillsRoot = path.join(f.home, ".claude", "skills");
    const ledgerFiles = ["scripts/lab_ledger.py", "references/question-card.md"];
    const [lab] = copyAll({
      home: f.home,
      share: f.share,
      client: "claude",
      version: "5.0.0",
      profile: "lab",
    });
    assert.equal(lab.skills, 25);
    assert.equal(readManifest(manifestPath(f, "claude")).profile, "lab");
    for (const file of ledgerFiles) {
      assert.equal(fs.existsSync(path.join(skillsRoot, "mastermind-lab-ledger", file)), true, file);
    }
    assert.equal(fs.existsSync(path.join(skillsRoot, "mastermind-lab-rescore", "SKILL.md")), true);
    assert.equal(fs.existsSync(path.join(skillsRoot, "mastermind-agent-security-review")), false);

    copyAll({ home: f.home, share: f.share, client: "claude", version: "6.0.0", profile: "core" });
    assert.equal(fs.existsSync(path.join(skillsRoot, "mastermind-lab-ledger")), false);
    assert.equal(fs.existsSync(path.join(skillsRoot, "mastermind-lab-rescore")), false);
    assert.equal(fs.readFileSync(path.join(userSkill, "SKILL.md"), "utf8"), "user\n");
  } finally {
    f.cleanup();
  }
});

test("client all preserves each installed profile when no override is given", () => {
  const f = completeFixture();
  try {
    copyAll({
      home: f.home,
      share: f.share,
      client: "claude",
      version: "1.0.0",
      profile: "frontend",
    });
    copyAll({
      home: f.home,
      share: f.share,
      client: "codex",
      version: "1.0.0",
      profile: "security",
    });

    const results = copyAll({
      home: f.home,
      share: f.share,
      client: "all",
      version: "2.0.0",
    });
    assert.deepEqual(
      results.map(({ client, profile, skills }) => ({ client, profile, skills })),
      [
        { client: "claude", profile: "frontend", skills: 24 },
        { client: "codex", profile: "security", skills: 28 },
      ],
    );
    assert.equal(
      workflowStatus({
        home: f.home,
        share: f.share,
        client: "all",
        version: "2.0.0",
      }).every((status) => status.parity),
      true,
    );
  } finally {
    f.cleanup();
  }
});

test("client all rolls back an earlier client when a later client fails", () => {
  const f = completeFixture();
  try {
    copyAll({
      home: f.home,
      share: f.share,
      client: "claude",
      version: "1.0.0",
      profile: "full",
    });
    const claude = path.join(f.home, ".claude");
    const userFile = path.join(claude, "skills", "user-skill", "SKILL.md");
    fs.mkdirSync(path.dirname(userFile), { recursive: true });
    fs.writeFileSync(userFile, "user\n");
    const beforeManifest = fs.readFileSync(manifestPath(f, "claude"), "utf8");
    const beforeAgent = fs.readFileSync(
      path.join(claude, "agents", "mastermind-researcher.md"),
      "utf8",
    );
    fs.writeFileSync(path.join(f.home, ".codex"), "blocks directory creation\n");

    assert.throws(
      () =>
        copyAll({
          home: f.home,
          share: f.share,
          client: "all",
          version: "2.0.0",
          profile: "core",
        }),
      /workflow root must be a directory|EEXIST|ENOTDIR/,
    );

    assert.equal(fs.readFileSync(manifestPath(f, "claude"), "utf8"), beforeManifest);
    assert.equal(
      fs.readFileSync(path.join(claude, "agents", "mastermind-researcher.md"), "utf8"),
      beforeAgent,
    );
    assert.equal(
      fs.existsSync(path.join(claude, "skills", "mastermind-prompt-refiner")),
      true,
    );
    assert.equal(fs.readFileSync(userFile, "utf8"), "user\n");
    assert.deepEqual(
      fs.readdirSync(claude).filter((name) => name.startsWith(".mastermind-stage-")),
      [],
    );
  } finally {
    f.cleanup();
  }
});

test("committed installs report recoverable cleanup failures without rolling back", () => {
  const f = completeFixture();
  const originalRmSync = fs.rmSync;
  try {
    copyAll({
      home: f.home,
      share: f.share,
      client: "claude",
      version: "1.0.0",
      profile: "full",
    });
    let injected = false;
    fs.rmSync = (target, options) => {
      if (!injected && path.basename(String(target)).startsWith(".mastermind-stage-")) {
        injected = true;
        throw new Error("injected finalization failure");
      }
      return originalRmSync(target, options);
    };

    const [result] = copyAll({
      home: f.home,
      share: f.share,
      client: "claude",
      version: "2.0.0",
      profile: "core",
    });
    const manifest = readManifest(manifestPath(f, "claude"));

    assert.equal(injected, true);
    assert.equal(result.profile, "core");
    assert.match(result.cleanup_error, /injected finalization failure/);
    assert.equal(fs.existsSync(result.cleanup_pending), true);
    assert.equal(
      fs.existsSync(path.join(result.cleanup_pending, "backup", "manifest.json")),
      true,
    );
    assert.equal(manifest.version, "2.0.0");
    assert.equal(manifest.profile, "core");
  } finally {
    fs.rmSync = originalRmSync;
    f.cleanup();
  }
});

test("profile arguments are explicit and validated", () => {
  assert.deepEqual(parseArgs(["install"]), {
    command: "install",
    client: "claude",
    json: false,
    profile: null,
  });
  assert.deepEqual(parseArgs(["update", "--client", "all", "--profile", "frontend"]), {
    command: "update",
    client: "all",
    json: false,
    profile: "frontend",
  });
  assert.throws(() => parseArgs(["install", "--profile"]), /--profile requires/);
  assert.throws(() => parseArgs(["install", "--profile", "unknown"]), /unsupported workflow profile/);
});

test("install keeps an edited owned skill and an unowned one with the same name", () => {
  for (const kind of ["edited", "unowned"]) {
    const f = completeFixture();
    try {
      const skill = path.join(f.home, ".claude", "skills", "mastermind-task-planning");
      if (kind === "edited") {
        copyAll({ home: f.home, share: f.share, client: "claude", version: "1.0.0" });
        fs.writeFileSync(path.join(skill, "SKILL.md"), "my change\n");
      } else {
        fs.mkdirSync(skill, { recursive: true });
        fs.writeFileSync(path.join(skill, "SKILL.md"), "my change\n");
      }
      fs.writeFileSync(path.join(skill, "mine.txt"), "mine\n");
      const manifest = manifestPath(f, "claude");
      const before = fs.existsSync(manifest) ? fs.readFileSync(manifest, "utf8") : null;

      assert.throws(
        () => copyAll({ home: f.home, share: f.share, client: "claude", version: "2.0.0" }),
        (error) => error.conflicts.length === 1 && error.conflicts[0].kind === kind && error.conflicts[0].path === skill,
      );
      assert.equal(fs.readFileSync(path.join(skill, "SKILL.md"), "utf8"), "my change\n");
      assert.equal(fs.readFileSync(path.join(skill, "mine.txt"), "utf8"), "mine\n");
      assert.equal(fs.existsSync(manifest) ? fs.readFileSync(manifest, "utf8") : null, before);
    } finally {
      f.cleanup();
    }
  }
});

test("Finder and Python debris inside an installed skill is neither drift nor an edit", () => {
  const f = completeFixture();
  try {
    copyAll({ home: f.home, share: f.share, client: "claude", version: "1.0.0" });
    const skill = path.join(f.home, ".claude", "skills", "mastermind-task-planning");
    fs.writeFileSync(path.join(skill, ".DS_Store"), "finder\n");
    fs.mkdirSync(path.join(skill, "__pycache__"));
    fs.writeFileSync(path.join(skill, "__pycache__", "helper.cpython-312.pyc"), "bytecode\n");
    const [status] = workflowStatus({ home: f.home, share: f.share, client: "claude", version: "1.0.0" });
    assert.equal(status.parity, true, JSON.stringify(status));
    copyAll({ home: f.home, share: f.share, client: "claude", version: "2.0.0" });
  } finally {
    f.cleanup();
  }
});

test("doctor reports a linked skills directory as a row with a next step", () => {
  const f = fixture();
  try {
    copyAll({ home: f.home, share: f.share, client: "claude", version: "1.0.0", profile: "full" });
    const skills = path.join(f.home, ".claude", "skills");
    const dotfiles = path.join(f.root, "dotfiles-skills");
    fs.renameSync(skills, dotfiles);
    fs.symlinkSync(dotfiles, skills, "dir");
    const [status] = workflowStatus({ home: f.home, share: f.share, client: "claude", version: "1.0.0" });
    assert.equal(status.parity, false);
    assert.match(status.layout_error, /skills directory cannot be a symbolic link/);
    assert.match(status.recovery[0], /Replace the symbolic link .* with a regular directory/);
  } finally {
    f.cleanup();
  }
});

test("install takes over bundle-identical copies and ignores directories it never writes", () => {
  const f = completeFixture();
  try {
    const skill = "mastermind-task-planning";
    fs.cpSync(path.join(f.share, "skills", skill), path.join(f.home, ".claude", "skills", skill), {
      recursive: true,
    });
    copyAll({ home: f.home, share: f.share, client: "claude", version: "1.0.0" });
    assert.ok(readManifest(manifestPath(f, "claude")).artifacts.skills.includes(skill));

    // An install that stopped before writing its manifest leaves new content
    // under old digests. Running it again must finish the install.
    const manifest = JSON.parse(fs.readFileSync(manifestPath(f, "claude"), "utf8"));
    manifest.digests[`skills/${skill}`] = "0".repeat(64);
    fs.writeFileSync(manifestPath(f, "claude"), `${JSON.stringify(manifest)}\n`);
    copyAll({ home: f.home, share: f.share, client: "claude", version: "1.0.0" });

    const outside = path.join(f.root, "dotfiles-agents");
    fs.mkdirSync(outside);
    fs.mkdirSync(path.join(f.home, ".codex"), { recursive: true });
    fs.symlinkSync(outside, path.join(f.home, ".codex", "agents"), "dir");
    copyAll({ home: f.home, share: f.share, client: "codex", version: "1.0.0" });
  } finally {
    f.cleanup();
  }
});
