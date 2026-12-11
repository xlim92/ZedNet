use gpui::Pixels;
use settings::{IntoGpui, MarkdownViewModeContent, RegisterSetting, Settings};

use crate::markdown_editor_view::MarkdownViewMode;

/// The settings for the markdown preview.
#[derive(Clone, Copy, Debug, Default, RegisterSetting)]
pub struct MarkdownPreviewSettings {
    /// Whether to automatically open Markdown files in the preview.
    pub open_markdown_files_in_preview: bool,
    /// The mode of the single Markdown tab that opened Markdown files start in, or `None` to open
    /// them in a plain editor with the preview in its own tab.
    pub view_mode: Option<MarkdownViewMode>,
    /// The maximum width of the rendered markdown content, or `None` to render
    /// content edge to edge.
    pub max_width: Option<Pixels>,
}

impl Settings for MarkdownPreviewSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let content = content.markdown_preview.clone().unwrap_or_default();
        let max_width = if content.limit_content_width.unwrap_or(true) {
            content.max_width.map(IntoGpui::into_gpui)
        } else {
            None
        };
        Self {
            open_markdown_files_in_preview: content.open_markdown_files_in_preview.unwrap_or(false),
            view_mode: match content.view_mode.unwrap_or_default() {
                MarkdownViewModeContent::Tab => None,
                MarkdownViewModeContent::Editor => Some(MarkdownViewMode::Editor),
                MarkdownViewModeContent::Split => Some(MarkdownViewMode::Split),
                MarkdownViewModeContent::Preview => Some(MarkdownViewMode::Preview),
            },
            max_width,
        }
    }
}
