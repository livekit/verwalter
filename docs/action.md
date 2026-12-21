# The GitHub Action

```yaml
- uses: livekit/verwalter@v0.34.2
  with:
    command: pr        # check | changeset | plan | pr | gate | release | publish | pre-release | status
    app-client-id: ${{ secrets.VERWALTER_RELEASE_CLIENT_ID }}
    app-private-key: ${{ secrets.VERWALTER_RELEASE_APP_KEY }}
    dry-run: "false"   # "true" prints every push, tag and GitHub write instead
    args: ""           # extra arguments, for example "--asset dist/x.tar.gz"
```

| Input | Meaning |
|---|---|
| `command` | The command to run. Required. |
| `pr` | PR number for `check`. Defaults to the event's PR. |
| `token` | Token with `contents` and `pull-requests` write. `github.token` by default. |
| `app-client-id`, `app-private-key` | A GitHub App. If set, the action makes an installation token for the repository and uses it in place of `token`. |
| `version` | verwalter release to download. Defaults to the version the action was checked out at. If the download fails, the action builds that checked-out version with `cargo`. |
| `dry-run` | `"true"` passes `--dry-run`. Reads still run, writes are printed. |
| `args` | Extra arguments passed to the command. |
| `releases` | `publish` only: the `releases` output of the `release` step. Only those packages are published. Without it, or with an empty list, every tagged package is, and the registry check skips the versions it has. |

| Output (`gate` only) | Meaning |
|---|---|
| `release` | `true` if this workflow run is a release run, else `false`. |

| Output (`release` only) | Meaning |
|---|---|
| `released` | `true` if at least one release was tagged, drafted or published. |
| `releases` | JSON list of `{package, previous_version, version, tag, prerelease, first_release, status}`, dependencies first. `status` is `tagged`, `drafted` or `published`. |

| Output (`publish` only) | Meaning |
|---|---|
| `published`, `failed`, `blocked` | JSON lists of package names. |
| `outcomes` | JSON list of `{package, version, tag, status, reason}`. |

## The workflows

[examples/workflows](../examples/workflows) has the three workflows to copy,
and [examples/publish](../examples/publish/README.md) has publish commands
per registry for `verwalter.toml`:

| Workflow | Trigger | Command |
|---|---|---|
| `changeset-check.yml` | `pull_request` on `main` | `check` |
| `release-pr.yml` | `push` to `main` | `pr` |
| `release.yml` | `pull_request` closed on any base branch | `gate`, then `release`, then `publish` |
| `pre-release.yml` | `workflow_dispatch` | `pre-release --target ${{ github.ref_name }}`, with `fetch-depth: 0` because the tags number the rc. The pending changesets decide what is in it and how far it moves. |

To ship releases from a maintenance branch such as `v1` next to `main`:

1. On `v1`, set `[git] base_branch = "v1"` in `verwalter.toml`.
2. On `v1`, add `v1` to the `branches` filter of `changeset-check.yml` and `release-pr.yml`. `release.yml` has no such filter.
3. If a package publishes to npm with its own command, add `--tag latest-1` to that command on `v1`.

verwalter then keeps a `release/v1` PR into `v1`. A release from `v1` below
a version already tagged does not take GitHub's Latest badge, and the
built-in npm command keeps it off npm's `latest` dist-tag.

`release.yml` has no `branches` filter, because an rc PR targets the
branch that `pre-release.yml` was run on. With `branches: [main]`, an rc
PR merged into another branch starts no release run: the branch has the
rc version, but no tag and no GitHub release. The `gate` job decides
which PRs release.

`gate` answers whether the workflow run is a release run. A run by hand
(`workflow_dispatch`) is one. A closed PR is one only if all of these
hold:

- The PR is merged.
- Its body has the verwalter marker.
- Its branch is the release branch or the rc branch that the tool names
  with `[release].branch_prefix`.
- Its author is `[release].author`.

The first job of `release.yml` runs `gate`. The next job needs it and
runs if its `release` output is `true`. `gate` reads `verwalter.toml`
only for a merged PR with the marker.

If the release binary cannot be downloaded, the action builds verwalter
from its own checkout instead. The build needs `cargo`, which GitHub-hosted
Linux and macOS runners have. The action caches the build in the GitHub Actions
cache, keyed by a hash of its sources, so a pin to an unreleased commit
builds once. GitHub shares a cache from the default branch with every
branch, and a cache from a PR branch only with that PR.

Repository settings the workflows need:

- **Allow GitHub Actions to create and approve pull requests** (Settings →
  Actions → General), or a GitHub App (see below) or a PAT in `token`.
- `pull-requests: write` for `check`, so it can comment on the PR. A PR from
  a fork gets a read-only token: the check then shows its result in the
  workflow log and the job summary only, and still passes or fails.
- A label named `internal` (config: `[check].exempt_label`) for PRs that need no
  release.
- "Automatically delete head branches" is fine. The next push regenerates
  the release branch.

## Dependency bot PRs

PRs that Renovate or Dependabot open need no changeset (config:
`[check].dependency_bots`, by git author name, default `renovate[bot]` and
`dependabot[bot]`). The bots need no setup: no label and no commit prefix.

When such a PR merges, verwalter compares the runtime dependencies in each
package's manifest before and after its commit. Each package with a change
gets a patch release. The changelog lists the changed dependencies in one
line, each at its newest version, sorted by name:

```markdown
- Updated dependencies: livekit-protocol@0.4.0
- Updated external dependencies: serde@1.0.2, tokio@1.1.0
```

The version is the first version number in the new requirement, so `^6.2.17`
gives `jose@6.2.17`.

Runtime dependencies are these sections:

| Manifest | Sections |
|---|---|
| `Cargo.toml` | `[dependencies]` and `[build-dependencies]`, also under `[target.*]`. With `workspace = true`, the entry in `[workspace.dependencies]` of the root `Cargo.toml` |
| `package.json` | `dependencies`, `peerDependencies`, `optionalDependencies` |
| `pyproject.toml` | `[project] dependencies` and `[project.optional-dependencies]` |
| `go.mod` | every `require` |

An update of dev dependencies, CI or a lock file alone releases nothing.

verwalter reads a manifest only when it is one of the package's
`versioning.files`, or the `pyproject.toml` of a package with a dynamic
version. It cannot read dependencies from other manifests, such as
`pubspec.yaml`, Gradle files or `Package.swift`. So a package gets no
release from bot updates in these cases:

- Its manifest is of another kind, for example a Flutter package.
- Its manifest is not a versioning file, for example a Go package that
  `version.go` versions.

The bot PRs of such a package still pass the changeset check, because the
check exempts every bot PR. To release such an update, add a changeset in
the bot PR or in a later PR. After someone else pushes to a bot PR, the bot
stops rebasing it.

verwalter reads these commits from local git, from the tag of the last
stable version of each package to `HEAD`. Thus, `release-pr.yml` needs
`fetch-depth: 0`. A package without that tag, for example with
`release.mode = "none"`, gets no release from these commits.

## A GitHub App token

GitHub starts no workflows for pushes, tags, PRs and releases made with
`github.token`. So the release PR gets no CI, and a workflow that runs on
a tag or on `release: published` does not start. A GitHub App token
removes this limit. The action uses the token for the GitHub API and for
`git push`.

1. Create an App in the organization settings (Developer settings →
   GitHub Apps → New GitHub App). Name it `verwalter-release`: `gate`
   releases only PRs from `verwalter-release[bot]`. For another name, or
   without an App (`github-actions[bot]`), set that login as
   `[release].author` in `verwalter.toml`. Clear **Webhook → Active**. Give it
   these repository permissions: Contents read and write, Pull requests
   read and write.
2. Under **Key pairs**, click **New key**. Keep the downloaded `.pem` file
   for step 4. A client secret is not needed.
3. Install the App on the repositories that release.
4. Add two organization secrets for those repositories: the App's client
   ID as `VERWALTER_RELEASE_CLIENT_ID`, the `.pem` file as
   `VERWALTER_RELEASE_APP_KEY`.
5. If a ruleset protects the base branch or tags, add the App to its
   bypass list.

The example workflows pass both secrets already. A PAT in `token` also
works, but it belongs to one person and expires.
