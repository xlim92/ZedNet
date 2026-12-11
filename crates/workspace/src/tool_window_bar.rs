use crate::{
    DockPosition, Workspace, WorkspaceSettings,
    dock::{Dock, PanelHandle, dock_size_is_shared},
    status_bar::add_hide_button_entry,
};
use db::kvp::KeyValueStore;
use gpui::{Anchor, Entity, Focusable as _, Global, Subscription, WeakEntity};
use serde::{Deserialize, Serialize};
use settings::{PanelButtonsPlacement, Settings as _, SettingsStore};
use std::sync::Arc;
use ui::{ContextMenu, CountBadge, Tooltip, prelude::*, right_click_menu};
use util::ResultExt as _;

pub const TOOL_WINDOW_BAR_WIDTH: Pixels = px(32.);

const DOCK_LAYOUT_NAMESPACE: &str = "workspace_dock_layout";
const DOCK_LAYOUT_KEY: &str = "layout";

/// How an open panel shares the window with the editor.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PanelViewMode {
    /// The dock takes its place in the layout and stays open until it is closed.
    Pinned,
    /// The dock opens over the editor and hides when focus moves to the editor or another dock.
    Undock,
}

impl PanelViewMode {
    fn label(self) -> &'static str {
        match self {
            Self::Pinned => "Pinned",
            Self::Undock => "Undock",
        }
    }
}

/// Icon order of every dock and the undocked panels. Panel positions themselves live in the
/// settings of each panel, so this state is global as well rather than per workspace.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct DockLayout {
    #[serde(default)]
    left: Vec<String>,
    #[serde(default)]
    bottom: Vec<String>,
    #[serde(default)]
    right: Vec<String>,
    #[serde(default)]
    undocked: Vec<String>,
    #[serde(default)]
    left_size: Option<Pixels>,
    #[serde(default)]
    bottom_size: Option<Pixels>,
    #[serde(default)]
    right_size: Option<Pixels>,
}

impl Global for DockLayout {}

impl DockLayout {
    fn order(&self, position: DockPosition) -> &[String] {
        match position {
            DockPosition::Left => &self.left,
            DockPosition::Bottom => &self.bottom,
            DockPosition::Right => &self.right,
        }
    }

    fn order_mut(&mut self, position: DockPosition) -> &mut Vec<String> {
        match position {
            DockPosition::Left => &mut self.left,
            DockPosition::Bottom => &mut self.bottom,
            DockPosition::Right => &mut self.right,
        }
    }

    fn size(&self, position: DockPosition) -> Option<Pixels> {
        match position {
            DockPosition::Left => self.left_size,
            DockPosition::Bottom => self.bottom_size,
            DockPosition::Right => self.right_size,
        }
    }

    fn size_mut(&mut self, position: DockPosition) -> &mut Option<Pixels> {
        match position {
            DockPosition::Left => &mut self.left_size,
            DockPosition::Bottom => &mut self.bottom_size,
            DockPosition::Right => &mut self.right_size,
        }
    }
}

/// The layout is only persisted when the app database is installed, which keeps tests from
/// sharing it through the fallback test database.
pub(crate) fn init(cx: &mut App) {
    if !cx.has_global::<db::AppDatabase>() {
        return;
    }
    let layout = KeyValueStore::global(cx)
        .scoped(DOCK_LAYOUT_NAMESPACE)
        .read(DOCK_LAYOUT_KEY)
        .log_err()
        .flatten()
        .and_then(|json| serde_json::from_str::<DockLayout>(&json).log_err());
    if let Some(layout) = layout {
        cx.set_global(layout);
    }
}

fn update_dock_layout(cx: &mut App, update: impl FnOnce(&mut DockLayout)) {
    update(cx.default_global::<DockLayout>());
    if !cx.has_global::<db::AppDatabase>() {
        return;
    }
    let Some(json) = serde_json::to_string(cx.global::<DockLayout>()).log_err() else {
        return;
    };
    let kvp = KeyValueStore::global(cx);
    cx.background_spawn(async move {
        kvp.scoped(DOCK_LAYOUT_NAMESPACE)
            .write(DOCK_LAYOUT_KEY.to_string(), json)
            .await
    })
    .detach_and_log_err(cx);
}

pub fn panel_view_mode(panel_key: &str, cx: &App) -> PanelViewMode {
    let undocked = cx
        .try_global::<DockLayout>()
        .is_some_and(|layout| layout.undocked.iter().any(|key| key == panel_key));
    if undocked {
        PanelViewMode::Undock
    } else {
        PanelViewMode::Pinned
    }
}

pub fn set_panel_view_mode(panel_key: &str, mode: PanelViewMode, cx: &mut App) {
    update_dock_layout(cx, |layout| {
        layout.undocked.retain(|key| key != panel_key);
        if mode == PanelViewMode::Undock {
            layout.undocked.push(panel_key.to_string());
        }
    });
}

/// With `dock_size: "per_dock"`, the app-wide size of the dock at `position`, once it was resized.
pub(crate) fn shared_dock_size(position: DockPosition, cx: &App) -> Option<Pixels> {
    if !dock_size_is_shared(cx) {
        return None;
    }
    cx.try_global::<DockLayout>()?.size(position)
}

pub(crate) fn set_shared_dock_size(position: DockPosition, size: Pixels, cx: &mut App) {
    if cx
        .try_global::<DockLayout>()
        .is_some_and(|layout| layout.size(position) == Some(size))
    {
        return;
    }
    update_dock_layout(cx, |layout| *layout.size_mut(position) = Some(size));
}

pub(crate) fn tool_window_bars_enabled(cx: &App) -> bool {
    WorkspaceSettings::get_global(cx).panel_buttons == PanelButtonsPlacement::ToolWindowBars
}

/// Panels of the dock in the order of the tool window bar: the saved order first, then the
/// panels that were never reordered, by activation priority.
pub(crate) fn ordered_panels(dock: &Dock, cx: &App) -> Vec<Arc<dyn PanelHandle>> {
    let order = cx
        .try_global::<DockLayout>()
        .map(|layout| layout.order(dock.position()))
        .unwrap_or_default();
    let mut panels: Vec<_> = dock.panel_handles().cloned().collect();
    panels.sort_by_key(|panel| {
        order
            .iter()
            .position(|key| key == panel.panel_key())
            .unwrap_or(usize::MAX)
    });
    panels
}

pub(crate) fn add_view_mode_submenu(menu: ContextMenu, panel_key: &'static str) -> ContextMenu {
    menu.submenu("View Mode", move |menu, _, cx| {
        let current_mode = panel_view_mode(panel_key, cx);
        [PanelViewMode::Pinned, PanelViewMode::Undock]
            .into_iter()
            .fold(menu, |menu, mode| {
                menu.toggleable_entry(
                    mode.label(),
                    mode == current_mode,
                    IconPosition::Start,
                    None,
                    move |_, cx| set_panel_view_mode(panel_key, mode, cx),
                )
            })
    })
}

impl Workspace {
    /// Moves the panel into the dock at `position`, placing its tool window bar icon before
    /// the icon of `before_panel_key`, or last.
    pub fn move_panel_to_dock(
        &mut self,
        panel: Arc<dyn PanelHandle>,
        position: DockPosition,
        before_panel_key: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel_key = panel.panel_key();
        if before_panel_key == Some(panel_key) || !panel.position_is_valid(position, cx) {
            return;
        }

        let mut order: Vec<String> = ordered_panels(self.dock_at_position(position).read(cx), cx)
            .iter()
            .map(|panel| panel.panel_key().to_string())
            .filter(|key| key != panel_key)
            .collect();
        let index = before_panel_key
            .and_then(|before| order.iter().position(|key| key == before))
            .unwrap_or(order.len());
        order.insert(index, panel_key.to_string());
        update_dock_layout(cx, |layout| *layout.order_mut(position) = order);

        if panel.position(window, cx) != position {
            panel.set_position(position, window, cx);
        }
    }
}

impl Workspace {
    /// Hides the undocked panel of the dock at `position`; the dock falls back to the pinned panel
    /// it covered, or closes.
    pub fn hide_undocked_panel(
        &mut self,
        position: DockPosition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dock = self.dock_at_position(position).clone();
        let undocked_panel_was_focused = dock.focus_handle(cx).contains_focused(window, cx);
        let hidden = dock.update(cx, |dock, cx| dock.hide_undocked_panel(window, cx));
        if !hidden {
            return;
        }
        if undocked_panel_was_focused {
            window.focus(&self.active_pane.focus_handle(cx), cx);
        }
        self.serialize_workspace(window, cx);
    }
}

#[derive(Clone)]
pub struct DraggedPanelButton {
    pub(crate) panel: Arc<dyn PanelHandle>,
    icon: IconName,
}

impl Render for DraggedPanelButton {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .p_1()
            .rounded_sm()
            .border_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().elevated_surface_background)
            .child(Icon::new(self.icon).size(IconSize::Small))
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum ToolWindowBarSide {
    Left,
    Right,
}

/// A vertical bar of panel icons along a window edge. Each dock is a group of icons; the last
/// group of a bar with several groups is pushed to the bottom of the bar.
pub struct ToolWindowBar {
    side: ToolWindowBarSide,
    docks: Vec<Entity<Dock>>,
    workspace: WeakEntity<Workspace>,
    _subscriptions: Vec<Subscription>,
}

impl ToolWindowBar {
    pub(crate) fn new(
        side: ToolWindowBarSide,
        docks: Vec<Entity<Dock>>,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions: Vec<_> = docks
            .iter()
            .map(|dock| cx.observe(dock, |_, _, cx| cx.notify()))
            .collect();
        subscriptions.push(cx.observe_global::<SettingsStore>(|_, cx| cx.notify()));
        subscriptions.push(cx.observe_global::<DockLayout>(|_, cx| cx.notify()));
        Self {
            side,
            docks,
            workspace,
            _subscriptions: subscriptions,
        }
    }

    fn render_group(
        &self,
        dock: &Entity<Dock>,
        align_to_bottom: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let position = dock.read(cx).position();
        let buttons: Vec<_> = ordered_panels(dock.read(cx), cx)
            .into_iter()
            .filter_map(|panel| self.render_button(dock, panel, window, cx))
            .collect();
        let workspace = self.workspace.clone();

        v_flex()
            .id(SharedString::from(format!(
                "tool-window-group-{}",
                position.label()
            )))
            .flex_1()
            .w_full()
            .items_center()
            .gap_1()
            .when(align_to_bottom, |this| this.justify_end())
            .drag_over::<DraggedPanelButton>(|style, _, _, cx| {
                style.bg(cx.theme().colors().drop_target_background)
            })
            .can_drop(move |dragged, _, cx| {
                dragged
                    .downcast_ref::<DraggedPanelButton>()
                    .is_some_and(|dragged| dragged.panel.position_is_valid(position, cx))
            })
            .on_drop(move |dragged: &DraggedPanelButton, window, cx| {
                workspace
                    .update(cx, |workspace, cx| {
                        workspace.move_panel_to_dock(
                            dragged.panel.clone(),
                            position,
                            None,
                            window,
                            cx,
                        )
                    })
                    .ok();
            })
            .children(buttons)
            .into_any_element()
    }

    fn render_button(
        &self,
        dock: &Entity<Dock>,
        panel: Arc<dyn PanelHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let icon = panel.icon(window, cx)?;
        let icon_tooltip = panel.icon_tooltip(window, cx)?;
        let dock_entity = dock.clone();
        let dock = dock.read(cx);
        let position = dock.position();
        let is_active = dock.is_open()
            && dock
                .active_panel()
                .is_some_and(|active_panel| active_panel.panel_id() == panel.panel_id());
        let is_shown = is_active
            || dock
                .layout_panel(cx)
                .is_some_and(|layout_panel| layout_panel.panel_id() == panel.panel_id());
        let hides_undocked_panel = is_active && dock.is_open_undocked(cx);
        let (action, tooltip): (_, SharedString) = if is_active {
            (
                dock.toggle_action(),
                format!("Close {} Dock", position.label()).into(),
            )
        } else {
            (panel.toggle_action(window, cx), icon_tooltip.into())
        };
        let focus_handle = dock.panel_button_focus_handle(window, cx);
        let count = panel
            .icon_label(window, cx)
            .filter(|_| !is_active)
            .and_then(|label| label.parse::<usize>().ok());
        let name = panel.persistent_name();
        let panel_key = panel.panel_key();
        let dragged = DraggedPanelButton {
            panel: panel.clone(),
            icon,
        };
        let (menu_anchor, menu_attach) = match self.side {
            ToolWindowBarSide::Left => (Anchor::TopLeft, Anchor::TopRight),
            ToolWindowBarSide::Right => (Anchor::TopRight, Anchor::TopLeft),
        };
        let workspace = self.workspace.clone();
        let workspace_for_drop = self.workspace.clone();
        let workspace_for_click = self.workspace.clone();

        Some(
            right_click_menu(SharedString::from(format!("tool-window-button-{name}")))
                .menu(move |window, cx| {
                    panel_context_menu(
                        panel.clone(),
                        dock_entity.clone(),
                        workspace.clone(),
                        window,
                        cx,
                    )
                })
                .anchor(menu_anchor)
                .attach(menu_attach)
                .trigger(move |is_menu_open, _, _| {
                    div()
                        .id(name)
                        .relative()
                        .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
                        .drag_over::<DraggedPanelButton>(|style, _, _, cx| {
                            style
                                .border_t_2()
                                .border_color(cx.theme().colors().drop_target_border)
                        })
                        .on_drop(move |dragged: &DraggedPanelButton, window, cx| {
                            workspace_for_drop
                                .update(cx, |workspace, cx| {
                                    workspace.move_panel_to_dock(
                                        dragged.panel.clone(),
                                        position,
                                        Some(panel_key),
                                        window,
                                        cx,
                                    )
                                })
                                .ok();
                        })
                        .child(
                            IconButton::new((name, is_active as u64), icon)
                                .icon_size(IconSize::Small)
                                .toggle_state(is_shown)
                                .aria_label(icon_tooltip)
                                .on_click({
                                    let action = action.boxed_clone();
                                    move |_, window, cx| {
                                        if hides_undocked_panel {
                                            workspace_for_click
                                                .update(cx, |workspace, cx| {
                                                    workspace
                                                        .hide_undocked_panel(position, window, cx)
                                                })
                                                .ok();
                                            return;
                                        }
                                        window.focus(&focus_handle, cx);
                                        window.dispatch_action(action.boxed_clone(), cx)
                                    }
                                })
                                .when(!is_menu_open, |this| {
                                    this.tooltip(move |_window, cx| {
                                        Tooltip::for_action(tooltip.clone(), &*action, cx)
                                    })
                                }),
                        )
                        .when_some(count, |this, count| this.child(CountBadge::new(count)))
                })
                .into_any_element(),
        )
    }
}

fn panel_context_menu(
    panel: Arc<dyn PanelHandle>,
    dock: Entity<Dock>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ContextMenu> {
    ContextMenu::build(window, cx, move |mut menu, _, cx| {
        let current_position = dock.read(cx).position();
        for position in [
            DockPosition::Left,
            DockPosition::Bottom,
            DockPosition::Right,
        ] {
            if !panel.position_is_valid(position, cx) {
                continue;
            }
            let is_current = position == current_position;
            let panel = panel.clone();
            let workspace = workspace.clone();
            menu = menu.toggleable_entry(
                format!("Dock {}", position.label()),
                is_current,
                IconPosition::Start,
                None,
                move |window, cx| {
                    if !is_current {
                        workspace
                            .update(cx, |workspace, cx| {
                                workspace.move_panel_to_dock(
                                    panel.clone(),
                                    position,
                                    None,
                                    window,
                                    cx,
                                )
                            })
                            .ok();
                    }
                },
            );
        }
        menu = add_view_mode_submenu(menu.separator(), panel.panel_key());
        if let Some(hide) = panel.hide_button_setting(cx) {
            menu = add_hide_button_entry(menu.separator(), hide);
        }
        menu
    })
}

impl Render for ToolWindowBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let last_group = self.docks.len().saturating_sub(1);
        let groups: Vec<_> = self
            .docks
            .iter()
            .enumerate()
            .map(|(index, dock)| {
                self.render_group(dock, index > 0 && index == last_group, window, cx)
            })
            .collect();

        v_flex()
            .debug_selector(|| match self.side {
                ToolWindowBarSide::Left => "left_tool_window_bar".into(),
                ToolWindowBarSide::Right => "right_tool_window_bar".into(),
            })
            .h_full()
            .w(TOOL_WINDOW_BAR_WIDTH)
            .flex_none()
            .py_1()
            .gap_2()
            .bg(cx.theme().colors().status_bar_background)
            .border_color(cx.theme().colors().border)
            .map(|this| match self.side {
                ToolWindowBarSide::Left => this.border_r_1(),
                ToolWindowBarSide::Right => this.border_l_1(),
            })
            .children(groups)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        MultiWorkspace, Panel,
        dock::{PanelEvent, test::TestPanel},
        item::test::TestItem,
        pane,
        tests::init_test,
    };
    use fs::FakeFs;
    use gpui::{
        Action, EventEmitter, FocusHandle, Focusable, Modifiers, MouseButton, TestAppContext,
        UpdateGlobal as _, VisualTestContext, point,
    };
    use project::Project;

    const PANEL_KEYS: [&str; 3] = ["FirstPanel", "SecondPanel", "ThirdPanel"];

    /// A panel type per key: the icon order is keyed by `Panel::panel_key`, which is per type.
    struct KeyedPanel<const KEY: usize> {
        position: DockPosition,
        focus_handle: FocusHandle,
    }

    impl<const KEY: usize> KeyedPanel<KEY> {
        fn new(position: DockPosition, cx: &mut App) -> Self {
            Self {
                position,
                focus_handle: cx.focus_handle(),
            }
        }
    }

    impl<const KEY: usize> EventEmitter<PanelEvent> for KeyedPanel<KEY> {}

    impl<const KEY: usize> Focusable for KeyedPanel<KEY> {
        fn focus_handle(&self, _: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }

    impl<const KEY: usize> Render for KeyedPanel<KEY> {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .debug_selector(|| PANEL_KEYS[KEY].into())
                .size_full()
                .track_focus(&self.focus_handle)
        }
    }

    impl<const KEY: usize> Panel for KeyedPanel<KEY> {
        fn persistent_name() -> &'static str {
            PANEL_KEYS[KEY]
        }

        fn panel_key() -> &'static str {
            PANEL_KEYS[KEY]
        }

        fn position(&self, _: &Window, _: &App) -> DockPosition {
            self.position
        }

        fn position_is_valid(&self, _: DockPosition) -> bool {
            true
        }

        fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
            self.position = position;
            SettingsStore::update_global(cx, |_, _| {});
        }

        fn default_size(&self, _: &Window, _: &App) -> Pixels {
            px(300.)
        }

        fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
            Some(IconName::FileTree)
        }

        fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
            Some(PANEL_KEYS[KEY])
        }

        fn toggle_action(&self) -> Box<dyn Action> {
            crate::dock::test::ToggleTestPanel.boxed_clone()
        }

        fn activation_priority(&self) -> u32 {
            KEY as u32 + 1
        }
    }

    async fn test_workspace(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        (workspace, cx)
    }

    fn update_settings(
        cx: &mut VisualTestContext,
        update: impl FnOnce(&mut settings::SettingsContent),
    ) {
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, update);
            })
        });
        cx.run_until_parked();
    }

    fn panel_keys(
        workspace: &Entity<Workspace>,
        position: DockPosition,
        cx: &mut VisualTestContext,
    ) -> Vec<&'static str> {
        workspace.read_with(cx, |workspace, cx| {
            ordered_panels(workspace.dock_at_position(position).read(cx), cx)
                .iter()
                .map(|panel| panel.panel_key())
                .collect()
        })
    }

    #[gpui::test]
    async fn test_move_panel_to_dock_keeps_icon_order(cx: &mut TestAppContext) {
        let (workspace, cx) = test_workspace(cx).await;
        let (first, _second, third) = workspace.update_in(cx, |workspace, window, cx| {
            let first = cx.new(|cx| KeyedPanel::<0>::new(DockPosition::Left, cx));
            let second = cx.new(|cx| KeyedPanel::<1>::new(DockPosition::Left, cx));
            let third = cx.new(|cx| KeyedPanel::<2>::new(DockPosition::Right, cx));
            workspace.add_panel(first.clone(), window, cx);
            workspace.add_panel(second.clone(), window, cx);
            workspace.add_panel(third.clone(), window, cx);
            workspace.toggle_dock(DockPosition::Right, window, cx);
            (first, second, third)
        });
        assert_eq!(
            panel_keys(&workspace, DockPosition::Left, cx),
            ["FirstPanel", "SecondPanel"]
        );

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.move_panel_to_dock(
                Arc::new(third.clone()),
                DockPosition::Left,
                Some("FirstPanel"),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        workspace.read_with(cx, |workspace, cx| {
            assert!(
                workspace
                    .right_dock()
                    .read(cx)
                    .panel::<KeyedPanel<2>>()
                    .is_none()
            );
            let left_dock = workspace.left_dock().read(cx);
            assert!(
                left_dock.is_open(),
                "a visible panel stays visible in its new dock"
            );
            assert_eq!(
                left_dock.visible_panel().map(|panel| panel.panel_key()),
                Some("ThirdPanel")
            );
        });
        assert_eq!(
            panel_keys(&workspace, DockPosition::Left, cx),
            ["ThirdPanel", "FirstPanel", "SecondPanel"]
        );

        // Dropping an icon on itself changes nothing; dropping on the group appends it.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.move_panel_to_dock(
                Arc::new(third.clone()),
                DockPosition::Left,
                Some("ThirdPanel"),
                window,
                cx,
            );
            workspace.move_panel_to_dock(
                Arc::new(first.clone()),
                DockPosition::Left,
                None,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            panel_keys(&workspace, DockPosition::Left, cx),
            ["ThirdPanel", "SecondPanel", "FirstPanel"]
        );

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.move_panel_to_dock(
                Arc::new(first.clone()),
                DockPosition::Bottom,
                None,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(
                workspace
                    .bottom_dock()
                    .read(cx)
                    .panel::<KeyedPanel<0>>()
                    .is_some()
            );
            assert!(
                workspace
                    .left_dock()
                    .read(cx)
                    .panel::<KeyedPanel<0>>()
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn test_undocked_panel_hides_when_editor_is_focused(cx: &mut TestAppContext) {
        let (workspace, cx) = test_workspace(cx).await;
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| KeyedPanel::<0>::new(DockPosition::Left, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        pane.update_in(cx, |pane, window, cx| {
            let item = cx.new(TestItem::new);
            pane.add_item(Box::new(item), true, true, None, window, cx);
        });

        let open_left_dock = |cx: &mut VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.left_dock().update(cx, |dock, cx| {
                    dock.activate_panel(0, window, cx);
                    dock.set_open(true, window, cx);
                });
            });
            cx.run_until_parked();
        };
        let focus_editor = |cx: &mut VisualTestContext| {
            pane.update_in(cx, |_, _, cx| cx.emit(pane::Event::Focus));
            cx.run_until_parked();
        };

        // A pinned dock stays open while the user works in the editor.
        open_left_dock(cx);
        focus_editor(cx);
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.left_dock().read(cx).is_open());
            assert!(!workspace.left_dock().read(cx).is_open_undocked(cx));
        });
        assert!(cx.debug_bounds("left-dock-undocked").is_none());

        cx.update(|_, cx| set_panel_view_mode("FirstPanel", PanelViewMode::Undock, cx));
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.left_dock().read(cx).is_open_undocked(cx));
        });
        let overlay = cx
            .debug_bounds("left-dock-undocked")
            .expect("an open undocked dock is drawn over the editor");
        assert_eq!(overlay.size.width, px(300.));

        // Focus inside the undocked panel keeps it open even when the editor reports focus.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<KeyedPanel<0>>(window, cx);
        });
        cx.run_until_parked();
        assert!(
            cx.update(|window, cx| panel.read(cx).focus_handle(cx).contains_focused(window, cx))
        );
        focus_editor(cx);
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.left_dock().read(cx).is_open());
        });

        cx.update(|window, cx| window.focus(&pane.read(cx).focus_handle(cx), cx));
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(
                !workspace.left_dock().read(cx).is_open(),
                "an undocked dock hides once the editor takes focus"
            );
        });
        assert!(cx.debug_bounds("left-dock-undocked").is_none());
    }

    #[gpui::test]
    async fn test_undocked_panel_shows_over_pinned_panel_of_same_dock(cx: &mut TestAppContext) {
        let (workspace, cx) = test_workspace(cx).await;
        workspace.update_in(cx, |workspace, window, cx| {
            let pinned = cx.new(|cx| KeyedPanel::<0>::new(DockPosition::Right, cx));
            let undocked = cx.new(|cx| KeyedPanel::<1>::new(DockPosition::Right, cx));
            workspace.add_panel(pinned, window, cx);
            workspace.add_panel(undocked, window, cx);
        });
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        pane.update_in(cx, |pane, window, cx| {
            let item = cx.new(TestItem::new);
            pane.add_item(Box::new(item), true, true, None, window, cx);
        });
        cx.update(|_, cx| set_panel_view_mode("SecondPanel", PanelViewMode::Undock, cx));

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<KeyedPanel<0>>(window, cx);
        });
        cx.run_until_parked();
        let pinned_bounds = cx
            .debug_bounds("FirstPanel")
            .expect("the pinned panel is shown in the layout");

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<KeyedPanel<1>>(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds("FirstPanel"),
            Some(pinned_bounds),
            "the pinned panel stays in the layout under the undocked one"
        );
        let undocked_bounds = cx
            .debug_bounds("SecondPanel")
            .expect("the undocked panel is drawn over the pinned one");
        assert_eq!(undocked_bounds.right(), pinned_bounds.right());
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.right_dock().read(cx).serialized_state(cx),
                (true, Some("FirstPanel".to_string())),
                "the undocked panel is not restored over the editor"
            );
        });

        // Clicking the icon of the undocked panel again hides it the same way.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.hide_undocked_panel(DockPosition::Right, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("FirstPanel"), Some(pinned_bounds));
        assert!(cx.debug_bounds("SecondPanel").is_none());

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<KeyedPanel<1>>(window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("SecondPanel").is_some());
        cx.update(|window, cx| window.focus(&pane.read(cx).focus_handle(cx), cx));
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let right_dock = workspace.right_dock().read(cx);
            assert!(
                right_dock.is_open(),
                "the dock falls back to its pinned panel"
            );
            assert_eq!(
                right_dock.visible_panel().map(|panel| panel.panel_key()),
                Some("FirstPanel")
            );
        });
        assert_eq!(cx.debug_bounds("FirstPanel"), Some(pinned_bounds));
        assert!(cx.debug_bounds("SecondPanel").is_none());
    }

    #[gpui::test]
    async fn test_per_dock_size_is_shared_by_all_workspaces(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.dock_size = Some(settings::DockSizeMode::PerDock);
                });
            })
        });
        let fs = FakeFs::new(cx.executor());
        let first_project = Project::test(fs.clone(), [], cx).await;
        let second_project = Project::test(fs, [], cx).await;

        let first_window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(first_project, window, cx));
        let first_workspace = first_window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("the first window is open");
        let first_cx = &mut VisualTestContext::from_window(first_window.into(), cx);
        first_workspace.update_in(first_cx, |workspace, window, cx| {
            let panel = cx.new(|cx| KeyedPanel::<0>::new(DockPosition::Left, cx));
            workspace.add_panel(panel, window, cx);
            workspace.toggle_dock(DockPosition::Left, window, cx);
        });
        first_cx.run_until_parked();
        first_workspace.update_in(first_cx, |workspace, window, cx| {
            workspace.resize_left_dock(px(420.), window, cx);
        });
        first_cx.run_until_parked();

        let second_window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(second_project, window, cx));
        let second_workspace = second_window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("the second window is open");
        let second_cx = &mut VisualTestContext::from_window(second_window.into(), cx);
        second_workspace.update_in(second_cx, |workspace, window, cx| {
            let panel = cx.new(|cx| KeyedPanel::<1>::new(DockPosition::Left, cx));
            workspace.add_panel(panel, window, cx);
            workspace.toggle_dock(DockPosition::Left, window, cx);
        });
        second_cx.run_until_parked();

        let left_dock_size = |workspace: &Entity<Workspace>, cx: &mut VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.dock_size(workspace.left_dock().read(cx), window, cx)
            })
        };
        assert_eq!(
            left_dock_size(&second_workspace, second_cx),
            Some(px(420.)),
            "a new workspace takes the dock size from the app-wide setting"
        );

        second_workspace.update_in(second_cx, |workspace, window, cx| {
            workspace.resize_left_dock(px(380.), window, cx);
        });
        second_cx.run_until_parked();
        assert_eq!(left_dock_size(&first_workspace, first_cx), Some(px(380.)));
    }

    #[gpui::test]
    async fn test_per_dock_size_is_shared_by_dock_panels(cx: &mut TestAppContext) {
        let (workspace, cx) = test_workspace(cx).await;
        let (first, second, third) = workspace.update_in(cx, |workspace, window, cx| {
            let first = cx.new(|cx| {
                let mut panel = TestPanel::new(DockPosition::Left, 100, cx);
                panel.default_size = px(300.);
                panel
            });
            let second = cx.new(|cx| {
                let mut panel = TestPanel::new(DockPosition::Left, 200, cx);
                panel.default_size = px(500.);
                panel
            });
            let third = cx.new(|cx| {
                let mut panel = TestPanel::new(DockPosition::Right, 300, cx);
                panel.default_size = px(250.);
                panel.flexible = true;
                panel
            });
            workspace.add_panel(first.clone(), window, cx);
            workspace.add_panel(second.clone(), window, cx);
            workspace.add_panel(third.clone(), window, cx);
            workspace.left_dock().update(cx, |dock, cx| {
                dock.activate_panel(0, window, cx);
                dock.set_open(true, window, cx);
            });
            (first, second, third)
        });
        let left_dock_size = |cx: &mut VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.dock_size(workspace.left_dock().read(cx), window, cx)
            })
        };
        let activate = |index: usize, cx: &mut VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace
                    .left_dock()
                    .update(cx, |dock, cx| dock.activate_panel(index, window, cx));
            });
        };

        // By default every panel keeps its own size.
        activate(1, cx);
        assert_eq!(left_dock_size(cx), Some(px(500.)));
        activate(0, cx);
        assert_eq!(left_dock_size(cx), Some(px(300.)));

        update_settings(cx, |settings| {
            settings.workspace.dock_size = Some(settings::DockSizeMode::PerDock);
        });
        activate(1, cx);
        assert_eq!(
            left_dock_size(cx),
            Some(px(300.)),
            "switching panels keeps the dock size"
        );

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.resize_left_dock(px(420.), window, cx);
        });
        activate(0, cx);
        assert_eq!(left_dock_size(cx), Some(px(420.)));
        workspace.update_in(cx, |workspace, window, cx| {
            let dock = workspace.left_dock().read(cx);
            assert_eq!(dock.stored_panel_size(&first, window, cx), Some(px(420.)));
            assert_eq!(dock.stored_panel_size(&second, window, cx), Some(px(420.)));
        });

        // A flexible panel moved into the dock takes the dock size as well.
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_dock(DockPosition::Right, window, cx);
            workspace.move_panel_to_dock(
                Arc::new(third.clone()),
                DockPosition::Left,
                None,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let left_dock = workspace.left_dock().read(cx);
            assert_eq!(
                left_dock.visible_panel().map(|panel| panel.panel_id()),
                Some(third.entity_id())
            );
        });
        assert_eq!(left_dock_size(cx), Some(px(420.)));
    }

    #[gpui::test]
    async fn test_undocked_dock_does_not_take_space_from_opposite_dock(cx: &mut TestAppContext) {
        let (workspace, cx) = test_workspace(cx).await;
        workspace.update_in(cx, |workspace, window, cx| {
            let left_panel = cx.new(|cx| KeyedPanel::<0>::new(DockPosition::Left, cx));
            let right_panel = cx.new(|cx| TestPanel::new_flexible(DockPosition::Right, 100, cx));
            workspace.add_panel(left_panel, window, cx);
            workspace.add_panel(right_panel, window, cx);
            workspace.toggle_dock(DockPosition::Right, window, cx);
        });
        cx.run_until_parked();
        let right_dock_size = |cx: &mut VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.dock_size(workspace.right_dock().read(cx), window, cx)
            })
        };
        let width_with_left_dock_closed = right_dock_size(cx);

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_dock(DockPosition::Left, window, cx);
        });
        cx.run_until_parked();
        assert_ne!(right_dock_size(cx), width_with_left_dock_closed);

        cx.update(|_, cx| set_panel_view_mode("FirstPanel", PanelViewMode::Undock, cx));
        cx.run_until_parked();
        assert_eq!(right_dock_size(cx), width_with_left_dock_closed);
    }

    #[gpui::test]
    async fn test_drop_bar_icon_on_open_dock_moves_panel(cx: &mut TestAppContext) {
        let (workspace, cx) = test_workspace(cx).await;
        update_settings(cx, |settings| {
            settings.workspace.panel_buttons = Some(PanelButtonsPlacement::ToolWindowBars);
        });
        workspace.update_in(cx, |workspace, window, cx| {
            let left_panel = cx.new(|cx| KeyedPanel::<0>::new(DockPosition::Left, cx));
            let right_panel = cx.new(|cx| KeyedPanel::<1>::new(DockPosition::Right, cx));
            workspace.add_panel(left_panel, window, cx);
            workspace.add_panel(right_panel, window, cx);
            workspace.toggle_dock(DockPosition::Left, window, cx);
        });
        cx.run_until_parked();

        let right_bar = cx
            .debug_bounds("right_tool_window_bar")
            .expect("the right tool window bar is drawn");
        let icon = point(right_bar.center().x, right_bar.top() + px(14.));
        let workspace_bounds = workspace.read_with(cx, |workspace, _| workspace.bounds);
        let left_dock_point = point(
            workspace_bounds.left() + px(150.),
            workspace_bounds.center().y,
        );

        cx.simulate_mouse_down(icon, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(
            icon + point(px(0.), px(10.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_move(left_dock_point, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(left_dock_point, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();

        workspace.read_with(cx, |workspace, cx| {
            assert!(
                workspace
                    .right_dock()
                    .read(cx)
                    .panel::<KeyedPanel<1>>()
                    .is_none()
            );
            assert!(
                workspace
                    .left_dock()
                    .read(cx)
                    .panel::<KeyedPanel<1>>()
                    .is_some()
            );
        });
        assert_eq!(
            panel_keys(&workspace, DockPosition::Left, cx),
            ["FirstPanel", "SecondPanel"]
        );
    }

    #[gpui::test]
    async fn test_tool_window_bars_replace_status_bar_buttons(cx: &mut TestAppContext) {
        let (workspace, cx) = test_workspace(cx).await;
        workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| KeyedPanel::<0>::new(DockPosition::Left, cx));
            workspace.add_panel(panel, window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("left_tool_window_bar").is_none());
        let bounds_without_bars = workspace.read_with(cx, |workspace, _| workspace.bounds);

        update_settings(cx, |settings| {
            settings.workspace.panel_buttons = Some(PanelButtonsPlacement::ToolWindowBars);
        });
        let left_bar = cx
            .debug_bounds("left_tool_window_bar")
            .expect("the left tool window bar is drawn");
        let right_bar = cx
            .debug_bounds("right_tool_window_bar")
            .expect("the right tool window bar is drawn");
        assert_eq!(left_bar.size.width, TOOL_WINDOW_BAR_WIDTH);
        assert_eq!(right_bar.size.width, TOOL_WINDOW_BAR_WIDTH);

        let bounds_with_bars = workspace.read_with(cx, |workspace, _| workspace.bounds);
        assert_eq!(
            bounds_with_bars.origin.x,
            bounds_without_bars.origin.x + TOOL_WINDOW_BAR_WIDTH
        );
        assert_eq!(
            bounds_with_bars.size.width,
            bounds_without_bars.size.width - TOOL_WINDOW_BAR_WIDTH * 2.
        );
    }
}
