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

/// The `install_scope` of the config hierarchy each registered project config
/// file belongs to, from those files' own `[settings]`. Settings are merged for the
/// project mise runs in, so another project's tools (a tracked config `mise prune`
/// reads, a monorepo root) must not go by them.
static FILE_SCOPES: std::sync::RwLock<Option<std::collections::HashMap<PathBuf, String>>> =
    std::sync::RwLock::new(None);

/// The `install_scope` that applies to a tool that `source` declares: the tool's own
/// option, else the setting of the config hierarchy that declares it, else (for the
/// command line and the environment, which belong to the current project) the
/// setting.
pub(crate) fn scope_of(source: &ToolSource, option: Option<&str>) -> String {
    let from_file = || {
        let path = source.path()?;
        FILE_SCOPES.read().unwrap().as_ref()?.get(path).cloned()
    };
    let scope = option
        .map(str::to_string)
        .or_else(from_file)
        .unwrap_or_else(|| {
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
fn enabled_for(source: &ToolSource, option: Option<&str>) -> bool {
    if scope_of(source, option) != "project" {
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
    // Asked for on every install path of a project's tool, so the canonical path,
    // the `.git` lookup and the hash are worked out once per root.
    static MEMO: std::sync::Mutex<Option<std::collections::HashMap<(PathBuf, bool), PathBuf>>> =
        std::sync::Mutex::new(None);
    let key = (root.to_path_buf(), settings.install_scope_worktrees);
    if let Some(dir) = MEMO.lock().unwrap().as_ref().and_then(|m| m.get(&key)) {
        return dir.clone();
    }
    let dir = project_dir_uncached(root, settings.install_scope_worktrees);
    MEMO.lock()
        .unwrap()
        .get_or_insert_with(Default::default)
        .insert(key, dir.clone());
    dir
}

fn project_dir_uncached(root: &Path, worktrees: bool) -> PathBuf {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let (name_of, key) = match worktrees.then(|| git_common_dir(&root)).flatten() {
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
pub fn installs_dir_for_root(root: &Path) -> PathBuf {
    project_dir(root).join("installs")
}

/// The config root of the project a tool that `source` declares belongs to: a
/// project config file's own config root. A tool named on the command line or in a
/// `MISE_<TOOL>_VERSION` variable belongs to the current project, so
/// `mise use node@22` installs where the config it writes will look. Global and
/// system config, and tool stubs, belong to no project.
fn project_root_of(source: &ToolSource, option: Option<&str>) -> Option<PathBuf> {
    if !enabled_for(source, option) {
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

/// The installs directory for `request`, when it belongs to a project: its own
/// `install_scope` option, else the setting, decides.
pub fn request_installs_dir(request: &ToolRequest) -> Option<PathBuf> {
    project_root_of(request.source(), request.install_scope())
        .map(|root| installs_dir_for_root(&root))
}

/// Whether `request` belongs to no project although it comes from somewhere that
/// says whose it is (a config file, the command line, the environment, a tool
/// stub). A copy of its version in a project's own installs is that project's,
/// so it is never the answer for such a request. A request of unknown source,
/// as listing installed versions makes, sees every registered directory.
pub(crate) fn outside_projects(request: &ToolRequest) -> bool {
    !matches!(request.source(), ToolSource::Unknown) && request_installs_dir(request).is_none()
}

/// [`crate::env::find_in_shared_installs`] for `request`: one that belongs to no
/// project does not look in projects' installs.
pub(crate) fn find_in_shared_installs(
    request: &ToolRequest,
    primary_path: PathBuf,
    tool_dir_name: &str,
    pathname: &str,
) -> PathBuf {
    if outside_projects(request) {
        crate::env::find_in_shared_installs_outside_projects(primary_path, tool_dir_name, pathname)
    } else {
        crate::env::find_in_shared_installs(primary_path, tool_dir_name, pathname)
    }
}

/// The shared install directories `request` may find its tool in.
pub(crate) fn shared_install_dirs_for(request: &ToolRequest) -> Vec<PathBuf> {
    if outside_projects(request) {
        crate::env::shared_install_dirs_outside_projects()
    } else {
        crate::env::shared_install_dirs()
    }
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

/// The project directory of `root`, without creating it. When it exists, `root`
/// is recorded among its roots (once per process), so a directory that a package
/// manager created is listed and pruned like one mise created.
pub(crate) fn project_dir_recorded(root: &Path) -> PathBuf {
    static RECORDED: std::sync::Mutex<Option<std::collections::HashSet<PathBuf>>> =
        std::sync::Mutex::new(None);
    let dir = project_dir(root);
    if dir.is_dir()
        && RECORDED
            .lock()
            .unwrap()
            .get_or_insert_with(Default::default)
            .insert(root.to_path_buf())
        && let Err(err) = ensure_project_dir(root)
    {
        debug!(
            "could not record {} in {}: {err:#}",
            root.display(),
            dir.display()
        );
    }
    dir
}

fn read_meta(dir: &Path) -> Option<ProjectMeta> {
    let content = std::fs::read_to_string(dir.join(META_FILE)).ok()?;
    toml::from_str(&content).ok()
}

/// [`request_installs_dir`] for a tool about to be installed: the project directory
/// records which config root it belongs to.
pub(crate) fn install_target(request: &ToolRequest) -> Result<Option<PathBuf>> {
    let Some(root) = project_root_of(request.source(), request.install_scope()) else {
        return Ok(None);
    };
    let dir = ensure_project_dir(&root)?.join("installs");
    // A project's first install creates its installs directory after the config
    // registered what existed, so it is registered here: a tool installed later in
    // the same run (an npm tool waiting for the project's node) must find it.
    if !crate::env::project_install_dirs().contains(&dir) {
        crate::env::add_project_install_dirs(vec![dir.clone()]);
        crate::toolset::install_state::reset_tools();
    }
    Ok(Some(dir))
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
    list_projects().iter().flat_map(package_bin_dirs).collect()
}

/// The projects whose packages (`install_scope = "packages"`) provide `bin_name`.
pub(crate) fn projects_with_package_bin(bin_name: &str) -> Vec<Project> {
    let names = if cfg!(windows) {
        vec![
            format!("{bin_name}.exe"),
            format!("{bin_name}.cmd"),
            bin_name.to_string(),
        ]
    } else {
        vec![bin_name.to_string()]
    };
    list_projects()
        .into_iter()
        .filter(|project| {
            package_bin_dirs(project)
                .iter()
                .any(|dir| names.iter().any(|name| dir.join(name).is_file()))
        })
        .collect()
}

fn package_bin_dirs(project: &Project) -> Vec<PathBuf> {
    let mut dirs = vec![];
    let Ok(tools) = std::fs::read_dir(project.dir.join("packages")) else {
        return dirs;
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
    dirs
}

/// The install directories of live projects that the project's config no longer
/// selects: a config that requests `node = "22"` keeps only the version it
/// resolves to, as `mise prune` does for the user's installs. A project whose
/// config cannot be loaded keeps everything, and so does a tool whose selected
/// version is not installed in the project: not being able to tell is never
/// "unused". Packages (`install_scope = "packages"`) are never listed; they are
/// what the user installed, and `mise projects rm` removes them.
pub async fn unused_versions(config: &std::sync::Arc<Config>) -> Vec<PathBuf> {
    let mut unused = vec![];
    for project in list_projects() {
        if project.meta.roots.is_empty() || project.is_orphan() {
            continue;
        }
        let Some(selected) = selected_of(config, &project).await else {
            continue;
        };
        let Ok(tools) = std::fs::read_dir(project.dir.join("installs")) else {
            continue;
        };
        for tool in tools.flatten() {
            let tool_name = tool.file_name().to_string_lossy().to_string();
            if tool_name.starts_with('.') {
                continue;
            }
            let keep = selected.get(&tool_name);
            if keep.is_some_and(Option::is_none) {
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
                let path = version.path();
                if !keep.is_some_and(|k| k.as_ref().is_some_and(|k| k.contains(&path))) {
                    unused.push(path);
                }
            }
        }
    }
    unused
}

/// The install paths each tool of the project's config resolves to, by tool
/// directory name across the project's roots. `None` for a tool means keep all of
/// its versions: one of its selected versions is not installed in the project.
async fn selected_of(
    config: &std::sync::Arc<Config>,
    project: &Project,
) -> Option<std::collections::HashMap<String, Option<Vec<PathBuf>>>> {
    let mut selected: std::collections::HashMap<String, Option<Vec<PathBuf>>> = Default::default();
    for root in project.meta.roots.iter().filter(|root| root.is_dir()) {
        let root_config = match crate::daemons::glue::config_for_root(config, root).await {
            Ok(c) => c,
            Err(err) => {
                debug!("keeping project {}: {err:#}", project.id());
                return None;
            }
        };
        let ts = match root_config.get_toolset().await {
            Ok(ts) => ts,
            Err(err) => {
                debug!("keeping project {}: {err:#}", project.id());
                return None;
            }
        };
        for (backend, tv) in ts.list_current_versions() {
            let entry = selected
                .entry(backend.ba().tool_dir_name())
                .or_insert_with(|| Some(vec![]));
            let path = tv.install_path();
            match entry {
                Some(paths) if path.starts_with(&project.dir) && path.is_dir() => paths.push(path),
                _ => *entry = None,
            }
        }
    }
    Some(selected)
}

/// The projects none of whose roots exists any more.
pub fn orphans() -> Vec<Project> {
    list_projects()
        .into_iter()
        .filter(Project::is_orphan)
        .collect()
}

/// The installs directories of the project config files in `config_files`, which
/// also records the `install_scope` of each one's hierarchy.
fn dirs_of<'a>(
    config_files: impl IntoIterator<Item = &'a std::sync::Arc<dyn ConfigFile>>,
) -> Vec<PathBuf> {
    let files: Vec<&std::sync::Arc<dyn ConfigFile>> = config_files.into_iter().collect();
    record_scopes(&files);
    let mut dirs: Vec<PathBuf> = vec![];
    for cf in files {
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

/// Records, for each project config file in `files`, the `install_scope` of its
/// hierarchy: its own `[settings]`, else the nearest project config file in an
/// ancestor directory that sets it, else a global or system file that does. With
/// none set, the environment's `MISE_INSTALL_SCOPE`, else `user`. `files` need not
/// be in precedence order, so a flat list such as the tracked configs works too.
pub(crate) fn record_scopes(files: &[&std::sync::Arc<dyn ConfigFile>]) {
    let own =
        |cf: &std::sync::Arc<dyn ConfigFile>| cf.settings().and_then(|s| s.install_scope.clone());
    let global = files
        .iter()
        .filter(|cf| ConfigProvenance::from_path(cf.get_path()).scope() != ConfigFileScope::Project)
        .find_map(|cf| own(cf));
    let mut scopes = FILE_SCOPES.write().unwrap();
    let scopes = scopes.get_or_insert_with(Default::default);
    for cf in files {
        let path = cf.get_path();
        if ConfigProvenance::from_path(path).scope() != ConfigFileScope::Project {
            continue;
        }
        let root = config_root(path);
        let nearest = files
            .iter()
            .filter(|other| {
                ConfigProvenance::from_path(other.get_path()).scope() == ConfigFileScope::Project
            })
            .filter_map(|other| {
                let other_root = config_root(other.get_path());
                let scope = own(other)?;
                root.starts_with(&other_root).then_some((
                    other_root.components().count(),
                    other.get_path() == path,
                    scope,
                ))
            })
            .max_by_key(|(depth, is_self, _)| (*depth, *is_self))
            .map(|(_, _, scope)| scope);
        let scope = nearest
            .or_else(|| global.clone())
            .or_else(|| std::env::var("MISE_INSTALL_SCOPE").ok())
            .unwrap_or_else(|| "user".to_string());
        scopes.insert(path.to_path_buf(), scope);
    }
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

/// Whether `version` counts as installed for `request`. A project's tool sees only
/// the versions in that project, so a fuzzy request such as `node = "22"` cannot
/// resolve to a copy in the user's data dir. A tool that belongs to no project does
/// not see a version installed only in a project's own installs. Every other
/// request sees every installed version.
pub(crate) fn has_version(request: &ToolRequest, tool_dir_name: &str, version: &str) -> bool {
    let in_dir = |dir: &Path| version_in(&dir.join(tool_dir_name), version);
    if let Some(dir) = request_installs_dir(request) {
        return in_dir(&dir);
    }
    if !outside_projects(request) || crate::install_layout::resolver::enabled() {
        return true;
    }
    if !crate::env::project_install_dirs().iter().any(|d| in_dir(d)) {
        return true;
    }
    in_dir(&crate::dirs::INSTALLS)
        || crate::env::shared_install_dirs_outside_projects()
            .iter()
            .any(|d| in_dir(d))
}

/// Whether `tool_dir` holds `version`: under its path name (`:` and `/` become
/// `-`), or with a private identity suffix after `~` (a lock graph's).
fn version_in(tool_dir: &Path, version: &str) -> bool {
    let name = version.replace([':', '/'], "-");
    if std::fs::symlink_metadata(tool_dir.join(&name)).is_ok() {
        return true;
    }
    let prefix = format!("{name}~");
    std::fs::read_dir(tool_dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(&prefix))
    })
}
