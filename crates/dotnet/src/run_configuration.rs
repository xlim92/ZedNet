use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use db::kvp::KeyValueStore;
use fs::Fs;
use gpui::{
    Action as _, AnyElement, App, AppContext as _, Context, Entity, EntityId, Global, Subscription,
    Task, WeakEntity, Window, actions,
};
use project::{Project, TaskSourceKind};
use task::{TaskContext, TaskTemplate};
use terminal::{TaskStatus, Terminal};
use terminal_view::{TerminalView, terminal_panel::TerminalPanel};
use ui::{ContextMenu, PopoverMenu, Tooltip, prelude::*};
use util::ResultExt as _;
use util::rel_path::RelPath;
use workspace::Workspace;

use crate::launch_settings::{launch_profile_task_template, parse_launch_settings};
use crate::rider_run_config::parse_run_configuration;
use crate::solution::{SolutionStore, SolutionStoreEvent};

actions!(
    run_configuration,
    [
        /// Runs the run configuration selected in the title bar.
        Run,
        /// Stops the running task of the run configuration selected in the title bar.
        Stop,
    ]
);

const RUN_DIRECTORY: &str = ".run";
const RUN_FILE_SUFFIX: &str = ".run.xml";
const LAUNCH_SETTINGS_FILE: &str = "launchSettings.json";
const SELECTION_NAMESPACE: &str = "run_configuration";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunConfigurationSource {
    /// A Rider shell script configuration from `<worktree root>/.run/*.run.xml`.
    Rider,
    /// A `Properties/launchSettings.json` profile of a runnable project of the solution.
    LaunchSettings,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RunConfiguration {
    pub source: RunConfigurationSource,
    /// Its label is the configuration name shown in the selector and on the terminal tab.
    pub template: TaskTemplate,
}

impl RunConfiguration {
    pub fn name(&self) -> &str {
        &self.template.label
    }
}

/// One store per `Project`: the run configurations of its local worktrees and solution, and the
/// selected one (persisted per first worktree root).
pub struct RunConfigurationStore {
    project: WeakEntity<Project>,
    configurations: Vec<RunConfiguration>,
    selected: Option<String>,
    selection_key: Option<String>,
    reload_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Default)]
struct RunConfigurationStores(HashMap<EntityId, Entity<RunConfigurationStore>>);

impl Global for RunConfigurationStores {}

pub fn init(cx: &mut App) {
    cx.observe_new(
        |workspace: &mut Workspace, _: Option<&mut Window>, cx: &mut Context<Workspace>| {
            RunConfigurationStore::for_project(workspace.project(), cx);
            workspace
                .register_action(|workspace, _: &Run, window, cx| run(workspace, window, cx))
                .register_action(|workspace, _: &Stop, _, cx| stop(workspace, cx));
        },
    )
    .detach();
}

impl RunConfigurationStore {
    pub fn for_project(project: &Entity<Project>, cx: &mut App) -> Entity<RunConfigurationStore> {
        let project_id = project.entity_id();
        if let Some(store) = cx
            .try_global::<RunConfigurationStores>()
            .and_then(|stores| stores.0.get(&project_id))
        {
            return store.clone();
        }
        let store = cx.new(|cx| Self::new(project, cx));
        cx.observe_release(project, move |_, cx| {
            cx.default_global::<RunConfigurationStores>()
                .0
                .remove(&project_id);
        })
        .detach();
        cx.default_global::<RunConfigurationStores>()
            .0
            .insert(project_id, store.clone());
        store
    }

    fn new(project: &Entity<Project>, cx: &mut Context<Self>) -> Self {
        let solution_store = SolutionStore::for_project(project, cx);
        let subscriptions = vec![
            cx.subscribe(project, |this, _, event, cx| match event {
                project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_) => {
                    this.reload(cx)
                }
                project::Event::WorktreeUpdatedEntries(_, changes) => {
                    if changes
                        .iter()
                        .any(|(path, _, _)| affects_configurations(path))
                    {
                        this.reload(cx);
                    }
                }
                _ => {}
            }),
            cx.subscribe(&solution_store, |this, _, _: &SolutionStoreEvent, cx| {
                this.reload(cx)
            }),
        ];
        let mut this = Self {
            project: project.downgrade(),
            configurations: Vec::new(),
            selected: None,
            selection_key: None,
            reload_task: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this.reload(cx);
        this
    }

    pub fn configurations(&self) -> &[RunConfiguration] {
        &self.configurations
    }

    /// The chosen configuration, or the first one while nothing was chosen.
    pub fn selected(&self) -> Option<&RunConfiguration> {
        self.selected
            .as_ref()
            .and_then(|name| {
                self.configurations
                    .iter()
                    .find(|configuration| configuration.name() == name)
            })
            .or_else(|| self.configurations.first())
    }

    pub fn select(&mut self, name: String, cx: &mut Context<Self>) {
        if let Some(key) = self.selection_key.clone()
            && cx.has_global::<db::AppDatabase>()
        {
            let kvp = KeyValueStore::global(cx);
            let value = name.clone();
            cx.background_spawn(
                async move { kvp.scoped(SELECTION_NAMESPACE).write(key, value).await },
            )
            .detach_and_log_err(cx);
        }
        self.selected = Some(name);
        cx.notify();
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(project) = self.project.upgrade() else {
            return;
        };
        let solution_store = SolutionStore::for_project(&project, cx);
        let project = project.read(cx);
        if !project.is_local() {
            return;
        }
        let run_files = rider_run_files(project, cx);
        let runnable_projects = solution_store
            .read(cx)
            .project_files()
            .filter(|project_file| {
                !project_file.is_test_project
                    && !project_file
                        .output_type
                        .as_deref()
                        .is_some_and(|output_type| output_type.eq_ignore_ascii_case("Library"))
            })
            .map(|project_file| (project_file.name.clone(), project_file.path.clone()))
            .collect::<Vec<_>>();
        let selection_key = project
            .visible_worktrees(cx)
            .next()
            .map(|worktree| worktree.read(cx).abs_path().to_string_lossy().into_owned());
        let fs = project.fs().clone();
        let load = cx.background_spawn(load_configurations(fs, run_files, runnable_projects));
        // Replacing the task cancels a reload that is still running.
        self.reload_task = cx.spawn(async move |this, cx| {
            let configurations = load.await;
            this.update(cx, |this, cx| {
                if this.selection_key != selection_key {
                    this.selected = selection_key
                        .as_deref()
                        .and_then(|key| read_selection(key, cx));
                    this.selection_key = selection_key;
                }
                this.configurations = configurations;
                cx.notify();
            })
            .ok();
        });
    }
}

fn affects_configurations(path: &RelPath) -> bool {
    let path = path.as_unix_str();
    path == RUN_DIRECTORY
        || (path.starts_with(".run/") && path.ends_with(RUN_FILE_SUFFIX))
        || path.ends_with(LAUNCH_SETTINGS_FILE)
}

fn read_selection(key: &str, cx: &App) -> Option<String> {
    if !cx.has_global::<db::AppDatabase>() {
        return None;
    }
    KeyValueStore::global(cx)
        .scoped(SELECTION_NAMESPACE)
        .read(key)
        .log_err()
        .flatten()
}

/// `(worktree root, absolute path)` of every `.run/*.run.xml` at the roots of visible worktrees.
fn rider_run_files(project: &Project, cx: &App) -> Vec<(Arc<Path>, PathBuf)> {
    let Some(run_directory) = RelPath::from_unix_str(RUN_DIRECTORY).log_err() else {
        return Vec::new();
    };
    project
        .visible_worktrees(cx)
        .flat_map(|worktree| {
            let worktree = worktree.read(cx);
            let root = worktree.abs_path();
            worktree
                .child_entries(run_directory)
                .filter(|entry| {
                    entry.is_file() && entry.path.as_unix_str().ends_with(RUN_FILE_SUFFIX)
                })
                .map(|entry| (root.clone(), worktree.absolutize(&entry.path)))
                .collect::<Vec<_>>()
        })
        .collect()
}

async fn load_configurations(
    fs: Arc<dyn Fs>,
    run_files: Vec<(Arc<Path>, PathBuf)>,
    runnable_projects: Vec<(String, PathBuf)>,
) -> Vec<RunConfiguration> {
    let mut rider_configurations = Vec::new();
    for (root, path) in run_files {
        let configuration = fs
            .load(&path)
            .await
            .and_then(|text| parse_run_configuration(&text, &root, util::paths::home_dir()));
        match configuration {
            Ok(Some(configuration)) => rider_configurations.push(RunConfiguration {
                source: RunConfigurationSource::Rider,
                template: configuration.task_template(),
            }),
            Ok(None) => {}
            Err(error) => log::warn!("failed to load {}: {error:#}", path.display()),
        }
    }
    rider_configurations.sort_by(|left, right| left.name().cmp(right.name()));

    let mut configurations = rider_configurations;
    for (project_name, project_path) in runnable_projects {
        let Some(project_directory) = project_path.parent() else {
            continue;
        };
        let settings_path = project_directory
            .join("Properties")
            .join(LAUNCH_SETTINGS_FILE);
        if !fs.is_file(&settings_path).await {
            continue;
        }
        let profiles = load_launch_profiles(fs.as_ref(), &settings_path).await;
        match profiles {
            Ok(profiles) => {
                configurations.extend(profiles.iter().map(|profile| RunConfiguration {
                    source: RunConfigurationSource::LaunchSettings,
                    template: launch_profile_task_template(&project_name, &project_path, profile),
                }))
            }
            Err(error) => log::warn!("failed to load {}: {error:#}", settings_path.display()),
        }
    }
    configurations
}

async fn load_launch_profiles(fs: &dyn Fs, path: &Path) -> Result<Vec<String>> {
    parse_launch_settings(&fs.load(path).await?)
}

fn run(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let store = RunConfigurationStore::for_project(workspace.project(), cx);
    let Some(configuration) = store.read(cx).selected().cloned() else {
        workspace.show_error("No run configurations in .run or launchSettings.json", cx);
        return;
    };
    workspace.schedule_task(
        TaskSourceKind::UserInput,
        &configuration.template,
        &TaskContext::default(),
        false,
        window,
        cx,
    );
}

fn stop(workspace: &mut Workspace, cx: &mut Context<Workspace>) {
    let store = RunConfigurationStore::for_project(workspace.project(), cx);
    let Some(name) = store
        .read(cx)
        .selected()
        .map(|configuration| configuration.name().to_string())
    else {
        return;
    };
    for terminal in running_terminals(workspace, &name, cx) {
        terminal.update(cx, |terminal, _| terminal.kill_active_task());
    }
}

/// Terminals in the terminal panel and the center that are still running the task `label`.
fn running_terminals(workspace: &Workspace, label: &str, cx: &App) -> Vec<Entity<Terminal>> {
    let terminal_panel_panes = workspace
        .panel::<TerminalPanel>(cx)
        .map(|panel| {
            panel
                .read(cx)
                .panes()
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    workspace
        .panes()
        .iter()
        .cloned()
        .chain(terminal_panel_panes)
        .flat_map(|pane| {
            pane.read(cx)
                .items()
                .filter_map(|item| item.act_as::<TerminalView>(cx))
                .collect::<Vec<_>>()
        })
        .map(|terminal_view| terminal_view.read(cx).terminal().clone())
        .filter(|terminal| {
            terminal.read(cx).task().is_some_and(|task| {
                task.status == TaskStatus::Running && task.spawned_task.full_label == label
            })
        })
        .collect()
}

/// The title bar selector with Run and Stop; `None` when the project has no run configurations.
pub fn render_selector(workspace: &WeakEntity<Workspace>, cx: &mut App) -> Option<AnyElement> {
    let workspace = workspace.upgrade()?;
    let project = workspace.read(cx).project().clone();
    let store = RunConfigurationStore::for_project(&project, cx);
    let name = store.read(cx).selected()?.name().to_string();
    let running = !running_terminals(workspace.read(cx), &name, cx).is_empty();
    Some(
        h_flex()
            .gap_0p5()
            .debug_selector(|| "run-configuration-selector".into())
            .child(
                PopoverMenu::new("run-configuration-menu")
                    .menu(move |window, cx| Some(configuration_menu(store.clone(), window, cx)))
                    .trigger_with_tooltip(
                        Button::new("run-configuration-selector", name.clone())
                            .label_size(LabelSize::Small)
                            .end_icon(
                                Icon::new(IconName::ChevronDown)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            ),
                        Tooltip::text("Run Configurations"),
                    ),
            )
            .child(
                IconButton::new("run-configuration-run", IconName::PlayFilled)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Success)
                    .disabled(running)
                    .tooltip(Tooltip::for_action_title(format!("Run '{name}'"), &Run))
                    .on_click(|_, window, cx| window.dispatch_action(Run.boxed_clone(), cx)),
            )
            .child(
                IconButton::new("run-configuration-stop", IconName::Stop)
                    .icon_size(IconSize::Small)
                    .icon_color(if running { Color::Error } else { Color::Muted })
                    .disabled(!running)
                    .tooltip(Tooltip::for_action_title(format!("Stop '{name}'"), &Stop))
                    .on_click(|_, window, cx| window.dispatch_action(Stop.boxed_clone(), cx)),
            )
            .into_any_element(),
    )
}

fn configuration_menu(
    store: Entity<RunConfigurationStore>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ContextMenu> {
    let store_state = store.read(cx);
    let selected = store_state
        .selected()
        .map(|configuration| configuration.name().to_string());
    let configurations = store_state
        .configurations()
        .iter()
        .map(|configuration| (configuration.source, configuration.name().to_string()))
        .collect::<Vec<_>>();
    ContextMenu::build(window, cx, move |mut menu, _, _| {
        for (source, header) in [
            (RunConfigurationSource::Rider, "Rider (.run)"),
            (RunConfigurationSource::LaunchSettings, "launchSettings"),
        ] {
            let mut names = configurations
                .iter()
                .filter(|(configuration_source, _)| *configuration_source == source)
                .map(|(_, name)| name.clone())
                .peekable();
            if names.peek().is_none() {
                continue;
            }
            menu = menu.header(header);
            for name in names {
                let store = store.clone();
                let is_selected = selected.as_ref() == Some(&name);
                menu = menu.toggleable_entry(
                    name.clone(),
                    is_selected,
                    IconPosition::Start,
                    None,
                    move |_, cx| store.update(cx, |store, cx| store.select(name.clone(), cx)),
                );
            }
        }
        menu
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::{TestAppContext, VisualTestContext};
    use project::task_store::TaskStore;
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;
    use workspace::{AppState, MultiWorkspace};

    fn names(store: &Entity<RunConfigurationStore>, cx: &mut TestAppContext) -> Vec<String> {
        store.read_with(cx, |store, _| {
            store
                .configurations()
                .iter()
                .map(|configuration| configuration.name().to_string())
                .collect()
        })
    }

    async fn project_with_configurations(
        cx: &mut TestAppContext,
    ) -> (Arc<FakeFs>, Entity<Project>) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/repo"),
            json!({
                ".run": {
                    "Stop docker env.run.xml":
                        include_str!("../test_data/run_configurations/Stop docker env.run.xml"),
                    "Start docker env full.run.xml":
                        include_str!("../test_data/run_configurations/Start docker env full.run.xml"),
                    "Api.run.xml":
                        include_str!("../test_data/run_configurations/Unknown type.run.xml"),
                    "notes.txt": "",
                },
                "App.slnx": r#"<Solution>
  <Project Path="src/Api/Api.csproj" />
  <Project Path="src/Api.Tests/Api.Tests.csproj" />
  <Project Path="src/Lib/Lib.csproj" />
</Solution>"#,
                "src": {
                    "Api": {
                        "Api.csproj": r#"<Project Sdk="Microsoft.NET.Sdk.Web"></Project>"#,
                        "Properties": {
                            "launchSettings.json":
                                include_str!("../test_data/run_configurations/launchSettings.json"),
                        },
                    },
                    "Api.Tests": {
                        "Api.Tests.csproj": r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup><PackageReference Include="xunit" Version="2.9.0" /></ItemGroup>
</Project>"#,
                        "Properties": { "launchSettings.json": r#"{ "profiles": { "Tests": { "commandName": "Project" } } }"# },
                    },
                    "Lib": {
                        "Lib.csproj": r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><OutputType>Library</OutputType></PropertyGroup>
</Project>"#,
                        "Properties": { "launchSettings.json": r#"{ "profiles": { "Lib": { "commandName": "Project" } } }"# },
                    },
                },
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/repo").as_ref()], cx).await;
        (fs, project)
    }

    #[gpui::test]
    async fn test_store_loads_rider_and_launch_settings_configurations(cx: &mut TestAppContext) {
        let (fs, project) = project_with_configurations(cx).await;
        let store = cx.update(|cx| RunConfigurationStore::for_project(&project, cx));
        cx.run_until_parked();

        assert_eq!(
            names(&store, cx),
            [
                "Start docker env",
                "Stop docker env",
                "Api: https",
                "Api: http",
                "Api: Local profile",
            ]
        );
        store.read_with(cx, |store, _| {
            let selected = store.selected().expect("a configuration is selected");
            assert_eq!(selected.name(), "Start docker env");
            assert_eq!(selected.source, RunConfigurationSource::Rider);
            assert_eq!(
                selected.template.cwd.as_deref(),
                Some(path!("/repo/Docker"))
            );
        });

        store.update(cx, |store, cx| store.select("Api: http".to_string(), cx));
        store.read_with(cx, |store, _| {
            let selected = store.selected().expect("a configuration is selected");
            assert_eq!(selected.source, RunConfigurationSource::LaunchSettings);
            assert_eq!(
                selected.template.args.join(" "),
                format!(
                    "run --project {} --launch-profile http",
                    path!("/repo/src/Api/Api.csproj")
                )
            );
        });

        fs.insert_file(
            path!("/repo/.run/Start docker env lite.run.xml"),
            include_str!("../test_data/run_configurations/Start docker env lite.run.xml")
                .as_bytes()
                .to_vec(),
        )
        .await;
        fs.remove_file(
            path!("/repo/.run/Stop docker env.run.xml").as_ref(),
            Default::default(),
        )
        .await
        .expect("fixture file exists");
        cx.run_until_parked();
        assert_eq!(
            names(&store, cx),
            [
                "Start docker env",
                "Start docker env - lite",
                "Api: https",
                "Api: http",
                "Api: Local profile",
            ]
        );
        store.read_with(cx, |store, _| {
            assert_eq!(
                store.selected().map(RunConfiguration::name),
                Some("Api: http")
            );
        });
    }

    #[gpui::test]
    async fn test_project_without_configurations_has_no_selection(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/repo"), json!({ "README.md": "" }))
            .await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        let store = cx.update(|cx| RunConfigurationStore::for_project(&project, cx));
        cx.run_until_parked();
        store.read_with(cx, |store, _| {
            assert!(store.configurations().is_empty());
            assert!(store.selected().is_none());
        });
    }

    #[gpui::test]
    async fn test_run_schedules_selected_configuration(cx: &mut TestAppContext) {
        let (_, project) = project_with_configurations(cx).await;
        cx.update(|cx| {
            AppState::test(cx);
            TaskStore::init(None);
            init(cx);
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        cx.run_until_parked();

        cx.dispatch_action(Run);
        let task = last_scheduled_task(&workspace, cx);
        assert_eq!(task.label, "Start docker env");
        assert_eq!(
            task.command.as_deref(),
            Some(path!("/repo/Docker/docker.sh start full"))
        );
        assert_eq!(task.cwd.as_deref(), Some(Path::new(path!("/repo/Docker"))));

        // Nothing runs in tests, so Stop has no terminal to kill.
        cx.dispatch_action(Stop);
        workspace.read_with(cx, |workspace, cx| {
            assert!(running_terminals(workspace, "Start docker env", cx).is_empty());
        });
    }

    fn last_scheduled_task(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> task::SpawnInTerminal {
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
        task.resolved
    }
}
