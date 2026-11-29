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
use crate::toolset::ToolRequest;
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

/// The `install_scope` that applies: a tool's own option, else the setting.
pub(crate) fn scope_of(option: Option<&str>) -> String {
    let scope = option.map(str::to_string).unwrap_or_else(|| {
        Settings::try_get()
            .map(|settings| settings.install_scope.clone())
            .unwrap_or_default()
    });
    if !matches!(scope.as_str(), "user" | "project" | "packages" | "") {
        warn_once!("unknown install_scope {scope:?}; expected user, project or packages");
    }
    scope
}

/// Whether project installs apply, for a tool whose own `install_scope` option is
/// `option`. The identity layout names install directories by more than the
/// version, which project installs do not follow, so the two are not combined.
fn enabled_for(option: Option<&str>) -> bool {
    if scope_of(option) != "project" {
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

/// The directory of the project whose config root is `root`: named after
/// `install_scope_id` when it is set, otherwise after the project's path, or its
/// git repository with `install_scope_worktrees`.
fn project_dir(root: &Path) -> PathBuf {
    let settings = Settings::get();
    if let Some(id) = settings.install_scope_id.as_deref().map(sanitize)
        && !id.is_empty()
        && id != "."
        && id != ".."
    {
        return projects_dir().join(id);
    }
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let (name_of, key) = match settings
        .install_scope_worktrees
        .then(|| git_common_dir(&root))
        .flatten()
    {
        // The main worktree is the directory that holds the common `.git`.
        Some(common) => (common.parent().unwrap_or(&common).to_path_buf(), common),
        None => (root.clone(), root),
    };
    let name = sanitize(
        &name_of
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
    );
    let hash = crate::hash::hash_sha256_to_str(&key.to_string_lossy());
    projects_dir().join(format!("{name}-{}", &hash[..8]))
}

/// `s` with every character but letters, digits, `-`, `_` and `.` replaced, so
/// it can be one path component.
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The common `.git` directory of the repository `dir` is in: the `.git`
/// directory itself, or for a linked worktree the one its `.git` file points to
/// through `commondir`. Read from disk, without running git.
fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    for dir in dir.ancestors() {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return dot_git.canonicalize().ok();
        }
        if dot_git.is_file() {
            let content = std::fs::read_to_string(&dot_git).ok()?;
            let gitdir = content.strip_prefix("gitdir:")?.trim();
            let gitdir = dir.join(gitdir);
            let common = match std::fs::read_to_string(gitdir.join("commondir")) {
                Ok(common) => gitdir.join(common.trim()),
                Err(_) => gitdir,
            };
            return common.canonicalize().ok();
        }
    }
    None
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
fn project_root_of(source: &ToolSource, option: Option<&str>) -> Option<PathBuf> {
    if !enabled_for(option) {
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
/// project, going by the setting alone.
pub fn installs_dir(source: &ToolSource) -> Option<PathBuf> {
    project_root_of(source, None).map(|root| installs_dir_for_root(&root))
}

/// [`installs_dir`] for `request`, whose own `install_scope` option wins.
pub(crate) fn request_installs_dir(request: &ToolRequest) -> Option<PathBuf> {
    project_root_of(request.source(), request.install_scope())
        .map(|root| installs_dir_for_root(&root))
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
pub(crate) fn install_target(request: &ToolRequest) -> Result<Option<PathBuf>> {
    let Some(root) = project_root_of(request.source(), request.install_scope()) else {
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

/// The version directories of live projects (installs and packages) that no
/// request of the project's config asks for. A project whose config cannot be
/// loaded keeps everything: not being able to tell is never "unused". A request
/// that is not a plain version or prefix (an alias, `latest`, a `ref:`) keeps
/// every version of its tool, and a prefix keeps every version it matches.
pub async fn unused_versions(config: &std::sync::Arc<Config>) -> Vec<PathBuf> {
    let mut unused = vec![];
    for project in list_projects() {
        if project.meta.roots.is_empty() || project.is_orphan() {
            continue;
        }
        let Some(requests) = requests_of(config, &project).await else {
            continue;
        };
        for kind in ["installs", "packages"] {
            let Ok(tools) = std::fs::read_dir(project.dir.join(kind)) else {
                continue;
            };
            for tool in tools.flatten() {
                let tool_name = tool.file_name().to_string_lossy().to_string();
                if tool_name.starts_with('.') {
                    continue;
                }
                let wanted = requests.get(&tool_name);
                if wanted.is_some_and(|r| r.iter().any(|r| !is_plain_version(r))) {
                    continue;
                }
                let Ok(versions) = std::fs::read_dir(tool.path()) else {
                    continue;
                };
                for version in versions.flatten() {
                    let name = version.file_name().to_string_lossy().to_string();
                    let is_dir = version.file_type().is_ok_and(|t| t.is_dir());
                    if name.starts_with('.') || !is_dir {
                        continue;
                    }
                    let keep = wanted.is_some_and(|r| r.iter().any(|r| matches(&name, r)));
                    if !keep {
                        unused.push(version.path());
                    }
                }
            }
        }
    }
    unused
}

/// The requested versions by tool directory name, across the project's roots.
async fn requests_of(
    config: &std::sync::Arc<Config>,
    project: &Project,
) -> Option<std::collections::HashMap<String, Vec<String>>> {
    let mut requests: std::collections::HashMap<String, Vec<String>> = Default::default();
    for root in project.meta.roots.iter().filter(|root| root.is_dir()) {
        let root_config = match crate::daemons::glue::config_for_root(config, root).await {
            Ok(c) => c,
            Err(err) => {
                debug!("keeping project {}: {err:#}", project.id());
                return None;
            }
        };
        let trs = match root_config.get_tool_request_set().await {
            Ok(trs) => trs,
            Err(err) => {
                debug!("keeping project {}: {err:#}", project.id());
                return None;
            }
        };
        for (ba, trs, _) in trs.iter() {
            requests
                .entry(ba.tool_dir_name())
                .or_default()
                .extend(trs.iter().map(|tr| tr.version()));
        }
    }
    Some(requests)
}

/// Whether `request` names a version by its leading characters, as `22`,
/// `22.11.0` or `1.2-rc1` do.
fn is_plain_version(request: &str) -> bool {
    request.starts_with(|c: char| c.is_ascii_digit())
        && request
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_+".contains(c))
}

/// Whether the installed version directory `name` is what `request` asks for:
/// the version itself, or a version below the prefix `request`. A private suffix
/// after `~` (a lock-graph identity) is not part of the version.
fn matches(name: &str, request: &str) -> bool {
    let version = name.split('~').next().unwrap_or(name);
    version == request
        || version.starts_with(&format!("{request}."))
        || version.starts_with(&format!("{request}-"))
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
    let mut dirs: Vec<PathBuf> = vec![];
    for cf in config_files {
        let path = cf.get_path();
        if ConfigProvenance::from_path(path).scope() == ConfigFileScope::Project {
            let dir = installs_dir_for_root(&config_root(path));
            // A tool's own `install_scope` option can put it there with the
            // setting off, so what exists counts either way.
            if dir.is_dir() && !dirs.contains(&dir) {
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
pub(crate) fn has_version(request: &ToolRequest, tool_dir_name: &str, version: &str) -> bool {
    request_installs_dir(request)
        .is_none_or(|dir| std::fs::symlink_metadata(dir.join(tool_dir_name).join(version)).is_ok())
}
