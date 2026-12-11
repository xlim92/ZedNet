use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};

use file_icons::FileIcons;
use gpui::{
    Action, AnyElement, App, AsyncWindowContext, ClickEvent, ClipboardItem, Context, DismissEvent,
    Entity, EventEmitter, FocusHandle, Focusable, MouseDownEvent, Pixels, Point, ScrollStrategy,
    Subscription, UniformListScrollHandle, WeakEntity, Window, actions, anchored, deferred, px,
    uniform_list,
};
use project::{Project, ProjectEntryId, Worktree, WorktreeId};
use settings::{IntoGpui as _, RegisterSetting, Settings};
use ui::{
    ContextMenu, IndentGuideColors, ListItem, ListItemSpacing, Tooltip, WithScrollbar as _,
    prelude::*,
};
use util::rel_path::RelPath;
use workspace::Workspace;
use workspace::dock::{DockPosition, Panel, PanelEvent};
use zed_actions::dotnet::{BuildSolution, CleanSolution, RebuildSolution};

use crate::solution::{SolutionItem, SolutionStore, SolutionStoreEvent, collect_projects};

const SOLUTION_EXPLORER_KEY: &str = "SolutionExplorer";
const INDENT_SIZE: Pixels = px(16.);
/// Build output directories that Rider hides from the solution tree.
const HIDDEN_PROJECT_DIRECTORIES: &[&str] = &["bin", "obj"];
const PROJECT_COMMANDS: &[(&str, &str, &[&str])] = &[
    ("Build Project", "Build", &["build"]),
    ("Rebuild Project", "Rebuild", &["build", "--no-incremental"]),
    ("Clean Project", "Clean", &["clean"]),
];

actions!(
    solution_explorer,
    [
        /// Toggles focus on the Solution Explorer panel.
        ToggleFocus,
        /// Collapses every node of the Solution Explorer except the solution itself.
        CollapseAll,
        /// Selects the file of the active editor in the Solution Explorer.
        SelectOpenedFile,
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<SolutionExplorer>(window, cx);
        });
    })
    .detach();
}

#[derive(Debug, Clone, Copy, PartialEq, RegisterSetting)]
pub struct SolutionExplorerSettings {
    pub button: bool,
    pub dock: DockPosition,
    pub default_width: Pixels,
    pub default_height: Pixels,
}

impl Settings for SolutionExplorerSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let panel = content.solution_explorer.clone().unwrap_or_default();
        Self {
            button: panel.button.unwrap_or(true),
            dock: panel.dock.map_or(DockPosition::Left, DockPosition::from),
            default_width: panel
                .default_width
                .map_or(px(300.), |width| width.into_gpui()),
            default_height: panel
                .default_height
                .map_or(px(300.), |height| height.into_gpui()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum NodeKey {
    /// A solution folder, identified by the names of its ancestors and its own name joined with `/`.
    Folder(String),
    Path(PathBuf),
}

#[derive(Clone)]
enum EntryKind {
    Solution(PathBuf),
    Folder,
    Project(PathBuf),
    Directory(PathBuf, WorktreeId, ProjectEntryId),
    File(PathBuf),
}

/// Like Rider's Explorer: the solution structure or the plain file tree of the open folders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    Solution,
    Files,
}

struct ViewState {
    expanded: HashSet<NodeKey>,
    selected: Option<NodeKey>,
    scroll_handle: UniformListScrollHandle,
}

impl ViewState {
    fn new() -> Self {
        Self {
            expanded: HashSet::new(),
            selected: None,
            scroll_handle: UniformListScrollHandle::new(),
        }
    }
}

struct Entry {
    key: NodeKey,
    kind: EntryKind,
    depth: usize,
    name: SharedString,
    detail: Option<SharedString>,
    expanded: Option<bool>,
}

pub struct SolutionExplorer {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    store: Entity<SolutionStore>,
    focus_handle: FocusHandle,
    entries: Vec<Entry>,
    view: View,
    solution_view: ViewState,
    files_view: ViewState,
    solution_path: Option<PathBuf>,
    worktree_roots: HashSet<PathBuf>,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    _subscriptions: Vec<Subscription>,
}

impl SolutionExplorer {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> anyhow::Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, _, cx| Self::new(workspace, cx))
    }

    fn new(workspace: &Workspace, cx: &mut Context<Workspace>) -> Entity<Self> {
        let project = workspace.project().clone();
        let workspace = workspace.weak_handle();
        cx.new(|cx: &mut Context<Self>| {
            let store = SolutionStore::for_project(&project, cx);
            let subscriptions = vec![
                cx.subscribe(&store, |this, _, _: &SolutionStoreEvent, cx| {
                    this.update_entries(cx)
                }),
                cx.subscribe(&project, |this, _, event: &project::Event, cx| {
                    if matches!(
                        event,
                        project::Event::WorktreeAdded(_)
                            | project::Event::WorktreeRemoved(_)
                            | project::Event::WorktreeUpdatedEntries(..)
                    ) {
                        this.update_entries(cx);
                    }
                }),
            ];
            let mut this = Self {
                workspace,
                project,
                store,
                focus_handle: cx.focus_handle(),
                entries: Vec::new(),
                view: View::Solution,
                solution_view: ViewState::new(),
                files_view: ViewState::new(),
                solution_path: None,
                worktree_roots: HashSet::new(),
                context_menu: None,
                _subscriptions: subscriptions,
            };
            this.update_entries(cx);
            this
        })
    }

    fn update_entries(&mut self, cx: &mut Context<Self>) {
        let solution_path = self
            .store
            .read(cx)
            .solution()
            .map(|solution| solution.path.clone());
        if solution_path != self.solution_path {
            if let Some(path) = &solution_path {
                self.solution_view
                    .expanded
                    .insert(NodeKey::Path(path.clone()));
            }
            self.solution_path = solution_path;
        }
        for root in self.worktree_root_paths(cx) {
            if self.worktree_roots.insert(root.clone()) {
                self.files_view.expanded.insert(NodeKey::Path(root));
            }
        }
        self.entries = match self.active_view() {
            View::Solution => self.build_solution_entries(cx),
            View::Files => self.build_file_entries(cx),
        };
        cx.notify();
    }

    /// Without a solution there is nothing but the file tree to show.
    fn active_view(&self) -> View {
        if self.solution_path.is_some() {
            self.view
        } else {
            View::Files
        }
    }

    fn view_state(&self) -> &ViewState {
        match self.active_view() {
            View::Solution => &self.solution_view,
            View::Files => &self.files_view,
        }
    }

    fn view_state_mut(&mut self) -> &mut ViewState {
        match self.active_view() {
            View::Solution => &mut self.solution_view,
            View::Files => &mut self.files_view,
        }
    }

    fn show_view(&mut self, view: View, cx: &mut Context<Self>) {
        self.view = view;
        self.update_entries(cx);
    }

    fn worktree_root_paths(&self, cx: &App) -> Vec<PathBuf> {
        self.project
            .read(cx)
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .collect()
    }

    fn build_file_entries(&self, cx: &App) -> Vec<Entry> {
        let mut entries = Vec::new();
        for worktree in self.project.read(cx).visible_worktrees(cx) {
            let worktree = worktree.read(cx);
            let Some(root) = worktree.root_entry() else {
                continue;
            };
            let abs_path = worktree.abs_path().to_path_buf();
            let key = NodeKey::Path(abs_path.clone());
            let name = SharedString::from(worktree.root_name_str().to_string());
            if root.is_dir() {
                let has_children = directory_has_children(worktree, root);
                let expanded = has_children && self.files_view.expanded.contains(&key);
                entries.push(Entry {
                    key,
                    kind: EntryKind::Directory(abs_path, worktree.id(), root.id),
                    depth: 0,
                    name,
                    detail: None,
                    expanded: has_children.then_some(expanded),
                });
                if expanded {
                    push_children(
                        worktree,
                        directory_children(worktree, &root.path, None),
                        &self.files_view.expanded,
                        1,
                        &mut entries,
                    );
                }
            } else {
                entries.push(Entry {
                    key,
                    kind: EntryKind::File(abs_path),
                    depth: 0,
                    name,
                    detail: None,
                    expanded: None,
                });
            }
        }
        entries
    }

    fn build_solution_entries(&self, cx: &App) -> Vec<Entry> {
        let mut entries = Vec::new();
        let Some(solution) = self.store.read(cx).solution() else {
            return entries;
        };
        let key = NodeKey::Path(solution.path.clone());
        let has_children = !solution.items.is_empty();
        let expanded = has_children && self.solution_view.expanded.contains(&key);
        entries.push(Entry {
            key,
            kind: EntryKind::Solution(solution.path.clone()),
            depth: 0,
            name: file_stem(&solution.path),
            detail: projects_label(&solution.items),
            expanded: has_children.then_some(expanded),
        });
        if expanded {
            self.push_solution_items(&solution.items, "", 1, &mut entries, cx);
        }
        entries
    }

    fn push_solution_items(
        &self,
        items: &[SolutionItem],
        parent_folder: &str,
        depth: usize,
        entries: &mut Vec<Entry>,
        cx: &App,
    ) {
        let mut items = items.iter().collect::<Vec<_>>();
        // Like Rider: solution folders first, then projects, each group sorted by name.
        items.sort_by_cached_key(|item| match item {
            SolutionItem::Folder(folder) => (false, folder.name.to_lowercase()),
            SolutionItem::Project(project) => (true, project.name.to_lowercase()),
        });
        for item in items {
            match item {
                SolutionItem::Folder(folder) => {
                    let folder_path = folder_key(parent_folder, &folder.name);
                    let key = NodeKey::Folder(folder_path.clone());
                    let has_children = !folder.items.is_empty() || !folder.files.is_empty();
                    let expanded = has_children && self.solution_view.expanded.contains(&key);
                    entries.push(Entry {
                        key,
                        kind: EntryKind::Folder,
                        depth,
                        name: folder.name.clone().into(),
                        detail: projects_label(&folder.items),
                        expanded: has_children.then_some(expanded),
                    });
                    if expanded {
                        self.push_solution_items(
                            &folder.items,
                            &folder_path,
                            depth + 1,
                            entries,
                            cx,
                        );
                        push_files(&folder.files, depth + 1, entries);
                    }
                }
                SolutionItem::Project(project) => {
                    let key = NodeKey::Path(project.path.clone());
                    let worktree_directory = project
                        .path
                        .parent()
                        .and_then(|directory| self.project.read(cx).find_worktree(directory, cx));
                    let children = worktree_directory.as_ref().map(|(worktree, directory)| {
                        let worktree = worktree.read(cx);
                        let children = directory_children(worktree, directory, Some(&project.path));
                        (worktree, children)
                    });
                    let has_children = children
                        .as_ref()
                        .is_some_and(|(_, children)| !children.is_empty());
                    let expanded = has_children && self.solution_view.expanded.contains(&key);
                    entries.push(Entry {
                        key,
                        kind: EntryKind::Project(project.path.clone()),
                        depth,
                        name: project.name.clone().into(),
                        detail: None,
                        expanded: has_children.then_some(expanded),
                    });
                    if expanded && let Some((worktree, children)) = children {
                        push_children(
                            worktree,
                            children,
                            &self.solution_view.expanded,
                            depth + 1,
                            entries,
                        );
                    }
                }
            }
        }
    }

    fn entry_kind(&self, key: &NodeKey) -> Option<EntryKind> {
        self.entries
            .iter()
            .find(|entry| &entry.key == key)
            .map(|entry| entry.kind.clone())
    }

    /// Like Rider: a click selects the node and opens its file, if it has one (a file,
    /// a project file or the solution file); a double click expands or collapses it.
    fn on_click(
        &mut self,
        key: &NodeKey,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(kind) = self.entry_kind(key) else {
            return;
        };
        let double_click = event.click_count() > 1;
        let abs_path = match kind {
            EntryKind::File(abs_path) => Some(abs_path),
            EntryKind::Solution(abs_path) | EntryKind::Project(abs_path) if !double_click => {
                Some(abs_path)
            }
            EntryKind::Solution(_)
            | EntryKind::Project(_)
            | EntryKind::Folder
            | EntryKind::Directory(..) => None,
        };
        self.view_state_mut().selected = Some(key.clone());
        match abs_path {
            // The second click of a double click on a file keeps its editor and focuses it.
            Some(abs_path) => self.open_file(&abs_path, double_click, window, cx),
            None if double_click => self.toggle_expanded(key, cx),
            None => {}
        }
        cx.notify();
    }

    fn open_file(&self, abs_path: &Path, focus: bool, window: &mut Window, cx: &mut App) {
        let Some(project_path) = self.project.read(cx).find_project_path(abs_path, cx) else {
            return;
        };
        self.workspace
            .update(cx, |workspace, cx| {
                workspace
                    .open_path_preview(project_path, None, focus, !focus, true, window, cx)
                    .detach_and_log_err(cx);
            })
            .ok();
    }

    fn toggle_expanded(&mut self, key: &NodeKey, cx: &mut Context<Self>) {
        let Some(kind) = self.entry_kind(key) else {
            return;
        };
        let expanded = &mut self.view_state_mut().expanded;
        if !expanded.remove(key) {
            expanded.insert(key.clone());
            // The worktree does not scan ignored directories until they are expanded.
            if let EntryKind::Directory(_, worktree_id, entry_id) = kind
                && let Some(task) = self.project.update(cx, |project, cx| {
                    project.expand_entry(worktree_id, entry_id, cx)
                })
            {
                task.detach_and_log_err(cx);
            }
        }
        self.update_entries(cx);
    }

    fn collapse_all(&mut self, _: &CollapseAll, _: &mut Window, cx: &mut Context<Self>) {
        let roots = match self.active_view() {
            View::Solution => self.solution_path.iter().cloned().collect(),
            View::Files => self.worktree_root_paths(cx),
        };
        let expanded = &mut self.view_state_mut().expanded;
        expanded.clear();
        expanded.extend(roots.into_iter().map(NodeKey::Path));
        self.update_entries(cx);
    }

    /// The path of the selected node; a solution folder is virtual and has none.
    fn selected_path(&self) -> Option<&Path> {
        match self.view_state().selected.as_ref()? {
            NodeKey::Path(path) => Some(path),
            NodeKey::Folder(_) => None,
        }
    }

    fn copy_path(
        &mut self,
        _: &zed_actions::workspace::CopyPath,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = self.selected_path() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                path.to_string_lossy().into_owned(),
            ));
        }
    }

    fn copy_relative_path(
        &mut self,
        _: &zed_actions::workspace::CopyRelativePath,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = self.project.read(cx);
        let Some(project_path) = self
            .selected_path()
            .and_then(|path| project.find_project_path(path, cx))
        else {
            return;
        };
        let relative_path = project_path
            .path
            .display(project.path_style(cx))
            .into_owned();
        cx.write_to_clipboard(ClipboardItem::new_string(relative_path));
    }

    fn select_opened_file(&mut self, _: &SelectOpenedFile, _: &mut Window, cx: &mut Context<Self>) {
        let Some(abs_path) = self.workspace.upgrade().and_then(|workspace| {
            let project_path = workspace.read(cx).active_item(cx)?.project_path(cx)?;
            self.project.read(cx).absolute_path(&project_path, cx)
        }) else {
            return;
        };
        self.reveal_path(&abs_path, cx);
    }

    fn reveal_path(&mut self, abs_path: &Path, cx: &mut Context<Self>) {
        let keys = match self.active_view() {
            View::Solution => self.solution_keys_to_reveal(abs_path, cx),
            View::Files => self.file_keys_to_reveal(abs_path, cx),
        };
        let Some(keys) = keys else {
            return;
        };
        let selected = NodeKey::Path(abs_path.to_path_buf());
        let state = self.view_state_mut();
        state.expanded.extend(keys);
        state.selected = Some(selected.clone());
        self.update_entries(cx);
        if let Some(index) = self.entries.iter().position(|entry| entry.key == selected) {
            self.view_state()
                .scroll_handle
                .scroll_to_item(index, ScrollStrategy::Center);
        }
    }

    /// The solution, folders, project and directories to expand to show `abs_path`.
    fn solution_keys_to_reveal(&self, abs_path: &Path, cx: &App) -> Option<Vec<NodeKey>> {
        let solution = self.store.read(cx).solution()?;
        let mut projects = Vec::new();
        collect_projects_with_folders(&solution.items, "", &mut Vec::new(), &mut projects);
        // A file belongs to the innermost project directory that contains it.
        let (mut keys, project_file) = projects
            .into_iter()
            .filter(|(_, project_file)| {
                project_file
                    .parent()
                    .is_some_and(|directory| abs_path.starts_with(directory))
            })
            .max_by_key(|(_, project_file)| project_file.components().count())?;
        keys.push(NodeKey::Path(solution.path.clone()));
        if let Some(project_directory) = project_file.parent() {
            keys.extend(
                abs_path
                    .ancestors()
                    .skip(1)
                    .take_while(|directory| *directory != project_directory)
                    .map(|directory| NodeKey::Path(directory.to_path_buf())),
            );
        }
        keys.push(NodeKey::Path(project_file));
        Some(keys)
    }

    /// The worktree root and directories to expand to show `abs_path`.
    fn file_keys_to_reveal(&self, abs_path: &Path, cx: &App) -> Option<Vec<NodeKey>> {
        let (worktree, _) = self.project.read(cx).find_worktree(abs_path, cx)?;
        let root = worktree.read(cx).abs_path();
        Some(
            abs_path
                .ancestors()
                .skip(1)
                .take_while(|directory| directory.starts_with(&root))
                .map(|directory| NodeKey::Path(directory.to_path_buf()))
                .collect(),
        )
    }

    fn deploy_context_menu(
        &mut self,
        key: &NodeKey,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.view_state_mut().selected = Some(key.clone());
        let Some(kind) = self
            .entries
            .iter()
            .find(|entry| &entry.key == key)
            .map(|entry| entry.kind.clone())
        else {
            return;
        };
        if matches!(kind, EntryKind::Folder) {
            cx.notify();
            return;
        }
        let workspace = self.workspace.clone();
        let project = self.project.clone();
        let focus_handle = self.focus_handle.clone();
        // From the solution tree a path is revealed in the Files view of this same panel.
        let reveal_in_files =
            (self.active_view() == View::Solution).then(|| cx.entity().downgrade());
        let is_test_project = match &kind {
            EntryKind::Project(path) => self
                .store
                .read(cx)
                .project_file(path)
                .is_some_and(|project_file| project_file.is_test_project),
            _ => false,
        };
        let context_menu = ContextMenu::build(window, cx, move |menu, _, cx| {
            let menu = menu.context(focus_handle);
            match kind {
                EntryKind::Solution(path) => menu
                    .action("Build Solution", BuildSolution.boxed_clone())
                    .action("Rebuild Solution", RebuildSolution.boxed_clone())
                    .action("Clean Solution", CleanSolution.boxed_clone())
                    .separator()
                    .map(|menu| {
                        path_menu_entries(menu, &path, path.parent(), &project, reveal_in_files, cx)
                    }),
                EntryKind::Project(path) => {
                    let mut menu = menu;
                    for (label, title, dotnet_args) in PROJECT_COMMANDS {
                        let workspace = workspace.clone();
                        let path = path.clone();
                        menu = menu.entry(*label, None, move |window, cx| {
                            workspace
                                .update(cx, |workspace, cx| {
                                    crate::run_on_project(
                                        workspace,
                                        title,
                                        dotnet_args,
                                        &path,
                                        window,
                                        cx,
                                    );
                                })
                                .ok();
                        });
                    }
                    menu.separator()
                        .when(is_test_project, |menu| {
                            let workspace = workspace.clone();
                            let path = path.clone();
                            menu.entry("Run Unit Tests", None, move |window, cx| {
                                workspace
                                    .update(cx, |workspace, cx| {
                                        crate::test_explorer::run_project_tests(
                                            workspace, &path, window, cx,
                                        );
                                    })
                                    .ok();
                            })
                        })
                        .action(
                            "Manage NuGet Packages",
                            crate::nuget_panel::ToggleFocus.boxed_clone(),
                        )
                        .separator()
                        .map(|menu| {
                            path_menu_entries(
                                menu,
                                &path,
                                path.parent(),
                                &project,
                                reveal_in_files,
                                cx,
                            )
                        })
                }
                EntryKind::Directory(path, ..) => {
                    path_menu_entries(menu, &path, Some(&path), &project, reveal_in_files, cx)
                }
                EntryKind::File(path) => {
                    path_menu_entries(menu, &path, None, &project, reveal_in_files, cx)
                }
                EntryKind::Folder => menu,
            }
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

    fn render_header(&self, cx: &Context<Self>) -> impl IntoElement {
        let view = self.active_view();
        h_flex()
            .w_full()
            .px_1()
            .py_0p5()
            .gap_0p5()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Button::new("solution-explorer-solution-tab", "Solution")
                    .label_size(LabelSize::Small)
                    .toggle_state(view == View::Solution)
                    .disabled(self.solution_path.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.show_view(View::Solution, cx))),
            )
            .child(
                Button::new("solution-explorer-files-tab", "Files")
                    .label_size(LabelSize::Small)
                    .toggle_state(view == View::Files)
                    .on_click(cx.listener(|this, _, _, cx| this.show_view(View::Files, cx))),
            )
            .child(div().flex_1())
            .child(
                IconButton::new("solution-explorer-select-opened-file", IconName::Crosshair)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::for_action_title(
                        "Select Opened File",
                        &SelectOpenedFile,
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.select_opened_file(&SelectOpenedFile, window, cx)
                    })),
            )
            .child(
                IconButton::new("solution-explorer-collapse-all", IconName::ListCollapse)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::for_action_title("Collapse All", &CollapseAll))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.collapse_all(&CollapseAll, window, cx)
                    })),
            )
    }

    fn render_entry(&self, entry: &Entry, cx: &Context<Self>) -> AnyElement {
        let expanded = entry.expanded == Some(true);
        let icon = match &entry.kind {
            EntryKind::Solution(path) | EntryKind::Project(path) | EntryKind::File(path) => {
                FileIcons::get_icon(path, cx)
            }
            EntryKind::Folder => {
                FileIcons::get_folder_icon(expanded, Path::new(entry.name.as_ref()), cx)
            }
            EntryKind::Directory(path, ..) => FileIcons::get_folder_icon(expanded, path, cx),
        };
        let key = entry.key.clone();
        let toggle_key = entry.key.clone();
        let context_menu_key = entry.key.clone();
        ListItem::new(SharedString::from(format!("{:?}", entry.key)))
            // `ListItem` draws the chevron one level to the left of the row: level 0 is its room
            // for the top-level nodes, which would be clipped otherwise.
            .indent_level(entry.depth + 1)
            .indent_step_size(INDENT_SIZE)
            .spacing(ListItemSpacing::Sparse)
            .toggle(entry.expanded)
            // Like Rider: an expanded node keeps its chevron so it can be collapsed again.
            .always_show_disclosure_icon(true)
            .on_toggle(cx.listener(move |this, _, _, cx| this.toggle_expanded(&toggle_key, cx)))
            .toggle_state(self.view_state().selected.as_ref() == Some(&entry.key))
            .start_slot::<Icon>(icon.map(|icon| Icon::from_path(icon).color(Color::Muted)))
            .child(
                h_flex()
                    .debug_selector(|| format!("solution-explorer-entry-{}", entry.name))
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
            .on_click(
                cx.listener(move |this, event, window, cx| this.on_click(&key, event, window, cx)),
            )
            .on_secondary_mouse_down(cx.listener(
                move |this, event: &MouseDownEvent, window, cx| {
                    this.deploy_context_menu(&context_menu_key, event.position, window, cx);
                    cx.stop_propagation();
                },
            ))
            .into_any_element()
    }
}

/// The children of `directory`, folders first. At a project root (`project_file` is set) the
/// project file itself and the build output directories are hidden, like in Rider.
fn directory_children<'a>(
    worktree: &'a Worktree,
    directory: &'a RelPath,
    project_file: Option<&Path>,
) -> Vec<(&'a project::Entry, &'a str, PathBuf)> {
    let mut children = worktree
        .child_entries(directory)
        .filter_map(|entry| {
            let name = entry.path.file_name()?;
            let abs_path = worktree.absolutize(&entry.path);
            let hidden = project_file.is_some_and(|project_file| {
                abs_path == project_file
                    || (entry.is_dir()
                        && HIDDEN_PROJECT_DIRECTORIES
                            .iter()
                            .any(|hidden| hidden.eq_ignore_ascii_case(name)))
            });
            (!hidden).then_some((entry, name, abs_path))
        })
        .collect::<Vec<_>>();
    children.sort_by_cached_key(|(entry, name, _)| (!entry.is_dir(), name.to_lowercase()));
    children
}

/// Ignored directories are scanned only when expanded, so until then they may have children.
fn directory_has_children(worktree: &Worktree, directory: &project::Entry) -> bool {
    !matches!(directory.kind, project::EntryKind::Dir)
        || worktree.child_entries(&directory.path).next().is_some()
}

fn push_children(
    worktree: &Worktree,
    children: Vec<(&project::Entry, &str, PathBuf)>,
    expanded: &HashSet<NodeKey>,
    depth: usize,
    entries: &mut Vec<Entry>,
) {
    for (entry, name, abs_path) in children {
        let key = NodeKey::Path(abs_path.clone());
        if entry.is_dir() {
            let has_children = directory_has_children(worktree, entry);
            let is_expanded = has_children && expanded.contains(&key);
            entries.push(Entry {
                key,
                kind: EntryKind::Directory(abs_path, worktree.id(), entry.id),
                depth,
                name: name.to_string().into(),
                detail: None,
                expanded: has_children.then_some(is_expanded),
            });
            if is_expanded {
                push_children(
                    worktree,
                    directory_children(worktree, &entry.path, None),
                    expanded,
                    depth + 1,
                    entries,
                );
            }
        } else {
            entries.push(Entry {
                key,
                kind: EntryKind::File(abs_path),
                depth,
                name: name.to_string().into(),
                detail: None,
                expanded: None,
            });
        }
    }
}

/// The Solution Items of a solution folder, sorted by name.
fn push_files(files: &[PathBuf], depth: usize, entries: &mut Vec<Entry>) {
    let mut files = files
        .iter()
        .map(|path| {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            (name, path)
        })
        .collect::<Vec<_>>();
    files.sort_by_cached_key(|(name, _)| name.to_lowercase());
    for (name, path) in files {
        entries.push(Entry {
            key: NodeKey::Path(path.clone()),
            kind: EntryKind::File(path.clone()),
            depth,
            name: name.into(),
            detail: None,
            expanded: None,
        });
    }
}

fn path_menu_entries(
    menu: ContextMenu,
    path: &Path,
    terminal_directory: Option<&Path>,
    project: &Entity<Project>,
    reveal_in_files: Option<WeakEntity<SolutionExplorer>>,
    cx: &App,
) -> ContextMenu {
    let is_local = project.read(cx).is_local();
    let reveal_path = path.to_path_buf();
    let file_manager_path = path.to_path_buf();
    let project = project.clone();
    menu.when_some(terminal_directory, |menu, directory| {
        let directory = directory.to_path_buf();
        menu.entry("Open in Terminal", None, move |window, cx| {
            window.dispatch_action(
                workspace::OpenTerminal {
                    working_directory: directory.clone(),
                    local: false,
                }
                .boxed_clone(),
                cx,
            )
        })
    })
    .when_some(reveal_in_files, |menu, panel| {
        menu.entry("Reveal in Files", None, move |_, cx| {
            panel
                .update(cx, |panel, cx| {
                    panel.view = View::Files;
                    panel.reveal_path(&reveal_path, cx);
                })
                .ok();
        })
    })
    .when(is_local, |menu| {
        menu.entry(
            ui::utils::reveal_in_file_manager_label(false),
            None,
            move |_, cx| {
                project.update(cx, |project, cx| {
                    project.reveal_path(&file_manager_path, cx)
                })
            },
        )
    })
    // Copies the path of the selected node, which is the node the menu was opened on.
    .action("Copy Path", zed_actions::workspace::CopyPath.boxed_clone())
}

fn collect_projects_with_folders(
    items: &[SolutionItem],
    parent_folder: &str,
    folders: &mut Vec<NodeKey>,
    projects: &mut Vec<(Vec<NodeKey>, PathBuf)>,
) {
    for item in items {
        match item {
            SolutionItem::Folder(folder) => {
                let folder_path = folder_key(parent_folder, &folder.name);
                folders.push(NodeKey::Folder(folder_path.clone()));
                collect_projects_with_folders(&folder.items, &folder_path, folders, projects);
                folders.pop();
            }
            SolutionItem::Project(project) => {
                projects.push((folders.clone(), project.path.clone()))
            }
        }
    }
}

fn folder_key(parent_folder: &str, name: &str) -> String {
    format!("{parent_folder}/{name}")
}

fn file_stem(path: &Path) -> SharedString {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
        .into()
}

fn projects_label(items: &[SolutionItem]) -> Option<SharedString> {
    let mut projects = Vec::new();
    collect_projects(items, &mut projects);
    match projects.len() {
        0 => None,
        1 => Some("1 project".into()),
        count => Some(format!("{count} projects").into()),
    }
}

impl Focusable for SolutionExplorer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for SolutionExplorer {}

impl Panel for SolutionExplorer {
    fn persistent_name() -> &'static str {
        "Solution Explorer"
    }

    fn panel_key() -> &'static str {
        SOLUTION_EXPLORER_KEY
    }

    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        SolutionExplorerSettings::get_global(cx).dock
    }

    fn position_is_valid(&self, _: DockPosition) -> bool {
        true
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        let fs = self.project.read(cx).fs().clone();
        settings::update_settings_file(fs, cx, move |settings, _| {
            settings.solution_explorer.get_or_insert_default().dock = Some(position.into());
        });
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        let settings = SolutionExplorerSettings::get_global(cx);
        match self.position(window, cx) {
            DockPosition::Bottom => settings.default_height,
            DockPosition::Left | DockPosition::Right => settings.default_width,
        }
    }

    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        SolutionExplorerSettings::get_global(cx)
            .button
            .then_some(IconName::FileTree)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Solution Explorer")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        4
    }
}

impl Render for SolutionExplorer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("solution-explorer")
            .key_context(SOLUTION_EXPLORER_KEY)
            .track_focus(&self.focus_handle)
            .size_full()
            .on_action(cx.listener(Self::collapse_all))
            .on_action(cx.listener(Self::select_opened_file))
            .on_action(cx.listener(Self::copy_path))
            .on_action(cx.listener(Self::copy_relative_path))
            .child(self.render_header(cx))
            .map(|this| {
                if self.entries.is_empty() {
                    this.child(
                        v_flex()
                            .size_full()
                            .items_center()
                            .justify_center()
                            .child(Label::new("No folders are open").color(Color::Muted)),
                    )
                } else {
                    this.child(
                        v_flex()
                            .flex_1()
                            .size_full()
                            .child(
                                uniform_list(
                                    match self.active_view() {
                                        View::Solution => "solution-explorer-solution-entries",
                                        View::Files => "solution-explorer-file-entries",
                                    },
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
                                        .with_left_offset(
                                            ui::LIST_ITEM_INDENT_GUIDE_LEFT_OFFSET + INDENT_SIZE,
                                        )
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
                                .track_scroll(&self.view_state().scroll_handle)
                                .size_full(),
                            )
                            .vertical_scrollbar_for(&self.view_state().scroll_handle, window, cx),
                    )
                }
            })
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
    use gpui::{TestAppContext, VisualTestContext};
    use serde_json::json;
    use std::cell::Cell;
    use std::rc::Rc;
    use util::path;
    use workspace::{AppState, MultiWorkspace};

    #[gpui::test]
    async fn test_solution_tree(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/repo"),
            json!({
                "App.slnx": r#"<Solution>
  <Folder Name="/1. Agent/">
    <Project Path="Agent/Agent.csproj" />
  </Folder>
  <Project Path="Tool/Tool.csproj" />
</Solution>"#,
                "Agent": {
                    "Agent.csproj": "<Project />",
                    "Program.cs": "",
                    "Controllers": { "HomeController.cs": "" },
                    "bin": { "Debug": { "Agent.dll": "" } },
                    "obj": { "project.assets.json": "" },
                },
                "Tool": { "Tool.csproj": "<Project />" },
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let panel = workspace.update(cx, |workspace, cx| SolutionExplorer::new(workspace, cx));
        cx.run_until_parked();
        assert_eq!(
            visible_entries(&panel, cx),
            ["v App · 2 projects", "  > 1. Agent · 1 project", "  Tool"]
        );

        panel.update(cx, |panel, cx| {
            panel.reveal_path(
                Path::new(path!("/repo/Agent/Controllers/HomeController.cs")),
                cx,
            )
        });
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v App · 2 projects",
                "  v 1. Agent · 1 project",
                "    v Agent",
                "      v Controllers",
                "        HomeController.cs  <== selected",
                "      Program.cs",
                "  Tool",
            ]
        );

        cx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.collapse_all(&CollapseAll, window, cx))
        });
        assert_eq!(
            visible_entries(&panel, cx),
            ["v App · 2 projects", "  > 1. Agent · 1 project", "  Tool"]
        );
    }

    #[gpui::test]
    async fn test_solution_folders_show_their_files(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/repo"),
            json!({
                "App.slnx": r#"<Solution>
  <Folder Name="/Solution Items/">
    <File Path=".editorconfig" />
  </Folder>
  <Folder Name="/Docker/">
    <File Path="Docker/docker.sh" />
  </Folder>
  <Folder Name="/Docker/certs/">
    <File Path="Docker/certs/ca.crt" />
  </Folder>
  <Folder Name="/Empty/" />
  <Project Path="Tests/Tests.csproj" />
</Solution>"#,
                ".editorconfig": "",
                "Docker": { "docker.sh": "", "certs": { "ca.crt": "" } },
                "Tests": { "Tests.csproj": "<Project />", "UnitTest1.cs": "" },
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let panel = workspace.update(cx, |workspace, cx| SolutionExplorer::new(workspace, cx));
        cx.run_until_parked();
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v App · 1 project",
                "  > Docker",
                "  Empty",
                "  > Solution Items",
                "  > Tests",
            ]
        );

        panel.update(cx, |panel, cx| {
            for folder in ["/Docker", "/Docker/certs", "/Solution Items"] {
                panel.toggle_expanded(&NodeKey::Folder(folder.to_string()), cx);
            }
        });
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v App · 1 project",
                "  v Docker",
                "    v certs",
                "      ca.crt",
                "    docker.sh",
                "  Empty",
                "  v Solution Items",
                "    .editorconfig",
                "  > Tests",
            ]
        );
    }

    #[gpui::test]
    async fn test_expanding_ignored_directory_loads_it(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/repo"),
            json!({
                ".git": {},
                ".gitignore": "lib/\n",
                "App.slnx": r#"<Solution><Project Path="Web/Web.csproj" /></Solution>"#,
                "Web": {
                    "Web.csproj": "<Project />",
                    "lib": { "jquery.js": "" },
                },
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let panel = workspace.update(cx, |workspace, cx| SolutionExplorer::new(workspace, cx));
        cx.run_until_parked();

        for path in [path!("/repo/Web/Web.csproj"), path!("/repo/Web/lib")] {
            panel.update(cx, |panel, cx| {
                panel.toggle_expanded(&NodeKey::Path(PathBuf::from(path)), cx)
            });
            cx.run_until_parked();
        }
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v App · 1 project",
                "  v Web",
                "    v lib",
                "      jquery.js",
            ]
        );
    }

    #[gpui::test]
    async fn test_files_tab_stays_in_solution_explorer(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/repo"),
            json!({
                "App.slnx": r#"<Solution>
  <Folder Name="/1. Agent/">
    <Project Path="Agent/Agent.csproj" />
  </Folder>
  <Project Path="Tool/Tool.csproj" />
</Solution>"#,
                "Agent": {
                    "Agent.csproj": "<Project />",
                    "Program.cs": "",
                    "Controllers": { "HomeController.cs": "" },
                    "bin": { "Debug": { "Agent.dll": "" } },
                },
                "Tool": { "Tool.csproj": "<Project />" },
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let project_panel_requests = Rc::new(Cell::new(0));
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let project_panel_requests = project_panel_requests.clone();
            workspace.register_action(
                move |_, _: &zed_actions::project_panel::ToggleFocus, _, _| {
                    project_panel_requests.set(project_panel_requests.get() + 1)
                },
            );
            let panel = SolutionExplorer::new(workspace, cx);
            workspace.add_panel(panel.clone(), window, cx);
            workspace.toggle_panel_focus::<SolutionExplorer>(window, cx);
            panel
        });
        cx.run_until_parked();
        assert!(solution_explorer_is_focused_and_visible(
            &workspace, &panel, cx
        ));

        cx.update(|_, cx| panel.update(cx, |panel, cx| panel.show_view(View::Files, cx)));
        cx.run_until_parked();
        assert_eq!(project_panel_requests.get(), 0);
        assert!(solution_explorer_is_focused_and_visible(
            &workspace, &panel, cx
        ));
        assert_eq!(
            visible_entries(&panel, cx),
            ["v repo", "  > Agent", "  > Tool", "  App.slnx"]
        );

        panel.update(cx, |panel, cx| {
            panel.toggle_expanded(&NodeKey::Path(PathBuf::from(path!("/repo/Agent"))), cx)
        });
        let files_view = [
            "v repo",
            "  v Agent",
            "    > bin",
            "    > Controllers",
            "    Agent.csproj",
            "    Program.cs",
            "  > Tool",
            "  App.slnx",
        ];
        assert_eq!(visible_entries(&panel, cx), files_view);

        cx.update(|_, cx| panel.update(cx, |panel, cx| panel.show_view(View::Solution, cx)));
        assert_eq!(
            visible_entries(&panel, cx),
            ["v App · 2 projects", "  > 1. Agent · 1 project", "  Tool"]
        );
        cx.update(|_, cx| panel.update(cx, |panel, cx| panel.show_view(View::Files, cx)));
        assert_eq!(visible_entries(&panel, cx), files_view);
        assert!(solution_explorer_is_focused_and_visible(
            &workspace, &panel, cx
        ));

        panel.update(cx, |panel, cx| {
            panel.reveal_path(
                Path::new(path!("/repo/Agent/Controllers/HomeController.cs")),
                cx,
            )
        });
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v repo",
                "  v Agent",
                "    > bin",
                "    v Controllers",
                "      HomeController.cs  <== selected",
                "    Agent.csproj",
                "    Program.cs",
                "  > Tool",
                "  App.slnx",
            ]
        );
        cx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.collapse_all(&CollapseAll, window, cx))
        });
        assert_eq!(
            visible_entries(&panel, cx),
            ["v repo", "  > Agent", "  > Tool", "  App.slnx"]
        );
    }

    #[gpui::test]
    async fn test_toggle_focus_without_solution_shows_files(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
            init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/repo"),
            json!({ "src": { "main.rs": "" }, "README.md": "" }),
        )
        .await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let project_panel_requests = Rc::new(Cell::new(0));
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let project_panel_requests = project_panel_requests.clone();
            workspace.register_action(
                move |_, _: &zed_actions::project_panel::ToggleFocus, _, _| {
                    project_panel_requests.set(project_panel_requests.get() + 1)
                },
            );
            let panel = SolutionExplorer::new(workspace, cx);
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        cx.run_until_parked();

        cx.dispatch_action(ToggleFocus);
        cx.run_until_parked();
        assert_eq!(project_panel_requests.get(), 0);
        assert!(solution_explorer_is_focused_and_visible(
            &workspace, &panel, cx
        ));
        assert_eq!(
            visible_entries(&panel, cx),
            ["v repo", "  > src", "  README.md"]
        );
    }

    #[gpui::test]
    async fn test_single_click_opens_double_click_expands(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
            workspace::register_project_item::<editor::Editor>(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/repo"),
            json!({
                "App.slnx": r#"<Solution><Project Path="Api/Api.csproj" /></Solution>"#,
                "Api": {
                    "Api.csproj": "<Project />",
                    "Program.cs": "",
                    "Controllers": { "HomeController.cs": "" },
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
            let panel = SolutionExplorer::new(workspace, cx);
            workspace.add_panel(panel.clone(), window, cx);
            workspace.toggle_panel_focus::<SolutionExplorer>(window, cx);
            panel
        });
        cx.run_until_parked();
        assert_eq!(
            visible_entries(&panel, cx),
            ["v App · 1 project", "  > Api"]
        );

        // The only collapsed node is `Api`, so its chevron is the only closed one.
        click(cx, "ICON-ChevronRight", 1);
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v App · 1 project",
                "  v Api",
                "    > Controllers",
                "    Program.cs"
            ]
        );
        assert_eq!(
            active_path(&workspace, cx),
            None,
            "the chevron opens nothing"
        );

        click(cx, "solution-explorer-entry-Controllers", 1);
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v App · 1 project",
                "  v Api",
                "    > Controllers  <== selected",
                "    Program.cs"
            ]
        );
        assert_eq!(
            active_path(&workspace, cx),
            None,
            "a folder only gets selected"
        );

        click(cx, "solution-explorer-entry-Controllers", 2);
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v App · 1 project",
                "  v Api",
                "    v Controllers  <== selected",
                "      HomeController.cs",
                "    Program.cs"
            ]
        );

        click(cx, "solution-explorer-entry-Api", 1);
        assert_eq!(
            active_path(&workspace, cx).as_deref(),
            Some("Api/Api.csproj"),
            "a single click opens the project file"
        );
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v App · 1 project",
                "  v Api  <== selected",
                "    v Controllers",
                "      HomeController.cs",
                "    Program.cs"
            ]
        );
        assert!(solution_explorer_is_focused_and_visible(
            &workspace, &panel, cx
        ));

        click(cx, "solution-explorer-entry-Api", 2);
        assert_eq!(
            visible_entries(&panel, cx),
            ["v App · 1 project", "  > Api  <== selected"]
        );
        assert_eq!(
            active_path(&workspace, cx).as_deref(),
            Some("Api/Api.csproj")
        );
        assert!(solution_explorer_is_focused_and_visible(
            &workspace, &panel, cx
        ));

        click(cx, "solution-explorer-entry-App", 1);
        assert_eq!(active_path(&workspace, cx).as_deref(), Some("App.slnx"));
        assert_eq!(
            visible_entries(&panel, cx),
            ["v App · 1 project  <== selected", "  > Api"]
        );
    }

    #[gpui::test]
    async fn test_expanded_nodes_show_a_chevron_that_collapses_them(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/repo"),
            json!({
                "App.slnx": r#"<Solution>
  <Folder Name="/Services/">
    <Project Path="Api/Api.csproj" />
  </Folder>
</Solution>"#,
                "Api": { "Api.csproj": "<Project />", "Program.cs": "" },
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = SolutionExplorer::new(workspace, cx);
            workspace.add_panel(panel.clone(), window, cx);
            workspace.toggle_panel_focus::<SolutionExplorer>(window, cx);
            panel
        });
        cx.run_until_parked();
        assert_eq!(
            visible_entries(&panel, cx),
            ["v App · 1 project", "  > Services · 1 project"]
        );

        // Only the solution is expanded, so its chevron is the only open one.
        assert!(
            cx.debug_bounds("ICON-ChevronDown").is_some(),
            "an expanded node shows its chevron without hovering"
        );
        click(cx, "ICON-ChevronDown", 1);
        assert_eq!(visible_entries(&panel, cx), ["> App · 1 project"]);

        click(cx, "solution-explorer-entry-App", 2);
        click(cx, "solution-explorer-entry-Services", 2);
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v App · 1 project",
                "  v Services · 1 project  <== selected",
                "    > Api",
            ]
        );
        click(cx, "solution-explorer-entry-Services", 2);
        assert_eq!(
            visible_entries(&panel, cx),
            [
                "v App · 1 project",
                "  > Services · 1 project  <== selected",
            ]
        );

        cx.update(|_, cx| panel.update(cx, |panel, cx| panel.show_view(View::Files, cx)));
        cx.run_until_parked();
        assert_eq!(
            visible_entries(&panel, cx),
            ["v repo", "  > Api", "  App.slnx"]
        );
        click(cx, "ICON-ChevronDown", 1);
        assert_eq!(visible_entries(&panel, cx), ["> repo"]);
    }

    #[gpui::test]
    async fn test_copy_path_of_the_selected_node(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/repo"),
            json!({
                "App.slnx": r#"<Solution><Folder Name="/Services/"><Project Path="Api/Api.csproj" /></Folder></Solution>"#,
                "Api": { "Api.csproj": "<Project />", "Program.cs": "" },
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/repo").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = SolutionExplorer::new(workspace, cx);
            workspace.add_panel(panel.clone(), window, cx);
            workspace.toggle_panel_focus::<SolutionExplorer>(window, cx);
            panel
        });
        cx.run_until_parked();

        let copy = |selected: NodeKey, action: Box<dyn Action>, cx: &mut VisualTestContext| {
            cx.write_to_clipboard(ClipboardItem::new_string("nothing copied".to_string()));
            panel.update(cx, |panel, _| {
                panel.view_state_mut().selected = Some(selected)
            });
            cx.update(|window, cx| window.dispatch_action(action, cx));
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default()
        };
        let api_project = NodeKey::Path(PathBuf::from(path!("/repo/Api/Api.csproj")));
        assert_eq!(
            copy(
                api_project.clone(),
                Box::new(zed_actions::workspace::CopyPath),
                cx
            ),
            path!("/repo/Api/Api.csproj")
        );
        assert_eq!(
            copy(
                api_project,
                Box::new(zed_actions::workspace::CopyRelativePath),
                cx
            ),
            path!("Api/Api.csproj")
        );
        assert_eq!(
            copy(
                NodeKey::Folder("/Services".to_string()),
                Box::new(zed_actions::workspace::CopyPath),
                cx
            ),
            "nothing copied",
            "a solution folder is virtual and has no path"
        );

        cx.update(|_, cx| panel.update(cx, |panel, cx| panel.show_view(View::Files, cx)));
        let program = NodeKey::Path(PathBuf::from(path!("/repo/Api/Program.cs")));
        assert_eq!(
            copy(
                program.clone(),
                Box::new(zed_actions::workspace::CopyPath),
                cx
            ),
            path!("/repo/Api/Program.cs")
        );
        assert_eq!(
            copy(
                program,
                Box::new(zed_actions::workspace::CopyRelativePath),
                cx
            ),
            path!("Api/Program.cs")
        );
    }

    /// Clicks the center of the element with `selector` like a user clicking `click_count` times.
    fn click(cx: &mut VisualTestContext, selector: &'static str, click_count: usize) {
        let position = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is not rendered"))
            .center();
        for click_count in 1..=click_count {
            cx.simulate_event(MouseDownEvent {
                position,
                modifiers: gpui::Modifiers::none(),
                button: gpui::MouseButton::Left,
                click_count,
                first_mouse: false,
            });
            cx.simulate_event(gpui::MouseUpEvent {
                position,
                modifiers: gpui::Modifiers::none(),
                button: gpui::MouseButton::Left,
                click_count,
            });
        }
        cx.run_until_parked();
    }

    fn active_path(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<String> {
        workspace.read_with(cx, |workspace, cx| {
            let project_path = workspace.active_item(cx)?.project_path(cx)?;
            Some(project_path.path.as_unix_str().to_string())
        })
    }

    fn solution_explorer_is_focused_and_visible(
        workspace: &Entity<Workspace>,
        panel: &Entity<SolutionExplorer>,
        cx: &mut VisualTestContext,
    ) -> bool {
        let focus_handle = panel.read_with(cx, |panel, _| panel.focus_handle.clone());
        let visible = workspace.read_with(cx, |workspace, cx| {
            let dock = workspace.left_dock().read(cx);
            dock.is_open()
                && dock
                    .visible_panel()
                    .is_some_and(|visible| visible.panel_key() == SOLUTION_EXPLORER_KEY)
        });
        visible && cx.update(|window, cx| focus_handle.contains_focused(window, cx))
    }

    fn visible_entries(
        panel: &Entity<SolutionExplorer>,
        cx: &mut VisualTestContext,
    ) -> Vec<String> {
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
                    let detail = entry
                        .detail
                        .as_ref()
                        .map(|detail| format!(" · {detail}"))
                        .unwrap_or_default();
                    let selected = if panel.view_state().selected.as_ref() == Some(&entry.key) {
                        "  <== selected"
                    } else {
                        ""
                    };
                    format!(
                        "{}{disclosure}{}{detail}{selected}",
                        "  ".repeat(entry.depth),
                        entry.name
                    )
                })
                .collect()
        })
    }
}
