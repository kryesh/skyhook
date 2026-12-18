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

/// The saved session `session` as the product's view `view` of it shows it, with records
/// and detail supplied for what `open` shows, read without opening it.
#[derive(Serialize, Deserialize)]
pub struct Inspect {
    pub session: SessionId,
    pub view: usize,
    pub open: Disclosed,
}
