//! What a product tells of a workspace's saved sessions: its page of them all, printed whole,
//! and its report of one. Neither opens a session or needs a configuration to run one with.
use crate::tether::{self, Mode};
use skyhook::product::{Error, Product};
use skyhook::session::SessionStore;
use skyhook_display::identity::SessionId;
use skyhook_display::product::page::Disclosed;
use skyhook_display::{Report, Survey};
use std::io::Write;
use std::path::Path;

/// Print `product`'s page of the sessions it keeps in `workspace`; tethered, of those the
/// server keeps of a terminal serving it.
pub async fn survey(
    product: &impl Product,
    workspace: &Path,
    mode: &Mode,
    output: &mut impl Write,
) -> Result<(), Error> {
    let (profile, open) = (product.profile(), Disclosed::whole());
    let page = match mode.served() {
        Some(served) => {
            let survey = Survey {
                product: profile.host.clone(),
                open,
            };
            let asked = async |sessions: &skyhook::display::Sessions| {
                Ok::<_, Error>(sessions.call(survey).await?)
            };
            tether::through(served, &profile, workspace, asked).await?
        }
        None => {
            let workspace = crate::workspace::resolve(workspace).await?;
            let sessions = crate::workspace::sessions(&workspace);
            let ids = SessionStore::ids(&sessions).await;
            let ids = ids.map_err(|error| format!("{}: {error}", sessions.display()))?;
            product.survey(&sessions, ids, open).await?
        }
    };
    let mut text = String::new();
    crate::text::page(&page, &mut text);
    Ok(output.write_all(text.as_bytes())?)
}

/// The document `product` makes of the session `session` it keeps in `workspace`, where
/// [`survey`] lists it.
pub async fn report(
    product: &impl Product,
    workspace: &Path,
    session: SessionId,
    mode: &Mode,
) -> Result<String, Error> {
    let Some(served) = mode.served() else {
        let workspace = crate::workspace::resolve(workspace).await?;
        let sessions = crate::workspace::sessions(&workspace);
        return product.report(&sessions, session).await;
    };
    let asked = async |sessions: &skyhook::display::Sessions| {
        Ok::<_, Error>(sessions.call(Report { session }).await?)
    };
    tether::through(served, &product.profile(), workspace, asked).await
}
