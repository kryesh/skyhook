//! Accounts that an OIDC provider signs in to: each made for one identity there the
//! first time it signs in, and signed in to by that identity from then on.

use chrono::Utc;
use skyhook::db::{Db, DbResult, corrupt, params};

use super::{
    Account, AccountId, AccountName, Accounts, Error, Made, Nickname, Role, Told, sign_in::record,
};
use crate::token::Token;

/// Whom a provider vouched for: the provider's issuer and the subject it knows them by,
/// which together name them for good, whatever else of theirs changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub(crate) issuer: String,
    pub(crate) subject: String,
}

#[derive(Clone, Debug)]
pub(crate) struct Claimed {
    /// The name an account made for them is given, if the claims make one.
    pub(crate) name: Option<AccountName>,
    pub(crate) nickname: Option<Nickname>,
    /// Their role, where the deployment has a claim decide it.
    pub(crate) role: Option<Role>,
}

enum Done {
    Created,
    Returned,
    /// The claims made the account a user, but it is the last admin and stays one.
    KeptLastAdmin,
    Became,
}

impl Account {
    fn with_id(db: &Db, id: AccountId) -> DbResult<Self> {
        let account = Self::by_id(db, id)?;
        account.ok_or_else(|| corrupt(format!("account {} is gone mid-transaction", id.0)))
    }
}

impl Accounts {
    /// Sign `identity` in to its account, creating the account the first time, with
    /// what `claimed` says of it. A new account takes the claimed name, and none is
    /// made when another account has that name: names are never shared, and nothing is
    /// joined to an account by its name.
    pub(crate) async fn sign_in_as(
        &self,
        identity: Identity,
        claimed: Claimed,
    ) -> Result<(Token, Account), Error> {
        let token = Token::generate();
        let (hash, online, notices) = (token.hash(), self.online.clone(), self.notices.clone());
        // The identity is found or made, and signed in, in one turn at the store: no
        // second sign-in of it makes a second account, and no account of its name made
        // meanwhile is signed in to.
        let write = move |db: &Db| {
            let sql = "SELECT account FROM oidc_identity WHERE issuer = ?1 AND subject = ?2";
            let found = db.query_row(sql, params![&identity.issuer, &identity.subject], |row| {
                Ok(AccountId(row.get(0)?))
            })?;
            // Read for the subscriptions that hold the account alone, where any does.
            let was = match found {
                Some(id) if notices.following_account(id) => Some(Account::with_id(db, id)?),
                _ => None,
            };
            let (id, mut done) = match found {
                Some(id) => (id, Done::Returned),
                None => {
                    let name = claimed.name.ok_or(Error::Unnamed)?;
                    let role = claimed.role.unwrap_or(Role::User);
                    let created = Account::insert(db, name, role, Made::Oidc(identity));
                    let id = (created.map(|account| account.id)).map_err(|error| match error {
                        Error::AccountTaken(name) => Error::NameOwned(name),
                        error => error,
                    })?;
                    (id, Done::Created)
                }
            };
            let sql = "UPDATE account SET nickname = ?2 WHERE id = ?1";
            db.execute(sql, params![id.0, claimed.nickname.map(String::from)])?;
            let mut account = Account::with_id(db, id)?;
            if let Some(role) = claimed.role
                && role != account.role
            {
                done = match account.clone().with_role(db, role) {
                    Ok(changed) => {
                        account = changed;
                        Done::Became
                    }
                    Err(Error::LastAdmin(_)) => Done::KeptLastAdmin,
                    Err(error) => return Err(error),
                };
            }
            record(db, &online, id, hash, Utc::now())?;
            let record = match (&done, was) {
                (Done::Created, _) => account.since(None),
                (_, was) => was.and_then(|was| account.since(Some(&was))),
            };
            let role = matches!(done, Done::Became).then_some(id);
            Ok(((account, done), Told { record, role }))
        };
        let (account, done) = self.write(write).await?;
        let (name, role) = (&account.name, account.role.as_str());
        match done {
            Done::Created => tracing::info!(account = %name, role, "created an account by OIDC"),
            Done::Returned => {}
            Done::Became => tracing::info!(account = %name, role, "took the role OIDC claims"),
            Done::KeptLastAdmin => {
                tracing::warn!(account = %name, "kept the last admin, whom OIDC claims a user");
            }
        }
        tracing::info!(account = %name, "signed in by OIDC");
        Ok((token, account))
    }
}
