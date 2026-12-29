// SPDX-License-Identifier: GPL-3.0-only

//! `com.system76.CosmicWorkspaces`, by which the overview is shown and hidden
//! and says when it has been.

use futures::channel::mpsc;
use zbus::object_server::SignalEmitter;

const PATH: &str = "/com/system76/CosmicWorkspaces";

#[derive(Clone, Copy, Debug)]
pub enum Command {
    Show,
    Hide,
}

struct CosmicWorkspaces(mpsc::UnboundedSender<Command>);

#[zbus::interface(name = "com.system76.CosmicWorkspaces")]
impl CosmicWorkspaces {
    fn show(&self) {
        self.0.unbounded_send(Command::Show).ok();
    }

    fn hide(&self) {
        self.0.unbounded_send(Command::Hide).ok();
    }

    #[zbus(signal)]
    async fn shown(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn hidden(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

#[derive(Clone)]
pub struct Signals(SignalEmitter<'static>);

impl Signals {
    pub async fn emit(&self, shown: bool) {
        let result = if shown {
            CosmicWorkspaces::shown(&self.0).await
        } else {
            CosmicWorkspaces::hidden(&self.0).await
        };
        if let Err(error) = result {
            log::warn!("could not say that the overview changed: {error}");
        }
    }
}

pub async fn serve(
    connection: &zbus::Connection,
) -> zbus::Result<(Signals, mpsc::UnboundedReceiver<Command>)> {
    let (sender, receiver) = mpsc::unbounded();
    connection
        .object_server()
        .at(PATH, CosmicWorkspaces(sender))
        .await?;
    Ok((Signals(SignalEmitter::new(connection, PATH)?), receiver))
}
