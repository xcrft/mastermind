#!/usr/bin/env bash
# Run before npm pack. Stage every skill here so installers can select a profile offline.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SHARE="$REPO_ROOT/npm/mastermind/share"

rm -rf "$SHARE"
mkdir -p "$SHARE/agents" "$SHARE/skills"

# Subagents — flat `.md` files.
cp "$REPO_ROOT"/agents/subagents/*.md "$SHARE/agents/"

# Stage every skill automatically so profile definitions cannot hide a missing
# package artifact.
while IFS= read -r skill_md; do
  src="$(dirname "$skill_md")"
  cp -R "$src" "$SHARE/skills/$(basename "$src")"
done < <(find "$REPO_ROOT/skills" -name SKILL.md | sort)

# Python can leave bytecode beside canonical skill sources while local checks
# run. Those caches are machine-specific implementation debris, not workflow
# artifacts, so remove them after copying rather than shipping them in npm.
find "$SHARE/skills" -type d -name __pycache__ -prune -exec rm -rf {} +
find "$SHARE/skills" -type f \( -name '*.pyc' -o -name '*.pyo' \) -delete

agents_n=$(find "$SHARE/agents" -name '*.md' | wc -l | tr -d ' ')
skills_n=$(find "$SHARE/skills" -mindepth 1 -maxdepth 1 -type d | wc -l | tr -d ' ')
if [ "$agents_n" -eq 0 ] || [ "$skills_n" -eq 0 ]; then
  echo "ERROR: staged $agents_n subagents + $skills_n skills — discovery found nothing" >&2
  exit 1
fi
echo "staged $agents_n subagents + $skills_n skills → npm/mastermind/share/"
