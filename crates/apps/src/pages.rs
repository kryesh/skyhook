//! A product's pages of a workspace's saved sessions, printed whole.
use crate::args::{ProductArgs, SourceArgs};
use crate::tether::{self, Mode};
use skyhook::display::Sessions;
use skyhook::launch::request::ExecutionRequest;
use skyhook::launch::{Approvals, startup::Startup};
use skyhook::product::Product;
use skyhook_display::identity::SessionId;
use skyhook_display::product::page::{Disclosed, Page};
use skyhook_display::{Inspect, Survey};
use std::io::Write;
use std::path::PathBuf;

pub enum Shown {
    /// The product's page of them all.
    Survey,
    /// One of them as the product's view `view` of it shows it.
    Inspect { session: SessionId, view: usize },
}

type Error = Box<dyn std::error::Error>;

/// Print `shown` whole, of the sessions `product` keeps in `workspace`, configured with
/// `options` from the configuration files a session there is; tethered, of those the
/// server keeps of a terminal serving `workspace`.
pub async fn print<P: Product<Launch: Default + Sync> + Clone>(
    product: &P,
    options: impl ProductArgs<P::Launch>,
    workspace: PathBuf,
    shown: Shown,
    mode: &Mode,
    output: &mut impl Write,
) -> Result<(), Error> {
    let profile = product.profile();
    let page = match mode {
        Mode::Tethered(tethering) => {
            let schema = product.schema();
            let through = tether::through(tethering, &profile, schema, &workspace, async |at| {
                read(at, &profile, shown).await
            });
            through.await?
        }
        Mode::Local => {
            let config = SourceArgs {
                workspace,
                config: None,
            };
            let request = ExecutionRequest { resume: None };
            let configured = crate::config::configure(product, options, &config, &request);
            // What the configuration warns of concerns the sessions it runs; this opens none.
            let (host, workspace, _warnings) = configured.await?;
            let hosting = crate::workspace::hosting(workspace, crate::shims::catalog()?).await?;
            let startup = Startup {
                host,
                remembered: (None, None),
                approvals: Approvals::Mode,
            };
            let sessions = Sessions::own(std::sync::Arc::new(product.clone()), startup, hosting);
            read(&sessions, &profile, shown).await?
        }
    };
    let mut text = String::new();
    crate::text::page(&page, &mut text);
    Ok(output.write_all(text.as_bytes())?)
}

async fn read(
    sessions: &Sessions,
    profile: &skyhook_display::product::Profile,
    shown: Shown,
) -> Result<Page, Error> {
    let open = Disclosed::whole();
    Ok(match shown {
        Shown::Survey => {
            let product = profile.host.clone();
            sessions.call(Survey { product, open }).await?
        }
        Shown::Inspect { session, view } => {
            let inspect = Inspect {
                session,
                view,
                open,
            };
            sessions.call(inspect).await?
        }
    })
}
