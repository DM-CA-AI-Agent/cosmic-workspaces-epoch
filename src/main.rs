// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

//! The workspaces overview: each output's workspaces down one side or along the
//! top, and the windows of the active one.

mod backend;
mod dbus;
#[macro_use]
mod localize;
mod model;
mod view;

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cctk::cosmic_protocols::workspace::v2::client::zcosmic_workspace_handle_v2;
use cctk::sctk::reexports::protocols::ext::workspace::v1::client::ext_workspace_handle_v1;
use cosmic_comp_config::CosmicCompConfig;
use cosmic_comp_config::workspace::{Action, WorkspaceLayout};
use cosmic_config::{Config, CosmicConfigEntry};
use cosmic_gpui::{Activation, CosmicTheme, Instance};
use cosmic_panel_config::{CosmicPanelConfig, CosmicPanelContainerConfig, PanelAnchor};
use futures::StreamExt;
use futures::channel::mpsc;
use gpui::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
use gpui::{
    AnyWindowHandle, App, AppContext, Bounds, Context, DisplayId, Entity, Global, Point, QuitMode,
    RenderImage, Size, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, px,
};
use uuid::Uuid;

use backend::{
    CaptureFilter, Event, ExtForeignToplevelHandleV1, ExtWorkspaceHandleV1, Request, Requests,
    ToplevelInfo,
};

const APP_ID: &str = "com.system76.CosmicWorkspaces";
/// Scrolling moves at most one workspace in this long.
const SCROLL_INTERVAL: Duration = Duration::from_millis(200);

pub struct Workspace {
    pub info: backend::Workspace,
    pub outputs: Vec<String>,
    pub image: Option<Arc<RenderImage>>,
}

impl Workspace {
    pub fn handle(&self) -> &ExtWorkspaceHandleV1 {
        &self.info.handle
    }

    pub fn is_active(&self) -> bool {
        self.info
            .state
            .contains(ext_workspace_handle_v1::State::Active)
    }

    pub fn is_pinned(&self) -> bool {
        self.info
            .cosmic_state
            .contains(zcosmic_workspace_handle_v2::State::Pinned)
    }
}

pub struct Toplevel {
    pub info: ToplevelInfo,
    pub outputs: Vec<String>,
    pub image: Option<Arc<RenderImage>>,
    pub icon: Option<PathBuf>,
}

impl Toplevel {
    pub fn handle(&self) -> &ExtForeignToplevelHandleV1 {
        &self.info.foreign_toplevel
    }
}

#[derive(Default)]
struct Surface {
    /// Counts openings, so that a window which arrives late is closed again.
    epoch: u64,
    window: Option<AnyWindowHandle>,
}

pub struct Overview {
    requests: Requests,
    signals: Option<dbus::Signals>,
    /// Logical sizes of the outputs, by name.
    outputs: HashMap<String, (i32, i32)>,
    pub workspaces: Vec<Workspace>,
    pub toplevels: Vec<Toplevel>,
    surfaces: HashMap<String, Surface>,
    epoch: u64,
    visible: bool,
    pub layout: WorkspaceLayout,
    action_on_typing: Action,
    /// Something was typed here and passed on to another program.
    typed: bool,
    panels: Vec<CosmicPanelConfig>,
    scrolled: Option<Instant>,
}

/// An entry of the configuration `id`, or its default.
fn config<C: CosmicConfigEntry + Default>(id: &str) -> C {
    Config::new(id, C::VERSION)
        .ok()
        .map(|store| C::get_entry(&store).unwrap_or_else(|(_, fallback)| fallback))
        .unwrap_or_default()
}

fn panel_configs() -> Vec<CosmicPanelConfig> {
    CosmicPanelContainerConfig::load()
        .unwrap_or_else(|(_, fallback)| fallback)
        .config_list
}

impl Overview {
    fn new(requests: Requests, signals: Option<dbus::Signals>) -> Self {
        Self {
            requests,
            signals,
            outputs: HashMap::new(),
            workspaces: Vec::new(),
            toplevels: Vec::new(),
            surfaces: HashMap::new(),
            epoch: 0,
            visible: false,
            layout: WorkspaceLayout::Vertical,
            action_on_typing: Action::None,
            typed: false,
            panels: Vec::new(),
            scrolled: None,
        }
    }

    pub fn active_workspace(&self, output: &str) -> Option<&Workspace> {
        self.workspaces
            .iter()
            .find(|w| w.is_active() && w.outputs.iter().any(|o| o == output))
    }

    /// Room to leave at the edges for panels which hide over other surfaces:
    /// left, right, top and bottom.
    pub fn panel_padding(&self, output: &str) -> [f32; 4] {
        let mut padding = [0.0; 4];
        let size = self
            .outputs
            .get(output)
            .map(|(width, height)| (*width as u32, *height as u32));
        for panel in &self.panels {
            if !panel.autohide_enabled() || panel.exclusive_zone {
                continue;
            }
            let (width, height) = panel.get_dimensions(
                size,
                None,
                Some(panel.get_effective_anchor_gap()),
                panel.padding_override.unwrap_or(0),
            );
            let thickness =
                panel.size.get_applet_icon_size_with_padding(true) + u32::from(panel.margin);
            let (side, limits) = match panel.anchor {
                PanelAnchor::Left => (0, width),
                PanelAnchor::Right => (1, width),
                PanelAnchor::Top => (2, height),
                PanelAnchor::Bottom => (3, height),
            };
            padding[side] +=
                limits.map_or(thickness, |l| thickness.clamp(l.start, l.end.max(l.start))) as f32;
        }
        padding
    }

    fn update_capture_filter(&mut self, cx: &mut Context<Self>) {
        let filter = if self.visible {
            CaptureFilter {
                outputs: self.outputs.keys().cloned().collect(),
                workspaces: self
                    .workspaces
                    .iter()
                    .filter(|w| w.is_active())
                    .map(|w| w.handle().clone())
                    .collect(),
            }
        } else {
            CaptureFilter::default()
        };
        // Pictures no longer kept up to date are dropped.
        let mut stale = Vec::new();
        for workspace in &mut self.workspaces {
            if !workspace.outputs.iter().any(|o| filter.outputs.contains(o)) {
                stale.extend(workspace.image.take());
            }
        }
        for toplevel in &mut self.toplevels {
            if !toplevel
                .info
                .workspace
                .iter()
                .any(|w| filter.workspaces.contains(w))
            {
                stale.extend(toplevel.image.take());
            }
        }
        for image in stale {
            release(image, cx);
        }
        self.requests.send(Request::Capture(filter));
    }

    fn announce(&self, cx: &mut Context<Self>) {
        if let Some(signals) = self.signals.clone() {
            let shown = self.visible;
            cx.background_spawn(async move { signals.emit(shown).await })
                .detach();
        }
    }

    pub fn toggle(&mut self, cx: &mut Context<Self>) {
        if self.visible {
            self.hide(cx);
        } else {
            self.show(cx);
        }
    }

    pub fn show(&mut self, cx: &mut Context<Self>) {
        if self.visible {
            return;
        }
        let comp: CosmicCompConfig = config("com.system76.CosmicComp");
        self.layout = comp.workspaces.workspace_layout;
        self.action_on_typing = comp.workspaces.action_on_typing;
        self.panels = panel_configs();
        self.typed = false;
        self.visible = true;
        self.update_capture_filter(cx);
        self.sync_windows(cx);
        self.announce(cx);
    }

    pub fn hide(&mut self, cx: &mut Context<Self>) {
        if !self.visible {
            return;
        }
        self.visible = false;
        if std::mem::take(&mut self.typed) {
            self.run_typing_action(&["close"]);
        }
        self.update_capture_filter(cx);
        self.sync_windows(cx);
        self.announce(cx);
    }

    /// Opens a surface on each output while visible, and closes the others.
    fn sync_windows(&mut self, cx: &mut Context<Self>) {
        let wanted: Vec<(String, DisplayId)> = if self.visible {
            self.outputs
                .keys()
                .filter_map(|name| Some((name.clone(), display_named(name, cx)?)))
                .collect()
        } else {
            Vec::new()
        };
        let unwanted: Vec<String> = self
            .surfaces
            .keys()
            .filter(|name| !wanted.iter().any(|(w, _)| w == *name))
            .cloned()
            .collect();
        for name in unwanted {
            if let Some(window) = self.surfaces.remove(&name).and_then(|s| s.window) {
                close(window, cx);
            }
        }
        for (name, display) in wanted {
            if self.surfaces.contains_key(&name) {
                continue;
            }
            self.epoch += 1;
            let epoch = self.epoch;
            self.surfaces.insert(
                name.clone(),
                Surface {
                    epoch,
                    window: None,
                },
            );
            self.open(name, display, epoch, cx);
        }
    }

    fn open(&self, output: String, display: DisplayId, epoch: u64, cx: &mut Context<Self>) {
        let overview = cx.entity();
        // Deferred, so the new view can read the overview.
        cx.defer(move |cx| {
            let options = WindowOptions {
                titlebar: None,
                // All edges are anchored, so the compositor chooses the size.
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: Size::new(px(0.), px(0.)),
                })),
                display_id: Some(display),
                app_id: Some(APP_ID.to_string()),
                window_background: WindowBackgroundAppearance::Transparent,
                focus: true,
                kind: WindowKind::LayerShell(LayerShellOptions {
                    // The compositor knows the overview by this name.
                    namespace: "cosmic-workspace-overview".to_string(),
                    layer: Layer::Top,
                    anchor: Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                    keyboard_interactivity: KeyboardInteractivity::Exclusive,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let root = overview.clone();
            let name = output.clone();
            let opening = cx.open_window(options, move |window, cx| {
                cx.new(|cx| view::OutputView::new(root, name, window, cx))
            });
            cx.spawn(async move |cx| {
                let window: AnyWindowHandle = match opening.await {
                    Ok(window) => window.into(),
                    Err(error) => {
                        log::error!("cannot open the overview: {error}");
                        return;
                    }
                };
                overview.update(cx, |this, cx| match this.surfaces.get_mut(&output) {
                    Some(surface) if surface.epoch == epoch => surface.window = Some(window),
                    _ => close(window, cx),
                });
            })
            .detach();
        });
    }

    /// The compositor closed a surface, as when its output goes.
    fn window_closed(&mut self, id: gpui::WindowId) {
        self.surfaces
            .retain(|_, s| s.window.is_none_or(|w| w.window_id() != id));
    }

    fn event(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Output { name, size } => {
                self.outputs.insert(name, size);
                self.update_capture_filter(cx);
                self.sync_windows(cx);
            }
            Event::OutputRemoved(name) => {
                self.outputs.remove(&name);
                self.update_capture_filter(cx);
                self.sync_windows(cx);
            }
            Event::Workspaces(mut workspaces) => {
                workspaces.sort_by(|(_, a), (_, b)| a.coordinates.cmp(&b.coordinates));
                let mut old = std::mem::take(&mut self.workspaces);
                self.workspaces = workspaces
                    .into_iter()
                    .map(|(outputs, info)| Workspace {
                        image: old
                            .iter_mut()
                            .find(|w| *w.handle() == info.handle)
                            .and_then(|w| w.image.take()),
                        info,
                        outputs,
                    })
                    .collect();
                for image in old.into_iter().filter_map(|w| w.image) {
                    release(image, cx);
                }
                self.update_capture_filter(cx);
            }
            Event::NewToplevel(info, outputs) => {
                self.find_icon(info.app_id.clone(), cx);
                self.toplevels.push(Toplevel {
                    info: *info,
                    outputs,
                    image: None,
                    icon: None,
                });
                // A window which opens wants to be seen.
                self.hide(cx);
            }
            Event::Toplevel(info, outputs) => {
                let Some(toplevel) = self
                    .toplevels
                    .iter_mut()
                    .find(|t| *t.handle() == info.foreign_toplevel)
                else {
                    return;
                };
                let renamed = toplevel.info.app_id != info.app_id;
                toplevel.info = *info;
                toplevel.outputs = outputs;
                if renamed {
                    let app_id = toplevel.info.app_id.clone();
                    self.find_icon(app_id, cx);
                }
            }
            Event::Closed(handle) => {
                if let Some(index) = self.toplevels.iter().position(|t| *t.handle() == handle)
                    && let Some(image) = self.toplevels.remove(index).image
                {
                    release(image, cx);
                }
            }
            Event::WorkspaceImage(handle, image) => {
                // A picture which arrives after hiding is not kept.
                if self.visible
                    && let Some(workspace) =
                        self.workspaces.iter_mut().find(|w| *w.handle() == handle)
                    && let Some(old) = workspace.image.replace(image)
                {
                    release(old, cx);
                }
            }
            Event::ToplevelImage(handle, image) => {
                if self.visible
                    && let Some(toplevel) =
                        self.toplevels.iter_mut().find(|t| *t.handle() == handle)
                    && let Some(old) = toplevel.image.replace(image)
                {
                    release(old, cx);
                }
            }
        }
        cx.notify();
    }

    fn find_icon(&self, app_id: String, cx: &mut Context<Self>) {
        let search = cx.background_spawn({
            let app_id = app_id.clone();
            async move { icon_for(&app_id) }
        });
        cx.spawn(async move |this, cx| {
            let icon = search.await;
            this.update(cx, |this, cx| {
                for toplevel in &mut this.toplevels {
                    if toplevel.info.app_id == app_id {
                        toplevel.icon = icon.clone();
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn activate_workspace(&mut self, handle: ExtWorkspaceHandleV1, cx: &mut Context<Self>) {
        if self
            .workspaces
            .iter()
            .any(|w| *w.handle() == handle && w.is_active())
        {
            self.hide(cx);
        } else {
            self.requests.send(Request::ActivateWorkspace(handle));
        }
    }

    pub fn activate_toplevel(
        &mut self,
        handle: ExtForeignToplevelHandleV1,
        cx: &mut Context<Self>,
    ) {
        self.requests.send(Request::ActivateToplevel(handle));
        self.hide(cx);
    }

    pub fn close_toplevel(&self, handle: ExtForeignToplevelHandleV1) {
        self.requests.send(Request::CloseToplevel(handle));
    }

    pub fn toggle_pinned(&self, handle: &ExtWorkspaceHandleV1) {
        if let Some(workspace) = self.workspaces.iter().find(|w| w.handle() == handle) {
            self.requests.send(Request::SetWorkspacePinned(
                handle.clone(),
                !workspace.is_pinned(),
            ));
        }
    }

    pub fn move_toplevel(
        &self,
        toplevel: &ExtForeignToplevelHandleV1,
        workspace: &ExtWorkspaceHandleV1,
        output: &str,
    ) {
        let there = self
            .toplevels
            .iter()
            .any(|t| t.handle() == toplevel && t.info.workspace.contains(workspace));
        if !there {
            self.requests.send(Request::MoveToplevel(
                toplevel.clone(),
                workspace.clone(),
                output.to_string(),
            ));
        }
    }

    pub fn move_workspace_before(
        &self,
        workspace: &ExtWorkspaceHandleV1,
        other: &ExtWorkspaceHandleV1,
    ) {
        if workspace != other {
            self.requests.send(Request::MoveWorkspaceBefore(
                workspace.clone(),
                other.clone(),
            ));
        }
    }

    /// Scrolling over the overview goes through the output's workspaces.
    pub fn scroll(&mut self, output: &str, steps: isize) {
        let now = Instant::now();
        if self
            .scrolled
            .is_some_and(|last| now.duration_since(last) < SCROLL_INTERVAL)
        {
            return;
        }
        let workspaces: Vec<_> = self
            .workspaces
            .iter()
            .filter(|w| w.outputs.iter().any(|o| o == output))
            .collect();
        if let Some(active) = workspaces.iter().position(|w| w.is_active()) {
            let next = model::cycle(active, steps, workspaces.len());
            self.requests.send(Request::ActivateWorkspace(
                workspaces[next].handle().clone(),
            ));
            self.scrolled = Some(now);
        }
    }

    /// Passes typing on to the launcher or the app library, if so configured.
    pub fn typed(&mut self, text: &str) {
        if self.action_on_typing != Action::None {
            self.typed = true;
            self.run_typing_action(&["input", text]);
        }
    }

    fn run_typing_action(&self, args: &[&str]) {
        let program = match self.action_on_typing {
            Action::None => return,
            Action::OpenLauncher => "cosmic-launcher",
            Action::OpenApplications => "cosmic-app-library",
        };
        match Command::new(program).args(args).spawn() {
            Ok(mut child) => {
                // Wait for it, so that it does not stay behind as a zombie.
                std::thread::spawn(move || child.wait());
            }
            Err(error) => log::error!("could not run {program}: {error}"),
        }
    }
}

/// The icon of the application whose windows have this identifier.
fn icon_for(app_id: &str) -> Option<PathBuf> {
    use freedesktop_desktop_entry as fde;

    let entries: Vec<_> = fde::Iter::new(fde::default_paths())
        .filter_map(|path| fde::DesktopEntry::from_path::<&str>(path, None).ok())
        .collect();
    let name = fde::find_app_by_id(&entries, fde::unicase::Ascii::new(app_id))
        .and_then(|entry| entry.icon())
        .unwrap_or(app_id);
    cosmic_gpui::lookup_icon(name)
        .or_else(|| cosmic_gpui::lookup_icon("application-default"))
        .or_else(|| cosmic_gpui::lookup_icon("application-x-executable"))
}

/// The display on the Wayland output called `name`. GPUI derives a display's
/// identifier from that name.
fn display_named(name: &str, cx: &App) -> Option<DisplayId> {
    let wanted = Uuid::new_v5(&Uuid::NAMESPACE_DNS, name.as_bytes());
    cx.displays()
        .into_iter()
        .find(|display| display.uuid().ok() == Some(wanted))
        .map(|display| display.id())
}

fn close(window: AnyWindowHandle, cx: &mut Context<Overview>) {
    // Deferred, as this can run while the surface is being updated.
    cx.defer(move |cx| {
        window
            .update(cx, |_, window, _| window.remove_window())
            .ok();
    });
}

/// Frees a picture's texture.
fn release(image: Arc<RenderImage>, cx: &mut Context<Overview>) {
    // Deferred, so that no window is missed for being in the middle of an update.
    cx.defer(move |cx| cx.drop_image(image, None));
}

/// Keeps the overview alive while nothing is on screen.
struct Running(#[allow(dead_code)] Entity<Overview>);

impl Global for Running {}

struct Channels {
    events: mpsc::UnboundedReceiver<Event>,
    commands: Option<mpsc::UnboundedReceiver<dbus::Command>>,
    activations: mpsc::UnboundedReceiver<Activation>,
}

fn run(requests: Requests, signals: Option<dbus::Signals>, mut channels: Channels, cx: &mut App) {
    CosmicTheme::init(cx);
    CosmicTheme::follow_changes(cx);
    let overview = cx.new(|_| Overview::new(requests, signals));
    cx.set_global(Running(overview.clone()));

    cx.on_window_closed({
        let overview = overview.downgrade();
        move |cx, id| {
            overview
                .update(cx, |overview, _| overview.window_closed(id))
                .ok();
        }
    })
    .detach();
    // An output may be reported before GPUI knows its display.
    cx.observe_displays({
        let overview = overview.downgrade();
        move |_, cx| {
            overview.update(cx, Overview::sync_windows).ok();
        }
    })
    .detach();

    let weak = overview.downgrade();
    cx.spawn(async move |cx| {
        while let Some(event) = channels.events.next().await {
            if weak.update(cx, |this, cx| this.event(event, cx)).is_err() {
                return;
            }
        }
        // Without the compositor there is nothing to show.
        cx.update(|cx| cx.quit());
    })
    .detach();

    let weak = overview.downgrade();
    cx.spawn(async move |cx| {
        while channels.activations.next().await.is_some() {
            if weak.update(cx, Overview::toggle).is_err() {
                break;
            }
        }
    })
    .detach();

    if let Some(mut commands) = channels.commands {
        let weak = overview.downgrade();
        cx.spawn(async move |cx| {
            while let Some(command) = commands.next().await {
                let done = weak.update(cx, |this, cx| match command {
                    dbus::Command::Show => this.show(cx),
                    dbus::Command::Hide => this.hide(cx),
                });
                if done.is_err() {
                    break;
                }
            }
        })
        .detach();
    }
}

fn main() -> anyhow::Result<()> {
    env_logger::init();
    localize::localize();

    let (connection, activations) =
        match futures::executor::block_on(cosmic_gpui::single_instance(APP_ID, None))? {
            Instance::Forwarded => return Ok(()),
            Instance::Primary(connection, activations) => (connection, activations),
        };
    let (signals, commands) = match futures::executor::block_on(dbus::serve(&connection)) {
        Ok((signals, commands)) => (Some(signals), Some(commands)),
        Err(error) => {
            log::error!("cannot serve D-Bus: {error}");
            (None, None)
        }
    };
    let (requests, events) = backend::connect()?;
    let channels = Channels {
        events,
        commands,
        activations,
    };

    gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            // The bus name is held for as long as this.
            cx.set_global(Session(connection));
            run(requests, signals, channels, cx);
        });
    Ok(())
}

struct Session(#[allow(dead_code)] zbus::Connection);

impl Global for Session {}
