//! Spec: the file edits behind OpenOrUpdateReleasePullRequests for one
//! package: its versioned files, the pins on it in dependents and pin
//! files, and its changelog entry (ChangelogUpdated). One call is the
//! content of one release PR branch.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

use crate::{
    changeset::Changeset,
    config::Config,
    handler,
    plan::{PackageState, PlannedRelease},
    version::BumpLevel,
};

const LOCK_FILES: &[&str] = &["Cargo.lock", "package-lock.json", "deno.lock", "uv.lock"];

/// The root lock file of each manifest format. A package with that
/// manifest has an entry there whether or not it lists the lock.
const ROOT_LOCKS: &[(&str, &str)] = &[
    ("Cargo.toml", "Cargo.lock"),
    ("package.json", "package-lock.json"),
    ("pyproject.toml", "uv.lock"),
];

fn is_lock_file(path: &str) -> bool {
    LOCK_FILES.contains(&path.rsplit('/').next().unwrap_or(path))
}

/// Write one release into the working tree under `root`. `packages` is
/// every package in the repo, for the pins in dependents. Only dependents
/// that are in `plan` are pinned: a release plan carries every dependent
/// anyway, and an rc pins only the packages it carries, so a dependent
/// outside the rc never points at it. uv.lock is the exception: uv needs
/// it to agree with every pyproject.toml in the workspace, so a release
/// moves the pin in uv.lock and in the pyproject.toml of every project it
/// lists, in the plan or not. Returns the paths whose content changed.
pub fn apply(
    root: &Path,
    config: &Config,
    packages: &[PackageState],
    changesets: &[Changeset],
    plan: &[PlannedRelease],
    release: &PlannedRelease,
) -> Result<Vec<PathBuf>> {
    let name = release.package.as_str();
    let package = config
        .packages
        .get(name)
        .with_context(|| format!("package {name} is not in verwalter.toml"))?;
    let mut written = Vec::new();

    let mut rewrite = |rel: &str, regex: Option<&str>, dependency: Option<&str>| -> Result<()> {
        let path = root.join(rel);
        if !path.exists() {
            return Ok(());
        }
        let before = fs::read_to_string(&path)?;
        let after = handler::write_version(rel, regex, &before, dependency, &release.to)?;
        let after = keep_endings(&before, after);
        if after != before {
            fs::write(&path, after)?;
            if !written.contains(&path) {
                written.push(path);
            }
        }
        Ok(())
    };

    // Own version. A lock file holds it under the package's own entry.
    for file in &package.versioning.files {
        rewrite(
            file.path(),
            file.regex(),
            (is_lock_file(file.path()) && file.regex().is_none()).then_some(name),
        )?;
    }
    // Pins: repo-level pin files, then every dependent's manifests. The
    // root lock file of the package's own manifest format is a pin file
    // without being listed. Only its own format: a Python package can be
    // named like a crate from crates.io, whose lock entry is not ours.
    let key = config.dependency_key(name);
    let mut manifests: Vec<&str> = package
        .versioning
        .files
        .iter()
        .filter(|f| f.regex().is_none())
        .filter_map(|f| f.path().rsplit('/').next())
        .collect();
    if crate::repo::dynamic_pyproject(root, package)?.is_some() {
        manifests.push("pyproject.toml");
    }
    let locks = ROOT_LOCKS
        .iter()
        .filter(|(manifest, _)| manifests.contains(manifest))
        .map(|(_, lock)| *lock);
    // A package that versions [workspace.package] in the root Cargo.toml
    // also moves the Cargo.lock entry of every crate that inherits it,
    // private ones included: none of them need be named like the package.
    let inheritors = if package
        .versioning
        .files
        .iter()
        .any(|f| f.path() == "Cargo.toml" && f.regex().is_none())
    {
        crate::workspace::cargo_version_inheritors(root)
    } else {
        Vec::new()
    };
    for file in config
        .workspace
        .pin_files
        .iter()
        .map(String::as_str)
        .chain(locks)
    {
        rewrite(file, None, Some(key))?;
        if file == "Cargo.lock" {
            for member in &inheritors {
                rewrite(file, None, Some(&member.name))?;
            }
        }
        // uv.lock moves the pin of every project in the workspace, also a
        // dev group or a project that is no package here. Their
        // pyproject.toml must move with it, or `uv sync --locked` fails.
        if file.rsplit('/').next() == Some("uv.lock")
            && let Ok(lock) = fs::read_to_string(root.join(file))
        {
            let dir = file.rsplit_once('/').map_or(".", |(dir, _)| dir);
            // A path dependency outside the repo is not ours to move.
            for project in handler::uv_lock_projects(&lock) {
                if let Some(pyproject) =
                    crate::config::inside(dir, &format!("{project}/pyproject.toml"))
                {
                    rewrite(&pyproject, None, Some(key))?;
                }
            }
        }
    }
    let dependents = packages.iter().filter(|p| {
        p.dependencies.iter().any(|d| d == name) && plan.iter().any(|r| r.package == p.name)
    });
    for dependent in dependents {
        if let Some(d) = config.packages.get(&dependent.name) {
            for file in d
                .versioning
                .files
                .iter()
                .filter(|f| !is_lock_file(f.path()))
            {
                rewrite(file.path(), file.regex(), Some(key))?;
            }
            if let Some((file, _)) = crate::repo::dynamic_pyproject(root, d)? {
                rewrite(&file, None, Some(key))?;
            }
        }
    }

    // Changelog, unless the package keeps none or this is a pre-release
    // and config.versioning.prerelease_changelog is false.
    if let Some(changelog) = &package.versioning.changelog
        && (config.versioning.prerelease_changelog || !release.to.is_prerelease())
    {
        let path = root.join(changelog);
        let before = match fs::read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "# Changelog\n".to_string(),
            other => other.with_context(|| changelog.clone())?,
        };
        let after = insert_entry(
            &before.replace("\r\n", "\n"),
            &render_entry(release, changesets, plan),
        );
        let after = keep_endings(&before, after);
        if after != before {
            fs::write(&path, after)?;
            written.push(path);
        }
    }

    Ok(written)
}

/// changesets-github style: a heading per version, a section per bump
/// level, one line per changeset, an "Updated dependencies" line for
/// bumps the tool added itself, and an "Updated external dependencies"
/// line for dependency bot updates.
pub fn render_entry(
    release: &PlannedRelease,
    changesets: &[Changeset],
    plan: &[PlannedRelease],
) -> String {
    let mut out = format!("## {}\n", release.to);
    for (level, title) in [
        (BumpLevel::Major, "Major Changes"),
        (BumpLevel::Minor, "Minor Changes"),
        (BumpLevel::Patch, "Patch Changes"),
    ] {
        let mut lines: Vec<String> = changesets
            .iter()
            .filter(|c| {
                !c.external_dependencies && c.unreleased_for(&release.package) == Some(level)
            })
            .map(|c| bullet(&c.summary, c.attribution.as_deref()))
            .collect();
        if level == release.level
            && release.changesets.is_empty()
            && release.bumped_dependencies.is_empty()
            && !release.fixed_with.is_empty()
        {
            let members: Vec<String> = release
                .fixed_with
                .iter()
                .filter_map(|m| plan.iter().find(|r| &r.package == m))
                .map(|r| format!("{}@{}", r.package, r.to))
                .collect();
            lines.push(format!("- Released with {}", members.join(", ")));
        }
        if level == release.level && release.changesets.is_empty() && release.from.is_prerelease() {
            lines.push(format!(
                "- Promotes `{}` with no further changes",
                release.from
            ));
        }
        if level == BumpLevel::Patch && !release.bumped_dependencies.is_empty() {
            let deps: Vec<String> = release
                .bumped_dependencies
                .iter()
                .filter_map(|d| plan.iter().find(|r| &r.package == d))
                .map(|r| format!("{}@{}", r.package, r.to))
                .collect();
            lines.push(format!("- Updated dependencies: {}", deps.join(", ")));
        }
        // Spec: DependencyUpdate.
        if level == BumpLevel::Patch
            && let Some(c) = changesets
                .iter()
                .find(|c| c.external_dependencies && c.unreleased_for(&release.package).is_some())
        {
            lines.push(format!("- Updated external dependencies: {}", c.summary));
        }
        if !lines.is_empty() {
            out.push_str(&format!("\n### {title}\n\n{}\n", lines.join("\n")));
        }
    }
    out
}

fn bullet(summary: &str, attribution: Option<&str>) -> String {
    let mut lines = summary.lines();
    let first = lines.next().unwrap_or("");
    let rest: String = lines.map(|l| format!("\n  {l}")).collect();
    match attribution {
        Some(a) => format!("- {first} {a}{rest}"),
        None => format!("- {first}{rest}"),
    }
}

/// Put the entry under the top-level heading, above older entries.
fn insert_entry(changelog: &str, entry: &str) -> String {
    let at = changelog
        .find("\n## ")
        .map(|i| i + 1)
        .or_else(|| {
            changelog
                .strip_prefix("# ")
                .map(|_| changelog.find('\n').map_or(changelog.len(), |i| i + 1))
        })
        .unwrap_or(0);
    let (head, tail) = changelog.split_at(at);
    let head = if head.is_empty() || head.ends_with("\n\n") {
        head.to_string()
    } else {
        format!("{}\n", head.trim_end_matches('\n')) + "\n"
    };
    let sep = if tail.is_empty() { "" } else { "\n" };
    format!("{head}{entry}{sep}{tail}")
}

/// Give `after` the line ending and the final newline of `before`. A JSON
/// file comes back from its serializer with neither, and a changelog
/// entry is rendered with `\n`. A file that mixes line endings keeps
/// what the edit gave it.
fn keep_endings(before: &str, mut after: String) -> String {
    let newlines = before.matches('\n').count();
    let crlf = newlines > 0 && newlines == before.matches("\r\n").count();
    if crlf {
        after = after.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    if before.ends_with('\n') && !after.ends_with('\n') {
        after.push_str(if crlf { "\r\n" } else { "\n" });
    } else if !before.is_empty() && !before.ends_with('\n') {
        after.truncate(after.trim_end_matches(['\r', '\n']).len());
    }
    after
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::plan;

    const CONFIG: &str = r#"
[workspace]
pin_files = ["Cargo.toml", "Cargo.lock"]

[packages.livekit-protocol]
path = "livekit-protocol"
versioning.files = ["Cargo.toml"]
versioning.changelog = "CHANGELOG.md"

[packages.livekit-api]
path = "livekit-api"
versioning.files = ["Cargo.toml"]
versioning.changelog = "CHANGELOG.md"
"#;

    struct Repo(PathBuf);

    impl Repo {
        fn new(test: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("verwalter-{}-{test}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let files = [
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"livekit-protocol\", \"livekit-api\"]\n\n[workspace.dependencies]\nlivekit-protocol = { version = \"0.3.1\", path = \"livekit-protocol\" }\n",
                ),
                (
                    "Cargo.lock",
                    "version = 4\n\n[[package]]\nname = \"livekit-api\"\nversion = \"0.4.3\"\n\n[[package]]\nname = \"livekit-protocol\"\nversion = \"0.3.1\"\n",
                ),
                (
                    "livekit-protocol/Cargo.toml",
                    "[package]\nname = \"livekit-protocol\"\nversion = \"0.3.1\"\n",
                ),
                (
                    "livekit-protocol/CHANGELOG.md",
                    "# Changelog\n\n## 0.3.1\n\n### Patch Changes\n\n- old fix\n",
                ),
                (
                    "livekit-api/Cargo.toml",
                    "[package]\nname = \"livekit-api\"\nversion = \"0.4.3\"\n\n[dependencies]\nlivekit-protocol = { workspace = true }\nlivekit-protocol-direct = { version = \"0.3.1\" }\n",
                ),
            ];
            for (rel, content) in files {
                let p = root.join(rel);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(p, content).unwrap();
            }
            Self(root)
        }
        fn read(&self, rel: &str) -> String {
            fs::read_to_string(self.0.join(rel)).unwrap()
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn state() -> Vec<PackageState> {
        vec![
            PackageState::new("livekit-protocol", "0.3.1".parse().unwrap(), vec![]),
            PackageState::new(
                "livekit-api",
                "0.4.3".parse().unwrap(),
                vec!["livekit-protocol".into()],
            ),
        ]
    }

    #[test]
    fn unreadable_changelog_is_an_error_not_overwritten() {
        let repo = Repo::new("bad-changelog");
        let log = repo.0.join("livekit-protocol/CHANGELOG.md");
        fs::write(&log, b"# Changelog\n\xff history\n").unwrap();
        let config = Config::parse(CONFIG).unwrap();
        let changesets =
            [Changeset::parse("a.md", "---\nlivekit-protocol: patch\n---\nfix\n").unwrap()];
        let p = plan(&state(), &changesets, BumpLevel::Patch);

        assert!(apply(&repo.0, &config, &state(), &changesets, &p, &p[0]).is_err());
        assert_eq!(fs::read(&log).unwrap(), b"# Changelog\n\xff history\n");
    }

    #[test]
    fn protocol_release_updates_files_pins_and_changelog() {
        let repo = Repo::new("protocol");
        let config = Config::parse(CONFIG).unwrap();
        let changesets = [Changeset::parse(
            "a.md",
            "---\nlivekit-protocol: minor\n---\nNegotiated data channels\nwith details\n",
        )
        .unwrap()];
        let p = plan(&state(), &changesets, BumpLevel::Patch);

        let written = apply(&repo.0, &config, &state(), &changesets, &p, &p[0]).unwrap();
        let names: Vec<String> = written
            .iter()
            .map(|w| w.strip_prefix(&repo.0).unwrap().display().to_string())
            .collect();
        // livekit-api inherits the pin via `workspace = true`, so its manifest stays as is.
        assert_eq!(
            names,
            [
                "livekit-protocol/Cargo.toml",
                "Cargo.toml",
                "Cargo.lock",
                "livekit-protocol/CHANGELOG.md"
            ]
        );

        assert!(
            repo.read("livekit-protocol/Cargo.toml")
                .contains("version = \"0.4.0\"")
        );
        assert!(
            repo.read("Cargo.toml")
                .contains("livekit-protocol = { version = \"0.4.0\"")
        );
        let lock = repo.read("Cargo.lock");
        assert!(lock.contains("name = \"livekit-protocol\"\nversion = \"0.4.0\""));
        assert!(
            lock.contains("name = \"livekit-api\"\nversion = \"0.4.3\""),
            "api untouched in the lock"
        );
        assert_eq!(
            repo.read("livekit-protocol/CHANGELOG.md"),
            "# Changelog\n\n## 0.4.0\n\n### Minor Changes\n\n- Negotiated data channels\n  with details\n\n## 0.3.1\n\n### Patch Changes\n\n- old fix\n"
        );
    }

    #[test]
    fn root_lock_of_the_own_format_moves_without_being_listed() {
        let repo = Repo::new("root-lock");
        // livekit-api is a Python package here, named like the crate
        // entry in Cargo.lock that is not its own.
        fs::write(
            repo.0.join("livekit-api/pyproject.toml"),
            "[project]\nname = \"livekit-api\"\nversion = \"0.4.3\"\n",
        )
        .unwrap();
        let config = Config::parse(
            "[packages.livekit-protocol]\npath = \"livekit-protocol\"\nversioning.files = [\"Cargo.toml\"]\n\n[packages.livekit-api]\npath = \"livekit-api\"\nversioning.files = [\"pyproject.toml\"]\n",
        )
        .unwrap();
        let state = vec![
            PackageState::new("livekit-protocol", "0.3.1".parse().unwrap(), vec![]),
            PackageState::new("livekit-api", "0.4.3".parse().unwrap(), vec![]),
        ];
        let changesets = [Changeset::parse(
            "a.md",
            "---\nlivekit-protocol: minor\nlivekit-api: minor\n---\nx\n",
        )
        .unwrap()];
        let p = plan(&state, &changesets, BumpLevel::Patch);
        for release in &p {
            apply(&repo.0, &config, &state, &changesets, &p, release).unwrap();
        }

        let lock = repo.read("Cargo.lock");
        assert!(lock.contains("name = \"livekit-protocol\"\nversion = \"0.4.0\""));
        assert!(
            lock.contains("name = \"livekit-api\"\nversion = \"0.4.3\""),
            "the Python release leaves the crate entry alone"
        );
    }

    #[test]
    fn dependent_release_writes_updated_dependencies_line() {
        let repo = Repo::new("api");
        let config = Config::parse(CONFIG).unwrap();
        let changesets =
            [Changeset::parse("a.md", "---\nlivekit-protocol: minor\n---\nx\n").unwrap()];
        let p = plan(&state(), &changesets, BumpLevel::Patch);
        let api = p.iter().find(|r| r.package == "livekit-api").unwrap();

        apply(&repo.0, &config, &state(), &changesets, &p, api).unwrap();
        assert!(
            repo.read("livekit-api/Cargo.toml")
                .contains("version = \"0.4.4\"")
        );
        // Created from scratch: no changelog existed.
        assert_eq!(
            repo.read("livekit-api/CHANGELOG.md"),
            "# Changelog\n\n## 0.4.4\n\n### Patch Changes\n\n- Updated dependencies: livekit-protocol@0.4.0\n"
        );
    }

    #[test]
    fn line_endings_and_final_newline_stay() {
        let repo = Repo::new("endings");
        let write = |rel: &str, content: &str| fs::write(repo.0.join(rel), content).unwrap();
        write(
            "livekit-protocol/package.json",
            "{\r\n  \"name\": \"livekit-protocol\",\r\n  \"version\": \"0.3.1\"\r\n}\r\n",
        );
        write(
            "livekit-protocol/CHANGELOG.md",
            "# Changelog\r\n\r\n## 0.3.1\r\n\r\n- old fix\r\n",
        );
        // No final newline, and `\n`.
        write(
            "livekit-protocol/deno.json",
            "{\n  \"version\": \"0.3.1\"\n}",
        );
        let config = Config::parse(
            "[packages.livekit-protocol]\npath = \"livekit-protocol\"\nversioning.files = [\"package.json\", \"deno.json\"]\nversioning.changelog = \"CHANGELOG.md\"\n",
        )
        .unwrap();
        let state = vec![PackageState::new(
            "livekit-protocol",
            "0.3.1".parse().unwrap(),
            vec![],
        )];
        let changesets =
            [Changeset::parse("a.md", "---\nlivekit-protocol: minor\n---\nx\n").unwrap()];
        let p = plan(&state, &changesets, BumpLevel::Patch);

        apply(&repo.0, &config, &state, &changesets, &p, &p[0]).unwrap();
        assert_eq!(
            repo.read("livekit-protocol/package.json"),
            "{\r\n  \"name\": \"livekit-protocol\",\r\n  \"version\": \"0.4.0\"\r\n}\r\n"
        );
        assert_eq!(
            repo.read("livekit-protocol/CHANGELOG.md"),
            "# Changelog\r\n\r\n## 0.4.0\r\n\r\n### Minor Changes\r\n\r\n- x\r\n\r\n## 0.3.1\r\n\r\n- old fix\r\n"
        );
        assert_eq!(
            repo.read("livekit-protocol/deno.json"),
            "{\n  \"version\": \"0.4.0\"\n}"
        );
    }

    #[test]
    fn insert_entry_handles_missing_heading() {
        assert_eq!(insert_entry("", "## 1.0.0\n"), "## 1.0.0\n");
        assert_eq!(
            insert_entry("## 0.9.0\n", "## 1.0.0\n"),
            "## 1.0.0\n\n## 0.9.0\n"
        );
    }

    #[test]
    fn workspace_package_version_moves_inheriting_crates_in_the_lock() {
        // plugin-krisp-viva-internal: one product named like no crate,
        // two private crates on [workspace.package], one crate of its own.
        let root = std::env::temp_dir().join(format!(
            "verwalter-{}-workspace-package",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let repo = Repo(root);
        for (rel, content) in [
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.package]\nversion = \"0.2.3\"\npublish = false\n",
            ),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"krisp-sys\"\nversion = \"1.2.0\"\n\n[[package]]\nname = \"plugins-krisp\"\nversion = \"0.2.3\"\n\n[[package]]\nname = \"plugins-krisp-uniffi\"\nversion = \"0.2.3\"\n",
            ),
            (
                "crates/sys/Cargo.toml",
                "[package]\nname = \"krisp-sys\"\nversion = \"1.2.0\"\npublish = false\n",
            ),
            (
                "crates/plugin/Cargo.toml",
                "[package]\nname = \"plugins-krisp\"\nversion.workspace = true\npublish.workspace = true\n",
            ),
            (
                "crates/uniffi/Cargo.toml",
                "[package]\nname = \"plugins-krisp-uniffi\"\nversion.workspace = true\npublish.workspace = true\n",
            ),
        ] {
            let p = repo.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }
        let config = Config::parse(
            "[packages.krisp]\npath = \".\"\nversioning.files = [\"Cargo.toml\", \"Cargo.lock\"]\n",
        )
        .unwrap();
        let state = vec![PackageState::new("krisp", "0.2.3".parse().unwrap(), vec![])];
        let changesets = [Changeset::parse("a.md", "---\nkrisp: patch\n---\nx\n").unwrap()];
        let p = plan(&state, &changesets, BumpLevel::Patch);

        let written = apply(&repo.0, &config, &state, &changesets, &p, &p[0]).unwrap();
        let names: Vec<String> = written
            .iter()
            .map(|w| w.strip_prefix(&repo.0).unwrap().display().to_string())
            .collect();
        assert_eq!(names, ["Cargo.toml", "Cargo.lock", "CHANGELOG.md"]);
        assert!(repo.read("Cargo.toml").contains("version = \"0.2.4\""));
        let lock = repo.read("Cargo.lock");
        assert!(lock.contains("name = \"plugins-krisp\"\nversion = \"0.2.4\""));
        assert!(lock.contains("name = \"plugins-krisp-uniffi\"\nversion = \"0.2.4\""));
        assert!(
            lock.contains("name = \"krisp-sys\"\nversion = \"1.2.0\""),
            "a crate with its own version stays"
        );
    }

    // Issue #128: python-sdks keeps each version in version.py, so the
    // dynamic pyproject.toml is in no versioning.files list. Its
    // requirement still makes livekit-api a dependent, and a major release
    // moves the whole range in pyproject.toml and uv.lock.
    #[test]
    fn dynamic_pyproject_requirement_is_a_dependency_and_moves() {
        let root =
            std::env::temp_dir().join(format!("verwalter-{}-dynamic-py", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let _cleanup = Repo(root.clone());
        let pyproject = |name: &str, deps: &str| {
            format!(
                "[project]\nname = \"{name}\"\ndynamic = [\"version\"]\ndependencies = [{deps}]\n"
            )
        };
        let files = [
            // A dev group on livekit-api makes no dependency, so no cycle.
            (
                "livekit-protocol/pyproject.toml",
                pyproject("livekit-protocol", "")
                    + "\n[dependency-groups]\ndev = [\"livekit-api>=1.0.0\"]\n",
            ),
            ("livekit-protocol/livekit/protocol/version.py", "__version__ = \"2.0.1\"\n".into()),
            ("livekit-api/pyproject.toml", pyproject("livekit-api", "\"livekit-protocol>=2.0.1,<3.0.0\"")),
            ("livekit-api/livekit/api/version.py", "__version__ = \"1.0.0\"\n".into()),
            // The workspace root is no package, but its dev group pins
            // livekit-protocol in pyproject.toml and in uv.lock.
            (
                "pyproject.toml",
                "[project]\nname = \"python-sdks\"\nversion = \"0.1.0\"\n\n[dependency-groups]\ndev = [\"livekit-protocol>=2.0.1,<3.0.0\"]\n".into(),
            ),
            (
                "uv.lock",
                "version = 1\n\n[[package]]\nname = \"livekit-api\"\nsource = { editable = \"livekit-api\" }\n\n[package.metadata]\nrequires-dist = [{ name = \"livekit-protocol\", editable = \"livekit-protocol\", specifier = \">=2.0.1,<3.0.0\" }]\n\n[[package]]\nname = \"livekit-protocol\"\nsource = { editable = \"livekit-protocol\" }\n\n[[package]]\nname = \"python-sdks\"\nversion = \"0.1.0\"\nsource = { virtual = \".\" }\n\n[package.metadata.requires-dev]\ndev = [{ name = \"livekit-protocol\", editable = \"livekit-protocol\", specifier = \">=2.0.1,<3.0.0\" }]\n\n[[package]]\nname = \"outside\"\nsource = { editable = \"../outside\" }\n".into(),
            ),
            // uv.lock names a path dependency outside the repo. A directory
            // of the same name inside the repo is not that project.
            (
                "outside/pyproject.toml",
                pyproject("outside", "\"livekit-protocol>=2.0.1,<3.0.0\""),
            ),
        ];
        for (rel, content) in files {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }
        let config = Config::parse(
            "[packages.livekit-protocol]\npath = \"livekit-protocol\"\nversioning.files = [{ path = \"livekit/protocol/version.py\", regex = '__version__ = \"(?<version>[^\"]+)\"' }]\nversioning.changelog = false\n\n[packages.livekit-api]\npath = \"livekit-api\"\nversioning.files = [{ path = \"livekit/api/version.py\", regex = '__version__ = \"(?<version>[^\"]+)\"' }]\nversioning.changelog = false\n",
        )
        .unwrap();
        let (state, _) = crate::repo::Repo::load_packages(&root, &config).unwrap();
        let api = state.iter().find(|p| p.name == "livekit-api").unwrap();
        assert_eq!(api.dependencies, vec!["livekit-protocol"]);
        let protocol = state.iter().find(|p| p.name == "livekit-protocol").unwrap();
        assert!(protocol.dependencies.is_empty());

        let changesets =
            [Changeset::parse("a.md", "---\nlivekit-protocol: major\n---\nx\n").unwrap()];
        let p = plan(&state, &changesets, BumpLevel::Patch);
        assert_eq!(p.len(), 2, "livekit-api gets a dependent bump");
        for release in &p {
            apply(&root, &config, &state, &changesets, &p, release).unwrap();
        }
        let read = |rel: &str| fs::read_to_string(root.join(rel)).unwrap();
        assert!(read("livekit-api/pyproject.toml").contains("\"livekit-protocol>=3.0.0,<4.0.0\""));
        assert!(read("pyproject.toml").contains("\"livekit-protocol>=3.0.0,<4.0.0\""));
        assert!(read("outside/pyproject.toml").contains("\"livekit-protocol>=2.0.1,<3.0.0\""));
        let lock = read("uv.lock");
        assert!(
            !lock.contains("<3.0.0"),
            "requires-dist and requires-dev move: {lock}"
        );
        assert!(
            !lock.contains("version = \"3.0.0\""),
            "uv leaves dynamic versions out"
        );
    }
}
