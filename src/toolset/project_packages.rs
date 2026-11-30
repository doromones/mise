//! `install_scope = "packages"`: tools stay shared, but what is installed into a
//! tool (`npm install -g`, `gem install`, `go install`, `cargo install`) goes to a
//! directory of the current project, `projects/<id>/packages/<tool>/<version>` in
//! the data directory. Keyed by version because native extensions are built for
//! one version of the tool.
//!
//! Each tool gets the variables that point its package manager there, unless the
//! shell already sets them; `[env]` is applied after tool env and wins as well.
//! Python is left to `_.python.venv`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::config::Config;
use crate::toolset::ToolVersion;

/// The package managers this mode knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Node,
    Ruby,
    Go,
    Rust,
}

/// Whether `install_scope` asks for project packages for `tv`: its own option,
/// else the setting.
fn enabled_for(tv: &ToolVersion) -> bool {
    crate::toolset::project_installs::scope_of(tv.request.source(), tv.request.install_scope())
        == "packages"
}

/// The package directory of `tv` in the current project. Nothing is created: the
/// package manager creates it on the first install, and the project's root is
/// recorded once its directory exists. Env and PATH are read on every prompt, so
/// visiting a directory leaves nothing behind.
fn packages_dir(tv: &ToolVersion) -> Option<PathBuf> {
    if !enabled_for(tv) || matches!(tv.request, crate::toolset::ToolRequest::System { .. }) {
        return None;
    }
    let root = Config::maybe_get()?.project_root.clone()?;
    let project = crate::toolset::project_installs::project_dir_recorded(&root);
    Some(
        project
            .join("packages")
            .join(tv.ba().tool_dir_name())
            .join(tv.tv_pathname()),
    )
}

/// Where the package manager of `kind` puts executables below `dir`.
fn bin_dir(kind: Kind, dir: PathBuf) -> PathBuf {
    match kind {
        // npm puts global executables directly in the prefix on Windows.
        Kind::Node if cfg!(windows) => dir,
        _ => dir.join("bin"),
    }
}

/// The env that sends packages of `tv` to the current project.
pub(crate) fn env(kind: Kind, tv: &ToolVersion) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let Some(dir) = packages_dir(tv) else {
        return env;
    };
    let mut set = |key: &str, value: String| {
        if !crate::env::PRISTINE_ENV.contains_key(key) {
            env.insert(key.to_string(), value);
        }
    };
    let path = |p: &PathBuf| p.to_string_lossy().to_string();
    match kind {
        Kind::Node => set("NPM_CONFIG_PREFIX", path(&dir)),
        Kind::Ruby => {
            set("GEM_HOME", path(&dir));
            // The Ruby install's own gems (bundler, default gems) stay visible.
            let mut gem_path = vec![dir.clone()];
            gem_path.extend(ruby_gem_dirs(tv));
            if let Ok(joined) = std::env::join_paths(gem_path) {
                set("GEM_PATH", joined.to_string_lossy().to_string());
            }
        }
        Kind::Go => set("GOBIN", path(&bin_dir(kind, dir))),
        // CARGO_HOME holds the rustup proxies and the registry cache, so only
        // `cargo install` is redirected.
        Kind::Rust => set("CARGO_INSTALL_ROOT", path(&dir)),
    }
    env
}

/// The project's executables of `tv`, to put on PATH and to shim.
pub(crate) fn bin_paths(kind: Kind, tv: &ToolVersion) -> Vec<PathBuf> {
    packages_dir(tv)
        .map(|dir| vec![bin_dir(kind, dir)])
        .unwrap_or_default()
}

/// The gem directories inside a Ruby install, found on disk rather than derived
/// from the version.
fn ruby_gem_dirs(tv: &ToolVersion) -> Vec<PathBuf> {
    let gems = tv.install_path().join("lib").join("ruby").join("gems");
    let Ok(entries) = std::fs::read_dir(&gems) else {
        return vec![];
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    dirs
}
