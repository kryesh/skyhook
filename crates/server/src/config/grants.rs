//! Who may use each of the system's central MCP servers: the accounts it is granted to,
//! or every account. A server is made granted to every account, which an admin narrows.

use serde::{Deserialize, Serialize};
use skyhook::db::{Db, DbResult, params};
use skyhook_display::config::effective::Access;

use super::{Name, Row, document::MCP};
use crate::{
    Error,
    account::{Account, AccountName},
};

/// Whom a grant of a central server is to.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Grantee {
    Every,
    Account(AccountName),
}

/// The entry of the central MCP server `name`, which a grant of it changes.
pub(crate) fn central(name: Name) -> Row {
    Row::Entry {
        machine: None,
        section: MCP.parse().expect("a section's name"),
        name,
    }
}

/// The query of the id of the system's central server named `?2`, `?1` being `mcp`: the one
/// statement of which entry a grant is of.
macro_rules! central {
    () => {
        "SELECT e.id FROM named_entry e JOIN document d ON d.id = e.document \
         WHERE d.account IS NULL AND d.product IS NULL AND e.section = ?1 \
         AND e.name = ?2 AND e.machine IS NULL"
    };
}

/// The id of the system's central server named `name`, where the system layer has one.
fn entry(db: &Db, name: &str) -> DbResult<Option<i64>> {
    db.query_row(central!(), params![MCP, name], |row| Ok(row.get(0)?))
}

/// The id of `row`, a central server the turn's earlier steps leave in the system layer.
fn held(db: &Db, row: &Row) -> Result<i64, Error> {
    let Row::Entry { name, .. } = row else {
        return Err(Error::NoEntry);
    };
    entry(db, name.as_str())?.ok_or(Error::NoEntry)
}

fn account(db: &Db, name: &AccountName) -> Result<i64, Error> {
    let account = Account::find(db, name)?;
    Ok(account.ok_or_else(|| Error::NoAccount(name.clone()))?.id.0)
}

/// Grant the central server `row` to `grantee`, whom it may already be granted to.
pub(super) fn grant(db: &Db, row: &Row, grantee: &Grantee) -> Result<(), Error> {
    let entry = held(db, row)?;
    match grantee {
        Grantee::Every => db.execute(
            "INSERT INTO mcp_grant_every (entry) VALUES (?1) ON CONFLICT (entry) DO NOTHING",
            params![entry],
        )?,
        Grantee::Account(name) => db.execute(
            "INSERT INTO mcp_grant (entry, account) VALUES (?1, ?2) \
             ON CONFLICT (entry, account) DO NOTHING",
            params![entry, account(db, name)?],
        )?,
    };
    Ok(())
}

/// Take the central server `row` back from `grantee`, whom it may not be granted to.
pub(super) fn withdraw(db: &Db, row: &Row, grantee: &Grantee) -> Result<(), Error> {
    let entry = held(db, row)?;
    match grantee {
        Grantee::Every => db.execute(
            "DELETE FROM mcp_grant_every WHERE entry = ?1",
            params![entry],
        )?,
        Grantee::Account(name) => db.execute(
            "DELETE FROM mcp_grant WHERE entry = ?1 AND account = ?2",
            params![entry, account(db, name)?],
        )?,
    };
    Ok(())
}

/// Whom the system's central server `name` is granted to, none where the system layer has
/// no such server: one keyed read.
pub(super) fn access(db: &Db, name: &str) -> DbResult<Option<Access>> {
    let sql = concat!(
        "SELECT EXISTS (SELECT 1 FROM mcp_grant_every v WHERE v.entry = c.id), a.name FROM (",
        central!(),
        ") c LEFT JOIN mcp_grant g ON g.entry = c.id LEFT JOIN account a ON a.id = g.account \
         ORDER BY a.name"
    );
    let granted = |row: &libsql::Row| {
        let every = row.get::<i64>(0)? != 0;
        let name = row.get::<Option<String>>(1)?;
        Ok((every, name.map(crate::account::stored_name).transpose()?))
    };
    let read = db.query(sql, params![MCP, name], granted)?;
    let Some(&(every, _)) = read.first() else {
        return Ok(None);
    };
    let accounts = read.into_iter().filter_map(|(_, name)| name).collect();
    Ok(Some(Access { every, accounts }))
}
