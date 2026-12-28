//! A layer's instruction text, the server's counterpart of a user's `AGENTS.md` on the
//! command line.

use serde::Serialize;
use skyhook::{
    agent::HostInstructions,
    db::{Cells, Db, params},
};
use skyhook_base::limits::MAX_TEXT_BYTES;

use super::Error;
use crate::layer::Layers;
use crate::{
    account::{Account, AccountId, AccountName, Leave},
    layer::Layer,
    notices::Notices,
};
use skyhook_display::config::effective::ConfigurationDelta;
use std::sync::Arc;

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Instruction {
    layer: Layer,
    body: String,
}

impl Layers {
    pub(crate) async fn instructions(
        &self,
        layer: Layer,
        account: AccountId,
    ) -> Result<String, Error> {
        let read = move |db: &Db| instruction_text(db, account.owning(layer));
        let read = self.system.read(read).await?;
        read.ok_or(Error::NoInstructions)
    }

    async fn texts(&self, account: AccountId) -> Result<[Option<String>; 2], Error> {
        let read = move |db: &Db| {
            Ok([
                instruction_text(db, None)?,
                instruction_text(db, Some(account))?,
            ])
        };
        self.system.read(read).await
    }

    /// `account`'s effective instruction texts, in order: the system's, then the
    /// account's unless it says the same, as its sessions are given them.
    pub(crate) async fn effective_instructions(
        &self,
        account: AccountId,
    ) -> Result<Vec<Instruction>, Error> {
        let [system, user] = self.texts(account).await?;
        let user = user.filter(|user| system.as_ref() != Some(user));
        let given = [(Layer::System, system), (Layer::User, user)].into_iter();
        let given = given.filter_map(|(layer, body)| Some(Instruction { layer, body: body? }));
        Ok(given.collect())
    }

    /// The instructions `account`'s sessions are given: the system's text, then the
    /// account's.
    pub(crate) async fn host_instructions(
        &self,
        account: AccountId,
    ) -> Result<HostInstructions, Error> {
        let [system, user] = self.texts(account).await?;
        Ok(HostInstructions::written(system, user))
    }

    /// Give `layer` the instruction text `text`, or none, and push that to each
    /// subscription to the shared configuration of the accounts that read it once that
    /// has committed: the layer's own account's, or every account's for the system's.
    pub(crate) async fn change_instructions(
        &self,
        leave: Leave,
        layer: Layer,
        text: Option<String>,
        notices: &Arc<Notices>,
    ) -> Result<(), Error> {
        if let Some(body) = &text
            && body.len() as u64 > MAX_TEXT_BYTES
        {
            return Err(Error::LongInstructions);
        }
        let write = move |account: &Account, db: &Db| {
            let (named, owner) = (
                if text.is_some() { "put" } else { "delete" },
                account.id.owning(layer),
            );
            match &text {
                Some(body) => db.execute(
                    "INSERT INTO instruction (account, body) VALUES (?1, ?2) \
                     ON CONFLICT (ifnull(account, 0)) DO UPDATE SET body = excluded.body",
                    params![owner, body],
                )?,
                None => {
                    let sql = "DELETE FROM instruction WHERE account IS ?1";
                    match db.execute(sql, params![owner])? {
                        0 => return Err(Error::NoInstructions),
                        deleted => deleted,
                    }
                }
            };
            let name = account.name.as_str();
            tracing::info!(account = name, %layer, change = named, "changed the instruction text");
            Ok((owner, text, account.name.clone()))
        };
        let notices = notices.clone();
        let told = move |(owner, body, name): (Option<AccountId>, Option<String>, AccountName)| {
            let delta = |account| ConfigurationDelta::Instructions {
                layer,
                account,
                body: body.clone(),
            };
            notices.push_shared(owner, delta(None));
            // Every admin reads an account's own text too.
            if let Some(owner) = owner {
                notices.push_admins(owner, delta(Some(name)));
            }
        };
        self.turn_told(leave, write, told).await
    }
}

/// Every account's instruction text but `except`'s, by the account's name, in the order of
/// their names: one keyed read.
pub(crate) fn other_instruction_texts(
    db: &Db,
    except: AccountId,
) -> skyhook::db::DbResult<Vec<(AccountName, String)>> {
    let sql = "SELECT a.name, i.body FROM instruction i JOIN account a ON a.id = i.account \
               WHERE i.account IS NOT ?1 ORDER BY a.name";
    db.query(sql, params![except.0], |row| {
        let mut cells = Cells::of(row);
        Ok((crate::account::stored_name(cells.text()?)?, cells.read()?))
    })
}

/// The instruction text of `owner`'s layer, the system's where it names none.
pub(crate) fn instruction_text(
    db: &Db,
    owner: Option<AccountId>,
) -> skyhook::db::DbResult<Option<String>> {
    let sql = "SELECT body FROM instruction WHERE account IS ?1";
    db.select_one(sql, params![owner])
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::tests::fixture;

    /// An account's effective instruction text is the system's and then the account's,
    /// once if the two say the same, as the command line gives a user's `AGENTS.md` and
    /// then a workspace's.
    #[tokio::test]
    async fn the_accounts_instruction_text_follows_the_systems_unless_it_says_the_same() {
        let (_data, server, root, alice) = fixture().await;
        let change = async |caller: &crate::account::Caller, layer: Layer, change| {
            let leave = caller.leave_in(layer).unwrap();
            server
                .layers
                .change_instructions(leave, layer, change, &server.links.notices)
                .await
        };
        let given = async || {
            let given = server.layers.effective_instructions(alice.account.id).await;
            serde_json::to_value(given.unwrap()).unwrap()
        };
        let put = |body: &str| Some(body.to_owned());
        change(&alice, Layer::User, put("own rules")).await.unwrap();
        assert_eq!(
            given().await,
            json!([{"layer": "user", "body": "own rules"}])
        );
        change(&root, Layer::System, put("shared rules"))
            .await
            .unwrap();
        assert_eq!(
            given().await,
            json!([
                {"layer": "system", "body": "shared rules"},
                {"layer": "user", "body": "own rules"},
            ])
        );
        change(&alice, Layer::User, put("shared rules"))
            .await
            .unwrap();
        assert_eq!(
            given().await,
            json!([{"layer": "system", "body": "shared rules"}])
        );
        change(&alice, Layer::User, None).await.unwrap();
        let cleared = change(&alice, Layer::User, None).await;
        assert!(matches!(cleared, Err(Error::NoInstructions)), "{cleared:?}");
    }
}
