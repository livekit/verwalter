---
verwalter: minor
---

Release dependency bot updates without a changeset: PRs by `[check].dependency_bots` (default `renovate[bot]` and `dependabot[bot]`) pass the changeset check, a merged one that changes the runtime dependencies in a package's manifest is a patch release of that package, and the changelog lists these updates under one "Updated dependencies" line.
