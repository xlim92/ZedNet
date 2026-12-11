//! The branch popup opened from the title bar: repository actions on top, then the
//! Recent, Local and Remote branches, each branch with its own menu of git operations.

use std::{collections::BTreeSet, sync::Arc};

use anyhow::{Result, anyhow};
use collections::HashSet;
use db::kvp::KeyValueStore;
use editor::Editor;
use futures::channel::oneshot;
use fuzzy_nucleo::StringMatchCandidate;
use git::{
    normalize_branch_name,
    repository::{Branch, FetchOptions, GitOperation, UpstreamTracking},
};
use gpui::{
    Action, AnyElement, App, Context, CursorStyle, DismissEvent, DragMoveEvent, Entity,
    EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, ParentElement, Pixels, Point, PromptLevel, Rems, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, Task, WeakEntity, Window,
};
use menu::{Cancel, Confirm};
use picker::{Picker, PickerDelegate, PickerEditorPosition};
use project::{
    git_store::{GitStore, Repository, RepositoryEvent, RepositoryId},
    project_settings::ProjectSettings,
};
use serde::{Deserialize, Serialize};
use settings::{Settings as _, SettingsContent, SettingsStore};
use ui::{
    Checkbox, CommonAnimationExt as _, ContextMenu, HighlightedLabel, KeyBinding, ListItem,
    ListItemSpacing, ListSubHeader, PopoverMenu, PopoverMenuHandle, Tooltip, prelude::*,
};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

use crate::{
    branch_picker::force_delete_prompt_for_branch_delete_error, commit_view::CommitView,
    git_panel::GitPanel,
};
use git_ui_core::notifications::show_error_toast;

const KEY_VALUE_NAMESPACE: &str = "git_branch_popup";
const UPDATE_METHOD_KEY: &str = "update_method";
const DEFAULT_FAVORITE_BRANCHES: &[&str] = &["main", "master", "test"];
const RECENT_BRANCH_LIMIT: usize = 5;

/// Whether "Update Project" last updated the current branch by rebasing (rather than merging).
pub(crate) fn remembered_update_uses_rebase(cx: &App) -> bool {
    KeyValueStore::global(cx)
        .scoped(KEY_VALUE_NAMESPACE)
        .read(UPDATE_METHOD_KEY)
        .log_err()
        .flatten()
        .as_deref()
        == Some("rebase")
}

pub(crate) fn remember_update_uses_rebase(
    rebase: bool,
    cx: &App,
) -> impl Future<Output = Result<()>> + use<> {
    let store = KeyValueStore::global(cx);
    let method = if rebase { "rebase" } else { "merge" };
    async move {
        store
            .scoped(KEY_VALUE_NAMESPACE)
            .write(UPDATE_METHOD_KEY.to_string(), method.to_string())
            .await
    }
}

/// Favorite branches of one repository. `main`, `master` and `test` are favorites until removed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct FavoriteBranches {
    added: BTreeSet<String>,
    removed: BTreeSet<String>,
}

impl FavoriteBranches {
    fn key(repo: &Repository) -> String {
        format!("favorites:{}", repo.work_directory_abs_path.display())
    }

    fn load(repo: &Repository, cx: &App) -> Self {
        KeyValueStore::global(cx)
            .scoped(KEY_VALUE_NAMESPACE)
            .read(&Self::key(repo))
            .log_err()
            .flatten()
            .and_then(|value| serde_json::from_str(&value).log_err())
            .unwrap_or_default()
    }

    fn save(&self, repo: &Repository, cx: &App) {
        let store = KeyValueStore::global(cx);
        let key = Self::key(repo);
        let value = serde_json::to_string(self);
        cx.background_spawn(
            async move { store.scoped(KEY_VALUE_NAMESPACE).write(key, value?).await },
        )
        .detach_and_log_err(cx);
    }

    fn contains(&self, branch: &Branch) -> bool {
        let name = branch.name();
        if self.removed.contains(name) {
            return false;
        }
        if self.added.contains(name) {
            return true;
        }
        DEFAULT_FAVORITE_BRANCHES.contains(&branch_short_name(branch))
    }

    fn toggle(&mut self, branch: &Branch) {
        let name = branch.name().to_string();
        if self.contains(branch) {
            self.added.remove(&name);
            self.removed.insert(name);
        } else {
            self.removed.remove(&name);
            self.added.insert(name);
        }
    }
}

/// The branch name without its remote, e.g. `main` for `origin/main`.
fn branch_short_name(branch: &Branch) -> &str {
    let name = branch.name();
    if branch.is_remote() {
        name.split_once('/')
            .map_or(name, |(_, short_name)| short_name)
    } else {
        name
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PopupAction {
    UpdateProject,
    Commit,
    Push,
    FetchAll,
    AutoFetchAll,
    NewBranch,
    NewWorktree,
    CheckoutRevision,
}

impl PopupAction {
    const ALL: [Self; 8] = [
        Self::UpdateProject,
        Self::Commit,
        Self::Push,
        Self::FetchAll,
        Self::AutoFetchAll,
        Self::NewBranch,
        Self::NewWorktree,
        Self::CheckoutRevision,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::UpdateProject => "Update Project…",
            Self::Commit => "Commit…",
            Self::Push => "Push…",
            Self::FetchAll => "Fetch All",
            Self::AutoFetchAll => "Auto Fetch All",
            Self::NewBranch => "New Branch…",
            Self::NewWorktree => "New Worktree…",
            Self::CheckoutRevision => "Checkout Tag or Revision…",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::UpdateProject => IconName::ArrowDown,
            Self::Commit => IconName::Check,
            Self::Push => IconName::ArrowUp,
            Self::FetchAll | Self::AutoFetchAll => IconName::ArrowCircle,
            Self::NewBranch => IconName::Plus,
            Self::NewWorktree => IconName::GitWorktree,
            Self::CheckoutRevision => IconName::GitCommit,
        }
    }

    /// The action the entry runs, if any; also shown with its key binding.
    fn action(self) -> Option<Box<dyn Action>> {
        match self {
            Self::UpdateProject => Some(Box::new(git::UpdateProject)),
            Self::Commit => Some(Box::new(crate::git_panel::FocusEditor)),
            Self::Push => Some(Box::new(git::Push)),
            Self::FetchAll | Self::AutoFetchAll => None,
            Self::NewBranch => Some(Box::new(git::NewBranch)),
            Self::NewWorktree => Some(Box::new(zed_actions::git::Worktree)),
            Self::CheckoutRevision => Some(Box::new(git::CheckoutRevision)),
        }
    }
}

/// Whether auto-fetch is on and fetches every remote.
fn auto_fetch_all_enabled(cx: &App) -> bool {
    let auto_fetch = ProjectSettings::get_global(cx).git.auto_fetch;
    auto_fetch.enabled && auto_fetch.all_remotes
}

/// Turns periodic `git fetch --all` on or off in the user's settings.
fn set_auto_fetch_all(settings: &mut SettingsContent, enabled: bool) {
    let auto_fetch = settings
        .git
        .get_or_insert_default()
        .auto_fetch
        .get_or_insert_default();
    auto_fetch.enabled = Some(enabled);
    if enabled {
        auto_fetch.all_remotes = Some(true);
    }
}

fn toggle_auto_fetch_all(workspace: &WeakEntity<Workspace>, cx: &mut App) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };
    let fs = workspace.read(cx).app_state().fs.clone();
    let enabled = !auto_fetch_all_enabled(cx);
    settings::update_settings_file(fs, cx, move |settings, _| {
        set_auto_fetch_all(settings, enabled)
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Section {
    Repositories,
    Recent,
    Local,
    Remote,
}

impl Section {
    fn label(self) -> &'static str {
        match self {
            Self::Repositories => "Repositories",
            Self::Recent => "Recent",
            Self::Local => "Local",
            Self::Remote => "Remote",
        }
    }

    fn folders_start_collapsed(self) -> bool {
        self == Self::Remote
    }
}

/// A repository of the project: the opened one or one of its submodules.
#[derive(Clone, Debug, PartialEq)]
struct RepositoryRow {
    id: RepositoryId,
    name: SharedString,
    branch: Option<SharedString>,
    is_current: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum PopupEntry {
    Action(PopupAction),
    Header(Section),
    Repository(RepositoryRow),
    Folder {
        key: SharedString,
        label: SharedString,
        depth: usize,
        collapsed: bool,
    },
    Branch {
        branch: Branch,
        label: SharedString,
        positions: Vec<usize>,
        depth: usize,
        is_favorite: bool,
    },
    NewBranch(String),
}

impl PopupEntry {
    fn is_selectable(&self) -> bool {
        !matches!(self, Self::Header(_))
    }
}

/// What the popup lists, independent of the UI so the grouping can be tested.
struct BranchListing<'a> {
    repositories: &'a [RepositoryRow],
    branches: &'a [Branch],
    recent: &'a [SharedString],
    favorites: &'a FavoriteBranches,
    toggled_folders: &'a HashSet<SharedString>,
}

impl BranchListing<'_> {
    /// Entries without a search query: actions, the repositories when there are several, then
    /// Recent, Local and Remote groups with favorites first and the rest nested by their
    /// `/`-separated prefixes.
    fn entries(&self) -> Vec<PopupEntry> {
        let mut entries = PopupAction::ALL
            .iter()
            .map(|action| PopupEntry::Action(*action))
            .collect::<Vec<_>>();

        if self.repositories.len() > 1 {
            entries.push(PopupEntry::Header(Section::Repositories));
            entries.extend(
                self.repositories
                    .iter()
                    .cloned()
                    .map(PopupEntry::Repository),
            );
        }

        let recent = self
            .recent
            .iter()
            .filter_map(|name| {
                self.branches.iter().find(|branch| {
                    !branch.is_remote() && !branch.is_head && branch.name() == name.as_ref()
                })
            })
            .take(RECENT_BRANCH_LIMIT)
            .collect::<Vec<_>>();
        if !recent.is_empty() {
            entries.push(PopupEntry::Header(Section::Recent));
            entries.extend(recent.into_iter().map(|branch| self.flat_entry(branch)));
        }

        for section in [Section::Local, Section::Remote] {
            let mut branches = self
                .branches
                .iter()
                .filter(|branch| (section == Section::Remote) == branch.is_remote())
                // `origin/HEAD` only points at another remote branch.
                .filter(|branch| !(branch.is_remote() && branch_short_name(branch) == "HEAD"))
                .collect::<Vec<_>>();
            if branches.is_empty() {
                continue;
            }
            branches.sort_by(|a, b| a.name().cmp(b.name()));
            entries.push(PopupEntry::Header(section));
            let (favorites, others): (Vec<_>, Vec<_>) = branches
                .into_iter()
                .partition(|branch| self.favorites.contains(branch));
            entries.extend(favorites.into_iter().map(|branch| self.flat_entry(branch)));
            self.push_tree(section, &others, &mut entries);
        }
        entries
    }

    fn flat_entry(&self, branch: &Branch) -> PopupEntry {
        PopupEntry::Branch {
            branch: branch.clone(),
            label: branch.name().to_string().into(),
            positions: Vec::new(),
            depth: 0,
            is_favorite: self.favorites.contains(branch),
        }
    }

    /// Appends `branches` (sorted by name) as a tree of folders built from name prefixes.
    fn push_tree(&self, section: Section, branches: &[&Branch], entries: &mut Vec<PopupEntry>) {
        let mut open_folders: Vec<String> = Vec::new();
        let mut collapsed_depth: Option<usize> = None;
        for branch in branches {
            let segments = branch.name().split('/').collect::<Vec<_>>();
            let Some((leaf, folders)) = segments.split_last() else {
                continue;
            };
            let shared = open_folders
                .iter()
                .zip(folders.iter())
                .take_while(|(open, folder)| open == folder)
                .count();
            open_folders.truncate(shared);
            if collapsed_depth.is_some_and(|depth| depth >= shared) {
                collapsed_depth = None;
            }
            for (depth, folder) in folders.iter().enumerate().skip(shared) {
                open_folders.push(folder.to_string());
                if collapsed_depth.is_some() {
                    continue;
                }
                let key: SharedString =
                    format!("{}:{}", section.label(), open_folders.join("/")).into();
                let collapsed =
                    section.folders_start_collapsed() != self.toggled_folders.contains(&key);
                entries.push(PopupEntry::Folder {
                    key,
                    label: folder.to_string().into(),
                    depth,
                    collapsed,
                });
                if collapsed {
                    collapsed_depth = Some(depth);
                }
            }
            if collapsed_depth.is_none() {
                entries.push(PopupEntry::Branch {
                    branch: (*branch).clone(),
                    label: leaf.to_string().into(),
                    positions: Vec::new(),
                    depth: folders.len(),
                    is_favorite: false,
                });
            }
        }
    }
}

pub struct BranchPopup {
    picker: Entity<Picker<BranchPopupDelegate>>,
    /// The size the popup opens at, also the smallest it can be resized to.
    default_size: PopupSize,
    size: PopupSize,
    /// Where the pointer was and how big the popup was when a resize handle was pressed.
    resize_start: Option<(Point<Pixels>, PopupSize)>,
    /// Whether a resize handle is being dragged; the new size is saved once it is released.
    is_resizing: bool,
    _subscriptions: Vec<Subscription>,
}

/// The popup's width and its list's max height, in rems, remembered across the app.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct PopupSize {
    width: f32,
    list_height: f32,
}

impl PopupSize {
    const KEY: &str = "size";

    fn load(cx: &App) -> Option<Self> {
        let value = KeyValueStore::global(cx)
            .scoped(KEY_VALUE_NAMESPACE)
            .read(Self::KEY)
            .log_err()??;
        serde_json::from_str(&value).log_err()
    }

    fn save(self, cx: &App) {
        let store = KeyValueStore::global(cx);
        let value = serde_json::to_string(&self);
        cx.background_spawn(async move {
            store
                .scoped(KEY_VALUE_NAMESPACE)
                .write(Self::KEY.to_string(), value?)
                .await
        })
        .detach_and_log_err(cx);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResizeEdge {
    Right,
    Bottom,
    Corner,
}

/// The drag payload of a resize handle.
#[derive(Clone, Copy)]
struct ResizeDrag(ResizeEdge);

struct ResizeDragPreview;

impl Render for ResizeDragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl BranchPopup {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        repository: Option<Entity<Repository>>,
        width: Rems,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let delegate = BranchPopupDelegate {
            workspace,
            git_store: WeakEntity::new_invalid(),
            repo: None,
            branches: Vec::new(),
            recent: Vec::new(),
            favorites: FavoriteBranches::default(),
            toggled_folders: HashSet::default(),
            entries: Vec::new(),
            selected_index: 0,
            branch_menu_handle: PopoverMenuHandle::default(),
            picker: WeakEntity::new_invalid(),
            focus_handle: cx.focus_handle(),
            fetch_task: None,
            _repo_subscription: None,
            _load_recent_branches: Task::ready(()),
        };
        let default_size = PopupSize {
            width: width.0,
            list_height: 36.,
        };
        let size = PopupSize::load(cx).map_or(default_size, |size| PopupSize {
            width: size.width.max(default_size.width),
            list_height: size.list_height.max(default_size.list_height),
        });
        let picker = cx.new(|cx| {
            // The opening width is also the picker's minimum, so open at the default size.
            Picker::list(delegate, window, cx)
                .initial_width(width)
                .max_height(rems(default_size.list_height))
                .show_scrollbar(true)
                .embedded()
        });
        let picker_focus_handle = picker.focus_handle(cx);
        picker.update(cx, |picker, cx| {
            picker.delegate.picker = cx.weak_entity();
            picker.delegate.focus_handle = picker_focus_handle;
            picker.set_size(rems(size.width), rems(size.list_height), cx);
            picker.delegate.set_repository(repository, window, cx);
            picker.refresh(window, cx);
        });

        let subscriptions = vec![
            cx.subscribe(&picker, |_, _, _: &DismissEvent, cx| cx.emit(DismissEvent)),
            // The Auto Fetch All toggle shows the setting it changes.
            cx.observe_global::<SettingsStore>(|this, cx| {
                this.picker.update(cx, |_, cx| cx.notify());
            }),
        ];

        Self {
            picker,
            default_size,
            size,
            resize_start: None,
            is_resizing: false,
            _subscriptions: subscriptions,
        }
    }

    fn resize(
        &mut self,
        event: &DragMoveEvent<ResizeDrag>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((start_position, start_size)) = self.resize_start else {
            return;
        };
        self.is_resizing = true;
        let ResizeDrag(edge) = *event.drag(cx);
        let rem_size = window.rem_size();
        let delta = event.event.position - start_position;
        // Keep the popup inside the window, leaving room for the search bar.
        let viewport = window.viewport_size();
        let max_width = (viewport.width - event.bounds.origin.x) / rem_size - 1.;
        let max_list_height = (viewport.height - event.bounds.origin.y) / rem_size - 5.;
        let mut size = start_size;
        if edge != ResizeEdge::Bottom {
            size.width = (start_size.width + delta.x / rem_size)
                .min(max_width)
                .max(self.default_size.width);
        }
        if edge != ResizeEdge::Right {
            size.list_height = (start_size.list_height + delta.y / rem_size)
                .min(max_list_height)
                .max(self.default_size.list_height);
        }
        if size != self.size {
            self.size = size;
            self.picker.update(cx, |picker, cx| {
                picker.set_size(rems(size.width), rems(size.list_height), cx)
            });
            cx.notify();
        }
    }

    fn render_resize_handle(&self, edge: ResizeEdge, cx: &mut Context<Self>) -> impl IntoElement {
        let id = match edge {
            ResizeEdge::Right => "branch-popup-resize-right",
            ResizeEdge::Bottom => "branch-popup-resize-bottom",
            ResizeEdge::Corner => "branch-popup-resize-corner",
        };
        let corner_size = px(12.);
        let edge_size = px(6.);
        let handle = div()
            .id(id)
            .debug_selector(move || id.into())
            .absolute()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.resize_start = Some((event.position, this.size));
                    cx.stop_propagation();
                }),
            )
            .on_drag(ResizeDrag(edge), |_, _, _, cx| {
                cx.stop_propagation();
                cx.new(|_| ResizeDragPreview)
            });
        match edge {
            ResizeEdge::Right => handle
                .top_0()
                .right_0()
                .bottom(corner_size)
                .w(edge_size)
                .cursor(CursorStyle::ResizeLeftRight),
            ResizeEdge::Bottom => handle
                .left_0()
                .bottom_0()
                .right(corner_size)
                .h(edge_size)
                .cursor(CursorStyle::ResizeUpDown),
            ResizeEdge::Corner => handle
                .right_0()
                .bottom_0()
                .size(corner_size)
                .cursor(CursorStyle::ResizeUpLeftDownRight),
        }
    }

    fn branch_menu_open(&self, cx: &App) -> bool {
        self.picker
            .read(cx)
            .delegate
            .branch_menu_handle
            .is_deployed()
    }
}

impl EventEmitter<DismissEvent> for BranchPopup {}
impl ModalView for BranchPopup {}

impl Focusable for BranchPopup {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for BranchPopup {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A finished resize is remembered for the next time any branch popup opens.
        if self.is_resizing && !cx.has_active_drag() {
            self.is_resizing = false;
            self.resize_start = None;
            self.size.save(cx);
        }
        v_flex()
            .key_context("GitBranchPopup")
            .relative()
            .occlude()
            .elevation_3(cx)
            .overflow_hidden()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.branch_menu_open(cx) {
                    cx.emit(DismissEvent);
                }
            }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_drag_move(cx.listener(Self::resize))
            .child(self.picker.clone())
            .child(self.render_resize_handle(ResizeEdge::Right, cx))
            .child(self.render_resize_handle(ResizeEdge::Bottom, cx))
            .child(self.render_resize_handle(ResizeEdge::Corner, cx))
    }
}

pub struct BranchPopupDelegate {
    workspace: WeakEntity<Workspace>,
    /// Lists the project's repositories; the workspace may be mid-update when the popup opens.
    git_store: WeakEntity<GitStore>,
    repo: Option<Entity<Repository>>,
    branches: Vec<Branch>,
    recent: Vec<SharedString>,
    favorites: FavoriteBranches,
    toggled_folders: HashSet<SharedString>,
    entries: Vec<PopupEntry>,
    selected_index: usize,
    branch_menu_handle: PopoverMenuHandle<ContextMenu>,
    picker: WeakEntity<Picker<Self>>,
    /// The picker's focus handle; the picker itself cannot be read while it renders its rows.
    focus_handle: FocusHandle,
    /// A running `git fetch --all`; the popup stays open to show the updated branches.
    fetch_task: Option<Task<()>>,
    _repo_subscription: Option<Subscription>,
    _load_recent_branches: Task<()>,
}

impl BranchPopupDelegate {
    /// Shows `repo`'s branches, keeping them up to date while the popup is open.
    fn set_repository(
        &mut self,
        repo: Option<Entity<Repository>>,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let (branches, favorites) = repo
            .as_ref()
            .map(|repo| {
                let repo = repo.read(cx);
                (repo.branch_list.to_vec(), FavoriteBranches::load(repo, cx))
            })
            .unwrap_or_default();
        if let Some(git_store) = repo.as_ref().and_then(|repo| repo.read(cx).git_store()) {
            self.git_store = git_store.downgrade();
        }
        self.branches = branches;
        self.favorites = favorites;
        self.recent = Vec::new();
        self.toggled_folders.clear();
        self.selected_index = 0;
        self.fetch_task = None;
        self._repo_subscription = repo.as_ref().map(|repo| {
            cx.subscribe_in(repo, window, |picker, repo, event, window, cx| {
                if matches!(event, RepositoryEvent::BranchListChanged) {
                    picker.delegate.branches = repo.read(cx).branch_list.to_vec();
                    picker.refresh(window, cx);
                }
            })
        });
        let recent_branches = repo
            .as_ref()
            .map(|repo| repo.update(cx, |repo, _| repo.recent_branches(RECENT_BRANCH_LIMIT * 2)));
        self._load_recent_branches = cx.spawn_in(window, async move |picker, cx| {
            let Some(recent_branches) = recent_branches else {
                return;
            };
            let Some(recent) = recent_branches
                .await
                .ok()
                .and_then(|recent| recent.log_err())
            else {
                return;
            };
            picker
                .update_in(cx, |picker, window, cx| {
                    picker.delegate.recent = recent;
                    picker.refresh(window, cx);
                })
                .log_err();
        });
        self.repo = repo;
    }

    /// Makes the repository active, so the actions and the title bar work with it too.
    fn switch_repository(
        &mut self,
        id: RepositoryId,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let Some(repo) = self
            .git_store
            .upgrade()
            .and_then(|git_store| git_store.read(cx).repositories().get(&id).cloned())
        else {
            return;
        };
        repo.update(cx, |repo, cx| repo.set_as_active_repository(cx));
        self.set_repository(Some(repo), window, cx);
        cx.defer_in(window, |picker, window, cx| picker.refresh(window, cx));
    }

    /// The project's repositories, a submodule being a repository of its own, by path.
    fn repository_rows(&self, cx: &App) -> Vec<RepositoryRow> {
        let Some(git_store) = self.git_store.upgrade() else {
            return Vec::new();
        };
        let current = self.repo.as_ref().map(|repo| repo.read(cx).id);
        let mut repositories = git_store
            .read(cx)
            .repositories()
            .values()
            .map(|repo| repo.read(cx))
            .collect::<Vec<_>>();
        repositories.sort_by(|a, b| a.work_directory_abs_path.cmp(&b.work_directory_abs_path));
        repositories
            .into_iter()
            .map(|repo| RepositoryRow {
                id: repo.id,
                name: repo
                    .work_directory_abs_path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| repo.work_directory_abs_path.display().to_string())
                    .into(),
                branch: repo
                    .branch
                    .as_ref()
                    .map(|branch| branch.name().to_string().into()),
                is_current: Some(repo.id) == current,
            })
            .collect()
    }

    fn current_branch_name(&self, cx: &App) -> Option<SharedString> {
        let repo = self.repo.as_ref()?.read(cx);
        repo.branch.as_ref().map(|branch| branch.ref_name.clone())
    }

    fn toggle_folder(
        &mut self,
        key: &SharedString,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        if !self.toggled_folders.remove(key) {
            self.toggled_folders.insert(key.clone());
        }
        cx.defer_in(window, |picker, window, cx| picker.refresh(window, cx));
    }

    fn run_action(
        &mut self,
        action: PopupAction,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        match action.action() {
            Some(action) => {
                window.dispatch_action(action, cx);
                cx.emit(DismissEvent);
            }
            None if action == PopupAction::FetchAll => self.fetch_all(window, cx),
            None => toggle_auto_fetch_all(&self.workspace, cx),
        }
    }

    fn fetch_all(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if self.fetch_task.is_some() {
            return;
        }
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let askpass = crate::git_panel::askpass_delegate(
            self.workspace.clone(),
            "git fetch --all",
            window,
            cx,
        );
        let fetch = repo.update(cx, |repo, cx| {
            repo.fetch(FetchOptions::All, Some(askpass), cx)
        });
        let workspace = self.workspace.clone();
        self.fetch_task = Some(cx.spawn(async move |picker, cx| {
            let result = fetch
                .await
                .unwrap_or_else(|_| Err(anyhow!("The git operation was canceled")));
            if let Err(error) = result
                && let Some(workspace) = workspace.upgrade()
            {
                cx.update(|cx| show_error_toast(workspace, "fetch --all", error, cx));
            }
            picker
                .update(cx, |picker, cx| {
                    picker.delegate.fetch_task = None;
                    cx.notify();
                })
                .log_err();
        }));
        cx.notify();
    }

    fn create_branch(&self, name: String, cx: &mut Context<Picker<Self>>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let name = normalize_branch_name(&name);
        let job = repo.update(cx, |repo, _| repo.create_branch(name.clone(), None));
        report_git_error(self.workspace.clone(), format!("switch -c {name}"), job, cx);
        cx.emit(DismissEvent);
    }

    fn checkout(&self, branch: &Branch, cx: &mut Context<Picker<Self>>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let name = branch.name().to_string();
        let job = repo.update(cx, |repo, _| repo.change_branch(name.clone()));
        report_git_error(self.workspace.clone(), format!("switch {name}"), job, cx);
        cx.emit(DismissEvent);
    }

    fn render_branch_menu_trigger(&self, ix: usize, selected: bool) -> AnyElement {
        let Some(PopupEntry::Branch { branch, .. }) = self.entries.get(ix) else {
            return div().into_any_element();
        };
        let trigger = IconButton::new(("branch-menu", ix), IconName::ChevronRight)
            .icon_size(IconSize::Small)
            .icon_color(Color::Muted);
        if !selected {
            return trigger.into_any_element();
        }
        let menu_builder = BranchMenuBuilder {
            branch: branch.clone(),
            repo: self.repo.clone(),
            workspace: self.workspace.clone(),
            picker: self.picker.clone(),
            is_favorite: self.favorites.contains(branch),
            remote_branches: self
                .branches
                .iter()
                .filter(|branch| branch.is_remote() && branch_short_name(branch) != "HEAD")
                .map(|branch| SharedString::from(branch.name().to_string()))
                .collect(),
        };
        PopoverMenu::new(("branch-menu-popover", ix))
            .with_handle(self.branch_menu_handle.clone())
            .trigger(trigger)
            .anchor(gpui::Anchor::TopLeft)
            .attach(gpui::Anchor::TopRight)
            .menu(move |window, cx| Some(menu_builder.build(window, cx)))
            .into_any_element()
    }
}

impl PickerDelegate for BranchPopupDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "git branch popup"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Search for branches and actions…".into()
    }

    fn editor_position(&self) -> PickerEditorPosition {
        PickerEditorPosition::Start
    }

    fn match_count(&self) -> usize {
        self.entries.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = ix;
    }

    fn can_select(&self, ix: usize, _: &mut Window, _: &mut Context<Picker<Self>>) -> bool {
        self.entries.get(ix).is_some_and(PopupEntry::is_selectable)
    }

    fn has_another_open_menu(&self, _window: &Window, _cx: &App) -> bool {
        self.branch_menu_handle.is_deployed()
    }

    fn searchbar_trailer(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let fetch_button = if self.fetch_task.is_some() {
            Icon::new(IconName::ArrowCircle)
                .size(IconSize::Small)
                .color(Color::Muted)
                .with_rotate_animation(2)
                .into_any_element()
        } else {
            IconButton::new("fetch-all", IconName::ArrowCircle)
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text("Fetch All (git fetch --all)"))
                .on_click(cx.listener(|picker, _, window, cx| {
                    picker.delegate.fetch_all(window, cx);
                }))
                .into_any_element()
        };
        let workspace = self.workspace.clone();
        Some(
            h_flex()
                .gap_2()
                .child(fetch_button)
                .child(
                    Checkbox::new("auto-fetch-all", auto_fetch_all_enabled(cx).into())
                        .label("Auto Fetch")
                        .label_size(LabelSize::Small)
                        .on_click(move |_, _, cx| toggle_auto_fetch_all(&workspace, cx)),
                )
                .into_any_element(),
        )
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.trim().to_string();
        let repositories = self.repository_rows(cx);
        if query.is_empty() {
            self.entries = BranchListing {
                repositories: &repositories,
                branches: &self.branches,
                recent: &self.recent,
                favorites: &self.favorites,
                toggled_folders: &self.toggled_folders,
            }
            .entries();
            self.selected_index = self
                .selected_index
                .min(self.entries.len().saturating_sub(1));
            if !self
                .entries
                .get(self.selected_index)
                .is_some_and(PopupEntry::is_selectable)
            {
                self.selected_index = 0;
            }
            return Task::ready(());
        }

        let branches = self
            .branches
            .iter()
            .filter(|branch| !(branch.is_remote() && branch_short_name(branch) == "HEAD"))
            .cloned()
            .collect::<Vec<_>>();
        let favorites = self.favorites.clone();
        cx.spawn_in(window, async move |picker, cx| {
            let candidates = branches
                .iter()
                .enumerate()
                .map(|(ix, branch)| StringMatchCandidate::new(ix, branch.name()))
                .collect::<Vec<_>>();
            let matches = fuzzy_nucleo::match_strings_async(
                &candidates,
                &query,
                fuzzy_nucleo::StringMatchOptions {
                    max_results: fuzzy_nucleo::MaxResults::limit::<10_000>(),
                    ..Default::default()
                },
                cx.background_executor().clone(),
            )
            .await;

            let mut entries = Vec::new();
            if repositories.len() > 1 {
                let query = query.to_lowercase();
                let matching = repositories
                    .into_iter()
                    .filter(|repo| repo.name.to_lowercase().contains(&query))
                    .collect::<Vec<_>>();
                if !matching.is_empty() {
                    entries.push(PopupEntry::Header(Section::Repositories));
                    entries.extend(matching.into_iter().map(PopupEntry::Repository));
                }
            }
            for section in [Section::Local, Section::Remote] {
                let mut section_matches = matches
                    .iter()
                    .filter(|candidate| {
                        branches[candidate.candidate_id].is_remote() == (section == Section::Remote)
                    })
                    .peekable();
                if section_matches.peek().is_none() {
                    continue;
                }
                entries.push(PopupEntry::Header(section));
                entries.extend(section_matches.map(|candidate| {
                    let branch = &branches[candidate.candidate_id];
                    PopupEntry::Branch {
                        branch: branch.clone(),
                        label: branch.name().to_string().into(),
                        positions: candidate.positions.clone(),
                        depth: 0,
                        is_favorite: favorites.contains(branch),
                    }
                }));
            }
            let normalized_query = normalize_branch_name(&query);
            if !branches
                .iter()
                .any(|branch| !branch.is_remote() && branch.name() == normalized_query)
            {
                entries.push(PopupEntry::NewBranch(normalized_query));
            }

            picker
                .update(cx, |picker, _| {
                    let delegate = &mut picker.delegate;
                    delegate.selected_index = entries
                        .iter()
                        .position(PopupEntry::is_selectable)
                        .unwrap_or(0);
                    delegate.entries = entries;
                })
                .log_err();
        })
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(entry) = self.entries.get(self.selected_index).cloned() else {
            return;
        };
        match entry {
            PopupEntry::Action(action) => self.run_action(action, window, cx),
            PopupEntry::Header(_) => {}
            PopupEntry::Repository(repo) => self.switch_repository(repo.id, window, cx),
            PopupEntry::Folder { key, .. } => self.toggle_folder(&key, window, cx),
            PopupEntry::Branch { branch, .. } => {
                if secondary {
                    self.checkout(&branch, cx);
                } else {
                    self.branch_menu_handle.show(window, cx);
                }
            }
            PopupEntry::NewBranch(name) => self.create_branch(name, cx),
        }
    }

    fn select_child(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<String> {
        match self.entries.get(self.selected_index).cloned() {
            Some(PopupEntry::Branch { .. }) => self.branch_menu_handle.show(window, cx),
            Some(PopupEntry::Repository(repo)) => self.switch_repository(repo.id, window, cx),
            Some(PopupEntry::Folder {
                key,
                collapsed: true,
                ..
            }) => self.toggle_folder(&key, window, cx),
            _ => {}
        }
        None
    }

    fn select_parent(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<String> {
        if let Some(PopupEntry::Folder {
            key,
            collapsed: false,
            ..
        }) = self.entries.get(self.selected_index).cloned()
        {
            self.toggle_folder(&key, window, cx);
        }
        None
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let entry = self.entries.get(ix)?;
        let indent = |depth: usize| div().w(rems(1. * depth as f32)).flex_none();
        let element = match entry {
            PopupEntry::Header(section) => div()
                .pt_1()
                .when(ix > 0, |this| {
                    this.mt_1()
                        .border_t_1()
                        .border_color(cx.theme().colors().border_variant)
                })
                .child(ListSubHeader::new(section.label()).inset(true))
                .into_any_element(),
            PopupEntry::Repository(repo) => ListItem::new(("branch-popup-repository", ix))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(
                    Icon::new(IconName::FileGit)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .min_w_0()
                        .child(Label::new(repo.name.clone()))
                        .when_some(repo.branch.clone(), |this, branch| {
                            this.child(Label::new(branch).color(Color::Muted).truncate())
                        }),
                )
                .end_slot::<AnyElement>(repo.is_current.then(|| {
                    Icon::new(IconName::Check)
                        .size(IconSize::Small)
                        .color(Color::Accent)
                        .into_any_element()
                }))
                .into_any_element(),
            PopupEntry::Action(action) => {
                let end_slot = match action {
                    PopupAction::FetchAll if self.fetch_task.is_some() => Some(
                        Icon::new(IconName::ArrowCircle)
                            .size(IconSize::Small)
                            .color(Color::Muted)
                            .with_rotate_animation(2)
                            .into_any_element(),
                    ),
                    PopupAction::AutoFetchAll => auto_fetch_all_enabled(cx).then(|| {
                        Icon::new(IconName::Check)
                            .size(IconSize::Small)
                            .color(Color::Accent)
                            .into_any_element()
                    }),
                    _ => action.action().map(|action| {
                        KeyBinding::for_action_in(action.as_ref(), &self.focus_handle, cx)
                            .size(rems_from_px(12_f32))
                            .into_any_element()
                    }),
                };
                ListItem::new(("branch-popup-action", ix))
                    .inset(true)
                    .spacing(ListItemSpacing::Sparse)
                    .toggle_state(selected)
                    .start_slot(
                        Icon::new(action.icon())
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(Label::new(action.label()))
                    .end_slot::<AnyElement>(end_slot)
                    .into_any_element()
            }
            PopupEntry::Folder {
                label,
                depth,
                collapsed,
                ..
            } => ListItem::new(("branch-popup-folder", ix))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    h_flex()
                        .gap_1()
                        .child(indent(*depth))
                        .child(
                            Icon::new(if *collapsed {
                                IconName::ChevronRight
                            } else {
                                IconName::ChevronDown
                            })
                            .size(IconSize::Small)
                            .color(Color::Muted),
                        )
                        .child(
                            Icon::new(IconName::Folder)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .child(Label::new(label.clone())),
                )
                .into_any_element(),
            PopupEntry::Branch {
                branch,
                label,
                positions,
                depth,
                is_favorite,
            } => {
                let is_current = self
                    .current_branch_name(cx)
                    .is_some_and(|current| current == branch.ref_name);
                let tracking = branch
                    .upstream
                    .as_ref()
                    .and_then(|upstream| match upstream.tracking {
                        UpstreamTracking::Tracked(status) => Some(status),
                        UpstreamTracking::Gone => None,
                    })
                    .filter(|status| status.ahead > 0 || status.behind > 0);
                let upstream_name = branch.upstream.as_ref().map(|upstream| {
                    upstream
                        .ref_name
                        .strip_prefix("refs/remotes/")
                        .unwrap_or(&upstream.ref_name)
                        .to_string()
                });
                ListItem::new(("branch-popup-branch", ix))
                    .inset(true)
                    .spacing(ListItemSpacing::Sparse)
                    .toggle_state(selected)
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_1p5()
                            .child(indent(*depth))
                            .child(
                                Icon::new(if *is_favorite {
                                    IconName::Star
                                } else if is_current {
                                    IconName::Check
                                } else {
                                    IconName::GitBranch
                                })
                                .size(IconSize::Small)
                                .color(if *is_favorite {
                                    Color::Warning
                                } else if is_current {
                                    Color::Accent
                                } else {
                                    Color::Muted
                                }),
                            )
                            .child(
                                HighlightedLabel::new(label.clone(), positions.clone())
                                    .single_line()
                                    .truncate(),
                            )
                            .when_some(tracking, |this, status| {
                                this.when(status.behind > 0, |this| {
                                    this.child(
                                        Label::new(format!("↙{}", status.behind))
                                            .size(LabelSize::Small)
                                            .color(Color::Accent),
                                    )
                                })
                                .when(status.ahead > 0, |this| {
                                    this.child(
                                        Label::new(format!("↗{}", status.ahead))
                                            .size(LabelSize::Small)
                                            .color(Color::Success),
                                    )
                                })
                            })
                            .when_some(upstream_name.filter(|_| *depth == 0), |this, upstream| {
                                this.child(
                                    Label::new(upstream)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .single_line()
                                        .truncate(),
                                )
                            }),
                    )
                    .end_slot(self.render_branch_menu_trigger(ix, selected))
                    .into_any_element()
            }
            PopupEntry::NewBranch(name) => ListItem::new(("branch-popup-new-branch", ix))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(
                    Icon::new(IconName::Plus)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(Label::new(format!("Create Branch \"{name}\"")))
                .into_any_element(),
        };
        Some(element)
    }
}

/// Builds the menu of operations on one branch.
struct BranchMenuBuilder {
    branch: Branch,
    repo: Option<Entity<Repository>>,
    workspace: WeakEntity<Workspace>,
    picker: WeakEntity<Picker<BranchPopupDelegate>>,
    is_favorite: bool,
    remote_branches: Vec<SharedString>,
}

impl BranchMenuBuilder {
    fn build(&self, window: &mut Window, cx: &mut App) -> Entity<ContextMenu> {
        let branch = self.branch.clone();
        let name: SharedString = branch.name().to_string().into();
        let current = self
            .repo
            .as_ref()
            .and_then(|repo| repo.read(cx).branch.clone());
        let current_name: SharedString = current
            .as_ref()
            .map_or("HEAD".into(), |current| current.name().to_string().into());
        let is_current = current
            .as_ref()
            .is_some_and(|current| current.ref_name == branch.ref_name);
        let is_remote = branch.is_remote();
        let has_upstream = branch
            .upstream
            .as_ref()
            .is_some_and(|upstream| upstream.is_remote());
        let current_upstream = branch.upstream.as_ref().map(|upstream| {
            SharedString::from(
                upstream
                    .ref_name
                    .strip_prefix("refs/remotes/")
                    .unwrap_or(&upstream.ref_name)
                    .to_string(),
            )
        });
        let remote_branches = self.remote_branches.clone();
        let is_favorite = self.is_favorite;
        let run = BranchMenuRunner {
            repo: self.repo.clone(),
            workspace: self.workspace.clone(),
            picker: self.picker.clone(),
        };

        ContextMenu::build(window, cx, move |menu, _, _| {
            let menu = menu.header(name.clone());
            let menu = if is_current {
                menu
            } else {
                menu.entry("Checkout", None, {
                    let run = run.clone();
                    let name = name.clone();
                    move |_, cx| {
                        run.job(format!("switch {name}"), cx, |repo, _| {
                            repo.change_branch(name.to_string())
                        })
                    }
                })
            };
            let menu = menu
                .entry(format!("New Branch from '{name}'…"), None, {
                    let run = run.clone();
                    let name = name.clone();
                    move |window, cx| run.new_branch_from(name.clone(), window, cx)
                })
                .entry("Show Diff with Working Tree", None, {
                    let run = run.clone();
                    let name = name.clone();
                    move |window, cx| {
                        run.show_diff(
                            name.to_string(),
                            None,
                            format!("{name} ↔ Working Tree"),
                            window,
                            cx,
                        )
                    }
                });
            let menu = if is_current {
                menu
            } else {
                menu.entry(format!("Compare with '{current_name}'"), None, {
                    let run = run.clone();
                    let name = name.clone();
                    let current_name = current_name.clone();
                    move |window, cx| {
                        run.show_diff(
                            current_name.to_string(),
                            Some(name.to_string()),
                            format!("{current_name} ↔ {name}"),
                            window,
                            cx,
                        )
                    }
                })
                .separator()
                .entry(format!("Rebase '{current_name}' onto '{name}'"), None, {
                    let run = run.clone();
                    let name = name.clone();
                    move |_, cx| {
                        run.job(format!("rebase {name}"), cx, |repo, _| {
                            repo.start_operation(GitOperation::Rebase, name.to_string())
                        })
                    }
                })
                .entry(format!("Merge '{name}' into '{current_name}'"), None, {
                    let run = run.clone();
                    let name = name.clone();
                    move |_, cx| {
                        run.job(format!("merge {name}"), cx, |repo, _| {
                            repo.start_operation(GitOperation::Merge, name.to_string())
                        })
                    }
                })
            };
            let menu = menu
                .separator()
                .entry(format!("New Worktree from '{name}'…"), None, {
                    let branch = branch.clone();
                    move |window, cx| {
                        let branch_target = match branch.remote_name() {
                            Some(remote_name) => {
                                zed_actions::NewWorktreeBranchTarget::RemoteBranch {
                                    remote_name: remote_name.to_string(),
                                    branch_name: branch_short_name(&branch).to_string(),
                                }
                            }
                            None => zed_actions::NewWorktreeBranchTarget::ExistingBranch {
                                name: branch.name().to_string(),
                            },
                        };
                        window.dispatch_action(
                            Box::new(zed_actions::CreateWorktree {
                                worktree_name: None,
                                branch_target,
                            }),
                            cx,
                        );
                    }
                });
            let menu = if is_remote {
                menu
            } else {
                let menu = if is_current || has_upstream {
                    menu.entry("Update", None, {
                        let run = run.clone();
                        let branch = branch.clone();
                        move |window, cx| {
                            run.with_git_panel(window, cx, |panel, window, cx| {
                                if is_current {
                                    panel.update_project(window, cx);
                                } else {
                                    panel.update_branch(branch.clone(), window, cx);
                                }
                            })
                        }
                    })
                } else {
                    menu
                };
                menu.entry("Push…", None, {
                    let run = run.clone();
                    let branch = branch.clone();
                    move |window, cx| {
                        run.with_git_panel(window, cx, |panel, window, cx| {
                            panel.push_branch(branch.clone(), false, false, window, cx);
                        })
                    }
                })
                .submenu("Tracked Branch", {
                    let run = run.clone();
                    let name = name.clone();
                    let remote_branches = remote_branches.clone();
                    let current_upstream = current_upstream.clone();
                    move |mut menu, _, _| {
                        menu = menu.toggleable_entry(
                            "None",
                            current_upstream.is_none(),
                            IconPosition::Start,
                            None,
                            {
                                let run = run.clone();
                                let name = name.clone();
                                move |_, cx| {
                                    run.job(
                                        format!("branch --unset-upstream {name}"),
                                        cx,
                                        |repo, _| repo.set_upstream(name.to_string(), None),
                                    )
                                }
                            },
                        );
                        for remote_branch in &remote_branches {
                            let is_tracked = current_upstream.as_ref() == Some(remote_branch);
                            menu = menu.toggleable_entry(
                                remote_branch.clone(),
                                is_tracked,
                                IconPosition::Start,
                                None,
                                {
                                    let run = run.clone();
                                    let name = name.clone();
                                    let remote_branch = remote_branch.clone();
                                    move |_, cx| {
                                        run.job(
                                            format!(
                                                "branch --set-upstream-to {remote_branch} {name}"
                                            ),
                                            cx,
                                            |repo, _| {
                                                repo.set_upstream(
                                                    name.to_string(),
                                                    Some(remote_branch.to_string()),
                                                )
                                            },
                                        )
                                    }
                                },
                            );
                        }
                        menu
                    }
                })
                .entry("Rename…", None, {
                    let run = run.clone();
                    let name = name.clone();
                    move |window, cx| {
                        run.dismiss(cx);
                        run.workspace
                            .update(cx, |workspace, cx| {
                                crate::rename_branch(workspace, Some(name.to_string()), window, cx)
                            })
                            .log_err();
                    }
                })
            };
            let menu = menu.separator().entry(
                if is_favorite {
                    "Remove from Favorites"
                } else {
                    "Add to Favorites"
                },
                None,
                {
                    let run = run.clone();
                    let branch = branch.clone();
                    move |window, cx| run.toggle_favorite(&branch, window, cx)
                },
            );
            if is_current {
                menu
            } else {
                menu.entry(
                    if is_remote {
                        "Delete Local Tracking Branch"
                    } else {
                        "Delete"
                    },
                    None,
                    move |window, cx| run.delete(branch.clone(), window, cx),
                )
            }
        })
    }
}

/// Runs the operations picked from a branch menu and closes the popup.
#[derive(Clone)]
struct BranchMenuRunner {
    repo: Option<Entity<Repository>>,
    workspace: WeakEntity<Workspace>,
    picker: WeakEntity<Picker<BranchPopupDelegate>>,
}

impl BranchMenuRunner {
    fn dismiss(&self, cx: &mut App) {
        self.picker
            .update(cx, |_, cx| cx.emit(DismissEvent))
            .log_err();
    }

    fn job(
        &self,
        command: String,
        cx: &mut App,
        job: impl FnOnce(&mut Repository, &mut Context<Repository>) -> oneshot::Receiver<Result<()>>,
    ) {
        self.dismiss(cx);
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let job = repo.update(cx, job);
        report_git_error(self.workspace.clone(), command, job, cx);
    }

    fn with_git_panel(
        &self,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&mut GitPanel, &mut Window, &mut Context<GitPanel>),
    ) {
        self.dismiss(cx);
        let Some(panel) = self
            .workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).panel::<GitPanel>(cx))
        else {
            return;
        };
        panel.update(cx, |panel, cx| f(panel, window, cx));
    }

    fn new_branch_from(&self, base: SharedString, window: &mut Window, cx: &mut App) {
        self.dismiss(cx);
        let Some(repo) = self.repo.clone() else {
            return;
        };
        self.workspace
            .update(cx, |workspace, cx| {
                open_new_branch_modal(workspace, repo, Some(base), window, cx)
            })
            .log_err();
    }

    fn show_diff(
        &self,
        base: String,
        head: Option<String>,
        title: String,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.dismiss(cx);
        let Some(repo) = self.repo.as_ref() else {
            return;
        };
        CommitView::open_revision_diff(
            base,
            head,
            title.into(),
            None,
            repo.downgrade(),
            self.workspace.clone(),
            window,
            cx,
        );
    }

    fn toggle_favorite(&self, branch: &Branch, window: &mut Window, cx: &mut App) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        self.picker
            .update(cx, |picker, cx| {
                picker.delegate.favorites.toggle(branch);
                picker.delegate.favorites.save(repo.read(cx), cx);
                picker.refresh(window, cx);
            })
            .log_err();
    }

    fn delete(&self, branch: Branch, window: &mut Window, cx: &mut App) {
        self.dismiss(cx);
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let workspace = self.workspace.clone();
        let is_remote = branch.is_remote();
        let name = branch.name().to_string();
        window
            .spawn(cx, async move |cx| {
                let first_attempt = repo
                    .update(cx, |repo, _| {
                        repo.delete_branch(is_remote, name.clone(), false)
                    })
                    .await?;
                let Err(error) = first_attempt else {
                    return anyhow::Ok(());
                };
                let force_prompt = (!is_remote)
                    .then(|| force_delete_prompt_for_branch_delete_error(&error, &name))
                    .flatten();
                let result = match force_prompt {
                    Some(prompt) => {
                        let answer = cx.update(|window, cx| {
                            window.prompt(
                                PromptLevel::Warning,
                                &prompt,
                                None,
                                &["Force Delete", "Cancel"],
                                cx,
                            )
                        })?;
                        if answer.await != Ok(0) {
                            return Ok(());
                        }
                        repo.update(cx, |repo, _| {
                            repo.delete_branch(is_remote, name.clone(), true)
                        })
                        .await?
                    }
                    None => Err(error),
                };
                if let Err(error) = result
                    && let Some(workspace) = workspace.upgrade()
                {
                    cx.update(|_, cx| {
                        show_error_toast(workspace, format!("branch -d {name}"), error, cx)
                    })?;
                }
                Ok(())
            })
            .detach_and_log_err(cx);
    }
}

/// Shows a toast when `job` fails.
fn report_git_error(
    workspace: WeakEntity<Workspace>,
    command: String,
    job: oneshot::Receiver<Result<()>>,
    cx: &mut App,
) {
    cx.spawn(async move |cx| {
        let result = job
            .await
            .unwrap_or_else(|_| Err(anyhow!("The git operation was canceled")));
        if let Err(error) = result
            && let Some(workspace) = workspace.upgrade()
        {
            cx.update(|cx| show_error_toast(workspace, command, error, cx));
        }
    })
    .detach();
}

/// Opens a modal asking for the name of a branch created from `base` (the current branch
/// when `None`) and checked out.
pub(crate) fn open_new_branch_modal(
    workspace: &mut Workspace,
    repo: Entity<Repository>,
    base: Option<SharedString>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let workspace_handle = cx.weak_entity();
    workspace.toggle_modal(window, cx, |window, cx| {
        NewBranchModal::new(repo, base, workspace_handle, window, cx)
    });
}

struct NewBranchModal {
    base: Option<SharedString>,
    editor: Entity<Editor>,
    repo: Entity<Repository>,
    workspace: WeakEntity<Workspace>,
    _editor_subscription: Subscription,
}

impl NewBranchModal {
    fn new(
        repo: Entity<Repository>,
        base: Option<SharedString>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("New branch name…", window, cx);
            editor
        });
        let editor_subscription = cx.subscribe(&editor, |_, _, event, cx| {
            if let editor::EditorEvent::BufferEdited = event {
                cx.notify();
            }
        });
        Self {
            base,
            editor,
            repo,
            workspace,
            _editor_subscription: editor_subscription,
        }
    }

    fn cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &Confirm, _: &mut Window, cx: &mut Context<Self>) {
        let name = normalize_branch_name(&self.editor.read(cx).text(cx));
        if name.is_empty() {
            return;
        }
        let base = self.base.as_ref().map(ToString::to_string);
        let command = match &base {
            Some(base) => format!("switch -c {name} {base}"),
            None => format!("switch -c {name}"),
        };
        let job = self
            .repo
            .update(cx, |repo, _| repo.create_branch(name, base));
        report_git_error(self.workspace.clone(), command, job, cx);
        cx.emit(DismissEvent);
    }

    fn title(&self, repo: &Repository) -> String {
        match &self.base {
            Some(base) => format!("New Branch from '{base}'"),
            None => match &repo.branch {
                Some(branch) => format!("New Branch from '{}'", branch.name()),
                None => "New Branch".to_string(),
            },
        }
    }
}

impl EventEmitter<DismissEvent> for NewBranchModal {}
impl ModalView for NewBranchModal {}

impl Focusable for NewBranchModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for NewBranchModal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let name = normalize_branch_name(&self.editor.read(cx).text(cx));
        let title = self.title(self.repo.read(cx));
        v_flex()
            .key_context("NewBranchModal")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .elevation_2(cx)
            .w(rems(34.))
            .child(
                h_flex()
                    .px_3()
                    .pt_2()
                    .pb_1()
                    .w_full()
                    .gap_1p5()
                    .child(Icon::new(IconName::GitBranch).size(IconSize::XSmall))
                    .child(Headline::new(title).size(HeadlineSize::XSmall)),
            )
            .child(
                v_flex()
                    .px_3()
                    .pb_3()
                    .w_full()
                    .gap_2()
                    .child(self.editor.clone())
                    .child(
                        Label::new(name)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .single_line()
                            .truncate(),
                    ),
            )
    }
}

/// What the revision picker does with the picked revision.
#[derive(Clone)]
pub(crate) enum RevisionPickerPurpose {
    /// Check the revision out with a detached HEAD.
    Checkout,
    /// Show how the file changed between the revision and the working tree.
    CompareFile(git::repository::RepoPath),
}

/// Opens a picker of tags and branches that also accepts any revision typed into it.
pub(crate) fn open_revision_picker(
    workspace: &mut Workspace,
    repo: Entity<Repository>,
    purpose: RevisionPickerPurpose,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let tags = repo.update(cx, |repo, _| repo.tags());
    let branches = repo
        .read(cx)
        .branch_list
        .iter()
        .map(|branch| SharedString::from(branch.name().to_string()))
        .collect::<Vec<_>>();
    let workspace_handle = cx.weak_entity();
    workspace.toggle_modal(window, cx, |window, cx| {
        let delegate = RevisionPickerDelegate {
            repo,
            workspace: workspace_handle,
            purpose,
            revisions: branches,
            matches: Vec::new(),
            selected_index: 0,
        };
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx));
        let load_tags = cx.spawn_in(window, {
            let picker = picker.downgrade();
            async move |_, cx| {
                let Some(tags) = tags.await.ok().and_then(|tags| tags.log_err()) else {
                    return;
                };
                picker
                    .update_in(cx, |picker, window, cx| {
                        let mut revisions = tags;
                        revisions.append(&mut picker.delegate.revisions);
                        picker.delegate.revisions = revisions;
                        picker.refresh(window, cx);
                    })
                    .log_err();
            }
        });
        RevisionPicker {
            picker,
            _load_tags: load_tags,
        }
    });
}

struct RevisionPicker {
    picker: Entity<Picker<RevisionPickerDelegate>>,
    _load_tags: Task<()>,
}

impl EventEmitter<DismissEvent> for RevisionPicker {}
impl ModalView for RevisionPicker {}

impl Focusable for RevisionPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for RevisionPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("GitRevisionPicker")
            .w(rems(34.))
            .child(self.picker.clone())
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
    }
}

struct RevisionPickerDelegate {
    repo: Entity<Repository>,
    workspace: WeakEntity<Workspace>,
    purpose: RevisionPickerPurpose,
    revisions: Vec<SharedString>,
    matches: Vec<(SharedString, Vec<usize>)>,
    selected_index: usize,
}

impl PickerDelegate for RevisionPickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "git revision picker"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        match self.purpose {
            RevisionPickerPurpose::Checkout => "Checkout tag, branch or revision…".into(),
            RevisionPickerPurpose::CompareFile(_) => "Compare with tag, branch or revision…".into(),
        }
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = ix;
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let revisions = self.revisions.clone();
        let query = query.trim().to_string();
        cx.spawn_in(window, async move |picker, cx| {
            let mut matches = if query.is_empty() {
                revisions
                    .into_iter()
                    .map(|revision| (revision, Vec::new()))
                    .collect::<Vec<_>>()
            } else {
                let candidates = revisions
                    .iter()
                    .enumerate()
                    .map(|(ix, revision)| StringMatchCandidate::new(ix, revision))
                    .collect::<Vec<_>>();
                fuzzy_nucleo::match_strings_async(
                    &candidates,
                    &query,
                    fuzzy_nucleo::StringMatchOptions {
                        max_results: fuzzy_nucleo::MaxResults::limit::<10_000>(),
                        ..Default::default()
                    },
                    cx.background_executor().clone(),
                )
                .await
                .into_iter()
                .map(|candidate| {
                    (
                        revisions[candidate.candidate_id].clone(),
                        candidate.positions,
                    )
                })
                .collect()
            };
            if !query.is_empty() && !matches.iter().any(|(revision, _)| revision == &query) {
                matches.insert(0, (query.into(), Vec::new()));
            }
            picker
                .update(cx, |picker, _| {
                    picker.delegate.matches = matches;
                    picker.delegate.selected_index = 0;
                })
                .log_err();
        })
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some((revision, _)) = self.matches.get(self.selected_index).cloned() else {
            return;
        };
        match &self.purpose {
            RevisionPickerPurpose::Checkout => {
                let job = self
                    .repo
                    .update(cx, |repo, _| repo.checkout_revision(revision.to_string()));
                report_git_error(
                    self.workspace.clone(),
                    format!("switch --detach {revision}"),
                    job,
                    cx,
                );
            }
            RevisionPickerPurpose::CompareFile(path) => {
                let title = format!(
                    "{} ({revision} ↔ Working Tree)",
                    path.file_name().unwrap_or("file")
                );
                CommitView::open_revision_diff(
                    revision.to_string(),
                    None,
                    title.into(),
                    Some(path.clone()),
                    self.repo.downgrade(),
                    self.workspace.clone(),
                    window,
                    cx,
                );
            }
        }
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let (revision, positions) = self.matches.get(ix)?;
        Some(
            ListItem::new(("revision", ix))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(
                    Icon::new(IconName::GitCommit)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(HighlightedLabel::new(revision.clone(), positions.clone()).truncate()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal as _, VisualTestContext};
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::Path;
    use theme::LoadThemes;
    use util::path;
    use workspace::MultiWorkspace;

    #[gpui::test]
    async fn test_branch_menu_runs_git_operations(cx: &mut TestAppContext) {
        zlog::init_test();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(path!("/project"), json!({ ".git": {}, "file.txt": "" }))
            .await;
        let dot_git = Path::new(path!("/project/.git"));
        fs.insert_branches(dot_git, &["main", "feature"]);
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        cx.run_until_parked();
        let repo = project
            .read_with(cx, |project, cx| project.active_repository(cx))
            .expect("repository exists");

        let popup = workspace.update_in(cx, |workspace, window, cx| {
            let workspace = workspace.weak_handle();
            cx.new(|cx| BranchPopup::new(workspace, Some(repo.clone()), rems(34.), window, cx))
        });
        cx.run_until_parked();
        let picker = popup.read_with(cx, |popup, _| popup.picker.clone());
        assert_eq!(
            picker.read_with(cx, |picker, _| describe(&picker.delegate.entries)),
            ["# Local", "*main", "feature"]
        );

        let menu = picker.update_in(cx, |picker, window, cx| {
            let delegate = &picker.delegate;
            let Some(PopupEntry::Branch { branch, .. }) = delegate.entries.iter().find(
                |entry| matches!(entry, PopupEntry::Branch { label, .. } if label == "feature"),
            ) else {
                panic!("feature is listed");
            };
            BranchMenuBuilder {
                branch: branch.clone(),
                repo: delegate.repo.clone(),
                workspace: delegate.workspace.clone(),
                picker: cx.weak_entity(),
                is_favorite: false,
                remote_branches: Vec::new(),
            }
            .build(window, cx)
        });
        // Checkout, New Branch from, Show Diff, Compare, Rebase onto, Merge into.
        menu.update_in(cx, |menu, window, cx| {
            menu.select_first(&menu::SelectFirst, window, cx);
            for _ in 0..5 {
                menu.select_next(&menu::SelectNext, window, cx);
            }
            menu.confirm(&Confirm, window, cx);
        });
        cx.run_until_parked();

        let commands = fs
            .with_git_state(dot_git, false, |state| state.git_commands.clone())
            .unwrap();
        assert_eq!(commands, ["merge feature"]);

        // Three commits arrive in the upstream of `feature`; the popup learns it from the fetch.
        fs.with_git_state(dot_git, false, |state| {
            state.branch_upstreams.insert(
                "feature".into(),
                git::repository::Upstream {
                    ref_name: "refs/remotes/origin/feature".into(),
                    tracking: UpstreamTracking::Tracked(git::repository::UpstreamTrackingStatus {
                        ahead: 0,
                        behind: 3,
                    }),
                },
            );
        })
        .unwrap();
        picker.update_in(cx, |picker, window, cx| {
            picker.delegate.selected_index = picker
                .delegate
                .entries
                .iter()
                .position(|entry| *entry == PopupEntry::Action(PopupAction::FetchAll))
                .expect("Fetch All is listed");
            picker.delegate.confirm(false, window, cx);
            assert!(picker.delegate.fetch_task.is_some());
        });
        cx.run_until_parked();

        let fetches = fs
            .with_git_state(dot_git, false, |state| state.fetches.lock().clone())
            .unwrap();
        assert_eq!(fetches, [FetchOptions::All]);
        picker.read_with(cx, |picker, _| {
            assert!(picker.delegate.fetch_task.is_none());
            let incoming = picker
                .delegate
                .entries
                .iter()
                .find_map(|entry| match entry {
                    PopupEntry::Branch { branch, label, .. } if label == "feature" => branch
                        .upstream
                        .as_ref()
                        .and_then(|upstream| upstream.tracking.status())
                        .map(|status| status.behind),
                    _ => None,
                });
            assert_eq!(incoming, Some(3));
        });
    }

    fn branch(ref_name: &str, is_head: bool) -> Branch {
        Branch {
            is_head,
            ref_name: ref_name.to_string().into(),
            upstream: None,
            most_recent_commit: None,
        }
    }

    fn describe(entries: &[PopupEntry]) -> Vec<String> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                PopupEntry::Action(_) => None,
                PopupEntry::Header(section) => Some(format!("# {}", section.label())),
                PopupEntry::Repository(repo) => Some(format!(
                    "repo {}{}",
                    repo.name,
                    if repo.is_current { " (current)" } else { "" }
                )),
                PopupEntry::Folder {
                    label,
                    depth,
                    collapsed,
                    ..
                } => Some(format!(
                    "{}{}{label}/",
                    "  ".repeat(*depth),
                    if *collapsed { "+" } else { "-" }
                )),
                PopupEntry::Branch {
                    label,
                    depth,
                    is_favorite,
                    ..
                } => Some(format!(
                    "{}{}{label}",
                    "  ".repeat(*depth),
                    if *is_favorite { "*" } else { "" }
                )),
                PopupEntry::NewBranch(name) => Some(format!("new {name}")),
            })
            .collect()
    }

    #[test]
    fn test_repositories_are_listed_when_there_are_several() {
        let branches = [branch("refs/heads/main", true)];
        let favorites = FavoriteBranches::default();
        let toggled_folders = HashSet::default();
        let repositories = [
            RepositoryRow {
                id: RepositoryId(1),
                name: "interserviceapi".into(),
                branch: Some("main".into()),
                is_current: true,
            },
            RepositoryRow {
                id: RepositoryId(2),
                name: "core".into(),
                branch: Some("feature".into()),
                is_current: false,
            },
        ];
        let several = BranchListing {
            repositories: &repositories,
            branches: &branches,
            recent: &[],
            favorites: &favorites,
            toggled_folders: &toggled_folders,
        };
        assert_eq!(
            describe(&several.entries())[..3],
            [
                "# Repositories",
                "repo interserviceapi (current)",
                "repo core"
            ]
        );

        let single = BranchListing {
            repositories: &repositories[..1],
            branches: &branches,
            recent: &[],
            favorites: &favorites,
            toggled_folders: &toggled_folders,
        };
        assert!(
            !describe(&single.entries()).contains(&"# Repositories".to_string()),
            "a single repository needs no section"
        );
    }

    #[test]
    fn test_branches_are_grouped_into_recent_local_and_remote_trees() {
        let branches = [
            branch("refs/heads/main", false),
            branch("refs/heads/feature/login", true),
            branch("refs/heads/feature/payments", false),
            branch("refs/heads/release", false),
            branch("refs/remotes/origin/HEAD", false),
            branch("refs/remotes/origin/main", false),
            branch("refs/remotes/origin/feature/login", false),
        ];
        let recent = ["feature/login", "release", "gone", "main"].map(SharedString::from);
        let favorites = FavoriteBranches::default();
        let toggled_folders = HashSet::default();
        let listing = BranchListing {
            repositories: &[],
            branches: &branches,
            recent: &recent,
            favorites: &favorites,
            toggled_folders: &toggled_folders,
        };

        let entries = listing.entries();

        assert_eq!(
            entries
                .iter()
                .take_while(|entry| matches!(entry, PopupEntry::Action(_)))
                .count(),
            PopupAction::ALL.len()
        );
        assert_eq!(
            describe(&entries),
            [
                "# Recent",
                "release",
                "*main",
                "# Local",
                "*main",
                "-feature/",
                "  login",
                "  payments",
                "release",
                "# Remote",
                "*origin/main",
                "+origin/",
            ]
        );
    }

    #[test]
    fn test_toggled_folders_and_manual_favorites() {
        let branches = [
            branch("refs/heads/main", true),
            branch("refs/heads/feature/login", false),
            branch("refs/remotes/origin/feature/login", false),
        ];
        let mut favorites = FavoriteBranches::default();
        favorites.toggle(&branches[0]);
        favorites.toggle(&branches[1]);
        let toggled_folders =
            HashSet::from_iter(["Remote:origin".into(), "Remote:origin/feature".into()]);
        let listing = BranchListing {
            repositories: &[],
            branches: &branches,
            recent: &[],
            favorites: &favorites,
            toggled_folders: &toggled_folders,
        };

        assert_eq!(
            describe(&listing.entries()),
            [
                "# Local",
                "*feature/login",
                "main",
                "# Remote",
                "-origin/",
                "  -feature/",
                "    login",
            ]
        );
    }

    #[gpui::test]
    async fn test_resizing_the_popup_is_remembered(cx: &mut TestAppContext) {
        zlog::init_test();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(path!("/project"), json!({ ".git": {}, "file.txt": "" }))
            .await;
        fs.insert_branches(Path::new(path!("/project/.git")), &["main", "feature"]);
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
        cx.run_until_parked();
        let open_popup = |cx: &mut VisualTestContext| {
            let popup = workspace.update_in(cx, |workspace, window, cx| {
                let repository = workspace.project().read(cx).active_repository(cx);
                let workspace_handle = workspace.weak_handle();
                workspace.toggle_modal(window, cx, |window, cx| {
                    BranchPopup::new(workspace_handle, repository, rems(34.), window, cx)
                });
                workspace
                    .active_modal::<BranchPopup>(cx)
                    .expect("the popup is open")
            });
            cx.run_until_parked();
            popup
        };

        let popup = open_popup(cx);
        let default_size = popup.read_with(cx, |popup, _| popup.default_size);
        let rem_size = cx.update(|window, _| window.rem_size());
        let corner = cx
            .debug_bounds("branch-popup-resize-corner")
            .expect("the resize corner is rendered");
        let start = corner.center();
        let end = start + gpui::point(px(64.), px(32.));
        cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(
            start + gpui::point(px(8.), px(8.)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_move(end, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(end, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();

        let expected = PopupSize {
            width: default_size.width + px(64.) / rem_size,
            list_height: default_size.list_height + px(32.) / rem_size,
        };
        assert_eq!(popup.read_with(cx, |popup, _| popup.size), expected);
        assert!(!popup.read_with(cx, |popup, _| popup.is_resizing));
        assert!(
            workspace.update(cx, |workspace, cx| {
                workspace.active_modal::<BranchPopup>(cx).is_some()
            }),
            "dragging the handle keeps the popup open"
        );
        assert_eq!(cx.update(|_, cx| PopupSize::load(cx)), Some(expected));

        workspace.update_in(cx, |workspace, window, cx| workspace.hide_modal(window, cx));
        cx.run_until_parked();
        let reopened = open_popup(cx);
        assert_eq!(reopened.read_with(cx, |popup, _| popup.size), expected);
    }

    #[gpui::test]
    fn test_auto_fetch_all_toggle_turns_on_fetching_every_remote(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            ProjectSettings::register(cx);
            assert!(!auto_fetch_all_enabled(cx));

            for enabled in [true, false, true] {
                SettingsStore::update_global(cx, |store, cx| {
                    store
                        .update_user_settings(cx, |settings| set_auto_fetch_all(settings, enabled));
                });
                assert_eq!(auto_fetch_all_enabled(cx), enabled);
                let auto_fetch = ProjectSettings::get_global(cx).git.auto_fetch;
                assert_eq!(auto_fetch.enabled, enabled);
                assert!(
                    auto_fetch.all_remotes,
                    "turning it off keeps the remotes choice"
                );
            }

            // Auto-fetch that was turned on for the default remotes only does not count.
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    let auto_fetch = settings
                        .git
                        .get_or_insert_default()
                        .auto_fetch
                        .get_or_insert_default();
                    auto_fetch.enabled = Some(true);
                    auto_fetch.all_remotes = Some(false);
                });
            });
            assert!(!auto_fetch_all_enabled(cx));
        });
    }

    #[test]
    fn test_default_favorites_match_local_and_remote_names() {
        let favorites = FavoriteBranches::default();
        for name in [
            "refs/heads/main",
            "refs/heads/master",
            "refs/heads/test",
            "refs/remotes/origin/main",
            "refs/remotes/upstream/test",
        ] {
            assert!(favorites.contains(&branch(name, false)), "{name}");
        }
        for name in [
            "refs/heads/feature/main",
            "refs/remotes/origin/feature/test",
        ] {
            assert!(!favorites.contains(&branch(name, false)), "{name}");
        }
    }
}
