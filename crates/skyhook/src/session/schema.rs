//! What a session's database holds: the journal's tables, and a product's beside them.
//! Every session is created from the image of this build's journal schema, a product's
//! tables created over it.

use std::num::NonZeroU16;

use super::db::{self, Identity};
use crate::db::{Db, DbResult, Place, Seeding};
use skyhook_display::identity::HostName;

/// One product's sessions: the tables each holds, and the identity its header carries.
/// A session opens only with the schema it was created with.
#[derive(Clone, Copy, Debug)]
pub struct Schema(Tables);

#[derive(Clone, Copy, Debug)]
enum Tables {
    Journal,
    /// A product's tables beside the journal's. They are mutable, unlike the journal's.
    Product {
        image: ProductImage,
        /// Fills the tables' dictionaries in a new session, and checks them on an open.
        seed: fn(&Db, Seeding) -> DbResult<()>,
    },
}

/// A product's tables over the journal's schema, at a revision of their own: any change
/// to the tables is a new one.
#[derive(Clone, Copy, Debug)]
pub struct ProductImage {
    ddl: &'static str,
    revision: NonZeroU16,
}

impl ProductImage {
    /// Tables `ddl` creates over the journal's schema as each session is created, at
    /// `revision`.
    pub const fn layered(ddl: &'static str, revision: NonZeroU16) -> Self {
        Self { ddl, revision }
    }
}

impl Schema {
    /// The journal's tables alone.
    pub const JOURNAL: Self = Self(Tables::Journal);

    /// A product's tables from `image`, with the dictionaries `seed` fills and checks.
    pub const fn extended(image: ProductImage, seed: fn(&Db, Seeding) -> DbResult<()>) -> Self {
        Self(Tables::Product { image, seed })
    }

    /// The number its sessions carry: the journal's format, and a product's revision in
    /// the bits above it, so a change to either is a new number.
    pub fn version(&self) -> u32 {
        let revision = match self.0 {
            Tables::Journal => 0,
            Tables::Product { image, .. } => u32::from(image.revision.get()),
        };
        db::journal_format() | revision << 16
    }

    /// What this build speaks for `product`, whose sessions are of this schema.
    pub fn versions(&self, product: HostName) -> skyhook_display::wire::Versions {
        skyhook_display::wire::Versions {
            display: skyhook_display::wire::VERSION,
            product,
            sessions: self.version(),
        }
    }

    pub(super) fn identity(&self) -> Identity {
        Identity::session(self.version())
    }

    /// Whether a product's tables are part of it.
    pub(super) fn has_product_tables(&self) -> bool {
        matches!(self.0, Tables::Product { .. })
    }

    /// A new session database at `place`.
    pub(super) fn create(&self, place: Place<'_>) -> DbResult<Db> {
        db::create(place, self.identity(), |db| match self.0 {
            Tables::Journal => Ok(()),
            Tables::Product { image, seed } => {
                db.batch(image.ddl)?;
                seed(db, Seeding::Fill)
            }
        })
    }

    pub(super) fn check(&self, db: &Db) -> DbResult<()> {
        match self.0 {
            Tables::Journal => Ok(()),
            Tables::Product { seed, .. } => seed(db, Seeding::Check),
        }
    }
}
