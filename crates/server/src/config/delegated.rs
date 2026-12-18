//! The delegation a product that makes one of its own makes for each reader of its
//! settings: served with what the reader reads of them, and pushed as a change of the
//! shared configuration or of the settings makes it another.

use skyhook::db::{Db, DbResult};
use skyhook::product::{Hosted, Products};
use skyhook_base::decode::{Decode, Reach};
use skyhook_display::config::effective::{ConfigurationDelta, Delegated};
use skyhook_display::identity::HostName;
use skyhook_display::tool::policy::HostCapabilityDeclaration;

use super::document::{Layout, Named, Reading, Shared, admit};
use super::{Pushes, Reader, both, shared};
use crate::account::AccountId;
use crate::notices::Notices;

/// The delegation `hosted` makes for `account`'s sessions, of the shared configuration
/// and of its settings `product` as the account's rows over the system's make them,
/// read as a launch reads them: none where it declares none, or either does not decode.
pub(super) fn delegated(
    db: &Db,
    declared: &[HostCapabilityDeclaration],
    (product, hosted): (&HostName, &dyn Hosted),
    account: AccountId,
) -> DbResult<Option<Delegated>> {
    if hosted.profile().delegation.is_none() {
        return Ok(None);
    }
    let (system, user) = both(db, account, None)?;
    let owned = crate::link::owned_machines(db, account)?;
    let shape = Shared::describe(Reach::Document);
    let reading = Reading::owning(&owned, &shape);
    let Ok(shared) = shared(declared, &system, Some(&user), Some(reading)) else {
        return Ok(None);
    };
    let (system, user) = both(db, account, Some(product))?;
    let settings = admit(&Layout::settings(hosted), &system, Some(&user), None, Ok);
    Ok((settings.ok()).and_then(|settings| hosted.delegation(&settings, &shared.config)))
}

/// What each follower of the settings of each product whose delegation a turn may alter
/// read of that delegation as the turn began, by product, account and reader. It holds
/// nothing where nobody follows.
#[derive(Default)]
pub(super) struct Delegations(Vec<(HostName, Followers)>);

/// What each follower, by account and reader, read of a product's delegation.
type Followers = Vec<((AccountId, Reader), Option<Delegated>)>;

/// What the followers of each product's settings are pushed of its delegation.
pub(super) type Pushed = Vec<(Named, Pushes)>;

impl Delegations {
    /// What each follower of `account`'s, or of every account where it names none, reads
    /// of the delegation of each product of `products` that makes one: of `product` alone
    /// where the turn changes its settings, else of every one.
    pub(super) fn before(
        db: &Db,
        (declared, products): (&[HostCapabilityDeclaration], &Products),
        (notices, account): (&Notices, Option<AccountId>),
        product: Option<&HostName>,
    ) -> DbResult<Self> {
        let mut held = Vec::new();
        for host in products
            .hosts()
            .filter(|host| product.is_none_or(|held| held == *host))
        {
            let Ok(hosted) = products.get(host) else {
                continue;
            };
            if hosted.profile().delegation.is_none() {
                continue;
            }
            let followed = notices.configured(&Named::Product(host.clone()), account);
            let mut read = Vec::with_capacity(followed.len());
            for follower in followed {
                let delegated = delegated(db, declared, (host, &**hosted), follower.0)?;
                read.push((follower, delegated));
            }
            held.push((host.clone(), read));
        }
        Ok(Self(held))
    }

    /// What each follower is pushed, by the settings it follows: the delegation, where the
    /// turn made it another.
    pub(super) fn after(
        self,
        db: &Db,
        (declared, products): (&[HostCapabilityDeclaration], &Products),
    ) -> DbResult<Pushed> {
        let mut pushed = Vec::with_capacity(self.0.len());
        for (host, held) in self.0 {
            let Ok(hosted) = products.get(&host) else {
                continue;
            };
            let mut pushes = Vec::with_capacity(held.len());
            for (follower, before) in held {
                let after = delegated(db, declared, (&host, &**hosted), follower.0)?;
                if after != before {
                    pushes.push((follower, vec![ConfigurationDelta::Delegation(after)]));
                }
            }
            pushed.push((Named::Product(host), pushes));
        }
        Ok(pushed)
    }
}
