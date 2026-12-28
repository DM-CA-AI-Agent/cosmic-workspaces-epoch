// SPDX-License-Identifier: GPL-3.0-only

//! The overview's surface on one output.

use std::sync::Arc;

use cctk::cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_handle_v1;
use cctk::cosmic_protocols::workspace::v2::client::zcosmic_workspace_handle_v2;
use cctk::sctk::reexports::protocols::ext::workspace::v1::client::ext_workspace_handle_v1;
use cosmic_comp_config::workspace::WorkspaceLayout;
use cosmic_gpui::{CosmicTheme, icon, lookup_icon, radius, rgba};
use gpui::prelude::*;
use gpui::{
    Context, Entity, FocusHandle, ImageSource, KeyDownEvent, MouseButton, ObjectFit, Pixels, Point,
    RenderImage, ScrollDelta, ScrollEvent, SharedString, Window, div, img, px,
};

use crate::backend::{ExtForeignToplevelHandleV1, ExtWorkspaceHandleV1};
use crate::{Overview, Toplevel, Workspace, model};

/// Space between the sidebar and the windows, and between the windows.
const GAP: f32 = 16.0;
/// Around the sidebar and the windows.
const MARGIN: f32 = 12.0;
/// Around a workspace's picture, border included.
const ENTRY_PADDING: f32 = 8.0;
const ENTRY_BORDER: f32 = 4.0;
const FOOTER: f32 = 28.0;
/// The height of a window's title, and of the space under it.
const CAPTION: f32 = 44.0;
/// What a window is drawn as before its first picture arrives.
const NO_PICTURE: (f32, f32) = (320.0, 200.0);

/// A window being dragged.
#[derive(Clone)]
struct DraggedToplevel {
    handle: ExtForeignToplevelHandleV1,
    image: Option<Arc<RenderImage>>,
}

/// A workspace being dragged.
#[derive(Clone)]
struct DraggedWorkspace {
    handle: ExtWorkspaceHandleV1,
    image: Option<Arc<RenderImage>>,
}

/// The size of what follows the pointer in a drag.
const GHOST: (f32, f32) = (192.0, 120.0);

/// What follows the pointer in a drag: a small copy of the picture.
struct Ghost {
    image: Option<Arc<RenderImage>>,
    /// Where in the dragged element the pointer took hold. GPUI draws a drag
    /// with its corner that far from the pointer, which would leave a copy
    /// smaller than the element far from it.
    grab: Point<Pixels>,
}

impl Render for Ghost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .pl((self.grab.x - px(GHOST.0 / 2.0)).max(px(0.0)))
            .pt((self.grab.y - px(GHOST.1 / 2.0)).max(px(0.0)))
            .opacity(0.8)
            .child(picture(self.image.clone(), GHOST, cx))
    }
}

/// A picture in a box of `size`, black until there is one.
fn picture(image: Option<Arc<RenderImage>>, size: (f32, f32), cx: &gpui::App) -> gpui::AnyElement {
    let corners = radius(CosmicTheme::get(cx).radius_s());
    match image {
        Some(image) => img(ImageSource::Render(image))
            .w(px(size.0))
            .h(px(size.1))
            .flex_none()
            .object_fit(ObjectFit::Contain)
            .rounded(corners)
            .into_any_element(),
        None => div()
            .w(px(size.0))
            .h(px(size.1))
            .flex_none()
            .rounded(corners)
            .bg(gpui::black())
            .into_any_element(),
    }
}

fn image_size(image: Option<&Arc<RenderImage>>, fallback: (f32, f32)) -> (f32, f32) {
    image.map_or(fallback, |image| {
        let size = image.size(0);
        (size.width.0 as f32, size.height.0 as f32)
    })
}

pub struct OutputView {
    overview: Entity<Overview>,
    output: String,
    focus: FocusHandle,
}

impl OutputView {
    pub fn new(
        overview: Entity<Overview>,
        output: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&overview, |_, _, cx| cx.notify()).detach();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            overview,
            output,
            focus,
        }
    }

    fn key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if key.key == "escape" {
            self.overview.update(cx, |overview, cx| overview.hide(cx));
        } else if !(key.modifiers.control || key.modifiers.alt || key.modifiers.platform)
            && let Some(text) = &key.key_char
            && !text.chars().any(char::is_control)
        {
            let text = text.clone();
            self.overview
                .update(cx, |overview, _| overview.typed(&text));
        }
    }

    fn scrolled(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = match event.delta {
            ScrollDelta::Lines(lines) => lines.y,
            ScrollDelta::Pixels(pixels) => f32::from(pixels.y),
            ScrollDelta::Pages(pages) => pages.y,
        };
        if delta != 0.0 {
            // Scrolling down goes to the next workspace.
            let steps = if delta < 0.0 { 1 } else { -1 };
            self.overview
                .update(cx, |overview, _| overview.scroll(&self.output, steps));
        }
    }

    fn workspace_entry(
        &self,
        index: usize,
        workspace: &Workspace,
        has_windows: bool,
        size: (f32, f32),
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = CosmicTheme::get(cx);
        let accent = rgba(theme.accent.base);
        let button = rgba(theme.button.base);
        let corners = radius(theme.radius_s().map(|r| if r < 4.0 { r } else { r + 4.0 }));
        let pinned = workspace.is_pinned();
        let handle = workspace.handle().clone();
        let image = workspace.image.clone();
        let group = SharedString::from(format!("workspace-{index}"));
        let can_activate = workspace
            .info
            .capabilities
            .contains(ext_workspace_handle_v1::WorkspaceCapabilities::Activate);
        let can_pin = workspace
            .info
            .cosmic_capabilities
            .contains(zcosmic_workspace_handle_v2::WorkspaceCapabilities::Pin);
        // The compositor removes an empty workspace which is not pinned, so
        // there is no sense in moving one.
        let can_move = (has_windows || pinned)
            && workspace
                .info
                .cosmic_capabilities
                .contains(zcosmic_workspace_handle_v2::WorkspaceCapabilities::Move);

        let pin = can_pin.then(|| {
            let (bg, fg) = if pinned {
                (accent, rgba(theme.accent.on))
            } else {
                (button, rgba(theme.background(false).on))
            };
            let handle = handle.clone();
            let overview = self.overview.clone();
            div()
                .id(("pin", index))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(radius(theme.radius_m()))
                .bg(bg)
                .when(!pinned, |pin| {
                    pin.invisible().group_hover(group.clone(), |s| s.visible())
                })
                .children(lookup_icon("pin-symbolic").map(|path| icon(path, px(16.0), fg)))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    overview.update(cx, |overview, _| overview.toggle_pinned(&handle));
                })
        });
        let footer = div()
            .w_full()
            .h(px(FOOTER))
            .flex()
            .items_center()
            .child(div().w(px(32.0)).flex_none())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_center()
                    .truncate()
                    .child(SharedString::from(fl!(
                        "workspace",
                        number = workspace.info.name.as_str()
                    ))),
            )
            .child(div().w(px(32.0)).flex_none().children(pin));

        let overview = self.overview.clone();
        let output = self.output.clone();
        div()
            .id(("workspace", index))
            .group(group)
            .flex_none()
            .flex()
            .flex_col()
            .items_center()
            .p(px(ENTRY_PADDING - ENTRY_BORDER))
            .border_4()
            .border_color(if workspace.is_active() {
                accent
            } else {
                gpui::transparent_black().into()
            })
            .rounded(corners)
            .hover(|s| s.bg(button))
            .child(picture(image.clone(), size, cx))
            .child(footer.w(px(size.0)))
            .on_click({
                let overview = overview.clone();
                let handle = handle.clone();
                move |_, _, cx| {
                    cx.stop_propagation();
                    if can_activate {
                        overview.update(cx, |overview, cx| {
                            overview.activate_workspace(handle.clone(), cx);
                        });
                    }
                }
            })
            .when(can_move, |entry| {
                let dragged = DraggedWorkspace {
                    handle: handle.clone(),
                    image,
                };
                entry.on_drag(dragged, |dragged, grab, _, cx| {
                    let image = dragged.image.clone();
                    cx.new(|_| Ghost { image, grab })
                })
            })
            .drag_over::<DraggedToplevel>(move |s, _, _, _| s.bg(button).border_color(accent))
            .drag_over::<DraggedWorkspace>(move |s, _, _, _| s.bg(button))
            .on_drop::<DraggedToplevel>({
                let (overview, handle) = (overview.clone(), handle.clone());
                move |dragged, _, cx| {
                    overview.update(cx, |overview, _| {
                        overview.move_toplevel(&dragged.handle, &handle, &output);
                    });
                }
            })
            .on_drop::<DraggedWorkspace>(move |dragged, _, cx| {
                overview.update(cx, |overview, _| {
                    overview.move_workspace_before(&dragged.handle, &handle);
                });
            })
    }

    fn toplevel(
        &self,
        index: usize,
        toplevel: &Toplevel,
        size: (f32, f32),
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = CosmicTheme::get(cx);
        let component = &theme.background(false).component;
        let title_bg = rgba(component.base);
        let title_fg = rgba(component.on);
        let border = rgba(theme.background(false).divider);
        let accent = rgba(theme.accent.base);
        let destructive = &theme.destructive_button;
        let handle = toplevel.handle().clone();
        let active = toplevel
            .info
            .state
            .contains(&zcosmic_toplevel_handle_v1::State::Activated);

        let title = div().flex_1().min_w_0().flex().justify_center().child(
            div()
                .max_w_full()
                .flex()
                .items_center()
                .gap(px(4.0))
                .px(px(16.0))
                .py(px(4.0))
                .rounded(radius(theme.radius_xl()))
                .border_1()
                .border_color(border)
                .bg(title_bg)
                .text_color(title_fg)
                .children(
                    toplevel
                        .icon
                        .clone()
                        .map(|path| icon(path, px(24.0), title_fg)),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(toplevel.info.title.clone())),
                ),
        );
        let close = {
            let (overview, handle) = (self.overview.clone(), handle.clone());
            div()
                .id(("close", index))
                .flex_none()
                .p(px(6.0))
                .rounded(radius(theme.radius_s()))
                .bg(rgba(destructive.base))
                .children(
                    lookup_icon("window-close-symbolic")
                        .map(|path| icon(path, px(16.0), rgba(destructive.on))),
                )
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    overview.update(cx, |overview, _| overview.close_toplevel(handle.clone()));
                })
        };

        let image = toplevel.image.clone();
        let dragged = DraggedToplevel {
            handle: handle.clone(),
            image: image.clone(),
        };
        let preview = div()
            .id(("preview", index))
            .rounded(radius(theme.radius_s()))
            .border_2()
            .border_color(if active {
                accent
            } else {
                gpui::transparent_black().into()
            })
            .hover(|s| s.border_color(accent))
            .child(picture(image, size, cx))
            .on_drag(dragged, |dragged, grab, _, cx| {
                let image = dragged.image.clone();
                cx.new(|_| Ghost { image, grab })
            })
            .on_click({
                let (overview, handle) = (self.overview.clone(), handle.clone());
                move |_, _, cx| {
                    cx.stop_propagation();
                    overview.update(cx, |overview, cx| {
                        overview.activate_toplevel(handle.clone(), cx);
                    });
                }
            });

        let overview = self.overview.clone();
        div()
            .id(("toplevel", index))
            .flex_none()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .w(px(size.0.max(160.0)))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(title)
                    .child(close),
            )
            .child(preview)
            .on_mouse_up(MouseButton::Middle, move |_, _, cx| {
                overview.update(cx, |overview, _| overview.close_toplevel(handle.clone()));
            })
    }
}

impl Render for OutputView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let overview = self.overview.read(cx);
        let theme = CosmicTheme::get(cx);
        let horizontal = overview.layout == WorkspaceLayout::Horizontal;
        let [left, right, top, bottom] = overview.panel_padding(&self.output);
        let viewport = window.viewport_size();
        let width = (f32::from(viewport.width) - left - right - 2.0 * MARGIN).max(0.0);
        let height = (f32::from(viewport.height) - top - bottom - 2.0 * MARGIN).max(0.0);

        // The sidebar, with its pictures shrunk until they all fit along it.
        let workspaces: Vec<(usize, &Workspace)> = overview
            .workspaces
            .iter()
            .enumerate()
            .filter(|(_, w)| w.outputs.contains(&self.output))
            .collect();
        let output_size = overview
            .outputs
            .get(&self.output)
            .map_or((1920.0, 1080.0), |(w, h)| (*w as f32, *h as f32));
        let sizes: Vec<(f32, f32)> = workspaces
            .iter()
            .map(|(_, w)| model::thumbnail_size(image_size(w.image.as_ref(), output_size)))
            .collect();
        let (along, extra, fixed) = if horizontal {
            (
                width,
                2.0 * ENTRY_PADDING,
                sizes.iter().map(|s| s.0).sum::<f32>(),
            )
        } else {
            (
                height,
                2.0 * ENTRY_PADDING + FOOTER,
                sizes.iter().map(|s| s.1).sum::<f32>(),
            )
        };
        let room = along - 2.0 * ENTRY_PADDING - sizes.len() as f32 * (extra + ENTRY_PADDING);
        let scale = (room / fixed.max(1.0)).clamp(0.1, 1.0);
        let sizes: Vec<(f32, f32)> = sizes.iter().map(|(w, h)| (w * scale, h * scale)).collect();
        let thickness = 2.0 * ENTRY_PADDING
            + 2.0 * ENTRY_PADDING
            + sizes
                .iter()
                .map(|(w, h)| if horizontal { h + FOOTER } else { *w })
                .fold(0.0, f32::max);

        let entries = workspaces
            .iter()
            .zip(&sizes)
            .map(|((index, workspace), size)| {
                let has_windows = overview
                    .toplevels
                    .iter()
                    .any(|t| t.info.workspace.contains(workspace.handle()));
                self.workspace_entry(*index, workspace, has_windows, *size, cx)
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        let sidebar = div()
            .id("sidebar")
            .flex()
            .flex_none()
            .items_center()
            .gap(px(ENTRY_PADDING))
            .p(px(ENTRY_PADDING))
            .rounded(radius(
                theme.radius_s().map(|r| if r < 4.0 { r } else { r + 8.0 }),
            ))
            .bg(rgba(theme.background(false).base))
            .text_color(rgba(theme.background(false).on))
            .map(|bar| {
                if horizontal {
                    bar.flex_row().w_full().h(px(thickness)).justify_center()
                } else {
                    bar.flex_col().h_full().w(px(thickness))
                }
            })
            // A click between the workspaces does not close the overview.
            .on_click(|_, _, cx| cx.stop_propagation())
            .children(entries);

        // The windows of the active workspace.
        let active = overview.active_workspace(&self.output);
        let shown: Vec<(usize, &Toplevel)> = active.map_or_else(Vec::new, |active| {
            overview
                .toplevels
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    t.outputs.contains(&self.output) && t.info.workspace.contains(active.handle())
                })
                .collect()
        });
        let area = if horizontal {
            (width, height - thickness - MARGIN)
        } else {
            (width - thickness - MARGIN, height)
        };
        let natural: Vec<(f32, f32)> = shown
            .iter()
            .map(|(_, t)| image_size(t.image.as_ref(), NO_PICTURE))
            .collect();
        // The preview's border takes a little of each caption's room.
        let rows = model::arrange(
            &natural,
            (area.0 - 2.0 * GAP, area.1 - 2.0 * GAP),
            GAP,
            CAPTION + 4.0,
        );
        let rows = rows
            .into_iter()
            .map(|row| {
                let previews = row
                    .items
                    .map(|i| {
                        let (index, toplevel) = shown[i];
                        let size = (natural[i].0 * row.scale, natural[i].1 * row.scale);
                        self.toplevel(index, toplevel, size, cx).into_any_element()
                    })
                    .collect::<Vec<_>>();
                div()
                    .flex()
                    .justify_center()
                    .items_center()
                    .gap(px(GAP))
                    .children(previews)
            })
            .collect::<Vec<_>>();

        let drop_overview = self.overview.clone();
        let drop_output = self.output.clone();
        let drop_workspace = active.map(|w| w.handle().clone());
        let windows = div()
            .id("windows")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .size_full()
            .flex()
            .flex_col()
            .justify_center()
            .items_center()
            .gap(px(GAP))
            .children(rows)
            // A window dragged from another workspace comes to this one.
            .on_drop::<DraggedToplevel>(move |dragged, _, cx| {
                if let Some(workspace) = &drop_workspace {
                    drop_overview.update(cx, |overview, _| {
                        overview.move_toplevel(&dragged.handle, workspace, &drop_output);
                    });
                }
            });

        let close_overview = self.overview.clone();
        div()
            .id("overview")
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .on_scroll(cx.listener(Self::scrolled))
            .on_click(move |_, _, cx| {
                close_overview.update(cx, |overview, cx| overview.hide(cx));
            })
            .font_family(CosmicTheme::font_family(cx))
            .text_size(px(14.0))
            .pl(px(left + MARGIN))
            .pr(px(right + MARGIN))
            .pt(px(top + MARGIN))
            .pb(px(bottom + MARGIN))
            .flex()
            .gap(px(MARGIN))
            .map(|root| if horizontal { root.flex_col() } else { root })
            .child(sidebar)
            .child(windows)
    }
}
