//! The pages a product shows of its sessions: an open session's views, and its saved
//! sessions read without opening them.
use crate::Operation;
use crate::identity::{HostName, SessionId};
use crate::product::page::{Disclosed, Page};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The product's view `view` of the session, with records and detail supplied for what
/// `open` shows. A viewer that holds the page at revision `known` is not sent it again.
/// A session's pages are read one at a time, and dropping the call abandons its read.
#[derive(Serialize, Deserialize)]
pub struct Paged {
    pub view: usize,
    pub open: Disclosed,
    pub known: Option<PageRev>,
}

/// Which of a view's pages a viewer was sent: another page of the view takes another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageRev(pub u64);

#[derive(Serialize, Deserialize)]
pub enum PageRead {
    /// The page is the one the viewer holds.
    Unchanged,
    Changed {
        rev: PageRev,
        page: Arc<Page>,
    },
}

impl Operation for Paged {
    type Reply = PageRead;
}

/// `product`'s page of its sessions among the saved sessions, with records and detail
/// supplied for what `open` shows, read without opening any.
#[derive(Serialize, Deserialize)]
pub struct Survey {
    pub product: HostName,
    pub open: Disclosed,
}

impl Operation for Survey {
    type Reply = Page;
}

/// The saved session `session` as the product's view `view` of it shows it, with records
/// and detail supplied for what `open` shows, read without opening it.
#[derive(Serialize, Deserialize)]
pub struct Inspect {
    pub session: SessionId,
    pub view: usize,
    pub open: Disclosed,
}

impl Operation for Inspect {
    type Reply = Page;
}
