//! `install_scope = "project"`: tools declared in a project's config file install
//! into a directory of their own for that project instead of the shared installs
//! directory, and are looked up only there.
//!
//! A project's installs live in the user's data directory, at
//! `projects/<name>-<hash>/installs`, where `<name>` is the config root's directory
//! name and `<hash>` comes from its full path. Nothing is written into the project
//! itself, so a repository cannot ship files that mise would take for an install.
//! Each project directory records the config roots it belongs to in
//! `project.toml`, which `mise projects` reads to list projects and to find those
//! whose roots no longer exist.

use std::path::{Path, PathBuf};

use eyre::Result;

use crate::config::config_file::ConfigFile;
use crate::config::config_file::config_root::config_root;
use crate::config::provenance::{ConfigFileScope, ConfigProvenance};
use crate::config::{Config, Settings};
use crate::toolset::tool_source::ToolSource;

/// The file in a project's directory that names its config roots.
const META_FILE: &str = "project.toml";

/// What `project.toml` records about a project directory.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProjectMeta {
    /// The config roots that use this directory. Usually one; several when a
    /// project id is shared (an explicit `project_id`, or worktrees of one repository).
    #[serde(default)]
    pub roots: Vec<PathBuf>,
}

/// A project directory under `projects/`.
#[derive(Debug, Clone)]
pub struct Project {
    pub dir: PathBuf,
    pub meta: ProjectMeta,
}

impl Project {
    /// The directory's name, which is the project's id.
    pub fn id(&self) -> String {
        self.dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    /// Whether none of the roots that use this directory exists any more. A
    /// project whose metadata names no root is never an orphan: nothing says what
    /// it belonged to.
    pub fn is_orphan(&self) -> bool {
        !self.meta.roots.is_empty() && self.meta.roots.iter().all(|root| !root.is_dir())
    }
}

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

/// The project directory of the config root `root`, created if needed, with
/// `root` recorded among its roots.
pub(crate) fn ensure_project_dir(root: &Path) -> Result<PathBuf> {
    let dir = project_dir(root);
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let meta_file = dir.join(META_FILE);
    let mut meta = read_meta(&dir).unwrap_or_default();
    if !meta.roots.contains(&root) {
        meta.roots.push(root);
        crate::file::create_dir_all(&dir)?;
        crate::file::write(&meta_file, toml::to_string(&meta)?)?;
    }
    Ok(dir)
}

fn read_meta(dir: &Path) -> Option<ProjectMeta> {
    let content = std::fs::read_to_string(dir.join(META_FILE)).ok()?;
    toml::from_str(&content).ok()
}

/// [`installs_dir`] for a tool about to be installed: the project directory
/// records which config root it belongs to.
pub(crate) fn install_target(source: &ToolSource) -> Result<Option<PathBuf>> {
    let Some(root) = project_root_of(source) else {
        return Ok(None);
    };
    Ok(Some(ensure_project_dir(&root)?.join("installs")))
}

/// Every project directory, in name order.
pub fn list_projects() -> Vec<Project> {
    let Ok(entries) = std::fs::read_dir(projects_dir()) else {
        return vec![];
    };
    let mut projects: Vec<Project> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| dir.is_dir())
        .map(|dir| Project {
            meta: read_meta(&dir).unwrap_or_default(),
            dir,
        })
        .collect();
    projects.sort_by(|a, b| a.dir.cmp(&b.dir));
    projects
}

/// The installs directories of every project, whichever project mise runs in.
pub(crate) fn all_installs_dirs() -> Vec<PathBuf> {
    list_projects()
        .into_iter()
        .map(|project| project.dir.join("installs"))
        .filter(|dir| dir.is_dir())
        .collect()
}

/// The directories holding package executables of every project.
pub(crate) fn all_package_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![];
    for project in list_projects() {
        let Ok(tools) = std::fs::read_dir(project.dir.join("packages")) else {
            continue;
        };
        for version in tools
            .flatten()
            .filter_map(|tool| std::fs::read_dir(tool.path()).ok())
            .flat_map(|versions| versions.flatten())
        {
            let dir = version.path();
            // npm puts global executables directly in the prefix on Windows.
            if cfg!(windows) {
                dirs.push(dir.clone());
            }
            if dir.join("bin").is_dir() {
                dirs.push(dir.join("bin"));
            }
        }
    }
    dirs
}

/// The projects none of whose roots exists any more.
pub fn orphans() -> Vec<Project> {
    list_projects()
        .into_iter()
        .filter(Project::is_orphan)
        .collect()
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
