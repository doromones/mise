//! `install_scope = "project"`: tools declared in a project's config file install
//! into `.mise/installs` under that file's config root instead of the user's data
//! directory, and are looked up only there.
//!
//! Only trusted config gets a project installs directory. A directory in a project
//! can be committed to its repository, so for config mise has not been told to
//! trust (a `.tool-versions` file needs no trust to be read), what lies there could
//! run in place of the tool; such tools keep the user's data directory.

use std::path::{Path, PathBuf};

use crate::config::config_file::config_root::config_root;
use crate::config::config_file::{ConfigFile, is_trusted};
use crate::config::provenance::{ConfigFileScope, ConfigProvenance};
use crate::config::{Config, Settings};
use crate::toolset::tool_source::ToolSource;

/// The directory below a project's config root that holds its installs.
const PROJECT_INSTALLS_SUBDIR: &str = ".mise/installs";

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

/// The installs directory of the project whose config root is `root`.
pub(crate) fn installs_dir_for_root(root: &Path) -> PathBuf {
    root.join(PROJECT_INSTALLS_SUBDIR)
}

/// The installs directory of the config file at `path`, if it is a trusted project
/// config file.
fn installs_dir_for_file(path: &Path) -> Option<PathBuf> {
    (ConfigProvenance::from_path(path).scope() == ConfigFileScope::Project && is_trusted(path))
        .then(|| installs_dir_for_root(&config_root(path)))
}

/// The installs directory for a tool that `source` declares, when it belongs in a
/// project: a trusted project config file installs into its own config root. A tool
/// named on the command line or in a `MISE_<TOOL>_VERSION` variable belongs to the
/// current project, so `mise use node@22` installs where the config it writes will
/// look, provided a config file of that project is trusted. Global and system
/// config, and tool stubs, keep the user's data directory.
pub fn installs_dir(source: &ToolSource) -> Option<PathBuf> {
    if !enabled() {
        return None;
    }
    match source {
        ToolSource::ToolVersions(path)
        | ToolSource::MiseToml(path)
        | ToolSource::MiseTomlDaemon(path)
        | ToolSource::IdiomaticVersionFile(path) => installs_dir_for_file(path),
        ToolSource::Argument | ToolSource::Environment(..) => {
            let config = Config::maybe_get()?;
            let root = config.project_root.as_ref()?;
            config
                .config_files
                .keys()
                .any(|path| &config_root(path) == root && installs_dir_for_file(path).is_some())
                .then(|| installs_dir_for_root(root))
        }
        ToolSource::ToolStub(_) | ToolSource::Unknown => None,
    }
}

/// The installs directories of the trusted project config files in `config_files`.
fn dirs_of<'a>(
    config_files: impl IntoIterator<Item = &'a std::sync::Arc<dyn ConfigFile>>,
) -> Vec<PathBuf> {
    if !enabled() {
        return vec![];
    }
    let mut dirs: Vec<PathBuf> = vec![];
    for cf in config_files {
        if let Some(dir) = installs_dir_for_file(cf.get_path())
            && !dirs.contains(&dir)
        {
            dirs.push(dir);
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
