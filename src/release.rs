//! Spec: ApplyRelease, TagRelease, CreateGitHubRelease and the Resume*
//! rules, plus the WorkflowReleaseHandoff surface. Runs on the base branch
//! after a release PR merged. Nothing is remembered between runs: a
//! package whose current version has no tag is a release to finish, and a
//! tag without a GitHub release gets one. Both make a failed run resumable.

use std::{fs, path::Path};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;

use crate::{
    config::ReleaseMode,
    git,
    github::{self, Command as _},
    plan::PlannedRelease,
    repo::Repo,
    version::BumpLevel,
};

/// One line of the handoff to the publish workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Released {
    pub package: String,
    pub previous_version: Option<String>,
    pub version: String,
    pub tag: String,
    pub prerelease: bool,
    /// No earlier tag of the package: a registry with trusted publishing
    /// needs this upload done by hand.
    pub first_release: bool,
    /// committed | tagged | drafted | published, as in the spec.
    pub status: &'static str,
}

/// What `run` may do beyond tagging and creating releases.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Attached when a release is created; uploaded with `--clobber` to an
    /// existing release when it is a draft or `package` names it. A
    /// directory stands for every file directly in it (`expand_assets`).
    pub assets: Vec<String>,
    /// Only this package; the others are left as they are.
    pub package: Option<String>,
    /// Spec: WorkflowPublishesRelease. Flip a draft to published once its
    /// assets are there.
    pub publish: bool,
    /// Spec: AssetsComeFromTheTaggedSource. Upload assets even when HEAD
    /// changed the package's files since its tag.
    pub allow_changed_source: bool,
    pub dry_run: bool,
}

/// Finish every release that is not complete and report it. A package
/// whose tag exists and whose GitHub release is published (or not wanted)
/// is complete and not reported, unless assets were uploaded to it. A
/// draft is reported on every run until it is published.
///
/// Packages are handled in dependency order and the run stops at the
/// first failure, so a dependent is never released before its dependency.
pub fn run(
    repo: &Repo,
    remote: &str,
    options: &Options,
    gh: &dyn github::Client,
) -> Result<Vec<Released>> {
    let deps_of = |name: &str| -> Vec<&str> {
        repo.packages
            .iter()
            .find(|p| p.name == name)
            .map(|p| p.dependencies.iter().map(String::as_str).collect())
            .unwrap_or_default()
    };
    let order =
        crate::plan::dependency_order(repo.packages.iter().map(|p| p.name.as_str()), &deps_of);
    // The hint keeps the arguments as given: a directory, not its files.
    let expanded = Options {
        assets: expand_assets(&repo.root, &options.assets)?,
        ..options.clone()
    };
    let mut out: Vec<Released> = Vec::new();
    for name in order {
        if options.package.as_deref().is_some_and(|only| only != name) {
            continue;
        }
        let version = &repo
            .packages
            .iter()
            .find(|p| p.name == name)
            .expect("ordered from packages")
            .version;
        if let Some(released) = release_one(repo, remote, &expanded, name, version, gh)
            .map_err(|e| resume_hint(e, name, options))?
        {
            out.push(released);
        }
    }
    Ok(out)
}

/// Spec: WorkflowAttachesAssets. An asset that is a directory stands for
/// every file directly in it, sorted, so a matrix build that downloads its
/// artifacts into one directory names it once. Hidden files and
/// subdirectories are left out. Paths stay relative to the checkout, where
/// gh runs. A file is passed on as it is: gh reports a missing one.
pub fn expand_assets(root: &Path, assets: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for asset in assets {
        let dir = root.join(asset);
        if !dir.is_dir() {
            out.push(asset.clone());
            continue;
        }
        let mut files: Vec<String> = fs::read_dir(&dir)
            .with_context(|| format!("--asset {asset}"))?
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| !n.starts_with('.'))
            .map(|n| format!("{}/{n}", asset.trim_end_matches('/')))
            .collect();
        if files.is_empty() {
            bail!("--asset {asset}: the directory has no files");
        }
        files.sort();
        out.extend(files);
    }
    Ok(out)
}

/// The name an asset has on the release: the file name, without the
/// `#label` that gh accepts after it.
fn asset_name(asset: &str) -> String {
    let file = asset.split('#').next().unwrap_or(asset);
    file.rsplit('/').next().unwrap_or(file).to_string()
}

fn resume_hint(e: anyhow::Error, package: &str, options: &Options) -> anyhow::Error {
    let assets: String = options
        .assets
        .iter()
        .map(|a| format!(" --asset {a}"))
        .collect();
    let publish = if options.publish { " --publish" } else { "" };
    let allow = if options.allow_changed_source {
        " --allow-changed-source"
    } else {
        ""
    };
    anyhow!(
        "{package}: {e:#}\nresume with: verwalter release --package {package}{assets}{publish}{allow}  (add --dry-run to see the steps first)"
    )
}

/// Spec: ReleaseNeedsChangelogEntry. The release branch always writes an
/// entry; a version edited by hand has none and, without a tag, is not a
/// release. A package without a changelog has nothing to tell them apart,
/// and neither has a pre-release with `versioning.prerelease_changelog = false`.
pub fn lacks_changelog_entry(
    root: &Path,
    config: &crate::config::Config,
    package: &crate::config::Package,
    version: &crate::Version,
) -> bool {
    if version.is_prerelease() && !config.versioning.prerelease_changelog {
        return false;
    }
    let heading = format!("## {version}");
    package.versioning.changelog.as_ref().is_some_and(|c| {
        !fs::read_to_string(root.join(c))
            .unwrap_or_default()
            .lines()
            .any(|l| l.trim() == heading)
    })
}

fn release_one(
    repo: &Repo,
    remote: &str,
    options: &Options,
    name: &str,
    version: &crate::Version,
    gh: &dyn github::Client,
) -> Result<Option<Released>> {
    let root = repo.root.as_path();
    let package = &repo.config.packages[name];
    if package.release.mode == ReleaseMode::None {
        return Ok(None);
    }
    let dry_run = options.dry_run;
    let tag = repo.config.tag_for(name, version);

    // Spec: TagRelease / ResumeUntaggedReleases. An existing tag, local
    // or on the remote, counts as done wherever it points.
    let mut fresh = false;
    let mut tagged_here = false;
    let changelog = package
        .versioning
        .changelog
        .as_ref()
        .map(|c| fs::read_to_string(root.join(c)).unwrap_or_default())
        .unwrap_or_default();
    if !git::ref_exists(root, &tag) {
        if options.package.is_none() && lacks_changelog_entry(root, &repo.config, package, version)
        {
            eprintln!(
                "warning: {name} {version} has no tag and no changelog entry; not released (edited by hand?). `release --package {name}` releases it anyway"
            );
            return Ok(None);
        }
        if remote_has_tag(root, remote, &tag)? {
            git::run(
                root,
                &[
                    "fetch",
                    "--quiet",
                    remote,
                    &format!("refs/tags/{tag}:refs/tags/{tag}"),
                ],
            )?;
        } else {
            let head = git::run(root, &["rev-parse", "HEAD"])?;
            git::write(root, dry_run, &["tag", &tag, &head])?;
            git::write(
                root,
                dry_run,
                &["push", "--quiet", remote, &format!("refs/tags/{tag}")],
            )?;
            fresh = true;
            tagged_here = true;
        }
    }
    // Spec: AssetsComeFromTheTaggedSource. The assets were built from
    // HEAD. A tag made in this run points at HEAD. An older tag must
    // hold the same files of the package, or the release would carry
    // binaries of newer source.
    let assets_fit_the_tag = || -> Result<()> {
        if !tagged_here
            && !options.allow_changed_source
            && crate::publish::changed_since_tag(repo, name, &tag)?
        {
            bail!(
                "HEAD changed the source since {tag}, so the assets are not built from the tag: build them from ref={tag}, or release the next version"
            );
        }
        Ok(())
    };
    let mut status = "tagged";

    // Spec: CreateGitHubRelease / ResumeTaggedReleasesWithoutGitHubRelease,
    // then WorkflowPublishesRelease for drafts.
    if package.release.mode == ReleaseMode::TagAndRelease {
        let existing = github::ReleaseView { tag: &tag }.execute(gh)?;
        match existing {
            Some(existing) => {
                let mut draft = existing.draft;
                // Assets go to an existing release only when it is still a
                // draft or the package was named: in a monorepo, `--asset`
                // must not land on every complete release.
                if !options.assets.is_empty() && (draft || options.package.is_some()) {
                    assets_fit_the_tag()?;
                    github::ReleaseUpload {
                        tag: &tag,
                        assets: &options.assets,
                        clobber: true,
                    }
                    .execute(gh)?;
                    fresh = true;
                }
                if draft && options.publish {
                    // Spec: RequiredAssetsBeforePublic. The upload above
                    // succeeded, so its files count as on the release.
                    let mut present = existing.assets;
                    present.extend(options.assets.iter().map(|a| asset_name(a)));
                    let missing =
                        repo.config
                            .missing_assets(name, &version.to_string(), &tag, &present);
                    if !missing.is_empty() {
                        bail!(
                            "the release {tag} lacks required assets: {}. It stays a draft",
                            missing.join(", ")
                        );
                    }
                    github::ReleaseEdit {
                        tag: &tag,
                        draft: false,
                    }
                    .execute(gh)?;
                    draft = false;
                    fresh = true;
                }
                status = if draft { "drafted" } else { "published" };
            }
            None => {
                // Without assets, a release for an existing tag is created
                // from any commit: that is the resume path.
                if !options.assets.is_empty() {
                    assets_fit_the_tag()?;
                }
                let mut notes = changelog_section(&changelog, &version.to_string());
                if notes.is_empty() && version.is_prerelease() {
                    notes = prerelease_notes(repo, name);
                }
                let title = repo.config.release_title(name, version);
                let draft = repo.config.draft(name) && !options.publish;
                // Spec: RequiredAssetsBeforePublic. A release created
                // public has only the assets of this run.
                if !draft {
                    let present: Vec<String> =
                        options.assets.iter().map(|a| asset_name(a)).collect();
                    let missing =
                        repo.config
                            .missing_assets(name, &version.to_string(), &tag, &present);
                    if !missing.is_empty() {
                        bail!(
                            "required assets are not among the --asset files: {}. The release {tag} was not created",
                            missing.join(", ")
                        );
                    }
                }
                let prerelease = version.is_prerelease();
                // A maintenance release must not take "Latest" from a newer line.
                let latest = (!prerelease
                    && crate::version::is_maintenance(
                        version,
                        &crate::prerelease::released_versions(repo, name)?,
                    ))
                .then_some(false);
                let created = github::ReleaseCreate {
                    tag: &tag,
                    title: &title,
                    notes: &notes,
                    verify_tag: true,
                    assets: &options.assets,
                    draft,
                    prerelease,
                    latest,
                }
                .execute(gh);
                match created {
                    Ok(_) => {
                        fresh = true;
                        status = if draft { "drafted" } else { "published" };
                    }
                    // Two release runs at once (two PRs merged together):
                    // the other one won the create, which is as good as done.
                    Err(e) => match (github::ReleaseView { tag: &tag }).execute(gh) {
                        Ok(Some(existing)) => {
                            status = if existing.draft {
                                "drafted"
                            } else {
                                "published"
                            }
                        }
                        _ => return Err(e),
                    },
                }
            }
        }
    }

    // A package named with --package is always reported, so a manual run
    // can hand one release to the publish step again.
    if !fresh && status != "drafted" && options.package.is_none() {
        return Ok(None);
    }
    let first_release = first_release(repo, name, version, &crate::registry::curl)?;
    Ok(Some(Released {
        package: name.to_string(),
        previous_version: previous_version(&changelog, &version.to_string()),
        version: version.to_string(),
        tag,
        prerelease: version.is_prerelease(),
        first_release,
        status,
    }))
}

/// Spec: Package.first_release. The registry has no version of the
/// package when one is configured, else no tag other than `version`.
pub fn first_release(
    repo: &Repo,
    name: &str,
    version: &crate::Version,
    http: crate::registry::Http,
) -> Result<bool> {
    match crate::registry::exists(crate::registry::package_url(&repo.config, name), http)? {
        Some(has_any) => Ok(!has_any),
        None => Ok(crate::prerelease::released_versions(repo, name)?
            .iter()
            .all(|v| v == version)),
    }
}

/// Spec: MaintainerAbandonsRelease. Removes the GitHub release and the
/// tag, locally and on the remote, for a release whose commit turned out
/// broken. Missing pieces are skipped; the registry is not touched.
pub fn abandon(
    repo: &Repo,
    remote: &str,
    tag: &str,
    dry_run: bool,
    gh: &dyn github::Client,
) -> Result<Vec<String>> {
    let root = repo.root.as_path();
    let mut removed = Vec::new();
    let existing = github::ReleaseView { tag }.execute(gh)?;
    if existing.is_some() {
        github::ReleaseDelete { tag }.execute(gh)?;
        removed.push(format!("release {tag}"));
    }
    if remote_has_tag(root, remote, tag)? {
        git::write(
            root,
            dry_run,
            &[
                "push",
                "--quiet",
                "--delete",
                remote,
                &format!("refs/tags/{tag}"),
            ],
        )?;
        removed.push(format!("{remote} tag {tag}"));
    }
    if git::ref_exists(root, tag) {
        git::write(root, dry_run, &["tag", "--delete", tag])?;
        removed.push(format!("local tag {tag}"));
    }
    Ok(removed)
}

fn remote_has_tag(root: &Path, remote: &str, tag: &str) -> Result<bool> {
    Ok(!git::run(
        root,
        &["ls-remote", "--tags", remote, &format!("refs/tags/{tag}")],
    )?
    .is_empty())
}

/// Notes of a pre-release without a changelog entry
/// (config.versioning.prerelease_changelog is false): its pending
/// changesets, as the entry would list them. The changesets stay until
/// the final release, and every package at a pre-release version is in
/// the rc.
fn prerelease_notes(repo: &Repo, name: &str) -> String {
    let in_rc = |n: &str| {
        repo.packages
            .iter()
            .any(|p| p.name == n && p.version.is_prerelease())
    };
    let plan: Vec<PlannedRelease> = repo
        .packages
        .iter()
        .filter(|p| p.version.is_prerelease())
        .map(|p| {
            let pending = repo
                .changesets
                .iter()
                .filter_map(|c| c.unreleased_for(&p.name).map(|level| (level, &c.file)));
            PlannedRelease {
                package: p.name.clone(),
                // Not the rc itself: that reads as a promotion.
                from: p
                    .version
                    .stable_component()
                    .to_string()
                    .parse()
                    .expect("a stable version"),
                to: p.version.clone(),
                level: pending
                    .clone()
                    .map(|(level, _)| level)
                    .max()
                    .unwrap_or(BumpLevel::Patch),
                changesets: pending.map(|(_, file)| file.clone()).collect(),
                bumped_dependencies: p
                    .dependencies
                    .iter()
                    .filter(|d| in_rc(d))
                    .cloned()
                    .collect(),
                fixed_with: p.fixed_with.clone(),
            }
        })
        .collect();
    let Some(release) = plan.iter().find(|r| r.package == name) else {
        return String::new();
    };
    crate::apply::render_entry(release, &repo.changesets, &plan)
        .trim_start_matches(|c| c != '\n')
        .trim()
        .to_string()
}

/// The body under `## <version>` up to the next `## `.
pub fn changelog_section(changelog: &str, version: &str) -> String {
    let heading = format!("## {version}");
    let Some(start) = changelog.lines().position(|l| l.trim() == heading) else {
        return String::new();
    };
    changelog
        .lines()
        .skip(start + 1)
        .take_while(|l| !l.starts_with("## "))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// ponytail: the previous version is the next `## ` heading below this
/// one in the changelog. Good enough for the handoff; git tags would be
/// the exact source.
fn previous_version(changelog: &str, version: &str) -> Option<String> {
    let heading = format!("## {version}");
    changelog
        .lines()
        .skip_while(|l| l.trim() != heading)
        .skip(1)
        .find_map(|l| {
            l.strip_prefix("## ")
                .map(|v| v.split_whitespace().next().unwrap_or("").to_string())
        })
}

/// Spec: WorkflowReleaseHandoff. Appends to `$GITHUB_OUTPUT` when set.
pub fn write_outputs(released: &[Released]) -> Result<String> {
    let json = serde_json::to_string(released)?;
    crate::github::append_output(&format!(
        "released={}\nreleases={json}\n",
        !released.is_empty()
    ))?;
    Ok(json)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "# Changelog\n\n## 0.4.0\n\n### Minor Changes\n\n- a\n- b\n\n## 0.3.1\n\n### Patch Changes\n\n- old\n";

    #[test]
    fn changelog_section_and_previous() {
        assert_eq!(
            changelog_section(LOG, "0.4.0"),
            "### Minor Changes\n\n- a\n- b"
        );
        assert_eq!(
            changelog_section(LOG, "0.3.1"),
            "### Patch Changes\n\n- old"
        );
        assert_eq!(changelog_section(LOG, "9.9.9"), "");
        assert_eq!(previous_version(LOG, "0.4.0").as_deref(), Some("0.3.1"));
        assert_eq!(previous_version(LOG, "0.3.1"), None);
    }
}
