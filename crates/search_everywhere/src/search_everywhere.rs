use std::{ops::Range, path::Path, pin::pin, sync::Arc, time::Duration};

use command_palette::{humanize_action_name, normalize_action_query};
use command_palette_hooks::CommandPaletteFilter;
use editor::{Bias, Editor, SelectionEffects, actions::Backtab, scroll::Autoscroll};
use file_icons::FileIcons;
use futures::StreamExt as _;
use fuzzy_nucleo::{
    MaxResults, PathMatchOptions, StringMatch, StringMatchCandidate, StringMatchOptions,
};
use gpui::{
    Action, App, AsyncWindowContext, BackgroundExecutor, Context, DismissEvent, Entity,
    EventEmitter, FocusHandle, Focusable, Subscription, Task, TaskExt, WeakEntity, Window, actions,
};
use language::{Anchor, Buffer, Point, SymbolKind, ToPoint as _};
use picker::{ConfirmCompletion, Picker, PickerDelegate};
use project::{
    Candidates, PathMatchCandidateSet, Project, ProjectPath, SearchResults, Symbol, WorktreeId,
    lsp_store::SymbolLocation,
    search::{SearchQuery, SearchResult},
};
use ui::{HighlightedLabel, KeyBinding, ListItem, ListItemSpacing, Tooltip, prelude::*};
use util::{
    ResultExt,
    paths::{PathMatcher, PathStyle},
};
use workspace::{DeploySearch, ModalView, Workspace};

actions!(
    search_everywhere,
    [
        /// Opens Search Everywhere: types, symbols, files, actions and text in one window.
        Toggle
    ]
);

/// How many best matches of each source the "All" tab shows.
const SECTION_LIMIT: usize = 5;
const MAX_RECENT_FILES: usize = 20;
const MAX_TEXT_MATCHES: usize = 50;
const MIN_TEXT_QUERY_CHARS: usize = 3;
const TEXT_SEARCH_DEBOUNCE: Duration = Duration::from_millis(300);
/// Longer lines (e.g. minified files) are cut, so a text match row stays cheap to render.
const MAX_TEXT_LINE_LEN: usize = 300;

pub fn init(cx: &mut App) {
    cx.observe_new(SearchEverywhere::register).detach();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    All,
    Types,
    Files,
    Symbols,
    Actions,
    Text,
}

impl Tab {
    const ORDER: [Tab; 6] = [
        Tab::All,
        Tab::Types,
        Tab::Files,
        Tab::Symbols,
        Tab::Actions,
        Tab::Text,
    ];

    fn label(self) -> &'static str {
        match self {
            Tab::All => "All",
            Tab::Types => "Types",
            Tab::Files => "Files",
            Tab::Symbols => "Symbols",
            Tab::Actions => "Actions",
            Tab::Text => "Text",
        }
    }

    fn cycle(self, forward: bool) -> Tab {
        let position = Self::ORDER.iter().position(|tab| *tab == self).unwrap_or(0);
        let offset = if forward { 1 } else { Self::ORDER.len() - 1 };
        Self::ORDER[(position + offset) % Self::ORDER.len()]
    }

    fn searches_files(self) -> bool {
        matches!(self, Tab::All | Tab::Files)
    }

    fn searches_symbols(self) -> bool {
        matches!(self, Tab::All | Tab::Types | Tab::Symbols)
    }

    fn searches_text(self) -> bool {
        matches!(self, Tab::All | Tab::Text)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    RecentFiles,
    Types,
    Symbols,
    Files,
    Actions,
    Text,
}

impl Section {
    fn label(self) -> &'static str {
        match self {
            Section::RecentFiles => "Recent Files",
            Section::Types => "Types",
            Section::Symbols => "Symbols",
            Section::Files => "Files",
            Section::Actions => "Actions",
            Section::Text => "Text",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Row {
    Section(Section),
    Hint(SharedString),
    File(usize),
    Symbol(usize),
    Action(usize),
    Text(usize),
    FindInFiles,
}

impl Row {
    fn is_selectable(&self) -> bool {
        !matches!(self, Row::Section(_) | Row::Hint(_))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum LanguageServers {
    NotRunning,
    Loading,
    Ready,
}

impl LanguageServers {
    fn state(project: &Project, cx: &App) -> Self {
        let mut statuses = project.language_server_statuses(cx).peekable();
        if statuses.peek().is_none() {
            LanguageServers::NotRunning
        } else if statuses.any(|(_, status)| !status.pending_work.is_empty()) {
            LanguageServers::Loading
        } else {
            LanguageServers::Ready
        }
    }
}

fn is_type(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Class | SymbolKind::Interface | SymbolKind::Struct | SymbolKind::Enum
    )
}

#[derive(Clone)]
struct FileMatch {
    project_path: ProjectPath,
    display_path: String,
    positions: Vec<usize>,
}

struct SymbolMatch {
    symbol: Symbol,
    positions: Vec<usize>,
    container_positions: Vec<usize>,
}

struct TextMatch {
    buffer: Entity<Buffer>,
    position: Anchor,
    path: String,
    row: u32,
    line: String,
    positions: Vec<usize>,
}

struct ActionEntry {
    name: SharedString,
    action: Box<dyn Action>,
}

pub struct SearchEverywhere {
    picker: Entity<Picker<SearchEverywhereDelegate>>,
    _subscription: Subscription,
}

impl ModalView for SearchEverywhere {}

impl EventEmitter<DismissEvent> for SearchEverywhere {}

impl Focusable for SearchEverywhere {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl SearchEverywhere {
    fn register(workspace: &mut Workspace, _: Option<&mut Window>, _: &mut Context<Workspace>) {
        workspace.register_action(|workspace, _: &Toggle, window, cx| {
            let previous_focus_handle = window
                .focused(cx)
                .unwrap_or_else(|| workspace.focus_handle(cx));
            let delegate = SearchEverywhereDelegate {
                workspace: cx.entity().downgrade(),
                project: workspace.project().clone(),
                previous_focus_handle,
                tab: Tab::All,
                query: String::new(),
                recent_files: recent_files(workspace, cx),
                actions: Vec::new(),
                files: Vec::new(),
                symbols: Vec::new(),
                action_matches: Vec::new(),
                text_matches: Vec::new(),
                text_search: Task::ready(()),
                symbols_pending: false,
                rows: Vec::new(),
                selected_index: 0,
            };
            workspace.toggle_modal(window, cx, move |window, cx| {
                // Collected before the modal takes focus, so these are the actions of the
                // element the user was in, as in the command palette.
                let delegate = SearchEverywhereDelegate {
                    actions: available_actions(window, cx),
                    ..delegate
                };
                let picker = cx.new(|cx| {
                    Picker::uniform_list(delegate, window, cx)
                        .initial_width(rems(48.))
                        .show_scrollbar(true)
                });
                let subscription = cx.subscribe(&picker, |_, _, _: &DismissEvent, cx| {
                    cx.emit(DismissEvent);
                });
                Self {
                    picker,
                    _subscription: subscription,
                }
            });
        });
    }

    fn cycle_tab(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.picker.update(cx, |picker, cx| {
            picker.delegate.tab = picker.delegate.tab.cycle(forward);
            picker.refresh(window, cx);
        });
    }
}

impl Render for SearchEverywhere {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Tab and Shift-Tab switch tabs as in Rider. Both reach us from the query editor through
        // the default keymaps: Tab is `picker::ConfirmCompletion`, which the picker propagates
        // when the delegate has no completion, and Shift-Tab is `editor::Backtab`, which a
        // single-line editor propagates.
        v_flex()
            .key_context("SearchEverywhere")
            .on_action(cx.listener(|this, _: &ConfirmCompletion, window, cx| {
                this.cycle_tab(true, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &Backtab, window, cx| this.cycle_tab(false, window, cx)),
            )
            .child(self.picker.clone())
    }
}

fn recent_files(workspace: &Workspace, cx: &App) -> Vec<FileMatch> {
    let project = workspace.project().read(cx);
    let path_style = project.path_style(cx);
    let show_root_name = project.visible_worktrees(cx).count() > 1;
    workspace
        .recent_navigation_history(Some(MAX_RECENT_FILES), cx)
        .into_iter()
        .filter_map(|(project_path, _)| {
            let worktree = project.worktree_for_id(project_path.worktree_id, cx)?;
            let display_path = if show_root_name {
                worktree
                    .read(cx)
                    .root_name()
                    .join(&project_path.path)
                    .display(path_style)
                    .into_owned()
            } else {
                project_path.path.display(path_style).into_owned()
            };
            Some(FileMatch {
                project_path,
                display_path,
                positions: Vec::new(),
            })
        })
        .collect()
}

fn available_actions(window: &Window, cx: &App) -> Vec<ActionEntry> {
    let filter = CommandPaletteFilter::try_global(cx);
    let mut actions = window
        .available_actions(cx)
        .into_iter()
        .filter(|action| !filter.is_some_and(|filter| filter.is_hidden(&**action)))
        .map(|action| ActionEntry {
            name: humanize_action_name(action.name()).into(),
            action,
        })
        .collect::<Vec<_>>();
    actions.sort_by(|a, b| a.name.cmp(&b.name));
    actions
}

/// The language server is asked for the last segment of a qualified query (`Create` for
/// `Permission.OrderRefunds.Create`): servers match symbol names, not containers.
fn symbol_server_query(query: &str) -> &str {
    query
        .rsplit('.')
        .find(|segment| !segment.is_empty())
        .unwrap_or(query)
}

async fn rank_symbols(
    symbols: Vec<Symbol>,
    query: &str,
    executor: BackgroundExecutor,
) -> Vec<SymbolMatch> {
    // As in Rider, a qualified query is matched against `container.name`.
    let qualified = query.contains('.');
    let prefixes = symbols
        .iter()
        .map(|symbol| match &symbol.container_name {
            Some(container) if qualified => format!("{container}."),
            _ => String::new(),
        })
        .collect::<Vec<_>>();
    let candidates = symbols
        .iter()
        .zip(&prefixes)
        .enumerate()
        .map(|(id, (symbol, prefix))| {
            StringMatchCandidate::new(id, format!("{prefix}{}", symbol.label.filter_text()))
        })
        .collect::<Vec<_>>();
    let matches = fuzzy_nucleo::match_strings_async(
        &candidates,
        query,
        StringMatchOptions {
            max_results: MaxResults::limit::<100>(),
            ..Default::default()
        },
        executor,
    )
    .await;
    let mut symbols = symbols.into_iter().map(Some).collect::<Vec<_>>();
    matches
        .into_iter()
        .filter_map(|string_match| {
            let id = string_match.candidate_id;
            let symbol = symbols.get_mut(id)?.take()?;
            let prefix_len = prefixes.get(id)?.len();
            let container_len = prefix_len.saturating_sub(1);
            let filter_start = symbol.label.filter_range.start;
            Some(SymbolMatch {
                positions: string_match
                    .positions
                    .iter()
                    .filter_map(|position| position.checked_sub(prefix_len))
                    .map(|position| position + filter_start)
                    .collect(),
                container_positions: string_match
                    .positions
                    .iter()
                    .copied()
                    .filter(|position| *position < container_len)
                    .collect(),
                symbol,
            })
        })
        .collect()
}

async fn collect_text_matches(
    results: SearchResults<SearchResult>,
    path_style: PathStyle,
    cx: &mut AsyncWindowContext,
) -> Vec<TextMatch> {
    // The search stops when `_search` is dropped, i.e. once enough matches are collected.
    let SearchResults {
        task_handle: _search,
        rx,
    } = results;
    let mut rx = pin!(rx);
    let mut text_matches = Vec::new();
    while text_matches.len() < MAX_TEXT_MATCHES
        && let Some(result) = rx.next().await
    {
        match result {
            SearchResult::Buffer { buffer, ranges } => {
                let buffer_matches = buffer.read_with(cx, |buffer_ref, _| {
                    text_matches_in_buffer(&buffer, buffer_ref, ranges, path_style)
                });
                text_matches.extend(buffer_matches);
            }
            SearchResult::LimitReached => break,
            SearchResult::WaitingForScan | SearchResult::Searching => {}
        }
    }
    text_matches.truncate(MAX_TEXT_MATCHES);
    text_matches
}

fn text_matches_in_buffer(
    buffer: &Entity<Buffer>,
    buffer_ref: &Buffer,
    ranges: Vec<Range<Anchor>>,
    path_style: PathStyle,
) -> Vec<TextMatch> {
    let path = buffer_ref
        .file()
        .map(|file| file.path().display(path_style).into_owned())
        .unwrap_or_default();
    // A line with several matches is one result with all of them highlighted.
    let mut text_matches: Vec<TextMatch> = Vec::new();
    for range in ranges {
        let start = range.start.to_point(buffer_ref);
        let end = range.end.to_point(buffer_ref);
        let line_len = buffer_ref.line_len(start.row);
        let full_line = buffer_ref
            .text_for_range(Point::new(start.row, 0)..Point::new(start.row, line_len))
            .collect::<String>();
        let indent = full_line.len() - full_line.trim_start().len();
        let mut line = full_line.trim().to_owned();
        line.truncate(line.floor_char_boundary(MAX_TEXT_LINE_LEN));
        let shown_len = line.len();
        let match_start = start.column as usize;
        let match_end = if end.row == start.row {
            end.column
        } else {
            line_len
        } as usize;
        let positions = full_line
            .get(match_start..match_end)
            .unwrap_or_default()
            .char_indices()
            .filter_map(|(offset, _)| (match_start + offset).checked_sub(indent))
            .filter(|position| *position < shown_len);
        match text_matches.last_mut() {
            Some(previous) if previous.row == start.row => previous.positions.extend(positions),
            _ => text_matches.push(TextMatch {
                buffer: buffer.clone(),
                position: range.start,
                path: path.clone(),
                row: start.row,
                line,
                positions: positions.collect(),
            }),
        }
    }
    text_matches
}

fn open_in_editor(
    workspace: &mut Workspace,
    buffer: Entity<Buffer>,
    position: Anchor,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let editor =
        workspace.open_project_item::<Editor>(None, buffer, true, true, true, true, window, cx);
    editor.update(cx, |editor, cx| {
        let Some(anchor) = editor
            .buffer()
            .read(cx)
            .snapshot(cx)
            .anchor_in_buffer(position)
        else {
            return;
        };
        editor.change_selections(
            SelectionEffects::scroll(Autoscroll::center()).unfold(),
            window,
            cx,
            |selections| selections.select_ranges([anchor..anchor]),
        );
    });
}

pub struct SearchEverywhereDelegate {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    previous_focus_handle: FocusHandle,
    tab: Tab,
    query: String,
    recent_files: Vec<FileMatch>,
    actions: Vec<ActionEntry>,
    files: Vec<FileMatch>,
    symbols: Vec<SymbolMatch>,
    action_matches: Vec<StringMatch>,
    text_matches: Vec<TextMatch>,
    /// Kept apart from the picker's match update, so Enter doesn't wait for the project search.
    text_search: Task<()>,
    symbols_pending: bool,
    rows: Vec<Row>,
    selected_index: usize,
}

impl SearchEverywhereDelegate {
    fn file_candidate_sets(&self, cx: &App) -> Vec<PathMatchCandidateSet> {
        let worktrees = self
            .project
            .read(cx)
            .visible_worktrees(cx)
            .collect::<Vec<_>>();
        let include_root_name = worktrees.len() > 1;
        worktrees
            .into_iter()
            .map(|worktree| {
                let worktree = worktree.read(cx);
                PathMatchCandidateSet {
                    snapshot: worktree.snapshot(),
                    include_ignored: worktree.root_entry().is_some_and(|entry| entry.is_ignored),
                    include_root_name,
                    candidates: Candidates::Files,
                }
            })
            .collect()
    }

    fn match_actions(&self, query: &str) -> Vec<StringMatch> {
        let candidates = self
            .actions
            .iter()
            .enumerate()
            .map(|(id, entry)| StringMatchCandidate::from_shared(id, entry.name.clone()))
            .collect::<Vec<_>>();
        fuzzy_nucleo::match_strings(
            &candidates,
            &normalize_action_query(query),
            StringMatchOptions::default(),
        )
    }

    /// `keep_selection` is for results that arrive late for the current query: if the user has
    /// already moved the selection, it stays on the same row.
    fn rebuild_rows(&mut self, keep_selection: bool, cx: &mut Context<Picker<Self>>) {
        let first_selectable = |rows: &[Row]| rows.iter().position(Row::is_selectable);
        let moved_from = (keep_selection
            && first_selectable(&self.rows) != Some(self.selected_index))
        .then(|| self.rows.get(self.selected_index).cloned())
        .flatten();
        let language_servers = LanguageServers::state(self.project.read(cx), cx);
        self.rows = self.build_rows(language_servers);
        self.selected_index = moved_from
            .and_then(|row| self.rows.iter().position(|new_row| *new_row == row))
            .or_else(|| first_selectable(&self.rows))
            .unwrap_or(0);
        cx.notify();
    }

    fn search_text(
        &self,
        text_query: SearchQuery,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let path_style = self.project.read(cx).path_style(cx);
        cx.spawn_in(window, async move |picker, cx| {
            cx.background_executor().timer(TEXT_SEARCH_DEBOUNCE).await;
            let Ok(results) = picker.update(cx, |picker, cx| {
                picker
                    .delegate
                    .project
                    .update(cx, |project, cx| project.search(text_query, cx))
            }) else {
                return;
            };
            let text_matches = collect_text_matches(results, path_style, cx).await;
            picker
                .update(cx, |picker, cx| {
                    picker.delegate.text_matches = text_matches;
                    picker.delegate.rebuild_rows(true, cx);
                })
                .ok();
        })
    }

    fn build_rows(&self, language_servers: LanguageServers) -> Vec<Row> {
        let symbols_of = |types: bool| {
            self.symbols
                .iter()
                .enumerate()
                .filter(move |(_, symbol_match)| is_type(symbol_match.symbol.kind) == types)
                .map(|(ix, _)| Row::Symbol(ix))
        };
        let files = (0..self.files.len()).map(Row::File);
        let actions = (0..self.action_matches.len()).map(Row::Action);
        let texts = (0..self.text_matches.len()).map(Row::Text);

        let mut rows = Vec::new();
        match self.tab {
            Tab::All if self.query.is_empty() => {
                push_section(&mut rows, Section::RecentFiles, files, usize::MAX)
            }
            Tab::All => {
                push_section(&mut rows, Section::Types, symbols_of(true), SECTION_LIMIT);
                push_section(
                    &mut rows,
                    Section::Symbols,
                    symbols_of(false),
                    SECTION_LIMIT,
                );
                push_section(&mut rows, Section::Files, files, SECTION_LIMIT);
                push_section(&mut rows, Section::Actions, actions, SECTION_LIMIT);
                push_section(&mut rows, Section::Text, texts, SECTION_LIMIT);
            }
            Tab::Types => rows.extend(symbols_of(true)),
            Tab::Symbols => rows.extend((0..self.symbols.len()).map(Row::Symbol)),
            Tab::Files => rows.extend(files),
            Tab::Actions => rows.extend(actions),
            Tab::Text if !self.query.is_empty() => {
                rows.extend(texts);
                rows.push(Row::FindInFiles);
            }
            Tab::Text => {}
        }
        if rows.is_empty() {
            rows.push(Row::Hint(self.empty_hint(language_servers).into()));
        }
        rows
    }

    fn empty_hint(&self, language_servers: LanguageServers) -> &'static str {
        let symbol_tab = matches!(self.tab, Tab::Types | Tab::Symbols);
        if symbol_tab && language_servers == LanguageServers::NotRunning {
            "No language server is running: types and symbols are unavailable"
        } else if self.query.is_empty() {
            match self.tab {
                Tab::All | Tab::Files => "No recently opened files",
                Tab::Text => "Type the text to find in files",
                _ => "Type to search",
            }
        } else if symbol_tab && self.symbols_pending {
            "Searching…"
        } else if symbol_tab && language_servers == LanguageServers::Loading {
            "Nothing found yet: the language server is still loading"
        } else {
            "Nothing found"
        }
    }

    fn open_symbol(&self, symbol: Symbol, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let buffer = self.project.update(cx, |project, cx| {
            project.open_buffer_for_symbol(&symbol, cx)
        });
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let buffer = buffer.await?;
            workspace.update_in(cx, |workspace, window, cx| {
                let buffer_ref = buffer.read(cx);
                let position = buffer_ref
                    .anchor_before(buffer_ref.clip_point_utf16(symbol.range.start, Bias::Left));
                open_in_editor(workspace, buffer, position, window, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn render_file(&self, file: &FileMatch, cx: &App) -> impl IntoElement {
        let file_name = file.project_path.path.file_name().unwrap_or_default();
        let parent = file
            .display_path
            .strip_suffix(file_name)
            .unwrap_or_default();
        let name_start = parent.len();
        let directory = parent.trim_end_matches(['/', '\\']).to_owned();
        let name_positions = file
            .positions
            .iter()
            .filter(|position| **position >= name_start)
            .map(|position| position - name_start)
            .collect();
        let directory_positions = file
            .positions
            .iter()
            .copied()
            .filter(|position| *position < directory.len())
            .collect::<Vec<_>>();
        let (directory, directory_positions) = shorten_path(&directory, &directory_positions);
        h_flex()
            .gap_2()
            .min_w_0()
            .children(
                FileIcons::get_icon(Path::new(file_name), cx)
                    .map(|icon| Icon::from_path(icon).color(Color::Muted)),
            )
            .child(HighlightedLabel::new(file_name.to_owned(), name_positions))
            .child(
                HighlightedLabel::new(directory, directory_positions)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
            )
    }

    fn render_symbol(&self, symbol_match: &SymbolMatch, cx: &App) -> (Div, Label, SharedString) {
        let symbol = &symbol_match.symbol;
        let location = match &symbol.path {
            SymbolLocation::InProject(project_path) => project_path
                .path
                .display(self.project.read(cx).path_style(cx)),
            SymbolLocation::OutsideProject { abs_path, .. } => abs_path.to_string_lossy(),
        };
        let (location, full_location) = location_label(&location, symbol.range.start.0.row);
        let name = h_flex()
            .gap_2()
            .min_w_0()
            .child(HighlightedLabel::new(
                symbol.label.text.clone(),
                symbol_match.positions.clone(),
            ))
            .children(symbol.container_name.as_ref().map(|container| {
                HighlightedLabel::new(container.clone(), symbol_match.container_positions.clone())
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate()
            }));
        (name, location, full_location)
    }
}

/// Cuts a path in the middle, keeping its first segment and its last one (the file name), so
/// results keep the room: `backend/Shop.Domain/AccessManagement/Permission.cs` becomes
/// `backend/../Permission.cs`. Positions of matched characters follow the cut.
fn shorten_path(path: &str, positions: &[usize]) -> (String, Vec<usize>) {
    let is_separator = |c: char| matches!(c, '/' | '\\');
    let first_start = path.len() - path.trim_start_matches(is_separator).len();
    let cut = path[first_start..]
        .find(is_separator)
        .map(|ix| first_start + ix + 1)
        .zip(path.rfind(is_separator))
        // Cutting fewer characters than ".." adds would only make the path longer.
        .filter(|(start, end)| end.saturating_sub(*start) > 2);
    let Some((start, end)) = cut else {
        return (path.to_owned(), positions.to_vec());
    };
    let shortened = format!("{}..{}", &path[..start], &path[end..]);
    let positions = positions
        .iter()
        .filter(|position| !(start..end).contains(*position))
        .map(|&position| {
            if position >= end {
                position - end + start + 2
            } else {
                position
            }
        })
        .collect();
    (shortened, positions)
}

/// A result's location on the right of its row: short, and the first to shrink. The full
/// location is for the row's tooltip.
fn location_label(path: &str, row: u32) -> (Label, SharedString) {
    let line = row + 1;
    let (short_path, _) = shorten_path(path, &[]);
    let label = Label::new(format!("{short_path}:{line}"))
        .size(LabelSize::Small)
        .color(Color::Muted)
        .truncate_start();
    (label, format!("{path}:{line}").into())
}

fn push_section(
    rows: &mut Vec<Row>,
    section: Section,
    items: impl Iterator<Item = Row>,
    limit: usize,
) {
    let mut items = items.take(limit).peekable();
    if items.peek().is_some() {
        rows.push(Row::Section(section));
        rows.extend(items);
    }
}

impl PickerDelegate for SearchEverywhereDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "search everywhere"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Search types, symbols, files, actions and text…".into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        None
    }

    fn match_count(&self) -> usize {
        self.rows.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = ix;
    }

    fn can_select(&self, ix: usize, _: &mut Window, _: &mut Context<Picker<Self>>) -> bool {
        self.rows.get(ix).is_some_and(Row::is_selectable)
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.trim().to_owned();
        let tab = self.tab;
        let file_sets =
            (tab.searches_files() && !query.is_empty()).then(|| self.file_candidate_sets(cx));
        let symbols = (tab.searches_symbols() && !query.is_empty()).then(|| {
            self.project.update(cx, |project, cx| {
                project.symbols(symbol_server_query(&query), cx)
            })
        });
        let text_query = (tab.searches_text() && query.chars().count() >= MIN_TEXT_QUERY_CHARS)
            .then(|| {
                SearchQuery::text(
                    &query,
                    false,
                    false,
                    false,
                    PathMatcher::default(),
                    PathMatcher::default(),
                    false,
                    None,
                )
                .log_err()
            })
            .flatten();

        // Results that are still being searched for keep their previous values until the new
        // ones arrive, so the list doesn't flicker on every keystroke.
        if file_sets.is_none() {
            self.files = if tab.searches_files() {
                self.recent_files.clone()
            } else {
                Vec::new()
            };
        }
        if symbols.is_none() {
            self.symbols.clear();
        }
        // Text search is debounced, so matches of an older query would linger too long.
        if text_query.is_none() || query != self.query {
            self.text_matches.clear();
        }
        self.action_matches = if tab == Tab::Actions || (tab == Tab::All && !query.is_empty()) {
            self.match_actions(&query)
        } else {
            Vec::new()
        };
        self.symbols_pending = symbols.is_some();
        self.query = query.clone();
        self.rebuild_rows(false, cx);
        self.text_search = match text_query {
            Some(text_query) => self.search_text(text_query, window, cx),
            None => Task::ready(()),
        };
        if file_sets.is_none() && symbols.is_none() {
            return Task::ready(());
        }

        let path_style = self.project.read(cx).path_style(cx);
        cx.spawn_in(window, async move |picker, cx| {
            if let Some(file_sets) = file_sets {
                let files = fuzzy_nucleo::match_path_sets(
                    file_sets.as_slice(),
                    &query,
                    &None,
                    PathMatchOptions {
                        max_results: MaxResults::limit::<100>(),
                        ..Default::default()
                    },
                    cx.background_executor().clone(),
                )
                .await
                .into_iter()
                .map(|path_match| FileMatch {
                    display_path: path_match
                        .path_prefix
                        .join(&path_match.path)
                        .display(path_style)
                        .into_owned(),
                    positions: path_match.positions,
                    project_path: ProjectPath {
                        worktree_id: WorktreeId::from_usize(path_match.worktree_id),
                        path: path_match.path,
                    },
                })
                .collect();
                let updated = picker.update(cx, |picker, cx| {
                    picker.delegate.files = files;
                    picker.delegate.rebuild_rows(true, cx);
                });
                if updated.is_err() {
                    return;
                }
            }
            if let Some(symbols) = symbols {
                let symbols = symbols.await.log_err().unwrap_or_default();
                let symbols = rank_symbols(symbols, &query, cx.background_executor().clone()).await;
                picker
                    .update(cx, |picker, cx| {
                        picker.delegate.symbols = symbols;
                        picker.delegate.symbols_pending = false;
                        picker.delegate.rebuild_rows(true, cx);
                    })
                    .ok();
            }
        })
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        match self.rows.get(self.selected_index) {
            Some(Row::File(ix)) => {
                let Some(file) = self.files.get(*ix) else {
                    return;
                };
                let project_path = file.project_path.clone();
                if let Some(open) = self
                    .workspace
                    .update(cx, |workspace, cx| {
                        workspace.open_path(project_path, None, true, window, cx)
                    })
                    .log_err()
                {
                    open.detach_and_log_err(cx);
                }
            }
            Some(Row::Symbol(ix)) => {
                let Some(symbol_match) = self.symbols.get(*ix) else {
                    return;
                };
                self.open_symbol(symbol_match.symbol.clone(), window, cx);
            }
            Some(Row::Action(ix)) => {
                let Some(entry) = self
                    .action_matches
                    .get(*ix)
                    .and_then(|string_match| self.actions.get(string_match.candidate_id))
                else {
                    return;
                };
                let action = entry.action.boxed_clone();
                window.focus(&self.previous_focus_handle, cx);
                cx.emit(DismissEvent);
                window.dispatch_action(action, cx);
                return;
            }
            Some(Row::Text(ix)) => {
                let Some(text_match) = self.text_matches.get(*ix) else {
                    return;
                };
                let buffer = text_match.buffer.clone();
                let position = text_match.position;
                self.workspace
                    .update(cx, |workspace, cx| {
                        open_in_editor(workspace, buffer, position, window, cx)
                    })
                    .log_err();
            }
            Some(Row::FindInFiles) => {
                let action = DeploySearch {
                    query: Some(self.query.clone()),
                    ..DeploySearch::default()
                };
                window.focus(&self.previous_focus_handle, cx);
                cx.emit(DismissEvent);
                window.dispatch_action(action.boxed_clone(), cx);
                return;
            }
            Some(Row::Section(_) | Row::Hint(_)) | None => return,
        }
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _: &mut Window, _: &mut Context<Picker<Self>>) {}

    fn render_header(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        Some(
            h_flex()
                .px_2()
                .py_1()
                .gap_1()
                .children(Tab::ORDER.into_iter().map(|tab| {
                    Button::new(tab.label(), tab.label())
                        .toggle_state(tab == self.tab)
                        .on_click(cx.listener(move |picker, _, window, cx| {
                            picker.delegate.tab = tab;
                            picker.refresh(window, cx);
                        }))
                }))
                .into_any_element(),
        )
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        // Every row holds one default-size label, so all rows are as tall as the uniform list
        // expects.
        let item = ListItem::new(ix)
            .inset(true)
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(selected);
        Some(match self.rows.get(ix)? {
            Row::Section(section) => item
                .selectable(false)
                .child(Label::new(section.label()).color(Color::Muted)),
            Row::Hint(hint) => item
                .selectable(false)
                .child(Label::new(hint.clone()).color(Color::Muted)),
            Row::File(file_ix) => {
                let file = self.files.get(*file_ix)?;
                item.tooltip(Tooltip::text(file.display_path.clone()))
                    .child(self.render_file(file, cx))
            }
            Row::Symbol(symbol_ix) => {
                let (name, location, full_location) =
                    self.render_symbol(self.symbols.get(*symbol_ix)?, cx);
                item.tooltip(Tooltip::text(full_location))
                    .child(name)
                    .end_slot(location)
            }
            Row::Action(action_ix) => {
                let string_match = self.action_matches.get(*action_ix)?;
                let entry = self.actions.get(string_match.candidate_id)?;
                item.child(HighlightedLabel::new(
                    entry.name.clone(),
                    string_match.positions.clone(),
                ))
                .end_slot(KeyBinding::for_action_in(
                    &*entry.action,
                    &self.previous_focus_handle,
                    cx,
                ))
            }
            Row::Text(text_ix) => {
                let text_match = self.text_matches.get(*text_ix)?;
                let (location, full_location) = location_label(&text_match.path, text_match.row);
                item.tooltip(Tooltip::text(full_location))
                    .child(
                        HighlightedLabel::new(
                            text_match.line.clone(),
                            text_match.positions.clone(),
                        )
                        .truncate(),
                    )
                    .end_slot(location)
            }
            Row::FindInFiles => item
                .start_slot(Icon::new(IconName::MagnifyingGlass).color(Color::Muted))
                .child(Label::new(format!("Find “{}” in files", self.query))),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use gpui::{TestAppContext, VisualTestContext};
    use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
    use project::FakeFs;
    use serde_json::json;
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        time::Duration,
    };
    use util::{path, rel_path::rel_path};
    use workspace::{AppState, MultiWorkspace};

    actions!(search_everywhere_test, [OpenWidgetGallery]);

    #[test]
    fn test_shorten_path() {
        let shorten = |path| shorten_path(path, &[]).0;
        assert_eq!(
            shorten("backend/Acme.Shop.Orders.Domain/AccessManagement/Permission.cs"),
            "backend/../Permission.cs"
        );
        assert_eq!(shorten("src/Permission.cs"), "src/Permission.cs");
        assert_eq!(shorten("Permission.cs"), "Permission.cs");
        assert_eq!(shorten("a/b/c.cs"), "a/b/c.cs");
        assert_eq!(shorten("/Users/me/work/src/File.cs"), "/Users/../File.cs");
        assert_eq!(shorten("C:\\work\\src\\app\\File.cs"), "C:\\..\\File.cs");

        // `a` stays, `D` is cut out, `P` moves with the file name.
        assert_eq!(
            shorten_path("app/Domain/Access/Perm.cs", &[0, 4, 18]),
            ("app/../Perm.cs".to_string(), vec![0, 7])
        );
    }

    #[gpui::test]
    async fn test_qualified_query_matches_symbol_container(cx: &mut TestAppContext) {
        let fs = init_test(cx);
        fs.insert_tree(path!("/dir"), json!({ "main.rs": "" }))
            .await;
        let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
        let mut fake_servers = register_rust_language_server(&project, cx);
        let _buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/dir/main.rs"), cx)
            })
            .await
            .unwrap();
        let fake_server = fake_servers.next().await.unwrap();
        let server_queries = Arc::new(std::sync::Mutex::new(Vec::new()));
        fake_server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>({
            let server_queries = server_queries.clone();
            move |params, _| {
                server_queries.lock().unwrap().push(params.query);
                // Roslyn puts the containing types, decorated, into `containerName`.
                let in_container = |name, kind, container: &str| lsp::SymbolInformation {
                    container_name: Some(container.to_string()),
                    ..symbol(name, kind, path!("/dir/main.rs"))
                };
                async move {
                    Ok(Some(lsp::WorkspaceSymbolResponse::Flat(vec![
                        in_container(
                            "Create",
                            lsp::SymbolKind::METHOD,
                            "in OrderService (project Shop)",
                        ),
                        in_container(
                            "Create",
                            lsp::SymbolKind::FIELD,
                            "in Permission.OrderRefunds (project Shop)",
                        ),
                    ])))
                }
            }
        });

        let (workspace, _, cx) = open_workspace(project, cx).await;
        let picker = open_search_everywhere(&workspace, cx);
        cx.simulate_input("Permission.OrderRefunds.Create");
        cx.run_until_parked();

        assert_eq!(
            row_texts(&picker, cx)[..2],
            [
                "Symbols",
                "Create (in Permission.OrderRefunds (project Shop))"
            ]
        );
        assert_eq!(
            server_queries.lock().unwrap().last().map(String::as_str),
            Some("Create")
        );
    }

    #[gpui::test]
    async fn test_text_matches_in_text_and_all_tabs(cx: &mut TestAppContext) {
        let fs = init_test(cx);
        fs.insert_tree(
            path!("/dir"),
            json!({
                "main.rs": "",
                "Other.cs": "class Other {}\n",
                "Startup.cs": "using Shop;\n\n    var create = Permission.OrderRefunds.Create;\n",
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
        let (workspace, _, cx) = open_workspace(project, cx).await;
        let picker = open_search_everywhere(&workspace, cx);
        let text_match = "Startup.cs:3: var create = Permission.OrderRefunds.Create;";

        cx.simulate_input("OrderRefunds.Create");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        let rows = row_texts(&picker, cx);
        let text_section = rows.iter().position(|row| row == "Text");
        assert_eq!(
            text_section
                .and_then(|ix| rows.get(ix + 1))
                .map(String::as_str),
            Some(text_match),
            "All tab must show a Text section: {rows:?}"
        );

        cx.simulate_keystrokes("shift-tab");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(current_tab(&picker, cx), Tab::Text);
        assert_eq!(
            row_texts(&picker, cx),
            [text_match, "Find “OrderRefunds.Create” in files"]
        );

        picker.update_in(cx, |picker, window, cx| {
            picker.delegate.confirm(false, window, cx)
        });
        cx.run_until_parked();
        let active_path = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
        });
        assert_eq!(active_path.unwrap().path.as_ref(), rel_path("Startup.cs"));
        let editor = workspace
            .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
            .unwrap();
        let cursor_row = editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            editor
                .selections
                .newest::<language::Point>(&snapshot)
                .head()
                .row
        });
        assert_eq!(cursor_row, 2);
    }

    #[gpui::test]
    async fn test_one_text_match_per_file_line(cx: &mut TestAppContext) {
        let fs = init_test(cx);
        let line = "[Authorize(Permission.Refunds.Create, Permission.Refunds.CreateMany)]";
        fs.insert_tree(
            path!("/dir"),
            json!({
                "main.rs": "",
                "Controller.cs": format!("class C {{\n    {line}\n}}\n"),
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
        let (workspace, _, cx) = open_workspace(project.clone(), cx).await;
        // The file is also open in an editor, so the search sees an open buffer for it.
        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path("Controller.cs")),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        let picker = open_search_everywhere(&workspace, cx);

        let query = "Permission.Refunds.Create";
        cx.simulate_input(query);
        cx.simulate_keystrokes("shift-tab");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();

        assert_eq!(
            row_texts(&picker, cx),
            [
                format!("Controller.cs:2: {line}"),
                format!("Find “{query}” in files"),
            ]
        );
        let highlighted = picker.read_with(cx, |picker, _| {
            picker.delegate.text_matches[0].positions.len()
        });
        assert_eq!(
            highlighted,
            2 * query.len(),
            "both occurrences are highlighted"
        );
    }

    #[gpui::test]
    async fn test_late_text_matches_neither_delay_enter_nor_move_selection(
        cx: &mut TestAppContext,
    ) {
        let fs = init_test(cx);
        fs.insert_tree(
            path!("/dir"),
            json!({
                "main.rs": "",
                "CreateOrder.cs": "",
                "CreateUser.cs": "",
                "Startup.cs": "var user = CreateUser();\n",
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
        let (workspace, _, cx) = open_workspace(project, cx).await;
        let picker = open_search_everywhere(&workspace, cx);

        cx.simulate_input("Create");
        cx.run_until_parked();
        let rows = row_texts(&picker, cx);
        assert!(!rows.iter().any(|row| row == "Text"), "{rows:?}");
        let (second_file_row, second_file) = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.starts_with("Create"))
            .nth(1)
            .unwrap();
        let second_file = second_file.clone();
        picker.update(cx, |picker, _| {
            picker.delegate.selected_index = second_file_row
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        let rows = row_texts(&picker, cx);
        assert!(rows.iter().any(|row| row == "Text"), "{rows:?}");
        let selected_row = picker.read_with(cx, |picker, _| picker.delegate.selected_index);
        assert_eq!(rows[selected_row], second_file);

        // A new query: its text search is still waiting for the debounce when Enter is pressed.
        cx.simulate_input("x");
        cx.simulate_keystrokes("backspace");
        cx.run_until_parked();
        let rows = row_texts(&picker, cx);
        let selected_row = picker.read_with(cx, |picker, _| picker.delegate.selected_index);
        let selected_file = rows[selected_row].clone();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let active_path = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
        });
        assert_eq!(active_path.unwrap().path.as_ref(), rel_path(&selected_file));
    }

    #[gpui::test]
    async fn test_all_tab_combines_sources_and_tabs_filter(cx: &mut TestAppContext) {
        let fs = init_test(cx);
        fs.insert_tree(
            path!("/dir"),
            json!({ "main.rs": "", "widget.rs": "", "lib.rs": "" }),
        )
        .await;
        let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
        let mut fake_servers = register_rust_language_server(&project, cx);
        let _buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/dir/main.rs"), cx)
            })
            .await
            .unwrap();
        let fake_server = fake_servers.next().await.unwrap();
        fake_server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>(|_, _| async move {
            Ok(Some(lsp::WorkspaceSymbolResponse::Flat(vec![
                symbol("Widget", lsp::SymbolKind::CLASS, path!("/dir/widget.rs")),
                symbol(
                    "widget_size",
                    lsp::SymbolKind::FUNCTION,
                    path!("/dir/widget.rs"),
                ),
                symbol(
                    "IWidget",
                    lsp::SymbolKind::INTERFACE,
                    path!("/dir/widget.rs"),
                ),
            ])))
        });

        let (workspace, _, cx) = open_workspace(project, cx).await;
        let picker = open_search_everywhere(&workspace, cx);
        cx.simulate_input("widget");
        cx.run_until_parked();

        let rows = row_texts(&picker, cx);
        let section_starts = ["Types", "Symbols", "Files", "Actions"]
            .map(|section| rows.iter().position(|row| row == section));
        assert!(
            section_starts.windows(2).all(|pair| pair[0] < pair[1]),
            "All tab must show sections Types, Symbols, Files, Actions in this order: {rows:?}"
        );
        assert_eq!(
            rows[..6],
            [
                "Types",
                "Widget",
                "IWidget",
                "Symbols",
                "widget_size",
                "Files"
            ]
        );
        assert_eq!(rows[6], "widget.rs");
        let actions_start = rows.iter().position(|row| row == "Actions").unwrap();
        assert_eq!(
            rows[actions_start + 1],
            "search everywhere test: open widget gallery"
        );
        assert!(rows.len() - actions_start - 1 <= SECTION_LIMIT);

        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        assert_eq!(current_tab(&picker, cx), Tab::Types);
        assert_eq!(row_texts(&picker, cx), ["Widget", "IWidget"]);

        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        assert_eq!(current_tab(&picker, cx), Tab::Files);
        assert_eq!(row_texts(&picker, cx), ["widget.rs"]);

        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        assert_eq!(current_tab(&picker, cx), Tab::Symbols);
        assert_eq!(row_texts(&picker, cx), ["Widget", "widget_size", "IWidget"]);

        cx.simulate_keystrokes("shift-tab shift-tab shift-tab");
        cx.run_until_parked();
        assert_eq!(current_tab(&picker, cx), Tab::All);
        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        assert_eq!(current_tab(&picker, cx), Tab::Text);
        assert_eq!(row_texts(&picker, cx), ["Find “widget” in files"]);
    }

    #[gpui::test]
    async fn test_works_without_language_server(cx: &mut TestAppContext) {
        let fs = init_test(cx);
        fs.insert_tree(
            path!("/dir"),
            json!({ "main.rs": "", "Program.cs": "", "Startup.cs": "" }),
        )
        .await;
        let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
        let (workspace, _, cx) = open_workspace(project, cx).await;

        let picker = open_search_everywhere(&workspace, cx);
        assert_eq!(row_texts(&picker, cx), ["Recent Files", "main.rs"]);

        cx.simulate_input("prog");
        cx.run_until_parked();
        let rows = row_texts(&picker, cx);
        assert_eq!(rows[..2], ["Files", "Program.cs"]);
        assert!(!rows.iter().any(|row| row == "Types" || row == "Symbols"));

        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        assert_eq!(
            row_texts(&picker, cx),
            ["No language server is running: types and symbols are unavailable"]
        );
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        assert_eq!(row_texts(&picker, cx), ["Program.cs"]);

        picker.update_in(cx, |picker, window, cx| {
            picker.delegate.confirm(false, window, cx)
        });
        cx.run_until_parked();
        let active_path = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
        });
        assert_eq!(active_path.unwrap().path.as_ref(), rel_path("Program.cs"));
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<SearchEverywhere>(cx).is_none()
        }));
    }

    #[gpui::test]
    async fn test_confirm_runs_action_and_finds_text(cx: &mut TestAppContext) {
        let fs = init_test(cx);
        fs.insert_tree(path!("/dir"), json!({ "main.rs": "" }))
            .await;
        let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
        let (workspace, gallery_openings, cx) = open_workspace(project, cx).await;
        let searched_queries = Rc::new(RefCell::new(Vec::new()));
        workspace.update(cx, |workspace, cx| {
            let searched_queries = searched_queries.clone();
            workspace.register_action(move |_, action: &DeploySearch, _, _| {
                searched_queries.borrow_mut().push(action.query.clone());
            });
            cx.notify();
        });
        cx.run_until_parked();

        let picker = open_search_everywhere(&workspace, cx);
        cx.simulate_input("open widget gallery");
        cx.run_until_parked();
        let rows = row_texts(&picker, cx);
        let action_row = rows
            .iter()
            .position(|row| row == "search everywhere test: open widget gallery")
            .unwrap();
        picker.update_in(cx, |picker, window, cx| {
            picker.delegate.selected_index = action_row;
            picker.delegate.confirm(false, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(gallery_openings.get(), 1);

        let picker = open_search_everywhere(&workspace, cx);
        cx.simulate_input("needle");
        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        assert_eq!(current_tab(&picker, cx), Tab::Text);
        picker.update_in(cx, |picker, window, cx| {
            picker.delegate.confirm(false, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(*searched_queries.borrow(), [Some("needle".to_string())]);
    }

    fn init_test(cx: &mut TestAppContext) -> Arc<FakeFs> {
        cx.update(|cx| {
            AppState::test(cx);
            editor::init(cx);
            init(cx);
            cx.bind_keys([
                gpui::KeyBinding::new("tab", ConfirmCompletion, Some("Picker > Editor")),
                gpui::KeyBinding::new("shift-tab", Backtab, Some("Editor")),
                gpui::KeyBinding::new("enter", menu::Confirm, None),
                gpui::KeyBinding::new("backspace", editor::actions::Backspace, Some("Editor")),
            ]);
        });
        FakeFs::new(cx.executor())
    }

    async fn open_workspace(
        project: Entity<Project>,
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, Rc<Cell<usize>>, &mut VisualTestContext) {
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let gallery_openings = Rc::new(Cell::new(0));
        workspace.update(cx, |workspace, _| {
            let gallery_openings = gallery_openings.clone();
            workspace.register_action(move |_, _: &OpenWidgetGallery, _, _| {
                gallery_openings.set(gallery_openings.get() + 1);
            });
        });
        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path((worktree_id, rel_path("main.rs")), None, true, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        (workspace, gallery_openings, cx)
    }

    fn open_search_everywhere(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<Picker<SearchEverywhereDelegate>> {
        cx.dispatch_action(Toggle);
        cx.run_until_parked();
        workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<SearchEverywhere>(cx)
                .expect("search everywhere is not open")
                .read(cx)
                .picker
                .clone()
        })
    }

    fn current_tab(
        picker: &Entity<Picker<SearchEverywhereDelegate>>,
        cx: &mut VisualTestContext,
    ) -> Tab {
        picker.read_with(cx, |picker, _| picker.delegate.tab)
    }

    fn row_texts(
        picker: &Entity<Picker<SearchEverywhereDelegate>>,
        cx: &mut VisualTestContext,
    ) -> Vec<String> {
        picker.read_with(cx, |picker, _| {
            let delegate = &picker.delegate;
            delegate
                .rows
                .iter()
                .map(|row| match row {
                    Row::Section(section) => section.label().to_string(),
                    Row::Hint(hint) => hint.to_string(),
                    Row::File(ix) => delegate.files[*ix].display_path.clone(),
                    Row::Symbol(ix) => {
                        let symbol = &delegate.symbols[*ix].symbol;
                        match &symbol.container_name {
                            Some(container) => format!("{} ({container})", symbol.name),
                            None => symbol.name.clone(),
                        }
                    }
                    Row::Action(ix) => delegate.actions[delegate.action_matches[*ix].candidate_id]
                        .name
                        .to_string(),
                    Row::Text(ix) => {
                        let text_match = &delegate.text_matches[*ix];
                        format!(
                            "{}:{}: {}",
                            text_match.path,
                            text_match.row + 1,
                            text_match.line
                        )
                    }
                    Row::FindInFiles => format!("Find “{}” in files", delegate.query),
                })
                .collect()
        })
    }

    fn register_rust_language_server(
        project: &Entity<Project>,
        cx: &mut TestAppContext,
    ) -> futures::channel::mpsc::UnboundedReceiver<lsp::FakeLanguageServer> {
        let language_registry = project.read_with(cx, |project, _| project.languages().clone());
        language_registry.add(Arc::new(Language::new(
            LanguageConfig {
                name: "Rust".into(),
                matcher: LanguageMatcher {
                    path_suffixes: vec!["rs".into()],
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            },
            None,
        )));
        language_registry.register_fake_lsp(
            "Rust",
            FakeLspAdapter {
                capabilities: lsp::ServerCapabilities {
                    workspace_symbol_provider: Some(lsp::OneOf::Left(true)),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    }

    fn symbol(name: &str, kind: lsp::SymbolKind, path: &str) -> lsp::SymbolInformation {
        #[allow(deprecated)]
        lsp::SymbolInformation {
            name: name.to_string(),
            kind,
            tags: None,
            deprecated: None,
            container_name: None,
            location: lsp::Location::new(
                lsp::Uri::from_file_path(path).unwrap(),
                lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 0)),
            ),
        }
    }
}
