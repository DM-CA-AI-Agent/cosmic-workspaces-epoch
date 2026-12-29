// SPDX-License-Identifier: GPL-3.0-only

//! What the compositor says about workspaces and windows, and pictures of both.
//!
//! A thread of its own speaks the COSMIC Wayland protocols over a connection of
//! its own and reports on a channel. Outputs are named rather than passed as
//! protocol objects, as those of this connection mean nothing to GPUI's.

mod capture;
mod wayland;

use std::sync::Arc;

pub use cctk::sctk::reexports::protocols::ext::{
    foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
    workspace::v1::client::ext_workspace_handle_v1::ExtWorkspaceHandleV1,
};
pub use cctk::{toplevel_info::ToplevelInfo, workspace::Workspace};
pub use wayland::connect;

/// What is on screen, and so worth taking pictures of.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CaptureFilter {
    /// Workspaces of these outputs are shown.
    pub outputs: Vec<String>,
    /// Windows of these workspaces are shown.
    pub workspaces: Vec<ExtWorkspaceHandleV1>,
}

/// The stream ends if the connection is lost.
pub enum Event {
    Output {
        name: String,
        /// In logical pixels.
        size: (i32, i32),
    },
    OutputRemoved(String),
    /// Every workspace, with the outputs it is on.
    Workspaces(Vec<(Vec<String>, Workspace)>),
    /// A window was opened.
    NewToplevel(Box<ToplevelInfo>, Vec<String>),
    /// A window changed.
    Toplevel(Box<ToplevelInfo>, Vec<String>),
    Closed(ExtForeignToplevelHandleV1),
    WorkspaceImage(ExtWorkspaceHandleV1, Arc<gpui::RenderImage>),
    ToplevelImage(ExtForeignToplevelHandleV1, Arc<gpui::RenderImage>),
}

#[derive(Debug)]
pub enum Request {
    Capture(CaptureFilter),
    ActivateToplevel(ExtForeignToplevelHandleV1),
    CloseToplevel(ExtForeignToplevelHandleV1),
    /// Move a window to a workspace of the named output.
    MoveToplevel(ExtForeignToplevelHandleV1, ExtWorkspaceHandleV1, String),
    MoveWorkspaceBefore(ExtWorkspaceHandleV1, ExtWorkspaceHandleV1),
    ActivateWorkspace(ExtWorkspaceHandleV1),
    SetWorkspacePinned(ExtWorkspaceHandleV1, bool),
}

#[derive(Clone)]
pub struct Requests(cctk::sctk::reexports::calloop::channel::Sender<Request>);

impl Requests {
    pub fn send(&self, request: Request) {
        if self.0.send(request).is_err() {
            log::error!("the connection to the compositor has stopped");
        }
    }
}
