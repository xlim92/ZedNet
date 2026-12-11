use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use editor::{Editor, EditorEvent, scroll::Autoscroll};
use fs::{Fs, MTime, RemoveOptions};
use futures::StreamExt as _;
use gpui::{
    Action, AnyElement, App, AsyncWindowContext, ClickEvent, Context, DismissEvent, Entity,
    EventEmitter, FocusHandle, Focusable, Modifiers, MouseDownEvent, Pixels, Point, Subscription,
    Task, UniformListScrollHandle, WeakEntity, Window, actions, anchored, deferred, px, relative,
    uniform_list,
};
use project::{Project, TaskSourceKind};
use settings::{IntoGpui as _, RegisterSetting, Settings};
use task::{RevealStrategy, SaveStrategy, TaskContext, TaskTemplate};
use terminal_view::{TerminalView, terminal_panel::TerminalPanel};
use ui::{
    ContextMenu, Disclosure, IndentGuideColors, ListItem, ListItemSpacing, Tooltip,
    WithScrollbar as _, prelude::*,
};
use util::shell::ShellKind;
use workspace::dock::{DockPosition, Panel, PanelEvent};
use workspace::tasks::ScheduledTaskResult;
use workspace::{OpenOptions, Workspace};

use crate::solution::{SolutionItem, SolutionStore, SolutionStoreEvent, collect_projects};
use crate::test_discovery::{DiscoveredTest, discover_tests};
use crate::trx::{TestOutcome, TestResult, TrxReport, parse_trx};

const TEST_EXPLORER_KEY: &str = "TestExplorer";
const INDENT_SIZE: Pixels = px(16.);
/// Build output directories of a project, never part of its sources.
const BUILD_OUTPUT_DIRECTORIES: &[&str] = &["bin", "obj"];

actions!(
    test_explorer,
    [
        /// Toggles focus on the Unit Tests panel.
        ToggleFocus,
        /// Runs every test of the solution.
        RunAll,
        /// Runs the tests of the nodes selected in the Unit Tests panel.
        RunSelected,
        /// Runs the tests that failed in the last run again.
        RerunFailed,
        /// Stops the running tests.
        Stop,
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace
            .register_action(|workspace, _: &ToggleFocus, window, cx| {
                workspace.toggle_panel_focus::<TestExplorer>(window, cx);
            })
            .register_action(|workspace, _: &RunAll, window, cx| {
                run_with(workspace, window, cx, TestExplorer::all_steps)
            })
            .register_action(|workspace, _: &RunSelected, window, cx| {
                run_with(workspace, window, cx, TestExplorer::selected_steps)
            })
            .register_action(|workspace, _: &RerunFailed, window, cx| {
                run_with(workspace, window, cx, TestExplorer::failed_steps)
            })
            .register_action(|workspace, _: &Stop, _, cx| {
                if let Some(panel) = workspace.panel::<TestExplorer>(cx) {
                    stop_run(workspace, &panel, cx);
                }
            });
    })
    .detach();
}

/// Runs every test of one project, e.g. from the context menu of the Solution Explorer.
pub fn run_project_tests(
    workspace: &mut Workspace,
    project_path: &Path,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = project_path.to_path_buf();
    run_with(workspace, window, cx, |_, _| {
        vec![RunStep {
            project,
            filter: None,
        }]
    });
}

#[derive(Debug, Clone, Copy, PartialEq, RegisterSetting)]
pub struct TestExplorerSettings {
    pub button: bool,
    pub dock: DockPosition,
    pub default_width: Pixels,
    pub default_height: Pixels,
}

impl Settings for TestExplorerSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let panel = content.test_explorer.clone().unwrap_or_default();
        Self {
            button: panel.button.unwrap_or(true),
            dock: panel.dock.map_or(DockPosition::Bottom, DockPosition::from),
            default_width: panel
                .default_width
                .map_or(px(300.), |width| width.into_gpui()),
            default_height: panel
                .default_height
                .map_or(px(300.), |height| height.into_gpui()),
        }
    }
}

/// Which tests of a project a run includes, as a `dotnet test --filter` expression.
#[derive(Debug, Clone, Default, PartialEq)]
struct TestFilter {
    /// Tests whose full name starts with one of these: a namespace or a class followed by a separator.
    prefixes: Vec<String>,
    /// Test methods by full name, with every case of parameterized ones.
    methods: Vec<String>,
}

impl TestFilter {
    /// Never contains parentheses: NUnit's adapter fails on them, escaped or not, and `=` on a
    /// method already runs every case of a parameterized one in NUnit, xUnit and MSTest.
    fn expression(&self) -> String {
        self.prefixes
            .iter()
            .map(|prefix| format!("FullyQualifiedName~{prefix}"))
            .chain(
                self.methods
                    .iter()
                    .map(|method| format!("FullyQualifiedName={method}")),
            )
            .collect::<Vec<_>>()
            .join("|")
    }

    fn matches(&self, method: &str) -> bool {
        self.prefixes
            .iter()
            .any(|prefix| method.starts_with(prefix))
            || self.methods.iter().any(|candidate| candidate == method)
    }

    /// Adds the tests of `other`, dropping names that a namespace or a class already covers.
    fn merge(&mut self, other: TestFilter) {
        for prefix in other.prefixes {
            if !self.prefixes.contains(&prefix) {
                self.prefixes.push(prefix);
            }
        }
        let prefixes = self.prefixes.clone();
        self.prefixes.retain(|prefix| {
            !prefixes
                .iter()
                .any(|other| other != prefix && prefix.starts_with(other.as_str()))
        });
        self.methods.extend(other.methods);
        self.methods.sort();
        self.methods.dedup();
        let prefixes = &self.prefixes;
        self.methods
            .retain(|method| !prefixes.iter().any(|prefix| method.starts_with(prefix)));
    }
}

#[derive(Debug, Clone, PartialEq)]
struct RunStep {
    project: PathBuf,
    /// `None` runs every test of the project.
    filter: Option<TestFilter>,
}

impl RunStep {
    fn includes(&self, project: &Path, method: &str) -> bool {
        self.project == project
            && self
                .filter
                .as_ref()
                .is_none_or(|filter| filter.matches(method))
    }
}

struct CurrentStep {
    step: RunStep,
    results_directory: PathBuf,
    label: String,
}

struct TestRun {
    id: usize,
    directory: PathBuf,
    step_count: usize,
    current: Option<CurrentStep>,
    pending: VecDeque<RunStep>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    // Ordered by how much a status of one test matters for its group.
    Skipped,
    Passed,
    Unknown,
    Failed,
    Running,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum NodeKey {
    /// A solution folder, identified by the names of its ancestors and its own name joined with `/`.
    Folder(String),
    Project(PathBuf),
    Namespace(PathBuf, String),
    /// A class by its full name, nested classes joined with `+`.
    Class(PathBuf, String),
    /// A test method by its full name.
    Test(PathBuf, String),
    /// One case of a parameterized test method.
    Case(PathBuf, String, String),
}

struct TreeNode {
    key: NodeKey,
    name: String,
    location: Option<(PathBuf, u32)>,
    /// Status and duration of a test or a case; groups aggregate them from their children.
    outcome: Option<(Status, Option<Duration>)>,
    children: BTreeMap<(u8, String), TreeNode>,
}

impl TreeNode {
    fn new(key: NodeKey, name: impl Into<String>) -> Self {
        Self {
            key,
            name: name.into(),
            location: None,
            outcome: None,
            children: BTreeMap::new(),
        }
    }

    fn child(&mut self, order: u8, key: NodeKey, name: &str) -> &mut TreeNode {
        self.children
            .entry((order, name.to_lowercase()))
            .or_insert_with(|| TreeNode::new(key, name))
    }
}

#[derive(Default)]
struct Aggregate {
    tests: usize,
    status: Option<Status>,
    duration: Option<Duration>,
}

struct Entry {
    key: NodeKey,
    depth: usize,
    name: SharedString,
    detail: Option<SharedString>,
    status: Status,
    expanded: Option<bool>,
    location: Option<(PathBuf, u32)>,
}

/// A test method to show: found in the sources, or only reported by a run (e.g. inherited).
struct Method {
    namespace: String,
    classes: Vec<String>,
    name: String,
    location: Option<(PathBuf, u32)>,
}

pub struct TestExplorer {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    store: Entity<SolutionStore>,
    focus_handle: FocusHandle,
    scroll_handle: UniformListScrollHandle,
    filter_editor: Entity<Editor>,
    only_failed: bool,
    /// Tests found in the sources of each test project, with the file they are in.
    discovered: BTreeMap<PathBuf, Vec<(PathBuf, DiscoveredTest)>>,
    parsed_files: HashMap<PathBuf, (Option<MTime>, Arc<[DiscoveredTest]>)>,
    /// Results of the last run of each test method, by project and by method full name.
    results: HashMap<PathBuf, HashMap<String, Vec<TestResult>>>,
    run: Option<TestRun>,
    run_count: usize,
    last_run_directory: Option<PathBuf>,
    message: Option<SharedString>,
    entries: Vec<Entry>,
    /// Nodes whose expansion differs from the default: only the top level starts expanded.
    toggled: HashSet<NodeKey>,
    /// The node clicked last: its result is shown, a Shift-click selects up to it.
    selected: Option<NodeKey>,
    selection: Vec<NodeKey>,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    discovery_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl TestExplorer {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> anyhow::Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, window, cx| {
            Self::new(workspace, window, cx)
        })
    }

    fn new(
        workspace: &Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let project = workspace.project().clone();
        let workspace = workspace.weak_handle();
        cx.new(|cx: &mut Context<Self>| {
            let store = SolutionStore::for_project(&project, cx);
            let filter_editor = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text("Filter tests…", window, cx);
                editor
            });
            let subscriptions = vec![
                cx.subscribe(&store, |this, _, _: &SolutionStoreEvent, cx| {
                    this.discover(cx)
                }),
                cx.subscribe(&project, |this, _, event: &project::Event, cx| {
                    if let project::Event::WorktreeUpdatedEntries(_, changes) = event
                        && changes
                            .iter()
                            .any(|(path, _, _)| path.extension() == Some("cs"))
                    {
                        this.discover(cx);
                    }
                }),
                cx.subscribe(&filter_editor, |this, _, event: &EditorEvent, cx| {
                    if matches!(event, EditorEvent::BufferEdited) {
                        this.update_entries(cx);
                    }
                }),
            ];
            let mut this = Self {
                workspace,
                project,
                store,
                focus_handle: cx.focus_handle(),
                scroll_handle: UniformListScrollHandle::new(),
                filter_editor,
                only_failed: false,
                discovered: BTreeMap::new(),
                parsed_files: HashMap::new(),
                results: HashMap::new(),
                run: None,
                run_count: 0,
                last_run_directory: None,
                message: None,
                entries: Vec::new(),
                toggled: HashSet::new(),
                selected: None,
                selection: Vec::new(),
                context_menu: None,
                discovery_task: Task::ready(()),
                _subscriptions: subscriptions,
            };
            this.discover(cx);
            this
        })
    }

    /// Finds the tests in the `.cs` files of every test project, parsing only changed files.
    fn discover(&mut self, cx: &mut Context<Self>) {
        let project = self.project.read(cx);
        let files_by_project = self
            .store
            .read(cx)
            .project_files()
            .filter(|project_file| project_file.is_test_project)
            .map(|project_file| {
                (
                    project_file.path.clone(),
                    source_files(project, &project_file.path, cx),
                )
            })
            .collect::<Vec<_>>();
        let changed_files = files_by_project
            .iter()
            .flat_map(|(_, files)| files)
            .filter(|(path, mtime)| {
                self.parsed_files
                    .get(path)
                    .is_none_or(|(parsed_mtime, _)| parsed_mtime != mtime)
            })
            .cloned()
            .collect::<Vec<_>>();
        let fs = project.fs().clone();
        let parse = cx.background_spawn(async move {
            let mut parsed = Vec::new();
            for (path, mtime) in changed_files {
                match fs.load(&path).await {
                    Ok(text) => {
                        let tests = Arc::<[DiscoveredTest]>::from(discover_tests(&text));
                        parsed.push((path, mtime, tests));
                    }
                    Err(error) => log::warn!("failed to read {}: {error:#}", path.display()),
                }
            }
            parsed
        });
        self.discovery_task = cx.spawn(async move |this, cx| {
            let parsed = parse.await;
            this.update(cx, |this, cx| {
                for (path, mtime, tests) in parsed {
                    this.parsed_files.insert(path, (mtime, tests));
                }
                let live_files = files_by_project
                    .iter()
                    .flat_map(|(_, files)| files.iter().map(|(path, _)| path))
                    .collect::<HashSet<_>>();
                this.parsed_files
                    .retain(|path, _| live_files.contains(path));
                this.discovered = files_by_project
                    .iter()
                    .map(|(project_path, files)| {
                        let tests = files
                            .iter()
                            .filter_map(|(path, _)| Some((path, &this.parsed_files.get(path)?.1)))
                            .flat_map(|(path, tests)| {
                                tests.iter().map(move |test| (path.clone(), test.clone()))
                            })
                            .collect();
                        (project_path.clone(), tests)
                    })
                    .collect();
                this.update_entries(cx);
            })
            .ok();
        });
    }

    fn update_entries(&mut self, cx: &mut Context<Self>) {
        let query = self.filter_editor.read(cx).text(cx).trim().to_lowercase();
        let filtering = self.only_failed || !query.is_empty();
        let mut entries = Vec::new();
        if let Some(solution) = self.store.read(cx).solution() {
            for node in self.solution_nodes(&solution.items, "", &query, cx) {
                self.flatten(&node, 0, true, filtering, &mut entries);
            }
        }
        self.entries = entries;
        cx.notify();
    }

    fn solution_nodes(
        &self,
        items: &[SolutionItem],
        parent_folder: &str,
        query: &str,
        cx: &App,
    ) -> Vec<TreeNode> {
        let mut nodes = items
            .iter()
            .filter_map(|item| match item {
                SolutionItem::Folder(folder) => {
                    let path = format!("{parent_folder}/{}", folder.name);
                    let children = self.solution_nodes(&folder.items, &path, query, cx);
                    let mut node = TreeNode::new(NodeKey::Folder(path), folder.name.as_str());
                    node.children = children
                        .into_iter()
                        .enumerate()
                        .map(|(index, child)| ((0, format!("{index:09}")), child))
                        .collect();
                    (!node.children.is_empty()).then_some(node)
                }
                SolutionItem::Project(project) => {
                    let is_test_project = self
                        .store
                        .read(cx)
                        .project_file(&project.path)
                        .is_some_and(|project_file| project_file.is_test_project);
                    is_test_project
                        .then(|| self.project_node(&project.path, &project.name, query))
                        .flatten()
                }
            })
            .collect::<Vec<_>>();
        // Like the Solution Explorer: solution folders first, then projects, each sorted by name.
        nodes.sort_by_cached_key(|node| {
            (
                matches!(node.key, NodeKey::Project(_)),
                node.name.to_lowercase(),
            )
        });
        nodes
    }

    fn project_node(&self, project_path: &Path, name: &str, query: &str) -> Option<TreeNode> {
        let results = self.results.get(project_path);
        let mut methods = BTreeMap::new();
        for (path, test) in self.discovered.get(project_path).into_iter().flatten() {
            methods.entry(test.full_name()).or_insert_with(|| Method {
                namespace: test.namespace.clone(),
                classes: test.classes.clone(),
                name: test.method.clone(),
                location: Some((path.clone(), test.row)),
            });
        }
        for (full_name, method_results) in results.into_iter().flatten() {
            if let Some(result) = method_results.first() {
                methods.entry(full_name.clone()).or_insert_with(|| {
                    let (namespace, classes) = split_class_name(&result.class_name);
                    Method {
                        namespace,
                        classes,
                        name: result.method_name.clone(),
                        location: None,
                    }
                });
            }
        }

        let mut project_node = TreeNode::new(NodeKey::Project(project_path.to_path_buf()), name);
        for (full_name, method) in methods {
            let status = self.method_status(project_path, &full_name);
            if (self.only_failed && status != Status::Failed)
                || (!query.is_empty() && !full_name.to_lowercase().contains(query))
            {
                continue;
            }
            let mut node = &mut project_node;
            let mut prefix = String::new();
            for segment in method
                .namespace
                .split('.')
                .filter(|segment| !segment.is_empty())
            {
                prefix = join_name(&prefix, '.', segment);
                let key = NodeKey::Namespace(project_path.to_path_buf(), prefix.clone());
                node = node.child(0, key, segment);
            }
            for (index, class) in method.classes.iter().enumerate() {
                let separator = if index == 0 { '.' } else { '+' };
                prefix = join_name(&prefix, separator, class);
                let key = NodeKey::Class(project_path.to_path_buf(), prefix.clone());
                node = node.child(1, key, class);
            }
            let method_results = results.and_then(|results| results.get(&full_name));
            let key = NodeKey::Test(project_path.to_path_buf(), full_name.clone());
            let test_node = node.child(2, key, &method.name);
            test_node.location = method.location.clone();
            test_node.outcome = Some((status, method_duration(method_results)));
            for result in method_results.into_iter().flatten() {
                if let Some(case) = result.case_name() {
                    let key = NodeKey::Case(
                        project_path.to_path_buf(),
                        full_name.clone(),
                        case.to_string(),
                    );
                    let case_status = if status == Status::Running {
                        Status::Running
                    } else {
                        outcome_status(result.outcome)
                    };
                    let case_node = test_node.child(3, key, case);
                    case_node.location = method.location.clone();
                    case_node.outcome = Some((case_status, result.duration));
                }
            }
        }
        (!project_node.children.is_empty() || (query.is_empty() && !self.only_failed))
            .then_some(project_node)
    }

    /// Pushes the visible entries of `node` and returns what it contains.
    fn flatten(
        &self,
        node: &TreeNode,
        depth: usize,
        visible: bool,
        filtering: bool,
        entries: &mut Vec<Entry>,
    ) -> Aggregate {
        // Like compact folders: a folder or a namespace whose only child is of the same kind
        // shares its row, which acts as the innermost of them.
        let mut node = node;
        let mut name = node.name.clone();
        while let Some(child) = single_child_of_same_kind(node) {
            name = format!("{name}.{}", child.name);
            node = child;
        }
        let has_children = !node.children.is_empty();
        let expanded =
            has_children && (filtering || (depth == 0) != self.toggled.contains(&node.key));
        let index = entries.len();
        if visible {
            entries.push(Entry {
                key: node.key.clone(),
                depth,
                name: name.into(),
                detail: None,
                status: Status::Unknown,
                expanded: has_children.then_some(expanded),
                location: node.location.clone(),
            });
        }
        let mut aggregate = match node.outcome {
            Some((status, duration)) => Aggregate {
                tests: usize::from(matches!(node.key, NodeKey::Test(..))),
                status: Some(status),
                duration,
            },
            None => Aggregate::default(),
        };
        for child in node.children.values() {
            let child = self.flatten(child, depth + 1, visible && expanded, filtering, entries);
            if node.outcome.is_none() {
                aggregate.tests += child.tests;
                aggregate.status = aggregate.status.max(child.status);
                aggregate.duration = match (aggregate.duration, child.duration) {
                    (Some(total), Some(duration)) => Some(total + duration),
                    (total, duration) => total.or(duration),
                };
            }
        }
        if let Some(entry) = entries.get_mut(index).filter(|_| visible) {
            entry.status = aggregate.status.unwrap_or(Status::Unknown);
            let count = node.outcome.is_none().then(|| tests_label(aggregate.tests));
            let duration = aggregate.duration.map(format_duration);
            entry.detail = match (count, duration) {
                (Some(count), Some(duration)) => Some(format!("{count} [{duration}]").into()),
                (Some(count), None) => Some(count.into()),
                (None, Some(duration)) => Some(format!("[{duration}]").into()),
                (None, None) => None,
            };
        }
        aggregate
    }

    fn method_status(&self, project: &Path, method: &str) -> Status {
        let running = self.run.as_ref().is_some_and(|run| {
            run.current
                .iter()
                .map(|current| &current.step)
                .chain(&run.pending)
                .any(|step| step.includes(project, method))
        });
        if running {
            return Status::Running;
        }
        let results = self
            .results
            .get(project)
            .and_then(|results| results.get(method))
            .map(Vec::as_slice)
            .unwrap_or_default();
        results
            .iter()
            .map(|result| outcome_status(result.outcome))
            .max()
            .unwrap_or(Status::Unknown)
    }

    fn test_projects(&self, cx: &App) -> Vec<PathBuf> {
        let store = self.store.read(cx);
        store
            .solution()
            .into_iter()
            .flat_map(|solution| solution.projects())
            .filter(|project| {
                store
                    .project_file(&project.path)
                    .is_some_and(|project_file| project_file.is_test_project)
            })
            .map(|project| project.path.clone())
            .collect()
    }

    fn all_steps(&self, cx: &App) -> Vec<RunStep> {
        self.test_projects(cx)
            .into_iter()
            .map(|project| RunStep {
                project,
                filter: None,
            })
            .collect()
    }

    /// One step per project for every selected node, filters of a project merged.
    fn selected_steps(&self, cx: &App) -> Vec<RunStep> {
        let mut steps: Vec<RunStep> = Vec::new();
        for step in self
            .selection
            .iter()
            .flat_map(|key| self.node_steps(key, cx))
        {
            match steps
                .iter_mut()
                .find(|existing| existing.project == step.project)
            {
                Some(existing) => {
                    existing.filter = match (existing.filter.take(), step.filter) {
                        (Some(mut filter), Some(other)) => {
                            filter.merge(other);
                            Some(filter)
                        }
                        _ => None,
                    }
                }
                None => steps.push(step),
            }
        }
        steps
    }

    fn node_steps(&self, key: &NodeKey, cx: &App) -> Vec<RunStep> {
        let step = |project: &Path, filter| RunStep {
            project: project.to_path_buf(),
            filter,
        };
        match key {
            NodeKey::Folder(folder) => {
                let Some(solution) = self.store.read(cx).solution() else {
                    return Vec::new();
                };
                let mut projects = Vec::new();
                if let Some(items) = folder_items(&solution.items, "", folder) {
                    collect_projects(items, &mut projects);
                }
                let test_projects = self.test_projects(cx);
                projects
                    .into_iter()
                    .filter(|project| test_projects.contains(&project.path))
                    .map(|project| step(&project.path, None))
                    .collect()
            }
            NodeKey::Project(project) => vec![step(project, None)],
            NodeKey::Namespace(project, namespace) => vec![step(
                project,
                Some(TestFilter {
                    prefixes: vec![format!("{namespace}.")],
                    methods: Vec::new(),
                }),
            )],
            NodeKey::Class(project, class) => vec![step(
                project,
                Some(TestFilter {
                    prefixes: vec![format!("{class}."), format!("{class}+")],
                    methods: Vec::new(),
                }),
            )],
            NodeKey::Test(project, method) | NodeKey::Case(project, method, _) => vec![step(
                project,
                Some(TestFilter {
                    prefixes: Vec::new(),
                    methods: vec![method.clone()],
                }),
            )],
        }
    }

    fn failed_steps(&self, cx: &App) -> Vec<RunStep> {
        self.test_projects(cx)
            .into_iter()
            .filter_map(|project| {
                let mut methods = self
                    .results
                    .get(&project)?
                    .iter()
                    .filter(|(_, results)| {
                        results
                            .iter()
                            .any(|result| result.outcome == TestOutcome::Failed)
                    })
                    .map(|(method, _)| method.clone())
                    .collect::<Vec<_>>();
                methods.sort();
                (!methods.is_empty()).then(|| RunStep {
                    project,
                    filter: Some(TestFilter {
                        prefixes: Vec::new(),
                        methods,
                    }),
                })
            })
            .collect()
    }

    fn begin_run(&mut self, steps: Vec<RunStep>, cx: &mut Context<Self>) {
        self.run_count += 1;
        let directory = std::env::temp_dir()
            .join("zed-dotnet-tests")
            .join(uuid::Uuid::new_v4().to_string());
        if let Some(previous) = self.last_run_directory.replace(directory.clone()) {
            let fs = self.project.read(cx).fs().clone();
            cx.background_spawn(async move {
                let options = RemoveOptions {
                    recursive: true,
                    ignore_if_not_exists: true,
                };
                fs.remove_dir(&previous, options).await
            })
            .detach_and_log_err(cx);
        }
        self.run = Some(TestRun {
            id: self.run_count,
            directory,
            step_count: 0,
            current: None,
            pending: steps.into(),
        });
        self.message = None;
        self.update_entries(cx);
    }

    /// Starts the next step of the run, returns the run id and the task to schedule for it.
    fn next_step(&mut self, cx: &mut Context<Self>) -> Option<(usize, TaskTemplate)> {
        let run = self.run.as_mut()?;
        let Some(step) = run.pending.pop_front() else {
            self.run = None;
            self.update_entries(cx);
            return None;
        };
        let results_directory = run.directory.join(run.step_count.to_string());
        run.step_count += 1;
        let template = test_task(&step, &results_directory, ShellKind::system());
        run.current = Some(CurrentStep {
            step,
            results_directory,
            label: template.label.clone(),
        });
        let run_id = run.id;
        self.update_entries(cx);
        Some((run_id, template))
    }

    fn finish_step(
        &mut self,
        run_id: usize,
        result: ScheduledTaskResult,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(run) = self.run.as_mut().filter(|run| run.id == run_id) else {
            return;
        };
        let Some(current) = run.current.take() else {
            return;
        };
        if matches!(
            result,
            ScheduledTaskResult::Cancelled | ScheduledTaskResult::SpawnFailed
        ) {
            run.pending.clear();
        }
        let fs = self.project.read(cx).fs().clone();
        cx.spawn_in(window, async move |this, cx| {
            let report = load_report(fs.as_ref(), &current.results_directory).await;
            let has_more_steps = this.update(cx, |this, cx| {
                let exited_with_error = result != ScheduledTaskResult::Success;
                this.apply_report(&current.step, &current.label, exited_with_error, report);
                let is_current_run = this.run.as_ref().is_some_and(|run| run.id == run_id);
                let has_more_steps =
                    is_current_run && this.run.as_ref().is_some_and(|run| !run.pending.is_empty());
                if is_current_run && !has_more_steps {
                    this.run = None;
                }
                this.update_entries(cx);
                has_more_steps
            })?;
            if has_more_steps {
                workspace.update_in(cx, |workspace, window, cx| {
                    if let Some(panel) = this.upgrade() {
                        start_next_step(workspace, &panel, window, cx);
                    }
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    /// Replaces the results of the tests a step ran and shows why it failed, if it did.
    fn apply_report(
        &mut self,
        step: &RunStep,
        label: &str,
        exited_with_error: bool,
        report: TrxReport,
    ) {
        let message = match report.errors.first() {
            Some(error) => Some(format!(
                "dotnet test: {}",
                error.lines().next().unwrap_or_default()
            )),
            None => (exited_with_error && report.results.is_empty()).then(|| {
                format!("dotnet test failed without results, see the terminal tab “{label}”")
            }),
        };
        if let Some(message) = message {
            self.message = Some(message.into());
        }
        let project_results = self.results.entry(step.project.clone()).or_default();
        project_results.retain(|method, _| {
            step.filter
                .as_ref()
                .is_some_and(|filter| !filter.matches(method))
        });
        for result in report.results {
            project_results
                .entry(result.method_full_name())
                .or_default()
                .push(result);
        }
    }

    /// Forgets the running tests, returns the label of the task to stop.
    fn cancel_run(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let run = self.run.take()?;
        self.update_entries(cx);
        run.current.map(|current| current.label)
    }

    fn toggle_only_failed(&mut self, cx: &mut Context<Self>) {
        self.only_failed = !self.only_failed;
        self.update_entries(cx);
    }

    /// A click selects; Cmd (Ctrl) adds or removes a node, Shift selects the visible rows up
    /// to the node clicked last; a double click expands a node or opens the source of a test.
    fn click(
        &mut self,
        key: &NodeKey,
        click_count: usize,
        modifiers: Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let position = |key: &NodeKey| self.entries.iter().position(|entry| &entry.key == key);
        let range = self
            .selected
            .as_ref()
            .and_then(position)
            .zip(position(key))
            .map(|(anchor, target)| anchor.min(target)..=anchor.max(target));
        if modifiers.secondary(cx) {
            match self.selection.iter().position(|selected| selected == key) {
                Some(index) => {
                    self.selection.remove(index);
                }
                None => self.selection.push(key.clone()),
            }
        } else if let Some(range) = range.filter(|_| modifiers.shift) {
            self.selection = self
                .entries
                .get(range)
                .unwrap_or_default()
                .iter()
                .map(|entry| entry.key.clone())
                .collect();
        } else {
            self.selection = vec![key.clone()];
            let entry = self.entries.iter().find(|entry| &entry.key == key);
            if click_count == 2 {
                if entry.is_some_and(|entry| entry.expanded.is_some()) {
                    self.toggle_expanded(key, cx);
                } else if let Some((path, row)) = entry.and_then(|entry| entry.location.clone()) {
                    self.open_location(path, row, window, cx);
                }
            }
        }
        self.selected = Some(key.clone());
        cx.notify();
    }

    fn toggle_expanded(&mut self, key: &NodeKey, cx: &mut Context<Self>) {
        if !self.toggled.remove(key) {
            self.toggled.insert(key.clone());
        }
        self.update_entries(cx);
    }

    fn open_location(&self, path: PathBuf, row: u32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let open = workspace.update(cx, |workspace, cx| {
            workspace.open_abs_path(path, OpenOptions::default(), window, cx)
        });
        cx.spawn_in(window, async move |_, cx| {
            let item = open.await?;
            if let Some(editor) = item.downcast::<Editor>() {
                editor.update_in(cx, |editor, window, cx| {
                    if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
                        let point = buffer.read(cx).snapshot().point_from_external_input(row, 0);
                        editor.go_to_singleton_buffer_point(point, window, cx);
                        editor.request_autoscroll(Autoscroll::center(), cx);
                    }
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn deploy_context_menu(
        &mut self,
        key: &NodeKey,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.selection.contains(key) {
            self.selection = vec![key.clone()];
        }
        self.selected = Some(key.clone());
        let location = self
            .entries
            .iter()
            .find(|entry| &entry.key == key)
            .and_then(|entry| entry.location.clone());
        let this = cx.weak_entity();
        let focus_handle = self.focus_handle.clone();
        let context_menu = ContextMenu::build(window, cx, move |menu, _, _| {
            menu.context(focus_handle)
                .action("Run", RunSelected.boxed_clone())
                .when_some(location, |menu, (path, row)| {
                    menu.entry("Go to Source", None, move |window, cx| {
                        this.update(cx, |this, cx| {
                            this.open_location(path.clone(), row, window, cx)
                        })
                        .ok();
                    })
                })
        });
        cx.focus_view(&context_menu, window);
        let subscription =
            cx.subscribe_in(
                &context_menu,
                window,
                |this, _, _: &DismissEvent, window, cx| {
                    if this.context_menu.as_ref().is_some_and(|(menu, _, _)| {
                        menu.focus_handle(cx).contains_focused(window, cx)
                    }) {
                        cx.focus_self(window);
                    }
                    this.context_menu.take();
                    cx.notify();
                },
            );
        self.context_menu = Some((context_menu, position, subscription));
        cx.notify();
    }

    fn selected_result(&self) -> Option<&TestResult> {
        match self.selected.as_ref()? {
            NodeKey::Test(project, method) => {
                let results = self.results.get(project)?.get(method)?;
                results
                    .iter()
                    .find(|result| result.case_name().is_none())
                    .or_else(|| {
                        results
                            .iter()
                            .find(|result| result.outcome == TestOutcome::Failed)
                    })
                    .or(results.first())
            }
            NodeKey::Case(project, method, case) => self
                .results
                .get(project)?
                .get(method)?
                .iter()
                .find(|result| result.case_name() == Some(case.as_str())),
            _ => None,
        }
    }

    fn render_toolbar(&self, cx: &Context<Self>) -> impl IntoElement {
        let running_label = self
            .run
            .as_ref()
            .and_then(|run| run.current.as_ref())
            .map(|current| format!("Running {}…", current.label.trim_start_matches("Test ")));
        h_flex()
            .w_full()
            .px_1()
            .py_0p5()
            .gap_0p5()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                IconButton::new("test-explorer-run-all", IconName::PlayFilled)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Success)
                    .tooltip(Tooltip::for_action_title("Run All Tests", &RunAll))
                    .on_click(|_, window, cx| window.dispatch_action(RunAll.boxed_clone(), cx)),
            )
            .child(
                IconButton::new("test-explorer-run-selected", IconName::PlayOutlined)
                    .icon_size(IconSize::Small)
                    .disabled(self.selection.is_empty())
                    .tooltip(Tooltip::for_action_title(
                        "Run Selected Tests",
                        &RunSelected,
                    ))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(RunSelected.boxed_clone(), cx)
                    }),
            )
            .child(
                IconButton::new("test-explorer-rerun-failed", IconName::Rerun)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::for_action_title(
                        "Rerun Failed Tests",
                        &RerunFailed,
                    ))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(RerunFailed.boxed_clone(), cx)
                    }),
            )
            .child(
                IconButton::new("test-explorer-stop", IconName::Stop)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Error)
                    .disabled(self.run.is_none())
                    .tooltip(Tooltip::for_action_title("Stop", &Stop))
                    .on_click(|_, window, cx| window.dispatch_action(Stop.boxed_clone(), cx)),
            )
            .child(
                IconButton::new("test-explorer-only-failed", IconName::XCircle)
                    .icon_size(IconSize::Small)
                    .toggle_state(self.only_failed)
                    .tooltip(Tooltip::text("Show Only Failed Tests"))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_only_failed(cx))),
            )
            .child(div().flex_1())
            .when_some(running_label, |this, label| {
                this.child(
                    Label::new(label)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                )
            })
    }

    fn render_entry(&self, entry: &Entry, cx: &Context<Self>) -> AnyElement {
        let (icon, color) = status_icon(entry.status);
        let key = entry.key.clone();
        let toggle_key = entry.key.clone();
        let context_menu_key = entry.key.clone();
        // The chevron is part of the row: `ListItem` shows an expanded node's one only on hover
        // and draws it in the indent, off screen for the top level. Leaves keep the space.
        let chevron = div()
            .debug_selector(|| format!("test-explorer-toggle-{}", entry.name))
            .when(entry.expanded.is_none(), |this| this.invisible())
            .child(
                Disclosure::new("toggle", entry.expanded == Some(true))
                    .disabled(entry.expanded.is_none())
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.toggle_expanded(&toggle_key, cx)),
                    ),
            );
        ListItem::new(SharedString::from(format!("{:?}", entry.key)))
            .indent_level(entry.depth)
            .indent_step_size(INDENT_SIZE)
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(self.selection.contains(&entry.key))
            .start_slot(
                h_flex()
                    .gap_0p5()
                    .child(chevron)
                    .child(Icon::new(icon).size(IconSize::Small).color(color)),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(Label::new(entry.name.clone()))
                    .when_some(entry.detail.clone(), |this, detail| {
                        this.child(
                            Label::new(detail)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    }),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.click(&key, event.click_count(), event.modifiers(), window, cx)
            }))
            .on_secondary_mouse_down(cx.listener(
                move |this, event: &MouseDownEvent, window, cx| {
                    this.deploy_context_menu(&context_menu_key, event.position, window, cx);
                    cx.stop_propagation();
                },
            ))
            .into_any_element()
    }

    fn render_details(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        let result = self.selected_result()?;
        let (icon, color) = status_icon(outcome_status(result.outcome));
        let stack_trace = result
            .stack_trace
            .iter()
            .flat_map(|trace| trace.lines())
            .enumerate()
            .map(|(index, line)| match stack_frame_location(line) {
                Some((path, row)) => div()
                    .id(("test-explorer-stack-frame", index))
                    .cursor_pointer()
                    .text_color(cx.theme().colors().text_accent)
                    .hover(|style| style.underline())
                    .child(line.to_string())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_location(path.clone(), row, window, cx)
                    }))
                    .into_any_element(),
                None => div().child(line.to_string()).into_any_element(),
            });
        Some(
            v_flex()
                .id("test-explorer-details")
                .flex_shrink_0()
                .max_h(relative(0.5))
                .overflow_y_scroll()
                .p_2()
                .gap_1()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .text_ui_sm(cx)
                .child(
                    h_flex()
                        .gap_1()
                        .child(Icon::new(icon).size(IconSize::Small).color(color))
                        .child(Label::new(result.test_name.clone()))
                        .when_some(result.duration, |this, duration| {
                            this.child(
                                Label::new(format!("[{}]", format_duration(duration)))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        }),
                )
                .when_some(result.message.clone(), |this, message| {
                    this.child(div().text_color(cx.theme().colors().text).child(message))
                })
                .child(
                    v_flex()
                        .text_color(cx.theme().colors().text_muted)
                        .children(stack_trace),
                )
                .when_some(result.std_out.clone(), |this, output| {
                    this.child(
                        Label::new("Output")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(div().child(output))
                }),
        )
    }
}

fn run_with(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    steps: impl FnOnce(&TestExplorer, &App) -> Vec<RunStep>,
) {
    let Some(panel) = workspace.panel::<TestExplorer>(cx) else {
        return;
    };
    let steps = steps(panel.read(cx), cx);
    if steps.is_empty() {
        return;
    }
    stop_run(workspace, &panel, cx);
    workspace.open_panel::<TestExplorer>(window, cx);
    panel.update(cx, |panel, cx| panel.begin_run(steps, cx));
    start_next_step(workspace, &panel, window, cx);
}

fn start_next_step(
    workspace: &mut Workspace,
    panel: &Entity<TestExplorer>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some((run_id, template)) = panel.update(cx, |panel, cx| panel.next_step(cx)) else {
        return;
    };
    let source_kind = TaskSourceKind::UserInput;
    let Some(task) = template.resolve_task(&source_kind.to_id_base(), &TaskContext::default())
    else {
        log::error!("failed to resolve the task `{}`", template.label);
        panel.update(cx, |panel, cx| panel.cancel_run(cx));
        return;
    };
    let panel = panel.downgrade();
    let workspace_handle = workspace.weak_handle();
    workspace.schedule_resolved_task_with_completion(
        source_kind,
        task,
        true,
        move |result, cx| {
            panel
                .update_in(cx, |panel, window, cx| {
                    panel.finish_step(run_id, result, workspace_handle, window, cx)
                })
                .ok();
        },
        window,
        cx,
    );
}

fn stop_run(workspace: &Workspace, panel: &Entity<TestExplorer>, cx: &mut App) {
    let Some(label) = panel.update(cx, |panel, cx| panel.cancel_run(cx)) else {
        return;
    };
    let mut panes = workspace.panes().to_vec();
    if let Some(terminal_panel) = workspace.panel::<TerminalPanel>(cx) {
        panes.extend(terminal_panel.read(cx).panes().into_iter().cloned());
    }
    let terminals = panes
        .iter()
        .flat_map(|pane| {
            pane.read(cx)
                .items()
                .filter_map(|item| item.act_as::<TerminalView>(cx))
                .map(|view| view.read(cx).terminal().clone())
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    for terminal in terminals {
        terminal.update(cx, |terminal, _| {
            if terminal
                .task()
                .is_some_and(|task| task.spawned_task.full_label == label)
            {
                terminal.kill_active_task();
            }
        });
    }
}

/// `dotnet test` for one step; Zed's task runner passes the arguments to the shell unquoted.
fn test_task(step: &RunStep, results_directory: &Path, shell: ShellKind) -> TaskTemplate {
    let file_name = step
        .project
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut args = vec!["test".to_string(), file_name.clone()];
    if let Some(filter) = &step.filter {
        args.extend(["--filter".to_string(), filter.expression()]);
    }
    args.extend([
        "--logger".to_string(),
        "trx".to_string(),
        "--results-directory".to_string(),
        results_directory.to_string_lossy().into_owned(),
    ]);
    TaskTemplate {
        label: format!("Test {file_name}"),
        command: "dotnet".to_string(),
        args: args
            .iter()
            .map(|arg| {
                shell
                    .try_quote(arg)
                    .map_or_else(|| arg.clone(), Cow::into_owned)
            })
            .collect(),
        cwd: step
            .project
            .parent()
            .map(|directory| directory.to_string_lossy().into_owned()),
        // The terminal would cover the test results when both are in the same dock.
        reveal: RevealStrategy::Never,
        save: SaveStrategy::All,
        show_summary: true,
        show_command: true,
        ..TaskTemplate::default()
    }
}

/// The `.cs` files of a project: everything under its directory except build output.
fn source_files(project: &Project, project_file: &Path, cx: &App) -> Vec<(PathBuf, Option<MTime>)> {
    let Some((worktree, directory)) = project_file
        .parent()
        .and_then(|directory| project.find_worktree(directory, cx))
    else {
        return Vec::new();
    };
    let worktree = worktree.read(cx);
    worktree
        .traverse_from_path(true, false, false, &directory)
        .take_while(|entry| entry.path.starts_with(&directory))
        .filter(|entry| {
            let is_build_output = entry
                .path
                .strip_prefix(&directory)
                .ok()
                .and_then(|path| path.components().next())
                .is_some_and(|first| BUILD_OUTPUT_DIRECTORIES.contains(&first));
            entry.path.extension() == Some("cs") && !is_build_output
        })
        .map(|entry| (worktree.absolutize(&entry.path), entry.mtime))
        .collect()
}

async fn load_report(fs: &dyn Fs, directory: &Path) -> TrxReport {
    let mut report = TrxReport::default();
    // `dotnet test` creates the directory only when it gets to run tests.
    let mut paths = match fs.read_dir(directory).await {
        Ok(paths) => paths,
        Err(error) => {
            log::info!("no test results in {}: {error:#}", directory.display());
            return report;
        }
    };
    while let Some(path) = paths.next().await {
        let path = match path {
            Ok(path) => path,
            Err(error) => {
                log::error!("failed to list test results: {error:#}");
                continue;
            }
        };
        if path.extension().is_none_or(|extension| extension != "trx") {
            continue;
        }
        match fs.load(&path).await.and_then(|text| parse_trx(&text)) {
            Ok(file_report) => {
                report.results.extend(file_report.results);
                report.errors.extend(file_report.errors);
            }
            Err(error) => log::error!("failed to read {}: {error:#}", path.display()),
        }
    }
    report
}

fn folder_items<'a>(
    items: &'a [SolutionItem],
    parent_folder: &str,
    target: &str,
) -> Option<&'a [SolutionItem]> {
    items.iter().find_map(|item| match item {
        SolutionItem::Folder(folder) => {
            let path = format!("{parent_folder}/{}", folder.name);
            if path == target {
                Some(folder.items.as_slice())
            } else {
                folder_items(&folder.items, &path, target)
            }
        }
        SolutionItem::Project(_) => None,
    })
}

/// Splits a VSTest class name such as `Namespace.Outer+Inner` into the namespace and the classes.
fn split_class_name(class_name: &str) -> (String, Vec<String>) {
    let mut classes = class_name
        .split('+')
        .map(str::to_string)
        .collect::<Vec<_>>();
    let mut namespace = String::new();
    if let Some(outer) = classes.first_mut()
        && let Some((outer_namespace, outer_name)) = outer.clone().rsplit_once('.')
    {
        namespace = outer_namespace.to_string();
        *outer = outer_name.to_string();
    }
    (namespace, classes)
}

fn single_child_of_same_kind(node: &TreeNode) -> Option<&TreeNode> {
    let mut children = node.children.values();
    let child = children.next()?;
    let same_kind = matches!(
        (&node.key, &child.key),
        (NodeKey::Folder(_), NodeKey::Folder(_)) | (NodeKey::Namespace(..), NodeKey::Namespace(..))
    );
    (same_kind && children.next().is_none()).then_some(child)
}

fn join_name(prefix: &str, separator: char, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}{separator}{name}")
    }
}

fn method_duration(results: Option<&Vec<TestResult>>) -> Option<Duration> {
    let results = results?;
    if let Some(result) = results.iter().find(|result| result.case_name().is_none()) {
        return result.duration;
    }
    results
        .iter()
        .filter_map(|result| result.duration)
        .reduce(|total, duration| total + duration)
}

fn outcome_status(outcome: TestOutcome) -> Status {
    match outcome {
        TestOutcome::Passed => Status::Passed,
        TestOutcome::Failed => Status::Failed,
        TestOutcome::Skipped => Status::Skipped,
    }
}

fn status_icon(status: Status) -> (IconName, Color) {
    match status {
        Status::Passed => (IconName::Check, Color::Success),
        Status::Failed => (IconName::XCircle, Color::Error),
        Status::Skipped => (IconName::Dash, Color::Warning),
        Status::Running => (IconName::LoadCircle, Color::Accent),
        Status::Unknown => (IconName::Circle, Color::Muted),
    }
}

/// The file and zero-based row of a .NET stack frame such as `at A.B() in /src/A.cs:line 42`.
fn stack_frame_location(line: &str) -> Option<(PathBuf, u32)> {
    let (_, location) = line.rsplit_once(" in ")?;
    let (path, line_number) = location.rsplit_once(":line ")?;
    let path = PathBuf::from(path.trim());
    let row = line_number.trim().parse::<u32>().ok()?.checked_sub(1)?;
    path.is_absolute().then_some((path, row))
}

fn tests_label(count: usize) -> String {
    let digits = count.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    if count == 1 {
        "1 test".to_string()
    } else {
        format!("{grouped} tests")
    }
}

fn format_duration(duration: Duration) -> String {
    let milliseconds = duration.as_millis();
    match milliseconds {
        0..1000 => format!("{milliseconds} ms"),
        1000..60_000 => format!("{} sec {} ms", milliseconds / 1000, milliseconds % 1000),
        _ => format!(
            "{} min {} sec",
            milliseconds / 60_000,
            milliseconds / 1000 % 60
        ),
    }
}

impl Focusable for TestExplorer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for TestExplorer {}

impl Panel for TestExplorer {
    fn persistent_name() -> &'static str {
        "Unit Tests"
    }

    fn panel_key() -> &'static str {
        TEST_EXPLORER_KEY
    }

    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        TestExplorerSettings::get_global(cx).dock
    }

    fn position_is_valid(&self, _: DockPosition) -> bool {
        true
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        let fs = self.project.read(cx).fs().clone();
        settings::update_settings_file(fs, cx, move |settings, _| {
            settings.test_explorer.get_or_insert_default().dock = Some(position.into());
        });
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        let settings = TestExplorerSettings::get_global(cx);
        match self.position(window, cx) {
            DockPosition::Bottom => settings.default_height,
            DockPosition::Left | DockPosition::Right => settings.default_width,
        }
    }

    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        (TestExplorerSettings::get_global(cx).button
            && self
                .store
                .read(cx)
                .project_files()
                .any(|project_file| project_file.is_test_project))
        .then_some(IconName::ListTodo)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Unit Tests")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        9
    }
}

impl Render for TestExplorer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("test-explorer")
            .key_context(TEST_EXPLORER_KEY)
            .track_focus(&self.focus_handle)
            .size_full()
            .child(self.render_toolbar(cx))
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(self.filter_editor.clone()),
            )
            .when_some(self.message.clone(), |this, message| {
                this.child(
                    h_flex().px_2().py_1().child(
                        Label::new(message)
                            .size(LabelSize::Small)
                            .color(Color::Warning),
                    ),
                )
            })
            .map(|this| {
                if self.entries.is_empty() {
                    let message = if self.store.read(cx).solution().is_none() {
                        "No .sln or .slnx file found at the project root"
                    } else if self.only_failed
                        || !self.filter_editor.read(cx).text(cx).trim().is_empty()
                    {
                        "No tests match the filter"
                    } else {
                        "No test projects in the solution"
                    };
                    this.child(
                        v_flex()
                            .flex_1()
                            .items_center()
                            .justify_center()
                            .child(Label::new(message).color(Color::Muted)),
                    )
                } else {
                    this.child(
                        v_flex()
                            .flex_1()
                            .size_full()
                            .child(
                                uniform_list(
                                    "test-explorer-entries",
                                    self.entries.len(),
                                    cx.processor(|this, range: Range<usize>, _, cx| {
                                        this.entries
                                            .get(range)
                                            .unwrap_or_default()
                                            .iter()
                                            .map(|entry| this.render_entry(entry, cx))
                                            .collect()
                                    }),
                                )
                                .with_decoration(
                                    ui::indent_guides(INDENT_SIZE, IndentGuideColors::panel(cx))
                                        .with_left_offset(ui::LIST_ITEM_INDENT_GUIDE_LEFT_OFFSET)
                                        .with_compute_indents_fn(
                                            cx.entity(),
                                            |this, range, _, _| {
                                                this.entries
                                                    .get(range)
                                                    .unwrap_or_default()
                                                    .iter()
                                                    .map(|entry| entry.depth)
                                                    .collect()
                                            },
                                        ),
                                )
                                .track_scroll(&self.scroll_handle)
                                .size_full(),
                            )
                            .vertical_scrollbar_for(&self.scroll_handle, window, cx),
                    )
                }
            })
            .children(self.render_details(cx))
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(gpui::Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::{Modifiers, MouseButton, MouseUpEvent, TestAppContext, VisualTestContext, point};
    use serde_json::json;
    use util::path;
    use workspace::{AppState, MultiWorkspace};

    #[gpui::test]
    async fn test_tree_with_results(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/repo"),
            json!({
                "App.slnx": r#"<Solution>
  <Folder Name="/tests/">
    <Project Path="Calculator.Tests/Calculator.Tests.csproj" />
  </Folder>
  <Project Path="Calculator/Calculator.csproj" />
</Solution>"#,
                "Calculator": {
                    "Calculator.csproj": "<Project Sdk=\"Microsoft.NET.Sdk\" />",
                    "Calculator.cs": "namespace Calculator { public class Calculator { } }",
                },
                "Calculator.Tests": {
                    "Calculator.Tests.csproj": r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup><PackageReference Include="xunit" Version="2.9.0" /></ItemGroup>
</Project>"#,
                    "CalculatorTests.cs": include_str!("../test_data/tests/XunitTests.cs"),
                    "obj": { "Generated.cs": "class G { [Fact] public void Hidden() {} }" },
                },
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            TestExplorer::new(workspace, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            visible_entries(&panel, cx),
            ["v ○ tests · 5 tests", "  > ○ Calculator.Tests · 5 tests"]
        );

        let tests_project = PathBuf::from(path!("/repo/Calculator.Tests/Calculator.Tests.csproj"));
        panel.update(cx, |panel, cx| {
            let report = parse_trx(include_str!("../test_data/tests/results.trx")).unwrap();
            let step = RunStep {
                project: tests_project.clone(),
                filter: None,
            };
            panel.apply_report(&step, "Test Calculator.Tests.csproj", true, report);
            panel.toggle_only_failed(cx);
        });
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v ✗ tests · 2 tests [1 sec 506 ms]",
                "  v ✗ Calculator.Tests · 2 tests [1 sec 506 ms]",
                "    v ✗ Calculator · 2 tests [1 sec 506 ms]",
                "      v ✗ MSTest · 1 test [1 sec 500 ms]",
                "        v ✗ MultiplyTests · 1 test [1 sec 500 ms]",
                "          v ✗ Multiplies · [1 sec 500 ms]",
                "            ✗ Multiplies (0,1) · [750 ms]",
                "            ✓ Multiplies (2,3) · [750 ms]",
                "      v ✗ Tests · 1 test [6 ms]",
                "        v ✗ CalculatorTests · 1 test [6 ms]",
                "          v ✗ Divides · [6 ms]",
                "            ✗ Divides(a: 1, b: 0) · [5 ms]",
                "            ✓ Divides(a: 4, b: 2) · [1 ms]",
            ]
        );

        panel.update(cx, |panel, cx| panel.toggle_only_failed(cx));
        let class = NodeKey::Class(
            tests_project.clone(),
            "Calculator.Tests.CalculatorTests".into(),
        );
        for key in [
            NodeKey::Project(tests_project.clone()),
            NodeKey::Namespace(tests_project.clone(), "Calculator".into()),
            NodeKey::Namespace(tests_project.clone(), "Calculator.Tests".into()),
            class.clone(),
        ] {
            panel.update(cx, |panel, cx| panel.toggle_expanded(&key, cx));
        }
        click(&panel, &class, 1, Modifiers::none(), cx);
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v ✗ tests · 6 tests [1 sec 526 ms]",
                "  v ✗ Calculator.Tests · 6 tests [1 sec 526 ms]",
                "    v ✗ Calculator · 6 tests [1 sec 526 ms]",
                "      > ✗ MSTest · 1 test [1 sec 500 ms]",
                "      > ○ Other · 1 test",
                "      v ✗ Tests · 4 tests [26 ms]",
                "        v ✗ CalculatorTests · 4 tests [26 ms]  <== selected",
                "          > ↷ Nested · 1 test [0 ms]",
                "          ✓ Adds · [20 ms]",
                "          > ✗ Divides · [6 ms]",
                "          ○ Generic",
            ]
        );

        panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.selected_steps(cx),
                [RunStep {
                    project: tests_project.clone(),
                    filter: Some(prefixes(&[
                        "Calculator.Tests.CalculatorTests.",
                        "Calculator.Tests.CalculatorTests+"
                    ])),
                }]
            );
            assert_eq!(
                panel.failed_steps(cx),
                [RunStep {
                    project: tests_project.clone(),
                    filter: Some(methods(&[
                        "Calculator.MSTest.MultiplyTests.Multiplies",
                        "Calculator.Tests.CalculatorTests.Divides"
                    ])),
                }]
            );
            assert_eq!(
                panel.all_steps(cx),
                [RunStep {
                    project: tests_project.clone(),
                    filter: None,
                }]
            );
        });

        let step = RunStep {
            project: tests_project.clone(),
            filter: Some(methods(&["Calculator.Tests.CalculatorTests.Adds"])),
        };
        panel.update(cx, |panel, _| {
            panel.apply_report(&step, "Test Calculator.Tests.csproj", true, TrxReport::default());
            assert_eq!(
                panel.message.as_deref(),
                Some("dotnet test failed without results, see the terminal tab “Test Calculator.Tests.csproj”")
            );
            let report = parse_trx(include_str!("../test_data/tests/run_error.trx")).unwrap();
            panel.apply_report(&step, "Test Calculator.Tests.csproj", true, report);
            assert_eq!(
                panel.message.as_deref(),
                Some("dotnet test: An exception occurred while invoking executor 'executor://nunit3testexecutor/': Incorrect format for TestCaseFilter Error: Missing ')'")
            );
        });
    }

    #[gpui::test]
    async fn test_single_child_chains_share_a_row(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/repo"),
            json!({
                "App.slnx": r#"<Solution>
  <Folder Name="/1. Agent/4. Tests/">
    <Project Path="Agent.Tests/Agent.Tests.csproj" />
  </Folder>
</Solution>"#,
                "Agent.Tests": {
                    "Agent.Tests.csproj": r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup><PackageReference Include="xunit" Version="2.9.0" /></ItemGroup>
</Project>"#,
                    "Helpers": {
                        "HelperTests.cs": "namespace Crypto.Agent.Tests.Unit.Helpers;
            public class HelperTests { [Fact] public void Formats() { } }",
                    },
                    "Managers": {
                        "ManagerTests.cs": "namespace Crypto.Agent.Tests.Unit.Managers
{
    public class ManagerTests
    {
        [Fact] public void Creates() { }
        [Fact] public void Deletes() { }
    }
}",
                    },
                },
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            TestExplorer::new(workspace, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v ○ 1. Agent.4. Tests · 3 tests",
                "  > ○ Agent.Tests · 3 tests"
            ]
        );

        let tests_project = PathBuf::from(path!("/repo/Agent.Tests/Agent.Tests.csproj"));
        let namespace = NodeKey::Namespace(tests_project.clone(), "Crypto.Agent.Tests.Unit".into());
        panel.update(cx, |panel, cx| {
            panel.toggle_expanded(&NodeKey::Project(tests_project.clone()), cx)
        });
        click(&panel, &namespace, 1, Modifiers::none(), cx);
        click(&panel, &namespace, 2, Modifiers::none(), cx);
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v ○ 1. Agent.4. Tests · 3 tests",
                "  v ○ Agent.Tests · 3 tests",
                "    v ○ Crypto.Agent.Tests.Unit · 3 tests  <== selected",
                "      > ○ Helpers · 1 test",
                "      > ○ Managers · 2 tests",
            ]
        );
        panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.selected_steps(cx),
                [RunStep {
                    project: tests_project.clone(),
                    filter: Some(prefixes(&["Crypto.Agent.Tests.Unit."])),
                }]
            );
        });

        let folder = NodeKey::Folder("/1. Agent/4. Tests".into());
        click(&panel, &folder, 1, Modifiers::none(), cx);
        click(&panel, &folder, 2, Modifiers::none(), cx);
        assert_eq!(
            visible_entries(&panel, cx),
            ["> ○ 1. Agent.4. Tests · 3 tests  <== selected"]
        );
        panel.read_with(cx, |panel, cx| {
            assert_eq!(
                panel.selected_steps(cx),
                [RunStep {
                    project: tests_project.clone(),
                    filter: None,
                }]
            );
        });
    }

    #[gpui::test]
    async fn test_clicks_and_multiple_selection(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
        });
        let fs = FakeFs::new(cx.executor());
        let test_project = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup><PackageReference Include="xunit" Version="2.9.0" /></ItemGroup>
</Project>"#;
        fs.insert_tree(
            path!("/repo"),
            json!({
                "App.slnx": r#"<Solution>
  <Project Path="A.Tests/A.Tests.csproj" />
  <Project Path="B.Tests/B.Tests.csproj" />
</Solution>"#,
                "A.Tests": {
                    "A.Tests.csproj": test_project,
                    "CalcTests.cs": "namespace Alpha
{
    public class CalcTests
    {
        [Fact] public void Adds() { }
        [Fact] public void Divides() { }
    }
    public class OtherTests { [Fact] public void Works() { } }
}",
                },
                "B.Tests": {
                    "B.Tests.csproj": test_project,
                    "BetaTests.cs": "namespace Beta; public class BetaTests { [Fact] public void Runs() { } }",
                },
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            TestExplorer::new(workspace, window, cx)
        });
        cx.run_until_parked();
        let project_a = PathBuf::from(path!("/repo/A.Tests/A.Tests.csproj"));
        let project_b = PathBuf::from(path!("/repo/B.Tests/B.Tests.csproj"));
        let alpha = NodeKey::Namespace(project_a.clone(), "Alpha".into());
        let calc_tests = NodeKey::Class(project_a.clone(), "Alpha.CalcTests".into());
        let other_tests = NodeKey::Class(project_a.clone(), "Alpha.OtherTests".into());
        let adds = NodeKey::Test(project_a.clone(), "Alpha.CalcTests.Adds".into());
        let divides = NodeKey::Test(project_a.clone(), "Alpha.CalcTests.Divides".into());
        let beta = NodeKey::Namespace(project_b.clone(), "Beta".into());
        let secondary = cx.update(|_, cx| Modifiers::secondary_key(cx));
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };

        click(&panel, &alpha, 1, Modifiers::none(), cx);
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v ○ A.Tests · 3 tests",
                "  > ○ Alpha · 3 tests  <== selected",
                "v ○ B.Tests · 1 test",
                "  > ○ Beta · 1 test",
            ]
        );
        click(&panel, &alpha, 2, Modifiers::none(), cx);
        panel.update(cx, |panel, cx| panel.toggle_expanded(&calc_tests, cx));
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v ○ A.Tests · 3 tests",
                "  v ○ Alpha · 3 tests  <== selected",
                "    v ○ CalcTests · 2 tests",
                "      ○ Adds",
                "      ○ Divides",
                "    > ○ OtherTests · 1 test",
                "v ○ B.Tests · 1 test",
                "  > ○ Beta · 1 test",
            ]
        );

        click(&panel, &calc_tests, 1, Modifiers::none(), cx);
        click(&panel, &adds, 1, secondary, cx);
        click(&panel, &beta, 1, secondary, cx);
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v ○ A.Tests · 3 tests",
                "  v ○ Alpha · 3 tests",
                "    v ○ CalcTests · 2 tests  <== selected",
                "      ○ Adds  <== selected",
                "      ○ Divides",
                "    > ○ OtherTests · 1 test",
                "v ○ B.Tests · 1 test",
                "  > ○ Beta · 1 test  <== selected",
            ]
        );
        let steps = panel.read_with(cx, |panel, cx| panel.selected_steps(cx));
        assert_eq!(
            steps,
            [
                RunStep {
                    project: project_a.clone(),
                    filter: Some(prefixes(&["Alpha.CalcTests.", "Alpha.CalcTests+"])),
                },
                RunStep {
                    project: project_b.clone(),
                    filter: Some(prefixes(&["Beta."])),
                },
            ]
        );

        click(&panel, &calc_tests, 1, secondary, cx);
        let steps = panel.read_with(cx, |panel, cx| panel.selected_steps(cx));
        assert_eq!(
            steps,
            [
                RunStep {
                    project: project_a.clone(),
                    filter: Some(methods(&["Alpha.CalcTests.Adds"])),
                },
                RunStep {
                    project: project_b,
                    filter: Some(prefixes(&["Beta."])),
                },
            ]
        );

        click(&panel, &divides, 1, Modifiers::none(), cx);
        click(&panel, &other_tests, 1, shift, cx);
        let steps = panel.read_with(cx, |panel, cx| panel.selected_steps(cx));
        assert_eq!(
            steps,
            [RunStep {
                project: project_a.clone(),
                filter: Some(TestFilter {
                    prefixes: vec!["Alpha.OtherTests.".into(), "Alpha.OtherTests+".into()],
                    methods: vec!["Alpha.CalcTests.Divides".into()],
                }),
            }]
        );

        click(
            &panel,
            &NodeKey::Project(project_a.clone()),
            1,
            Modifiers::none(),
            cx,
        );
        click(&panel, &adds, 1, secondary, cx);
        let steps = panel.read_with(cx, |panel, cx| panel.selected_steps(cx));
        assert_eq!(
            steps,
            [RunStep {
                project: project_a,
                filter: None,
            }]
        );
    }

    #[gpui::test]
    async fn test_expanded_nodes_have_a_chevron_that_collapses_them(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/repo"),
            json!({
                "App.slnx": r#"<Solution><Project Path="A.Tests/A.Tests.csproj" /></Solution>"#,
                "A.Tests": {
                    "A.Tests.csproj": r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup><PackageReference Include="xunit" Version="2.9.0" /></ItemGroup>
</Project>"#,
                    "CalcTests.cs": "namespace Alpha; public class CalcTests { [Fact] public void Adds() { } }",
                },
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            TestExplorer::new(workspace, window, cx)
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            workspace.open_panel::<TestExplorer>(window, cx);
        });
        cx.run_until_parked();
        let expanded = ["v ○ A.Tests · 1 test", "  > ○ Alpha · 1 test"];
        let collapsed = ["> ○ A.Tests · 1 test"];
        assert_eq!(visible_entries(&panel, cx), expanded);

        let chevron = cx
            .debug_bounds("test-explorer-toggle-A.Tests")
            .expect("an expanded node shows its chevron");
        cx.simulate_click(chevron.center(), Modifiers::none());
        assert_eq!(visible_entries(&panel, cx), collapsed);

        let chevron = cx
            .debug_bounds("test-explorer-toggle-A.Tests")
            .expect("a collapsed node shows its chevron");
        cx.simulate_click(chevron.center(), Modifiers::none());
        assert_eq!(visible_entries(&panel, cx), expanded);

        let row = point(chevron.right() + px(24.), chevron.center().y);
        for click_count in [1, 2] {
            cx.simulate_event(MouseDownEvent {
                button: MouseButton::Left,
                position: row,
                modifiers: Modifiers::none(),
                click_count,
                first_mouse: false,
            });
            cx.simulate_event(MouseUpEvent {
                button: MouseButton::Left,
                position: row,
                modifiers: Modifiers::none(),
                click_count,
            });
        }
        assert_eq!(
            visible_entries(&panel, cx),
            ["> ○ A.Tests · 1 test  <== selected"]
        );
    }

    #[test]
    fn test_task_quotes_arguments_for_the_shell() {
        let step = RunStep {
            project: PathBuf::from("/repo/Tests/Tests.csproj"),
            filter: Some(methods(&["Ns.Class.Method"])),
        };
        let task = test_task(&step, Path::new("/tmp/test results"), ShellKind::Posix);
        assert_eq!(task.label, "Test Tests.csproj");
        assert_eq!(task.cwd.as_deref(), Some("/repo/Tests"));
        assert_eq!(
            task.args.join(" "),
            "test Tests.csproj --filter 'FullyQualifiedName=Ns.Class.Method' --logger trx --results-directory '/tmp/test results'"
        );
    }

    /// Checked with `dotnet test` (SDK 10, VSTest) on NUnit 4.6 + NUnit3TestAdapter 6.1, xUnit 2.9
    /// and MSTest 4.0: `=` on a method runs every case of a parameterized one, `~` on a class
    /// prefix includes nested classes. Parentheses break NUnit: unescaped ones are rejected as
    /// a malformed filter, escaped ones make its filter converter fail.
    #[test]
    fn test_filters_avoid_special_characters() {
        let methods = methods(&["Ns.Class.Adds", "Ns.Class.Doubles"]);
        assert_eq!(
            methods.expression(),
            "FullyQualifiedName=Ns.Class.Adds|FullyQualifiedName=Ns.Class.Doubles"
        );
        let class = prefixes(&["Ns.Class.", "Ns.Class+"]);
        assert_eq!(
            class.expression(),
            "FullyQualifiedName~Ns.Class.|FullyQualifiedName~Ns.Class+"
        );
    }

    #[test]
    fn test_stack_frame_location() {
        let file = path!("/repo/Tests/CalculatorTests.cs");
        assert_eq!(
            stack_frame_location(&format!(
                "   at Tests.CalculatorTests.Divides() in {file}:line 27"
            )),
            Some((PathBuf::from(file), 26))
        );
        assert_eq!(
            stack_frame_location("   at System.Int32.Parse(String s)"),
            None
        );
    }

    #[test]
    fn test_labels() {
        assert_eq!(tests_label(1), "1 test");
        assert_eq!(tests_label(1567), "1,567 tests");
        assert_eq!(tests_label(1234567), "1,234,567 tests");
        assert_eq!(format_duration(Duration::from_millis(20)), "20 ms");
        assert_eq!(
            format_duration(Duration::from_millis(61_500)),
            "1 min 1 sec"
        );
        assert_eq!(
            split_class_name("Ns.Sub.Outer+Inner"),
            (
                "Ns.Sub".to_string(),
                vec!["Outer".to_string(), "Inner".to_string()]
            )
        );
    }

    fn click(
        panel: &Entity<TestExplorer>,
        key: &NodeKey,
        click_count: usize,
        modifiers: Modifiers,
        cx: &mut VisualTestContext,
    ) {
        panel.update_in(cx, |panel, window, cx| {
            panel.click(key, click_count, modifiers, window, cx)
        });
    }

    fn prefixes(prefixes: &[&str]) -> TestFilter {
        TestFilter {
            prefixes: prefixes.iter().map(|prefix| prefix.to_string()).collect(),
            methods: Vec::new(),
        }
    }

    fn methods(methods: &[&str]) -> TestFilter {
        TestFilter {
            prefixes: Vec::new(),
            methods: methods.iter().map(|method| method.to_string()).collect(),
        }
    }

    fn visible_entries(panel: &Entity<TestExplorer>, cx: &mut VisualTestContext) -> Vec<String> {
        panel.read_with(cx, |panel, _| {
            panel
                .entries
                .iter()
                .map(|entry| {
                    let disclosure = match entry.expanded {
                        Some(true) => "v ",
                        Some(false) => "> ",
                        None => "",
                    };
                    let status = match entry.status {
                        Status::Passed => "✓",
                        Status::Failed => "✗",
                        Status::Skipped => "↷",
                        Status::Running => "…",
                        Status::Unknown => "○",
                    };
                    let detail = entry
                        .detail
                        .as_ref()
                        .map(|detail| format!(" · {detail}"))
                        .unwrap_or_default();
                    let selected = if panel.selection.contains(&entry.key) {
                        "  <== selected"
                    } else {
                        ""
                    };
                    format!(
                        "{}{disclosure}{status} {}{detail}{selected}",
                        "  ".repeat(entry.depth),
                        entry.name
                    )
                })
                .collect()
        })
    }
}
