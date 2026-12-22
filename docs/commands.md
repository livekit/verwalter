# Commands

| Command | What it does |
|---|---|
| `verwalter status [--check] [--wait <time>] [--json] [--package <name>]` | Per package: version, tag, GitHub release, pending changesets, open PRs, next step. `--check` prints the same, then exits non-zero for a package whose current version is not completely released. The tag must be on the remote. The GitHub release must be public and have its required assets. The registry must have the version. Pending changesets and an open release PR do not fail it. `--json` prints one JSON list in place of the table, with one object per package: `package`, `version`, `tag`, `tag_state`, `release`, `assets`, `missing_assets`, `on_registry`, `pending_changesets`, `next_version`, `release_pr`, `rc_pr`, `next_step`, `incomplete`. `incomplete` is `null` when the current version is completely released. `--package` limits the output and the check to one package. `--wait <time>` with `--check` asks again every 15 seconds until every package is complete or the time is over. |
| `verwalter plan` | Print the release plan: next versions, dependencies first. |
| `verwalter changeset [--level <l>] [--package <name>]... [--summary <text>]` | Write a changeset for the packages the branch changes and no pending changeset covers. With `--package`, exactly the named packages. The summary defaults to the last commit subject. |
| `verwalter check --pr <n>` | Changeset and API check for a contributor PR, with comment. On a release PR, the publish dry run of each package it releases (`[check].publish_dry_run`). |
| `verwalter branches [--base <ref>]` | Create the release branch locally. |
| `verwalter pr [--remote origin]` | Push the branch and open or update the PR. |
| `verwalter token --broker <url>` | In a GitHub Actions workflow: get a token of the GitHub App from a [token broker](action.md#the-token-broker). It sends the OIDC token of the job to the broker, so the job needs `id-token: write`. In a workflow it writes the `token` output and hides the token in the log. Elsewhere it prints the token. A refusal of the broker fails the command with the reason. |
| `verwalter gate` | In a GitHub Actions workflow: say whether the run is a release run. It reads the event from `GITHUB_EVENT_NAME` and `GITHUB_EVENT_PATH`. Yes for a run by hand, and for a merged PR with the verwalter marker in its body, from the release branch or the rc branch, opened by `[release].author`. Prints the answer with the reason and exits 0 for yes and for no. The action gives the answer as the `release` output. |
| `verwalter release [--asset <file\|dir>]... [--package <name>] [--publish] [--allow-changed-source]` | Tag and create GitHub releases for every untagged version that has a changelog entry. Uploads assets to drafts or a named package. A directory stands for every file directly in it. `--publish` flips a draft. Assets for a tag from an earlier run are refused when the package's files changed since the tag, unless `--allow-changed-source` is set. |
| `verwalter release --abandon <tag>` | Delete a GitHub release and its tag. |
| `verwalter publish [--releases <json>] [--jobs <n>] [--allow-changed-source] [--wait <time>]` | Run each package's publish command for the packages in `--releases` (the `releases` output of `release`), or every tagged package without it or with an empty list, dependencies first, up to `n` at once. A failure blocks dependents. A version on the registry is skipped. A package whose files changed since its tag fails, unless `--allow-changed-source` is set. After a command passes, the tool asks the registry until it shows the version, for the time of `--wait` (`90s`, `5m`, default `15m`, `0` for no wait). npm scans a new version before it shows it, and answers 404 in that time. A version that is not shown in time fails the package, and its dependents do not start. A `custom` registry is not asked. |
| `verwalter pre-release [--target <branch>]` | Open an rc PR for every package with a pending changeset and the fixed groups they are in, from `target`. Changesets stay pending. |

All commands take `--config <file>` and an optional checkout path
(default: the current git repository's root). `pr`,
`release`, `pre-release`, `publish` and `check` take `--dry-run`. Every push, tag and
GitHub write is then printed instead of done. Local release branches are
still regenerated.

There is no `--help` and no `--version`. The usage line prints on a
wrong argument.

## Internal tracing

Internal tracing is off by default. Set `VERWALTER_LOG` to enable them:

```sh
VERWALTER_LOG=verwalter=debug verwalter status
```

The value uses the _tracing-subscriber_ filter [syntax](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html#example-syntax).

## Running locally

Every command reads `verwalter.toml` in the checkout. `plan` works
offline. Every other command needs the `origin` remote, `gh auth login`
and a fresh `git fetch --tags`, because the tags number the releases
and the rcs. Without them, `status` reports `tag:local` and
`registry:no` for every package. That is the offline case, not drift.
