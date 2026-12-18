//! A layer's rows of one document as a store keeps them, and as the node tree the shared
//! layering takes.

use std::{
    cell::OnceCell,
    collections::{BTreeSet, HashMap},
};

use serde::Serialize;
use skyhook::{
    config::Config,
    config::layer::{Merged, Written},
    db::{Db, DbResult, corrupt, params},
};
use skyhook_base::decode::{Bound, Entry, Map, Node, Path, Shape, Source, Value, json};
use skyhook_config::target::MachineName;
use skyhook_display::{
    MachineId, config::Revision, identity::HostName, provider::model::ProviderName,
};

pub(crate) use skyhook_display::config::row::{Name, Row};

use super::document::{Fault, Layout, MACHINES, MCP, Read, machine_named};
use crate::{
    Error,
    account::{AccountId, AccountName, Role},
    layer::{Expected, Layer},
};

/// One layer of a document. Each row keeps its place through replacements and
/// renames. Deleting it frees the name but not the place.
#[derive(Default)]
pub(crate) struct Rows {
    held: HashMap<Row, Held>,
    next: usize,
}

/// A row's text and original revision (none for a new row), parsed and decoded
/// alone only as a reader asks for them.
#[derive(Default)]
struct Held {
    place: usize,
    body: String,
    revision: Option<i64>,
    parsed: OnceCell<Node>,
    decoded: OnceCell<Option<Box<Config>>>,
}

impl Held {
    fn node(&self) -> DbResult<&Node> {
        if let Some(node) = self.parsed.get() {
            return Ok(node);
        }
        let read = skyhook_config::yaml::read(&self.body, None);
        let read = read.map_err(|_| corrupt("a stored configuration row is no YAML"))?;
        Ok(self.parsed.get_or_init(|| read))
    }

    /// What a listing and a subscription both show of a stored row.
    fn shown(&self, row: &Row, shape: &Shape) -> DbResult<(serde_json::Value, Revision)> {
        let mut value = json(self.node()?);
        if let Some(shape) = row.shape(shape) {
            shape.conceal(&mut value);
        }
        let counted = self.revision.expect("a stored row has a revision");
        Ok((value, revision(counted)))
    }
}

/// A layer's rows as a reader is given them: each row's value as it is written, every
/// secret it writes as its value read as no more than that it is there.
#[derive(Debug, Serialize)]
pub(crate) struct Listed {
    entries: Vec<ListedEntry>,
    values: Vec<ListedValue>,
}

#[derive(Debug, Serialize)]
struct ListedEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    machine: Option<MachineName>,
    section: Name,
    name: Name,
    value: serde_json::Value,
    revision: Revision,
    #[serde(skip_serializing_if = "Option::is_none")]
    fault: Option<Fault>,
}

#[derive(Debug, Serialize)]
struct ListedValue {
    #[serde(skip_serializing_if = "Option::is_none")]
    machine: Option<MachineName>,
    key: Name,
    value: serde_json::Value,
    revision: Revision,
}

impl Rows {
    /// `owner`'s layer's rows of the document of `product`: its entries, then its values.
    pub(crate) fn read(
        db: &Db,
        owner: Option<AccountId>,
        product: Option<&HostName>,
    ) -> DbResult<Self> {
        let sql = "SELECT machine_name, section, name, body, revision FROM configuration_row \
                   WHERE account IS ?1 AND product IS ?2 ORDER BY section IS NULL, id";
        let layer = params![owner, product.map(HostName::as_str)];
        Ok(Self::stored(db.query(sql, layer, stored_row)?))
    }

    /// A launch reads only its root's rows alongside the top level. Match the id,
    /// not a name a different machine may have taken since the draft began.
    pub(super) fn launch(
        db: &Db,
        account: AccountId,
        root: Option<MachineId>,
    ) -> DbResult<(Self, Self)> {
        let sql = "SELECT machine_name, section, name, body, revision FROM configuration_row \
                   WHERE account IS ?1 AND product IS NULL AND (machine IS NULL OR \
                   (machine = ?2 AND (account IS NOT NULL OR EXISTS \
                   (SELECT 1 FROM machine_grant WHERE machine = ?2 AND account = ?3)))) \
                   ORDER BY section IS NULL, id";
        let layer = |owner: Option<AccountId>| {
            let params = params![owner, root.map(|id| id.0), account];
            db.query(sql, params, stored_row).map(Self::stored)
        };
        let mut system = layer(None)?;
        for row in Self::withheld(db, account)? {
            system.remove(&row);
        }
        Ok((system, layer(Some(account))?))
    }

    /// Account row addresses an admin may see change, including those a grant
    /// can restore. Include both sides of a rename in the same comparison.
    pub(super) fn machine_keys(
        db: &Db,
        machine: MachineId,
        account: Option<AccountId>,
        renamed: Option<&MachineName>,
    ) -> DbResult<HashMap<(AccountId, AccountName), BTreeSet<Row>>> {
        let sql = "SELECT p.name, r.section, r.name, a.id, a.name FROM document_row r \
                   JOIN peer p ON p.id = r.machine JOIN account a ON a.id = r.account \
                   WHERE r.machine = ?1 AND (?2 IS NULL OR a.id = ?2)";
        let keys = db.query(sql, params![machine.0, account], |row| {
            let account = (
                AccountId(row.get(3)?),
                crate::account::stored_name(row.get(4)?)?,
            );
            Ok((account, stored_key(row)?))
        })?;
        let mut accounts = HashMap::new();
        for (account, mut row) in keys {
            let keys = accounts.entry(account).or_insert_with(BTreeSet::new);
            if let Some(name) = renamed {
                keys.insert(row.clone());
                match &mut row {
                    Row::Entry { machine, .. } | Row::Value { machine, .. } => {
                        *machine = Some(name.clone())
                    }
                }
            }
            keys.insert(row);
        }
        Ok(accounts)
    }

    /// Only the system's top-level targets can affect an account's listed routes.
    pub(super) fn system_targets(db: &Db) -> DbResult<Self> {
        let entries = db.query(
            "SELECT NULL, e.section, e.name, e.body, e.revision FROM named_entry e \
             JOIN document d ON d.id = e.document WHERE d.account IS NULL AND d.product IS NULL \
             AND e.machine IS NULL AND e.section = ?1",
            params![super::document::TARGETS],
            stored_row,
        )?;
        Ok(Self::stored(entries))
    }

    fn stored(entries: impl IntoIterator<Item = (Row, String, i64)>) -> Self {
        let mut rows = Self::default();
        for (row, body, revision) in entries {
            rows.insert(row, body, Some(revision));
        }
        rows
    }

    /// Each account's layer of the document of `product` but `except`'s, by the account's
    /// name, in the order of their names: an account that writes no row of it has none.
    pub(crate) fn others(
        db: &Db,
        except: AccountId,
        product: Option<&HostName>,
    ) -> DbResult<Vec<(AccountName, Self)>> {
        let layers = params![except.0, product.map(HostName::as_str)];
        let entries = db.query(
            "SELECT r.machine_name, r.section, r.name, r.body, r.revision, a.name \
             FROM configuration_row r JOIN account a ON a.id = r.account \
             WHERE r.account IS NOT ?1 AND r.product IS ?2",
            layers,
            |row| Ok((row.get::<String>(5)?, stored_row(row)?)),
        )?;
        let mut others = std::collections::BTreeMap::<String, Self>::new();
        // These rows are shown by key, not composed in placement order.
        for (name, (row, body, revision)) in entries {
            let rows = others.entry(name).or_default();
            rows.insert(row, body, Some(revision));
        }
        let named = others
            .into_iter()
            .map(|(name, layer)| Ok((crate::account::stored_name(name)?, layer)));
        named.collect()
    }

    /// The system's rows of `product`'s document as `account`'s layer is laid over them:
    /// every one but those [withheld](Self::withheld) from the account, so nothing of
    /// those reaches the account, a refusal of its change included.
    pub(crate) fn beneath(
        db: &Db,
        account: AccountId,
        product: Option<&HostName>,
    ) -> DbResult<Self> {
        let mut rows = Self::read(db, None, product)?;
        if product.is_none() {
            for row in Self::withheld(db, account)? {
                rows.remove(&row);
            }
        }
        Ok(rows)
    }

    /// The system's central MCP servers of the shared configuration not granted to
    /// `account`, which it is given nothing of: the one statement of who is granted one.
    /// An admin's account is granted every one.
    pub(crate) fn withheld(db: &Db, account: AccountId) -> DbResult<Vec<Row>> {
        db.query(
            "SELECT NULL, e.section, e.name FROM named_entry e \
             JOIN document d ON d.id = e.document WHERE d.account IS NULL AND d.product IS NULL \
             AND e.machine IS NULL AND e.section = ?1 \
             AND NOT EXISTS (SELECT 1 FROM account a WHERE a.id = ?2 AND a.role = ?3) \
             AND NOT EXISTS (SELECT 1 FROM mcp_grant g WHERE g.entry = e.id AND g.account = ?2) \
             AND NOT EXISTS (SELECT 1 FROM mcp_grant_every g WHERE g.entry = e.id)",
            params![MCP, account, Role::Admin],
            stored_key,
        )
    }

    fn insert(&mut self, row: Row, body: String, revision: Option<i64>) {
        let held = Held {
            place: self.next,
            body,
            revision,
            ..Held::default()
        };
        self.held.insert(row, held);
        self.next += 1;
    }

    /// Give `row` `body` in its place if it has one, else after the rest.
    pub(super) fn put(&mut self, row: Row, body: String) {
        match self.held.get_mut(&row) {
            Some(held) => {
                held.body = body;
                held.parsed.take();
                held.decoded.take();
            }
            None => self.insert(row, body, None),
        }
    }

    pub(super) fn remove(&mut self, row: &Row) -> bool {
        self.held.remove(row).is_some()
    }

    /// Move an existing row to a free name. Its value is the same, but what it
    /// decodes as depends on its name.
    pub(super) fn rename(&mut self, row: &Row, to: Row) -> bool {
        let Some(mut held) = self.held.remove(row) else {
            return false;
        };
        held.decoded.take();
        self.held.insert(to, held);
        true
    }

    pub(super) fn keys(&self) -> impl ExactSizeIterator<Item = &Row> {
        self.held.keys()
    }

    /// Restore document order for composition or listing, skipping removed rows.
    fn ordered(&self) -> impl Iterator<Item = (&Row, &Held)> {
        let placed = self
            .held
            .iter()
            .map(|(row, held)| (held.place, (row, held)));
        ordered(self.next, placed)
    }

    pub(super) fn bodies(&self) -> impl Iterator<Item = (&Row, &str)> {
        self.ordered().map(|(row, held)| (row, held.body.as_str()))
    }

    pub(super) fn holds(&self, row: &Row) -> bool {
        self.held.contains_key(row)
    }

    /// Check every expectation against the same read, before applying any edits.
    pub(super) fn stands(&self, expected: &[(Row, Expected)]) -> Result<(), Error> {
        for (row, expected) in expected {
            let counted = self.held.get(row).and_then(|held| held.revision);
            expected.check(row, counted.map(revision))?;
        }
        Ok(())
    }

    pub(super) fn node(&self, row: &Row) -> DbResult<Option<&Node>> {
        self.held.get(row).map(Held::node).transpose()
    }

    pub(super) fn shown(
        &self,
        row: &Row,
        shape: &Shape,
    ) -> DbResult<(serde_json::Value, Revision)> {
        self.held[row].shown(row, shape)
    }

    /// The configuration `row` alone makes, if it decodes by itself.
    pub(super) fn decoded(
        &self,
        row: &Row,
        decode: impl FnOnce(&Row, &Node) -> Option<Config>,
    ) -> DbResult<Option<&Config>> {
        let Some(held) = self.held.get(row) else {
            return Ok(None);
        };
        let node = held.node()?;
        let decoded = held.decoded.get_or_init(|| decode(row, node).map(Box::new));
        Ok(decoded.as_deref())
    }

    /// The rows as a reader is given them, of a document `shape` describes, with each
    /// entry's fault as `fault` finds it: every secret a row writes as its value read as
    /// [no more than that](skyhook_base::decode::kept_secret).
    pub(crate) fn listed(
        &self,
        shape: &Shape,
        fault: impl Fn(&Row) -> Option<Fault>,
    ) -> DbResult<Listed> {
        let (mut entries, mut values) = (Vec::new(), Vec::new());
        for (row, held) in self.ordered() {
            let (value, revision) = held.shown(row, shape)?;
            match row.clone() {
                Row::Entry {
                    machine,
                    section,
                    name,
                } => entries.push(ListedEntry {
                    machine,
                    section,
                    name,
                    value,
                    revision,
                    fault: fault(row),
                }),
                Row::Value { machine, key } => values.push(ListedValue {
                    machine,
                    key,
                    value,
                    revision,
                }),
            }
        }
        Ok(Listed { entries, values })
    }
}

/// Restore the order of surviving rows or writes in one pass. Replacements and
/// deletions can leave gaps, but no two survivors occupy the same place.
pub(super) fn ordered<T: Clone>(
    count: usize,
    placed: impl Iterator<Item = (usize, T)>,
) -> impl Iterator<Item = T> {
    let mut slots = vec![None; count];
    for (at, item) in placed {
        slots[at] = Some(item);
    }
    slots.into_iter().flatten()
}

/// Lay `rows`, of `layer`, each beside the value it writes and how it is read, over
/// `merged` as a document laid out as `layout` says: the rows of each machine as that
/// machine's own document within it.
pub(crate) fn lay<'a>(
    rows: impl IntoIterator<Item = (&'a Row, Node, Read)>,
    merged: &mut Merged,
    layer: Layer,
    layout: &Layout,
) {
    let (mut top, mut machines) = (Map::default(), Vec::<(&MachineName, Map)>::new());
    for (row, value, read) in rows {
        match read {
            Read::Written => {}
            Read::Bound(machine) => merged.bind(Bound {
                path: Path(row.path()),
                machine,
            }),
            Read::LeftOut(_) => continue,
        }
        let entries = match row.machine() {
            None => &mut top,
            Some(machine) => match machines.iter().position(|(held, _)| *held == machine) {
                Some(at) => &mut machines[at].1,
                None => {
                    machines.push((machine, Map::default()));
                    &mut machines.last_mut().expect("just pushed").1
                }
            },
        };
        match row {
            Row::Entry { section, name, .. } => match entries.get_mut(section.as_str()) {
                Some(Node {
                    value: Value::Map(held),
                    ..
                }) => held.insert(name.to_string(), entry(value)),
                _ => {
                    let mut held = Map::default();
                    held.insert(name.to_string(), entry(value));
                    entries.insert(section.to_string(), entry(node(Value::Map(held))));
                }
            },
            Row::Value { key, .. } => entries.insert(key.to_string(), entry(value)),
        }
    }
    let written = |entries| Written {
        entries,
        at: Source::START,
        layer,
    };
    merged.overlay(written(top), &layout.named);
    let named = machine_named();
    for (machine, entries) in machines {
        let within = [MACHINES, machine.as_str()];
        merged.overlay_within(&within, written(entries), &named);
    }
}

/// The revision the counter of a row's document gave it, as a reader is given it.
fn revision(counted: i64) -> Revision {
    Revision::new(counted.to_string())
}

fn node(value: Value) -> Node {
    Node {
        value,
        at: Source::START,
    }
}

fn entry(value: Node) -> Entry {
    Entry {
        at: Source::START,
        value,
    }
}

/// The named provider entry of this layer alone, with the exact text a sign-in
/// binds to.
pub(super) fn provider(
    db: &Db,
    owner: Option<AccountId>,
    provider: &ProviderName,
) -> DbResult<Option<(Row, String)>> {
    let sql = "SELECT NULL, e.section, e.name, e.body FROM named_entry e \
               JOIN document d ON d.id = e.document WHERE d.account IS ?1 AND d.product IS NULL \
               AND e.section = 'providers' AND e.name = ?2 AND e.machine IS NULL";
    db.query_row(sql, params![owner, provider.as_str()], |row| {
        Ok((stored_key(row)?, row.get(3)?))
    })
}

/// Entries and whole values share the same columns in `configuration_row`.
fn stored_row(row: &libsql::Row) -> DbResult<(Row, String, i64)> {
    Ok((stored_key(row)?, row.get(3)?, row.get(4)?))
}

fn stored_key(row: &libsql::Row) -> DbResult<Row> {
    let machine = machine(row.get(0)?)?;
    let name = stored(row.get(2)?)?;
    let row_key = match row.get::<Option<String>>(1)? {
        Some(section) => Row::Entry {
            machine,
            section: stored(section)?,
            name,
        },
        None => Row::Value { machine, key: name },
    };
    Ok(row_key)
}

fn stored(text: String) -> DbResult<Name> {
    text.try_into()
        .map_err(|_| corrupt("a stored configuration row's name is no name"))
}

fn machine(text: Option<String>) -> DbResult<Option<MachineName>> {
    let machine = text.map(MachineName::try_from).transpose();
    machine.map_err(|_| corrupt("a stored configuration row's machine is no machine's name"))
}

/// Write `body` to `row` of the document of `product` in `owner`'s layer in `db`, in the
/// row's place if it has one, at the document's next revision.
pub(crate) fn put(
    db: &Db,
    owner: Option<AccountId>,
    product: Option<&HostName>,
    row: &Row,
    machine: Option<MachineId>,
    body: &str,
) -> DbResult<Revision> {
    let (document, revision) = counted(db, owner, product)?;
    let machine = machine.map(|id| id.0);
    match row {
        Row::Entry { section, name, .. } => db.execute(
            "INSERT INTO named_entry (document, machine, section, name, body, revision) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT (document, section, name, ifnull(machine, 0)) \
             DO UPDATE SET body = excluded.body, revision = excluded.revision",
            params![
                document,
                machine,
                section.as_str(),
                name.as_str(),
                body,
                revision
            ],
        )?,
        Row::Value { key, .. } => db.execute(
            "INSERT INTO value (document, machine, key, body, revision) \
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (document, key, ifnull(machine, 0)) \
             DO UPDATE SET body = excluded.body, revision = excluded.revision",
            params![document, machine, key.as_str(), body, revision],
        )?,
    };
    Ok(self::revision(revision))
}

pub(crate) fn remove(
    db: &Db,
    owner: Option<AccountId>,
    product: Option<&HostName>,
    row: &Row,
    machine: Option<MachineId>,
) -> DbResult<()> {
    let (document, _) = counted(db, owner, product)?;
    let machine = machine.map(|id| id.0);
    match row {
        Row::Entry { section, name, .. } => db.execute(
            "DELETE FROM named_entry WHERE document = ?1 AND section = ?2 AND name = ?3 \
             AND ifnull(machine, 0) = ifnull(?4, 0)",
            params![document, section.as_str(), name.as_str(), machine],
        )?,
        Row::Value { key, .. } => db.execute(
            "DELETE FROM value WHERE document = ?1 AND key = ?2 \
             AND ifnull(machine, 0) = ifnull(?3, 0)",
            params![document, key.as_str(), machine],
        )?,
    };
    Ok(())
}

/// Give the entry `row` the name `to` in place, at the document's next revision, so what
/// is kept of it by its id, its provider login among it, stays with it.
pub(crate) fn rename(
    db: &Db,
    owner: Option<AccountId>,
    product: Option<&HostName>,
    row: &Row,
    machine: Option<MachineId>,
    to: &Name,
) -> DbResult<Revision> {
    let (document, revision) = counted(db, owner, product)?;
    let machine = machine.map(|id| id.0);
    if let Row::Entry { section, name, .. } = row {
        db.execute(
            "UPDATE named_entry SET name = ?5, revision = ?6 WHERE document = ?1 \
             AND section = ?2 AND name = ?3 AND ifnull(machine, 0) = ifnull(?4, 0)",
            params![
                document,
                section.as_str(),
                name.as_str(),
                machine,
                to.as_str(),
                revision
            ],
        )?;
    }
    Ok(self::revision(revision))
}

/// The id of the document of `product` in `owner`'s layer in `db`, which is added if it
/// has none, and the next revision it counts a write of its rows by.
fn counted(db: &Db, owner: Option<AccountId>, product: Option<&HostName>) -> DbResult<(i64, i64)> {
    let product = product.map(HostName::as_str);
    let sql = "UPDATE document SET revision = revision + 1 \
               WHERE account IS ?1 AND product IS ?2 RETURNING id, revision";
    let read = |row: &libsql::Row| Ok((row.get(0)?, row.get(1)?));
    if let Some(counted) = db.query_row(sql, params![owner, product], read)? {
        return Ok(counted);
    }
    let sql = "INSERT INTO document (account, product, revision) VALUES (?1, ?2, 1)";
    Ok((db.insert(sql, params![owner, product])?, 1))
}
