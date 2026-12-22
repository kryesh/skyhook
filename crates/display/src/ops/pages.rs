//! The pages a product shows of its sessions: an open session's views, and its saved
//! sessions read without opening them.
use crate::Refusal;
use crate::identity::{HostName, SessionId};
use crate::product::page::{Disclosed, Page};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// A view's page as its product last supplied it, or why the product could not: what a
/// subscription to the page holds first, and is pushed again each time it is another.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Supplied {
    Page(Arc<Page>),
    Failed(Refusal),
}

/// `product`'s page of its sessions among the saved sessions, with records and detail
/// supplied for what `open` shows, read without opening any.
#[derive(Serialize, Deserialize)]
pub struct Survey {
    pub product: HostName,
    pub open: Disclosed,
}

/// The report its product makes of the saved session `session`, read without opening it: a
/// JSON document of the product's own, which its front end reads and renders.
#[derive(Serialize, Deserialize)]
pub struct Report {
    pub session: SessionId,
}
