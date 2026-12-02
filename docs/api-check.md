# API check

The changeset level is the contributor's claim. An `api` command is the
oracle: a tool that compares the public API of a package against a
baseline. `verwalter check` runs it for every package that the PR changes
and a changeset covers, and fails the PR when the claim is too low.

```toml
[check]
api = "cargo semver-checks --baseline-rev $(git merge-base origin/${GITHUB_BASE_REF:-main} HEAD) 2>&1 | tee /dev/stderr | sed -n 's/.*requires new \\([a-z]*\\) version.*/\\1/p'"

[packages.livekit-rtc]
check.api = "griffe check livekit.rtc -a $(git merge-base origin/${GITHUB_BASE_REF:-main} HEAD) >/dev/null || echo major"   # overrides [check].api

[packages.livekit-ffi]
check.api = false   # no API check for this package
```

## The contract

The command runs in the package's path. The environment carries
`VERWALTER_PACKAGE`, `VERWALTER_VERSION`, `VERWALTER_BASELINE_TAG`,
`VERWALTER_LEVEL` and `VERWALTER_ROOT`. The command prints the lowest kind
of change it can prove the diff needs, `major`, `minor` or `patch`, or
nothing when it cannot tell. A tool that only knows "breaking or not"
prints `major` or nothing. If the claimed level is below what the answer
needs, the check fails and the comment names the level to use.

## The baseline

Compare against the base of the PR, not against the last release tag.
This command prints that commit:

```sh
git merge-base origin/${GITHUB_BASE_REF:-main} HEAD
```

A changeset makes a claim for the changes of its own PR. Against the
tag, a breaking change that is on `main` and not released yet counts
against each later PR for the same package. Each of those PRs then needs
a `major` changeset for a change that it did not make. The merge base
holds only the changes of the PR itself.

GitHub sets `GITHUB_BASE_REF` to the base branch of the PR, so a PR to a
release branch compares against that branch. Outside a `pull_request`
run, the command falls back to `main`. `VERWALTER_BASELINE_TAG` holds the
tag of the current version, for a tool that can only compare against a
release.

## Commands that work today

What goes to stderr ends up in the PR comment. The `tee` keeps the
tool's own report there.

| Tool | Command | Answers |
|---|---|---|
| cargo-semver-checks | `cargo semver-checks --baseline-rev $(git merge-base origin/${GITHUB_BASE_REF:-main} HEAD) 2>&1 \| tee /dev/stderr \| sed -n 's/.*requires new \([a-z]*\) version.*/\1/p'` | `major`, `minor` |
| griffe | `griffe check <module> -a $(git merge-base origin/${GITHUB_BASE_REF:-main} HEAD) >/dev/null \|\| echo major` | `major` |
| [break-check](https://github.com/clerk/break-check) | `pnpm --silent check:api` (below) | `major`, `minor` |

break-check (`@clerk/break-check`) compares types, not behaviour: it
snapshots the built declarations of every entry in `exports` and compares
two snapshots. It has no option that takes a git revision, so a script
builds the base of the PR in a worktree first. Add the tool as a dev
dependency and the script as `check:api` in `package.json`:

```sh
#!/bin/sh
# Prints the kind of change between the base of the PR and the working tree.
set -e
base=$(git merge-base "origin/${GITHUB_BASE_REF:-main}" HEAD)
tmp=$(mktemp -d)
old="$tmp/base/$(git rev-parse --show-prefix)"
# A base from before break-check has neither the tool nor its config: both come from this tree.
break_check="$PWD/node_modules/.bin/break-check"
{
  pnpm install --frozen-lockfile
  pnpm build
  git worktree add --detach "$tmp/base" "$base"
  [ -f "$old/break-check.config.json" ] || cp break-check.config.json "$old"
  (cd "$old" && pnpm install --frozen-lockfile && pnpm build && "$break_check" snapshot --output "$tmp/baseline")
  "$break_check" detect --baseline "$tmp/baseline" --json-output "$tmp/report.json"
  git worktree remove --force "$tmp/base"
} 1>&2
node -p "JSON.parse(fs.readFileSync('$tmp/report.json', 'utf8')).packages.map((p) => p.recommendedVersionBump).find((b) => b === 'major' || b === 'minor') ?? ''"
```

The package needs a `break-check.config.json` next to its `package.json`.
`checkVersionBump` is off, because the version does not change in a PR:

```json
{
  "packages": ["."],
  "checkVersionBump": false
}
```

break-check needs Node.js 22.13 or newer. It reports each changed
parameter, property or return type as breaking, also a wider one. List a
change that you verified as safe under `acknowledgedChanges` in the config.

The tool must be on the runner before the action runs. The checkout needs
the full history, for the merge base and the tags:

```yaml
- uses: actions/checkout@v4
  with:
    fetch-depth: 0
- uses: taiki-e/install-action@cargo-semver-checks
- uses: livekit/verwalter@v0.33.0
  with:
    command: check
```

## Kinds and digits

A tool answers with a kind of change. A changeset names the digit that
moves. On a 1.x package the two agree. On a 0.x package the first non-zero
digit is the breaking one, so a breaking change needs `minor` and an
additive one `patch`. On 0.0.x everything is `patch`. verwalter does that
translation, so the tool's `major` never has to be rewritten in the
command. The comment then says, for example:

> `play-core`: the changeset declares `patch`, the API check requires
> `minor`. Run `verwalter changeset --level minor --package play-core` on
> the branch, or raise the level in the changeset.
