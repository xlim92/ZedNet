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

/// Finds the solution file at the root of the first visible worktree that has one.
pub fn find_solution(project: &Project, cx: &App) -> Option<Solution> {
    project.visible_worktrees(cx).find_map(|worktree| {
        let worktree = worktree.read(cx);
        let entry = worktree
            .child_entries(RelPath::empty())
            .filter(|entry| {
                entry.is_file() && matches!(entry.path.extension(), Some("sln" | "slnx"))
            })
            // Repositories that migrated to `.slnx` often keep the `.sln` for older tooling.
            .min_by_key(|entry| entry.path.extension() != Some("slnx"))?;
        Some(Solution {
            directory: worktree.abs_path(),
            file_name: entry.path.as_unix_str().to_string(),
        })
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
        workspace.show_error("No .sln or .slnx file found at the project root", cx);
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
    use util::path;
    use workspace::{AppState, MultiWorkspace};

    async fn find_solution_in(tree: serde_json::Value, cx: &mut TestAppContext) -> Option<String> {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/repo"), tree).await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            find_solution(project, cx).map(|solution| solution.file_name)
        })
    }

    #[gpui::test]
    async fn test_find_solution_prefers_slnx(cx: &mut TestAppContext) {
        let solution = find_solution_in(json!({ "App.sln": "", "App.slnx": "" }), cx).await;
        assert_eq!(solution.as_deref(), Some("App.slnx"));
    }

    #[gpui::test]
    async fn test_find_solution_only_at_root(cx: &mut TestAppContext) {
        let solution = find_solution_in(json!({ "src": { "Nested.sln": "" } }), cx).await;
        assert_eq!(solution, None);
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
