//! Enrolment: the tokens that enrol peers, and whom a link's handshake admits.

use chrono::Utc;
use skyhook::db::{Db, DbResult, corrupt, params};
use skyhook_link::{Presented, PublicKey, Purpose, Refusal, Role, Version};

use super::{
    Error, Links, Scope, Watched,
    peer::{self, Admitted, Class, Kept, MachineName, Owner, PeerId, PeerStatus},
};
use crate::{
    account::{Account, AccountId, AccountName, Denied, Leave},
    token::Token,
};

pub(crate) enum Enrols {
    /// The system's machines: the system's one token.
    System,
    /// An account's clients and its own machines: the account's one token.
    Account(Whose),
}

pub(crate) enum Whose {
    Own,
    Named(AccountName),
}

impl Links {
    /// A new token that enrols `enrols`, in place of the one before it, which enrols
    /// nothing from now on. Peers enrolled already stay so.
    pub(crate) async fn rotate(&self, leave: Leave, enrols: Enrols) -> Result<Token, Error> {
        match enrols {
            Enrols::System => {
                let write = move |db: &Db| -> Result<_, Error> {
                    leave.stands(db)??;
                    Ok(issue(db, Owner::System)?)
                };
                let token = self.db.write(write).await?;
                tracing::info!("rotated the system's enrolment token");
                Ok(token)
            }
            Enrols::Account(whose) => {
                let write = move |db: &Db| -> Result<_, Error> {
                    let asking = leave.stands(db)??;
                    let account = match whose {
                        Whose::Own => asking,
                        Whose::Named(name) => {
                            Account::find(db, &name)?.ok_or(Error::NoAccount(name))?
                        }
                    };
                    Ok((issue(db, Owner::Account(account.id))?, account.name))
                };
                let (token, whose) = self.db.write(write).await?;
                tracing::info!(%whose, "rotated an account's enrolment token");
                Ok(token)
            }
        }
    }

    /// The token that enrols `owner`'s peers now. An account's is gone only with the
    /// account, whose sign-ins went with it.
    pub(crate) async fn token(&self, owner: Owner) -> Result<Token, Error> {
        let read = move |db: &Db| -> Result<_, Error> {
            let read = |row: &libsql::Row| Token::stored(row.get(0)?);
            match owner {
                Owner::System => {
                    let sql = "SELECT token FROM system_enrolment";
                    let token = db.query_row(sql, Vec::new(), read)?;
                    Ok(token.ok_or_else(|| corrupt("the system's enrolment token is gone"))?)
                }
                Owner::Account(account) => {
                    let sql = "SELECT enrolment_token FROM account WHERE id = ?1";
                    let token = db.query_row(sql, params![account.0], read)?;
                    Ok(token.ok_or(Denied::SignedOut)?)
                }
            }
        };
        self.db.read(read).await
    }

    /// A machine may download the server's daemon without connecting or agreeing
    /// on protocol versions. A client, unknown key or revoked machine may not.
    pub(crate) async fn enrolled_machine(&self, key: PublicKey) -> DbResult<bool> {
        let purpose = Purpose::Control(Role::Machine);
        let kept = self.db.read(move |db| Kept::of(db, &key, purpose)).await?;
        Ok(matches!(kept, Kept::Enrolled(_)))
    }

    /// Whether `token` enrols a machine, which also lets a machine being set up take its
    /// daemon.
    pub(crate) async fn enrols_machines(&self, token: &Token) -> Result<bool, Error> {
        let hash = token.hash();
        let enrols = self.db.read(move |db| enrols(db, Role::Machine, hash));
        Ok(enrols.await?.is_some())
    }
}

/// Make a new token that enrols `owner`'s peers, in `db`'s turn, in place of the one
/// before it, which enrols nothing from then on. Peers enrolled already stay so.
pub(crate) fn issue(db: &Db, owner: Owner) -> DbResult<Token> {
    let token = Token::generate();
    match owner {
        Owner::System => {
            let sql = "INSERT INTO system_enrolment (singleton, token, token_hash) \
                       VALUES (1, ?1, ?2) ON CONFLICT (singleton) DO UPDATE \
                       SET token = excluded.token, token_hash = excluded.token_hash";
            db.execute(sql, kept(&token))?;
        }
        Owner::Account(account) => {
            let sql = "UPDATE account SET enrolment_token = ?2, enrolment_token_hash = ?3 \
                       WHERE id = ?1";
            let mut values = params![account.0];
            values.extend(kept(&token));
            db.execute(sql, values)?;
        }
    }
    Ok(token)
}

/// What a store keeps of the enrolment token `token`, bound in this order: the token
/// itself, to be shown again, and its SHA-256, which finds it.
pub(crate) fn kept(token: &Token) -> Vec<libsql::Value> {
    params![token.as_bytes(), token.hash()]
}

fn enrols(db: &Db, role: Role, hash: Vec<u8>) -> DbResult<Option<(Class, Option<AccountName>)>> {
    let sql = "SELECT id, name FROM account WHERE enrolment_token_hash = ?1 \
               UNION ALL SELECT NULL, NULL FROM system_enrolment WHERE token_hash = ?1";
    let found = db.query_row(sql, params![hash], |row| {
        Ok(match row.get::<Option<i64>>(0)? {
            Some(id) => (Owner::Account(AccountId(id)), Some(row.get(1)?)),
            None => (Owner::System, None),
        })
    })?;
    let Some((owner, name)) = found else {
        return Ok(None);
    };
    let class = match (role, owner) {
        (Role::Machine, owner) => Class::Machine(owner),
        (Role::Client, Owner::Account(account)) => Class::Client(account),
        (Role::Client, Owner::System) => return Ok(None),
    };
    Ok(Some((
        class,
        name.map(crate::account::stored_name).transpose()?,
    )))
}

impl Links {
    /// A peer of another version than `server` is identified first, so that the store
    /// keeps which one it is.
    pub(super) async fn decide(
        &self,
        purpose: Purpose,
        presented: &Presented,
        server: Version,
    ) -> DbResult<Result<Admitted, Refusal>> {
        let key = presented.key;
        let peer = match self.db.read(move |db| Kept::of(db, &key, purpose)).await? {
            Kept::Enrolled(admitted) => admitted,
            Kept::Revoked => return Ok(Err(Refusal::Revoked)),
            kept => {
                // All a handshake can tell the peer is that this endpoint does not know
                // its key. No token enrols it here either: the key is taken.
                if let Kept::Elsewhere(kind) = kept {
                    let endpoint = purpose.path();
                    tracing::warn!(endpoint, %key, "a {kind}'s key was presented where none connects");
                }
                let Some(token) = &presented.token else {
                    return Ok(Err(Refusal::Unknown));
                };
                match self.enrol(purpose, presented, token).await? {
                    Ok(admitted) => admitted,
                    Err(refusal) => return Ok(Err(refusal)),
                }
            }
        };
        let version = presented.version;
        if version == server {
            return Ok(Ok(peer));
        }
        let (id, kind, name) = (peer.id.0, peer.class.kind().as_str(), &peer.name);
        // A peer is listed by the versions of its control connections and streams; a
        // client whose display protocol is another is only told so.
        if purpose == Purpose::Display {
            let server = server.protocol;
            tracing::warn!(peer = id, kind, %name, speaks = %version, server, "a client's display is out of date");
        } else {
            let (online, notices) = (self.online.clone(), self.notices.clone());
            let watched = notices.clone();
            let listed = (peer.class, peer.id);
            let write = move |db: &Db| {
                let hosts = Watched::before(db, &watched, &online, &[listed])?;
                let sql = "INSERT INTO outdated (peer, link, protocol) \
                           SELECT id, ?2, ?3 FROM peer WHERE id = ?1 \
                           ON CONFLICT (peer) DO UPDATE \
                           SET link = excluded.link, protocol = excluded.protocol";
                // The peer may have been deleted since the handshake read its class.
                if db.execute(sql, params![id, version.link, version.protocol])? == 0 {
                    return Ok(super::Told::default());
                }
                hosts.after(db, &online)
            };
            let pushed = move |hosts| notices.push_hosts(hosts);
            self.db.write_told(write, pushed).await?;
            // A session waiting for this machine fails now, for its version.
            self.online.changed(Scope::Peer(peer.id));
            tracing::warn!(peer = id, kind, %name, speaks = %version, %server, "a peer is out of date");
        }
        Ok(Err(Refusal::Version { server }))
    }

    async fn enrol(
        &self,
        purpose: Purpose,
        presented: &Presented,
        token: &str,
    ) -> DbResult<Result<Admitted, Refusal>> {
        // A stream is dialed by a peer that its control connection enrolled.
        let (Purpose::Control(role), Some(token)) = (purpose, Token::parse(token)) else {
            return Ok(Err(Refusal::Token));
        };
        let (key, platform) = (presented.key, presented.platform);
        let (name, hash) = (MachineName::reported(&presented.name), token.hash());
        // A token that enrols nothing takes no write turn; one that does is read again in
        // the turn, which a rotation may have preceded.
        let read = hash.clone();
        if self
            .db
            .read(move |db| enrols(db, role, read))
            .await?
            .is_none()
        {
            return Ok(Err(Refusal::Token));
        }
        let (online, notices) = (self.online.clone(), self.notices.clone());
        let watched = notices.clone();
        let write = move |db: &Db| -> DbResult<_> {
            let Some((class, account)) = enrols(db, role, hash)? else {
                return Ok(Err(Refusal::Token));
            };
            // A key that is a peer's already, as it may have become since its standing
            // was read, is that peer and no other.
            match Kept::of(db, &key, purpose)? {
                Kept::Enrolled(admitted) => return Ok(Ok((admitted, None))),
                Kept::Elsewhere(_) | Kept::Revoked => return Ok(Err(Refusal::Token)),
                Kept::Unknown => {}
            }
            if let Class::Machine(owner) = class
                && peer::taken(db, owner, &name, None)?
            {
                return Ok(Err(Refusal::NameTaken));
            }
            let sql = "INSERT INTO peer \
                       (kind, owner, account, public_key, name, os, arch, status, enrolled, target) \
                       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)";
            let owner = class.owner();
            let target = match class {
                Class::Machine(_) => Some(peer::Visibility::Visible),
                Class::Client(_) => None,
            };
            let peer = params![
                class.kind(),
                owner.kind(),
                owner.account(),
                &key.as_bytes()[..],
                name.as_str(),
                platform.os,
                platform.arch,
                PeerStatus::Enrolled,
                Utc::now().timestamp_millis(),
                target
            ];
            let concerned = super::hosts::Concerned::of([class]);
            let rerouted = super::hosts::rerouting(db, &watched, &online, &concerned)?;
            let id = PeerId(db.insert(sql, peer)?);
            let hosts = Watched::made(&watched, [(class.kind(), id)], (concerned, rerouted));
            let hosts = hosts.after(db, &online)?;
            Ok(Ok((Admitted { id, class, name }, Some((account, hosts)))))
        };
        let pushed = move |enrolled: Result<(Admitted, Option<(_, _)>), _>| {
            enrolled.map(|(admitted, enrolled)| {
                let enrolled = enrolled.map(|(account, hosts)| {
                    notices.push_hosts(hosts);
                    account
                });
                (admitted, enrolled)
            })
        };
        let (admitted, enrolled) = match self.db.write_told(write, pushed).await? {
            Ok(enrolled) => enrolled,
            Err(refusal) => return Ok(Err(refusal)),
        };
        if let Some(account) = enrolled {
            let (id, name) = (admitted.id.0, &admitted.name);
            let kind = admitted.class.kind().as_str();
            let owner = admitted.class.owner().kind().as_str();
            let account = account.as_ref().map(tracing::field::display);
            tracing::info!(
                peer = id, kind, owner, account, %name, %key, %platform, "enrolled a peer"
            );
        }
        Ok(Ok(admitted))
    }
}
