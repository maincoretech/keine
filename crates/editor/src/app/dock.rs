use super::*;
use gpui_kit::base::ElementExt as _;
use gpui_kit::base::motion::Presence;

/// Read only layout identities: a caller may already be updating a tool panel.
pub(super) fn selected_panels(dock: &DockArea) -> Vec<PanelId> {
    use gpui_kit::component::dock::PaneRef;
    let mut selected = Vec::new();
    for placement in [
        DockPlacement::Center,
        DockPlacement::Left,
        DockPlacement::Right,
        DockPlacement::Bottom,
    ] {
        if (placement == DockPlacement::Center || dock.is_dock_open(placement))
            && let Some(tree) = dock.layout(placement)
        {
            tree.root().walk(&mut |node| {
                if let PaneRef::Tabs { panels, active_ix } = node.kind()
                    && let Some(panel) = panels.get(active_ix)
                {
                    selected.push(*panel);
                }
            });
        }
    }
    selected
}

pub(super) fn document_insert_target(
    dock: &DockArea,
    remembered: Option<PanelId>,
    documents: &[PanelId],
    output_panel: Option<PanelId>,
) -> InsertTarget {
    let placements = [
        DockPlacement::Center,
        DockPlacement::Left,
        DockPlacement::Right,
        DockPlacement::Bottom,
    ];
    let mut document = None;
    let mut output = None;
    for placement in placements {
        let Some(tree) = dock.layout(placement) else {
            continue;
        };
        // This runs inside resource-panel callbacks. Read layout identities,
        // never the panel entities that may already be mutably leased.
        if let Some(node) = remembered.and_then(|panel| tree.find_panel_node(panel)) {
            document = Some(node);
            break;
        }
        document = document.or_else(|| {
            tree.panels()
                .find(|panel| documents.contains(panel))
                .and_then(|panel| tree.find_panel_node(panel))
        });
        output = output.or_else(|| output_panel.and_then(|panel| tree.find_panel_node(panel)));
    }
    document_target(
        document,
        output,
        dock.layout(DockPlacement::Center)
            .expect("dock always has a center")
            .root()
            .id(),
    )
}

fn document_target(
    document: Option<NodeId>,
    output: Option<NodeId>,
    center: NodeId,
) -> InsertTarget {
    // Closing the final document removes its container. The dock's default
    // insertion picks the first group, which may be the narrow Explorer.
    // Reuse Output's workspace group, or create a group when none survives.
    if let Some(node) = document.or(output) {
        InsertTarget::Tabs {
            node,
            ix: None,
            activate: true,
        }
    } else {
        InsertTarget::Split {
            node: center,
            placement: Placement::Right,
            size: None,
        }
    }
}

pub(super) struct ProjectWorkspace {
    pub(super) session: WorkspaceSession,
    pub(super) dock: Entity<DockArea>,
    _layout_subscription: Subscription,
    _layout_task: Rc<RefCell<Option<gpui_kit::Task<()>>>>,
    layout_epoch: Arc<std::sync::atomic::AtomicU64>,
    layout_writer: Arc<std::sync::Mutex<()>>,
}

impl ProjectWorkspace {
    pub(super) fn persist_final_layout(&self, persistence: &AppPersistence, cx: &App) {
        let state = self.dock.read(cx).dump(cx);
        let project = self.session.key().clone();
        let persistence = persistence.clone();
        let epoch = self
            .layout_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        // A close flush is serialized with background layout writes. It must
        // finish before the last window lets the application exit.
        let Ok(_guard) = self.layout_writer.lock() else {
            return;
        };
        if self.layout_epoch.load(std::sync::atomic::Ordering::Acquire) == epoch
            && let Err(error) = persistence.save_layout(&project, state)
        {
            eprintln!("Kēne Editor could not persist final layout: {error}");
        }
    }
}

/// Keep gpui-component's dock behavior and visuals, changing only the tab bar
/// so every tab has the compact close affordance expected by an editor.
struct EditorDockSkin {
    inner: Rc<DockSkin>,
    root: PathBuf,
    dock: Rc<RefCell<Option<WeakEntity<DockArea>>>>,
    drop_overlays: Rc<RefCell<HashMap<NodeId, Entity<EditorDropOverlay>>>>,
    tab_scrolls: Rc<RefCell<HashMap<NodeId, TabBarScroll>>>,
    tab_motion: Entity<EditorTabMotion>,
}

impl DockAreaRenderer for EditorDockSkin {
    fn frame(&self, window: &mut Window, cx: &mut App) -> Stateful<Div> {
        let area = self.dock.clone();
        DockAreaRenderer::frame(self.inner.as_ref(), window, cx)
            .min_w_0()
            .on_prepaint(move |bounds, window, cx| {
                let Some(area) = area.borrow().as_ref().and_then(WeakEntity::upgrade) else {
                    return;
                };
                let sides = [DockPlacement::Left, DockPlacement::Right].map(|placement| {
                    let dock = area.read(cx);
                    let extent = if dock.is_dock_open(placement) && !dock.is_empty(placement, cx) {
                        dock.dock_size(placement).unwrap_or_default()
                    } else {
                        px(0.)
                    };
                    (placement, extent)
                });
                let total = sides.iter().map(|(_, extent)| *extent).sum::<Pixels>();
                let previous_width = area.read(cx).bounds().size.width;
                let filled_host =
                    previous_width > px(0.) && (total - previous_width).abs() <= px(0.5);
                // Outer docks retain pixel widths after dragging or restoring a
                // layout. Constrain them to the actual host when the window shrinks.
                if bounds.size.width > px(0.)
                    && total > px(0.)
                    && (total > bounds.size.width + px(0.5)
                        || filled_host && (bounds.size.width - previous_width).abs() > px(0.5))
                {
                    window.defer(cx, move |window, cx| {
                        area.update(cx, |dock, cx| {
                            for (placement, extent) in sides {
                                if extent > px(0.) {
                                    dock.set_dock_size(
                                        placement,
                                        extent * (bounds.size.width / total),
                                        window,
                                        cx,
                                    );
                                }
                            }
                        });
                    });
                }
            })
    }

    fn center_frame(&self, window: &mut Window, cx: &mut App) -> Stateful<Div> {
        DockAreaRenderer::center_frame(self.inner.as_ref(), window, cx).min_w_0()
    }

    fn split_frame(&self, node: NodeId, _: Axis, _: &mut Window, _: &mut App) -> Stateful<Div> {
        // The split still owns its resize hit area, but tonal separation behind
        // rounded views replaces the old stack of square panel outlines.
        div()
            .id(("editor-dock-split", node.as_u64()))
            .bg(rgb(CANVAS))
    }

    fn render_split_handle(
        &self,
        _: &ResizeHandleContext,
        _: &mut Window,
        _: &mut App,
    ) -> Option<AnyElement> {
        // Resizing keeps the upstream hit target and cursor. Card spacing and
        // tone already show the boundary, so do not paint a divider.
        Some(Empty.into_any_element())
    }

    fn render_dock(
        &self,
        dock: &DockContext,
        content: AnyElement,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        DockAreaRenderer::render_dock(self.inner.as_ref(), dock, content, window, cx)
    }

    fn build_placeholder(
        &self,
        state: &PanelState,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Arc<dyn BasePanelView>> {
        DockAreaRenderer::build_placeholder(self.inner.as_ref(), state, window, cx)
    }

    fn tab_group_renderer(&self) -> Rc<dyn TabGroupRenderer> {
        Rc::new(EditorTabGroupSkin {
            inner: DockAreaRenderer::tab_group_renderer(self.inner.as_ref()),
            root: self.root.clone(),
            dock: self.dock.clone(),
            drop_overlays: self.drop_overlays.clone(),
            tab_scrolls: self.tab_scrolls.clone(),
            tab_motion: self.tab_motion.clone(),
        })
    }
}

struct EditorTabGroupSkin {
    inner: Rc<dyn TabGroupRenderer>,
    root: PathBuf,
    dock: Rc<RefCell<Option<WeakEntity<DockArea>>>>,
    drop_overlays: Rc<RefCell<HashMap<NodeId, Entity<EditorDropOverlay>>>>,
    tab_scrolls: Rc<RefCell<HashMap<NodeId, TabBarScroll>>>,
    tab_motion: Entity<EditorTabMotion>,
}

#[derive(Default)]
struct TabBarScroll {
    handle: ScrollHandle,
    active: Option<(PanelId, usize, Pixels)>,
}

impl EditorTabGroupSkin {
    fn preview_controls(&self, group: &TabGroupContext, cx: &mut App) -> Option<Stateful<Div>> {
        let dock = self.dock.borrow().as_ref()?.upgrade()?;
        let dock = dock.read(cx);
        let corner = dock.zoomed_group().or_else(|| {
            [
                DockPlacement::Right,
                DockPlacement::Center,
                DockPlacement::Left,
            ]
            .into_iter()
            .filter(|&placement| {
                (placement == DockPlacement::Center || dock.is_dock_open(placement))
                    && !dock.is_empty(placement, cx)
            })
            .find_map(|placement| top_right_group(dock.layout(placement)?.root()))
        });
        (corner == Some(group.node()))
            .then(|| super::controls::preview_window_controls(&self.root, cx))
            .flatten()
    }

    fn tab_scroll(&self, node: NodeId, active: Option<(PanelId, usize, Pixels)>) -> ScrollHandle {
        let mut scrolls = self.tab_scrolls.borrow_mut();
        let scroll = scrolls.entry(node).or_default();
        // Follow a new tab as it expands, then leave manual scrolling alone.
        if scroll.active != active {
            scroll.active = active;
            if let Some((_, ix, _)) = active {
                scroll.handle.scroll_to_item(ix);
            }
        }
        scroll.handle.clone()
    }

    fn drop_overlay(&self, node: NodeId, cx: &mut App) -> Entity<EditorDropOverlay> {
        if let Some(overlay) = self.drop_overlays.borrow().get(&node) {
            return overlay.clone();
        }
        let overlay = cx.new(|_| EditorDropOverlay {
            node,
            epoch: 0,
            target: None,
        });
        self.drop_overlays
            .borrow_mut()
            .insert(node, overlay.clone());
        overlay
    }

    fn document_controls(&self, group: &TabGroupContext, cx: &App) -> Option<Div> {
        let panel = group
            .active_panel()?
            .view()
            .downcast::<WorkbenchPanel>()
            .ok()?;
        let state = panel.read(cx);
        if !matches!(&state.content, PanelContent::Document {
            relative, document: Some(_), ..
        } if relative.extension().is_some_and(|extension| extension == "shou"))
        {
            return None;
        }
        let mode = state.document.document_mode;
        Some(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_1()
                .pr_2()
                .children(
                    [
                        ("Text", DocumentMode::Text),
                        ("Blocks", DocumentMode::Block),
                    ]
                    .into_iter()
                    .map(|(label, view)| {
                        let panel = panel.clone();
                        document_mode_button(label, view == mode).on_click(move |_, window, cx| {
                            panel.update(cx, |panel, cx| {
                                panel.switch_document_mode(view, window, cx)
                            });
                        })
                    }),
                ),
        )
    }

    fn singleton_title_bar(
        &self,
        group: &TabGroupContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let [panel] = group.panels() else {
            return None;
        };
        let panel_name = panel.panel_name(cx);
        if panel_name == DOCUMENT_PANEL {
            return None;
        }
        let is_closable_tool = matches!(
            panel_name,
            EXPLORER_PANEL
                | ASSETS_PANEL
                | ASSET_PREVIEW_PANEL
                | SEARCH_PANEL
                | CHARACTERS_PANEL
                | SCENES_PANEL
                | PROBLEMS_PANEL
                | PERFORMANCE_PANEL
        );
        let panel_id = panel.panel_id(cx);
        let close_group = group.clone();
        let drop_group = group.clone();

        let title = PanelHandle::of(panel)
            .and_then(|handle| handle.tab_name(cx))
            .unwrap_or_else(|| panel.panel_name(cx).into());
        let drag_title = title.clone();
        let drag_width = tab_drag_width(&title, is_closable_tool);
        let drag = group
            .drag_panel(0, cx)
            .map(|panel| EditorPanelDrag { panel });
        let drop_overlays = self.drop_overlays.clone();
        let node = group.node();
        let drag_motion = self.tab_motion.clone();
        let hover_motion = self.tab_motion.clone();
        let drop_motion = self.tab_motion.clone();
        let drop_overlay = self.drop_overlay(node, cx);
        let hover_here = {
            let motion = self.tab_motion.read(cx);
            motion.hover_active
                && motion.hover_node == Some(node)
                && motion.hover_target.is_none()
                && motion.dragging != Some(panel_id.as_u64())
        };
        let ghost_width = transition(
            (("editor-view-title", node.as_u64()), "drop-space"),
            if hover_here {
                px(self.tab_motion.read(cx).drag_width)
            } else {
                px(0.)
            },
            Transition::new(if cx.has_active_drag() {
                TAB_MOTION_DURATION
            } else {
                Duration::ZERO
            }),
            window,
            cx,
        );

        let title = div()
            .id(("editor-view-title-drag", node.as_u64()))
            .h(px(28.))
            .w(px(drag_width))
            .flex_none()
            .flex()
            .items_center()
            .min_w_0()
            .gap_1()
            .px_2()
            .rounded(px(7.))
            .bg(rgb(SURFACE))
            .cursor_pointer()
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(title),
            )
            .when_some(drag, |this, drag| {
                this.on_drag(drag, move |drag, offset, _, cx| {
                    cx.stop_propagation();
                    drag_motion.update(cx, |motion, cx| {
                        motion.begin_drag(panel_id, node, drag_width, cx)
                    });
                    clear_all_drop_overlays(&drop_overlays, cx);
                    drag.panel.set_drag_offset(offset);
                    drag.panel.set_preview_size(size(px(drag_width), px(28.)));
                    cx.new(|_| TabDragPreview {
                        title: drag_title.clone(),
                        width: drag_width,
                        closable: is_closable_tool,
                    })
                })
            })
            .when(is_closable_tool, |this| {
                this.child(
                    div()
                        .id(("close-tool-view", node.as_u64()))
                        .size(px(16.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(6.))
                        .cursor_pointer()
                        .text_color(rgb(MUTED))
                        .hover(|style| style.bg(rgb(SURFACE_HOVER)).text_color(rgb(INK)))
                        .tooltip(icon_hint("Close view"))
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            close_group.close(panel_id, window, cx);
                        })
                        .child(Icon::new(IconName::Close).xsmall()),
                )
            });

        Some(
            div()
                .id(("editor-view-title", node.as_u64()))
                .h(px(36.))
                .flex()
                .items_center()
                .px_1()
                .gap_1()
                .rounded_t(px(VIEW_RADIUS_PX))
                .bg(rgb(CHROME))
                .text_sm()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(rgb(0xb8c2cc))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .child(title)
                        .child(
                            div()
                                .w(ghost_width)
                                .h(px(28.))
                                .flex_none()
                                .rounded(px(7.))
                                .bg(rgb(SURFACE_HOVER)),
                        ),
                )
                .when_some(self.preview_controls(group, cx), |bar, controls| {
                    bar.child(controls)
                })
                .when(group.is_droppable(), |this| {
                    this.on_drag_move(move |event: &DragMoveEvent<EditorPanelDrag>, _, cx| {
                        if event.bounds.contains(&event.event.position) {
                            hover_motion.update(cx, |motion, cx| motion.hover_at(node, None, cx));
                        } else {
                            hover_motion.update(cx, |motion, cx| motion.clear_hover(node, cx));
                        }
                    })
                    .on_drop(move |drag: &EditorPanelDrag, window, cx| {
                        clear_drop_overlay(&drop_overlay, cx);
                        if drag.panel.source() != node {
                            drop_group.drop_panel(drag.panel.clone(), Some(1), true, window, cx);
                        }
                        settle_tab_drag(drop_motion.clone(), cx);
                    })
                })
                .into_any_element(),
        )
    }
}

fn top_right_group(node: &gpui_kit::component::dock::PaneNode) -> Option<NodeId> {
    use gpui_kit::component::dock::PaneRef;
    match node.kind() {
        PaneRef::Tabs { panels, .. } => (!panels.is_empty()).then_some(node.id()),
        PaneRef::Split {
            axis: Axis::Horizontal,
            children,
            ..
        } => children.iter().rev().find_map(top_right_group),
        PaneRef::Split { children, .. } => children.iter().find_map(top_right_group),
    }
}

#[derive(Clone)]
struct EditorPanelDrag {
    panel: DragPanel,
}

fn tab_drag_width(title: &str, closable: bool) -> f32 {
    let text_width: f32 = title
        .chars()
        .map(|character| if character.is_ascii() { 7.5 } else { 14. })
        .sum();
    (text_width + if closable { 40. } else { 20. }).clamp(72., 240.)
}

fn tab_target_at_x(slots: &[(u64, f32)], x: f32) -> Option<u64> {
    let mut left = 4.; // tab-bar padding
    for (ix, (id, width)) in slots.iter().enumerate() {
        let center = left + width / 2.;
        let next_boundary = slots
            .get(ix + 1)
            .map(|(_, next_width)| (center + left + width + 4. + next_width / 2.) / 2.)
            .unwrap_or(left + width);
        if x < next_boundary {
            return Some(*id);
        }
        left += width + 4.; // tab-bar gap
    }
    None
}

#[derive(Default)]
struct EditorTabMotion {
    closing: HashSet<u64>,
    dragging: Option<u64>,
    drag_width: f32,
    cleanup_pending: bool,
    hover_active: bool,
    hover_node: Option<NodeId>,
    hover_target: Option<u64>,
}

impl EditorTabMotion {
    fn schedule_drag_cleanup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cleanup_pending || self.dragging.is_none() {
            return;
        }
        self.cleanup_pending = true;
        cx.spawn_in(window, async move |motion, cx| {
            cx.background_executor().timer(Duration::ZERO).await;
            let _ = motion.update_in(cx, |motion, _, cx| {
                motion.cleanup_pending = false;
                if !cx.has_active_drag() {
                    motion.end_drag(cx);
                }
            });
        })
        .detach();
    }

    fn begin_drag(&mut self, panel_id: PanelId, node: NodeId, width: f32, cx: &mut Context<Self>) {
        self.dragging = Some(panel_id.as_u64());
        self.drag_width = width;
        self.hover_active = true;
        self.hover_node = Some(node);
        self.hover_target = self.dragging;
        cx.refresh_windows();
    }

    fn hover_at(&mut self, node: NodeId, target: Option<u64>, cx: &mut Context<Self>) {
        if !self.hover_active || self.hover_node != Some(node) || self.hover_target != target {
            self.hover_active = true;
            self.hover_node = Some(node);
            self.hover_target = target;
            cx.refresh_windows();
        }
    }

    fn clear_hover(&mut self, node: NodeId, cx: &mut Context<Self>) {
        if self.hover_active && self.hover_node == Some(node) {
            self.hover_active = false;
            self.hover_node = None;
            self.hover_target = None;
            cx.refresh_windows();
        }
    }

    fn drop_index(&self, group: &TabGroupContext, cx: &App) -> usize {
        if self.hover_node != Some(group.node()) {
            return group.panels().len();
        }
        self.hover_target
            .and_then(|target| {
                group
                    .panels()
                    .iter()
                    .position(|panel| panel.panel_id(cx).as_u64() == target)
            })
            .unwrap_or(group.panels().len())
    }

    fn end_drag(&mut self, cx: &mut Context<Self>) {
        if self.dragging.take().is_some() || self.hover_active {
            self.drag_width = 0.;
            self.hover_active = false;
            self.hover_node = None;
            self.hover_target = None;
            cx.refresh_windows();
        }
    }

    fn close(
        &mut self,
        panel_id: gpui_kit::component::dock::PanelId,
        group: TabGroupContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = panel_id.as_u64();
        if !self.closing.insert(key) {
            return;
        }
        if cx.reduce_motion() {
            self.closing.remove(&key);
            group.close(panel_id, window, cx);
            return;
        }
        cx.refresh_windows();
        cx.spawn_in(window, async move |motion, cx| {
            cx.background_executor().timer(TAB_MOTION_DURATION).await;
            let _ = motion.update_in(cx, |motion, window, cx| {
                motion.closing.remove(&key);
                group.close(panel_id, window, cx);
                cx.refresh_windows();
            });
        })
        .detach();
    }
}

fn settle_tab_drag(motion: Entity<EditorTabMotion>, cx: &mut App) {
    motion.update(cx, |motion, cx| motion.end_drag(cx));
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct EditorDropTarget {
    placement: Option<Placement>,
    bounds: DropPlaceholderBounds,
}

struct EditorDropOverlay {
    node: NodeId,
    epoch: u64,
    target: Option<EditorDropTarget>,
}

impl Render for EditorDropOverlay {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(target) = self.target else {
            return Empty.into_any_element();
        };
        let bounds = Bounds::new(target.bounds.origin(), target.bounds.size());
        let bounds = transition(
            (
                "editor-drop-overlay",
                format!("{}-{}", self.node.as_u64(), self.epoch),
            ),
            bounds,
            Transition::new(TAB_MOTION_DURATION),
            window,
            cx,
        );
        drop_target_element(bounds)
    }
}

fn set_drop_overlay_target(
    overlay: &Entity<EditorDropOverlay>,
    target: Option<EditorDropTarget>,
    cx: &mut App,
) {
    overlay.update(cx, |overlay, cx| {
        if overlay.target == target {
            return;
        }
        if overlay.target.is_none() && target.is_some() {
            overlay.epoch = overlay.epoch.wrapping_add(1);
        }
        overlay.target = target;
        cx.notify();
    });
}

fn clear_drop_overlay(overlay: &Entity<EditorDropOverlay>, cx: &mut App) {
    set_drop_overlay_target(overlay, None, cx);
}

fn clear_all_drop_overlays(
    overlays: &Rc<RefCell<HashMap<NodeId, Entity<EditorDropOverlay>>>>,
    cx: &mut App,
) {
    let overlays = overlays.borrow().values().cloned().collect::<Vec<_>>();
    for overlay in overlays {
        clear_drop_overlay(&overlay, cx);
    }
}

fn drop_target_element(target: Bounds<Pixels>) -> AnyElement {
    div()
        .absolute()
        .left(target.origin.x)
        .top(target.origin.y)
        .w(target.size.width)
        .h(target.size.height)
        .rounded(px(8.))
        .bg(hsla(0.55, 0.38, 0.72, 0.20))
        .into_any_element()
}

fn tab_overflow_fade(scroll: ScrollHandle, left: bool) -> AnyElement {
    let fade = canvas(
        move |_, _, _| {
            if left {
                scroll.offset().x < -px(1.)
            } else {
                let max = scroll.max_offset().x;
                max > px(1.) && max + scroll.offset().x > px(1.)
            }
        },
        move |bounds, visible, window, _| {
            if visible {
                window.paint_quad(fill(
                    bounds,
                    if left {
                        linear_gradient(
                            90.,
                            linear_color_stop(hsla(0., 0., 0., 0.96), 0.),
                            linear_color_stop(hsla(0., 0., 0., 0.), 1.),
                        )
                    } else {
                        linear_gradient(
                            90.,
                            linear_color_stop(hsla(0., 0., 0., 0.), 0.),
                            linear_color_stop(hsla(0., 0., 0., 0.96), 1.),
                        )
                    },
                ));
            }
        },
    )
    .absolute()
    .top_0()
    .h_full()
    .w(px(8.));
    if left {
        fade.left_0().into_any_element()
    } else {
        fade.right_0().into_any_element()
    }
}

struct TabDragPreview {
    title: SharedString,
    width: f32,
    closable: bool,
}

impl Render for TabDragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .h(px(28.))
            .w(px(self.width))
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .rounded(px(7.))
            .bg(rgb(SURFACE))
            .text_sm()
            .text_color(rgb(INK))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(self.title.clone()),
            )
            .when(self.closable, |this| {
                this.child(
                    div()
                        .size(px(16.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(Icon::new(IconName::Close).xsmall()),
                )
            })
    }
}

impl TabGroupRenderer for EditorTabGroupSkin {
    fn frame(&self, group: &TabGroupContext, window: &mut Window, cx: &mut App) -> Stateful<Div> {
        self.inner
            .frame(group, window, cx)
            .border_0()
            .p(px(VIEW_INSET_PX))
            .rounded(px(VIEW_RADIUS_PX + VIEW_INSET_PX))
            .overflow_hidden()
            .bg(rgb(CANVAS))
    }

    fn content_frame(
        &self,
        group: &TabGroupContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Stateful<Div> {
        let node = group.node();
        let overlay = self.drop_overlay(node, cx);
        let moving_overlay = overlay.clone();
        let dropped_overlay = overlay.clone();
        let dropped_group = group.clone();
        let dock = self.dock.clone();
        let hover_motion = self.tab_motion.clone();
        let drop_motion = self.tab_motion.clone();

        self.inner
            .content_frame(group, window, cx)
            .border_0()
            .pt_0()
            .rounded_b(px(VIEW_RADIUS_PX))
            .overflow_hidden()
            .bg(rgb(PANEL))
            .on_drag_move(move |event: &DragMoveEvent<EditorPanelDrag>, _, cx| {
                let inside = event.bounds.contains(&event.event.position);
                if inside {
                    hover_motion.update(cx, |motion, cx| motion.clear_hover(node, cx));
                }
                let target = inside.then(|| {
                    let placement = editor_drop_placement(event.bounds, event.event.position);
                    EditorDropTarget {
                        placement,
                        bounds: DropPlaceholderBounds::for_placement(event.bounds, placement),
                    }
                });
                set_drop_overlay_target(&moving_overlay, target, cx);
            })
            .on_drop(move |drag: &EditorPanelDrag, window, cx| {
                cx.stop_propagation();
                let target = dropped_overlay.read(cx).target;
                clear_drop_overlay(&dropped_overlay, cx);
                let Some(target) = target else {
                    settle_tab_drag(drop_motion.clone(), cx);
                    return;
                };
                if let Some(placement) = target.placement {
                    let dock = dock.borrow().clone();
                    if let Some(dock) = dock {
                        let _ = dock.update(cx, |dock, cx| {
                            dock.move_panel(
                                drag.panel.panel(),
                                gpui_kit::component::dock::InsertTarget::Split {
                                    node,
                                    placement,
                                    size: None,
                                },
                                window,
                                cx,
                            );
                        });
                    }
                } else {
                    dropped_group.drop_panel(drag.panel.clone(), None, true, window, cx);
                }
                settle_tab_drag(drop_motion.clone(), cx);
            })
    }

    fn render_tab_bar(
        &self,
        group: &TabGroupContext,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        if !cx.has_active_drag() && self.tab_motion.read(cx).dragging.is_some() {
            self.tab_motion
                .update(cx, |motion, cx| motion.schedule_drag_cleanup(window, cx));
        }
        if let Some(title_bar) = self.singleton_title_bar(group, window, cx) {
            return title_bar;
        }

        let node = group.node();
        let content_overlay = self.drop_overlay(node, cx);
        let all_content_overlays = self.drop_overlays.clone();
        let displayed = group.active_panel().map(|panel| panel.panel_id(cx));
        let visible_panels = group
            .panels()
            .iter()
            .enumerate()
            .filter(|(_, panel)| panel.visible(cx))
            .map(|(ix, panel)| {
                let title = PanelHandle::of(panel)
                    .and_then(|handle| handle.tab_name(cx))
                    .unwrap_or_else(|| panel.panel_name(cx).into());
                (ix, panel.clone(), title)
            })
            .collect::<Vec<_>>();
        let slots = visible_panels
            .iter()
            .map(|(_, panel, title)| {
                let closable = group.is_closable() && panel.closable(cx);
                (panel.panel_id(cx).as_u64(), tab_drag_width(title, closable))
            })
            .collect::<Vec<_>>();
        let (dragging_id, target_id, drag_width, hover_here, hover_active) = {
            let motion = self.tab_motion.read(cx);
            (
                motion.dragging,
                motion.hover_target,
                motion.drag_width,
                motion.hover_active && motion.hover_node == Some(node),
                motion.hover_active,
            )
        };
        let drag_duration = if cx.has_active_drag() {
            TAB_MOTION_DURATION
        } else {
            Duration::ZERO
        };
        let source_ix = dragging_id.and_then(|id| {
            visible_panels
                .iter()
                .find(|(_, panel, _)| panel.panel_id(cx).as_u64() == id)
                .map(|(ix, _, _)| *ix)
        });
        let single_self_hover = visible_panels.len() == 1 && source_ix.is_some() && hover_here;
        let mut active_tab = None;
        let tabs = visible_panels
            .into_iter()
            .enumerate()
            .map(|(visible_ix, (ix, panel, title))| {
                let panel_id = panel.panel_id(cx);
                let drag_title = title.clone();
                let drag = group
                    .drag_panel(ix, cx)
                    .map(|panel| EditorPanelDrag { panel });
                let closable = group.is_closable() && panel.closable(cx);
                let slot_width = tab_drag_width(&title, closable);
                let select_group = group.clone();
                let close_group = group.clone();
                let middle_close_group = group.clone();
                let drop_group = group.clone();
                let item_drop_group = group.clone();
                let drag_content_overlays = all_content_overlays.clone();
                let drop_overlay = content_overlay.clone();

                let selected = !group.is_collapsed() && displayed == Some(panel_id);
                let key = panel_id.as_u64();
                let closing = self.tab_motion.read(cx).closing.contains(&key);
                let presence = Presence::new((("editor-tab-motion", key), "visible"), !closing)
                    .transition(Transition::new(TAB_MOTION_DURATION))
                    .sample(window, cx);
                let hovering = !single_self_hover && hover_here && target_id == Some(key);
                let dragging = dragging_id == Some(key);
                let moving_source = dragging && hover_active && !hovering && !single_self_hover;
                let background = transition(
                    (("editor-tab-motion", panel_id.as_u64()), "background"),
                    theme_color(if selected { SURFACE } else { CHROME }),
                    Transition::new(TAB_MOTION_DURATION),
                    window,
                    cx,
                );
                let foreground = transition(
                    (("editor-tab-motion", panel_id.as_u64()), "foreground"),
                    theme_color(if selected { INK } else { MUTED }),
                    Transition::new(TAB_MOTION_DURATION),
                    window,
                    cx,
                );
                let tab_width = transition(
                    (("editor-tab-motion", key), "width"),
                    if moving_source {
                        px(0.)
                    } else {
                        px(slot_width)
                    },
                    Transition::new(drag_duration),
                    window,
                    cx,
                ) * presence.progress;
                if selected && !cx.has_active_drag() {
                    active_tab = Some((panel_id, visible_ix, tab_width));
                }
                let before_gap = transition(
                    (("editor-tab-motion", key), "before-gap"),
                    if hovering && source_ix.is_none_or(|source| source > ix) {
                        px(drag_width)
                    } else {
                        px(0.)
                    },
                    Transition::new(drag_duration),
                    window,
                    cx,
                );
                let after_gap = transition(
                    (("editor-tab-motion", key), "after-gap"),
                    if hovering && source_ix.is_some_and(|source| source < ix) {
                        px(drag_width)
                    } else {
                        px(0.)
                    },
                    Transition::new(drag_duration),
                    window,
                    cx,
                );
                let close_motion = self.tab_motion.clone();
                let middle_close_motion = self.tab_motion.clone();
                let drag_motion = self.tab_motion.clone();
                let drop_motion = self.tab_motion.clone();
                let tab = div()
                    .id(("editor-tab", panel_id.as_u64()))
                    .h(px(28.))
                    .min_w_0()
                    .w(tab_width)
                    .flex_none()
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .gap_1()
                    .pl_2()
                    .pr_2()
                    .rounded(px(7.))
                    .bg(background)
                    .opacity(if dragging { 0. } else { presence.progress })
                    .text_sm()
                    .text_color(foreground)
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(SURFACE_HOVER)).text_color(rgb(INK)))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(title),
                    )
                    .when(!closing, |tab| {
                        tab.on_click({
                            let panel = panel.clone();
                            move |_, window, cx| {
                                select_group.select_tab(ix, window, cx);
                                panel.focus_handle(cx).focus(window, cx);
                            }
                        })
                    })
                    .when(closable, |this| {
                        this.on_mouse_down(MouseButton::Middle, move |_, window, cx| {
                            cx.stop_propagation();
                            middle_close_motion.update(cx, |motion, cx| {
                                motion.close(panel_id, middle_close_group.clone(), window, cx);
                            });
                        })
                    })
                    .when_some(drag.filter(|_| !closing), |this, drag| {
                        this.on_drag(drag, move |drag, offset, _, cx| {
                            cx.stop_propagation();
                            drag_motion.update(cx, |motion, cx| {
                                motion.begin_drag(panel_id, node, slot_width, cx)
                            });
                            clear_all_drop_overlays(&drag_content_overlays, cx);
                            drag.panel.set_drag_offset(offset);
                            drag.panel.set_preview_size(size(px(slot_width), px(28.)));
                            cx.new(|_| TabDragPreview {
                                title: drag_title.clone(),
                                width: slot_width,
                                closable,
                            })
                        })
                    })
                    .when(closable, |this| {
                        this.child(
                            div()
                                .id(("close-tab", panel_id.as_u64()))
                                .size(px(16.))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(6.))
                                .cursor_pointer()
                                .text_color(rgb(MUTED))
                                .hover(|style| {
                                    style.bg(rgb(SURFACE_HOVER)).text_color(rgb(PRIMARY))
                                })
                                .tooltip(icon_hint("Close tab"))
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    close_motion.update(cx, |motion, cx| {
                                        motion.close(panel_id, close_group.clone(), window, cx);
                                    });
                                })
                                .child(Icon::new(IconName::Close).xsmall()),
                        )
                    });
                div()
                    .id(("editor-tab-slot", key))
                    .h(px(28.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .when(dragging && hovering, |this| {
                        this.rounded(px(7.)).bg(rgb(SURFACE_HOVER))
                    })
                    .child(
                        div()
                            .w(before_gap)
                            .h(px(28.))
                            .flex_none()
                            .rounded(px(7.))
                            .bg(rgb(SURFACE_HOVER)),
                    )
                    .child(tab)
                    .child(
                        div()
                            .w(after_gap)
                            .h(px(28.))
                            .flex_none()
                            .rounded(px(7.))
                            .bg(rgb(SURFACE_HOVER)),
                    )
                    .when(group.is_droppable(), |this| {
                        this.on_drop(move |drag: &EditorPanelDrag, window, cx| {
                            clear_drop_overlay(&drop_overlay, cx);
                            let drop_ix = if drag.panel.source() == node {
                                drop_motion.read(cx).drop_index(&drop_group, cx)
                            } else {
                                ix
                            };
                            if drag.panel.source() != node || drop_group.panels().len() > 1 {
                                drop_group.drop_panel(
                                    drag.panel.clone(),
                                    Some(drop_ix),
                                    true,
                                    window,
                                    cx,
                                );
                            }
                            settle_tab_drag(drop_motion.clone(), cx);
                        })
                        .on_drop(move |item: &AnyDrag, window, cx| {
                            item_drop_group.drop_item(item.clone(), None, window, cx);
                        })
                    })
                    .into_any_element()
            })
            .collect::<Vec<_>>();

        if tabs.is_empty() {
            return Empty.into_any_element();
        }

        let item_drop_group = group.clone();
        let empty_drop_group = group.clone();
        let empty_drop_motion = self.tab_motion.clone();
        let empty_drop_overlay = content_overlay.clone();
        let end_gap = transition(
            (("editor-tab-motion", node.as_u64()), "end-gap"),
            if hover_here && target_id.is_none() && !single_self_hover {
                px(drag_width)
            } else {
                px(0.)
            },
            Transition::new(drag_duration),
            window,
            cx,
        );
        let empty_space = div()
            .id(("editor-tab-empty", node.as_u64()))
            .h_full()
            .flex_1()
            .min_w_8()
            .flex()
            .items_center()
            .child(
                div()
                    .w(end_gap)
                    .h(px(28.))
                    .flex_none()
                    .rounded(px(7.))
                    .bg(rgb(SURFACE_HOVER)),
            )
            .when(group.is_droppable(), |this| {
                this.on_drop(move |drag: &EditorPanelDrag, window, cx| {
                    clear_drop_overlay(&empty_drop_overlay, cx);
                    empty_drop_group.drop_panel(
                        drag.panel.clone(),
                        Some(empty_drop_group.panels().len()),
                        true,
                        window,
                        cx,
                    );
                    settle_tab_drag(empty_drop_motion.clone(), cx);
                })
                .on_drop(move |item: &AnyDrag, window, cx| {
                    item_drop_group.drop_item(item.clone(), None, window, cx);
                })
            });

        let scroll = self.tab_scroll(node, active_tab);
        let drag_scroll = scroll.clone();
        let hover_motion = self.tab_motion.clone();
        let drop_motion = self.tab_motion.clone();
        let drop_group = group.clone();
        let hover_overlay = content_overlay.clone();
        let drop_overlay = content_overlay;
        let bar = div()
            .id(("editor-tab-bar-scroll", node.as_u64()))
            .h(px(36.))
            .w_full()
            .flex()
            .items_center()
            .gap_1()
            .p_1()
            .track_scroll(&scroll)
            .overflow_x_scroll()
            // The outer bar owns the rounded chrome; a child fill covers its corners.
            .children(tabs)
            .child(empty_space)
            .when(group.is_droppable(), |this| {
                this.on_drag_move(move |event: &DragMoveEvent<EditorPanelDrag>, _, cx| {
                    if !event.bounds.contains(&event.event.position) {
                        hover_motion.update(cx, |motion, cx| motion.clear_hover(node, cx));
                        return;
                    }
                    clear_drop_overlay(&hover_overlay, cx);
                    let x = f32::from(
                        event.event.position.x - event.bounds.origin.x - drag_scroll.offset().x,
                    );
                    let target = tab_target_at_x(&slots, x);
                    hover_motion.update(cx, |motion, cx| motion.hover_at(node, target, cx));
                })
                .on_drop(move |drag: &EditorPanelDrag, window, cx| {
                    cx.stop_propagation();
                    clear_drop_overlay(&drop_overlay, cx);
                    if drag.panel.source() != node || drop_group.panels().len() > 1 {
                        let drop_ix = drop_motion.read(cx).drop_index(&drop_group, cx);
                        drop_group.drop_panel(drag.panel.clone(), Some(drop_ix), true, window, cx);
                    }
                    settle_tab_drag(drop_motion.clone(), cx);
                })
            });
        div()
            .id(("editor-tab-bar", node.as_u64()))
            .relative()
            .h(px(36.))
            .w_full()
            .flex()
            .items_center()
            .bg(rgb(CHROME))
            .overflow_hidden()
            .rounded_t(px(VIEW_RADIUS_PX))
            .child(
                div()
                    .relative()
                    .min_w_0()
                    .flex_1()
                    .h_full()
                    .overflow_hidden()
                    .child(bar)
                    .child(tab_overflow_fade(scroll.clone(), true))
                    .child(tab_overflow_fade(scroll, false)),
            )
            .when_some(self.document_controls(group, cx), |bar, controls| {
                bar.child(controls)
            })
            .when_some(self.preview_controls(group, cx), |bar, controls| {
                bar.child(controls)
            })
            .into_any_element()
    }

    fn render_active_panel(
        &self,
        panel: AnyView,
        group: &TabGroupContext,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let active_panel = self.inner.render_active_panel(panel, group, window, cx);
        let overlay = self.drop_overlay(group.node(), cx);
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .child(active_panel)
            .child(overlay)
            .into_any_element()
    }

    fn render_drop_indicator(
        &self,
        indicator: DropIndicator,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<AnyElement> {
        let target = indicator.to();
        Some(drop_target_element(Bounds::new(
            target.origin(),
            target.size(),
        )))
    }

    fn render_empty(
        &self,
        group: &TabGroupContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        self.inner.render_empty(group, window, cx)
    }
}

/// Resolve a content drop like a modern code editor: the broad centre merges
/// into the current tab group, while only narrow edges create a split. At a
/// corner the physically nearest edge wins instead of horizontal priority.
pub(super) fn editor_drop_placement(
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
) -> Option<Placement> {
    if !bounds.contains(&position) {
        return None;
    }

    let left = position.x - bounds.left();
    let right = bounds.right() - position.x;
    let top = position.y - bounds.top();
    let bottom = bounds.bottom() - position.y;
    let horizontal = if left < bounds.size.width * 0.20 {
        Some((Placement::Left, left))
    } else if right < bounds.size.width * 0.20 {
        Some((Placement::Right, right))
    } else {
        None
    };
    let vertical = if top < bounds.size.height * 0.20 {
        Some((Placement::Top, top))
    } else if bottom < bounds.size.height * 0.20 {
        Some((Placement::Bottom, bottom))
    } else {
        None
    };

    match (horizontal, vertical) {
        (Some((placement, distance)), Some((other, other_distance))) => {
            Some(if distance <= other_distance {
                placement
            } else {
                other
            })
        }
        (Some((placement, _)), None) | (None, Some((placement, _))) => Some(placement),
        (None, None) => None,
    }
}

impl ProjectWorkspace {
    pub(super) fn new(
        session: WorkspaceSession,
        persistence: &AppPersistence,
        window: &mut Window,
        cx: &mut Context<WorkbenchWindow>,
    ) -> Self {
        window.set_window_title(&format!("{} — Kēne Editor", session.name()));
        let mut skin = None;
        let dock_ref = Rc::new(RefCell::new(None));
        let drop_overlays = Rc::new(RefCell::new(HashMap::new()));
        let tab_scrolls = Rc::new(RefCell::new(HashMap::new()));
        let tab_motion = cx.new(|_| EditorTabMotion::default());
        let dock_ref_for_skin = dock_ref.clone();
        let root_for_skin = session.root().to_owned();
        let dock = cx.new(|cx| {
            let dock_skin = DockSkin::new(cx);
            skin = Some(dock_skin.clone());
            DockArea::new(
                format!("workspace-{}", session.key().workspace_id()),
                Some(LAYOUT_SCHEMA),
                window,
                cx,
            )
            .with_renderer(Rc::new(EditorDockSkin {
                inner: dock_skin,
                root: root_for_skin,
                dock: dock_ref_for_skin,
                drop_overlays: drop_overlays.clone(),
                tab_scrolls: tab_scrolls.clone(),
                tab_motion,
            }))
        });
        *dock_ref.borrow_mut() = Some(dock.downgrade());
        cx.global_mut::<EditorDocuments>()
            .set_dock(session.root(), dock.downgrade());
        let skin = skin.expect("DockSkin::new runs inside DockArea construction");
        skin.set_panel_style(PanelStyle::TabBar, cx);
        skin.set_toggle_button_visible(false, cx);
        let restored = persistence
            .load_layout(session.key())
            .filter(|state| state.version == Some(LAYOUT_SCHEMA));
        let load_succeeded = restored.is_some_and(|state| {
            dock.update(cx, |dock, cx| dock.load(state, window, cx))
                .is_ok()
        });
        if !load_succeeded {
            install_default_layout(&dock, &session, window, cx);
        }
        let documents = cx.global::<EditorDocuments>();
        if let Some(path) = selected_panels(dock.read(cx))
            .into_iter()
            .find_map(|panel| documents.path_for_panel(session.root(), panel))
        {
            navigation::focus_document(session.root(), &path, window, cx);
        }

        let project = session.key().clone();
        let persistence = persistence.clone();
        let layout_task = Rc::new(RefCell::new(None));
        let task_slot = layout_task.clone();
        let layout_epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let clock = layout_epoch.clone();
        let layout_writer = Arc::new(std::sync::Mutex::new(()));
        let writer = layout_writer.clone();
        let layout_subscription = cx.subscribe(&dock, move |_, dock, event: &DockEvent, cx| {
            if matches!(event, DockEvent::LayoutChanged) {
                let dock = dock.downgrade();
                let epoch = clock.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
                let clock = clock.clone();
                let writer = writer.clone();
                let project = project.clone();
                let persistence = persistence.clone();
                let background = cx.background_executor().clone();
                let drop_overlays = drop_overlays.clone();
                let tab_scrolls = tab_scrolls.clone();
                *task_slot.borrow_mut() = Some(cx.spawn(async move |_, cx| {
                    background.timer(Duration::from_millis(250)).await;
                    let Ok(state) = dock.read_with(cx, |dock, cx| {
                        let mut live = HashSet::new();
                        for placement in [
                            DockPlacement::Center,
                            DockPlacement::Left,
                            DockPlacement::Right,
                            DockPlacement::Bottom,
                        ] {
                            if let Some(tree) = dock.layout(placement) {
                                tree.root().walk(&mut |node| {
                                    live.insert(node.id());
                                });
                            }
                        }
                        drop_overlays
                            .borrow_mut()
                            .retain(|node, _| live.contains(node));
                        tab_scrolls
                            .borrow_mut()
                            .retain(|node, _| live.contains(node));
                        dock.dump(cx)
                    }) else {
                        return;
                    };
                    background
                        .spawn(async move {
                            let Ok(_guard) = writer.lock() else {
                                return;
                            };
                            if clock.load(std::sync::atomic::Ordering::Acquire) == epoch
                                && let Err(error) = persistence.save_layout(&project, state)
                            {
                                eprintln!("Kēne Editor could not persist layout: {error}");
                            }
                        })
                        .await;
                }));
            }
        });
        Self {
            session,
            dock,
            _layout_subscription: layout_subscription,
            _layout_task: layout_task,
            layout_epoch,
            layout_writer,
        }
    }
}

pub(super) fn install_default_layout(
    dock: &Entity<DockArea>,
    session: &WorkspaceSession,
    window: &mut Window,
    cx: &mut App,
) {
    let explorer = WorkbenchPanel::from_payload(
        PanelPayload::Explorer {
            root: session.root().to_owned(),
            expanded: Vec::new(),
        },
        window,
        cx,
    )
    .expect("workspace explorer must be constructible");
    let mut documents = session
        .documents()
        .iter()
        .map(|document| {
            WorkbenchPanel::from_payload(
                PanelPayload::Document {
                    root: session.root().to_owned(),
                    relative: document.relative_path.clone(),
                    view: Default::default(),
                },
                window,
                cx,
            )
            .expect("indexed document must remain readable")
        })
        .collect::<Vec<_>>();
    let inspector = WorkbenchPanel::from_payload(
        PanelPayload::Inspector {
            root: session.root().to_owned(),
        },
        window,
        cx,
    )
    .expect("workspace inspector must be constructible");
    let asset_preview = WorkbenchPanel::from_payload(
        PanelPayload::AssetPreview {
            root: session.root().to_owned(),
            pinned: None,
        },
        window,
        cx,
    )
    .expect("asset preview must be constructible");
    let output = WorkbenchPanel::from_payload(
        PanelPayload::Output {
            root: session.root().to_owned(),
        },
        window,
        cx,
    )
    .expect("workspace output must be constructible");
    let mut document_tabs = DockLayout::tabs();
    for document in documents.drain(..) {
        document_tabs = document_tabs.panel_view(panel_handle(document), cx);
    }
    let layout = DockLayout::h_split()
        .child(
            DockLayout::tabs().panel_view(panel_handle(explorer), cx),
            Some(px(220.)),
        )
        .child(
            DockLayout::v_split().child(document_tabs, None).child(
                DockLayout::tabs().panel_view(panel_handle(output), cx),
                Some(px(150.)),
            ),
            None,
        )
        .child(
            DockLayout::v_split()
                .child(
                    DockLayout::tabs().panel_view(panel_handle(asset_preview), cx),
                    Some(px(280.)),
                )
                .child(
                    DockLayout::tabs().panel_view(panel_handle(inspector), cx),
                    None,
                ),
            Some(px(340.)),
        );
    dock.update(cx, |dock, cx| dock.set_center(layout, window, cx));
}

pub(super) fn reveal_panel_dock(
    dock: &mut DockArea,
    panel: PanelId,
    window: &mut Window,
    cx: &mut Context<DockArea>,
) {
    for placement in [
        DockPlacement::Left,
        DockPlacement::Right,
        DockPlacement::Bottom,
    ] {
        if !dock.is_dock_open(placement)
            && dock
                .layout(placement)
                .is_some_and(|tree| tree.find_panel_node(panel).is_some())
        {
            dock.toggle_dock(placement, window, cx);
            break;
        }
    }
}

pub(super) fn install_asset_preview(
    dock: &Entity<DockArea>,
    root: &Path,
    pinned: Option<AssetPreviewSelection>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let live = cx
        .global::<EditorDocuments>()
        .tool_panel(root, ASSET_PREVIEW_PANEL);
    let activate = pinned.is_some();
    let Ok(panel) = WorkbenchPanel::from_payload(
        PanelPayload::AssetPreview {
            root: root.to_owned(),
            pinned: pinned.map(super::panel::PinnedAsset::from),
        },
        window,
        cx,
    ) else {
        return false;
    };
    let panel_id = PanelId::from(panel.entity_id());
    let inspector = cx
        .global::<EditorDocuments>()
        .tool_panel(root, INSPECTOR_PANEL);
    dock.update(cx, |dock, cx| {
        let pane_node = |id| {
            [
                DockPlacement::Center,
                DockPlacement::Left,
                DockPlacement::Right,
                DockPlacement::Bottom,
            ]
            .into_iter()
            .find_map(|placement| dock.layout(placement)?.find_panel_node(id))
        };
        let target = live
            .and_then(pane_node)
            .map(|node| InsertTarget::Tabs {
                node,
                ix: None,
                activate,
            })
            .or_else(|| {
                inspector
                    .and_then(pane_node)
                    .map(|node| InsertTarget::Split {
                        node,
                        placement: Placement::Top,
                        size: Some(px(280.)),
                    })
            });
        dock.add_panel_view(
            panel_handle(panel),
            if target.is_some() {
                DockPlacement::Center
            } else {
                DockPlacement::Right
            },
            Some(px(340.)),
            window,
            cx,
        );
        if let Some(target) = target {
            dock.move_panel(panel_id, target, window, cx);
        }
        reveal_panel_dock(dock, panel_id, window, cx);
    });
    true
}

#[cfg(test)]
mod tab_motion_tests {
    use super::{document_target, tab_drag_width, tab_target_at_x};
    use gpui_kit::base::Placement;
    use gpui_kit::component::dock::{InsertTarget, PaneTree, PanelId, RootKind};

    #[test]
    fn reopening_after_last_document_closed_keeps_source_out_of_explorer() {
        let mut tree = PaneTree::new(RootKind::Split);
        let explorer = PanelId::from_u64(1);
        let output = PanelId::from_u64(2);
        let document = PanelId::from_u64(3);
        tree.insert_panel(explorer, document_target(None, None, tree.root().id()));
        let explorer_node = tree.find_panel_node(explorer).unwrap();
        tree.split(explorer_node, output, Placement::Right, None);
        let output_node = tree.find_panel_node(output).unwrap();
        tree.split(output_node, document, Placement::Top, None);
        let removed_node = tree.find_panel_node(document).unwrap();
        tree.remove_panel(document);
        assert!(tree.find_node(removed_node).is_none());

        let target = document_target(None, Some(output_node), tree.root().id());
        // Dock's generic add initially picks the first (Explorer) group.
        tree.insert_panel(
            document,
            InsertTarget::Tabs {
                node: explorer_node,
                ix: None,
                activate: true,
            },
        );
        tree.move_panel(document, target);
        assert_eq!(tree.find_panel_node(document), Some(output_node));
        assert_eq!(tree.find_panel_node(explorer), Some(explorer_node));
        assert_eq!(tree.find_panel_node(output), Some(output_node));
        assert_eq!(tree.panels().count(), 3);
    }

    #[test]
    fn drag_target_follows_stable_tab_centers() {
        let tabs = [(1, 100.), (2, 100.), (3, 100.)];
        assert_eq!(tab_target_at_x(&tabs, 90.), Some(1));
        assert_eq!(tab_target_at_x(&tabs, 110.), Some(2));
        assert_eq!(tab_target_at_x(&tabs, 215.), Some(3));
        assert_eq!(tab_target_at_x(&tabs, 330.), None);
    }

    #[test]
    fn drag_slot_width_stays_bounded() {
        assert_eq!(tab_drag_width("A", true), 72.);
        assert_eq!(tab_drag_width(&"Long document ".repeat(30), true), 240.);
    }
}

#[cfg(test)]
mod layout_tests {
    use super::super::panel::DocumentView;
    use super::*;

    struct DockHost(Entity<DockArea>);

    impl Render for DockHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().flex().child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(self.0.clone()),
            )
        }
    }

    fn document_window(
        name: &str,
        cx: &mut gpui_kit::TestAppContext,
    ) -> (PathBuf, gpui_kit::WindowHandle<DockHost>) {
        let temporary = std::env::temp_dir().join(format!("keine-{name}-{}", std::process::id()));
        let root = temporary.join("project");
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::write(
            root.join("config.yaml"),
            include_str!("../../../../tests/fixtures/native-smoke/config.yaml"),
        )
        .unwrap();
        for name in ["start", "1", "2", "3", "4", "5"] {
            fs::write(
                root.join(format!("scripts/{name}.shou")),
                format!("scene chapter_{name} {{ \"text\", }}"),
            )
            .unwrap();
        }
        let handle = cx.update(|cx| {
            gpui_kit::init(cx);
            let session = WorkspaceSession::open(&root).unwrap();
            let mut documents =
                EditorDocuments::new(AppPersistence::new(temporary.join("app-data")));
            documents
                .ensure_workspace_with_files(session.root(), session.files())
                .unwrap();
            cx.set_global(documents);
            cx.open_window(gpui_kit::WindowOptions::default(), |window, cx| {
                let dock_ref = Rc::new(RefCell::new(None));
                let tab_motion = cx.new(|_| EditorTabMotion::default());
                let dock = cx.new(|cx| {
                    DockArea::new("header-test", None, window, cx).with_renderer(Rc::new(
                        EditorDockSkin {
                            inner: DockSkin::new(cx),
                            root: session.root().to_owned(),
                            dock: dock_ref.clone(),
                            drop_overlays: Rc::default(),
                            tab_scrolls: Rc::default(),
                            tab_motion,
                        },
                    ))
                });
                *dock_ref.borrow_mut() = Some(dock.downgrade());
                cx.global_mut::<EditorDocuments>()
                    .set_dock(session.root(), dock.downgrade());
                let mut layout = DockLayout::tabs();
                for name in ["start", "1", "2", "3", "4", "5"] {
                    let panel = WorkbenchPanel::from_payload(
                        PanelPayload::Document {
                            root: session.root().to_owned(),
                            relative: format!("scripts/{name}.shou").into(),
                            view: DocumentView::default(),
                        },
                        window,
                        cx,
                    )
                    .unwrap();
                    layout = layout.panel_view(panel_handle(panel), cx);
                }
                dock.update(cx, |dock, cx| {
                    dock.set_dock(DockPlacement::Right, layout, window, cx);
                    dock.set_dock_size(DockPlacement::Right, px(1222.), window, cx);
                });
                cx.new(|_| DockHost(dock))
            })
            .unwrap()
        });
        (temporary, handle)
    }

    #[gpui_kit::test]
    fn focused_split_owns_navigation_and_new_documents(cx: &mut gpui_kit::TestAppContext) {
        let (temporary, handle) = document_window("split-focus", cx);
        let root = temporary.join("project").canonicalize().unwrap();
        let left_path = Path::new("scripts/start.shou");
        let right_path = Path::new("scripts/5.shou");
        let closed_path = Path::new("scripts/4.shou");
        let cx = &mut gpui_kit::VisualTestContext::from_window(handle.into(), cx);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let (dock, left, right) = cx.update(|window, cx| {
            let docs = cx.global::<EditorDocuments>();
            let dock = docs.document_dock(&root).unwrap().0.upgrade().unwrap();
            let left = docs.panel_for(&root, left_path).unwrap();
            let right = docs.panel_for(&root, right_path).unwrap();
            let other = docs.panel_for(&root, closed_path).unwrap();
            dock.update(cx, |dock, cx| {
                let group = dock
                    .layout(DockPlacement::Right)
                    .unwrap()
                    .find_panel_node(left)
                    .unwrap();
                dock.move_panel(
                    right,
                    InsertTarget::Split {
                        node: group,
                        placement: Placement::Right,
                        size: None,
                    },
                    window,
                    cx,
                );
                let right_group = dock
                    .layout(DockPlacement::Right)
                    .unwrap()
                    .find_panel_node(right)
                    .unwrap();
                dock.move_panel(
                    other,
                    InsertTarget::Tabs {
                        node: right_group,
                        ix: None,
                        activate: false,
                    },
                    window,
                    cx,
                );
                dock.select_panel(left, window, cx);
            });
            navigation::focus_document(&root, right_path, window, cx);
            (dock, left, right)
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert_eq!(
                navigation::active_path(&root, cx).as_deref(),
                Some(right_path)
            );
            let editor = cx
                .global::<EditorDocuments>()
                .editor_for(&root, left_path)
                .unwrap()
                .upgrade()
                .unwrap();
            editor.read(cx).focus_handle(cx).focus(window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert_eq!(
                navigation::active_path(&root, cx).as_deref(),
                Some(left_path)
            );
            let docs = cx.global::<EditorDocuments>();
            let closed = docs
                .panel_entity_for(&root, closed_path)
                .unwrap()
                .upgrade()
                .unwrap();
            dock.update(cx, |dock, cx| dock.remove_panel(closed, window, cx));
            assert_eq!(
                cx.global::<EditorDocuments>()
                    .document_dock(&root)
                    .unwrap()
                    .1,
                Some(left)
            );
            let path = Path::new("config.yaml");
            open_workspace_document(&root, path, window, cx);
            let new = cx
                .global::<EditorDocuments>()
                .panel_for(&root, path)
                .unwrap();
            let tree = dock.read(cx).layout(DockPlacement::Right).unwrap();
            assert_eq!(
                tree.find_panel_node(new).unwrap(),
                tree.find_panel_node(left).unwrap()
            );
            assert_ne!(tree.find_panel_node(new), tree.find_panel_node(right));
            assert_eq!(navigation::active_path(&root, cx).as_deref(), Some(path));
        });
        fs::remove_dir_all(temporary).unwrap();
    }

    #[gpui_kit::test]
    fn document_controls_stay_visible_beside_preview(cx: &mut gpui_kit::TestAppContext) {
        let (temporary, handle) = document_window("header-layout", cx);
        let cx = &mut gpui_kit::VisualTestContext::from_window(handle.into(), cx);
        for width in [1200., 640., 480., 900.] {
            cx.simulate_resize(size(px(width), px(800.)));
            cx.run_until_parked();
            for selector in [
                "document-mode-Text",
                "document-mode-Blocks",
                "preview-window-control",
            ] {
                let bounds = cx
                    .debug_bounds(selector)
                    .unwrap_or_else(|| panic!("missing {selector} at {width}"));
                assert!(
                    bounds.left() >= px(0.) && bounds.right() <= px(width),
                    "{selector} at {width}: {bounds:?}"
                );
                assert!(
                    bounds.size.width > px(20.),
                    "collapsed {selector}: {bounds:?}"
                );
            }
        }
        fs::remove_dir_all(temporary).unwrap();
    }
}
