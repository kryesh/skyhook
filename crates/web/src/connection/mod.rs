//! Open the display connection once signed in. After a loss, check the sign-in
//! again as soon as possible and reconnect as soon as the server answers.

mod socket;

pub use socket::Page;

use skyhook_display::Refusal;
use skyhook_display::accounts::AccountRecord;
use skyhook_display::remote::{ConnectError, Sessions};
use skyhook_display::wire::{BrowserHello, Build, ServedPage};

use crate::{api, page};

/// Why the page holds no connection any more.
pub enum Ended {
    SignedOut,
    Changed(AccountRecord),
    OutOfDate,
}

/// Hold a connection for `page`, telling `link` the sessions it reaches while it
/// stands and none while it is being opened again, until it ends for good.
pub async fn hold(
    page: Page,
    account: AccountRecord,
    refresh: impl Fn(AccountRecord),
    link: impl Fn(Option<Sessions>),
) -> Ended {
    let build = page::build();
    let mut pause = page::Pause::new();
    loop {
        match open(page, build).await {
            Ok((sessions, work)) => {
                page::speaks_servers_build();
                pause.reset();
                link(Some(sessions));
                let departed = work.await;
                link(None);
                if departed == Some(Refusal::SignedOut) {
                    return Ended::SignedOut;
                }
            }
            Err(Unopened::Mismatch) => return Ended::OutOfDate,
            Err(Unopened::Lost) => pause.wait().await,
        }
        // Failed WebSocket handshakes can make the browser throttle this endpoint
        // even across a reload. Retry over HTTP while the server is down instead.
        loop {
            page.wait().await;
            match api::account().await {
                Ok(current) => {
                    if !crate::accounts::same_account(&account, &current) {
                        return Ended::Changed(current);
                    }
                    refresh(current);
                    break;
                }
                Err(api::Failure::Refused(refusal)) if refusal.error == api::Kind::SignedOut => {
                    return Ended::SignedOut;
                }
                Err(_) => pause.wait().await,
            }
        }
    }
}

enum Unopened {
    /// The server speaks another display protocol, or serves another build.
    Mismatch,
    Lost,
}

/// A connection for `page`: one welcomed by a server of another build is let go.
async fn open(
    page: Page,
    build: Build,
) -> Result<(Sessions, impl Future<Output = Option<Refusal>>), Unopened> {
    let (incoming, outgoing) = socket::open(page, &page::display())
        .await
        .ok_or(Unopened::Lost)?;
    let connected = Sessions::connect(incoming, outgoing, BrowserHello::SPOKEN).await;
    match connected {
        Ok((sessions, ServedPage { build: served }, work)) if served == build => {
            Ok((sessions, work))
        }
        Ok(_) | Err(ConnectError::Mismatch { .. }) => Err(Unopened::Mismatch),
        Err(ConnectError::Lost | ConnectError::Violation(_) | ConnectError::Refused(_)) => {
            Err(Unopened::Lost)
        }
    }
}
