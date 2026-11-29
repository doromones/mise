use std::path::Path;

use bytesize::ByteSize;
use eyre::{Result, bail};

use crate::file::display_path;
use crate::toolset::project_installs::{self, Project};
use crate::ui::prompt;

/// Manage the per-project directories of `install_scope`
///
/// With `install_scope = "project"` or `"packages"`, each project gets a directory
/// in `~/.local/share/mise/projects` for its tool installs or its packages. With no
/// subcommand, lists them, like `mise projects ls`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(crate) struct Projects {
    #[usage(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Commands {
    Ls(ProjectsLs),
    Prune(ProjectsPrune),
    Rm(ProjectsRm),
}

impl Projects {
    pub(crate) async fn run(self) -> Result<()> {
        match self.command {
            Some(Commands::Ls(cmd)) => cmd.run(),
            Some(Commands::Prune(cmd)) => cmd.run(),
            Some(Commands::Rm(cmd)) => cmd.run(),
            None => ProjectsLs { orphans: false }.run(),
        }
    }
}

/// List project directories with their roots and size
///
/// A project marked `(missing)` has no root left on disk.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    visible_alias = "list",
    example("mise projects ls", help = "List every project directory")
)]
struct ProjectsLs {
    /// Only list projects whose roots no longer exist
    #[usage(long)]
    orphans: bool,
}

impl ProjectsLs {
    fn run(self) -> Result<()> {
        for project in project_installs::list_projects() {
            let orphan = project.is_orphan();
            if self.orphans && !orphan {
                continue;
            }
            let roots = if project.meta.roots.is_empty() {
                "-".to_string()
            } else {
                project
                    .meta
                    .roots
                    .iter()
                    .map(display_path)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let missing = if orphan { " (missing)" } else { "" };
            miseprintln!(
                "{}\t{}\t{roots}{missing}",
                project.id(),
                ByteSize(dir_size(&project.dir))
            );
        }
        Ok(())
    }
}

/// Remove the directories of projects whose roots no longer exist
///
/// A root can also be missing because its volume is not mounted, so check the
/// list first with `--dry-run` or `mise projects ls --orphans`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise projects prune --dry-run", help = "List what would be removed")
)]
struct ProjectsPrune {
    /// Show what would be removed without removing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Remove without asking for confirmation
    #[usage(long, short)]
    yes: bool,
}

impl ProjectsPrune {
    fn run(self) -> Result<()> {
        let orphans = project_installs::orphans();
        remove(&orphans, self.dry_run, self.yes)
    }
}

/// Remove project directories by id
///
/// The project's tool installs and packages are deleted; the project itself is
/// not touched.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise projects rm myapp-3f9c2a1b",
        help = "Remove one project directory"
    )
)]
struct ProjectsRm {
    /// Project ids, as `mise projects ls` prints them
    #[usage(required = true)]
    id: Vec<String>,

    /// Show what would be removed without removing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Remove without asking for confirmation
    #[usage(long, short)]
    yes: bool,
}

impl ProjectsRm {
    fn run(self) -> Result<()> {
        let projects = project_installs::list_projects();
        let mut selected = vec![];
        for id in &self.id {
            match projects.iter().find(|p| &p.id() == id) {
                Some(project) => selected.push(project.clone()),
                None => bail!("no project directory {id}; see `mise projects ls`"),
            }
        }
        remove(&selected, self.dry_run, self.yes)
    }
}

fn remove(projects: &[Project], dry_run: bool, yes: bool) -> Result<()> {
    if projects.is_empty() {
        info!("no project directories to remove");
        return Ok(());
    }
    for project in projects {
        info!(
            "{} {}{}",
            project.id(),
            display_path(&project.dir),
            if dry_run { " [dryrun]" } else { "" }
        );
    }
    if dry_run {
        return Ok(());
    }
    if !yes
        && !crate::config::Settings::get().yes
        && !prompt::confirm_destructive(
            format!(
                "remove {} project director{}?",
                projects.len(),
                if projects.len() == 1 { "y" } else { "ies" }
            ),
            "mise projects",
        )?
    {
        return Ok(());
    }
    for project in projects {
        crate::file::remove_all(&project.dir)?;
    }
    info!(
        "removed {} project director{}",
        projects.len(),
        if projects.len() == 1 { "y" } else { "ies" }
    );
    Ok(())
}

fn dir_size(dir: &Path) -> u64 {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .filter(|meta| meta.is_file())
        .map(|meta| meta.len())
        .sum()
}
