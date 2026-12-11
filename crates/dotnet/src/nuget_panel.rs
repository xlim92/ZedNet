use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use editor::{Editor, EditorEvent};
use futures::future::Either;
use gpui::{
    Action, AsyncApp, AsyncWindowContext, Entity, EventEmitter, FocusHandle, Focusable, Pixels,
    Subscription, Task, UniformListScrollHandle, WeakEntity, actions, px, uniform_list,
};
use project::Project;
use settings::{IntoGpui as _, RegisterSetting, Settings};
use ui::{
    Checkbox, ContextMenu, Disclosure, DropdownMenu, DropdownStyle, ListItem, ListItemSpacing,
    Tooltip, WithScrollbar as _, prelude::*,
};
use util::ResultExt as _;
use workspace::Workspace;
use workspace::dock::{DockPosition, Panel, PanelEvent};

use crate::nuget::{
    self, DependencyGroup, DotnetOutput, InstalledPackage, PackageChange, PackageSource,
    SearchPackage,
};
use crate::solution::{ProjectFile, SolutionStore, SolutionStoreEvent};

const NUGET_PANEL_KEY: &str = "NuGetPanel";
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(300);
const SEARCH_RESULT_COUNT: &str = "50";
/// Restoring a large solution from a slow feed takes minutes, a hung `dotnet` never ends.
const DOTNET_TIMEOUT: Duration = Duration::from_secs(5 * 60);

actions!(
    nuget,
    [
        /// Toggles focus on the NuGet panel.
        ToggleFocus,
        /// Reloads the installed packages, available updates and package sources.
        Refresh,
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<NuGetPanel>(window, cx);
        });
    })
    .detach();
}

#[derive(Debug, Clone, Copy, PartialEq, RegisterSetting)]
pub struct NuGetPanelSettings {
    pub button: bool,
    pub dock: DockPosition,
    pub default_width: Pixels,
    pub default_height: Pixels,
}

impl Settings for NuGetPanelSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let panel = content.nuget_panel.clone().unwrap_or_default();
        Self {
            button: panel.button.unwrap_or(true),
            dock: panel.dock.map_or(DockPosition::Bottom, DockPosition::from),
            default_width: panel
                .default_width
                .map_or(px(400.), |width| width.into_gpui()),
            default_height: panel
                .default_height
                .map_or(px(300.), |height| height.into_gpui()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Tab {
    Installed,
    Discover,
}

/// One row of the package list; installed packages are merged across projects.
#[derive(Clone, Debug, PartialEq)]
struct PackageRow {
    id: String,
    /// Installed versions, or the latest version in the sources for the Discover tab.
    versions: Vec<String>,
    /// The newest version in the sources; for installed packages only when it is an update.
    latest_version: Option<String>,
    projects: Vec<PathBuf>,
    /// The source a Discover result was found in.
    source: Option<String>,
    description: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ListEntry {
    /// The header of the packages that have an update, with their number.
    UpdatesHeader(usize),
    Package {
        row: usize,
        update: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ProjectAction {
    Install,
    Update,
    Remove,
}

/// Installed packages of the project in `scope` (of every project when `None`) whose id contains
/// `query`; `latest_version` comes from the `--outdated` list of the same projects.
fn installed_rows(
    installed: &[InstalledPackage],
    outdated: &[InstalledPackage],
    scope: Option<&Path>,
    query: &str,
) -> Vec<PackageRow> {
    let query = query.to_lowercase();
    let matches = |package: &&InstalledPackage| {
        scope.is_none_or(|scope| package.project == scope)
            && package.id.to_lowercase().contains(&query)
    };
    let mut rows: Vec<PackageRow> = Vec::new();
    for package in installed.iter().filter(matches) {
        let index = match rows
            .iter()
            .position(|row| row.id.eq_ignore_ascii_case(&package.id))
        {
            Some(index) => index,
            None => {
                rows.push(PackageRow {
                    id: package.id.clone(),
                    versions: Vec::new(),
                    latest_version: None,
                    projects: Vec::new(),
                    source: None,
                    description: None,
                });
                rows.len() - 1
            }
        };
        let row = &mut rows[index];
        if !row.versions.contains(&package.resolved_version) {
            row.versions.push(package.resolved_version.clone());
        }
        row.projects.push(package.project.clone());
    }
    for package in outdated.iter().filter(matches) {
        if let Some(row) = rows
            .iter_mut()
            .find(|row| row.id.eq_ignore_ascii_case(&package.id))
            && row.latest_version.is_none()
        {
            row.latest_version = package.latest_version.clone();
        }
    }
    rows.sort_by_key(|row| row.id.to_lowercase());
    rows
}

/// Search results, one row per package; they already match the query.
fn discover_rows(search_results: &[SearchPackage]) -> Vec<PackageRow> {
    let mut rows: Vec<PackageRow> = Vec::new();
    for package in search_results {
        if !rows
            .iter()
            .any(|row| row.id.eq_ignore_ascii_case(&package.id))
        {
            rows.push(PackageRow {
                id: package.id.clone(),
                versions: vec![package.version.clone()],
                latest_version: Some(package.version.clone()),
                projects: Vec::new(),
                source: Some(package.source.clone()),
                description: package.description.clone(),
            });
        }
    }
    rows
}

/// Installed packages with an update come first, under a header that collapses them.
fn list_entries(tab: Tab, rows: &[PackageRow], updates_expanded: bool) -> Vec<ListEntry> {
    let packages = |update: bool| {
        rows.iter()
            .enumerate()
            .filter(move |(_, row)| tab == Tab::Discover || row.latest_version.is_some() == update)
            .map(move |(row, _)| ListEntry::Package { row, update })
    };
    if tab == Tab::Discover {
        return packages(false).collect();
    }
    let updates: Vec<ListEntry> = packages(true).collect();
    let mut entries = Vec::new();
    if !updates.is_empty() {
        entries.push(ListEntry::UpdatesHeader(updates.len()));
        if updates_expanded {
            entries.extend(updates);
        }
    }
    entries.extend(packages(false));
    entries
}

/// Moves each checked package that has an update to its latest version in the projects of its row.
fn update_changes(
    rows: &[PackageRow],
    checked: &HashSet<String>,
) -> Vec<(PackageChange, Vec<PathBuf>)> {
    rows.iter()
        .filter(|row| checked.contains(&row.id))
        .filter_map(|row| {
            let change = PackageChange::Install {
                id: row.id.clone(),
                version: row.latest_version.clone()?,
            };
            Some((change, row.projects.clone()))
        })
        .collect()
}

fn references_package(project: &ProjectFile, id: &str) -> bool {
    project
        .package_references
        .iter()
        .any(|package| package.name.eq_ignore_ascii_case(id))
}

fn version_color(version: &str) -> Color {
    if version.contains('-') {
        Color::Warning
    } else {
        Color::Accent
    }
}

/// `dotnet <args>` with absolute paths shortened to file names.
fn command_label(args: &[String]) -> String {
    let args = args.iter().map(|arg| {
        let path = Path::new(arg);
        match path.file_name() {
            Some(file_name) if path.is_absolute() => file_name.to_string_lossy().into_owned(),
            _ => arg.clone(),
        }
    });
    std::iter::once("dotnet".to_string())
        .chain(args)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Waits for `output` until `timeout`; then drops it, which kills the process.
async fn with_timeout(
    output: Task<Result<DotnetOutput>>,
    timeout: Task<()>,
    label: &str,
) -> Result<DotnetOutput> {
    match futures::future::select(output, timeout).await {
        Either::Left((output, _)) => output,
        Either::Right(_) => Err(anyhow!(
            "`{label}` did not finish in {} minutes and was stopped",
            DOTNET_TIMEOUT.as_secs() / 60
        )),
    }
}

/// Items loaded by one `dotnet` command.
struct Loaded<T> {
    items: Vec<T>,
    loading: bool,
    task: Task<()>,
}

impl<T> Default for Loaded<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            loading: false,
            task: Task::ready(()),
        }
    }
}

type ParseItems<T> = fn(&DotnetOutput) -> Result<(Vec<T>, Vec<String>)>;
type RunDotnet =
    Rc<dyn Fn(&Entity<Project>, &Path, Vec<String>, &mut App) -> Task<Result<DotnetOutput>>>;
type SetSource = fn(&mut NuGetPanel, Option<String>, &mut Context<NuGetPanel>);

pub struct NuGetPanel {
    project: Entity<Project>,
    run_dotnet: RunDotnet,
    store: Entity<SolutionStore>,
    focus_handle: FocusHandle,
    search_editor: Entity<Editor>,
    scroll_handle: UniformListScrollHandle,
    tab: Tab,
    /// The project whose packages the lists show; the whole solution when `None`.
    scope: Option<PathBuf>,
    include_prerelease: bool,
    /// The URL of the source to search and to check for updates; all enabled sources when `None`.
    source: Option<String>,
    sources: Loaded<PackageSource>,
    global_packages: Loaded<PathBuf>,
    installed: Loaded<InstalledPackage>,
    outdated: Loaded<InstalledPackage>,
    search_results: Loaded<SearchPackage>,
    /// The query that `search_results` were searched for.
    search_query: Option<String>,
    /// Versions of the selected package with their descriptions, newest first.
    versions: Loaded<SearchPackage>,
    /// The source each restored package came from (`None` when it is not restored),
    /// by lower-case id and version.
    restored_sources: HashMap<(String, String), Option<String>>,
    restored_sources_task: Task<()>,
    rows: Vec<PackageRow>,
    entries: Vec<ListEntry>,
    updates_expanded: bool,
    checked_updates: HashSet<String>,
    selected: Option<String>,
    version: Option<String>,
    /// The URL of the source to list versions of the selected package from.
    version_source: Option<String>,
    /// Dependencies of the selected version, read from the restored package.
    dependencies: Option<Result<Vec<DependencyGroup>, SharedString>>,
    dependencies_key: Option<(String, String)>,
    dependencies_task: Task<()>,
    info_expanded: bool,
    dependencies_expanded: bool,
    /// The solution the lists were loaded for.
    solution: Option<PathBuf>,
    active: bool,
    stale: bool,
    /// The `dotnet` command of a running package change.
    running: Option<SharedString>,
    error: Option<SharedString>,
    change_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl NuGetPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, window, cx| {
            let project = workspace.project().clone();
            cx.new(|cx| Self::new(project, window, cx))
        })
    }

    fn new(project: Entity<Project>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = SolutionStore::for_project(&project, cx);
        let search_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search packages", window, cx);
            editor
        });
        let subscriptions = vec![
            cx.subscribe(&store, |this, _, _: &SolutionStoreEvent, cx| {
                this.solution_changed(cx)
            }),
            cx.subscribe(&search_editor, |this, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::BufferEdited) {
                    this.query_changed(cx);
                }
            }),
        ];
        let mut this = Self {
            project,
            run_dotnet: Rc::new(nuget::run_dotnet),
            store,
            focus_handle: cx.focus_handle(),
            search_editor,
            scroll_handle: UniformListScrollHandle::new(),
            tab: Tab::Installed,
            scope: None,
            include_prerelease: false,
            source: None,
            sources: Loaded::default(),
            global_packages: Loaded::default(),
            installed: Loaded::default(),
            outdated: Loaded::default(),
            search_results: Loaded::default(),
            search_query: None,
            versions: Loaded::default(),
            restored_sources: HashMap::new(),
            restored_sources_task: Task::ready(()),
            rows: Vec::new(),
            entries: Vec::new(),
            updates_expanded: true,
            checked_updates: HashSet::new(),
            selected: None,
            version: None,
            version_source: None,
            dependencies: None,
            dependencies_key: None,
            dependencies_task: Task::ready(()),
            info_expanded: true,
            dependencies_expanded: false,
            solution: None,
            active: false,
            stale: false,
            running: None,
            error: None,
            change_task: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this.solution_changed(cx);
        this
    }

    fn solution_changed(&mut self, cx: &mut Context<Self>) {
        // The projects change while a package change runs; the lists reload once it is done.
        if self.running.is_some() {
            return;
        }
        let solution = self
            .store
            .read(cx)
            .solution()
            .map(|solution| solution.path.clone());
        if solution != self.solution {
            self.solution = solution;
            self.search_results = Loaded::default();
            self.search_query = None;
            self.selected = None;
            self.scope = None;
        }
        self.stale = true;
        if self.active {
            self.reload(cx);
        }
        cx.notify();
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.stale = false;
        let Some(solution) = self.solution.clone() else {
            self.installed = Loaded::default();
            self.outdated = Loaded::default();
            self.data_changed(cx);
            return;
        };
        self.run_load(
            |this| &mut this.installed,
            vec![
                "list".into(),
                solution.to_string_lossy().into_owned(),
                "package".into(),
                "--format".into(),
                "json".into(),
            ],
            |output| {
                nuget::parse_json_output(output, nuget::parse_package_list)
                    .map(|list| (list.packages, list.problems))
            },
            cx,
        );
        // Since .NET 9 `dotnet list package` restores first; two restores of one solution at once collide.
        let installed = std::mem::replace(&mut self.installed.task, Task::ready(()));
        self.installed.task = cx.spawn(async move |this, cx| {
            installed.await;
            this.update(cx, |this, cx| this.load_outdated(cx)).log_err();
        });
        self.run_load(
            |this| &mut this.sources,
            vec!["nuget".into(), "list".into(), "source".into()],
            |output| {
                if output.success {
                    Ok((nuget::parse_sources(&output.stdout), Vec::new()))
                } else {
                    Err(anyhow!(nuget::failure_message(output)))
                }
            },
            cx,
        );
        self.run_load(
            |this| &mut this.global_packages,
            vec![
                "nuget".into(),
                "locals".into(),
                "global-packages".into(),
                "--list".into(),
            ],
            |output| {
                if output.success {
                    let folder = nuget::parse_global_packages_folder(&output.stdout);
                    Ok((folder.into_iter().collect(), Vec::new()))
                } else {
                    Err(anyhow!(nuget::failure_message(output)))
                }
            },
            cx,
        );
        if self.tab == Tab::Discover {
            self.search(cx);
        }
        if let Some(id) = self.selected.clone() {
            self.load_versions(id, cx);
        }
    }

    fn load_outdated(&mut self, cx: &mut Context<Self>) {
        let Some(solution) = self.solution.clone() else {
            return;
        };
        let mut args = vec![
            "list".into(),
            solution.to_string_lossy().into_owned(),
            "package".into(),
            "--outdated".into(),
            "--format".into(),
            "json".into(),
        ];
        args.extend(source_args(self.source.as_deref()));
        if self.include_prerelease {
            args.push("--include-prerelease".into());
        }
        self.run_load(
            |this| &mut this.outdated,
            args,
            |output| {
                nuget::parse_json_output(output, nuget::parse_package_list)
                    .map(|list| (list.packages, list.problems))
            },
            cx,
        );
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        let query = self.search_editor.read(cx).text(cx).trim().to_string();
        let mut args = vec!["package".into(), "search".into()];
        if !query.is_empty() {
            args.push(query.clone());
        }
        self.search_query = Some(query);
        args.extend([
            "--take".into(),
            SEARCH_RESULT_COUNT.into(),
            "--format".into(),
            "json".into(),
            // For the descriptions.
            "--verbosity".into(),
            "detailed".into(),
        ]);
        args.extend(source_args(self.source.as_deref()));
        if self.include_prerelease {
            args.push("--prerelease".into());
        }
        self.run_load(
            |this| &mut this.search_results,
            args,
            |output| {
                nuget::parse_json_output(output, nuget::parse_search_results)
                    .map(|results| (results.packages, results.problems))
            },
            cx,
        );
    }

    fn load_versions(&mut self, id: String, cx: &mut Context<Self>) {
        let mut args = vec![
            "package".into(),
            "search".into(),
            id,
            "--exact-match".into(),
            "--format".into(),
            "json".into(),
            "--verbosity".into(),
            "detailed".into(),
        ];
        args.extend(source_args(self.version_source.as_deref()));
        if self.include_prerelease {
            args.push("--prerelease".into());
        }
        self.run_load(
            |this| &mut this.versions,
            args,
            |output| {
                nuget::parse_json_output(output, nuget::parse_search_results).map(|results| {
                    // The CLI lists versions oldest first.
                    let versions = results.packages.into_iter().rev().collect();
                    (versions, results.problems)
                })
            },
            cx,
        );
    }

    /// Runs `dotnet <args>` in the solution directory and stores what `parse` returns in `field`.
    fn run_load<T: 'static>(
        &mut self,
        field: fn(&mut Self) -> &mut Loaded<T>,
        args: Vec<String>,
        parse: ParseItems<T>,
        cx: &mut Context<Self>,
    ) {
        let Some(directory) = self.solution.as_deref().and_then(Path::parent) else {
            return;
        };
        let label = command_label(&args);
        let output = (self.run_dotnet)(&self.project, directory, args, cx);
        let timeout = cx.background_executor().timer(DOTNET_TIMEOUT);
        let loaded = field(self);
        loaded.loading = true;
        loaded.task = cx.spawn(async move |this, cx| {
            let result = with_timeout(output, timeout, &label)
                .await
                .and_then(|output| parse(&output));
            this.update(cx, |this, cx| {
                let loaded = field(this);
                loaded.loading = false;
                match result {
                    Ok((items, problems)) => {
                        loaded.items = items;
                        if !problems.is_empty() {
                            this.error = Some(problems.join("\n").into());
                        }
                    }
                    Err(error) => {
                        loaded.items.clear();
                        this.error = Some(format!("{error:#}").into());
                    }
                }
                this.data_changed(cx);
            })
            .log_err();
        });
        cx.notify();
    }

    /// Brings everything that derives from the loaded lists up to date.
    fn data_changed(&mut self, cx: &mut Context<Self>) {
        if self.version.is_none() {
            self.version = self
                .versions
                .items
                .first()
                .map(|package| package.version.clone());
        }
        self.update_rows(cx);
        self.load_restored_sources(cx);
        self.load_dependencies(cx);
    }

    fn update_rows(&mut self, cx: &mut Context<Self>) {
        let query = self.search_editor.read(cx).text(cx);
        self.rows = match self.tab {
            Tab::Installed => installed_rows(
                &self.installed.items,
                &self.outdated.items,
                self.scope.as_deref(),
                query.trim(),
            ),
            Tab::Discover => discover_rows(&self.search_results.items),
        };
        self.entries = list_entries(self.tab, &self.rows, self.updates_expanded);
        cx.notify();
    }

    /// Reads which source each installed package was restored from (`.nupkg.metadata`).
    fn load_restored_sources(&mut self, cx: &mut Context<Self>) {
        let Some(global_packages) = self.global_packages.items.first().cloned() else {
            return;
        };
        let packages: HashSet<(String, String)> = self
            .installed
            .items
            .iter()
            .map(|package| {
                (
                    package.id.to_lowercase(),
                    package.resolved_version.to_lowercase(),
                )
            })
            .filter(|key| !self.restored_sources.contains_key(key))
            .collect();
        if packages.is_empty() {
            return;
        }
        let fs = self.project.read(cx).fs().clone();
        self.restored_sources_task = cx.spawn(async move |this, cx| {
            let mut restored_sources = Vec::new();
            for (id, version) in packages {
                let metadata =
                    nuget::package_folder(&global_packages, &id, &version).join(".nupkg.metadata");
                // A package that is not restored yet has no metadata.
                let source = fs
                    .load(&metadata)
                    .await
                    .ok()
                    .and_then(|text| nuget::parse_restored_source(&text));
                restored_sources.push(((id, version), source));
            }
            this.update(cx, |this, cx| {
                this.restored_sources.extend(restored_sources);
                cx.notify();
            })
            .log_err();
        });
    }

    /// Reads the dependencies of the selected version from its restored `.nuspec`.
    fn load_dependencies(&mut self, cx: &mut Context<Self>) {
        let (Some(id), Some(version), Some(global_packages)) = (
            self.selected.clone(),
            self.version.clone(),
            self.global_packages.items.first().cloned(),
        ) else {
            return;
        };
        let key = Some((id.clone(), version.clone()));
        if key == self.dependencies_key {
            return;
        }
        self.dependencies_key = key;
        self.dependencies = None;
        let fs = self.project.read(cx).fs().clone();
        self.dependencies_task = cx.spawn(async move |this, cx| {
            let nuspec = nuget::package_folder(&global_packages, &id, &version)
                .join(format!("{}.nuspec", id.to_lowercase()));
            let dependencies = match fs.load(&nuspec).await {
                Ok(text) => nuget::parse_nuspec_dependencies(&text)
                    .map_err(|error| format!("{error:#}").into()),
                Err(_) => Err("Restore this version to see its dependencies".into()),
            };
            this.update(cx, |this, cx| {
                this.dependencies = Some(dependencies);
                cx.notify();
            })
            .log_err();
        });
    }

    /// The names of the sources the versions of `row` were restored from.
    fn row_sources(&self, row: &PackageRow) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for version in &row.versions {
            let key = (row.id.to_lowercase(), version.to_lowercase());
            let Some(Some(url)) = self.restored_sources.get(&key) else {
                continue;
            };
            let name = self
                .sources
                .items
                .iter()
                .find(|source| &source.url == url)
                .map_or_else(|| url.clone(), |source| source.name.clone());
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    fn installed_version(&self, project: &Path, id: &str) -> Option<&str> {
        self.installed
            .items
            .iter()
            .find(|package| package.project == project && package.id.eq_ignore_ascii_case(id))
            .map(|package| package.resolved_version.as_str())
    }

    fn query_changed(&mut self, cx: &mut Context<Self>) {
        if self.tab != Tab::Discover {
            self.update_rows(cx);
            return;
        }
        self.search_results.task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEARCH_DEBOUNCE).await;
            this.update(cx, |this, cx| this.search(cx)).log_err();
        });
    }

    fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.selected = None;
        if tab == Tab::Discover
            && self.search_query.as_deref() != Some(self.search_editor.read(cx).text(cx).trim())
        {
            self.search(cx);
        }
        self.update_rows(cx);
    }

    fn set_scope(&mut self, scope: Option<PathBuf>, cx: &mut Context<Self>) {
        self.scope = scope;
        self.update_rows(cx);
    }

    fn set_include_prerelease(&mut self, include_prerelease: bool, cx: &mut Context<Self>) {
        self.include_prerelease = include_prerelease;
        self.load_outdated(cx);
        if self.tab == Tab::Discover {
            self.search(cx);
        }
        if let Some(id) = self.selected.clone() {
            self.load_versions(id, cx);
        }
    }

    fn set_source(&mut self, source: Option<String>, cx: &mut Context<Self>) {
        self.source = source;
        self.load_outdated(cx);
        if self.tab == Tab::Discover {
            self.search(cx);
        }
    }

    fn set_version_source(&mut self, source: Option<String>, cx: &mut Context<Self>) {
        self.version_source = source;
        if let Some(id) = self.selected.clone() {
            self.load_versions(id, cx);
        }
    }

    fn set_version(&mut self, version: String, cx: &mut Context<Self>) {
        self.version = Some(version);
        self.load_dependencies(cx);
        cx.notify();
    }

    fn select(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(row) = self.rows.iter().find(|row| row.id == id) else {
            return;
        };
        self.version = row
            .latest_version
            .clone()
            .or_else(|| row.versions.last().cloned());
        self.versions.items.clear();
        self.selected = Some(id.clone());
        self.load_versions(id, cx);
        self.load_dependencies(cx);
        cx.notify();
    }

    fn toggle_update_checked(&mut self, id: String, cx: &mut Context<Self>) {
        if !self.checked_updates.remove(&id) {
            self.checked_updates.insert(id);
        }
        cx.notify();
    }

    fn set_all_updates_checked(&mut self, checked: bool, cx: &mut Context<Self>) {
        self.checked_updates = if checked {
            self.rows
                .iter()
                .filter(|row| row.latest_version.is_some())
                .map(|row| row.id.clone())
                .collect()
        } else {
            HashSet::new()
        };
        cx.notify();
    }

    fn update_checked(&mut self, cx: &mut Context<Self>) {
        let changes = update_changes(&self.rows, &self.checked_updates);
        self.checked_updates.clear();
        self.apply_changes(changes, cx);
    }

    /// The change that `action` makes to the selected package.
    fn selected_change(&self, action: ProjectAction) -> Option<PackageChange> {
        let id = self.selected.clone()?;
        Some(match action {
            ProjectAction::Install | ProjectAction::Update => PackageChange::Install {
                id,
                version: self.version.clone()?,
            },
            ProjectAction::Remove => PackageChange::Remove { id },
        })
    }

    fn project_action(&mut self, action: ProjectAction, project: PathBuf, cx: &mut Context<Self>) {
        if let Some(change) = self.selected_change(action) {
            self.apply_changes(vec![(change, vec![project])], cx);
        }
    }

    /// Installs the selected version in every project of the solution, moves the projects that
    /// reference the package to it, or removes the package from them.
    fn all_projects_action(&mut self, action: ProjectAction, cx: &mut Context<Self>) {
        let Some(change) = self.selected_change(action) else {
            return;
        };
        let (PackageChange::Install { id, .. } | PackageChange::Remove { id }) = &change;
        let projects = self
            .store
            .read(cx)
            .project_files()
            .filter(|project| match action {
                ProjectAction::Install => true,
                ProjectAction::Update => {
                    references_package(project, id)
                        && self.installed_version(&project.path, id) != self.version.as_deref()
                }
                ProjectAction::Remove => references_package(project, id),
            })
            .map(|project| project.path.clone())
            .collect();
        self.apply_changes(vec![(change, projects)], cx);
    }

    fn apply_changes(
        &mut self,
        changes: Vec<(PackageChange, Vec<PathBuf>)>,
        cx: &mut Context<Self>,
    ) {
        let Some(solution) = self.solution.clone() else {
            return;
        };
        let Some(directory) = solution.parent().map(Path::to_path_buf) else {
            return;
        };
        let store = self.store.read(cx);
        let changes: Vec<(PackageChange, Vec<&ProjectFile>)> = changes
            .into_iter()
            .map(|(change, paths)| {
                let projects = store
                    .project_files()
                    .filter(|project| paths.contains(&project.path))
                    .filter(|project| match &change {
                        PackageChange::Install { .. } => true,
                        PackageChange::Remove { id } => references_package(project, id),
                    })
                    .collect();
                (change, projects)
            })
            .collect();
        let commands = nuget::change_commands(&changes, &solution);
        if commands.is_empty() {
            return;
        }
        self.error = None;
        self.running = commands.first().map(|args| command_label(args).into());
        self.change_task = cx.spawn(async move |this, cx| {
            let result = Self::run_commands(&this, &directory, commands, cx).await;
            this.update(cx, |this, cx| {
                this.running = None;
                if let Err(error) = result {
                    this.error = Some(format!("{error:#}").into());
                }
                this.reload(cx);
            })
            .log_err();
        });
        cx.notify();
    }

    async fn run_commands(
        this: &WeakEntity<Self>,
        directory: &Path,
        commands: Vec<Vec<String>>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let total = commands.len();
        for (index, args) in commands.into_iter().enumerate() {
            let label = command_label(&args);
            let (output, timeout) = this.update(cx, |this, cx| {
                this.running = Some(format!("{label} ({}/{total})", index + 1).into());
                cx.notify();
                (
                    (this.run_dotnet)(&this.project, directory, args, cx),
                    cx.background_executor().timer(DOTNET_TIMEOUT),
                )
            })?;
            let output = with_timeout(output, timeout, &label).await?;
            anyhow::ensure!(
                output.success,
                "`{label}` failed:\n{}",
                nuget::failure_message(&output)
            );
        }
        Ok(())
    }

    fn refresh(&mut self, _: &Refresh, _: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        self.reload(cx);
    }

    fn scope_label(&self, cx: &App) -> String {
        self.scope
            .as_deref()
            .and_then(|scope| self.store.read(cx).project_file(scope))
            .map_or_else(|| "Solution".to_string(), |project| project.name.clone())
    }

    fn render_filters(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let installed_count = installed_rows(
            &self.installed.items,
            &self.outdated.items,
            self.scope.as_deref(),
            "",
        )
        .len();
        let scope_menu = self.render_scope_menu(window, cx);
        let feed_menu = self.render_source_menu(
            "nuget-feed",
            "All enabled feeds",
            self.source.clone(),
            Self::set_source,
            window,
            cx,
        );
        let tab_button = |id: &'static str, label: String, tab: Tab| {
            Button::new(id, label)
                .label_size(LabelSize::Small)
                .toggle_state(self.tab == tab)
                .on_click(cx.listener(move |this, _, _, cx| this.set_tab(tab, cx)))
        };
        v_flex()
            .w_full()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .px_2()
                    .pt_1()
                    .gap_1()
                    .child(div().flex_1().min_w_0().child(self.search_editor.clone()))
                    .child(scope_menu)
                    .child(feed_menu)
                    .child(
                        Checkbox::new("nuget-prerelease", self.include_prerelease.into())
                            .label("Prerelease")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                                this.set_include_prerelease(state.selected(), cx)
                            })),
                    )
                    .child(
                        IconButton::new("nuget-refresh", IconName::RotateCw)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::for_action_title("Refresh", &Refresh))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh(&Refresh, window, cx)
                            })),
                    ),
            )
            .child(
                h_flex()
                    .px_1()
                    .py_0p5()
                    .gap_0p5()
                    .child(tab_button(
                        "nuget-installed-tab",
                        format!("Installed ({installed_count})"),
                        Tab::Installed,
                    ))
                    .child(tab_button(
                        "nuget-discover-tab",
                        "Discover".into(),
                        Tab::Discover,
                    )),
            )
    }

    fn render_scope_menu(&self, window: &mut Window, cx: &mut Context<Self>) -> DropdownMenu {
        let projects: Vec<(PathBuf, String)> = self
            .store
            .read(cx)
            .project_files()
            .map(|project| (project.path.clone(), project.name.clone()))
            .collect();
        let selected = self.scope.clone();
        let panel = cx.entity().downgrade();
        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            let entries = std::iter::once((None, "Solution".to_string()))
                .chain(projects.into_iter().map(|(path, name)| (Some(path), name)));
            for (path, name) in entries {
                let panel = panel.clone();
                menu = menu.toggleable_entry(
                    name,
                    path == selected,
                    IconPosition::Start,
                    None,
                    move |_, cx| {
                        panel
                            .update(cx, |panel, cx| panel.set_scope(path.clone(), cx))
                            .log_err();
                    },
                );
            }
            menu
        });
        DropdownMenu::new("nuget-scope", self.scope_label(cx), menu)
            .style(DropdownStyle::Subtle)
            .trigger_size(ButtonSize::Compact)
    }

    fn render_source_menu(
        &self,
        id: &'static str,
        all_label: &'static str,
        selected: Option<String>,
        set_source: SetSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DropdownMenu {
        let label = selected
            .as_ref()
            .and_then(|url| self.sources.items.iter().find(|source| &source.url == url))
            .map_or_else(|| all_label.to_string(), |source| source.name.clone());
        let sources: Vec<PackageSource> = self
            .sources
            .items
            .iter()
            .filter(|source| source.enabled)
            .cloned()
            .collect();
        let panel = cx.entity().downgrade();
        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            let entries = std::iter::once((None, all_label.to_string())).chain(
                sources
                    .into_iter()
                    .map(|source| (Some(source.url), source.name)),
            );
            for (url, name) in entries {
                let panel = panel.clone();
                menu = menu.toggleable_entry(
                    name,
                    url == selected,
                    IconPosition::Start,
                    None,
                    move |_, cx| {
                        panel
                            .update(cx, |panel, cx| set_source(panel, url.clone(), cx))
                            .log_err();
                    },
                );
            }
            menu
        });
        DropdownMenu::new(id, label, menu)
            .style(DropdownStyle::Subtle)
            .trigger_size(ButtonSize::Compact)
    }

    fn render_entry(&self, entry: ListEntry, cx: &Context<Self>) -> AnyElement {
        match entry {
            ListEntry::UpdatesHeader(count) => self.render_updates_header(count, cx),
            ListEntry::Package { row, update } => match self.rows.get(row) {
                Some(row) => self.render_row(row, update, cx),
                None => div().into_any_element(),
            },
        }
    }

    fn render_updates_header(&self, count: usize, cx: &Context<Self>) -> AnyElement {
        let update_ids: Vec<&String> = self
            .rows
            .iter()
            .filter(|row| row.latest_version.is_some())
            .map(|row| &row.id)
            .collect();
        let checked_count = update_ids
            .iter()
            .filter(|id| self.checked_updates.contains(**id))
            .count();
        let state = if checked_count == 0 {
            ToggleState::Unselected
        } else if checked_count == update_ids.len() {
            ToggleState::Selected
        } else {
            ToggleState::Indeterminate
        };
        ListItem::new("nuget-updates-header")
            .spacing(ListItemSpacing::Sparse)
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        Disclosure::new("nuget-updates-disclosure", self.updates_expanded)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.updates_expanded = !this.updates_expanded;
                                this.update_rows(cx);
                            })),
                    )
                    .child(
                        Checkbox::new("nuget-check-all-updates", state).on_click(cx.listener(
                            |this, state: &ToggleState, _, cx| {
                                this.set_all_updates_checked(state.selected(), cx)
                            },
                        )),
                    )
                    .child(
                        Label::new(format!(
                            "Packages to Update in {}: {count}",
                            self.scope_label(cx)
                        ))
                        .size(LabelSize::Small),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("nuget-update-checked", "Update")
                            .label_size(LabelSize::Small)
                            .style(ButtonStyle::Filled)
                            .disabled(self.running.is_some() || checked_count == 0)
                            .on_click(cx.listener(|this, _, _, cx| this.update_checked(cx))),
                    ),
            )
            .into_any_element()
    }

    fn render_row(&self, row: &PackageRow, update: bool, cx: &Context<Self>) -> AnyElement {
        let installed_versions: Vec<&str> = match self.tab {
            Tab::Installed => row.versions.iter().map(String::as_str).collect(),
            Tab::Discover => self
                .installed
                .items
                .iter()
                .filter(|package| {
                    package.id.eq_ignore_ascii_case(&row.id)
                        && self
                            .scope
                            .as_deref()
                            .is_none_or(|scope| package.project == scope)
                })
                .map(|package| package.resolved_version.as_str())
                .collect(),
        };
        let mut detail: Vec<String> = Vec::new();
        if !installed_versions.is_empty() {
            let mut unique: Vec<&str> = Vec::new();
            for version in installed_versions {
                if !unique.contains(&version) {
                    unique.push(version);
                }
            }
            detail.push(unique.join(";"));
        }
        let sources = match &row.source {
            Some(source) => vec![source.clone()],
            None => self.row_sources(row),
        };
        if !sources.is_empty() {
            detail.push(sources.join(" "));
        }
        let latest = match self.tab {
            Tab::Installed if !update => None,
            _ => row.latest_version.clone(),
        };
        let id = row.id.clone();
        let checked_id = row.id.clone();
        ListItem::new(SharedString::from(format!("nuget-package-{}", row.id)))
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(self.selected.as_ref() == Some(&row.id))
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .min_w_0()
                            .when(update, |this| {
                                this.child(
                                    Checkbox::new(
                                        SharedString::from(format!("nuget-check-{}", row.id)),
                                        self.checked_updates.contains(&row.id).into(),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.toggle_update_checked(checked_id.clone(), cx)
                                        },
                                    )),
                                )
                            })
                            .child(
                                Icon::new(IconName::Box)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(Label::new(row.id.clone()).truncate())
                            .when(!detail.is_empty(), |this| {
                                this.child(
                                    Label::new(format!("• {}", detail.join(" • ")))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate(),
                                )
                            }),
                    )
                    .children(latest.map(|version| {
                        let color = version_color(&version);
                        Label::new(version).size(LabelSize::Small).color(color)
                    })),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.select(id.clone(), cx)))
            .into_any_element()
    }

    fn render_list(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let loading = match self.tab {
            Tab::Installed => self.installed.loading,
            Tab::Discover => self.search_results.loading,
        };
        if self.entries.is_empty() {
            let message = if loading {
                "Loading…"
            } else {
                match self.tab {
                    Tab::Installed => "No packages installed",
                    Tab::Discover => "No packages found",
                }
            };
            return v_flex()
                .flex_1()
                .size_full()
                .items_center()
                .justify_center()
                .child(Label::new(message).color(Color::Muted))
                .into_any_element();
        }
        v_flex()
            .flex_1()
            .size_full()
            .child(
                uniform_list(
                    "nuget-packages",
                    self.entries.len(),
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        this.entries
                            .get(range)
                            .unwrap_or_default()
                            .iter()
                            .map(|entry| this.render_entry(*entry, cx))
                            .collect()
                    }),
                )
                .track_scroll(&self.scroll_handle)
                .size_full(),
            )
            .vertical_scrollbar_for(&self.scroll_handle, window, cx)
            .into_any_element()
    }

    fn render_section(
        &self,
        id: &'static str,
        title: &'static str,
        expanded: bool,
        toggle: fn(&mut Self),
        cx: &Context<Self>,
    ) -> impl IntoElement {
        h_flex()
            .id(id)
            .gap_1()
            .cursor_pointer()
            .child(Disclosure::new(id, expanded))
            .child(Label::new(title).size(LabelSize::Small))
            .on_click(cx.listener(move |this, _, _, cx| {
                toggle(this);
                cx.notify();
            }))
    }

    fn render_details(
        &self,
        row: &PackageRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_running = self.running.is_some();
        let has_version = self.version.is_some();
        let description = self
            .versions
            .items
            .iter()
            .find(|package| Some(&package.version) == self.version.as_ref())
            .and_then(|package| package.description.clone())
            .or_else(|| row.description.clone());
        let projects: Vec<(PathBuf, String, bool, Option<String>)> = self
            .store
            .read(cx)
            .project_files()
            .map(|project| {
                (
                    project.path.clone(),
                    project.name.clone(),
                    references_package(project, &row.id),
                    self.installed_version(&project.path, &row.id)
                        .map(str::to_string),
                )
            })
            .collect();
        let version_menu = self.render_version_menu(window, cx);
        let feed_menu = self.render_source_menu(
            "nuget-version-feed",
            "All feeds",
            self.version_source.clone(),
            Self::set_version_source,
            window,
            cx,
        );
        let all_projects_button = |id: &'static str,
                                   icon: IconName,
                                   tooltip: &'static str,
                                   action: ProjectAction| {
            IconButton::new(id, icon)
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text(tooltip))
                .disabled(is_running || (action != ProjectAction::Remove && !has_version))
                .on_click(cx.listener(move |this, _, _, cx| this.all_projects_action(action, cx)))
        };
        v_flex()
            .id("nuget-details")
            .size_full()
            .p_2()
            .gap_2()
            .overflow_y_scroll()
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(IconName::Box).color(Color::Muted))
                    .child(Headline::new(row.id.clone()).size(HeadlineSize::XSmall)),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(Label::new("Version").size(LabelSize::Small))
                    .child(version_menu)
                    .child(feed_menu)
                    .child(div().flex_1())
                    .child(all_projects_button(
                        "nuget-install-all",
                        IconName::Plus,
                        "Install in All Projects",
                        ProjectAction::Install,
                    ))
                    .child(all_projects_button(
                        "nuget-update-all",
                        IconName::ArrowUp,
                        "Update in All Projects",
                        ProjectAction::Update,
                    ))
                    .child(all_projects_button(
                        "nuget-remove-all",
                        IconName::Trash,
                        "Remove from All Projects",
                        ProjectAction::Remove,
                    )),
            )
            .child(self.render_section(
                "nuget-info",
                "Info",
                self.info_expanded,
                |this| this.info_expanded = !this.info_expanded,
                cx,
            ))
            .when(self.info_expanded, |this| {
                this.child(
                    div().pl_5().child(
                        Label::new(description.unwrap_or_else(|| "No description".to_string()))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
            })
            .child(self.render_section(
                "nuget-dependencies",
                "Frameworks and Dependencies",
                self.dependencies_expanded,
                |this| this.dependencies_expanded = !this.dependencies_expanded,
                cx,
            ))
            .when(self.dependencies_expanded, |this| {
                this.child(self.render_dependencies())
            })
            .child(
                Label::new("Projects")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .children(projects.into_iter().enumerate().map(
                |(index, (path, name, references, installed_version))| {
                    self.render_project(index, path, name, references, installed_version, cx)
                },
            ))
    }

    fn render_dependencies(&self) -> impl IntoElement {
        let content = match &self.dependencies {
            None => Label::new("Loading…")
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element(),
            Some(Err(message)) => Label::new(message.clone())
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element(),
            Some(Ok(groups)) if groups.is_empty() => Label::new("No dependencies")
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element(),
            Some(Ok(groups)) => v_flex()
                .gap_1()
                .children(groups.iter().map(|group| {
                    v_flex()
                        .child(
                            Label::new(
                                group
                                    .target_framework
                                    .clone()
                                    .unwrap_or_else(|| "Any framework".to_string()),
                            )
                            .size(LabelSize::Small),
                        )
                        .when(group.dependencies.is_empty(), |this| {
                            this.child(
                                Label::new("No dependencies")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        })
                        .children(group.dependencies.iter().map(|dependency| {
                            Label::new(match &dependency.version {
                                Some(version) => format!("{} ({version})", dependency.id),
                                None => dependency.id.clone(),
                            })
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                        }))
                }))
                .into_any_element(),
        };
        div().pl_5().child(content)
    }

    fn render_project(
        &self,
        index: usize,
        path: PathBuf,
        name: String,
        references: bool,
        installed_version: Option<String>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let is_running = self.running.is_some();
        let is_selected_version = installed_version.is_some() && installed_version == self.version;
        let button =
            |id: &'static str, icon: IconName, tooltip: &'static str, action: ProjectAction| {
                let path = path.clone();
                IconButton::new((id, index), icon)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text(tooltip))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.project_action(action, path.clone(), cx)
                    }))
            };
        h_flex()
            .gap_2()
            .child(
                Icon::new(IconName::FileCode)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(Label::new(name).size(LabelSize::Small))
            .children(installed_version.map(|version| {
                Label::new(version)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
            }))
            .child(div().flex_1())
            .map(|this| {
                if references {
                    this.child(
                        button(
                            "nuget-project-update",
                            IconName::ArrowUp,
                            "Update to the Selected Version",
                            ProjectAction::Update,
                        )
                        .disabled(is_running || self.version.is_none() || is_selected_version),
                    )
                    .child(
                        button(
                            "nuget-project-remove",
                            IconName::Trash,
                            "Remove",
                            ProjectAction::Remove,
                        )
                        .disabled(is_running),
                    )
                } else {
                    this.child(
                        button(
                            "nuget-project-install",
                            IconName::Plus,
                            "Install the Selected Version",
                            ProjectAction::Install,
                        )
                        .disabled(is_running || self.version.is_none()),
                    )
                }
            })
    }

    fn render_version_menu(&self, window: &mut Window, cx: &mut Context<Self>) -> DropdownMenu {
        let label = self.version.clone().unwrap_or_else(|| "—".to_string());
        let versions: Vec<String> = self
            .versions
            .items
            .iter()
            .map(|package| package.version.clone())
            .collect();
        let selected = self.version.clone();
        let panel = cx.entity().downgrade();
        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            for version in versions {
                let panel = panel.clone();
                let is_selected = selected.as_ref() == Some(&version);
                menu = menu.toggleable_entry(
                    version.clone(),
                    is_selected,
                    IconPosition::Start,
                    None,
                    move |_, cx| {
                        panel
                            .update(cx, |panel, cx| panel.set_version(version.clone(), cx))
                            .log_err();
                    },
                );
            }
            menu
        });
        DropdownMenu::new("nuget-version", label, menu)
            .style(DropdownStyle::Outlined)
            .trigger_size(ButtonSize::Compact)
            .disabled(self.versions.items.is_empty())
    }

    fn render_status(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (message, color) = match (&self.running, &self.error) {
            (Some(running), _) => (running.clone(), Color::Muted),
            (None, Some(error)) => (error.clone(), Color::Error),
            (None, None) => return None,
        };
        Some(
            h_flex()
                .w_full()
                .px_2()
                .py_1()
                .gap_2()
                .items_start()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Label::new(message).size(LabelSize::Small).color(color)),
                )
                .when(self.running.is_none(), |this| {
                    this.child(
                        IconButton::new("nuget-dismiss-error", IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Dismiss"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.error = None;
                                cx.notify();
                            })),
                    )
                }),
        )
    }
}

fn source_args(source: Option<&str>) -> Vec<String> {
    source
        .iter()
        .flat_map(|source| ["--source".to_string(), source.to_string()])
        .collect()
}

impl Focusable for NuGetPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for NuGetPanel {}

impl Panel for NuGetPanel {
    fn persistent_name() -> &'static str {
        "NuGet"
    }

    fn panel_key() -> &'static str {
        NUGET_PANEL_KEY
    }

    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        NuGetPanelSettings::get_global(cx).dock
    }

    fn position_is_valid(&self, _: DockPosition) -> bool {
        true
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        let fs = self.project.read(cx).fs().clone();
        settings::update_settings_file(fs, cx, move |settings, _| {
            settings.nuget_panel.get_or_insert_default().dock = Some(position.into());
        });
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        let settings = NuGetPanelSettings::get_global(cx);
        match self.position(window, cx) {
            DockPosition::Bottom => settings.default_height,
            DockPosition::Left | DockPosition::Right => settings.default_width,
        }
    }

    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        (NuGetPanelSettings::get_global(cx).button && self.store.read(cx).solution().is_some())
            .then_some(IconName::Box)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("NuGet")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn set_active(&mut self, active: bool, _: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        // Listing updates and searching query the package sources, so nothing runs until the panel is shown.
        if active && self.stale {
            self.reload(cx);
        }
    }

    fn activation_priority(&self) -> u32 {
        8
    }
}

impl Render for NuGetPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selected_row = self
            .selected
            .as_ref()
            .and_then(|id| self.rows.iter().find(|row| &row.id == id))
            .cloned();
        // Like Rider: the list and the details side by side in a wide dock, one above the other otherwise.
        let side_by_side = NuGetPanelSettings::get_global(cx).dock == DockPosition::Bottom;
        let border_color = cx.theme().colors().border_variant;
        v_flex()
            .id("nuget-panel")
            .key_context(NUGET_PANEL_KEY)
            .track_focus(&self.focus_handle)
            .size_full()
            .on_action(cx.listener(Self::refresh))
            .map(|this| {
                if self.solution.is_none() {
                    return this.child(
                        v_flex().size_full().items_center().justify_center().child(
                            Label::new("No .sln or .slnx file found at the project root")
                                .color(Color::Muted),
                        ),
                    );
                }
                let details = match selected_row {
                    Some(row) => Some(self.render_details(&row, window, cx).into_any_element()),
                    None if side_by_side => Some(
                        v_flex()
                            .size_full()
                            .items_center()
                            .justify_center()
                            .child(
                                Label::new("Select a package to see its details")
                                    .color(Color::Muted),
                            )
                            .into_any_element(),
                    ),
                    None => None,
                };
                this.child(
                    div()
                        .flex()
                        .map(|this| {
                            if side_by_side {
                                this.flex_row()
                            } else {
                                this.flex_col()
                            }
                        })
                        .flex_1()
                        .min_h_0()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .min_h_0()
                                .child(self.render_filters(window, cx))
                                .child(self.render_list(window, cx)),
                        )
                        .when_some(details, |this, details| {
                            this.child(
                                div()
                                    .border_color(border_color)
                                    .map(|this| {
                                        if side_by_side {
                                            this.flex_1().min_w_0().border_l_1()
                                        } else {
                                            this.flex_none().max_h(px(300.)).border_t_1()
                                        }
                                    })
                                    .child(details),
                            )
                        }),
                )
                .children(self.render_status(cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::{TestAppContext, VisualTestContext};
    use serde_json::json;
    use std::cell::RefCell;
    use util::path;
    use workspace::{AppState, MultiWorkspace};

    type Commands = Rc<RefCell<Vec<Vec<String>>>>;

    const API: &str = path!("/repo/src/Api/Api.csproj");
    const WORKER: &str = path!("/repo/src/Worker/Worker.csproj");
    const SOLUTION: &str = path!("/repo/App.slnx");

    /// Answers like `dotnet` does for the fixture solution.
    fn fixture_output(args: &[String]) -> DotnetOutput {
        let has = |arg: &str| args.iter().any(|candidate| candidate == arg);
        let stdout = match (
            args.first().map(String::as_str),
            args.get(1).map(String::as_str),
        ) {
            (Some("list"), _) if has("--outdated") => {
                include_str!("../test_data/nuget/solution_list_outdated.json")
            }
            (Some("list"), _) => include_str!("../test_data/nuget/solution_list.json"),
            (Some("nuget"), Some("locals")) => "global-packages: /nuget/packages/\n",
            (Some("nuget"), _) => include_str!("../test_data/nuget/sources.txt"),
            (Some("package"), _) if has("--exact-match") => {
                include_str!("../test_data/nuget/search_exact.json")
            }
            (Some("package"), _) => include_str!("../test_data/nuget/search.json"),
            _ => "",
        };
        DotnetOutput {
            success: true,
            stdout: stdout.to_string(),
            stderr: String::new(),
        }
    }

    async fn init_panel(
        cx: &mut TestAppContext,
        respond: fn(&[String]) -> Option<DotnetOutput>,
    ) -> (Entity<NuGetPanel>, Commands, &mut VisualTestContext) {
        cx.update(|cx| {
            AppState::test(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/repo"),
            json!({
                "App.slnx": r#"<Solution>
  <Project Path="src/Api/Api.csproj" />
  <Project Path="src/Worker/Worker.csproj" />
</Solution>"#,
                "src": {
                    "Api": { "Api.csproj": r#"<Project><ItemGroup>
  <PackageReference Include="Newtonsoft.Json" Version="12.0.1" />
  <PackageReference Include="Serilog" Version="3.1.1" />
</ItemGroup></Project>"# },
                    "Worker": { "Worker.csproj": r#"<Project><ItemGroup>
  <PackageReference Include="Dapper" Version="2.1.35" />
  <PackageReference Include="Serilog" Version="4.0.0" />
</ItemGroup></Project>"# },
                },
            }),
        )
        .await;
        fs.insert_tree(
            path!("/nuget/packages"),
            json!({
                "newtonsoft.json": { "12.0.1": {
                    ".nupkg.metadata": include_str!("../test_data/nuget/nupkg.metadata"),
                } },
                "serilog": { "4.3.0": {
                    "serilog.nuspec": include_str!("../test_data/nuget/package.nuspec"),
                } },
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let commands = Commands::default();
        let panel = multi_workspace.update_in(cx, |_, window, cx| {
            let commands = commands.clone();
            cx.new(|cx| {
                let mut panel = NuGetPanel::new(project, window, cx);
                panel.run_dotnet = Rc::new(move |_, _, args, cx| {
                    let output = respond(&args);
                    commands.borrow_mut().push(args);
                    match output {
                        Some(output) => Task::ready(Ok(output)),
                        None => cx.background_executor().spawn(futures::future::pending()),
                    }
                });
                panel
            })
        });
        cx.run_until_parked();
        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        (panel, commands, cx)
    }

    fn args(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    fn row_ids(panel: &Entity<NuGetPanel>, cx: &mut VisualTestContext) -> Vec<String> {
        panel.read_with(cx, |panel, _| {
            panel.rows.iter().map(|row| row.id.clone()).collect()
        })
    }

    fn installed(id: &str, project: &str, version: &str, latest: Option<&str>) -> InstalledPackage {
        InstalledPackage {
            id: id.to_string(),
            project: PathBuf::from(project),
            requested_version: Some(version.to_string()),
            resolved_version: version.to_string(),
            latest_version: latest.map(str::to_string),
        }
    }

    fn fixture_rows(scope: Option<&str>) -> Vec<PackageRow> {
        let installed =
            nuget::parse_package_list(include_str!("../test_data/nuget/solution_list.json"))
                .unwrap()
                .packages;
        let outdated = nuget::parse_package_list(include_str!(
            "../test_data/nuget/solution_list_outdated.json"
        ))
        .unwrap()
        .packages;
        installed_rows(&installed, &outdated, scope.map(Path::new), "")
    }

    #[test]
    fn test_installed_rows_of_the_solution_and_of_one_project() {
        let row =
            |id: &str, versions: &[&str], latest: Option<&str>, projects: &[&str]| PackageRow {
                id: id.to_string(),
                versions: versions.iter().map(|version| version.to_string()).collect(),
                latest_version: latest.map(str::to_string),
                projects: projects.iter().map(PathBuf::from).collect(),
                source: None,
                description: None,
            };
        assert_eq!(
            fixture_rows(None),
            vec![
                row("Dapper", &["2.1.35"], None, &[WORKER]),
                row("Newtonsoft.Json", &["12.0.1"], Some("13.0.4"), &[API]),
                row(
                    "Serilog",
                    &["3.1.1", "4.0.0"],
                    Some("4.3.0"),
                    &[API, WORKER]
                ),
            ]
        );
        assert_eq!(
            fixture_rows(Some(WORKER)),
            vec![
                row("Dapper", &["2.1.35"], None, &[WORKER]),
                row("Serilog", &["4.0.0"], Some("4.3.0"), &[WORKER]),
            ]
        );

        let serilog = [installed("Serilog", API, "3.1.1", None)];
        let rows = installed_rows(&serilog, &serilog, None, "seri");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].latest_version, None);
        assert!(installed_rows(&serilog, &[], None, "json").is_empty());
    }

    #[test]
    fn test_updates_come_first_under_a_header() {
        let rows = fixture_rows(None);
        assert_eq!(
            list_entries(Tab::Installed, &rows, true),
            [
                ListEntry::UpdatesHeader(2),
                ListEntry::Package {
                    row: 1,
                    update: true
                },
                ListEntry::Package {
                    row: 2,
                    update: true
                },
                ListEntry::Package {
                    row: 0,
                    update: false
                },
            ]
        );
        assert_eq!(
            list_entries(Tab::Installed, &rows, false),
            [
                ListEntry::UpdatesHeader(2),
                ListEntry::Package {
                    row: 0,
                    update: false
                },
            ]
        );
        assert_eq!(
            list_entries(Tab::Installed, &fixture_rows(Some(WORKER))[..1], true),
            [ListEntry::Package {
                row: 0,
                update: false
            }]
        );
        assert_eq!(
            list_entries(Tab::Discover, &rows, true),
            [0, 1, 2].map(|row| ListEntry::Package { row, update: false })
        );
    }

    #[test]
    fn test_update_changes_for_checked_packages() {
        let rows = fixture_rows(None);
        let checked = HashSet::from_iter(["Serilog".to_string(), "Dapper".to_string()]);
        assert_eq!(
            update_changes(&rows, &checked),
            vec![(
                PackageChange::Install {
                    id: "Serilog".to_string(),
                    version: "4.3.0".to_string(),
                },
                vec![PathBuf::from(API), PathBuf::from(WORKER)],
            )]
        );
        assert_eq!(update_changes(&rows, &HashSet::new()), Vec::new());
    }

    #[test]
    fn test_discover_rows_keep_first_source() {
        let result = |id: &str, version: &str, source: &str| SearchPackage {
            id: id.to_string(),
            version: version.to_string(),
            source: source.to_string(),
            total_downloads: None,
            owners: None,
            description: None,
        };
        let rows = discover_rows(&[
            result("Newtonsoft.Json", "13.0.4", "nuget.org"),
            result("Newtonsoft.Json", "13.0.3", "mirror"),
            result("Serilog", "4.0.0", "mirror"),
        ]);
        assert_eq!(
            rows.iter()
                .map(|row| (
                    row.id.as_str(),
                    row.latest_version.as_deref(),
                    row.source.as_deref()
                ))
                .collect::<Vec<_>>(),
            [
                ("Newtonsoft.Json", Some("13.0.4"), Some("nuget.org")),
                ("Serilog", Some("4.0.0"), Some("mirror")),
            ]
        );
    }

    #[test]
    fn test_command_label_shortens_paths() {
        let args = [
            "add",
            "/repo/src/Api/Api.csproj",
            "package",
            "Serilog",
            "--version",
            "4.0.0",
        ]
        .map(String::from);
        assert_eq!(
            command_label(&args),
            "dotnet add Api.csproj package Serilog --version 4.0.0"
        );
    }

    #[gpui::test]
    async fn test_panel_loads_packages_when_shown(cx: &mut TestAppContext) {
        let (panel, commands, cx) = init_panel(cx, |args| Some(fixture_output(args))).await;
        assert_eq!(
            *commands.borrow(),
            vec![
                args(&["list", SOLUTION, "package", "--format", "json"]),
                args(&["nuget", "list", "source"]),
                args(&["nuget", "locals", "global-packages", "--list"]),
                args(&[
                    "list",
                    SOLUTION,
                    "package",
                    "--outdated",
                    "--format",
                    "json"
                ]),
            ]
        );
        assert_eq!(
            row_ids(&panel, cx),
            ["Dapper", "Newtonsoft.Json", "Serilog"]
        );
        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.entries.first(), Some(&ListEntry::UpdatesHeader(2)));
            let newtonsoft = &panel.rows[1];
            assert_eq!(panel.row_sources(newtonsoft), ["nuget.org"]);
        });
    }

    #[gpui::test]
    async fn test_scope_shows_only_the_project_packages(cx: &mut TestAppContext) {
        let (panel, commands, cx) = init_panel(cx, |args| Some(fixture_output(args))).await;
        commands.borrow_mut().clear();
        panel.update(cx, |panel, cx| {
            panel.set_scope(Some(PathBuf::from(WORKER)), cx)
        });
        assert_eq!(row_ids(&panel, cx), ["Dapper", "Serilog"]);
        panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.scope_label(cx), "Worker");
            assert_eq!(
                panel.entries,
                [
                    ListEntry::UpdatesHeader(1),
                    ListEntry::Package {
                        row: 1,
                        update: true
                    },
                    ListEntry::Package {
                        row: 0,
                        update: false
                    },
                ]
            );
        });
        assert_eq!(*commands.borrow(), Vec::<Vec<String>>::new());

        panel.update(cx, |panel, cx| panel.set_scope(None, cx));
        assert_eq!(
            row_ids(&panel, cx),
            ["Dapper", "Newtonsoft.Json", "Serilog"]
        );
    }

    #[gpui::test]
    async fn test_update_checked_packages(cx: &mut TestAppContext) {
        let (panel, commands, cx) = init_panel(cx, |args| Some(fixture_output(args))).await;
        commands.borrow_mut().clear();
        panel.update(cx, |panel, cx| {
            panel.set_all_updates_checked(true, cx);
            panel.update_checked(cx);
        });
        cx.run_until_parked();
        assert_eq!(
            commands.borrow().get(..5),
            Some(
                &[
                    args(&[
                        "add",
                        API,
                        "package",
                        "Newtonsoft.Json",
                        "--version",
                        "13.0.4"
                    ]),
                    args(&["add", API, "package", "Serilog", "--version", "4.3.0"]),
                    args(&["add", WORKER, "package", "Serilog", "--version", "4.3.0"]),
                    args(&["restore", SOLUTION]),
                    args(&["list", SOLUTION, "package", "--format", "json"]),
                ][..]
            )
        );
        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.error, None);
            assert!(panel.checked_updates.is_empty());
        });
    }

    #[gpui::test]
    async fn test_project_buttons(cx: &mut TestAppContext) {
        let (panel, commands, cx) = init_panel(cx, |args| Some(fixture_output(args))).await;
        panel.update(cx, |panel, cx| {
            panel.select("Serilog".to_string(), cx);
            panel.set_version("4.3.0".to_string(), cx);
        });
        cx.run_until_parked();
        panel.read_with(cx, |panel, _| {
            let Some(Ok(groups)) = &panel.dependencies else {
                panic!(
                    "dependencies of the restored version: {:?}",
                    panel.dependencies
                );
            };
            assert_eq!(groups.len(), 3);
        });

        let run = |action: Option<ProjectAction>,
                   project: Option<&str>,
                   cx: &mut VisualTestContext|
         -> Vec<Vec<String>> {
            commands.borrow_mut().clear();
            panel.update(cx, |panel, cx| match (action, project) {
                (Some(action), Some(project)) => {
                    panel.project_action(action, PathBuf::from(project), cx)
                }
                (Some(action), None) => panel.all_projects_action(action, cx),
                (None, _) => {}
            });
            cx.run_until_parked();
            let commands = commands.borrow();
            commands
                .iter()
                .take_while(|command| command[0] != "list")
                .cloned()
                .collect()
        };
        assert_eq!(
            run(Some(ProjectAction::Update), Some(API), cx),
            [
                args(&["add", API, "package", "Serilog", "--version", "4.3.0"]),
                args(&["restore", SOLUTION]),
            ]
        );
        assert_eq!(
            run(Some(ProjectAction::Remove), Some(WORKER), cx),
            [
                args(&["remove", WORKER, "package", "Serilog"]),
                args(&["restore", SOLUTION]),
            ]
        );
        assert_eq!(
            run(Some(ProjectAction::Update), None, cx),
            [
                args(&["add", API, "package", "Serilog", "--version", "4.3.0"]),
                args(&["add", WORKER, "package", "Serilog", "--version", "4.3.0"]),
                args(&["restore", SOLUTION]),
            ]
        );
        assert_eq!(
            run(Some(ProjectAction::Remove), None, cx),
            [
                args(&["remove", API, "package", "Serilog"]),
                args(&["remove", WORKER, "package", "Serilog"]),
                args(&["restore", SOLUTION]),
            ]
        );

        panel.update(cx, |panel, cx| {
            panel.select("Dapper".to_string(), cx);
            panel.set_version("2.1.66".to_string(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            run(Some(ProjectAction::Install), Some(API), cx),
            [
                args(&["add", API, "package", "Dapper", "--version", "2.1.66"]),
                args(&["restore", SOLUTION]),
            ]
        );
        assert_eq!(
            run(Some(ProjectAction::Install), None, cx),
            [
                args(&["add", API, "package", "Dapper", "--version", "2.1.66"]),
                args(&["add", WORKER, "package", "Dapper", "--version", "2.1.66"]),
                args(&["restore", SOLUTION]),
            ]
        );
    }

    #[gpui::test]
    async fn test_discover_searches_for_the_query_typed_in_another_tab(cx: &mut TestAppContext) {
        let (panel, commands, cx) = init_panel(cx, |args| Some(fixture_output(args))).await;
        panel.update(cx, |panel, cx| panel.set_tab(Tab::Discover, cx));
        cx.run_until_parked();
        panel.update(cx, |panel, cx| panel.set_tab(Tab::Installed, cx));
        let editor = panel.read_with(cx, |panel, _| panel.search_editor.clone());
        editor.update_in(cx, |editor, window, cx| editor.set_text("json", window, cx));
        cx.run_until_parked();
        assert_eq!(row_ids(&panel, cx), ["Newtonsoft.Json"]);

        commands.borrow_mut().clear();
        panel.update(cx, |panel, cx| panel.set_tab(Tab::Discover, cx));
        cx.run_until_parked();
        assert_eq!(
            *commands.borrow(),
            vec![args(&[
                "package",
                "search",
                "json",
                "--take",
                "50",
                "--format",
                "json",
                "--verbosity",
                "detailed",
            ])]
        );
    }

    #[gpui::test]
    async fn test_failed_command_stops_the_change(cx: &mut TestAppContext) {
        let (panel, commands, cx) = init_panel(cx, |args| {
            if args.first().is_some_and(|command| command == "add") {
                Some(DotnetOutput {
                    success: false,
                    stdout: include_str!("../test_data/nuget/add_failed.txt").to_string(),
                    stderr: String::new(),
                })
            } else {
                Some(fixture_output(args))
            }
        })
        .await;
        panel.update(cx, |panel, cx| {
            panel.select("Serilog".to_string(), cx);
            panel.set_version("99.0.0".to_string(), cx);
            panel.project_action(ProjectAction::Update, PathBuf::from(API), cx);
        });
        cx.run_until_parked();
        assert!(
            commands.borrow().iter().any(|command| command[0] == "add"),
            "the change must run"
        );
        assert!(
            !commands
                .borrow()
                .iter()
                .any(|command| command[0] == "restore"),
            "restore must not run after a failed change"
        );
        let error = panel
            .read_with(cx, |panel, _| panel.error.clone())
            .unwrap_or_default();
        assert!(
            error.starts_with(
                "`dotnet add Api.csproj package Serilog --version 99.0.0` failed:\nerror: NU1102"
            ),
            "{error}"
        );
    }

    #[gpui::test]
    async fn test_hanging_dotnet_is_stopped_with_an_error(cx: &mut TestAppContext) {
        let (panel, _, cx) = init_panel(cx, |args| {
            let is_source_list = args.first().map(String::as_str) == Some("nuget")
                && args.get(1).map(String::as_str) == Some("list");
            (!is_source_list).then(|| fixture_output(args))
        })
        .await;
        panel.read_with(cx, |panel, _| assert!(panel.sources.loading));

        cx.executor().advance_clock(DOTNET_TIMEOUT);
        cx.run_until_parked();
        panel.read_with(cx, |panel, _| {
            assert!(!panel.sources.loading);
            assert_eq!(
                panel.error.as_deref(),
                Some("`dotnet nuget list source` did not finish in 5 minutes and was stopped")
            );
        });
    }
}
