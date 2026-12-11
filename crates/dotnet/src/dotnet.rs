pub mod launch_settings;
pub mod nuget;
pub mod nuget_panel;
pub mod rider_run_config;
pub mod run_configuration;
pub mod solution;
pub mod solution_explorer;
pub mod test_discovery;
pub mod test_explorer;
pub mod trx;

use std::path::Path;
use std::sync::Arc;

use gpui::{App, Context, Window};
use project::{Project, TaskSourceKind};
use task::{RevealStrategy, SaveStrategy, TaskContext, TaskTemplate};
use util::rel_path::RelPath;
use workspace::Workspace;
use zed_actions::dotnet::{BuildSolution, CleanSolution, RebuildSolution};

pub struct Solution {
    pub directory: Arc<Path>,
    pub file_name: String,
}

pub fn init(cx: &mut App) {
    solution_explorer::init(cx);
    run_configuration::init(cx);
    nuget_panel::init(cx);
    test_explorer::init(cx);
    cx.observe_new(
        |workspace: &mut Workspace, _: Option<&mut Window>, _: &mut Context<Workspace>| {
            workspace
                .register_action(|workspace, _: &BuildSolution, window, cx| {
                    run_on_solution(workspace, "Build", &["build"], window, cx);
                })
                .register_action(|workspace, _: &RebuildSolution, window, cx| {
                    run_on_solution(
                        workspace,
                        "Rebuild",
                        &["build", "--no-incremental"],
                        window,
                        cx,
                    );
                })
                .register_action(|workspace, _: &CleanSolution, window, cx| {
                    run_on_solution(workspace, "Clean", &["clean"], window, cx);
                });
        },
    )
    .detach();
}

/// How many folders below a worktree root a solution file may be, e.g. `src/App.sln` when
/// the repository root is opened.
const SOLUTION_SEARCH_DEPTH: usize = 3;

/// Finds the solution file closest to the root of the first visible worktree that has one.
/// Hidden and git-ignored folders are skipped; a submodule's solution is only used when
/// the repository has none of its own.
pub fn find_solution(project: &Project, cx: &App) -> Option<Solution> {
    project.visible_worktrees(cx).find_map(|worktree| {
        let worktree = worktree.read(cx);
        let mut directories = vec![RelPath::empty_arc()];
        for _ in 0..=SOLUTION_SEARCH_DEPTH {
            let mut solutions = Vec::new();
            let mut subdirectories = Vec::new();
            for directory in &directories {
                for entry in worktree.child_entries(directory) {
                    if entry.is_file() && matches!(entry.path.extension(), Some("sln" | "slnx")) {
                        solutions.push(entry);
                    } else if entry.is_dir() && !entry.is_ignored && !entry.is_hidden {
                        subdirectories.push(entry.path.clone());
                    }
                }
            }
            // Repositories that migrated to `.slnx` often keep the `.sln` for older tooling.
            if let Some(entry) = solutions
                .into_iter()
                .min_by_key(|entry| (entry.path.extension() != Some("slnx"), entry.path.clone()))
            {
                return Some(Solution {
                    directory: worktree.absolutize(entry.path.parent()?).into(),
                    file_name: entry.path.file_name()?.to_string(),
                });
            }
            directories = subdirectories;
        }
        None
    })
}

fn run_on_solution(
    workspace: &mut Workspace,
    title: &str,
    dotnet_args: &[&str],
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(solution) = find_solution(workspace.project().read(cx), cx) else {
        workspace.show_error("No .sln or .slnx file found in the project", cx);
        return;
    };
    schedule_dotnet_task(
        workspace,
        title,
        dotnet_args,
        &solution.file_name,
        &solution.directory,
        window,
        cx,
    );
}

fn run_on_project(
    workspace: &mut Workspace,
    title: &str,
    dotnet_args: &[&str],
    project_path: &Path,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let (Some(directory), Some(file_name)) = (project_path.parent(), project_path.file_name())
    else {
        return;
    };
    schedule_dotnet_task(
        workspace,
        title,
        dotnet_args,
        &file_name.to_string_lossy(),
        directory,
        window,
        cx,
    );
}

/// Runs `dotnet <dotnet_args> <target>` in `cwd` as a terminal task labeled `<title> <target>`.
fn schedule_dotnet_task(
    workspace: &mut Workspace,
    title: &str,
    dotnet_args: &[&str],
    target: &str,
    cwd: &Path,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let template = TaskTemplate {
        label: format!("{title} {target}"),
        command: "dotnet".to_string(),
        args: dotnet_args
            .iter()
            .map(|arg| arg.to_string())
            .chain([target.to_string()])
            .collect(),
        cwd: Some(cwd.to_string_lossy().into_owned()),
        reveal: RevealStrategy::NoFocus,
        save: SaveStrategy::All,
        show_summary: true,
        show_command: true,
        ..TaskTemplate::default()
    };
    workspace.schedule_task(
        TaskSourceKind::UserInput,
        &template,
        &TaskContext::default(),
        false,
        window,
        cx,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::{Entity, TestAppContext, VisualTestContext};
    use project::task_store::TaskStore;
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::PathBuf;
    use util::path;
    use workspace::{AppState, MultiWorkspace};

    async fn find_solution_in(tree: serde_json::Value, cx: &mut TestAppContext) -> Option<PathBuf> {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/repo"), tree).await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            find_solution(project, cx).map(|solution| solution.directory.join(solution.file_name))
        })
    }

    #[gpui::test]
    async fn test_find_solution_prefers_slnx(cx: &mut TestAppContext) {
        let solution = find_solution_in(json!({ "App.sln": "", "App.slnx": "" }), cx).await;
        assert_eq!(solution, Some(PathBuf::from(path!("/repo/App.slnx"))));
    }

    #[gpui::test]
    async fn test_find_solution_in_nested_folder(cx: &mut TestAppContext) {
        let solution = find_solution_in(json!({ "src": { "Nested.sln": "" } }), cx).await;
        assert_eq!(solution, Some(PathBuf::from(path!("/repo/src/Nested.sln"))));
    }

    #[gpui::test]
    async fn test_find_solution_closest_to_root(cx: &mut TestAppContext) {
        let solution = find_solution_in(
            json!({
                "src": {
                    "App.sln": "",
                    "submodules": { "core": { "Core.sln": "" } },
                },
            }),
            cx,
        )
        .await;
        assert_eq!(solution, Some(PathBuf::from(path!("/repo/src/App.sln"))));

        let solution = find_solution_in(
            json!({ "a": { "b": { "c": { "d": { "Deep.sln": "" } } } } }),
            cx,
        )
        .await;
        assert_eq!(
            solution, None,
            "solutions deeper than the search depth are ignored"
        );
    }

    #[gpui::test]
    async fn test_solution_commands_are_labeled_by_command(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
            TaskStore::init(None);
            init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/repo"), json!({ "App.slnx": "" }))
            .await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        cx.run_until_parked();

        cx.dispatch_action(BuildSolution);
        assert_eq!(
            last_scheduled_command(&workspace, cx),
            "Build App.slnx: dotnet build App.slnx"
        );
        cx.dispatch_action(RebuildSolution);
        assert_eq!(
            last_scheduled_command(&workspace, cx),
            "Rebuild App.slnx: dotnet build --no-incremental App.slnx"
        );
        cx.dispatch_action(CleanSolution);
        assert_eq!(
            last_scheduled_command(&workspace, cx),
            "Clean App.slnx: dotnet clean App.slnx"
        );

        workspace.update_in(cx, |workspace, window, cx| {
            run_on_project(
                workspace,
                "Rebuild",
                &["build", "--no-incremental"],
                Path::new(path!("/repo/src/Api/Api.csproj")),
                window,
                cx,
            )
        });
        assert_eq!(
            last_scheduled_command(&workspace, cx),
            "Rebuild Api.csproj: dotnet build --no-incremental Api.csproj"
        );
    }

    fn last_scheduled_command(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> String {
        let inventory = workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .project()
                    .read(cx)
                    .task_store()
                    .read(cx)
                    .task_inventory()
                    .cloned()
            })
            .expect("project should have a task inventory");
        let (_, task) = inventory
            .read_with(cx, |inventory, _| inventory.last_scheduled_task(None))
            .expect("a task should be scheduled");
        format!(
            "{}: {} {}",
            task.resolved.label,
            task.resolved.command.unwrap_or_default(),
            task.resolved.args.join(" ")
        )
    }
}
