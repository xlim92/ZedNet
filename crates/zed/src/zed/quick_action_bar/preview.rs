use editor::{Editor, MultiBuffer};
use gpui::{Action, AnyElement, Entity, Modifiers};
use markdown_preview::markdown_editor_view::{MarkdownEditorView, MarkdownViewMode};
use markdown_preview::markdown_preview_view::MarkdownPreviewView;
use svg_preview::svg_preview_view::SvgPreviewView;
use tabular_data_preview::TabularDataPreviewPane;
use ui::{Tooltip, prelude::*, text_for_keystroke};

use super::QuickActionBar;

enum PreviewTarget {
    Markdown(Entity<Editor>),
    Svg(Entity<MultiBuffer>),
    TabularData(Entity<Editor>),
}

impl QuickActionBar {
    pub fn render_preview_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // Resolve against this toolbar's own pane item rather than the
        // workspace's focused item, so each pane's button reflects and
        // targets the content of the pane it belongs to.
        let active_item = self.active_item.as_ref()?;
        if let Some(view) = active_item.downcast::<MarkdownEditorView>() {
            return Some(render_markdown_view_mode_buttons(view, cx));
        }
        let editor = active_item.act_as::<Editor>(cx);

        let preview_target = if let Some(editor) = &editor
            && MarkdownPreviewView::is_markdown_file(editor, cx)
        {
            PreviewTarget::Markdown(editor.clone())
        } else if let Some(buffer) = active_item.act_as::<MultiBuffer>(cx)
            && SvgPreviewView::is_svg_file(&buffer, cx)
        {
            PreviewTarget::Svg(buffer)
        } else if let Some(editor) = editor
            && TabularDataPreviewPane::is_tabular_data_file(&editor, cx)
        {
            PreviewTarget::TabularData(editor)
        } else {
            return None;
        };

        let (button_id, tooltip_text, open_action_for_tooltip) = match &preview_target {
            PreviewTarget::Markdown(_) => (
                "toggle-markdown-preview",
                "Preview Markdown",
                &markdown_preview::OpenPreview as &dyn gpui::Action,
            ),
            PreviewTarget::Svg(_) => (
                "toggle-svg-preview",
                "Preview SVG",
                &svg_preview::OpenPreview as &dyn gpui::Action,
            ),
            PreviewTarget::TabularData(_) => (
                "toggle-tabular-preview",
                "Preview Tabular Data",
                &tabular_data_preview::OpenPreview as &dyn gpui::Action,
            ),
        };

        let alt_click = gpui::Keystroke {
            key: "click".into(),
            modifiers: Modifiers::alt(),
            ..Default::default()
        };

        let button = IconButton::new(button_id, IconName::Eye)
            .icon_size(IconSize::Small)
            .style(ButtonStyle::Subtle)
            .tooltip(move |_window, cx| {
                Tooltip::with_meta(
                    tooltip_text,
                    Some(open_action_for_tooltip),
                    format!(
                        "{} to open in a split",
                        text_for_keystroke(&alt_click.modifiers, &alt_click.key, cx)
                    ),
                    cx,
                )
            })
            .on_click({
                let workspace_handle = self.workspace.clone();
                let active_item = active_item.boxed_clone();
                move |_, window, cx| {
                    let Some(workspace) = workspace_handle.upgrade() else {
                        return;
                    };
                    workspace.update(cx, |workspace, cx| {
                        let Some(pane) = workspace.pane_for(active_item.as_ref()) else {
                            return;
                        };
                        let open_to_the_side = window.modifiers().alt;
                        match &preview_target {
                            PreviewTarget::Markdown(editor) => {
                                let editor = editor.clone();
                                if open_to_the_side {
                                    MarkdownPreviewView::open_preview_to_the_side_of_pane(
                                        workspace, editor, pane, window, cx,
                                    );
                                } else {
                                    MarkdownPreviewView::open_preview_in_pane(
                                        workspace, editor, pane, window, cx,
                                    );
                                }
                            }
                            PreviewTarget::Svg(buffer) => {
                                let buffer = buffer.clone();
                                if open_to_the_side {
                                    SvgPreviewView::open_preview_to_the_side_of_pane(
                                        workspace, buffer, pane, window, cx,
                                    );
                                } else {
                                    SvgPreviewView::open_preview_in_pane(
                                        workspace, buffer, pane, window, cx,
                                    );
                                }
                            }
                            PreviewTarget::TabularData(editor) => {
                                let editor = editor.clone();
                                if open_to_the_side {
                                    TabularDataPreviewPane::open_preview_to_the_side_of_pane(
                                        workspace, editor, pane, window, cx,
                                    );
                                } else {
                                    TabularDataPreviewPane::open_preview_in_pane(
                                        editor, pane, window, cx,
                                    );
                                }
                            }
                        }
                    });
                }
            });

        Some(button.into_any_element())
    }
}

fn render_markdown_view_mode_buttons(
    view: Entity<MarkdownEditorView>,
    cx: &mut Context<QuickActionBar>,
) -> AnyElement {
    let current_mode = view.read(cx).mode();
    let modes: [(MarkdownViewMode, &str, IconName, &str, &dyn Action); 3] = [
        (
            MarkdownViewMode::Editor,
            "markdown-view-mode-editor",
            IconName::FileTextOutlined,
            "Editor Only",
            &markdown_preview::ShowEditorOnly,
        ),
        (
            MarkdownViewMode::Split,
            "markdown-view-mode-split",
            IconName::Split,
            "Editor and Preview",
            &markdown_preview::ShowEditorAndPreview,
        ),
        (
            MarkdownViewMode::Preview,
            "markdown-view-mode-preview",
            IconName::Eye,
            "Preview Only",
            &markdown_preview::ShowPreviewOnly,
        ),
    ];
    h_flex()
        .gap_0p5()
        .children(modes.map(|(mode, id, icon, title, action)| {
            let action = action.boxed_clone();
            IconButton::new(id, icon)
                .icon_size(IconSize::Small)
                .style(ButtonStyle::Subtle)
                .toggle_state(mode == current_mode)
                .tooltip(move |window, cx| {
                    // The editor and the preview bind the cycling to different actions.
                    let cycle_keys = ui::text_for_action(
                        &markdown_preview::OpenPreview,
                        window,
                        cx,
                    )
                    .or_else(|| {
                        ui::text_for_action(&markdown_preview::CloseAndReturnToEditor, window, cx)
                    });
                    match cycle_keys {
                        Some(keys) => Tooltip::with_meta(
                            title,
                            Some(action.as_ref()),
                            format!("{keys} to cycle the modes"),
                            cx,
                        ),
                        None => Tooltip::for_action(title, action.as_ref(), cx),
                    }
                })
                .on_click({
                    let view = view.clone();
                    move |_, window, cx| {
                        view.update(cx, |view, cx| view.set_mode(mode, window, cx));
                    }
                })
        }))
        .into_any_element()
}
