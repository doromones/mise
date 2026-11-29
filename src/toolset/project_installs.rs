//! `install_scope = "project"`: tools declared in a project's config file install
//! into a directory of their own for that project instead of the shared installs
//! directory, and are looked up only there.
//!
//! A project's installs live in the user's data directory, at
//! `projects/<name>-<hash>/installs`, where `<name>` is the config root's directory
//! name and `<hash>` comes from its full path. Nothing is written into the project
//! itself, so a repository cannot ship files that mise would take for an install.
//! Each project directory records the config root it belongs to in `root`, which
//! `mise prune` reads to remove the installs of projects that no longer exist.

use std::path::{Path, PathBuf};

use eyre::Result;

use crate::config::config_file::ConfigFile;
use crate::config::config_file::config_root::config_root;
use crate::config::provenance::{ConfigFileScope, ConfigProvenance};
use crate::config::{Config, Settings};
use crate::toolset::tool_source::ToolSource;

/// The file in a project's directory that names its config root.
const ROOT_FILE: &str = "root";

/// Whether `install_scope` asks for project installs. The identity layout names
/// install directories by more than the version, which project installs do not
/// follow, so the two are not combined.
pub(crate) fn enabled() -> bool {
    if !Settings::try_get().is_ok_and(|settings| settings.install_scope == "project") {
        return false;
    }
    if crate::install_layout::resolver::enabled() {
        warn_once!(
            "install_scope = \"project\" is ignored with install_layout = \"identity\"; tools install into the user's data directory"
        );
        return false;
    }
    true
}

/// The directory that holds every project's installs.
fn projects_dir() -> PathBuf {
    crate::dirs::DATA.join("projects")
}

/// The directory of the project whose config root is `root`.
fn project_dir(root: &Path) -> PathBuf {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let name: String = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let hash = crate::hash::hash_sha256_to_str(&root.to_string_lossy());
    projects_dir().join(format!("{name}-{}", &hash[..8]))
}

/// The installs directory of the project whose config root is `root`.
pub(crate) fn installs_dir_for_root(root: &Path) -> PathBuf {
    project_dir(root).join("installs")
}

/// The config root of the project a tool that `source` declares belongs to: a
/// project config file's own config root. A tool named on the command line or in a
/// `MISE_<TOOL>_VERSION` variable belongs to the current project, so
/// `mise use node@22` installs where the config it writes will look. Global and
/// system config, and tool stubs, belong to no project.
fn project_root_of(source: &ToolSource) -> Option<PathBuf> {
    if !enabled() {
        return None;
    }
    match source {
        ToolSource::ToolVersions(path)
        | ToolSource::MiseToml(path)
        | ToolSource::MiseTomlDaemon(path)
        | ToolSource::IdiomaticVersionFile(path) => (ConfigProvenance::from_path(path).scope()
            == ConfigFileScope::Project)
            .then(|| config_root(path)),
        ToolSource::Argument | ToolSource::Environment(..) => {
            Config::maybe_get().and_then(|config| config.project_root.clone())
        }
        ToolSource::ToolStub(_) | ToolSource::Unknown => None,
    }
}

/// The installs directory for a tool that `source` declares, when it belongs to a
/// project.
pub fn installs_dir(source: &ToolSource) -> Option<PathBuf> {
    project_root_of(source).map(|root| installs_dir_for_root(&root))
}

/// [`installs_dir`] for a tool about to be installed: the project directory
/// records which config root it belongs to.
pub(crate) fn install_target(source: &ToolSource) -> Result<Option<PathBuf>> {
    let Some(root) = project_root_of(source) else {
        return Ok(None);
    };
    let dir = project_dir(&root);
    let root_file = dir.join(ROOT_FILE);
    if !root_file.exists() {
        crate::file::create_dir_all(&dir)?;
        let root = root.canonicalize().unwrap_or(root);
        crate::file::write(&root_file, root.to_string_lossy().as_bytes())?;
    }
    Ok(Some(dir.join("installs")))
}

/// Remove the installs of projects whose config root is gone, or only list them
/// with `dry_run`. Returns the project directories concerned.
pub fn prune_orphans(dry_run: bool) -> Result<Vec<PathBuf>> {
    let mut orphans = vec![];
    let Ok(entries) = std::fs::read_dir(projects_dir()) else {
        return Ok(orphans);
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(root) = std::fs::read_to_string(dir.join(ROOT_FILE)) else {
            continue;
        };
        if Path::new(root.trim()).is_dir() {
            continue;
        }
        if !dry_run {
            crate::file::remove_all(&dir)?;
        }
        orphans.push(dir);
    }
    Ok(orphans)
}

/// The installs directories of the project config files in `config_files`.
fn dirs_of<'a>(
    config_files: impl IntoIterator<Item = &'a std::sync::Arc<dyn ConfigFile>>,
) -> Vec<PathBuf> {
    if !enabled() {
        return vec![];
    }
    let mut dirs: Vec<PathBuf> = vec![];
    for cf in config_files {
        let path = cf.get_path();
        if ConfigProvenance::from_path(path).scope() == ConfigFileScope::Project {
            let dir = installs_dir_for_root(&config_root(path));
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

/// Make the installs directories of the project config files of the loaded config
/// searchable, so `mise ls` and version prefixes see what a project installed. This
/// replaces what an earlier load registered.
pub(crate) fn register<'a>(
    config_files: impl IntoIterator<Item = &'a std::sync::Arc<dyn ConfigFile>>,
) {
    crate::env::set_project_install_dirs(dirs_of(config_files));
}

/// Like [`register`] for a config derived from the loaded one (a monorepo union,
/// another root, a subset of its files): its directories are added, and none of
/// those already registered is dropped.
pub(crate) fn register_more<'a>(
    config_files: impl IntoIterator<Item = &'a std::sync::Arc<dyn ConfigFile>>,
) {
    crate::env::add_project_install_dirs(dirs_of(config_files));
}

/// Whether `version` counts as installed for a tool that `source` declares. A
/// project's tool sees only the versions in that project, so a fuzzy request such
/// as `node = "22"` cannot resolve to a copy in the user's data dir; every other
/// tool sees every installed version.
pub(crate) fn has_version(source: &ToolSource, tool_dir_name: &str, version: &str) -> bool {
    installs_dir(source)
        .is_none_or(|dir| std::fs::symlink_metadata(dir.join(tool_dir_name).join(version)).is_ok())
}
