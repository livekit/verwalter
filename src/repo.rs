//! Reads a checkout: `verwalter.toml`, the version and in-repo dependencies
//! of every package, and the pending changesets in `.changeset/`.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};

use crate::{
    Version,
    changeset::{Bump, Changeset},
    config::Config,
    git, handler,
    plan::PackageState,
    version::BumpLevel,
};

/// The package's own `pyproject.toml` when its version is dynamic and
/// versioning.files leaves it out: it carries no version, but its
/// requirements still make dependencies and move as pins. A missing file
/// is no error, an unreadable one is.
pub fn dynamic_pyproject(
    root: &Path,
    package: &crate::config::Package,
) -> Result<Option<(String, String)>> {
    let file = crate::config::under(&package.path, "pyproject.toml");
    if package.versioning.files.iter().any(|f| f.path() == file) {
        return Ok(None);
    }
    let content = match fs::read_to_string(root.join(&file)) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {file}")),
    };
    Ok(handler::pyproject_dynamic_version(&content).map(|_| (file, content)))
}

pub const CONFIG_FILE: &str = "verwalter.toml";
pub const CHANGESET_DIR: &str = ".changeset";

pub struct Repo {
    pub root: PathBuf,
    pub config: Config,
    pub packages: Vec<PackageState>,
    pub changesets: Vec<Changeset>,
    /// Spec: VersionedFilesAgree. Files of one package that carry
    /// different versions; the first file wins, the rest is reported.
    pub warnings: Vec<String>,
}

impl Repo {
    /// Load with the config at `<root>/verwalter.toml`.
    pub fn load(root: &Path) -> Result<Self> {
        Self::load_with_config(root, &root.join(CONFIG_FILE))
    }

    pub fn load_with_config(root: &Path, config_path: &Path) -> Result<Self> {
        let config = Config::load(root, config_path)?;
        let (packages, warnings) = Self::load_packages(root, &config)?;
        let names: Vec<&str> = config.packages.keys().map(String::as_str).collect();
        let changesets = read_changesets(&root.join(CHANGESET_DIR), &names)?;
        Ok(Self {
            root: root.to_path_buf(),
            config,
            packages,
            changesets,
            warnings,
        })
    }

    /// Spec: DependencyUpdate. Each commit since the tag of a package's
    /// last stable version by one of `[check].dependency_bots` that
    /// changes the runtime dependencies in the package's manifests becomes
    /// a patch changeset without a file. A package without that tag gets
    /// none: its release mode makes no tag, or its release PR merged and
    /// `release` has not tagged it yet. Reads only local git, so the
    /// checkout needs the history back to the tags.
    pub fn dependency_updates(&mut self) -> Result<()> {
        let root = self.root.as_path();
        // The dependencies `path` names at `rev`; a missing file names none.
        let dependencies = |rev: &str, path: &str| {
            let show = |path: &str| git::run(root, &["show", &format!("{rev}:{path}")]).ok();
            let workspace = path
                .ends_with("Cargo.toml")
                .then(|| show("Cargo.toml"))
                .flatten();
            handler::runtime_dependencies(
                path,
                &show(path).unwrap_or_default(),
                workspace.as_deref(),
            )
        };
        let mut found: Vec<Changeset> = Vec::new();
        for p in &self.packages {
            let stable = if p.version.is_prerelease() {
                crate::prerelease::released_versions(self, &p.name)?
                    .into_iter()
                    .filter(|v| !v.is_prerelease() && *v < p.version)
                    .max()
            } else {
                Some(p.version.clone())
            };
            let Some(tag) = stable
                .map(|v| self.config.tag_for(&p.name, &v))
                .filter(|t| git::ref_exists(root, t))
            else {
                continue;
            };
            let package = &self.config.packages[&p.name];
            let mut manifests: Vec<String> = package
                .versioning
                .files
                .iter()
                .map(|f| f.path().to_string())
                .collect();
            if let Some((file, _)) = dynamic_pyproject(root, package)? {
                manifests.push(file);
            }
            let range = format!("{tag}..HEAD");
            let log = git::run(
                root,
                &[
                    "log",
                    "--no-merges",
                    "--format=%x1e%H%x1f%an%x1f%s",
                    "--name-only",
                    &range,
                ],
            )?;
            for record in log.split('\x1e').skip(1) {
                let mut lines = record.lines();
                let Some([sha, author, subject]) = lines
                    .next()
                    .map(|l| l.splitn(3, '\x1f').collect::<Vec<_>>())
                    .and_then(|v| <[&str; 3]>::try_from(v).ok())
                else {
                    continue;
                };
                if !self
                    .config
                    .check
                    .dependency_bots
                    .iter()
                    .any(|b| b == author)
                {
                    continue;
                }
                let files: Vec<&str> = lines.filter(|l| !l.is_empty()).collect();
                let parent = format!("{sha}^");
                let changed = manifests.iter().any(|m| {
                    let touched = files.contains(&m.as_str())
                        || (m.ends_with("Cargo.toml") && files.contains(&"Cargo.toml"));
                    touched && dependencies(&parent, m) != dependencies(sha, m)
                });
                if !changed {
                    continue;
                }
                let bump = Bump {
                    package_name: p.name.clone(),
                    level: BumpLevel::Patch,
                };
                match found
                    .iter_mut()
                    .find(|c| c.dependency_commit.as_deref() == Some(sha))
                {
                    Some(c) => c.bumps.push(bump),
                    None => found.push(Changeset {
                        file: sha[..7].to_string(),
                        bumps: vec![bump],
                        // A squash merge ends the subject with ` (#<pr>)`;
                        // the attribution links the PR.
                        summary: subject
                            .rsplit_once(" (#")
                            .filter(|(_, n)| {
                                n.strip_suffix(')')
                                    .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
                            })
                            .map_or(subject, |(s, _)| s)
                            .to_string(),
                        attribution: None,
                        dependency_commit: Some(sha.to_string()),
                    }),
                }
            }
        }
        self.changesets.extend(found);
        Ok(())
    }

    /// The packages alone: versions and in-repo dependencies from the
    /// manifests, with the file-drift warnings. `check` uses this without
    /// the changesets, which it reads from the PR itself.
    pub fn load_packages(root: &Path, config: &Config) -> Result<(Vec<PackageState>, Vec<String>)> {
        let names: Vec<&str> = config.packages.keys().map(String::as_str).collect();
        // Dependents name a package by its key: the module path for Go.
        let key_of = |n: &str| config.dependency_key(n).to_string();
        let mut packages = Vec::new();
        let mut warnings = Vec::new();
        for (name, package) in &config.packages {
            let mut version: Option<Version> = None;
            // Why the first file carries no version, for the error below.
            let mut unread: Option<anyhow::Error> = None;
            // Spec: Package.dependencies. The configured ones, then the
            // ones the manifests name.
            let mut dependencies = package.dependencies.clone();
            let others: Vec<String> = names
                .iter()
                .filter(|n| *n != name)
                .map(|n| key_of(n))
                .collect();
            let others: Vec<&str> = others.iter().map(String::as_str).collect();
            let mut add_dependencies = |file: &str, content: &str| -> Result<()> {
                for key in handler::internal_dependencies(file, content, &others)? {
                    let dep = names
                        .iter()
                        .find(|n| key_of(n) == key)
                        .map_or(key, |n| n.to_string());
                    if !dependencies.contains(&dep) {
                        dependencies.push(dep);
                    }
                }
                Ok(())
            };
            for file in &package.versioning.files {
                let (file, regex) = (file.path(), file.regex());
                let content =
                    fs::read_to_string(root.join(file)).with_context(|| file.to_string())?;
                let read = match handler::read_version(file, regex, &content) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        unread.get_or_insert(e);
                        None
                    }
                };
                match (&version, read) {
                    (None, found) => version = found,
                    (Some(first), Some(other)) if *first != other => warnings.push(format!(
                        "{name}: {file} says {other}, {} says {first}; the next release aligns them",
                        package.versioning.files[0].path()
                    )),
                    _ => {}
                }
                add_dependencies(file, &content)?;
            }
            if let Some((file, content)) = dynamic_pyproject(root, package)? {
                add_dependencies(&file, &content)?;
            }
            // A go.mod before its first release with the tool has no version
            // comment: the latest tag of the module, else 0.0.0.
            if version.is_none() && config.is_go(name) {
                version = Some(go_tag_version(root, config, name));
            }
            let version = match (version, unread) {
                (Some(version), _) => version,
                (None, Some(e)) => {
                    return Err(e.context(format!("{name}: no versioned file carries a version")));
                }
                (None, None) => bail!("{name}: no versioned file carries a version"),
            };
            packages.push(PackageState {
                name: name.clone(),
                version,
                dependencies,
                fixed_with: config.fixed_with(name),
            });
        }
        Ok((packages, warnings))
    }
}

/// The highest stable version among the package's tags, or 0.0.0. A tag
/// that git cannot list counts as none: `plan` works without a checkout's
/// history.
fn go_tag_version(root: &Path, config: &Config, name: &str) -> Version {
    crate::git::run(root, &["tag", "--list"])
        .unwrap_or_default()
        .lines()
        .filter_map(|t| config.version_from_tag(name, t))
        .filter(|v| !v.is_prerelease())
        .max()
        .unwrap_or_else(|| Version::new(0, 0, 0, None))
}

/// Every `*.md` in the changeset directory except `README.md`. A bump line
/// naming a package that is not configured is an error, so a typo cannot
/// sit in `.changeset/` unnoticed.
fn read_changesets(dir: &Path, known: &[&str]) -> Result<Vec<Changeset>> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".md") || name.eq_ignore_ascii_case("README.md") {
            continue;
        }
        let content = fs::read_to_string(&path)?;
        out.push(
            Changeset::parse_known(name, &content, known)
                .with_context(|| path.display().to_string())?,
        );
    }
    out.sort_by(|a, b| a.file.cmp(&b.file));
    Ok(out)
}
