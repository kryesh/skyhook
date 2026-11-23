//! A layer's instruction text, the server's counterpart of a user's `AGENTS.md` on the
//! command line.

use serde::Serialize;
use skyhook::{
    agent::HostInstructions,
    db::{Db, params},
};
use skyhook_base::limits::MAX_TEXT_BYTES;

use super::Error;
use crate::layer::Layers;
use crate::{
    account::{Account, AccountId, Leave},
    config::Change,
    layer::Layer,
};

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
        let read = move |db: &Db| instructions(db, account.owning(layer));
        let read = self.system.read(read).await?;
        read.ok_or(Error::NoInstructions)
    }

    async fn texts(&self, account: AccountId) -> Result<[Option<String>; 2], Error> {
        let read = move |db: &Db| Ok([instructions(db, None)?, instructions(db, Some(account))?]);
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

    pub(crate) async fn change_instructions(
        &self,
        leave: Leave,
        layer: Layer,
        change: Change,
    ) -> Result<(), Error> {
        if let Change::Put(body) = &change
            && body.len() as u64 > MAX_TEXT_BYTES
        {
            return Err(Error::LongInstructions);
        }
        let write = move |account: &Account, db: &Db| {
            let (named, owner) = (change.name(), account.id.owning(layer));
            match change {
                Change::Put(body) => db.execute(
                    "INSERT INTO instruction (account, body) VALUES (?1, ?2) \
                     ON CONFLICT (ifnull(account, 0)) DO UPDATE SET body = excluded.body",
                    params![owner, body],
                )?,
                Change::Delete => {
                    let sql = "DELETE FROM instruction WHERE account IS ?1";
                    match db.execute(sql, params![owner])? {
                        0 => return Err(Error::NoInstructions),
                        deleted => deleted,
                    }
                }
            };
            let account = account.name.as_str();
            tracing::info!(account, %layer, change = named, "changed the instruction text");
            Ok(())
        };
        self.turn(leave, write).await
    }
}

fn instructions(db: &Db, owner: Option<AccountId>) -> Result<Option<String>, Error> {
    let sql = "SELECT body FROM instruction WHERE account IS ?1";
    Ok(db.query_row(sql, params![owner], |row| Ok(row.get(0)?))?)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::skills::tests::fixture;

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
                .change_instructions(leave, layer, change)
                .await
        };
        let given = async || {
            let given = server.layers.effective_instructions(alice.account.id).await;
            serde_json::to_value(given.unwrap()).unwrap()
        };
        let put = |body: &str| Change::Put(body.to_owned());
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
        change(&alice, Layer::User, Change::Delete).await.unwrap();
        let cleared = change(&alice, Layer::User, Change::Delete).await;
        assert!(matches!(cleared, Err(Error::NoInstructions)), "{cleared:?}");
    }
}
