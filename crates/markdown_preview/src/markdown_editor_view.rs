use std::any::{Any, TypeId};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use editor::{Editor, EditorEvent, MultiBuffer};
use gpui::{
    AnyElement, AnyEntity, App, Context, Entity, EntityId, EventEmitter, FocusHandle, Focusable,
    Font, Pixels, Point, Render, ScrollEvent, ScrollHandle, SharedString, Subscription, Task,
    WeakEntity, Window, point,
};
use language::{Buffer, Capability, LanguageRegistry, LocalFile as _};
use project::{Project, ProjectPath};
use ui::prelude::*;
use workspace::item::{
    HighlightedText, Item, ItemBufferKind, ItemEvent, SaveOptions, SerializableItem,
    TabContentParams,
};
use workspace::searchable::SearchableItemHandle;
use workspace::{
    ItemId, ItemNavHistory, Pane, ToolbarItemLocation, Workspace, WorkspaceId,
    delete_unloaded_items,
};

use crate::markdown_preview_view::{MarkdownPreviewMode, MarkdownPreviewView, PreviewLinkTarget};
use crate::{
    CloseAndReturnToEditor, OpenPreview, OpenPreviewToTheSide, ShowEditorAndPreview,
    ShowEditorOnly, ShowPreviewOnly,
};

/// What a [`MarkdownEditorView`] shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkdownViewMode {
    Editor,
    /// The editor with the preview on its right.
    Split,
    Preview,
}

impl MarkdownViewMode {
    fn next(self) -> Self {
        match self {
            Self::Editor => Self::Split,
            Self::Split => Self::Preview,
            Self::Preview => Self::Editor,
        }
    }

    fn to_db(self) -> i64 {
        match self {
            Self::Editor => 0,
            Self::Split => 1,
            Self::Preview => 2,
        }
    }

    fn from_db(value: i64) -> Self {
        match value {
            0 => Self::Editor,
            2 => Self::Preview,
            _ => Self::Split,
        }
    }
}

pub enum MarkdownEditorViewEvent {
    Editor(EditorEvent),
    ModeChanged,
}

/// A single tab for a Markdown file that shows its editor, its preview, or both side by side.
/// It acts as the editor it contains, so editor features keep working on it.
pub struct MarkdownEditorView {
    editor: Entity<Editor>,
    preview: Entity<MarkdownPreviewView>,
    mode: MarkdownViewMode,
    workspace: WeakEntity<Workspace>,
    /// The editor scroll row that the preview scrolled the editor to, so that the editor's
    /// report of that scroll does not scroll the preview back.
    editor_row_scrolled_by_preview: Option<f64>,
    _editor_subscription: Subscription,
}

impl MarkdownEditorView {
    pub fn new(
        editor: Entity<Editor>,
        mode: MarkdownViewMode,
        workspace: WeakEntity<Workspace>,
        language_registry: Arc<LanguageRegistry>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let preview = MarkdownPreviewView::new(
            MarkdownPreviewMode::Embedded,
            editor.clone(),
            workspace.clone(),
            language_registry,
            window,
            cx,
        );
        cx.new(|cx| Self {
            _editor_subscription: cx.subscribe(
                &editor,
                |this: &mut Self, _, event: &EditorEvent, cx| {
                    if let EditorEvent::ScrollPositionChanged { .. } = event {
                        this.editor_scrolled(cx);
                    }
                    cx.emit(MarkdownEditorViewEvent::Editor(event.clone()));
                },
            ),
            editor,
            preview,
            mode,
            workspace,
            editor_row_scrolled_by_preview: None,
        })
    }

    /// The inner editor of `item` when it is a Markdown tab.
    pub fn editor_of(item: &dyn workspace::ItemHandle, cx: &App) -> Option<Entity<Editor>> {
        Some(item.downcast::<Self>()?.read(cx).editor.clone())
    }

    pub fn editor(&self) -> &Entity<Editor> {
        &self.editor
    }

    pub fn mode(&self) -> MarkdownViewMode {
        self.mode
    }

    #[cfg(test)]
    pub(crate) fn preview(&self) -> &Entity<MarkdownPreviewView> {
        &self.preview
    }

    pub fn set_mode(
        &mut self,
        mode: MarkdownViewMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode == mode {
            return;
        }
        let had_focus = self.editor.focus_handle(cx).contains_focused(window, cx)
            || self.preview.focus_handle(cx).contains_focused(window, cx);
        let previous_mode = self.mode;
        self.mode = mode;
        if had_focus {
            window.focus(&self.focus_handle(cx), cx);
        }
        if mode == MarkdownViewMode::Split {
            // Next-frame callbacks run before that frame is drawn, so the halves are laid out
            // side by side only when the second one runs.
            cx.on_next_frame(window, move |_, window, cx| {
                cx.on_next_frame(window, move |this, window, cx| {
                    if previous_mode == MarkdownViewMode::Preview {
                        this.scroll_editor_to_preview(window, cx);
                    } else {
                        this.scroll_preview_to_editor(cx);
                    }
                });
            });
        }
        cx.emit(MarkdownEditorViewEvent::ModeChanged);
        cx.notify();
    }

    fn editor_scrolled(&mut self, cx: &mut Context<Self>) {
        let row = self
            .editor
            .update(cx, |editor, cx| editor.scroll_position(cx).y);
        if self
            .editor_row_scrolled_by_preview
            .take()
            .is_some_and(|scrolled_row| (scrolled_row - row).abs() < 0.001)
        {
            return;
        }
        self.scroll_preview_to_editor(cx);
    }

    /// Scrolls the preview to the same share of its height as the editor in the split mode.
    fn scroll_preview_to_editor(&mut self, cx: &mut Context<Self>) {
        if self.mode != MarkdownViewMode::Split {
            return;
        }
        let Some(fraction) = self
            .editor
            .update(cx, |editor, cx| editor_scroll_fraction(editor, cx))
        else {
            return;
        };
        self.preview.update(cx, |preview, cx| {
            let scroll_handle = preview.scroll_handle();
            let offset = scroll_handle.offset();
            let max_offset = scroll_handle.max_offset().y;
            scroll_handle.set_offset(point(offset.x, -(max_offset * fraction as f32)));
            cx.notify();
        });
    }

    /// Scrolls the editor to the same share of its height as the preview in the split mode.
    /// Only the user's scrolling of the preview calls this, so the preview never scrolls the
    /// editor in reply to the editor scrolling it.
    fn scroll_editor_to_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != MarkdownViewMode::Split {
            return;
        }
        let Some(fraction) = preview_scroll_fraction(self.preview.read(cx).scroll_handle()) else {
            return;
        };
        self.editor_row_scrolled_by_preview = self.editor.update(cx, |editor, cx| {
            let max_row = max_scroll_row(editor, cx)?;
            let position = editor.scroll_position(cx);
            editor.set_scroll_position(point(position.x, max_row * fraction), window, cx);
            Some(editor.scroll_position(cx).y)
        });
    }

    fn cycle_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_mode(self.mode.next(), window, cx);
    }

    /// Puts `editor`, which was just added to `pane`, into a Markdown tab in its place.
    pub(crate) fn replace_editor(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        pane: Entity<Pane>,
        mode: MarkdownViewMode,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let editor_id = editor.entity_id();
        let (index, is_active, is_preview_item) = {
            let pane = pane.read(cx);
            let Some(index) = pane.index_for_item(&editor) else {
                return;
            };
            let is_active = pane
                .active_item()
                .is_some_and(|item| item.item_id() == editor_id);
            (index, is_active, pane.is_active_preview_item(editor_id))
        };
        let activate_pane = is_active && workspace.active_pane() == &pane;
        let focus = editor.focus_handle(cx).contains_focused(window, cx);
        let language_registry = workspace.project().read(cx).languages().clone();
        let view = Self::new(
            editor,
            mode,
            workspace.weak_handle(),
            language_registry,
            window,
            cx,
        );
        pane.update(cx, |pane, cx| {
            // The tab shares the editor's project entry, so the pane would keep the editor if both
            // were in it at once.
            pane.remove_item(editor_id, false, false, window, cx);
            pane.add_item_inner(
                Box::new(view.clone()),
                activate_pane,
                focus,
                is_active,
                Some(index),
                window,
                cx,
            );
            if is_preview_item {
                pane.replace_preview_item_id(view.entity_id(), window, cx);
            }
        });
    }

    /// Opens a Markdown link clicked in the preview of a Markdown tab in a Markdown tab too.
    pub(crate) fn open_link_target(
        workspace: &mut Workspace,
        source_preview: &Entity<MarkdownPreviewView>,
        buffer: Entity<Buffer>,
        link_target: Option<PreviewLinkTarget>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let source_view = workspace
            .items_of_type::<Self>(cx)
            .find(|view| &view.read(cx).preview == source_preview);
        let existing_view = workspace.items_of_type::<Self>(cx).find(|view| {
            view.read(cx)
                .editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                == Some(buffer.clone())
        });
        let view = if let Some(view) = existing_view {
            workspace.activate_item(&view, true, true, window, cx);
            view
        } else {
            let mode = source_view
                .as_ref()
                .map_or(MarkdownViewMode::Preview, |view| view.read(cx).mode);
            let pane = source_view
                .as_ref()
                .and_then(|view| workspace.pane_for(view))
                .unwrap_or_else(|| workspace.active_pane().clone());
            let project = workspace.project().clone();
            let language_registry = project.read(cx).languages().clone();
            let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project), window, cx));
            let view = Self::new(
                editor,
                mode,
                workspace.weak_handle(),
                language_registry,
                window,
                cx,
            );
            pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(view.clone()), true, true, None, window, cx);
            });
            view
        };
        let preview = view.read(cx).preview.clone();
        preview.update(cx, |preview, cx| {
            preview.navigate_to_link_target(link_target, window, cx);
        });
    }
}

/// The editor scroll row that shows the editor's last line at its bottom.
fn max_scroll_row(editor: &Editor, cx: &mut App) -> Option<f64> {
    let visible_lines = editor.visible_line_count()?;
    let line_count = f64::from(editor.display_snapshot(cx).max_point().row().0) + 1.;
    Some((line_count - visible_lines).max(0.))
}

/// How far the editor is scrolled, from 0 at the top to 1 when its last line is at its bottom,
/// or `None` when its text fits it.
pub(crate) fn editor_scroll_fraction(editor: &Editor, cx: &mut Context<Editor>) -> Option<f64> {
    let max_row = max_scroll_row(editor, cx)?;
    if max_row <= 0. {
        return None;
    }
    Some((editor.scroll_position(cx).y / max_row).clamp(0., 1.))
}

/// How far the preview is scrolled, from 0 at the top to 1 at the bottom, or `None` when its
/// content fits it.
pub(crate) fn preview_scroll_fraction(scroll_handle: &ScrollHandle) -> Option<f64> {
    let max_offset = scroll_handle.max_offset().y;
    if max_offset <= Pixels::ZERO {
        return None;
    }
    // The wheel moves the offset before the next layout clamps it.
    let offset = (-scroll_handle.offset().y).clamp(Pixels::ZERO, max_offset);
    Some(f64::from(offset / max_offset))
}

impl EventEmitter<MarkdownEditorViewEvent> for MarkdownEditorView {}

impl Focusable for MarkdownEditorView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.mode {
            MarkdownViewMode::Editor | MarkdownViewMode::Split => self.editor.focus_handle(cx),
            MarkdownViewMode::Preview => self.preview.focus_handle(cx),
        }
    }
}

impl Render for MarkdownEditorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mode = self.mode;
        h_flex()
            .size_full()
            .on_action(cx.listener(|this, _: &OpenPreview, window, cx| {
                this.cycle_mode(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseAndReturnToEditor, window, cx| {
                this.cycle_mode(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenPreviewToTheSide, window, cx| {
                this.set_mode(MarkdownViewMode::Split, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowEditorOnly, window, cx| {
                this.set_mode(MarkdownViewMode::Editor, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowEditorAndPreview, window, cx| {
                this.set_mode(MarkdownViewMode::Split, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowPreviewOnly, window, cx| {
                this.set_mode(MarkdownViewMode::Preview, window, cx);
            }))
            .when(mode != MarkdownViewMode::Preview, |this| {
                this.child(
                    div()
                        .debug_selector(|| "markdown-editor-view-editor".into())
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.editor.clone()),
                )
            })
            .when(mode != MarkdownViewMode::Editor, |this| {
                this.child(
                    v_flex()
                        .debug_selector(|| "markdown-editor-view-preview".into())
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .when(mode == MarkdownViewMode::Split, |this| {
                            this.border_l_1().border_color(cx.theme().colors().border)
                        })
                        .on_scroll(cx.listener(|this, _: &ScrollEvent, window, cx| {
                            this.scroll_editor_to_preview(window, cx);
                        }))
                        .child(self.preview.clone()),
                )
            })
    }
}

impl Item for MarkdownEditorView {
    type Event = MarkdownEditorViewEvent;

    fn tab_content(&self, params: TabContentParams, window: &Window, cx: &App) -> AnyElement {
        self.editor.read(cx).tab_content(params, window, cx)
    }

    fn tab_content_text(&self, detail: usize, cx: &App) -> SharedString {
        self.editor.read(cx).tab_content_text(detail, cx)
    }

    fn suggested_filename(&self, cx: &App) -> SharedString {
        self.editor.read(cx).suggested_filename(cx)
    }

    fn tab_icon(&self, window: &Window, cx: &App) -> Option<Icon> {
        self.editor.read(cx).tab_icon(window, cx)
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        self.editor.read(cx).tab_tooltip_text(cx)
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        if let MarkdownEditorViewEvent::Editor(event) = event {
            Editor::to_item_events(event, f);
        }
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.deactivated(window, cx));
    }

    fn on_removed(&self, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| editor.on_removed(cx));
    }

    fn workspace_deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.workspace_deactivated(window, cx));
    }

    fn pane_changed(&mut self, new_pane_id: EntityId, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.pane_changed(new_pane_id, cx));
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.editor
            .update(cx, |editor, cx| editor.navigate(data, window, cx))
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(EntityId, &dyn project::ProjectItem),
    ) {
        self.editor.read(cx).for_each_project_item(cx, f);
    }

    fn buffer_kind(&self, cx: &App) -> ItemBufferKind {
        self.editor.read(cx).buffer_kind(cx)
    }

    fn active_project_path(&self, cx: &App) -> Option<ProjectPath> {
        self.editor.read(cx).active_project_path(cx)
    }

    fn set_nav_history(
        &mut self,
        history: ItemNavHistory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            Item::set_nav_history(editor, history, window, cx)
        });
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        workspace_id: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        let mode = self.mode;
        let workspace = self.workspace.clone();
        let Some(language_registry) = self
            .editor
            .read(cx)
            .project()
            .map(|project| project.read(cx).languages().clone())
        else {
            return Task::ready(None);
        };
        let editor = self.editor.update(cx, |editor, cx| {
            editor.clone_on_split(workspace_id, window, cx)
        });
        cx.spawn_in(window, async move |_, cx| {
            let editor = editor.await?;
            cx.update(|window, cx| {
                Self::new(editor, mode, workspace, language_registry, window, cx)
            })
            .ok()
        })
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.editor.read(cx).is_dirty(cx)
    }

    fn capability(&self, cx: &App) -> Capability {
        Item::capability(self.editor.read(cx), cx)
    }

    fn read_only_toggle_buffer(&self, cx: &App) -> Option<Entity<Buffer>> {
        self.editor.read(cx).read_only_toggle_buffer(cx)
    }

    fn has_deleted_file(&self, cx: &App) -> bool {
        self.editor.read(cx).has_deleted_file(cx)
    }

    fn has_conflict(&self, cx: &App) -> bool {
        self.editor.read(cx).has_conflict(cx)
    }

    fn can_save(&self, cx: &App) -> bool {
        self.editor.read(cx).can_save(cx)
    }

    fn can_save_as(&self, cx: &App) -> bool {
        self.editor.read(cx).can_save_as(cx)
    }

    fn save(
        &mut self,
        options: SaveOptions,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor
            .update(cx, |editor, cx| editor.save(options, project, window, cx))
    }

    fn save_as(
        &mut self,
        project: Entity<Project>,
        path: ProjectPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor
            .update(cx, |editor, cx| editor.save_as(project, path, window, cx))
    }

    fn reload(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor
            .update(cx, |editor, cx| editor.reload(project, window, cx))
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<Editor>() {
            Some(self.editor.clone().into())
        } else if type_id == TypeId::of::<MultiBuffer>() {
            Some(self.editor.read(cx).buffer().clone().into())
        } else {
            None
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.editor.clone()))
    }

    fn breadcrumb_location(&self, cx: &App) -> ToolbarItemLocation {
        self.editor.read(cx).breadcrumb_location(cx)
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        self.editor.read(cx).breadcrumbs(cx)
    }

    fn breadcrumb_prefix(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.editor
            .update(cx, |editor, cx| editor.breadcrumb_prefix(window, cx))
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.added_to_workspace(workspace, window, cx);
        });
    }

    fn pixel_position_of_cursor(&self, cx: &App) -> Option<Point<Pixels>> {
        if self.mode == MarkdownViewMode::Preview {
            return None;
        }
        self.editor.read(cx).pixel_position_of_cursor(cx)
    }

    fn preserve_preview(&self, cx: &App) -> bool {
        self.editor.read(cx).preserve_preview(cx)
    }
}

impl SerializableItem for MarkdownEditorView {
    fn serialized_item_kind() -> &'static str {
        "MarkdownEditorView"
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let db = persistence::MarkdownEditorViewDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "markdown_editor_views", &db, cx)
    }

    fn deserialize(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let saved_view =
            persistence::MarkdownEditorViewDb::global(cx).get_view(item_id, workspace_id);
        // The editor is saved under this tab's item id, to keep its unsaved changes.
        let editor = Editor::deserialize(
            project.clone(),
            workspace.clone(),
            workspace_id,
            item_id,
            window,
            cx,
        );
        window.spawn(cx, async move |cx| {
            let (abs_path, mode) = saved_view?.context("No Markdown editor view entry found")?;
            let editor = match editor.await {
                Ok(editor) => editor,
                // Editor cleanup removes the editor entry, as it does not know this tab's item id.
                Err(error) => {
                    log::debug!("Opening the Markdown file of a restored tab again: {error:#}");
                    let abs_path = abs_path.context("No path for the Markdown editor view")?;
                    let (worktree, path) = project
                        .update(cx, |project, cx| {
                            project.find_or_create_worktree(abs_path, false, cx)
                        })
                        .await?;
                    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
                    let buffer = project
                        .update(cx, |project, cx| {
                            project.open_buffer(ProjectPath { worktree_id, path }, cx)
                        })
                        .await?;
                    cx.update(|window, cx| {
                        cx.new(|cx| Editor::for_buffer(buffer, Some(project.clone()), window, cx))
                    })?
                }
            };
            cx.update(|window, cx| {
                let language_registry = project.read(cx).languages().clone();
                Self::new(
                    editor,
                    MarkdownViewMode::from_db(mode),
                    workspace,
                    language_registry,
                    window,
                    cx,
                )
            })
        })
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let editor_task = self.editor.update(cx, |editor, cx| {
            editor.serialize(workspace, item_id, closing, cx)
        });
        // On close, the editor alone decides whether its unsaved changes can be kept.
        if closing && editor_task.is_none() {
            return None;
        }
        let abs_path = self
            .editor
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
            .and_then(|buffer| project::File::from_dyn(buffer.read(cx).file()))
            .map(|file| file.abs_path(cx));
        let mode = self.mode.to_db();
        let db = persistence::MarkdownEditorViewDb::global(cx);
        Some(cx.background_spawn(async move {
            db.save_view(item_id, workspace_id, abs_path, mode).await?;
            if let Some(editor_task) = editor_task {
                editor_task.await?;
            }
            Ok(())
        }))
    }

    fn should_serialize(&self, event: &Self::Event) -> bool {
        match event {
            MarkdownEditorViewEvent::Editor(event) => matches!(
                event,
                EditorEvent::Saved
                    | EditorEvent::DirtyChanged
                    | EditorEvent::BufferEdited
                    | EditorEvent::FileHandleChanged
            ),
            MarkdownEditorViewEvent::ModeChanged => true,
        }
    }
}

mod persistence {
    use std::path::PathBuf;

    use db::{
        query,
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        sqlez_macros::sql,
    };
    use workspace::{ItemId, WorkspaceDb, WorkspaceId};

    pub struct MarkdownEditorViewDb(ThreadSafeConnection);

    impl Domain for MarkdownEditorViewDb {
        const NAME: &str = stringify!(MarkdownEditorViewDb);

        const MIGRATIONS: &[&str] = &[sql!(
            CREATE TABLE markdown_editor_views (
                workspace_id INTEGER,
                item_id INTEGER,
                abs_path BLOB,
                mode INTEGER NOT NULL,

                PRIMARY KEY(workspace_id, item_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                ON DELETE CASCADE
            ) STRICT;
        )];
    }

    db::static_connection!(MarkdownEditorViewDb, [WorkspaceDb]);

    impl MarkdownEditorViewDb {
        query! {
            pub async fn save_view(
                item_id: ItemId,
                workspace_id: WorkspaceId,
                abs_path: Option<PathBuf>,
                mode: i64
            ) -> Result<()> {
                INSERT OR REPLACE INTO markdown_editor_views(item_id, workspace_id, abs_path, mode)
                VALUES (?, ?, ?, ?)
            }
        }

        query! {
            pub fn get_view(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<(Option<PathBuf>, i64)>> {
                SELECT abs_path, mode
                FROM markdown_editor_views
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}
