//! `install_scope = "project"`: tools declared in a project's config file install
//! into `.mise/installs` under that file's config root instead of the user's data
//! directory, and are looked up only there.

use std::path::{Path, PathBuf};

use crate::config::config_file::ConfigFile;
use crate::config::config_file::config_root::config_root;
use crate::config::provenance::{ConfigFileScope, ConfigProvenance};
use crate::config::{Config, Settings};
use crate::toolset::tool_source::ToolSource;

/// The directory below a project's config root that holds its installs.
const PROJECT_INSTALLS_SUBDIR: &str = ".mise/installs";

/// Whether `install_scope` asks for project installs.
pub(crate) fn enabled() -> bool {
    Settings::try_get().is_ok_and(|settings| settings.install_scope == "project")
}

/// The installs directory of the project whose config root is `root`.
pub(crate) fn installs_dir_for_root(root: &Path) -> PathBuf {
    root.join(PROJECT_INSTALLS_SUBDIR)
}

/// The installs directory for a tool that `source` declares, when it belongs in a
/// project: a project config file installs into its own config root. A tool named on
/// the command line or in a `MISE_<TOOL>_VERSION` variable belongs to the current
/// project, so `mise use node@22` installs where the config it writes will look.
/// Global and system config, and tool stubs, keep the user's data directory.
pub fn installs_dir(source: &ToolSource) -> Option<PathBuf> {
    if !enabled() {
        return None;
    }
    match source {
        ToolSource::ToolVersions(path)
        | ToolSource::MiseToml(path)
        | ToolSource::MiseTomlDaemon(path)
        | ToolSource::IdiomaticVersionFile(path) => (ConfigProvenance::from_path(path).scope()
            == ConfigFileScope::Project)
            .then(|| installs_dir_for_root(&config_root(path))),
        ToolSource::Argument | ToolSource::Environment(..) => Config::maybe_get()
            .and_then(|config| config.project_root.clone())
            .map(|root| installs_dir_for_root(&root)),
        ToolSource::ToolStub(_) | ToolSource::Unknown => None,
    }
}

/// Make the installs directories of the project config files in `config_files`
/// searchable, so `mise ls` and version prefixes see what a project installed.
pub(crate) fn register<'a>(
    config_files: impl IntoIterator<Item = &'a std::sync::Arc<dyn ConfigFile>>,
) {
    let dirs = if enabled() {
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
    } else {
        vec![]
    };
    crate::env::set_project_install_dirs(dirs);
}

/// Whether `version` counts as installed for a tool that `source` declares. A
/// project's tool sees only the versions in that project, so a fuzzy request such
/// as `node = "22"` cannot resolve to a copy in the user's data dir; every other
/// tool sees every installed version.
pub(crate) fn has_version(source: &ToolSource, tool_dir_name: &str, version: &str) -> bool {
    installs_dir(source)
        .is_none_or(|dir| std::fs::symlink_metadata(dir.join(tool_dir_name).join(version)).is_ok())
}
