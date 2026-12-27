# Scripts

Run these commands from the repository root. Start with `just bootstrap`
to install the pinned Python dependencies.

| Purpose | Command |
|---|---|
| All checks required before a push | `just check` |
| Pre-release checks, including native npm installation and a Cargo dry run | `just release-check` |
| Rust tests on Linux in Docker, from committed `HEAD` | `just test-linux` |
| Repository contracts | `just validate` |
| Python tests and the eval corpus check, see [tests](../tests/README.md) | `just eval-harness` |
| Native npm tarball smoke | `just npm-smoke-native` |
| Index benchmark | `just benchmark-index` |

## Repository validator

Run `just validate` to check documentation and packaging without compiling
Rust, installing npm packages or calling a model. Exit code 1 means at least
one error. Warnings alone return 0.

| If the check fails on | Look at |
|---|---|
| Markdown links | Relative file paths and `[[skill-name]]` references. The validator skips fenced examples, templates and local build files. Check heading anchors separately |
| Template copies | Edit the original under `agents/claude-md/` and run `just sync-templates` |
| Agent definitions | Top-level tools, model, turn limits and MCP permissions |
| Skills | Names, adapters, examples, catalogue entries and bundle contents |
| Descriptions | At most 300 characters. Start the trigger and the `Not for` referral within the first 200 |
| Shared instructions | Each file in `UNTRUSTED_CONTENT_COVERED` needs [the canonical paragraph](../agents/blocks/untrusted-content.md) exactly once, outside fences and comments. Keep it out of other roles |
| Evaluation fixtures | Every case needs source files. Keep explanations in fixture READMEs so the source gives no answers away |
| Public interfaces | Tool names and counts, schemas and who writes each report |
| CI and packaging | Action pins, required checks, deployment jobs, the Rust channel, platform packages, versions and README badges |

## Cutting a release

Start with a clean `main` checkout whose CI has passed. You need Docker,
an authenticated `gh` session, permission to push the release commit and
tags, and eligible reviewers for `prod` and `npm-prod`.

1. Read [Unreleased](../CHANGELOG.md#unreleased). Choose a new version.
   An incompatible change to a command, schema, file format or workflow
   requires a major release. Enter the version without a `v` prefix.

   ```bash
   read -r -p "Release version (MAJOR.MINOR.PATCH): " VERSION
   just bump "$VERSION"
   git diff
   ```

   Check the release notes, dates and version changes. If the files disagree,
   fix the entries listed in [release_version.py](release_version.py) first.

2. Commit only the release changes. Check that the staged diff matches your
   review. Docker tests the committed files on a case-sensitive filesystem.

   ```bash
   git add -u
   git diff --cached --stat
   git commit -m "Release $VERSION"
   just release-check
   just test-linux
   ```

3. Once both checks pass, push the commit and prepare the tags.

   ```bash
   git push origin main
   just release-tags "$VERSION"
   ```

   `release-tags` checks that `HEAD` matches `origin/main`. It waits for push CI
   and a dry run of each publish workflow before creating the two local tags.
   Running it again on the same commit reuses the same runs. Each stage has
   a two-hour limit, adjustable with `CI_WAIT_SECONDS`.

4. **Pushing the tags starts publication.** Check the commit and version
   before pushing both tags together.

   ```bash
   git push origin "mmcg-v$VERSION" "npm-v$VERSION"
   ```

5. Approve the `prod` and `npm-prod` deployments. Wait for the install tests
   against crates.io and npm. The npm workflow creates the GitHub release
   with the corresponding changelog entry.

### Where to look first

Check job status and read the first failed step on the release commit.

```bash
run_id=$(gh run list --commit "$(git rev-parse HEAD)" --workflow ci-mmcg.yml \
  --limit 1 --json databaseId --jq '.[0].databaseId')
gh run view "$run_id" --json jobs --jq '.jobs[] | [.name, .status, .conclusion] | @tsv'
gh run view "$run_id" --log-failed
```

### When something fails

| Symptom | Next step |
|---|---|
| `HEAD` differs from `origin/main` | Check the branch and push the verified release commit if it is still local |
| CI or a dry run fails before tagging | Fix the problem on `main` and push the new commit. Keep the chosen version and rerun `just release-tags "$VERSION"` |
| A runner or network outage interrupted a dry run | Use `gh run rerun "$run_id" --failed` with the failed dry run’s ID, then rerun `release-tags` |
| The registry returns HTTP 401 or 403 | Check the registry permissions and token expiry. If needed, replace `CARGO_REGISTRY_TOKEN` in `prod` or `NPM_TOKEN` in `npm-prod`. Retry the failed job while the verified artifact is available |
| Only some npm packages were published | Follow [npm recovery](#npm-publication-and-recovery) with the original tarballs |

If a tag points at the wrong commit, stop the release and check **both**
registries, including every npm platform package. Never move a tag once a
package with that version exists. Fix the problem on `main` and ship a new
version. If nothing was published, ask the release administrator to review
the tag rules before attempting recovery. A rerun uses the workflow from
the tagged commit.

## GitHub release controls

`configure-github-protections.sh` sets the `main` ruleset and two release
boundaries: `npm-prod` deploys only from `npm-v*` tags and `prod` only from
`mmcg-v*` tags, each with its reviewer and an immutable tag ruleset. It removes
branch deployment policies on those environments and leaves environment
secrets alone. It previews by default, and `--apply` needs an
admin-authenticated `gh` session:

```bash
scripts/configure-github-protections.sh
scripts/configure-github-protections.sh --apply
```

Self-review prevention is off by default. Turn it on with a second eligible
reviewer:

```bash
scripts/configure-github-protections.sh \
  --reviewer another-maintainer --prevent-self-review --apply
```

## npm publication and recovery

`publish-npm-tarballs.sh` publishes the verified platform tarballs before the
root package. An existing version must match the original tarball's SHA-512
integrity, and each upload must show up in the registry before the next one.

| Input | Default | Purpose |
|---|---|---|
| `NPM_PUBLISH_VERIFY_ATTEMPTS` | `180` | Maximum integrity lookups after an accepted upload |
| `NPM_PUBLISH_VERIFY_DELAY_SECONDS` | `5` | Delay between lookups of a version that is not visible yet |

The defaults allow about fifteen minutes per package. When that runs out, the
job fails and leaves the later packages unpublished, without repeating the
accepted upload or skipping integrity checks.

To recover a partial release:

1. Wait until every package the failed job reported as accepted appears in npm.
2. Dispatch the recovery workflow from the release tag, so it satisfies the tag
   policy of `npm-prod`. Set `source_run_id` to the failed tag run's ID and
   `release_tag` to its tag:

   ```bash
   gh workflow run recover-publish-npm.yml --ref "$release_tag" \
     -f release_tag="$release_tag" -f source_run_id="$source_run_id"
   ```

   It needs an eligible `npm-prod` reviewer and the original `npm-tarballs`
   artifact. It checks out the current helper from `main`, verifies existing
   versions, publishes only the missing packages and runs the public install
   smoke.
3. If the artifact expired or a registry integrity differs, stop and
   investigate the source release. Keep the original tag and tarballs intact.

## Package smoke tests

| Script | Runs | What it checks |
|---|---|---|
| `smoke-packed-npm-release.sh` | Before publication in CI, and locally through `just npm-smoke-native` | Candidate tarballs installed offline in a temporary project: setup, index, npm update scope and all five workflow profiles |
| `smoke-installed-npm-release.sh` | After publication | Exact npm version, platform binary, indexing, facts adaptation, signing and import, and a two-repository team map |
| `smoke-installed-crate-release.sh` | After publication | Exact crates.io version, binary version and the shipped facts, team and review commands |

None of these scripts publish. The two registry checks install into temporary
locations and retry for registry propagation for a bounded time.
