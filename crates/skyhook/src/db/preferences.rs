//! Personal preferences shared by the server and standalone stores. The caller
//! supplies the account and place and owns the transaction for each operation.

use skyhook_display::{
    Preferences, Selection, config::delegation::ModelChoice, identity::HostName,
    provider::model::ModelRef,
};

use super::{Cells, Db, DbResult, Selected, corrupt, params, utf8};

/// The host supplies the foreign key clauses for the identities it owns.
pub fn install(db: &Db, account: &str, peer: &str) -> DbResult<()> {
    db.batch(&format!(
        include_str!("preferences.sql"),
        account = account,
        peer = peer
    ))
}

fn name<T: TryFrom<String>>(bytes: Vec<u8>, field: &str) -> DbResult<T>
where
    T::Error: std::fmt::Display,
{
    T::try_from(utf8(bytes, field)?).map_err(|error| corrupt(error.to_string()))
}

impl Selected for ModelChoice {
    fn select(cells: &mut Cells<'_>) -> DbResult<Self> {
        let (provider, item) = cells.read()?;
        Ok(match provider {
            Some(provider) => ModelChoice::Model(ModelRef::new(
                name(provider, "provider")?,
                name(item, "model")?,
            )),
            None => ModelChoice::Delegation(name(item, "delegation")?),
        })
    }
}

impl Selected for Selection {
    fn select(cells: &mut Cells<'_>) -> DbResult<Self> {
        Ok(Self {
            choice: cells.read()?,
            mode: name(cells.read()?, "mode")?,
        })
    }
}

pub fn recent(db: &Db, user: i64) -> DbResult<Vec<ModelChoice>> {
    db.select(
        "SELECT CAST(provider AS BLOB), CAST(name AS BLOB) FROM preference_choice \
         WHERE account = ?1 ORDER BY last_used DESC",
        params![user],
    )
}

pub fn selection(
    db: &Db,
    user: i64,
    peer: Option<i64>,
    path: &str,
    product: &HostName,
) -> DbResult<Option<Selection>> {
    db.select_one(
        "SELECT CAST(c.provider AS BLOB), CAST(c.name AS BLOB), CAST(s.mode AS BLOB) \
         FROM preference_selection s JOIN preference_choice c \
         ON c.account = s.account AND c.id = s.choice \
         WHERE s.account = ?1 AND ifnull(s.peer, 0) = ifnull(?2, 0) \
         AND s.path = ?3 AND s.product = ?4",
        params![user, peer, path, product.as_str()],
    )
}

pub fn shown(db: &Db, user: i64) -> DbResult<bool> {
    let sidebar = db.select_one(
        "SELECT shown FROM preference_sidebar WHERE account = ?1",
        params![user],
    )?;
    Ok(sidebar.unwrap_or(Preferences::default().sidebar))
}

/// Advance the account's order and remember the selection here in the same write turn.
pub fn submit(
    db: &Db,
    user: i64,
    peer: Option<i64>,
    path: &str,
    product: &HostName,
    selection: &Selection,
) -> DbResult<()> {
    let (provider, name) = match &selection.choice {
        ModelChoice::Model(model) => (Some(&model.provider), model.model.as_str()),
        ModelChoice::Delegation(name) => (None, name.as_str()),
    };
    let choice = db
        .select_one::<i64>(
            "INSERT INTO preference_choice (account, provider, name, last_used) \
             SELECT ?1, ?2, ?3, ifnull(max(last_used), 0) + 1 \
             FROM preference_choice WHERE account = ?1 \
             ON CONFLICT (account, ifnull(provider, ''), name) \
             DO UPDATE SET last_used = excluded.last_used RETURNING id",
            params![user, provider, name],
        )?
        .ok_or_else(|| corrupt("missing preference choice"))?;
    db.execute(
        "INSERT INTO preference_selection (account, peer, path, product, choice, mode) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT (account, ifnull(peer, 0), path, product) \
         DO UPDATE SET choice = excluded.choice, mode = excluded.mode",
        params![user, peer, path, product.as_str(), choice, &selection.mode],
    )?;
    Ok(())
}

pub fn sidebar(db: &Db, user: i64, shown: bool) -> DbResult<()> {
    db.execute(
        "INSERT INTO preference_sidebar (account, shown) VALUES (?1, ?2) \
         ON CONFLICT (account) DO UPDATE SET shown = excluded.shown",
        params![user, shown],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::OpenMode;

    #[test]
    fn reusing_a_choice_moves_it_first_without_changing_other_selections() {
        let root = tempfile::tempdir().unwrap();
        let db = Db::connect(&root.path().join("preferences.db"), OpenMode::Create).unwrap();
        db.configure_writer().unwrap();
        install(&db, "", "").unwrap();
        let product = "skyhook".parse().unwrap();
        let save = |path: &str, selection: &Selection| {
            db.atomic(|| submit(&db, 1, None, path, &product, selection))
                .unwrap();
        };
        let model = Selection {
            choice: ModelChoice::Model("alpha/big\0v2".parse().unwrap()),
            mode: "plan".parse().unwrap(),
        };
        let delegation = Selection {
            choice: ModelChoice::Delegation("alpha/big\0v2".parse().unwrap()),
            mode: "work".parse().unwrap(),
        };
        let other = ModelChoice::Model("beta/big\0v2".parse().unwrap());
        let latest = Selection {
            choice: model.choice.clone(),
            mode: "work\0full".parse().unwrap(),
        };
        save("/one", &model);
        save(
            "/two",
            &Selection {
                choice: other.clone(),
                mode: model.mode.clone(),
            },
        );
        save("/two", &delegation);
        save("/two", &delegation);
        save("/two", &latest);
        assert_eq!(
            recent(&db, 1).unwrap(),
            [model.choice.clone(), delegation.choice, other]
        );
        assert_eq!(
            selection(&db, 1, None, "/one", &product).unwrap(),
            Some(model)
        );
        assert_eq!(
            selection(&db, 1, None, "/two", &product).unwrap(),
            Some(latest)
        );
    }
}
