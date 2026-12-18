//! Attaching: the command line as a client of the server a daemon of its user's serves on
//! this computer, by the daemon's own key, where its configuration names no server and no
//! providers. It holds one display connection and roots nothing: the sessions it opens
//! are the daemon's machine's, in the command line's directory, and run on as it leaves.

use futures_util::{FutureExt as _, future::BoxFuture};
use skyhook_display::{remote, wire::TerminalHello};
use skyhook_link::{
    WebSocket,
    attach::{Running, Unusable},
};

use crate::tether::{Key, Rooting, TetherError, speaks, unadmitted, welcomed};

/// The daemon whose server a command line attaches to.
pub struct Attaching {
    pub(crate) daemon: Running,
}

impl Attaching {
    /// The command line's display connection opened with `hello`, attached
    /// through the daemon's key: all the server serves it, whether or not it offers
    /// sessions of the product; where those it opens are rooted; and what completes
    /// once it is lost, with why the server ended it where it said.
    pub(crate) async fn display(
        &self,
        hello: TerminalHello,
    ) -> Result<(remote::Sessions, Rooting, BoxFuture<'static, String>), TetherError> {
        let identity = self.daemon.identity().await?;
        let display = hello.display;
        let name = skyhook_worker::target::computer_name();
        let product = (hello.product.to_string(), display);
        let dial = WebSocket::default();
        let attached = self.daemon.attach(&identity, &name, product, &dial);
        let attached = attached.await;
        let (messages, machine) =
            attached.map_err(|error| unadmitted(error, Key::Machine, speaks(display)))?;
        let (remote, told, work) = welcomed(messages, hello).await?;
        let rooting = Rooting::told(told.roots, machine);
        let lost = tokio::spawn(work).map(|departed| {
            let departed = departed.ok().flatten();
            let departed = departed.unwrap_or(skyhook_display::Refusal::Disconnected);
            departed.to_string()
        });
        Ok((remote, rooting, lost.boxed()))
    }
}

/// The daemons `found`, more than one, as the command line tells it found them.
pub(crate) fn several(found: &[Result<Running, Unusable>]) -> String {
    let told: Vec<_> = (found.iter())
        .map(|found| match found {
            Ok(daemon) => format!("{} serving {}", daemon.file.display(), daemon.server),
            Err(unusable) => format!(
                "one whose file {} cannot be used",
                unusable.path().display()
            ),
        })
        .collect();
    match told.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => String::new(),
    }
}
