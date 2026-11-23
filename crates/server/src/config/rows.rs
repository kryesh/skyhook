//! A layer's rows of one document as a store keeps them, and as the node tree the shared
//! layering takes.

use serde::Serialize;
use skyhook::{
    config::layer::Written,
    db::{Db, DbResult, corrupt, params},
};
use skyhook_base::decode::{Entry, Map, Node, Source, Value};
use skyhook_display::identity::HostName;

use crate::{account::AccountId, layer::Layer};
use skyhook_base::label;

skyhook_base::string_newtype! {
    /// A row's section, entry name or key, as a request or a seed names it: a
    /// [label](skyhook_base::label) of up to 200 characters, so a log line or a listing shows it
    /// as it is.
    pub(crate) struct Name(InvalidName) = |text| {
        label::is_label(text, 200).then_some(()).ok_or(InvalidName)
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "a section, an entry's name or a key is 1 to 200 printable characters, with no space at \
     either end"
)]
pub(crate) struct InvalidName;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(untagged)]
pub(crate) enum Row {
    Entry { section: Name, name: Name },
    Value { key: Name },
}

impl std::fmt::Display for Row {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Entry { section, name } => write!(formatter, "{section}.{name}"),
            Self::Value { key } => formatter.write_str(key.as_str()),
        }
    }
}

/// A layer's rows of one document: its entries, each section's in the order they were
/// first written, then its values.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Rows(pub(crate) Vec<(Row, String)>);

#[derive(Debug, Serialize)]
pub(crate) struct Listed {
    entries: Vec<ListedEntry>,
    values: Vec<ListedValue>,
}

#[derive(Debug, Serialize)]
struct ListedEntry {
    section: Name,
    name: Name,
    body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fault: Option<super::document::Fault>,
}

#[derive(Debug, Serialize)]
struct ListedValue {
    key: Name,
    body: String,
}

/// A row whose text is no YAML, where its text says so.
pub(crate) struct Unreadable {
    pub(crate) row: Row,
    pub(crate) at: Source,
    pub(crate) message: String,
}

impl Rows {
    pub(crate) fn read(
        db: &Db,
        owner: Option<AccountId>,
        product: Option<&HostName>,
    ) -> DbResult<Self> {
        let document = || params![owner, product.map(HostName::as_str)];
        let entries = db.query(
            "SELECT e.section, e.name, e.body FROM named_entry e \
             JOIN document d ON d.id = e.document WHERE d.account IS ?1 AND d.product IS ?2 \
             ORDER BY e.id",
            document(),
            |row| {
                let entry = Row::Entry {
                    section: stored(row.get(0)?)?,
                    name: stored(row.get(1)?)?,
                };
                Ok((entry, row.get(2)?))
            },
        )?;
        let values = db.query(
            "SELECT v.key, v.body FROM value v \
             JOIN document d ON d.id = v.document WHERE d.account IS ?1 AND d.product IS ?2 \
             ORDER BY v.id",
            document(),
            |row| {
                let key = stored(row.get(0)?)?;
                Ok((Row::Value { key }, row.get(1)?))
            },
        )?;
        Ok(Self(entries.into_iter().chain(values).collect()))
    }

    /// Give `row` `body`: in its place if the rows hold it, else after the rest.
    pub(crate) fn put(&mut self, row: Row, body: String) {
        match self.0.iter_mut().find(|(held, _)| *held == row) {
            Some((_, held)) => *held = body,
            None => self.0.push((row, body)),
        }
    }

    pub(crate) fn remove(&mut self, row: &Row) -> bool {
        self.take(row).is_some()
    }

    pub(crate) fn take(&mut self, row: &Row) -> Option<String> {
        let at = self.0.iter().position(|(held, _)| held == row)?;
        Some(self.0.remove(at).1)
    }

    pub(crate) fn layer(&self, layer: Layer) -> Result<Written, Vec<Unreadable>> {
        let (mut entries, mut unreadable) = (Map::default(), Vec::new());
        let node = |value| Node {
            value,
            at: Source::START,
        };
        let entry = |value| Entry {
            at: Source::START,
            value,
        };
        for (row, body) in &self.0 {
            let value = match skyhook_config::yaml::read(body, None) {
                Ok(value) => value,
                Err(error) => {
                    let at = error.location().map(|at| Source {
                        line: at.line(),
                        column: at.column(),
                        ..Source::START
                    });
                    unreadable.push(Unreadable {
                        row: row.clone(),
                        at: at.unwrap_or(Source::START),
                        message: format!("invalid YAML: {error}"),
                    });
                    continue;
                }
            };
            match row {
                Row::Entry { section, name } => match entries.get_mut(section.as_str()) {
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
                Row::Value { key } => entries.insert(key.to_string(), entry(value)),
            }
        }
        match unreadable.is_empty() {
            true => Ok(Written {
                entries,
                at: Source::START,
                layer,
            }),
            false => Err(unreadable),
        }
    }

    pub(crate) fn listed(self, fault: impl Fn(&Row) -> Option<super::document::Fault>) -> Listed {
        let (mut entries, mut values) = (Vec::new(), Vec::new());
        for (row, body) in self.0 {
            let fault = fault(&row);
            match row {
                Row::Entry { section, name } => entries.push(ListedEntry {
                    section,
                    name,
                    body,
                    fault,
                }),
                Row::Value { key } => values.push(ListedValue { key, body }),
            }
        }
        Listed { entries, values }
    }
}

fn stored(text: String) -> DbResult<Name> {
    text.try_into()
        .map_err(|_| corrupt("a stored configuration row's name is no name"))
}

/// Write `body` to `row` of the document of `product` in `owner`'s layer in `db`, in the
/// row's place if it has one.
pub(crate) fn put(
    db: &Db,
    owner: Option<AccountId>,
    product: Option<&HostName>,
    row: &Row,
    body: &str,
) -> DbResult<()> {
    let document = document(db, owner, product)?;
    match row {
        Row::Entry { section, name } => db.execute(
            "INSERT INTO named_entry (document, section, name, body) VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (document, section, name) DO UPDATE SET body = excluded.body",
            params![document, section.as_str(), name.as_str(), body],
        )?,
        Row::Value { key } => db.execute(
            "INSERT INTO value (document, key, body) VALUES (?1, ?2, ?3) \
             ON CONFLICT (document, key) DO UPDATE SET body = excluded.body",
            params![document, key.as_str(), body],
        )?,
    };
    Ok(())
}

pub(crate) fn remove(
    db: &Db,
    owner: Option<AccountId>,
    product: Option<&HostName>,
    row: &Row,
) -> DbResult<()> {
    let document = document(db, owner, product)?;
    match row {
        Row::Entry { section, name } => db.execute(
            "DELETE FROM named_entry WHERE document = ?1 AND section = ?2 AND name = ?3",
            params![document, section.as_str(), name.as_str()],
        )?,
        Row::Value { key } => db.execute(
            "DELETE FROM value WHERE document = ?1 AND key = ?2",
            params![document, key.as_str()],
        )?,
    };
    Ok(())
}

/// The id of the document of `product` in `owner`'s layer in `db`, which is added if it
/// has none.
fn document(db: &Db, owner: Option<AccountId>, product: Option<&HostName>) -> DbResult<i64> {
    let product = product.map(HostName::as_str);
    let sql = "SELECT id FROM document WHERE account IS ?1 AND product IS ?2";
    if let Some(id) = db.query_row(sql, params![owner, product], |row| Ok(row.get(0)?))? {
        return Ok(id);
    }
    db.insert(
        "INSERT INTO document (account, product) VALUES (?1, ?2)",
        params![owner, product],
    )
}
