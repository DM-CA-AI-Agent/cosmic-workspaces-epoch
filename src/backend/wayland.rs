// SPDX-License-Identifier: GPL-3.0-only

use std::collections::HashMap;

use anyhow::Context as _;
use cctk::screencopy::{CaptureSource, ScreencopyState};
use cctk::sctk::output::{OutputHandler, OutputState};
use cctk::sctk::reexports::calloop::{self, LoopHandle};
use cctk::sctk::reexports::calloop_wayland_source::WaylandSource;
use cctk::sctk::registry::{ProvidesRegistryState, RegistryState};
use cctk::sctk::seat::{Capability, SeatHandler, SeatState};
use cctk::sctk::shm::{Shm, ShmHandler};
use cctk::sctk::{self};
use cctk::toplevel_info::{ToplevelInfoHandler, ToplevelInfoState};
use cctk::toplevel_management::{ToplevelManagerHandler, ToplevelManagerState};
use cctk::wayland_client::globals::registry_queue_init;
use cctk::wayland_client::protocol::wl_output::WlOutput;
use cctk::wayland_client::protocol::wl_seat::WlSeat;
use cctk::wayland_client::{Connection, Proxy, QueueHandle, WEnum};
use cctk::workspace::{WorkspaceHandler, WorkspaceState};
use cosmic_protocols::toplevel_management::v1::client::zcosmic_toplevel_manager_v1;
use cosmic_protocols::workspace::v2::client::zcosmic_workspace_handle_v2;
use futures::channel::mpsc;

use super::capture::Capture;
use super::{
    CaptureFilter, Event, ExtForeignToplevelHandleV1, ExtWorkspaceHandleV1, Request, Requests,
    ToplevelInfo,
};

pub struct AppData {
    pub(super) exit: bool,
    events: mpsc::UnboundedSender<Event>,
    pub(super) conn: Connection,
    pub(super) queue_handle: QueueHandle<Self>,
    pub(super) loop_handle: LoopHandle<'static, Self>,
    output_state: OutputState,
    /// Names are kept, as a removed output no longer has its information.
    output_names: HashMap<WlOutput, String>,
    workspace_state: WorkspaceState,
    toplevel_info_state: ToplevelInfoState,
    toplevel_manager_state: Option<ToplevelManagerState>,
    pub(super) screencopy_state: ScreencopyState,
    registry_state: RegistryState,
    seat_state: SeatState,
    pub(super) shm_state: Shm,
    pub(super) filter: CaptureFilter,
    pub(super) captures: HashMap<CaptureSource, Capture>,
}

/// Starts following the compositor.
pub fn connect() -> anyhow::Result<(Requests, mpsc::UnboundedReceiver<Event>)> {
    let conn = Connection::connect_to_env()?;
    let (events, receiver) = mpsc::unbounded();
    let (requests, channel) = calloop::channel::channel();
    std::thread::spawn(move || {
        if let Err(error) = run(conn, events, channel) {
            log::error!("the connection to the compositor stopped: {error:#}");
        }
    });
    Ok((Requests(requests), receiver))
}

fn run(
    conn: Connection,
    events: mpsc::UnboundedSender<Event>,
    requests: calloop::channel::Channel<Request>,
) -> anyhow::Result<()> {
    let (globals, event_queue) = registry_queue_init(&conn)?;
    let mut event_loop = calloop::EventLoop::<AppData>::try_new()?;
    let qh = event_queue.handle();
    WaylandSource::new(conn.clone(), event_queue)
        .insert(event_loop.handle())
        .map_err(|error| error.error)?;
    event_loop
        .handle()
        .insert_source(requests, |event, (), state| match event {
            calloop::channel::Event::Msg(request) => state.handle(request),
            calloop::channel::Event::Closed => state.exit = true,
        })
        .map_err(|error| error.error)?;

    let registry_state = RegistryState::new(&globals);
    let mut state = AppData {
        exit: false,
        events,
        loop_handle: event_loop.handle(),
        output_state: OutputState::new(&globals, &qh),
        output_names: HashMap::new(),
        // Bound before the windows, which refer to workspaces.
        workspace_state: WorkspaceState::new(&registry_state, &qh),
        toplevel_info_state: ToplevelInfoState::try_new(&registry_state, &qh)
            .context("the compositor does not list windows")?,
        toplevel_manager_state: ToplevelManagerState::try_new(&registry_state, &qh),
        screencopy_state: ScreencopyState::new(&globals, &qh),
        seat_state: SeatState::new(&globals, &qh),
        shm_state: Shm::bind(&globals, &qh)?,
        registry_state,
        filter: CaptureFilter::default(),
        captures: HashMap::new(),
        conn,
        queue_handle: qh,
    };
    while !state.exit {
        event_loop.dispatch(None, &mut state)?;
    }
    Ok(())
}

impl AppData {
    pub(super) fn emit(&mut self, event: Event) {
        if self.events.unbounded_send(event).is_err() {
            self.exit = true;
        }
    }

    fn names<'a>(&self, outputs: impl IntoIterator<Item = &'a WlOutput>) -> Vec<String> {
        outputs
            .into_iter()
            .filter_map(|output| self.output_names.get(output).cloned())
            .collect()
    }

    pub(super) fn wanted(&self, source: &CaptureSource) -> bool {
        match source {
            CaptureSource::Toplevel(toplevel) => {
                self.toplevel_info_state.info(toplevel).is_some_and(|info| {
                    info.workspace
                        .iter()
                        .any(|w| self.filter.workspaces.contains(w))
                })
            }
            CaptureSource::Workspace(workspace) => self
                .workspace_state
                .workspace_groups()
                .find(|group| group.workspaces.contains(workspace))
                .is_some_and(|group| {
                    self.names(&group.outputs)
                        .iter()
                        .any(|name| self.filter.outputs.contains(name))
                }),
            CaptureSource::Output(_) => false,
        }
    }

    fn handle(&mut self, request: Request) {
        match request {
            Request::Capture(filter) => {
                self.filter = filter;
                self.update_captures();
            }
            Request::ActivateToplevel(handle) => {
                if let Some((manager, window)) = self.manage(&handle)
                    && let Some(seat) = self.seat_state.seats().next()
                {
                    manager.activate(&window, &seat);
                }
            }
            Request::CloseToplevel(handle) => {
                if let Some((manager, window)) = self.manage(&handle) {
                    manager.close(&window);
                }
            }
            Request::MoveToplevel(handle, workspace, output) => {
                let output = self
                    .output_names
                    .iter()
                    .find_map(|(object, name)| (*name == output).then_some(object));
                if let Some((manager, window)) = self.manage(&handle)
                    && let Some(output) = output
                    && manager.version() >= 2
                {
                    manager.move_to_ext_workspace(&window, &workspace, output);
                }
            }
            Request::MoveWorkspaceBefore(workspace, other) => {
                self.with_workspace(&workspace, |cosmic| {
                    if cosmic.version() >= zcosmic_workspace_handle_v2::REQ_MOVE_BEFORE_SINCE {
                        cosmic.move_before(&other, 0);
                    }
                });
            }
            Request::ActivateWorkspace(workspace) => {
                if let Ok(manager) = self.workspace_state.workspace_manager().get() {
                    workspace.activate();
                    manager.commit();
                }
            }
            Request::SetWorkspacePinned(workspace, pinned) => {
                self.with_workspace(&workspace, |cosmic| {
                    if cosmic.version() >= zcosmic_workspace_handle_v2::REQ_PIN_SINCE {
                        if pinned {
                            cosmic.pin();
                        } else {
                            cosmic.unpin();
                        }
                    }
                });
            }
        }
    }

    fn manage(
        &self,
        handle: &ExtForeignToplevelHandleV1,
    ) -> Option<(
        &cosmic_protocols::toplevel_management::v1::client::zcosmic_toplevel_manager_v1::ZcosmicToplevelManagerV1,
        cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_handle_v1::ZcosmicToplevelHandleV1,
    )>{
        let window = self
            .toplevel_info_state
            .info(handle)?
            .cosmic_toplevel
            .clone()?;
        Some((&self.toplevel_manager_state.as_ref()?.manager, window))
    }

    fn with_workspace(
        &mut self,
        workspace: &ExtWorkspaceHandleV1,
        change: impl FnOnce(&zcosmic_workspace_handle_v2::ZcosmicWorkspaceHandleV2),
    ) {
        if let Ok(manager) = self.workspace_state.workspace_manager().get()
            && let Some(cosmic) = self
                .workspace_state
                .workspaces()
                .find(|w| w.handle == *workspace)
                .and_then(|w| w.cosmic_handle.as_ref())
        {
            change(cosmic);
            manager.commit();
        }
    }

    fn window(&mut self, handle: &ExtForeignToplevelHandleV1, new: bool) {
        let Some(info) = self.toplevel_info_state.info(handle) else {
            return;
        };
        let info: Box<ToplevelInfo> = Box::new(info.clone());
        let outputs = self.names(&info.output);
        self.emit(if new {
            Event::NewToplevel(info, outputs)
        } else {
            Event::Toplevel(info, outputs)
        });
    }

    fn output(&mut self, output: &WlOutput) {
        if let Some(info) = self.output_state.info(output)
            && let Some(name) = info.name
            && let Some(size) = info.logical_size
        {
            self.output_names.insert(output.clone(), name.clone());
            self.emit(Event::Output { name, size });
        }
    }
}

impl ToplevelInfoHandler for AppData {
    fn toplevel_info_state(&mut self) -> &mut ToplevelInfoState {
        &mut self.toplevel_info_state
    }

    fn new_toplevel(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        handle: &ExtForeignToplevelHandleV1,
    ) {
        self.window(handle, true);
        self.add_capture(CaptureSource::Toplevel(handle.clone()));
    }

    fn update_toplevel(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        handle: &ExtForeignToplevelHandleV1,
    ) {
        self.window(handle, false);
        self.update_captures();
    }

    fn toplevel_closed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        handle: &ExtForeignToplevelHandleV1,
    ) {
        self.captures
            .remove(&CaptureSource::Toplevel(handle.clone()));
        self.emit(Event::Closed(handle.clone()));
    }
}

impl ToplevelManagerHandler for AppData {
    fn toplevel_manager_state(&mut self) -> &mut ToplevelManagerState {
        // Only called for events of the manager, which then exists.
        self.toplevel_manager_state
            .as_mut()
            .expect("toplevel manager")
    }

    fn capabilities(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: Vec<WEnum<zcosmic_toplevel_manager_v1::ZcosmicToplelevelManagementCapabilitiesV1>>,
    ) {
    }
}

impl WorkspaceHandler for AppData {
    fn workspace_state(&mut self) -> &mut WorkspaceState {
        &mut self.workspace_state
    }

    fn done(&mut self) {
        let mut workspaces = Vec::new();
        for group in self.workspace_state.workspace_groups() {
            let outputs = self.names(&group.outputs);
            for handle in &group.workspaces {
                if let Some(workspace) = self.workspace_state.workspace_info(handle) {
                    workspaces.push((outputs.clone(), workspace.clone()));
                }
            }
        }
        // Forget the pictures of workspaces which are gone.
        self.captures.retain(|source, _| match source {
            CaptureSource::Workspace(handle) => workspaces.iter().any(|(_, w)| w.handle == *handle),
            _ => true,
        });
        let handles: Vec<_> = workspaces.iter().map(|(_, w)| w.handle.clone()).collect();
        self.emit(Event::Workspaces(workspaces));
        for handle in handles {
            self.add_capture(CaptureSource::Workspace(handle));
        }
        self.update_captures();
    }
}

impl OutputHandler for AppData {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
        self.output(&output);
    }

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
        self.output(&output);
    }

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
        if let Some(name) = self.output_names.remove(&output) {
            self.emit(Event::OutputRemoved(name));
        }
    }
}

impl SeatHandler for AppData {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}

    fn new_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat, _: Capability) {}

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: WlSeat,
        _: Capability,
    ) {
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}
}

impl ShmHandler for AppData {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm_state
    }
}

impl ProvidesRegistryState for AppData {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    sctk::registry_handlers!(OutputState, SeatState);
}

sctk::delegate_output!(AppData);
sctk::delegate_seat!(AppData);
sctk::delegate_shm!(AppData);
sctk::delegate_registry!(AppData);
cctk::delegate_toplevel_info!(AppData);
cctk::delegate_toplevel_manager!(AppData);
cctk::delegate_workspace!(AppData);
