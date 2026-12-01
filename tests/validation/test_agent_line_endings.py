"""Agent markdown must stay LF even when core.autocrlf=true."""

from __future__ import annotations

import subprocess
import tempfile
import unittest
from pathlib import Path

import shutil

ROOT = Path(__file__).resolve().parents[2]
AGENT = ROOT / "agents/subagents/mastermind-auditor.md"
ATTRIBUTES = ROOT / ".gitattributes"
SOURCE_GLOB = "agents/subagents/*.md text eol=lf"
EMBEDDED_GLOB = "mcp/servers/mmcg/embedded/workflow-agents/*.md text eol=lf"


def git(cwd: Path, *args: str) -> None:
    subprocess.run(
        ["git", *args],
        cwd=cwd,
        check=True,
        capture_output=True,
        text=True,
    )


def init_repo(repo: Path) -> None:
    git(repo, "init", "-q")
    git(repo, "config", "user.name", "verify")
    git(repo, "config", "user.email", "verify@example.com")
    git(repo, "config", "commit.gpgsign", "false")
    git(repo, "config", "core.autocrlf", "true")


class AgentLineEndingTests(unittest.TestCase):
    def test_gitattributes_force_lf_for_bundled_agent_markdown(self):
        text = ATTRIBUTES.read_text(encoding="utf-8")
        self.assertIn(SOURCE_GLOB, text)
        self.assertIn(EMBEDDED_GLOB, text)

    def test_autocrlf_true_clone_keeps_official_agent_bytes_as_lf(self):
        official = AGENT.read_bytes()
        self.assertNotIn(b"\r", official)
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            repo = tmp / "repo"
            (repo / "agents/subagents").mkdir(parents=True)
            (repo / "mcp/servers/mmcg/embedded/workflow-agents").mkdir(parents=True)
            shutil.copy(AGENT, repo / "agents/subagents/mastermind-auditor.md")
            shutil.copy(
                AGENT,
                repo / "mcp/servers/mmcg/embedded/workflow-agents/mastermind-auditor.md",
            )
            shutil.copy(ATTRIBUTES, repo / ".gitattributes")
            init_repo(repo)
            git(repo, "add", ".")
            git(repo, "commit", "-q", "-m", "seed")
            clone = tmp / "clone"
            subprocess.run(
                ["git", "-c", "core.autocrlf=true", "clone", "-q", str(repo), str(clone)],
                check=True,
                capture_output=True,
                text=True,
            )
            for relative in (
                "agents/subagents/mastermind-auditor.md",
                "mcp/servers/mmcg/embedded/workflow-agents/mastermind-auditor.md",
            ):
                data = (clone / relative).read_bytes()
                self.assertNotIn(b"\r\n", data, relative)
                self.assertEqual(data, official, relative)

    def test_without_the_gitattributes_globs_autocrlf_checks_out_crlf(self):
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            repo = tmp / "repo"
            (repo / "agents/subagents").mkdir(parents=True)
            shutil.copy(AGENT, repo / "agents/subagents/mastermind-auditor.md")
            attributes = ATTRIBUTES.read_text(encoding="utf-8")
            (repo / ".gitattributes").write_text(
                attributes.replace(SOURCE_GLOB, "").replace(EMBEDDED_GLOB, ""),
                encoding="utf-8",
            )
            init_repo(repo)
            git(repo, "add", ".")
            git(repo, "commit", "-q", "-m", "seed")
            clone = tmp / "clone"
            subprocess.run(
                ["git", "-c", "core.autocrlf=true", "clone", "-q", str(repo), str(clone)],
                check=True,
                capture_output=True,
                text=True,
            )
            data = (clone / "agents/subagents/mastermind-auditor.md").read_bytes()
            self.assertIn(
                b"\r\n",
                data,
                "dropping the eol=lf globs must let autocrlf=true check out CRLF",
            )


if __name__ == "__main__":
    unittest.main()
