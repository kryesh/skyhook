//! The configuration the server keeps: the system's layer, and each account's own layer
//! over it, both in the system store. A layer holds documents, the shared configuration
//! and each hosted product's settings, as rows: an entry of a section of named entries,
//! or a value set whole, of the document's top level or of the rows it holds for one
//! machine, each kept as YAML text and read and written as the value it writes, at a
//! revision that changes with it. The two layers merge by the rule the command line's
//! files merge by, and every change, of one row or of several, is committed only if each
//! row it names a revision of is still at it and what it makes still decodes. What an
//! account runs its sessions with is read as [`effective`] says, and each change of it is
//! pushed to the subscriptions that follow it as the turn that made it commits.

use std::{collections::BTreeSet, sync::Arc};

use serde::{Deserialize, Serialize};
use skyhook::{
    config::layer::Merged,
    db::{Db, DbResult},
    product::Products,
};

use skyhook::config::workspace::{self, Got, Workspace};
use skyhook_base::decode::{Decode, Reach, Segment, Shape, json};
use skyhook_display::config::Revision;
use skyhook_display::config::effective::{Access, Configuration, ConfigurationPush};
use skyhook_display::config::skill::TheirSkills;
use skyhook_display::{
    MachineId, Missed, identity::HostName, provider::model::ProviderName,
    tool::policy::HostCapabilityDeclaration,
};
use tokio::sync::broadcast::{self, error::RecvError};

use crate::{
    Error,
    account::{Account, AccountId, Asker, Caller, Leave},
    layer::{Expected, Layer, Layers},
    link::{Links, Machines},
    logins::{Defined, Logins},
    notices::ConfigurationTold,
};

mod delegated;
mod document;
mod effective;
mod grants;
mod hidden;
mod rows;
mod seed;

pub(crate) use document::{Diagnostic, Misplaced, Named, Shared, choose};
pub(crate) use effective::{Defines, Pushes, Reader, Routing, Signing, Theirs, Watched, defines};
pub(crate) use grants::{Grantee, central};
pub(crate) use hidden::Hidden;
pub(crate) use rows::{Listed, Name, Row};
pub use seed::SeedError;

use delegated::{Delegations, Pushed, delegated};
use document::{Document, Judging, Layout, Reading, Writing, admit, configuration, moded};
use effective::{Altered, Judged};
use rows::Rows;

/// A change to one row of a layer's document.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Change {
    /// Give the row this value, in its place if it has one. A secret the value writes as
    /// [kept](skyhook_base::decode::kept_secret) keeps the value the row writes there.
    Put(serde_json::Value),
    Delete,
    /// Give the entry this name, in its place: what is kept of the entry stays with it.
    Rename(Name),
    /// Let this account, or every account, use the system's central MCP server the entry
    /// is.
    Grant(Grantee),
    /// Take a grant of the system's central MCP server the entry is back.
    Withdraw(Grantee),
}

/// What a document of a layer may hold, as a form is drawn from it: the least trusted
/// layer that writes the document, and what the layer asked of may write.
#[derive(Debug, Serialize)]
pub(crate) struct Schema {
    writer: Layer,
    shape: Shape,
}

/// What a put is refused with where it would keep a secret the row does not write.
const UNHELD: &str = "the row writes no secret here to keep; write the secret";

/// The configuration of both layers, and the products whose settings they hold; a
/// change to a provider entry ends the entry's sign-in, which `logins` holds. A target
/// routes only through the machines that are targets now, as `links` says.
pub(crate) struct Configs {
    layers: Arc<Layers>,
    products: Arc<Products>,
    logins: Arc<Logins>,
    links: Arc<Links>,
}

impl Configs {
    pub(crate) fn new(
        layers: Arc<Layers>,
        products: Products,
        logins: Arc<Logins>,
        links: Arc<Links>,
    ) -> Self {
        Self {
            layers,
            products: Arc::new(products),
            logins,
            links,
        }
    }

    /// The rows `caller` reads of `layer`'s document `named`, each as the value it writes,
    /// each target that cannot be used now with why; no secret's value. Only an admin
    /// reads the system's.
    pub(crate) async fn read(
        &self,
        caller: &Caller,
        layer: Layer,
        named: Named,
    ) -> Result<Listed, Error> {
        caller.leave_in(layer)?;
        let document = Document::of(named, &self.products)?;
        let shape = document.describe(layer);
        let owner = caller.account.id.owning(layer);
        let online = self.links.online.peers();
        let read = move |db: &Db| {
            let rows = Rows::read(db, owner, document.product())?;
            Ok::<_, Error>(Judged::listed(
                db, &document, owner, &rows, &shape, &online,
            )?)
        };
        self.layers.system.read(read).await
    }

    /// Whom the system's central MCP server `name` is granted to, which only an admin
    /// reads.
    pub(crate) async fn access(&self, name: Name) -> Result<Access, Error> {
        let read = move |db: &Db| grants::access(db, name.as_str())?.ok_or(Error::NoEntry);
        self.layers.system.read(read).await
    }

    /// What `layer` may write of the document `named`, as `caller` would write it.
    pub(crate) fn schema(
        &self,
        caller: &Caller,
        layer: Layer,
        named: Named,
    ) -> Result<Schema, Error> {
        caller.leave_in(layer)?;
        let document = Document::of(named, &self.products)?;
        let written = document.written(layer);
        written.map_err(|refused| misplaced(layer, None, refused))?;
        Ok(Schema {
            writer: document.writer(),
            shape: document.describe(layer),
        })
    }

    /// Make `changes` to the rows of `layer`'s document `named`, in order, as `leave`'s
    /// caller asks: all of them, unless a row `expected` names is not as it names as the
    /// turn reads the layer, which is refused as stale, what they make together does not
    /// decode, over the system's rows as the same turn reads them, or any of them is
    /// refused by itself; else none. A provider entry's sign-in ends with the turn that
    /// changes the entry.
    pub(crate) async fn change(
        &self,
        leave: Leave,
        layer: Layer,
        named: Named,
        changes: Vec<(Row, Change)>,
        expected: Vec<(Row, Expected)>,
    ) -> Result<Vec<Written>, Error> {
        let document = Document::of(named, &self.products)?;
        let mut placed = Vec::with_capacity(changes.len());
        for (row, change) in changes {
            let refused = |refused| misplaced(layer, Some(&row), refused);
            let row = match (document.place(layer, row.clone()), &change) {
                (Ok(Row::Value { key, .. }), Change::Rename(_)) => {
                    return Err(refused(Misplaced::Value(key)));
                }
                (Ok(row), Change::Grant(_) | Change::Withdraw(_)) => {
                    document.granted(layer, &row).map_err(refused)?;
                    row
                }
                (Ok(row), _) => row,
                (Err(misplaced), _) => return Err(refused(misplaced)),
            };
            placed.push((row, change));
        }
        if placed.is_empty() {
            return Ok(Vec::new());
        }
        let shared = document.product().is_none();
        let mut affected = BTreeSet::from_iter(placed.iter().map(|(row, _)| row.clone()));
        let providers = if shared {
            BTreeSet::from_iter(affected.iter().filter_map(effective::provider_name))
        } else {
            BTreeSet::new()
        };
        let written = |(row, change): &(Row, Change)| match change {
            Change::Put(_) => Some(row.clone()),
            Change::Rename(to) => Some(row.renamed(to.clone())),
            Change::Delete | Change::Grant(_) | Change::Withdraw(_) => None,
        };
        let written = Vec::from_iter(placed.iter().filter_map(written));
        let machined = affected.iter().any(|row| row.machine().is_some());
        let targeted = shared
            && written
                .iter()
                .any(|row| document::target_name(row).is_some());
        affected.extend(written.iter().cloned());
        // A product's delegation is made of its settings and, of the shared configuration,
        // of the models configured and the default one.
        let delegating = !shared || !providers.is_empty() || affected.iter().any(|row| {
            matches!(row, Row::Value { machine: None, key } if key.as_str() == "default_model")
        });
        let products = self.products.clone();
        let online = self.links.online.peers();
        let shapes = effective::Shapes::of(&document);
        let notices = self.links.notices.clone();
        let declared = self.products.capabilities();
        let named = document.named();
        let watched = named.clone();
        let write = move |account: &Account, db: &Db| {
            let id = account.id;
            let (product, owner) = (document.product(), id.owning(layer));
            let changed = Rows::read(db, owner, product)?;
            changed.stands(&expected)?;
            let machines = match product {
                None => Machines::for_rows(db, owner, &online, targeted, machined)?,
                Some(_) => Machines::default(),
            };
            let writing = Writing {
                rows: &written,
                shape: shapes.of_layer(layer),
                machines: &machines,
            };
            let rows = match owner {
                Some(account) => (Rows::beneath(db, account, product)?, Some(changed)),
                None => (changed, None),
            };
            let made = made(&document, layer, rows, &placed, writing).and_then(|steps| {
                // What each follower reads of the rows the change may alter, as it begins
                // and as it ends: one that subscribes later pins its first answer holding
                // the writer, after the commit.
                let followed = notices.configured(&watched, owner);
                let told = if shared && !followed.is_empty() {
                    Vec::from_iter(affected.iter().filter_map(effective::provider_name))
                } else {
                    Vec::new()
                };
                let read = (&document, &shapes);
                // Every admin reads an account's own rows too.
                let theirs = owner.map(|owner| {
                    let admins = notices.configured(&watched, None);
                    let account = (owner, account.name.clone());
                    effective::Theirs::before(db, read, account, &admins, &affected)
                });
                let theirs = theirs.transpose()?;
                let watched = (Altered::Rows(affected), owner);
                let watching = effective::Watched::before(db, read, &online, followed, watched)?;
                let products = (&declared[..], &*products);
                let delegations = match delegating {
                    true => {
                        let following = (&*notices, owner);
                        Delegations::before(db, products, following, document.product())?
                    }
                    false => Delegations::default(),
                };
                // The providers whose logins a subscription reads, of the layer or of the
                // system's it lays over, that sign in as the turn begins or as it ends: each
                // is told once the turn has committed.
                let signing = |db: &Db, signing: &mut BTreeSet<ProviderName>| {
                    for provider in &told {
                        if signing.contains(provider) {
                            continue;
                        }
                        let layers = [Some(owner), owner.map(|_| None)].into_iter().flatten();
                        for owner in layers {
                            if matches!(
                                defines(db, &declared, owner, provider)?,
                                Defines::Signing(_)
                            ) {
                                signing.insert(provider.clone());
                                break;
                            }
                        }
                    }
                    Ok::<_, skyhook::db::DbError>(())
                };
                let mut signed = BTreeSet::new();
                signing(db, &mut signed)?;
                let wrote = apply(db, owner, product, steps, &machines)?;
                signing(db, &mut signed)?;
                let delegated = delegations.after(db, products)?;
                let mut pushed = watching.after(db, read, &online)?;
                if let Some(theirs) = theirs {
                    pushed.extend(theirs.after(db, read)?);
                }
                Ok((pushed, signed, wrote, delegated))
            });
            let account = account.name.as_str();
            match &made {
                Ok(_) => {
                    for (row, change) in &placed {
                        let change = change.name();
                        tracing::info!(
                            account, %layer, %document, %row, change, "changed the configuration"
                        );
                    }
                }
                Err(Error::Refused(refused)) => {
                    let paths = refused.iter().map(|refused| {
                        let path = skyhook_base::decode::Path(refused.path.clone());
                        path.to_string()
                    });
                    let refused = Vec::from_iter(paths).join(", ");
                    let changes = placed.len();
                    tracing::info!(
                        account, %layer, %document, changes, refused,
                        "refused a configuration change, for what it would make"
                    );
                }
                Err(_) => {}
            }
            Ok((id, made?))
        };
        let (notices, logins) = (self.links.notices.clone(), self.logins.clone());
        let told = move |(id, committed): (AccountId, (_, _, _, Pushed))| {
            let (pushed, signing, wrote, delegated) = committed;
            let owner = id.owning(layer);
            for provider in &providers {
                logins.forget_entry(layer, id, provider);
            }
            let signing: BTreeSet<ProviderName> = signing;
            notices.push_configuration(&named, pushed);
            for (product, pushes) in delegated {
                notices.push_configuration(&product, pushes);
            }
            notices.redraft(owner, &named);
            for provider in &signing {
                logins.changed(owner, provider);
            }
            wrote
        };
        self.layers.turn_told(leave, write, told).await
    }

    /// `layer`'s entry `provider` for `account`, which a sign-in of it is of: refused where
    /// `layer` defines none, whatever another layer defines.
    pub(crate) async fn defined(
        &self,
        account: AccountId,
        layer: Layer,
        provider: &ProviderName,
    ) -> Result<Defined, Error> {
        let defined = self.provider(account, layer, provider).await?;
        let defined = defined.filter(|defined| defined.layer == layer);
        defined.ok_or_else(|| Error::NoProvider(provider.clone()))
    }

    /// Subscribe as `asker`, which asks as the account `account`, to the configuration of
    /// `named` it runs its sessions with, with every other account's skills where `theirs`
    /// shows them and it reads them as an admin: as it stands between two commits, and
    /// what changes of it from there, unless it may no longer ask.
    pub(crate) async fn follow(
        self: &Arc<Self>,
        asker: Asker,
        account: AccountId,
        (named, theirs): (Named, TheirSkills),
    ) -> Result<(Configuration, Following), Error> {
        let document = Document::of(named, &self.products)?;
        let (configuration, told) = self.held(asker, account, (&document, theirs)).await?;
        let following = Following {
            configs: self.clone(),
            asker,
            account,
            document,
            theirs,
            told,
            lagged: false,
        };
        Ok((configuration, following))
    }

    /// What `asker`, which asks as `account`, reads of `document`'s configuration, read in
    /// a snapshot pinned between two commits, and how it is told what changes of that
    /// after the snapshot.
    async fn held(
        &self,
        asker: Asker,
        account: AccountId,
        (document, theirs): (&Document, TheirSkills),
    ) -> Result<(Configuration, Told), Error> {
        let (notices, online) = (self.links.notices.clone(), self.links.online.clone());
        let named = document.named();
        let followed = move || notices.configuration(account, &named);
        let shared = matches!(document, Document::Config(..));
        let document = document.clone();
        let declared = self.products.capabilities();
        let read = move |db: &Db, followed: [(Reader, _); 2]| {
            let reader = Reader::of(asker, asker.stands(db)??.role);
            let told = followed.into_iter().find(|(held, _)| *held == reader);
            let (_, told) = told.expect("each reader is followed");
            let read = (&document, &effective::Shapes::of(&document));
            let (mut read, signing) =
                effective::read(db, read, (account, reader), &online.peers())?;
            if let Document::Settings(product, hosted) = &document {
                read.delegation = delegated(db, &declared, (product, &**hosted), account)?;
            }
            Ok::<_, Error>(((read, signing), reader, told))
        };
        let read = self.layers.system.read_pinned(followed, read).await?;
        let ((mut configuration, signing), reader, told) = read;
        // Only a signed-in admin's subscription to the shared configuration is shown every
        // other account's skills, and only where it asks for them.
        let theirs = match (shared, reader, theirs) {
            (true, Reader::Admin, TheirSkills::Shown) => TheirSkills::Shown,
            _ => TheirSkills::Hidden,
        };
        let their_skills =
            (theirs == TheirSkills::Shown).then(|| self.links.notices.their_skills(account));
        // What changes of the logins and the skills is pushed as it is when it is pushed,
        // not by a turn the pin orders, so they are read after the pin: a change of them
        // read here and pushed after it too is pushed as it is then.
        if shared {
            configuration.logins = self.logins.read(reader, signing).await;
            let skills = self.layers.held_skills(account, (reader, theirs));
            configuration.skills = skills.await;
        }
        let told = Told { told, their_skills };
        Ok((configuration, told))
    }
}

/// How a subscription to a document's configuration is told what changes of what it read.
struct Told {
    told: broadcast::Receiver<ConfigurationTold>,
    /// Of a signed-in admin's subscription that shows them, each change of every other
    /// account's skills.
    their_skills: Option<broadcast::Receiver<ConfigurationTold>>,
}

impl Told {
    /// What is told next, of what it read or of the other accounts' skills it shows.
    async fn recv(&mut self) -> Result<ConfigurationTold, RecvError> {
        match &mut self.their_skills {
            Some(theirs) => tokio::select! {
                told = self.told.recv() => told,
                told = theirs.recv() => told,
            },
            None => self.told.recv().await,
        }
    }
}

/// A connection's subscription to the configuration of one document, after what it held
/// first. It keeps nothing of it.
pub(crate) struct Following {
    configs: Arc<Configs>,
    asker: Asker,
    account: AccountId,
    document: Document,
    /// Whether it asked to be shown every other account's skills.
    theirs: TheirSkills,
    told: Told,
    /// Set once what it holds is to be read afresh, before anything else.
    lagged: bool,
}

impl Following {
    /// What is pushed next, once what it holds changed. One that fell behind, or whose
    /// account's role changed how it reads it, reads it afresh and yields it as lagged;
    /// refused that, it ends as lagged. Cancelling it loses nothing.
    pub(crate) async fn next(&mut self) -> Result<ConfigurationPush, Missed> {
        loop {
            if self.lagged {
                let asked = (&self.document, self.theirs);
                let held = self.configs.held(self.asker, self.account, asked);
                let (configuration, told) = held.await.map_err(|_| Missed::Lagged)?;
                (self.told, self.lagged) = (told, false);
                return Ok(ConfigurationPush::Lagged(configuration));
            }
            match self.told.recv().await {
                Ok(ConfigurationTold::Changed(deltas)) => {
                    return Ok(ConfigurationPush::Changed(deltas.to_vec()));
                }
                Ok(ConfigurationTold::Afresh) | Err(RecvError::Lagged(_)) => self.lagged = true,
                Err(RecvError::Closed) => return Err(Missed::Disconnected),
            }
        }
    }
}

/// The change of `row` of `layer`, which the layer does not hold, as it is refused.
fn absent(layer: Layer, row: &Row) -> Error {
    Error::Absent(Box::new(Diagnostic {
        layer,
        row: Some(row.clone()),
        path: row.path(),
        message: Error::NoEntry.to_string(),
    }))
}

/// `misplaced`, of `row` of `layer` or of its document as a whole, as it is refused.
fn misplaced(layer: Layer, row: Option<&Row>, misplaced: Misplaced) -> Error {
    Error::Misplaced(Box::new(Diagnostic {
        layer,
        row: row.cloned(),
        path: row.map(Row::path).unwrap_or_default(),
        message: misplaced.to_string(),
    }))
}

/// What an account launches a product with: the shared configuration, with the account's
/// choice of its MCP servers, and the product's settings, the system's rows overlaid by
/// the account's; and those rows, which say what
/// the account reads of them by name alone. All of it is of one state of both layers.
pub(crate) struct Effective {
    pub(crate) shared: Shared,
    pub(crate) settings: Merged,
    pub(crate) hidden: Hidden,
    /// What the workspace's file gives its sessions besides the modes laid in the shared
    /// configuration, or why it gives nothing.
    pub(crate) workspace: Workspace,
}

impl Configs {
    pub(crate) fn products(&self) -> &Arc<Products> {
        &self.products
    }

    /// What `account` launches `product` with, rooted on `rooted` where it is rooted on a
    /// machine, which takes the rows of that machine its layers hold of it, and in the
    /// workspace whose file it `got`, its modes laid over the account's layer as a command
    /// line lays a workspace's file over a user's, and its targets and MCP servers
    /// ([`workspace::laid`]). A fault in any layer refuses the launch.
    pub(crate) async fn effective(
        &self,
        account: AccountId,
        product: &HostName,
        rooted: Option<MachineId>,
        got: Got,
    ) -> Result<Effective, skyhook_display::Refusal> {
        let hosted = self.products.get(product).map_err(Error::from)?.clone();
        let product = product.clone();
        let read = move |db: &Db| {
            let shared = Rows::launch(db, account, rooted)?;
            let settings = both(db, account, Some(&product))?;
            Ok::<_, Error>((shared, settings, crate::link::owned_machines(db, account)?))
        };
        let ((system, user), (system_settings, user_settings), owned) =
            self.layers.system.read(read).await?;
        let admitted = |merged: Merged| hosted.admit(&merged).map(|()| merged);
        let settings = admit(
            &Layout::settings(&*hosted),
            &system_settings,
            Some(&user_settings),
            None,
            admitted,
        );
        let shape = Shared::describe(Reach::Document);
        let reading = Reading::owning(&owned, &shape);
        let declared = self.products.capabilities();
        let decode = |merged: Merged| {
            let lay = |modes: Option<skyhook::config::layer::Written>| {
                let laid = modes.as_ref().map(|modes| modes.entries.clone());
                let shared = moded(&declared, merged, modes)?;
                Ok((shared, laid.unwrap_or_default()))
            };
            // Row diagnostics belong to the account's configuration, not to a file.
            match workspace::laid(got, &declared, lay) {
                Err(skyhook_config::file::FileError::Invalid(faults))
                    if faults.0.iter().all(|fault| fault.at.file.is_none()) =>
                {
                    Err(faults)
                }
                result => Ok(result),
            }
        };
        let shared = admit(
            &Layout::shared(),
            &system,
            Some(&user),
            Some(reading),
            decode,
        );
        let ((shared, laid), workspace) = shared
            .map_err(Error::Refused)?
            .map_err(|error| skyhook_display::Refusal::Misconfigured(error.workspace()))?;
        Ok(Effective {
            shared,
            settings: settings.map_err(Error::Refused)?,
            hidden: Hidden {
                rows: [(system, user), (system_settings, user_settings)],
                laid,
            },
            workspace,
        })
    }

    /// The entry `provider` as `account` reads it: the account's own first for its
    /// layer, else the system's. A login needs only this entry, which layers replace
    /// whole. Read its layer and the text it binds to in the same snapshot.
    pub(crate) async fn provider(
        &self,
        account: AccountId,
        layer: Layer,
        provider: &ProviderName,
    ) -> Result<Option<Defined>, Error> {
        let name = provider.clone();
        let read = move |db: &Db| {
            if layer == Layer::User
                && let Some(entry) = rows::provider(db, Some(account), &name)?
            {
                return Ok::<_, Error>(Some((Layer::User, entry)));
            }
            let system = rows::provider(db, None, &name)?;
            Ok(system.map(|entry| (Layer::System, entry)))
        };
        let Some((layer, (row, revision))) = self.layers.system.read(read).await? else {
            return Ok(None);
        };
        let node = document::parse(layer, &row, &revision).map_err(Error::Refused)?;
        let declared = self.products.capabilities();
        let config = effective::alone(&declared, layer, &row, node).map_err(Error::Refused)?;
        Ok(Some(Defined {
            account,
            layer,
            provider: provider.clone(),
            revision,
            config,
        }))
    }
}

/// The shared configuration `user`'s rows over `system`'s make, whose modes may grant
/// what `declared` declares, `user`'s read as `reading` reads them where it does.
fn shared(
    declared: &[HostCapabilityDeclaration],
    system: &Rows,
    user: Option<&Rows>,
    reading: Option<Reading<'_>>,
) -> Result<Shared, Error> {
    let decode = |merged| configuration(declared, merged);
    admit(&Layout::shared(), system, user, reading, decode).map_err(Error::Refused)
}

/// The system's rows of `product`'s document as `account`'s are laid over them, and the
/// account's.
fn both(db: &Db, account: AccountId, product: Option<&HostName>) -> DbResult<(Rows, Rows)> {
    let user = Rows::read(db, Some(account), product)?;
    Ok((Rows::beneath(db, account, product)?, user))
}

impl Change {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Put(_) => "put",
            Self::Delete => "delete",
            Self::Rename(_) => "rename",
            Self::Grant(_) => "grant",
            Self::Withdraw(_) => "withdraw",
        }
    }
}

/// A change as the store makes it: a put's value written as its text.
enum Step {
    Put(Row, String),
    Delete(Row),
    Rename(Row, Name),
    Grant(Row, Grantee),
    Withdraw(Row, Grantee),
}

/// What `changes` to the changed layer's rows, the user's when `user` holds them and
/// else the system's, are made as, in order, once each is admitted by itself and what
/// they make together decodes, the targets and machines `writing` says they write routed
/// through nothing but the layers' targets and the machines their writer may name. Each
/// put keeps secrets from the value at its row at that step.
fn made(
    document: &Document,
    layer: Layer,
    (mut system, mut user): (Rows, Option<Rows>),
    changes: &[(Row, Change)],
    writing: Writing<'_>,
) -> Result<Vec<Step>, Error> {
    let changed = user.as_mut().unwrap_or(&mut system);
    let (mut steps, mut refused) = (Vec::new(), Vec::new());
    let at = |row: &Row, within: Vec<Segment>, message: String| {
        let mut path = row.path();
        path.extend(within);
        Diagnostic {
            layer,
            row: Some(row.clone()),
            path,
            message,
        }
    };
    for (row, change) in changes {
        let step = match change {
            Change::Put(value) => {
                let mut value = value.clone();
                let held = changed.node(row)?.map(json);
                let revealed = row
                    .shape(writing.shape)
                    .map(|shape| shape.reveal(&mut value, held.as_ref()));
                if let Some(Err(unheld)) = revealed {
                    let unheld = unheld.into_iter();
                    refused.extend(unheld.map(|within| at(row, within.0, UNHELD.into())));
                    continue;
                }
                let body = match skyhook_config::yaml::to_string(&value) {
                    Ok(body) => body,
                    Err(error) => {
                        refused.push(at(row, Vec::new(), error.to_string()));
                        continue;
                    }
                };
                changed.put(row.clone(), body.clone());
                Step::Put(row.clone(), body)
            }
            Change::Delete if changed.remove(row) => Step::Delete(row.clone()),
            Change::Delete => return Err(absent(layer, row)),
            Change::Rename(to) => {
                let renamed = row.renamed(to.clone());
                if changed.holds(&renamed) {
                    let message = format!("`{renamed}` is in the layer already");
                    refused.push(at(&renamed, Vec::new(), message));
                    continue;
                }
                if !changed.rename(row, renamed) {
                    return Err(absent(layer, row));
                }
                Step::Rename(row.clone(), to.clone())
            }
            Change::Grant(_) | Change::Withdraw(_) if !changed.holds(row) => {
                return Err(absent(layer, row));
            }
            Change::Grant(grantee) => Step::Grant(row.clone(), grantee.clone()),
            Change::Withdraw(grantee) => Step::Withdraw(row.clone(), grantee.clone()),
        };
        if let Step::Put(row, _) | Step::Rename(row, _) = &step {
            refused.extend(writing.unnamed(layer, row));
        }
        steps.push(step);
    }
    if !refused.is_empty() {
        return Err(Error::Refused(refused));
    }
    let admitted = document.admit(&system, user.as_ref(), Judging::Change(writing));
    admitted.map_err(Error::Refused)?;
    Ok(steps)
}

/// Make each of `steps`, answering the revision each row written is left at.
fn apply(
    db: &Db,
    owner: Option<AccountId>,
    product: Option<&HostName>,
    steps: Vec<Step>,
    machines: &Machines,
) -> Result<Vec<Written>, Error> {
    // A row's last write determines its place in the answer, not its document order.
    let mut written = std::collections::HashMap::new();
    let count = steps.len();
    let machine = |row: &Row| {
        row.machine()
            .map(|name| machines.root(name).expect("an admitted machine row"))
    };
    for (at, step) in steps.into_iter().enumerate() {
        match step {
            Step::Put(row, body) => {
                let revision = rows::put(db, owner, product, &row, machine(&row), &body)?;
                written.insert(row, (at, revision));
            }
            Step::Delete(row) => {
                rows::remove(db, owner, product, &row, machine(&row))?;
                written.remove(&row);
            }
            Step::Rename(row, to) => {
                let revision = rows::rename(db, owner, product, &row, machine(&row), &to)?;
                written.remove(&row);
                written.insert(row.renamed(to), (at, revision));
            }
            Step::Grant(row, grantee) => grants::grant(db, &row, &grantee)?,
            Step::Withdraw(row, grantee) => grants::withdraw(db, &row, &grantee)?,
        }
    }
    let answers = written
        .into_iter()
        .map(|(row, (at, revision))| (at, Written { row, revision }));
    Ok(rows::ordered(count, answers).collect())
}

/// A row a change wrote, and the revision it left it at, which a change of it next names.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Written {
    pub(crate) row: Row,
    pub(crate) revision: Revision,
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use skyhook::{
        config::{Config, Refused},
        product::{Configured, Product, SessionContext, Settings, Skyhook},
    };
    use skyhook_base::decode::{Decode, Segment};
    use skyhook_chat::Chat;
    use skyhook_display::{
        config::effective::Delegated,
        identity::SessionId,
        product::{
            Profile, RootMode, Rooting,
            page::{Block, Cell, Disclosed, Fact, Page},
        },
    };

    use super::*;
    use crate::{
        Server,
        account::{
            Role,
            tests::{account, caller},
        },
        sessions::tests::{Hosted, owned, system},
    };

    /// A shared configuration as held by one display connection.
    pub(crate) struct Subscriber {
        pub(crate) held: Configuration,
        pushes: skyhook_display::remote::ConfigurationSubscription,
        remote: skyhook_display::remote::Sessions,
        theirs: TheirSkills,
    }

    impl Subscriber {
        pub(crate) async fn new(
            sessions: &skyhook::display::Sessions,
            theirs: TheirSkills,
        ) -> Self {
            let skyhook::display::Sessions::Remote(remote) = sessions else {
                unreachable!("a display connection is remote");
            };
            let following = remote.subscribe_configuration(Named::Config, theirs);
            let (held, pushes) = crate::tests::bounded(following).await.unwrap();
            Self {
                held,
                pushes,
                remote: remote.clone(),
                theirs,
            }
        }

        pub(crate) async fn signed_in(hosted: &Hosted, account: &str) -> Self {
            Self::new(&hosted.connect(account).await, TheirSkills::Hidden).await
        }

        pub(crate) async fn next(&mut self) {
            let push = crate::tests::bounded(self.pushes.recv()).await.unwrap();
            self.held.apply(push);
        }

        /// Apply pushes until this subscriber agrees with a fresh read on its connection.
        /// Drain the batch against that same snapshot before asking for another one.
        pub(crate) async fn catch_up(&mut self) {
            loop {
                let fresh = self
                    .remote
                    .subscribe_configuration(Named::Config, self.theirs);
                let (fresh, _) = crate::tests::bounded(fresh).await.unwrap();
                if self.held != fresh {
                    self.next().await;
                }
                while let Some(push) = futures_util::FutureExt::now_or_never(self.pushes.recv()) {
                    self.held.apply(push.unwrap());
                }
                if self.held == fresh {
                    return;
                }
            }
        }
    }

    pub(crate) async fn catch_up(followers: &mut [Subscriber]) {
        futures_util::future::join_all(followers.iter_mut().map(Subscriber::catch_up)).await;
    }

    /// A fixture product whose settings name tools, at most `limit` of them, which warns
    /// where they name none, and MCP servers it adds, fixes its root's mode, and whose
    /// page of its sessions names each, and declares the host capability `tools.run`. Of
    /// the system's tools an account reads each path. Where any tool is named it makes the
    /// delegation `tools`, its table its tools, on the model sessions start on.
    pub(crate) struct Tools;

    #[derive(Debug, Default, Decode)]
    #[serde(default)]
    pub(crate) struct ToolSettings {
        tools: BTreeMap<String, Tool>,
        limit: Option<usize>,
        mcp: BTreeMap<String, skyhook::mcp::McpServerConfig>,
    }

    #[derive(Debug, serde::Serialize, Decode)]
    struct Tool {
        path: String,
    }

    impl Settings for ToolSettings {
        fn check(&self) -> Vec<Refused> {
            let exceeded = self.limit.is_some_and(|limit| self.tools.len() > limit);
            let limit = vec![Segment::Key("limit".into())];
            Vec::from_iter(exceeded.then(|| Refused::new(limit, "more tools than the limit")))
        }

        fn shared(&self, row: &Row) -> skyhook_display::config::effective::Shared {
            use skyhook_display::config::effective::{ProductShared, Shared};
            let tool = match row {
                Row::Entry { section, name, .. } if section.as_str() == "tools" => {
                    self.tools.get(name.as_str())
                }
                _ => None,
            };
            tool.map_or(Shared::Named, |tool| {
                Shared::Product(ProductShared::of(tool))
            })
        }

        fn delegation(&self, config: &Config) -> Option<Delegated> {
            let name = TOOLS.parse().unwrap();
            let model = Some(config.starting_model()?);
            let left_out = Vec::new();
            (!self.tools.is_empty()).then_some(Delegated {
                name,
                model,
                left_out,
            })
        }
    }

    /// The name of [`Tools`]' delegation, and of its table.
    const TOOLS: &str = "tools";

    /// What [`Tools`] warns of settings that name no tool.
    pub(crate) const UNNAMED: &str = "no tools are named";

    impl Product for Tools {
        type Settings = ToolSettings;
        type Launch = ();

        fn profile(&self) -> Profile {
            Profile {
                host: "tools".parse().unwrap(),
                display_name: "Tools".into(),
                root_mode: RootMode::Fixed,
                rooting: Rooting::Workspace,
                capabilities: vec![HostCapabilityDeclaration {
                    name: "tools.run".parse().unwrap(),
                    title: "Run tools".into(),
                }],
                required: skyhook_display::tool::policy::Requires::none(),
                badge: None,
                presentation: skyhook_display::product::Presentation::Workbench,
                delegation: Some(skyhook_display::product::OwnDelegation {
                    name: TOOLS.parse().unwrap(),
                    section: TOOLS.parse().unwrap(),
                }),
            }
        }

        async fn configure(
            &self,
            config: &mut Config,
            settings: ToolSettings,
            (): (),
            _: SessionContext<'_>,
        ) -> Result<Configured, skyhook::product::Error> {
            config.mcp.extend(settings.mcp);
            let unnamed = settings.tools.is_empty().then(|| UNNAMED.to_owned());
            Ok(Configured {
                warnings: Vec::from_iter(unnamed),
                ..Configured::default()
            })
        }

        async fn survey(
            &self,
            _: &std::path::Path,
            ids: Vec<SessionId>,
            _: Disclosed,
        ) -> Result<Page, skyhook::product::Error> {
            let named = ids.into_iter().map(|id| Fact {
                label: "session".to_owned(),
                value: Cell::from(id.to_string()).into(),
            });
            Ok(Page {
                blocks: vec![Block::Facts(named.collect())],
            })
        }
    }

    /// The products a test server hosts: the plain one, [`Tools`] and the chat product.
    pub(crate) fn products() -> Products {
        let products = Products::default().with(Skyhook).unwrap();
        products.with(Tools).unwrap().with(Chat).unwrap()
    }

    /// A provider entry, six lines long.
    pub(crate) const PROVIDER: &str = "dialect: compatible\ncodec: chat_completions\n\
        base_url: http://127.0.0.1:1/v1\nmodels:\n  m: {model: x, max_context: 4096, max_output: 512}\n";

    /// An MCP server reached over HTTP at a port nothing listens on.
    pub(crate) const HTTP: &str = "{transport: streamable_http, url: 'http://127.0.0.1:1/mcp'}";

    /// An MCP server that runs a command.
    pub(crate) const STDIO: &str = "{transport: stdio, start_command: [server]}";

    pub(crate) fn entry(section: &str, name: &str) -> Row {
        Row::Entry {
            machine: None,
            section: section.parse().unwrap(),
            name: name.parse().unwrap(),
        }
    }

    pub(crate) fn value(key: &str) -> Row {
        Row::Value {
            machine: None,
            key: key.parse().unwrap(),
        }
    }

    /// The entry `name` of `section` of the rows of the machine `machine`.
    pub(crate) fn machined(machine: &str, section: &str, name: &str) -> Row {
        Row::Entry {
            machine: Some(machine.parse().unwrap()),
            section: section.parse().unwrap(),
            name: name.parse().unwrap(),
        }
    }

    /// A put of the value `text`, YAML, writes.
    pub(crate) fn put(text: &str) -> Change {
        Change::Put(skyhook_config::yaml::from_str(text).unwrap())
    }

    /// The path of `keys` from a document's root.
    fn path(keys: &[&str]) -> Vec<Segment> {
        Vec::from_iter(keys.iter().map(|key| Segment::Key((*key).into())))
    }

    pub(crate) fn seed_local(db: &Db, body: &str) -> DbResult<()> {
        let local = entry("providers", "local");
        rows::put(db, None, None, &local, None, body).map(drop)
    }

    /// A server with the admin `root` and the user `alice`, and the leave of each.
    pub(crate) async fn fixture() -> (tempfile::TempDir, Server, Leave, Leave) {
        let (data, server, root, alice) = crate::tests::fixture().await;
        (data, server, root.admin().unwrap(), alice.leave())
    }

    /// Make `changes` to `layer`'s shared configuration.
    async fn change(
        server: &Server,
        leave: Leave,
        layer: Layer,
        changes: Vec<(Row, Change)>,
    ) -> Result<(), Error> {
        let changed = server
            .configs
            .change(leave, layer, Named::Config, changes, Vec::new());
        changed.await.map(drop)
    }

    /// Put `body` at `row` of `layer`'s shared configuration.
    pub(crate) async fn set(
        server: &Server,
        leave: Leave,
        layer: Layer,
        row: Row,
        body: &str,
    ) -> Result<(), Error> {
        change(server, leave, layer, vec![(row, put(body))]).await
    }

    type Refusal = (Layer, Option<Row>, Vec<Segment>);

    /// What is refused of a change, each as its layer, row and path.
    fn refused(changed: Result<(), Error>) -> Vec<Refusal> {
        let Err(Error::Refused(refused)) = changed else {
            panic!("the change was not refused: {changed:?}");
        };
        let refused = refused.into_iter();
        refused
            .map(|refused| (refused.layer, refused.row, refused.path))
            .collect()
    }

    /// `layer`'s shared configuration as `account` reads it.
    async fn listed(server: &Server, account: &str, layer: Layer) -> serde_json::Value {
        let holder = caller(&server.accounts, account).await;
        let read = server.configs.read(&holder, layer, Named::Config);
        serde_json::to_value(read.await.unwrap()).unwrap()
    }

    /// A user's credential names a source only where a machine the account owns, by the
    /// server's record of it, reads it: in a target started from such a machine, while no
    /// target of either layer has its name, and in that machine's rows. Such a target's
    /// password names the machine it may be read on by its id. Anywhere else a source is
    /// refused where it is written. An entry that comes to name a source where no machine
    /// of the account's own reads it, as its machine is revoked or a target takes its
    /// name, is left out of every launch, nothing of the system's taking its name's
    /// place, and marked as listed, never refusing the launch, a change of another row or
    /// a sign-in; written again, it is refused. A target whose origin routes to another
    /// machine of the name, the account's own hidden or out of date, is marked and
    /// refused so too. At a launch, the rows of a machine are read as bound only on the
    /// account's own machine, found by its id. The system's may name any source. What
    /// each layer is described to write offers the sources exactly there, and each row as
    /// the account reads it says whether it may name one, which a subscription to it
    /// follows as its machine changes.
    #[tokio::test]
    async fn a_users_credential_source_is_admitted_only_on_its_own_machine() {
        let hosted = Hosted::start().await;
        account(&hosted.app.accounts, "bob", Role::User).await;
        let _gpu = system(&hosted, "gpu", &["alice"]).await;
        let _shared = system(&hosted, "shared", &["alice"]).await;
        let _bobs = owned(&hosted, "bob", "shared").await;
        let mut mine = owned(&hosted, "alice", "mine").await;
        let alice = caller(&hosted.app.accounts, "alice").await;
        let set =
            async |account, layer, row, body: &str| hosted.set(account, layer, row, body).await;
        let keyed = format!("{PROVIDER}api_key: {{env: KEY}}\n");
        let shared = set("root", Layer::System, entry("providers", "shared"), &keyed);
        shared.await.unwrap();
        let target = |origin: &str| {
            format!("host: lab\ntransport: {{ssh: {{user: u, password: {{env: PW}}}}}}\n{origin}")
        };
        let headed = "{transport: streamable_http, url: 'http://127.0.0.1:1/mcp', \
                      headers: {authorization: {env: TOKEN}}}";
        let jump = "{host: jump, transport: {ssh: {}}}";
        let lab = || entry("targets", "lab");
        let password = path(&["targets", "lab", "transport", "ssh", "password", "env"]);
        let header = |row: &[&str]| path(&[row, &["headers", "authorization", "env"]].concat());
        let refusals = [
            (
                entry("providers", "own"),
                keyed.clone(),
                path(&["providers", "own", "api_key", "env"]),
            ),
            (
                entry("mcp", "search"),
                headed.into(),
                header(&["mcp", "search"]),
            ),
            (lab(), target("origin: gpu"), password.clone()),
            (lab(), target("origin: shared"), password.clone()),
            (lab(), target(""), password.clone()),
            (
                machined("gpu", "mcp", "db"),
                headed.into(),
                header(&["machines", "gpu", "mcp", "db"]),
            ),
        ];
        for (row, body, at) in refusals {
            let written = set("alice", Layer::User, row.clone(), &body).await;
            assert_eq!(refused(written), [(Layer::User, Some(row), at)]);
        }
        let own = target("origin: mine");
        let named = vec![(entry("targets", "mine"), put(jump)), (lab(), put(&own))];
        let named =
            hosted
                .app
                .configs
                .change(alice.leave(), Layer::User, Named::Config, named, Vec::new());
        assert_eq!(
            refused(named.await.map(drop)),
            [(Layer::User, Some(lab()), password.clone())]
        );
        let (root, mines) = (
            caller(&hosted.app.accounts, "root").await,
            entry("targets", "mine"),
        );
        set("root", Layer::System, mines.clone(), jump)
            .await
            .unwrap();
        let shadowed = set("alice", Layer::User, lab(), &own).await;
        assert_eq!(
            refused(shadowed),
            [(Layer::User, Some(lab()), password.clone())]
        );
        let unshadowed = vec![(mines.clone(), Change::Delete)];
        let unshadowed = hosted.app.configs.change(
            root.leave(),
            Layer::System,
            Named::Config,
            unshadowed,
            Vec::new(),
        );
        unshadowed.await.unwrap();
        set("alice", Layer::User, lab(), &own).await.unwrap();
        let db = machined("mine", "mcp", "db");
        set("alice", Layer::User, db.clone(), headed).await.unwrap();
        let unbound = entry("targets", "jump");
        set("alice", Layer::User, unbound.clone(), jump)
            .await
            .unwrap();
        // As the account reads its rows, each says whether a source may be written in it.
        let follow = (hosted.app.configs).follow(
            alice.leave().into(),
            alice.account.id,
            (Named::Config, TheirSkills::Hidden),
        );
        let (read, _) = follow.await.unwrap();
        let sources = |row: &Row| {
            let found = read.entries.iter().find(|entry| entry.row == *row).unwrap();
            let skyhook_display::config::effective::Shown::Written(written) = &found.shown else {
                panic!("an account's own row reads as written");
            };
            written.sources
        };
        assert_eq!(
            [lab(), db.clone(), unbound].map(|row| sources(&row)),
            [true, true, false]
        );

        let launched = async |rooted: Option<MachineId>| {
            let skyhook = "skyhook".parse().unwrap();
            let configs = &hosted.app.configs;
            let effective = configs.effective(alice.account.id, &skyhook, rooted, Got::default());
            let shared = effective.await.unwrap().shared;
            let reader = shared
                .config
                .targets
                .entries
                .get("lab")
                .map(|lab| lab.reader);
            let (config, _) = shared.rooted();
            (reader, config.mcp.contains_key("db"))
        };
        let bound = Some(skyhook::target::Reader::Machine(mine.id));
        assert_eq!(launched(None).await, (bound, false));
        assert_eq!(launched(Some(mine.id)).await, (bound, true));
        // A system machine of the name is never read as the account's, whatever the
        // account owns as the launch reads it.
        let systems_mine = system(&hosted, "mine", &["alice"]).await;
        let systems = Some(systems_mine.id);
        assert_eq!(launched(systems).await, (bound, false));

        let faults = async || {
            let listed = listed(&hosted.app, "alice", Layer::User).await;
            let entries = listed["entries"].as_array().unwrap().iter();
            let faulted = entries.filter(|entry| entry.get("fault").is_some());
            Vec::from_iter(faulted.map(|entry| (entry["name"].clone(), entry["fault"].clone())))
        };
        let origin = (
            serde_json::json!("lab"),
            serde_json::json!({"unowned_origin": "mine"}),
        );
        // Neither changes nor sign-ins are refused for a stale entry, which a rewrite with
        // its source is.
        let unrefused = async || {
            let other = set(
                "alice",
                Layer::User,
                entry("modes", "other"),
                "{capabilities: [read]}",
            );
            other.await.unwrap();
            let provider = "x".parse().unwrap();
            let signing = hosted
                .app
                .configs
                .provider(alice.account.id, Layer::User, &provider);
            signing.await.unwrap();
            let again = set("alice", Layer::User, lab(), &own).await;
            assert_eq!(
                refused(again),
                [(Layer::User, Some(lab()), password.clone())]
            );
        };
        // The system's target and the row of its own same-named machine.
        let systems_lab = "{host: sys, transport: {ssh: {user: sys}}}";
        set("root", Layer::System, lab(), systems_lab)
            .await
            .unwrap();
        set("root", Layer::System, db.clone(), HTTP).await.unwrap();
        assert_eq!(launched(None).await, (bound, false));
        assert_eq!(faults().await, []);

        // The account's own machine no target, hidden or out of date, so that its name
        // routes to the system's: the target is marked and kept from sessions by the
        // router, still in its name's place.
        let sessions = hosted.connect("alice").await;
        // What a subscription holds follows the machines as a fresh read does.
        let mut following = Subscriber::new(&sessions, TheirSkills::Hidden).await;
        let shown = |target| crate::link::MachineSettings {
            target: Some(target),
            ..Default::default()
        };
        let hidden = shown(crate::link::Visibility::Hidden);
        let settings = hosted.app.links.set(alice.leave(), mine.id.into(), hidden);
        settings.await.unwrap();
        assert_eq!(launched(None).await, (bound, false));
        assert_eq!(faults().await, std::slice::from_ref(&origin));
        following.catch_up().await;
        unrefused().await;
        let visible = shown(crate::link::Visibility::Visible);
        let settings = hosted.app.links.set(alice.leave(), mine.id.into(), visible);
        settings.await.unwrap();
        assert_eq!(faults().await, []);
        following.catch_up().await;
        mine.outdate(&hosted, &sessions).await;
        assert_eq!(launched(None).await, (bound, false));
        assert_eq!(faults().await, std::slice::from_ref(&origin));
        following.catch_up().await;
        unrefused().await;

        // A stale target still shadows the system target. The system machine's
        // own MCP row remains independent of the account's machine.
        let stale = async |faulted: Vec<(serde_json::Value, serde_json::Value)>| {
            assert_eq!(launched(None).await, (None, false));
            assert_eq!(launched(systems).await, (None, true));
            assert_eq!(faults().await, faulted);
            unrefused().await;
        };
        set("root", Layer::System, mines.clone(), jump)
            .await
            .unwrap();
        stale(vec![origin.clone()]).await;
        let unshadowed = vec![(mines, Change::Delete)];
        let unshadowed = hosted.app.configs.change(
            root.leave(),
            Layer::System,
            Named::Config,
            unshadowed,
            Vec::new(),
        );
        unshadowed.await.unwrap();
        let machine = crate::link::Role::Machine;
        let revoked = hosted
            .app
            .links
            .revoke(alice.leave(), machine, mine.id.into());
        revoked.await.unwrap().await;
        stale(vec![origin]).await;
        following.catch_up().await;

        fn secrets(shape: &Shape, found: &mut BTreeSet<(&'static str, usize)>) {
            use skyhook_base::decode::Sources;
            let mut found_one = |kind, sources: &[_]| {
                found.insert((kind, sources.len()));
            };
            match shape {
                Shape::Secret(Sources::None) => found_one("none", &[]),
                Shape::Secret(Sources::Any(choices)) => found_one("any", choices),
                Shape::Secret(Sources::Bound(choices)) => found_one("bound", choices),
                Shape::Record(record) => {
                    let variants = record.tag.iter().flat_map(|tag| &tag.variants);
                    let fields = variants.flat_map(|variant| &variant.record.fields);
                    for field in record.fields.iter().chain(fields) {
                        secrets(&field.shape, found);
                    }
                }
                Shape::Map { value: shape, .. } | Shape::List { item: shape, .. } => {
                    secrets(shape, found);
                }
                Shape::Either(shapes) => shapes.iter().for_each(|shape| secrets(shape, found)),
                Shape::OneOf(choices) => {
                    choices
                        .iter()
                        .for_each(|choice| secrets(&choice.shape, found));
                }
                _ => {}
            }
        }
        let described = |caller, layer, key: &str| {
            let schema = hosted.app.configs.schema(caller, layer, Named::Config);
            let Shape::Record(document) = schema.unwrap().shape else {
                panic!("a document is a record");
            };
            let mut found = BTreeSet::new();
            secrets(&document.field(key).unwrap().shape, &mut found);
            Vec::from_iter(found)
        };
        // A machine's server started with an environment writes its values alone.
        let (any, bound, none) = (("any", 3), ("bound", 3), ("none", 0));
        for (key, user, system) in [
            ("providers", vec![none], vec![any]),
            ("mcp", vec![none], vec![any]),
            ("targets", vec![bound], vec![any]),
            ("machines", vec![bound, none], vec![any, none]),
        ] {
            assert_eq!(described(&alice, Layer::User, key), user, "{key}");
            assert_eq!(described(&root, Layer::System, key), system, "{key}");
        }
    }

    /// A change is refused, and nothing changed, when what it makes would not decode:
    /// by itself, or over the system's layer, each refusal in the entry that writes it,
    /// where it does. A user's entry may name what the system's layer defines.
    #[tokio::test]
    async fn a_change_whose_merged_configuration_does_not_decode_changes_nothing() {
        let (_data, server, root, alice) = fixture().await;
        let target = "host: box\ntransport: {ssh: {}}\nvia: jump\n";
        let route = |name| (entry("targets", name), put(target));
        let routes = vec![route("box"), route("another"), route("box")];
        let routed = change(&server, alice, Layer::User, routes).await;
        let refusal = |name| {
            let row = Some(entry("targets", name));
            (Layer::User, row, path(&["targets", name, "via"]))
        };
        assert_eq!(refused(routed), [refusal("box"), refusal("another")]);
        let codec = PROVIDER.replace("chat_completions", "chat");
        let unknown = set(
            &server,
            alice,
            Layer::User,
            entry("providers", "own"),
            &codec,
        );
        let row = Some(entry("providers", "own"));
        let refusal = (Layer::User, row, path(&["providers", "own", "codec"]));
        assert_eq!(refused(unknown.await), [refusal]);
        let read = listed(&server, "alice", Layer::User).await;
        assert_eq!(read, serde_json::json!({"entries": [], "values": []}));

        let jump = "host: jump\ntransport: {ssh: {}}\n";
        let defined = set(&server, root, Layer::System, entry("targets", "jump"), jump);
        defined.await.unwrap();
        let routed = set(&server, alice, Layer::User, entry("targets", "box"), target);
        routed.await.unwrap();
        // The system's layer is checked alone: what an account lays over it is the
        // account's to mend.
        let removed = change(
            &server,
            root,
            Layer::System,
            vec![(entry("targets", "jump"), Change::Delete)],
        );
        removed.await.unwrap();
    }

    /// A target is written routed through the layers' own targets and the machines its
    /// writer may name then, and a machine's rows are written for those machines alone:
    /// in an account's layer those the account may use, and in the system's the system's
    /// machines. Any other name is refused where it is written. A hidden machine is no
    /// target, but its sessions still root there, so its rows are still written.
    #[tokio::test]
    async fn a_target_is_written_routed_only_through_targets_and_machines_its_writer_may_name() {
        let hosted = Hosted::start().await;
        account(&hosted.app.accounts, "bob", Role::User).await;
        let gpu = system(&hosted, "gpu", &["alice"]).await;
        let _bobs = owned(&hosted, "bob", "bobs").await;
        let _mine = owned(&hosted, "alice", "mine").await;
        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let alice = caller(&hosted.app.accounts, "alice").await.leave();
        let written =
            async |leave, layer, row, body: &str| match set(&hosted.app, leave, layer, row, body)
                .await
            {
                Ok(()) => None,
                Err(Error::Refused(refused)) => Some(refused[0].clone()),
                Err(error) => panic!("{error}"),
            };
        let routed = async |leave, layer, edge: &str, named: &str| {
            let target = format!("host: lab\ntransport: {{ssh: {{}}}}\n{edge}: {named}\n");
            let refused = written(leave, layer, entry("targets", "lab-db"), &target).await;
            refused.map(|refused| refused.to_string())
        };
        for (leave, layer, origin) in [
            (alice, Layer::User, "gpu"),
            (alice, Layer::User, "mine"),
            (root, Layer::System, "gpu"),
        ] {
            assert_eq!(
                routed(leave, layer, "origin", origin).await,
                None,
                "{origin}"
            );
            let row = machined(origin, "mcp", "db");
            assert_eq!(written(leave, layer, row, STDIO).await, None, "{origin}");
        }
        for (leave, layer, origin) in [
            (alice, Layer::User, "bobs"),
            (root, Layer::System, "mine"),
            (alice, Layer::User, "buld-1"),
        ] {
            let refused = routed(leave, layer, "origin", origin).await.unwrap();
            let named = format!("`targets.lab-db.origin`: no target or machine named `{origin}`");
            assert!(refused.ends_with(&named), "{refused}");
            let row = machined(origin, "mcp", "db");
            let refused = written(leave, layer, row.clone(), STDIO).await.unwrap();
            assert_eq!(refused.row, Some(row));
            assert_eq!(refused.path, path(&["machines", origin]));
            assert_eq!(refused.message, format!("no machine named `{origin}`"));
        }
        let hidden = crate::link::MachineSettings {
            target: Some(crate::link::Visibility::Hidden),
            ..Default::default()
        };
        let hide = hosted.app.links.set(root, gpu.id.into(), hidden);
        hide.await.unwrap();
        let row = machined("gpu", "mcp", "db");
        assert_eq!(written(root, Layer::System, row, STDIO).await, None);
        assert!(routed(root, Layer::System, "origin", "gpu").await.is_some());
        let shown = crate::link::MachineSettings {
            target: Some(crate::link::Visibility::Visible),
            ..Default::default()
        };
        hosted
            .app
            .links
            .set(root, gpu.id.into(), shown)
            .await
            .unwrap();
        // A machine is no jump.
        let unjumpable = "`targets.lab-db.via`: target `lab-db`: `via` must name a target of \
                          type `ssh`; `gpu` is `daemon`";
        for (leave, layer) in [(alice, Layer::User), (root, Layer::System)] {
            let jumping = routed(leave, layer, "via", "gpu").await.unwrap();
            assert!(jumping.ends_with(unjumpable), "{jumping}");
        }
        let looped = routed(root, Layer::System, "via", "lab-db").await.unwrap();
        assert!(looped.ends_with("a cycle at `lab-db`"), "{looped}");
    }

    /// A server of the top level, of either layer, is central, offered wherever a session
    /// is rooted and called from the server's process, so it is reached over HTTP and
    /// starts nothing: one that runs a command is refused there, saying where it goes,
    /// and kept under the machine it runs on.
    #[tokio::test]
    async fn a_server_of_the_top_level_that_runs_a_command_is_set_under_its_machine() {
        let hosted = Hosted::start().await;
        let _mine = owned(&hosted, "alice", "mine").await;
        let _gpu = system(&hosted, "gpu", &[]).await;
        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let alice = caller(&hosted.app.accounts, "alice").await.leave();
        let started = "{transport: streamable_http, url: 'http://127.0.0.1:1/mcp', \
                       start_command: [server]}";
        for (leave, layer) in [(alice, Layer::User), (root, Layer::System)] {
            for body in [STDIO, started] {
                let top = set(&hosted.app, leave, layer, entry("mcp", "files"), body);
                let Err(Error::Refused(refused)) = top.await else {
                    panic!("a command server was kept at the top level of {layer}");
                };
                let [refusal] = &refused[..] else {
                    panic!("{refused:?}");
                };
                assert_eq!(refusal.path, path(&["mcp", "files"]));
                let message = "only a server reached over HTTP without a command to start is \
                               admitted here; one that runs a command is set under the machine \
                               it runs on, as `machines.<machine>.mcp.files`";
                assert_eq!(refusal.message, message);
            }
        }
        let kept = [
            (alice, Layer::User, entry("mcp", "search"), HTTP),
            (alice, Layer::User, machined("mine", "mcp", "files"), STDIO),
            (root, Layer::System, entry("mcp", "search"), HTTP),
            (root, Layer::System, machined("gpu", "mcp", "files"), STDIO),
        ];
        for (leave, layer, row, body) in kept {
            set(&hosted.app, leave, layer, row, body).await.unwrap();
        }
    }

    /// A system's central server is offered to the accounts it is granted to, as the
    /// server's configuration is read for each launch: to every account from its making,
    /// until an admin narrows it to accounts by name, in the same save or later. Its grants
    /// stay with it through a change and a rename, and go with it: one made again is new.
    /// An admin's account is offered every one. An account's own central server is its own,
    /// with no grant, and nothing of a system server an account is not offered reaches it,
    /// not even in a refusal. Only an entry
    /// the system's `mcp` holds is granted, to an account that exists.
    #[tokio::test]
    async fn a_central_server_is_offered_to_its_grantees() {
        let (_data, server, root, alice) = fixture().await;
        account(&server.accounts, "bob", Role::User).await;
        let product: HostName = "skyhook".parse().unwrap();
        let offered = async |name| {
            let id = server.accounts.named(name).await.id;
            let effective = server.configs.effective(id, &product, None, Got::default());
            let mcp = effective.await.unwrap().shared.config.mcp;
            Vec::from_iter(mcp.into_keys())
        };
        let changes = |changes| change(&server, root, Layer::System, changes);
        let named = |name: &str| Grantee::Account(name.parse().unwrap());
        changes(vec![(entry("mcp", "search"), put(HTTP))])
            .await
            .unwrap();
        set(&server, alice, Layer::User, entry("mcp", "own"), HTTP)
            .await
            .unwrap();
        assert_eq!(offered("alice").await, ["own", "search"]);
        assert_eq!(offered("bob").await, ["search"]);
        let narrow = || entry("mcp", "narrow");
        let narrowed = vec![
            (narrow(), put(HTTP)),
            (narrow(), Change::Withdraw(Grantee::Every)),
            (narrow(), Change::Grant(named("alice"))),
        ];
        changes(narrowed).await.unwrap();
        assert_eq!(offered("alice").await, ["narrow", "own", "search"]);
        assert_eq!(offered("bob").await, ["search"]);
        assert_eq!(offered("root").await, ["narrow", "search"]);
        let edited = HTTP.replace("127.0.0.1:1", "127.0.0.1:2");
        changes(vec![(narrow(), put(&edited))]).await.unwrap();
        let find = "find".parse().unwrap();
        changes(vec![(narrow(), Change::Rename(find))])
            .await
            .unwrap();
        assert_eq!(offered("bob").await, ["search"]);
        let access = server.configs.access("find".parse().unwrap()).await;
        let accounts = vec!["alice".parse().unwrap()];
        let every = false;
        assert_eq!(access.unwrap(), Access { every, accounts });
        let find = || entry("mcp", "find");
        changes(vec![(find(), Change::Grant(Grantee::Every))])
            .await
            .unwrap();
        assert_eq!(offered("bob").await, ["find", "search"]);
        let withdrawn = vec![
            (find(), Change::Withdraw(Grantee::Every)),
            (find(), Change::Withdraw(named("alice"))),
        ];
        changes(withdrawn).await.unwrap();
        assert_eq!(offered("alice").await, ["own", "search"]);
        changes(vec![(find(), Change::Delete), (find(), put(HTTP))])
            .await
            .unwrap();
        assert_eq!(offered("bob").await, ["find", "search"]);

        let nobody = changes(vec![(find(), Change::Grant(named("nobody")))]);
        assert!(matches!(nobody.await, Err(Error::NoAccount(_))));
        let absent = changes(vec![(narrow(), Change::Grant(Grantee::Every))]);
        assert!(matches!(absent.await, Err(Error::Absent(_))));
        let own = change(
            &server,
            alice,
            Layer::User,
            vec![(entry("mcp", "own"), Change::Grant(named("bob")))],
        );
        let machine = changes(vec![(
            machined("gpu", "mcp", "db"),
            Change::Grant(Grantee::Every),
        )]);
        for misplaced in [own.await, machine.await] {
            let Err(Error::Misplaced(misplaced)) = misplaced else {
                panic!("a grant of what is no central server was made: {misplaced:?}");
            };
            assert_eq!(misplaced.message, Misplaced::Ungranted.to_string());
        }

        // A stored system row no layer decodes, of a server granted to nobody, is left out
        // of what an account's change is judged over and a provider of its own is read
        // with, so neither is refused for it.
        set(
            &server,
            alice,
            Layer::User,
            entry("providers", "mine"),
            PROVIDER,
        )
        .await
        .unwrap();
        let hidden = entry("mcp", "hidden");
        let stored = move |db: &Db| {
            rows::put(db, None, None, &hidden, None, "transport: nonsense")?;
            let ungranted = "DELETE FROM mcp_grant_every WHERE entry = \
                             (SELECT id FROM named_entry WHERE name = 'hidden')";
            db.execute(ungranted, skyhook::db::params![])
        };
        server.layers.system.write(stored).await.unwrap();
        set(&server, alice, Layer::User, entry("mcp", "own"), HTTP)
            .await
            .unwrap();
        let id = server.accounts.named("alice").await.id;
        let mine = "mine".parse().unwrap();
        let provider = server.configs.provider(id, Layer::User, &mine).await;
        assert!(provider.unwrap().is_some());
    }

    /// A change that leaves new sessions no mode or model to start with is refused where
    /// it is written, with what a launch would say: a value naming nothing, in either
    /// layer, and an account's entry that takes away what the system's value names.
    #[tokio::test]
    async fn a_change_leaving_no_default_mode_or_model_is_refused_where_it_is_written() {
        let (_data, server, root, alice) = fixture().await;
        let put = |leave, layer, row, body: &str| {
            change(&server, leave, layer, vec![(row, self::put(body))])
        };
        let shared = put(root, Layer::System, entry("providers", "shared"), PROVIDER);
        shared.await.unwrap();
        let check = |changed: Result<(), Error>, layer, key: &str, message: &str| {
            let Err(Error::Refused(errors)) = changed else {
                panic!("the change was not refused: {changed:?}");
            };
            let [error] = &errors[..] else {
                panic!("{errors:?}")
            };
            assert_eq!(error.layer, layer);
            assert_eq!(error.row, Some(value(key)));
            assert_eq!(error.path, path(&[key]));
            assert_eq!(error.message, message);
        };
        let model = "default_model";
        let unknown = "model is not configured, expected one of `shared/m`";
        let undeclared = "default_mode is not a declared mode, expected one of `general`";
        for (leave, layer, key, body, message) in [
            (root, Layer::System, model, "shared/none", unknown),
            (alice, Layer::User, model, "shared/n", unknown),
            (root, Layer::System, "default_mode", "missing", undeclared),
        ] {
            check(
                put(leave, layer, value(key), body).await,
                layer,
                key,
                message,
            );
        }

        put(root, Layer::System, value(model), "shared/m")
            .await
            .unwrap();
        let other = PROVIDER.replace("  m:", "  n:");
        let replaced = put(alice, Layer::User, entry("providers", "shared"), &other);
        let unknown = "model is not configured, expected one of `shared/n`";
        check(replaced.await, Layer::System, model, unknown);
    }

    /// For each order and each nonempty subset of a rename and repoint, only
    /// the whole change against the original revisions can commit. Its answer
    /// lists the last surviving writes, in write order rather than document order.
    #[tokio::test]
    async fn batches_check_the_original_rows_and_return_only_surviving_writes() {
        let (_data, server, root, _) = fixture().await;
        let configs = &server.configs;
        let save = |changes, expected| {
            configs.change(root, Layer::System, Named::Config, changes, expected)
        };
        let reader = caller(&server.accounts, "root").await;
        let read = async || {
            let listed = configs
                .read(&reader, Layer::System, Named::Config)
                .await
                .unwrap();
            serde_json::to_value(listed).unwrap()
        };
        let revision = |row: &serde_json::Value| {
            serde_json::from_value::<Revision>(row["revision"].clone()).unwrap()
        };
        let (db, model) = (entry("mcp", "db"), value("default_model"));
        let initial = vec![
            (entry("providers", "local"), put(PROVIDER)),
            (entry("providers", "other"), put(PROVIDER)),
            (db.clone(), put(HTTP)),
            (model.clone(), put("local/m")),
        ];
        let created = save(initial, Vec::new()).await.unwrap();
        let mut stale = created[2].revision.clone();
        set(&server, root, Layer::System, db.clone(), HTTP)
            .await
            .unwrap();

        for (from, to, reverse) in [("local", "gpu", false), ("gpu", "local", true)] {
            let before = read().await;
            let source = entry("providers", from);
            let dest = entry("providers", to);
            let original = revision(&before["entries"][0]);
            let current = revision(&before["entries"][2]);
            let expect = |db_at| {
                vec![
                    (source.clone(), Expected::Revision(original.clone())),
                    (dest.clone(), Expected::Absent),
                    (db.clone(), db_at),
                ]
            };
            let valid = || expect(Expected::Revision(current.clone()));
            let mut pair = [
                (source.clone(), Change::Rename(to.parse().unwrap())),
                (model.clone(), put(&format!("{to}/m"))),
            ];
            if reverse {
                pair.reverse();
            }
            let mut batch = vec![
                (source.clone(), put(PROVIDER)),
                (db.clone(), Change::Delete),
                (db.clone(), put(HTTP)),
                (value("max_child_depth"), put("2")),
                (value("max_child_depth"), Change::Delete),
            ];
            for edits in [&pair[..1], &pair[1..], &pair[..]] {
                let mut trial = batch.clone();
                trial.extend_from_slice(edits);
                for wrong in [Expected::Absent, Expected::Revision(stale.clone())] {
                    let result = save(trial.clone(), expect(wrong)).await;
                    assert!(matches!(result, Err(Error::Stale(row)) if row == db.to_string()));
                }
                if edits.len() == 1 {
                    let at = (Layer::System, Some(model.clone()), path(&["default_model"]));
                    assert_eq!(refused(save(trial, valid()).await.map(drop)), [at]);
                } else {
                    // A grant fails in the store after the row writes have run.
                    let nobody = Grantee::Account("nobody".parse().unwrap());
                    trial.push((db.clone(), Change::Grant(nobody)));
                    let failed = save(trial, valid()).await;
                    assert!(matches!(failed, Err(Error::NoAccount(_))));
                }
                assert_eq!(read().await, before);
            }

            batch.extend(pair);
            let written = save(batch, valid()).await.unwrap();
            let after = read().await;
            let (renamed, recreated) = (&after["entries"][0], &after["entries"][2]);
            assert_eq!(renamed["name"], to);
            assert_eq!(renamed["value"], before["entries"][0]["value"]);
            assert_eq!(after["entries"][1], before["entries"][1]);
            assert_eq!(recreated["name"], "db");
            assert_eq!(after["values"][0]["value"], format!("{to}/m"));
            assert_ne!(revision(renamed), original);
            assert_ne!(revision(recreated), current);
            let mut survivors = [
                (&db, revision(recreated)),
                (&dest, revision(renamed)),
                (&model, revision(&after["values"][0])),
            ];
            if reverse {
                survivors[1..].reverse();
            }
            let answer = written
                .iter()
                .map(|last| (&last.row, last.revision.clone()));
            assert_eq!(Vec::from_iter(answer), survivors);
            stale = current;
        }
    }

    /// A rename names its occupied destination, a value that cannot be renamed or
    /// a missing source at the row that caused the refusal.
    #[tokio::test]
    async fn a_refused_edit_names_its_row() {
        let (_data, server, root, _) = fixture().await;
        let changes = |changes| change(&server, root, Layer::System, changes);
        let local = entry("providers", "local");
        let gpu = entry("providers", "gpu");
        let rename = Change::Rename("gpu".parse().unwrap());
        let taken = vec![
            (gpu.clone(), put(PROVIDER)),
            (local.clone(), put(PROVIDER)),
            (local.clone(), rename.clone()),
        ];
        let at = (Layer::System, Some(gpu), path(&["providers", "gpu"]));
        assert_eq!(refused(changes(taken).await), [at]);
        let named = changes(vec![(value("default_model"), rename.clone())]);
        let Err(Error::Misplaced(misplaced)) = named.await else {
            panic!("a value was renamed");
        };
        assert_eq!(misplaced.row, Some(value("default_model")));
        for change in [Change::Delete, rename] {
            let gone = changes(vec![(local.clone(), change)]).await;
            let Err(Error::Absent(absent)) = gone else {
                panic!("a row the layer does not hold was changed: {gone:?}");
            };
            assert_eq!(absent.row.as_ref(), Some(&local));
        }
    }

    /// Changes that name one revision of their rows, made at once from many tasks, are
    /// checked in the turn that writes them: exactly one is made, every other is refused
    /// as stale, and the rows hold what the one made wrote. Half of them change two rows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn changes_naming_one_revision_at_once_make_exactly_one() {
        let (_data, server, root, _) = fixture().await;
        let (db, other) = (entry("mcp", "db"), entry("mcp", "other"));
        let both = vec![(db.clone(), put(HTTP)), (other.clone(), put(HTTP))];
        change(&server, root, Layer::System, both).await.unwrap();
        // The address the entry `name` of `mcp` is read at, and its revision.
        let held = |read: &serde_json::Value, name: &str| {
            let entries = read["entries"].as_array().unwrap().iter();
            let held = entries.clone().find(|held| held["name"] == name).unwrap();
            let revision = serde_json::from_value(held["revision"].clone()).unwrap();
            (held["value"]["url"].clone(), Expected::Revision(revision))
        };
        for round in 0..10 {
            let read = listed(&server, "root", Layer::System).await;
            let (at_db, at_other) = (held(&read, "db").1, held(&read, "other").1);
            let mut racing = Vec::new();
            for i in 0..12 {
                let configs = server.configs.clone();
                let address = format!("http://127.0.0.1:9/{round}-{i}");
                let body = format!("{{transport: streamable_http, url: '{address}'}}");
                let mut changes = vec![(db.clone(), put(&body))];
                let mut expected = vec![(db.clone(), at_db.clone())];
                if i % 2 == 0 {
                    changes.push((other.clone(), put(&body)));
                    expected.push((other.clone(), at_other.clone()));
                }
                racing.push(tokio::spawn(async move {
                    let made =
                        configs.change(root, Layer::System, Named::Config, changes, expected);
                    (i, address, made.await)
                }));
            }
            let mut made = Vec::new();
            for raced in racing {
                match raced.await.unwrap() {
                    (i, address, Ok(_)) => made.push((i, address)),
                    (_, _, Err(Error::Stale(_))) => {}
                    (_, _, Err(error)) => panic!("refused otherwise: {error:?}"),
                }
            }
            let [(i, address)] = &made[..] else {
                panic!("round {round} made {made:?}");
            };
            let now = listed(&server, "root", Layer::System).await;
            assert_eq!(held(&now, "db").0, serde_json::json!(address));
            let other_now = match i % 2 {
                0 => serde_json::json!(address),
                _ => held(&read, "other").0,
            };
            assert_eq!(held(&now, "other").0, other_now);
        }
    }

    /// A row reads as the value it writes, a key no description has among it, and saving
    /// what it reads keeps the row as it was: a secret written as its value reads as no
    /// more than that it is there, an MCP server's environment values among them, to
    /// every reader, its writer and an admin included, and a save of that keeps the value
    /// its own row holds. A save that keeps a secret its row does not write is refused
    /// there, whatever another row writes at the same place.
    #[tokio::test]
    async fn a_typed_row_round_trips() {
        let hosted = Hosted::start().await;
        let server = &*hosted.app;
        let alice = caller(&server.accounts, "alice").await;
        let id = alice.account.id;
        let alice = alice.leave();
        let bare_body =
            "dialect: anthropic\nmodels:\n  m: {model: x, max_context: 4096, max_output: 512}\n";
        let first = format!("{bare_body}api_key: sk-first\nheaders: {{x-team: red}}\n");
        let written = "dialect: anthropic\napi_key: sk-written\nreasoning_summary: null\n\
                       headers: {x-team: blue}\n\
                       models:\n  m: {model: x, max_context: 4096, max_output: 512}\n";
        let (own, bare) = (entry("providers", "own"), entry("providers", "bare"));
        for (row, body) in [
            (entry("providers", "first"), first.as_str()),
            (own.clone(), written),
            (bare.clone(), bare_body),
        ] {
            set(server, alice, Layer::User, row, body).await.unwrap();
        }
        let read = listed(server, "alice", Layer::User).await;
        let value = read["entries"][1]["value"].clone();
        let mut shown = skyhook_config::yaml::from_str(written).unwrap();
        let kept = skyhook_base::decode::kept_secret();
        shown["api_key"] = kept.clone();
        shown["headers"]["x-team"] = kept.clone();
        assert_eq!(value, shown);
        // A kept secret belongs to the row as earlier edits left it, including a rename.
        let renamed = entry("providers", "renamed");
        let updated = written.replace("sk-written", "sk-updated");
        let edits = vec![
            (own.clone(), put(&updated)),
            (own.clone(), Change::Rename("renamed".parse().unwrap())),
            (renamed.clone(), Change::Put(value)),
            (renamed, Change::Rename("own".parse().unwrap())),
        ];
        change(server, alice, Layer::User, edits).await.unwrap();
        let mut resaved = read.clone();
        resaved["entries"][1]["revision"] = serde_json::json!("7");
        assert_eq!(listed(server, "alice", Layer::User).await, resaved);
        let provider = "own".parse().unwrap();
        let defined = server.configs.provider(id, Layer::User, &provider);
        let defined = defined.await.unwrap().unwrap();
        let held = skyhook_config::yaml::from_str(&defined.revision).unwrap();
        assert_eq!(held, skyhook_config::yaml::from_str(&updated).unwrap());

        let mut unheld = shown.clone();
        unheld["headers"]["x-other"] = kept;
        let saved = change(
            server,
            alice,
            Layer::User,
            vec![(own.clone(), Change::Put(unheld))],
        );
        let at = path(&["providers", "own", "headers", "x-other"]);
        assert_eq!(refused(saved.await), [(Layer::User, Some(own), at)]);
        let mut keeping = skyhook_config::yaml::from_str(bare_body).unwrap();
        keeping["api_key"] = skyhook_base::decode::kept_secret();
        let saved = change(
            server,
            alice,
            Layer::User,
            vec![(bare.clone(), Change::Put(keeping))],
        );
        let at = path(&["providers", "bare", "api_key"]);
        assert_eq!(refused(saved.await), [(Layer::User, Some(bare), at)]);

        let (_mine, _gpu) = (
            owned(&hosted, "alice", "mine").await,
            system(&hosted, "gpu", &["alice"]).await,
        );
        let stdio = "{transport: stdio, start_command: [server], env: {TOKEN: env-marker-41}}";
        let (local, shared) = (
            machined("mine", "mcp", "local"),
            machined("gpu", "mcp", "shared"),
        );
        hosted
            .set("alice", Layer::User, local.clone(), stdio)
            .await
            .unwrap();
        hosted
            .set("root", Layer::System, shared, stdio)
            .await
            .unwrap();
        let reads = async || {
            let mut reads = Vec::new();
            for (account, layer) in [("alice", Layer::User), ("root", Layer::System)] {
                reads.push(listed(server, account, layer).await);
                let caller = caller(&server.accounts, account).await;
                let leave = caller.admin().unwrap_or_else(|_| caller.leave());
                let followed = server.configs.follow(
                    leave.into(),
                    caller.account.id,
                    (Named::Config, TheirSkills::Hidden),
                );
                reads.push(serde_json::to_value(followed.await.unwrap().0).unwrap());
            }
            reads
        };
        let read = reads().await;
        for read in &read {
            let read = read.to_string();
            assert!(
                !read.contains("env-marker-41") && read.contains("TOKEN"),
                "{read}"
            );
        }
        let entries = read[0]["entries"].as_array().unwrap().iter();
        let mut found = entries.filter(|entry| entry["name"] == "local");
        let value = found.next().unwrap()["value"].clone();
        let set = skyhook_base::decode::kept_secret();
        assert_eq!(value["env"], serde_json::json!({"TOKEN": set}));
        let saved = change(
            server,
            alice,
            Layer::User,
            vec![(local, Change::Put(value))],
        );
        saved.await.unwrap();
        let held = server
            .layers
            .system
            .read(move |db| Rows::read(db, Some(id), None))
            .await;
        let held = held.unwrap();
        let machine = held.bodies().find(|(row, _)| row.machine().is_some());
        assert!(machine.unwrap().1.contains("env-marker-41"));
    }

    /// An account's change of the system's entries is laid over the system's:
    /// redefining a target the system's are routed through as any target of
    /// its own may be, though the system's route through it would then fail: the system's
    /// leaves that account's sessions, and the account's layer is never refused for it,
    /// whether the account's redefinition or the system's target comes first.
    #[tokio::test]
    async fn an_accounts_redefinition_of_a_system_jump_is_refused_for_no_system_target() {
        let winrm = "host: b\ntransport: {winrm: {user: u, password: pw, auth: basic, tls: off}}\n";
        let via = "host: p\ntransport: {ssh: {}}\nvia: bastion\n";
        for (prod, bastion) in [
            (via, "host: b2\ntransport: {ssh: {}}\n"),
            (via, winrm),
            (
                "host: p\ntransport: {ssh: {password: sys}}\nvia: bastion\n",
                "host: b\ntransport: {ssh: {password: mine}}\n",
            ),
            (via, "host: b\ntransport: {ssh: {}}\norigin: other\n"),
        ] {
            let (_data, server, root, alice) = fixture().await;
            let system =
                |name, body| set(&server, root, Layer::System, entry("targets", name), body);
            let own = || {
                set(
                    &server,
                    alice,
                    Layer::User,
                    entry("targets", "bastion"),
                    bastion,
                )
            };
            let id = server.accounts.named("alice").await.id;
            let product = "skyhook".parse().unwrap();
            system("bastion", "host: b\ntransport: {ssh: {}}\n")
                .await
                .unwrap();
            system("other", "host: o\ntransport: {ssh: {}}\n")
                .await
                .unwrap();
            own().await.unwrap();
            system("prod", prod).await.unwrap();
            server
                .configs
                .effective(id, &product, None, Got::default())
                .await
                .unwrap();
            let row = entry("targets", "bastion");
            change(&server, alice, Layer::User, vec![(row, Change::Delete)])
                .await
                .unwrap();
            own().await.unwrap();
            server
                .configs
                .effective(id, &product, None, Got::default())
                .await
                .unwrap();
        }
    }

    /// Delegations are entries of each layer, an account's replacing the system's of its
    /// name whole; a system change that removes a model an account's delegation offers
    /// is kept, and the account's configuration leaves that model out.
    #[tokio::test]
    async fn delegations_are_entries_merged_by_name_and_leave_out_a_removed_model() {
        let (_data, server, root, alice) = fixture().await;
        let provider = |model: &str| {
            format!(
                "dialect: compatible\ncodec: chat_completions\nbase_url: http://127.0.0.1:1/v1\n\
                 models:\n  {model}: {{model: x, max_context: 4096, max_output: 512}}\n"
            )
        };
        let (both, replaced) = (
            "{model: beta/coder, children: {beta/coder: Edits}}",
            "{model: own/worker, children: {}}",
        );
        let mixed = "{model: own/worker, children: {own/worker: Local, beta/coder: Edits}}";
        let rows = [
            (
                root,
                Layer::System,
                entry("providers", "beta"),
                provider("coder"),
            ),
            (
                root,
                Layer::System,
                entry("delegations", "both"),
                both.into(),
            ),
            (
                alice,
                Layer::User,
                entry("providers", "own"),
                provider("worker"),
            ),
            (
                alice,
                Layer::User,
                entry("delegations", "mixed"),
                mixed.into(),
            ),
            (
                alice,
                Layer::User,
                entry("delegations", "both"),
                replaced.into(),
            ),
        ];
        for (leave, layer, row, body) in rows {
            set(&server, leave, layer, row, &body).await.unwrap();
        }
        let id = server.accounts.named("alice").await.id;
        let product: HostName = "skyhook".parse().unwrap();
        let runtime = async || {
            let effective = server
                .configs
                .effective(id, &product, None, Got::default())
                .await;
            effective.unwrap().shared.config.into_runtime().unwrap()
        };
        let offered = |runtime: &skyhook::config::RuntimeConfig, name: &str| {
            let children = runtime.delegations()[name].children.iter();
            Vec::from_iter(children.map(|(model, _)| model.to_string()))
        };
        let configured = runtime().await;
        let names = Vec::from_iter(configured.delegations().keys().map(ToString::to_string));
        assert_eq!(names, ["both", "mixed"]);
        assert_eq!(offered(&configured, "both"), Vec::<String>::new());
        assert_eq!(offered(&configured, "mixed"), ["own/worker", "beta/coder"]);
        assert!(configured.left_out().is_empty());
        let removed = vec![(entry("providers", "beta"), Change::Delete)];
        change(&server, root, Layer::System, removed).await.unwrap();
        let configured = runtime().await;
        assert_eq!(offered(&configured, "mixed"), ["own/worker"]);
        assert_eq!(configured.left_out().len(), 1);
    }

    /// A product's settings are its own document, decoded and checked by the product,
    /// holding no machine's rows; a document of a product that is not hosted is refused,
    /// naming what is.
    #[tokio::test]
    async fn a_products_settings_are_checked_by_it_and_an_unhosted_products_refused() {
        let (_data, server, root, _) = fixture().await;
        let tools = || Named::Product("tools".parse().unwrap());
        let put = |row, body: &str| {
            let changes = vec![(row, self::put(body))];
            server
                .configs
                .change(root, Layer::System, tools(), changes, Vec::new())
        };
        put(entry("tools", "a"), "path: /bin/a").await.unwrap();
        put(entry("tools", "b"), "path: /bin/b").await.unwrap();
        let refusal = (Layer::System, Some(value("limit")), path(&["limit"]));
        assert_eq!(refused(put(value("limit"), "1").await.map(drop)), [refusal]);
        for (row, misplaced) in [
            (
                entry("limit", "x"),
                Misplaced::Value("limit".parse().unwrap()),
            ),
            (
                machined("gpu", "mcp", "x"),
                Misplaced::Unmachined("tools".parse().unwrap()),
            ),
        ] {
            let Err(Error::Misplaced(refused)) = put(row.clone(), "1").await else {
                panic!("{row} was placed");
            };
            assert_eq!(
                (refused.row, refused.message),
                (Some(row), misplaced.to_string())
            );
        }

        let other = Named::Product("other".parse().unwrap());
        let changes = vec![(value("limit"), self::put("1"))];
        let unhosted = server
            .configs
            .change(root, Layer::System, other, changes, Vec::new());
        let Err(Error::Unhosted(unhosted)) = unhosted.await else {
            panic!("an unhosted product's settings were changed");
        };
        let hosted = "`other` is not hosted here; the products hosted are `skyhook`, `tools`, \
                      `skyhook-chat`";
        assert_eq!(unhosted.to_string(), hosted);
    }

    /// Settings their product says only the system's layer writes are refused in an
    /// account's layer, and kept in the system's.
    #[tokio::test]
    async fn settings_only_the_system_writes_are_refused_in_an_accounts_layer() {
        let (_data, server, root, alice) = fixture().await;
        let chat = || Named::Product("skyhook-chat".parse().unwrap());
        let put = |leave, layer| {
            let changes = vec![(value("instructions"), self::put("Answer briefly."))];
            server
                .configs
                .change(leave, layer, chat(), changes, Vec::new())
        };
        let Err(Error::Misplaced(refused)) = put(alice, Layer::User).await else {
            panic!("an account wrote the system's settings");
        };
        let only = Misplaced::Layer("skyhook-chat".parse().unwrap());
        assert_eq!(refused.message, only.to_string());
        put(root, Layer::System).await.unwrap();
    }

    /// Each change of the configuration is pushed, once its turn commits, to the
    /// subscriptions that read it, as each reads it: a system change to an account as
    /// it reads the system's entries, and to a signed-in admin as written; an account's
    /// change to that account's, and to a signed-in admin's as that account's; a layer's
    /// instruction text likewise to those of the shared configuration that read that
    /// layer, and none of a product's; a change of an
    /// account's role reads it afresh as the role reads it. What each holds then is what a
    /// fresh read gives, in its order too, after renames, shadowing and entries of the
    /// system's that come after the account's own.
    #[tokio::test]
    async fn a_system_change_reaches_a_subscribed_user_projected() {
        use skyhook_display::config::effective::{
            Configuration, ConfigurationDelta, ConfigurationPush, Origin, Shared, Shown,
        };
        use skyhook_display::remote::ConfigurationSubscription;
        let hosted = Hosted::start().await;
        let subscribe = async |account: &str, named: Named| {
            let skyhook::display::Sessions::Remote(remote) = hosted.connect(account).await else {
                unreachable!("a display connection is remote");
            };
            let subscribed = remote.subscribe_configuration(named, TheirSkills::Hidden);
            let (held, subscription) = crate::tests::bounded(subscribed).await.unwrap();
            (remote, held, subscription)
        };
        let (alice, mut alices, mut alice_follows) = subscribe("alice", Named::Config).await;
        let (root, mut roots, mut root_follows) = subscribe("root", Named::Config).await;
        let tools = Named::Product("tools".parse().unwrap());
        let (_, mut tool_settings, mut tools_follow) = subscribe("alice", tools.clone()).await;
        let next = async |held: &mut Configuration, follows: &mut ConfigurationSubscription| {
            let push = crate::tests::bounded(follows.recv()).await.unwrap();
            held.apply(push.clone());
            push
        };
        let changed =
            async |held: &mut Configuration, follows: &mut ConfigurationSubscription| match next(
                held, follows,
            )
            .await
            {
                ConfigurationPush::Changed(deltas) => deltas,
                push => panic!("a subscriber that keeps up is pushed what changed: {push:?}"),
            };
        let shared = entry("providers", "shared");
        let set =
            async |account, layer, row, body: &str| hosted.set(account, layer, row, body).await;
        set("root", Layer::System, shared.clone(), PROVIDER)
            .await
            .unwrap();
        let [ConfigurationDelta::Entry(read)] = &changed(&mut alices, &mut alice_follows).await[..]
        else {
            panic!("a user is pushed the system's entry that changed");
        };
        assert_eq!((&read.row, &read.layer), (&shared, &Origin::System));
        assert!(
            matches!(read.shown, Shown::Shared(Shared::Provider { .. })),
            "{read:?}"
        );
        let [ConfigurationDelta::Entry(written)] =
            &changed(&mut roots, &mut root_follows).await[..]
        else {
            panic!("an admin is pushed the system's entry that changed");
        };
        assert!(matches!(written.shown, Shown::Written(_)), "{written:?}");
        let own = entry("modes", "own");
        set("alice", Layer::User, own.clone(), "{capabilities: [read]}")
            .await
            .unwrap();
        let [ConfigurationDelta::Entry(mine)] = &changed(&mut alices, &mut alice_follows).await[..]
        else {
            panic!("an account is pushed its own entry that changed");
        };
        assert_eq!((&mine.row, &mine.layer), (&own, &Origin::User));
        // The system's entries after the account's own, one of them shadowed, a value, and
        // a rename.
        let later = entry("modes", "later");
        set(
            "root",
            Layer::System,
            later.clone(),
            "{capabilities: [read]}",
        )
        .await
        .unwrap();
        set(
            "root",
            Layer::System,
            entry("modes", "aside"),
            "{capabilities: [read]}",
        )
        .await
        .unwrap();
        set("root", Layer::System, value("max_child_depth"), "2")
            .await
            .unwrap();
        set(
            "alice",
            Layer::User,
            later.clone(),
            "{capabilities: [read, exec]}",
        )
        .await
        .unwrap();
        let admin = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let renamed = vec![(
            entry("modes", "aside"),
            Change::Rename("first".parse().unwrap()),
        )];
        let renamed =
            hosted
                .app
                .configs
                .change(admin, Layer::System, Named::Config, renamed, Vec::new());
        renamed.await.unwrap();
        for _ in 0..5 {
            changed(&mut alices, &mut alice_follows).await;
        }
        // An admin is pushed the account's own two too, as it reads them.
        for _ in 0..6 {
            changed(&mut roots, &mut root_follows).await;
        }
        let rules = Some("shared rules".to_owned());
        let notices = &hosted.app.links.notices;
        let ruled = (hosted.app.layers).change_instructions(admin, Layer::System, rules, notices);
        ruled.await.unwrap();
        let ruling = ConfigurationDelta::Instructions {
            layer: Layer::System,
            account: None,
            body: Some("shared rules".to_owned()),
        };
        for (held, follows) in [
            (&mut alices, &mut alice_follows),
            (&mut roots, &mut root_follows),
        ] {
            assert_eq!(changed(held, follows).await, std::slice::from_ref(&ruling));
        }
        // An account's own text is pushed to it as its own, and to an admin as that
        // account's.
        let own = caller(&hosted.app.accounts, "alice").await.leave();
        let mine = Some("my rules".to_owned());
        let ruled = (hosted.app.layers).change_instructions(own, Layer::User, mine, notices);
        ruled.await.unwrap();
        let ruling = |account| ConfigurationDelta::Instructions {
            layer: Layer::User,
            account,
            body: Some("my rules".to_owned()),
        };
        for (account, held, follows) in [
            (None, &mut alices, &mut alice_follows),
            (
                Some("alice".parse().unwrap()),
                &mut roots,
                &mut root_follows,
            ),
        ] {
            assert_eq!(changed(held, follows).await, [ruling(account)]);
        }
        // A product's settings are pushed nothing of the instruction text before them.
        let tool = entry("tools", "a");
        let tooled = vec![(tool.clone(), put("path: /bin/a"))];
        let tooled = hosted
            .app
            .configs
            .change(admin, Layer::System, tools, tooled, Vec::new());
        tooled.await.unwrap();
        let pushed = changed(&mut tool_settings, &mut tools_follow).await;
        assert!(matches!(&pushed[..], [ConfigurationDelta::Entry(entry)] if entry.row == tool));
        for (remote, held) in [(&alice, &alices), (&root, &roots)] {
            let fresh = remote.subscribe_configuration(Named::Config, TheirSkills::Hidden);
            let (fresh, _) = crate::tests::bounded(fresh).await.unwrap();
            assert_eq!(*held, fresh);
        }
        // Made an admin, the account's connection reads the system's rows as written, and
        // made a user again, as an account reads them.
        let shown = |held: &Configuration| {
            let found = held.entries.iter().find(|entry| entry.row == shared);
            matches!(found.unwrap().shown, Shown::Written(_))
        };
        for (role, written) in [(Role::Admin, true), (Role::User, false)] {
            let named = "alice".parse().unwrap();
            let set = hosted.app.accounts.set_role(admin, named, role);
            set.await.unwrap();
            let push = next(&mut alices, &mut alice_follows).await;
            assert!(matches!(push, ConfigurationPush::Lagged(_)), "{push:?}");
            assert_eq!(shown(&alices), written);
        }
    }

    /// A product that makes a delegation of its own serves each reader of its settings the
    /// one it makes for the reader's sessions, and pushes it anew as a change to its
    /// settings, or to the shared configuration the system's or the reader's own layer
    /// writes, makes it another.
    #[tokio::test]
    async fn a_products_delegation_follows_its_settings_and_the_shared_configuration() {
        use skyhook_display::config::effective::{ConfigurationDelta, ConfigurationPush};
        let hosted = Hosted::start().await;
        let tools = Named::Product(TOOLS.parse().unwrap());
        let skyhook::display::Sessions::Remote(alice) = hosted.connect("alice").await else {
            unreachable!("a display connection is remote");
        };
        let subscribed = alice.subscribe_configuration(tools.clone(), TheirSkills::Hidden);
        let (held, mut follows) = crate::tests::bounded(subscribed).await.unwrap();
        assert_eq!(held.delegation, None);
        // The delegation pushed next, after what else is pushed of the settings.
        let started = async |follows: &mut skyhook_display::remote::ConfigurationSubscription| loop {
            let push = crate::tests::bounded(follows.recv()).await.unwrap();
            let ConfigurationPush::Changed(deltas) = push else {
                panic!("a subscriber that keeps up is pushed what changed: {push:?}");
            };
            let started = deltas.into_iter().find_map(|delta| match delta {
                ConfigurationDelta::Delegation(made) => Some(
                    made.and_then(|made| made.model)
                        .map(|model| model.to_string()),
                ),
                _ => None,
            });
            if let Some(started) = started {
                return started;
            }
        };
        let set =
            async |account, layer, row, body: &str| hosted.set(account, layer, row, body).await;
        let admin = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let tooled = vec![(entry(TOOLS, "a"), put("path: /bin/a"))];
        let tooled = hosted
            .app
            .configs
            .change(admin, Layer::System, tools, tooled, Vec::new());
        tooled.await.unwrap();
        assert_eq!(started(&mut follows).await.as_deref(), Some("local/m"));
        set(
            "root",
            Layer::System,
            entry("providers", "shared"),
            PROVIDER,
        )
        .await
        .unwrap();
        set("root", Layer::System, value("default_model"), "shared/m")
            .await
            .unwrap();
        assert_eq!(started(&mut follows).await.as_deref(), Some("shared/m"));
        set("alice", Layer::User, entry("providers", "own"), PROVIDER)
            .await
            .unwrap();
        set("alice", Layer::User, value("default_model"), "own/m")
            .await
            .unwrap();
        assert_eq!(started(&mut follows).await.as_deref(), Some("own/m"));
    }

    /// A subscription to a draft's catalog is pushed the catalog anew as a change to its
    /// account's configuration or the system's, to its account's role, or to the machine it
    /// is placed on, makes it another, and not for one that leaves it as it was.
    #[tokio::test]
    async fn a_change_pushes_its_accounts_drafts_the_catalog_anew() {
        use crate::sessions::tests::{SPEAKS, directory, registered, tether};
        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let draft = skyhook_display::Draft {
            product: "skyhook".parse().unwrap(),
            place: skyhook_display::DraftPlace::Own,
            attendance: skyhook_display::Attendance::Attended,
            blocked: skyhook_display::tool::policy::ModeCapabilities::empty(),
        };
        let subscribed = terminal.sessions.subscribe_draft(draft);
        let (catalog, mut drafts) = crate::tests::bounded(subscribed).await.unwrap();
        let models = |catalog: &skyhook_display::DraftCatalog| {
            Vec::from_iter(catalog.catalog.offered_models().map(ToString::to_string))
        };
        assert_eq!(models(&catalog), ["local/m"]);
        let set =
            async |account, layer, row, body: &str| hosted.set(account, layer, row, body).await;
        // A change the catalog does not show pushes nothing.
        set("root", Layer::System, value("max_child_depth"), "2")
            .await
            .unwrap();
        set("alice", Layer::User, entry("providers", "own"), PROVIDER)
            .await
            .unwrap();
        let pushed = crate::tests::bounded(drafts.recv()).await.unwrap().unwrap();
        assert_eq!(models(&pushed), ["local/m", "own/m"]);
        set(
            "root",
            Layer::System,
            entry("providers", "shared"),
            PROVIDER,
        )
        .await
        .unwrap();
        let pushed = crate::tests::bounded(drafts.recv()).await.unwrap().unwrap();
        assert_eq!(models(&pushed), ["local/m", "shared/m", "own/m"]);
        let servers = |catalog: &skyhook_display::DraftCatalog| {
            Vec::from_iter(catalog.catalog.mcp.keys().cloned())
        };

        // An admin is offered a system central server granted to nobody.
        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let narrowed = vec![
            (entry("mcp", "narrow"), put(HTTP)),
            (entry("mcp", "narrow"), Change::Withdraw(Grantee::Every)),
        ];
        change(&hosted.app, root, Layer::System, narrowed)
            .await
            .unwrap();
        for (role, offered) in [(Role::Admin, vec!["narrow"]), (Role::User, Vec::new())] {
            let set = hosted
                .app
                .accounts
                .set_role(root, "alice".parse().unwrap(), role);
            set.await.unwrap();
            let pushed = crate::tests::bounded(drafts.recv()).await.unwrap().unwrap();
            assert_eq!(servers(&pushed), offered);
        }

        // A draft on a machine follows what the machine's change makes of it.
        let mine = owned(&hosted, "alice", "mine").await;
        set("alice", Layer::User, machined("mine", "mcp", "db"), HTTP)
            .await
            .unwrap();
        let skyhook::display::Sessions::Remote(remote) = hosted.connect("alice").await else {
            unreachable!("a display connection is remote");
        };
        let draft = skyhook_display::Draft {
            product: "skyhook".parse().unwrap(),
            place: skyhook_display::DraftPlace::Machine {
                machine: mine.id,
                workspace: None,
            },
            attendance: skyhook_display::Attendance::Attended,
            blocked: skyhook_display::tool::policy::ModeCapabilities::empty(),
        };
        let subscribed = remote.subscribe_draft(draft);
        let (catalog, mut drafts) = crate::tests::bounded(subscribed).await.unwrap();
        assert_eq!(servers(&catalog), ["db"]);
        let alice = caller(&hosted.app.accounts, "alice").await.leave();
        let renamed = crate::link::MachineSettings {
            name: Some("theirs".parse().unwrap()),
            ..Default::default()
        };
        let renamed = hosted.app.links.set(alice, mine.id.into(), renamed);
        renamed.await.unwrap();
        // A rename alone leaves the catalog unchanged. The next edit under the
        // new name must reach the original subscription alongside the old row.
        set(
            "alice",
            Layer::User,
            machined("theirs", "mcp", "files"),
            HTTP,
        )
        .await
        .unwrap();
        let pushed = crate::tests::bounded(drafts.recv()).await.unwrap().unwrap();
        assert_eq!(servers(&pushed), ["db", "files"]);
    }
}
