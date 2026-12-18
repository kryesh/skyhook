//! The configuration an account runs its sessions with, as it reads it: each entry and
//! value of a document, the built-in ones, the system's as its layer is laid beneath the
//! account's, and the account's own, each with the layer it comes from and whether it
//! takes the place of one beneath. Only a signed-in admin reads the system's rows as
//! written; any other reader reads them as [`Config::shared`] projects them, which keeps
//! of each system entry only what the account's sessions run with, and reads none of a
//! machine's. Each entry is made from its own row and what that row depends on alone, so
//! one state of the system's layer serves every reader of it, and a change makes again only
//! the entries of the rows it may alter.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use skyhook::config::{Config, Offered};
use skyhook::db::{Db, DbResult};
use skyhook_base::decode::{Node, Shape};
use skyhook_display::accounts::Role;
use skyhook_display::config::delegation::{DelegationName, LeftOut};
use skyhook_display::config::effective::{
    Configuration, ConfigurationDelta, EffectiveEntry, Instruction, Origin, Routes, Shared, Shown,
    Written,
};
use skyhook_display::mcp::McpDefault;
use skyhook_display::provider::model::{ModelRef, ProviderName};

use super::document::{
    Defined, Diagnostic, Document, Fault, Faults, Layout, MCP, MCP_DEFAULTS, Read, Reading,
    admit_parsed, choose, configuration, configured, defined, target_name,
};
use super::rows::{self, Row, Rows};
use crate::link::{Machines, PeerId};
use crate::{account::AccountId, account::AccountName, account::Asker, layer::Layer};

const PROVIDERS: &str = "providers";
const DELEGATIONS: &str = "delegations";
const DEFAULT_DELEGATION: &str = "default_delegation";

/// How a reader reads the system's rows: as written, or as an account reads them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Reader {
    /// A signed-in admin's connection, which reads the system's layer as written, every
    /// row of it.
    Admin,
    /// Any other, a terminal's among them: the system's rows beneath the account's, each as
    /// [`Config::shared`] projects it, and none of a machine's.
    Account,
}

impl Reader {
    pub(crate) fn of(asker: Asker, role: Role) -> Self {
        match (asker, role) {
            (Asker::Signed(_), Role::Admin) => Self::Admin,
            _ => Self::Account,
        }
    }

    /// Whether the system's row is in scope before checking grants.
    fn may_read_system(self, row: &Row) -> bool {
        self == Self::Admin || row.machine().is_none()
    }
}

/// The first of what `cell` holds, made by `init` the first time it is asked.
fn once<T>(cell: &OnceCell<T>, init: impl FnOnce() -> DbResult<T>) -> DbResult<&T> {
    if let Some(held) = cell.get() {
        return Ok(held);
    }
    let made = init()?;
    Ok(cell.get_or_init(|| made))
}

/// Of the rows of a layer that may be bound to a machine or faulted, its targets and its
/// machines' rows, whether a secret each writes may name where it is read from, and why
/// sessions cannot use it now, where they cannot: the one rule a listing of the layer and
/// a read of the configuration both take. A row of any other kind may name a source in
/// the system's layer and in no account's, and is never faulted.
pub(super) struct Judged {
    rows: HashMap<Row, (bool, Option<Fault>)>,
    /// Whether the layer is the system's, which may name any source.
    system: bool,
    /// The account's rows a session leaves out, as they name a source and are bound to
    /// nothing.
    left_out: Vec<Row>,
}

/// Each target of `rows`, `layer`'s, as it holds by itself.
fn targets_of(rows: &Rows, layer: Layer) -> DbResult<Vec<Defined>> {
    let mut targets = Vec::new();
    for row in rows.keys().filter(|row| target_name(row).is_some()) {
        let node = rows.node(row)?.expect("the layer holds the row");
        targets.push(defined(layer, row, node));
    }
    Ok(targets)
}

/// Whether a row's secrets may be bound to a machine, or its route faulted.
fn judged(row: &Row) -> bool {
    target_name(row).is_some() || row.machine().is_some()
}

impl Judged {
    /// A listing needs nothing else where no row can be faulted, and only targets
    /// from the system's layer where it lists an account's.
    pub(super) fn listed(
        db: &Db,
        document: &Document,
        owner: Option<AccountId>,
        rows: &Rows,
        shape: &Shape,
        online: &HashSet<PeerId>,
    ) -> DbResult<rows::Listed> {
        if !matches!(document, Document::Config(..)) || !rows.keys().any(judged) {
            return rows.listed(shape, |_| None);
        }
        let machines = Machines::read(db, owner, online)?;
        let (layer, system) = match owner {
            Some(_) => (
                Layer::User,
                targets_of(&Rows::system_targets(db)?, Layer::System)?,
            ),
            None => (Layer::System, Vec::new()),
        };
        let judged = Self::of(layer, rows, shape, &system, &machines)?;
        rows.listed(shape, |row| judged.of_row(row).1)
    }

    /// An account's row of the shared configuration may name a source only where it
    /// is bound to a machine the account owns; a target is faulted where its route
    /// does not hold, and an account's row that names a source and is bound to
    /// nothing where it is left out.
    fn of(
        layer: Layer,
        rows: &Rows,
        shape: &Shape,
        system: &[Defined],
        machines: &Machines,
    ) -> DbResult<Self> {
        let mut read = Self {
            rows: HashMap::new(),
            system: layer == Layer::System,
            left_out: Vec::new(),
        };
        let held = Vec::from_iter(rows.keys().filter(|row| judged(row)));
        if held.is_empty() {
            return Ok(read);
        }
        if layer == Layer::User {
            let system = system.iter().map(|(row, _)| row);
            let targets = system.chain(rows.keys()).filter_map(target_name);
            let targets = BTreeSet::from_iter(targets);
            let reading = Reading {
                routes: &machines.targets,
                ..Reading::owning(&machines.owned, shape)
            };
            for row in &held {
                let node = rows.node(row)?.expect("the layer holds the row");
                let judgement = match reading.read(row, node, &targets) {
                    Read::Written => (false, None),
                    Read::Bound(_) => (true, None),
                    Read::LeftOut(fault) => {
                        read.left_out.push((*row).clone());
                        (false, Some(fault))
                    }
                };
                read.rows.insert((*row).clone(), judgement);
            }
        }
        let own = targets_of(rows, layer)?;
        let faults = Faults::read(
            system.iter().chain(&own),
            machines.targets.clone(),
            &read.left_out,
        );
        for row in held {
            let (_, fault) = read.rows.entry(row.clone()).or_insert((read.system, None));
            if fault.is_none() {
                *fault = faults.fault(row);
            }
        }
        Ok(read)
    }

    /// Whether a secret `row` writes may name a source, and why sessions cannot use it.
    fn of_row(&self, row: &Row) -> (bool, Option<Fault>) {
        self.rows.get(row).cloned().unwrap_or((self.system, None))
    }
}

/// What the layers of a document may write, which says where a row's secrets are.
pub(crate) struct Shapes {
    user: Shape,
    system: Shape,
}

impl Shapes {
    pub(super) fn of_layer(&self, layer: Layer) -> &Shape {
        match layer {
            Layer::System => &self.system,
            Layer::User => &self.user,
        }
    }

    pub(super) fn of(document: &Document) -> Self {
        Self {
            user: document.describe(Layer::User),
            system: document.describe(Layer::System),
        }
    }
}

/// A document's system layer as one state of the store holds it, which every reader of
/// that state shares, and what is made of it as it is first asked.
struct System<'a> {
    db: &'a Db,
    document: &'a Document,
    shapes: &'a Shapes,
    online: &'a HashSet<PeerId>,
    rows: Rows,
    /// Each built-in entry, beside the value it writes.
    builtin: Vec<(Row, serde_json::Value)>,
    /// The layer as its writer reads it.
    judged: OnceCell<Judged>,
    machines: OnceCell<Machines>,
    /// Each of its targets as it holds by itself, which every account's routes are judged
    /// over.
    targets: OnceCell<Vec<Defined>>,
}

/// What a composition of providers and delegations offers, and what it leaves out.
struct Offering(Offered);

/// Whether `row` takes part in what delegations offer: a provider, a delegation, or the
/// default delegation.
fn offers(row: &Row) -> bool {
    match row {
        Row::Entry {
            machine: None,
            section,
            ..
        } => [PROVIDERS, DELEGATIONS].contains(&section.as_str()),
        Row::Value { machine: None, key } => key.as_str() == DEFAULT_DELEGATION,
        _ => false,
    }
}

/// Whether what is left out of `row` is read: a delegation, or the default delegation.
fn leaves_out(row: &Row) -> bool {
    offers(row) && !matches!(row, Row::Entry { section, .. } if section.as_str() == PROVIDERS)
}

impl<'a> System<'a> {
    fn read(
        db: &'a Db,
        document: &'a Document,
        shapes: &'a Shapes,
        online: &'a HashSet<PeerId>,
    ) -> DbResult<Self> {
        let rows = Rows::read(db, None, document.product())?;
        let builtin = match document {
            Document::Config(..) => builtin_rows(&Config::default()),
            Document::Settings(..) => Vec::new(),
        };
        Ok(Self {
            db,
            document,
            shapes,
            online,
            rows,
            builtin,
            judged: OnceCell::new(),
            machines: OnceCell::new(),
            targets: OnceCell::new(),
        })
    }

    fn judges(&self, row: &Row) -> bool {
        matches!(self.document, Document::Config(..)) && judged(row)
    }

    fn machines(&self) -> DbResult<&Machines> {
        once(&self.machines, || {
            Machines::read(self.db, None, self.online)
        })
    }

    fn targets(&self) -> DbResult<&[Defined]> {
        let targets = once(&self.targets, || targets_of(&self.rows, Layer::System))?;
        Ok(targets)
    }

    fn builtin(&self, row: &Row) -> Option<&serde_json::Value> {
        let found = self.builtin.iter().find(|(held, _)| held == row);
        found.map(|(_, value)| value)
    }

    /// What `row` of `rows`, `layer`'s, makes of the shared configuration by itself: none
    /// where it does not decode alone, or is a product's.
    fn decoded<'r>(&self, rows: &'r Rows, layer: Layer, row: &Row) -> DbResult<Option<&'r Config>> {
        let Document::Config(declared, _) = self.document else {
            return Ok(None);
        };
        rows.decoded(row, |row, node| {
            alone(declared, layer, row, node.clone()).ok()
        })
    }

    /// `row`, the layer's, as its writer reads it.
    fn written(&self, row: &Row) -> DbResult<Written> {
        let judgement = match self.judges(row) {
            true => once(&self.judged, || {
                Judged::of(
                    Layer::System,
                    &self.rows,
                    &self.shapes.system,
                    &[],
                    self.machines()?,
                )
            })?
            .of_row(row),
            false => (true, None),
        };
        let mut written = written(&self.rows, row, &self.shapes.system, judgement)?;
        if let Row::Entry { name, .. } = row
            && self.document.granted(Layer::System, row).is_ok()
        {
            written.granted = super::grants::access(self.db, name.as_str())?;
        }
        Ok(written)
    }

    /// What `user`'s providers and delegations, each decoded by itself, laid over the
    /// layer's, each decoded once by itself, offer, the layer's row `beneath` in place of
    /// the user's where it is given: an entry that does not decode offers nothing.
    fn offering(&self, user: &Rows, beneath: Option<&Row>) -> DbResult<Offering> {
        let (mut models, mut delegations, mut default) = (HashSet::new(), Vec::new(), None);
        let layers = [(&self.rows, Layer::System), (user, Layer::User)];
        for (rows, layer) in layers {
            for row in rows.keys().filter(|row| offers(row)) {
                let replaced = beneath == Some(row);
                let over = match layer {
                    Layer::System => user.holds(row) && !replaced,
                    Layer::User => replaced,
                };
                if over {
                    continue;
                }
                let Some(decoded) = self.decoded(rows, layer, row)? else {
                    continue;
                };
                models.extend(decoded.models().map(|(model, _)| model));
                delegations.extend(&decoded.delegations);
                default = decoded.default_delegation.as_ref().or(default);
            }
        }
        let configured = |model: &ModelRef| models.contains(model);
        Ok(Offering(Offered::of(delegations, default, configured)))
    }
}

/// `row` of `rows` as it is read, at its revision: every secret written as its value read
/// as set, of a document `shape` describes, as `judged` judges it.
fn written(
    rows: &Rows,
    row: &Row,
    shape: &Shape,
    (sources, fault): (bool, Option<Fault>),
) -> DbResult<Written> {
    let (value, revision) = rows.shown(row, shape)?;
    Ok(Written {
        value,
        revision,
        sources,
        fault,
        granted: None,
    })
}

/// What both readers of an account share at one state of the store, over the
/// system's layer of that state, and what is made of it as it is first asked.
struct Own<'s, 'a> {
    system: &'s System<'a>,
    account: AccountId,
    user: Rows,
    /// The system's central MCP servers not granted to the account, of an account's
    /// reader, which it reads nothing of.
    withheld: OnceCell<HashSet<Row>>,
    judged: OnceCell<Judged>,
    machines: OnceCell<Machines>,
    offering: OnceCell<Offering>,
}

/// An account's own rows of `system`'s document.
fn own_rows(system: &System<'_>, account: AccountId) -> DbResult<Rows> {
    let (db, product) = (system.db, system.document.product());
    Rows::read(db, Some(account), product)
}

impl<'s, 'a> Own<'s, 'a> {
    fn new(system: &'s System<'a>, account: AccountId, user: Rows) -> Self {
        Self {
            system,
            account,
            user,
            withheld: OnceCell::new(),
            judged: OnceCell::new(),
            machines: OnceCell::new(),
            offering: OnceCell::new(),
        }
    }

    /// Whether the reader reads `row` of the system's: an admin every one, any other
    /// those it is offered, of no machine.
    fn shows_system(&self, reader: Reader, row: &Row) -> DbResult<bool> {
        if !reader.may_read_system(row) || !self.system.rows.holds(row) {
            return Ok(false);
        }
        if reader == Reader::Account && self.system.document.granted(Layer::System, row).is_ok() {
            let withheld = once(&self.withheld, || {
                Ok(Rows::withheld(self.system.db, self.account)?
                    .into_iter()
                    .collect())
            })?;
            return Ok(!withheld.contains(row));
        }
        Ok(true)
    }

    /// Every row the reader may read an entry of.
    fn rows(&self, reader: Reader) -> BTreeSet<&Row> {
        let builtin = self.system.builtin.iter().map(|(row, _)| row);
        let system = self
            .system
            .rows
            .keys()
            .filter(|row| reader.may_read_system(row));
        builtin.chain(system).chain(self.user.keys()).collect()
    }

    fn offering(&self) -> DbResult<&Offering> {
        once(&self.offering, || self.system.offering(&self.user, None))
    }

    /// The entry the reader reads of `row`, none where it reads none.
    fn entry(&self, reader: Reader, row: &Row) -> DbResult<Option<EffectiveEntry>> {
        let builtin = self.system.builtin(row);
        let system = self.shows_system(reader, row)?;
        let (layer, replaces, shown, replaced) = if self.user.holds(row) {
            let judgement = match self.system.judges(row) {
                true => self.judged()?.of_row(row),
                false => (false, None),
            };
            let written = written(&self.user, row, &self.system.shapes.user, judgement)?;
            let replaces = system || builtin.is_some();
            let replaced = match reader {
                Reader::Admin if system => Some(self.system_entry(reader, row, true)?),
                _ => None,
            };
            (Origin::User, replaces, Shown::Written(written), replaced)
        } else if system {
            return self.system_entry(reader, row, false).map(Some);
        } else if let Some(value) = builtin {
            (Origin::BuiltIn, false, Shown::BuiltIn(value.clone()), None)
        } else {
            return Ok(None);
        };
        Ok(Some(EffectiveEntry {
            row: row.clone(),
            layer,
            replaces,
            shown,
            left_out: self.left_out(row, false)?,
            starts: self.starts(row)?,
            replaced: replaced.map(Box::new),
        }))
    }

    /// The entry the reader reads of `row`, the system's, which it shows: as the
    /// configuration it reads composes it, or, where the account's own row `replaced` it,
    /// as that composes it with the system's row in the place of the account's.
    fn system_entry(&self, reader: Reader, row: &Row, replaced: bool) -> DbResult<EffectiveEntry> {
        let shown = match reader {
            Reader::Admin => Shown::Written(self.system.written(row)?),
            Reader::Account => Shown::Shared(self.shared(row)?),
        };
        Ok(EffectiveEntry {
            row: row.clone(),
            layer: Origin::System,
            replaces: self.system.builtin(row).is_some(),
            shown,
            left_out: self.left_out(row, replaced)?,
            starts: self.starts(row)?,
            replaced: None,
        })
    }

    /// Of an MCP server's entry, whether the reader's new sessions start the server of its
    /// name unless their opening says otherwise, as their launch decides it of the system's
    /// and the account's rows of it and of the choice of the servers beside it: none where
    /// those do not decode together.
    fn starts(&self, row: &Row) -> DbResult<Option<McpDefault>> {
        let Document::Config(declared, _) = self.system.document else {
            return Ok(None);
        };
        let Row::Entry {
            machine,
            section,
            name,
        } = row
        else {
            return Ok(None);
        };
        if section.as_str() != MCP {
            return Ok(None);
        }
        let choices = Row::Value {
            machine: machine.clone(),
            key: MCP_DEFAULTS.parse().expect("a key is a name"),
        };
        // An account's own machine never takes a system machine's defaults.
        let own = match machine {
            Some(name) => self.machines()?.owned.contains_key(name),
            None => false,
        };
        let layer = |rows: &Rows| -> DbResult<Vec<(&Row, Node)>> {
            let mut laid = Vec::new();
            for held in [row, &choices] {
                if let Some(node) = rows.node(held)? {
                    laid.push((held, node.clone()));
                }
            }
            Ok(laid)
        };
        let system = if own {
            Vec::new()
        } else {
            layer(&self.system.rows)?
        };
        let laid = (system, Some(layer(&self.user)?));
        let decode = |merged| configuration(declared, merged);
        let none = BTreeSet::new();
        let Ok(shared) = admit_parsed(&Layout::shared(), laid, &none, None, decode) else {
            return Ok(None);
        };
        let (mut config, chosen) = shared.rooted();
        choose(&mut config.mcp, &chosen);
        Ok(config.mcp.get(name.as_str()).map(|server| server.default))
    }

    /// What a target written in each layer the reader writes may name of the others: of
    /// the shared configuration, the targets a session of the layer's writer may use, its
    /// targets given as a session is given them and laid over the machines it may name.
    fn routes(&self, reader: Reader) -> DbResult<Vec<Routes>> {
        if !matches!(self.system.document, Document::Config(..)) {
            return Ok(Vec::new());
        }
        let system = self.system.targets()?;
        let own = targets_of(&self.user, Layer::User)?;
        let left_out = &self.judged()?.left_out[..];
        let user = (Layer::User, self.machines()?, &own[..], left_out);
        let written = match reader {
            Reader::Admin => vec![
                (Layer::System, self.system.machines()?, &[][..], &[][..]),
                user,
            ],
            Reader::Account => vec![user],
        };
        let mut routes = Vec::with_capacity(written.len());
        for (layer, machines, own, left_out) in written {
            let configured = configured(system.iter().chain(own), left_out);
            let routable = skyhook::target::routable(configured, machines.targets.clone());
            let jumps = routable.iter().filter(|target| target.jump().is_some());
            routes.push(Routes {
                layer,
                jumps: jumps.map(|target| target.name.to_string()).collect(),
                origins: routable
                    .iter()
                    .map(|target| target.name.to_string())
                    .collect(),
            });
        }
        Ok(routes)
    }

    fn machines(&self) -> DbResult<&Machines> {
        once(&self.machines, || {
            Machines::read(self.system.db, Some(self.account), self.system.online)
        })
    }

    /// The account's own rows as a session reads them, judged once.
    fn judged(&self) -> DbResult<&Judged> {
        once(&self.judged, || {
            Judged::of(
                Layer::User,
                &self.user,
                &self.system.shapes.user,
                self.system.targets()?,
                self.machines()?,
            )
        })
    }

    /// What is left out of `row`, as the configuration the reader reads composes it, or with
    /// the system's row in the place of the account's where it `replaced` it.
    fn left_out(&self, row: &Row, replaced: bool) -> DbResult<Vec<LeftOut>> {
        if !leaves_out(row) {
            return Ok(Vec::new());
        }
        let beneath;
        let offering = match replaced {
            false => self.offering()?,
            true => {
                beneath = self.system.offering(&self.user, Some(row))?;
                &beneath
            }
        };
        let named = offering.0.left_out.iter();
        let named = named.filter(|left_out| left_out.row().as_ref() == Some(row));
        Ok(named.cloned().collect())
    }

    /// What an account reads of `row`, the system's: a delegation as the account's
    /// providers offer it, anything else as the row alone projects it, by its name alone
    /// where it does not decode alone.
    fn shared(&self, row: &Row) -> DbResult<Shared> {
        if let Row::Entry { section, name, .. } = row
            && section.as_str() == DELEGATIONS
        {
            let offered = &self.offering()?.0.delegations;
            let offered = name
                .as_str()
                .parse()
                .ok()
                .and_then(|name: DelegationName| offered.get(&name));
            return Ok(offered.cloned().map_or(Shared::Named, Shared::Delegation));
        }
        if let Document::Settings(_, hosted) = self.system.document {
            let node = self.system.rows.node(row)?;
            return Ok(node.map_or(Shared::Named, |node| product_shared(&**hosted, row, node)));
        }
        let config = (self.system).decoded(&self.system.rows, Layer::System, row)?;
        Ok(config.map_or(Shared::Named, |config| config.shared(row)))
    }

    /// The provider entry of `row`, which the reader reads an entry of, where it signs in:
    /// its layer's, decoded by itself.
    fn signing(&self, row: &Row, layer: &Origin) -> DbResult<Option<Signing>> {
        let (rows, layer) = match layer {
            Origin::User => (&self.user, Layer::User),
            Origin::System => (&self.system.rows, Layer::System),
            Origin::BuiltIn | Origin::Account(_) => return Ok(None),
        };
        let Some(provider) = provider_name(row) else {
            return Ok(None);
        };
        let decoded = self.system.decoded(rows, layer, row)?;
        let owner = self.account.owning(layer);
        Ok(decoded.and_then(|config| Signing::of(config, (layer, owner), &provider)))
    }
}

pub(super) fn provider_name(row: &Row) -> Option<ProviderName> {
    match row {
        Row::Entry {
            machine: None,
            section,
            name,
        } if section.as_str() == PROVIDERS => name.as_str().parse().ok(),
        _ => None,
    }
}

/// What `row`, `layer`'s, which writes `node`, makes of the shared configuration by
/// itself, its modes granting what `declared` declares.
pub(super) fn alone(
    declared: &[skyhook_display::tool::policy::HostCapabilityDeclaration],
    layer: Layer,
    row: &Row,
    node: Node,
) -> Result<Config, Vec<Diagnostic>> {
    let one = vec![(row, node)];
    let laid = match layer {
        Layer::System => (one, None),
        Layer::User => (Vec::new(), Some(one)),
    };
    let decode = |merged| configuration(declared, merged);
    let decoded = admit_parsed(&Layout::shared(), laid, &BTreeSet::new(), None, decode);
    decoded.map(|shared| shared.config)
}

/// What an account reads of `row`, a system entry of `hosted`'s settings, which writes
/// `node`: what the product declares of it decoded alone, else its name.
fn product_shared(
    hosted: &dyn skyhook::product::Hosted,
    row: &Row,
    node: &skyhook_base::decode::Node,
) -> Shared {
    let one = (vec![(row, node.clone())], None);
    let decode = |merged| Ok(hosted.shared(&merged, row));
    let shared = admit_parsed(
        &Layout::settings(hosted),
        one,
        &BTreeSet::new(),
        None,
        decode,
    );
    shared.unwrap_or(Shared::Named)
}

/// A provider entry that signs in, as a read of its layer found it by itself: the layer,
/// whose account it is of, none for the system's, and the configuration the entry alone
/// makes.
pub(crate) struct Signing {
    pub(crate) layer: Layer,
    pub(crate) owner: Option<AccountId>,
    pub(crate) provider: ProviderName,
    pub(crate) config: Box<Config>,
}

impl Signing {
    /// The entry `provider` of `config`, which `owner`'s `layer` makes alone, where it
    /// signs in.
    fn of(
        config: &Config,
        (layer, owner): (Layer, Option<AccountId>),
        provider: &ProviderName,
    ) -> Option<Self> {
        let entry = config.providers.get(provider)?;
        entry.signs_in().then(|| Self {
            layer,
            owner,
            provider: provider.clone(),
            config: Box::new(config.clone()),
        })
    }
}

/// How a layer defines a provider entry.
pub(crate) enum Defines {
    Nothing,
    /// An entry whose credentials come from no login, or that does not decode by itself.
    Unsigned,
    Signing(Signing),
}

/// How `owner`'s layer of the shared configuration, the system's where it names none,
/// defines `provider`, the entry decoded by itself with modes granting what `declared`
/// declares: one keyed read of its row.
pub(crate) fn defines(
    db: &Db,
    declared: &[skyhook_display::tool::policy::HostCapabilityDeclaration],
    owner: Option<AccountId>,
    provider: &ProviderName,
) -> DbResult<Defines> {
    let Some((row, body)) = rows::provider(db, owner, provider)? else {
        return Ok(Defines::Nothing);
    };
    let node = skyhook_config::yaml::read(&body, None);
    let node = node.map_err(|_| skyhook::db::corrupt("a stored configuration row is no YAML"))?;
    let layer = owner.map_or(Layer::System, |_| Layer::User);
    let decoded = alone(declared, layer, &row, node).ok();
    let signing = decoded.and_then(|config| Signing::of(&config, (layer, owner), provider));
    Ok(signing.map_or(Defines::Unsigned, Defines::Signing))
}

/// The named entries `builtin`, an empty document's configuration, holds, each beside
/// the value it writes: the mode `general`.
fn builtin_rows(builtin: &Config) -> Vec<(Row, serde_json::Value)> {
    let section = "modes".parse().expect("a section is a name");
    let modes = builtin.modes.iter().filter_map(|(name, mode)| {
        let row = Row::Entry {
            machine: None,
            section: Clone::clone(&section),
            name: name.as_str().parse().ok()?,
        };
        Some((row, serde_json::to_value(mode).expect("a mode serializes")))
    });
    modes.collect()
}

/// What `reader`, of the account `account`, reads of `document`'s configuration in `db`,
/// over the machines `online` holds online, its entries in their order; and each provider
/// entry it reads an entry of that signs in, whose login it reads.
pub(super) fn read(
    db: &Db,
    (document, shapes): (&Document, &Shapes),
    follower: (AccountId, Reader),
    online: &HashSet<PeerId>,
) -> DbResult<(Configuration, Vec<Signing>)> {
    let system = System::read(db, document, shapes, online)?;
    let user = own_rows(&system, follower.0)?;
    let own = Own::new(&system, follower.0, user);
    let (mut entries, mut signing) = (Vec::new(), Vec::new());
    for row in own.rows(follower.1) {
        let Some(entry) = own.entry(follower.1, row)? else {
            continue;
        };
        if matches!(document, Document::Config(..)) {
            signing.extend(own.signing(row, &entry.layer)?);
            // A signed-in admin's connection reads, and signs in, the system's entry its
            // own takes the place of too.
            if entry.replaced.is_some() {
                signing.extend(own.signing(row, &Origin::System)?);
            }
        }
        entries.push(entry);
    }
    // A signed-in admin reads every other account's rows too, as each writes them.
    if follower.1 == Reader::Admin {
        for (account, rows) in Rows::others(db, follower.0, document.product())? {
            for row in rows.keys() {
                entries.push(theirs(&account, &rows, row, &shapes.user)?);
            }
        }
    }
    entries.sort_by(|one, other| one.place().cmp(&other.place()));
    let instructions = match document {
        Document::Config(..) => instructions(db, follower)?,
        Document::Settings(..) => Vec::new(),
    };
    let configuration = Configuration {
        admin: follower.1 == Reader::Admin,
        entries,
        instructions,
        routes: own.routes(follower.1)?,
        ..Configuration::default()
    };
    Ok((configuration, signing))
}

/// What a signed-in admin reads of `row`, which another account, `account`, writes in its
/// own layer `rows`: as written, every secret as set, with nothing made of it.
fn theirs(
    account: &AccountName,
    rows: &Rows,
    row: &Row,
    shape: &Shape,
) -> DbResult<EffectiveEntry> {
    Ok(EffectiveEntry {
        row: row.clone(),
        layer: Origin::Account(account.clone()),
        replaces: false,
        shown: Shown::Written(written(rows, row, shape, (false, None))?),
        left_out: Vec::new(),
        starts: None,
        replaced: None,
    })
}

/// What each signed-in admin some subscription of a document follows read of the rows a
/// turn changes of another account's layer, as the turn began: what differs as it ends is
/// what each is pushed. It reads nothing where no admin but the account follows.
pub(crate) struct Theirs {
    account: (AccountId, AccountName),
    admins: Vec<(AccountId, Reader)>,
    before: Entries,
}

impl Theirs {
    pub(crate) fn before(
        db: &Db,
        (document, shapes): (&Document, &Shapes),
        account: (AccountId, AccountName),
        followed: &[(AccountId, Reader)],
        keys: &BTreeSet<Row>,
    ) -> DbResult<Self> {
        let admins = followed
            .iter()
            .copied()
            .filter(|(follower, reader)| *reader == Reader::Admin && *follower != account.0);
        let admins = Vec::from_iter(admins);
        let mut before = Entries::new();
        if !admins.is_empty() {
            let rows = Rows::read(db, Some(account.0), document.product())?;
            for row in keys {
                let entry = rows
                    .holds(row)
                    .then(|| theirs(&account.1, &rows, row, &shapes.user));
                before.insert(row.clone(), entry.transpose()?);
            }
        }
        Ok(Self {
            account,
            admins,
            before,
        })
    }

    /// What each admin is pushed: each entry of the rows that is another as the turn
    /// ends, or that the account writes no longer.
    pub(crate) fn after(
        self,
        db: &Db,
        (document, shapes): (&Document, &Shapes),
    ) -> DbResult<Pushes> {
        if self.admins.is_empty() {
            return Ok(Vec::new());
        }
        let (account, name) = self.account;
        let rows = Rows::read(db, Some(account), document.product())?;
        let mut deltas = Vec::new();
        for (row, before) in self.before {
            let after = rows
                .holds(&row)
                .then(|| theirs(&name, &rows, &row, &shapes.user));
            deltas.extend(entry_delta(before.as_ref(), after.transpose()?));
        }
        let pushes = self.admins.into_iter();
        Ok(pushes.map(|admin| (admin, deltas.clone())).collect())
    }
}

fn entry_delta(
    before: Option<&EffectiveEntry>,
    after: Option<EffectiveEntry>,
) -> Option<ConfigurationDelta> {
    match (before, after) {
        (Some(entry), None) => {
            let (account, row) = entry.slot();
            Some(ConfigurationDelta::Removed {
                account: account.cloned(),
                row: row.clone(),
            })
        }
        (before, Some(after)) if before != Some(&after) => Some(ConfigurationDelta::Entry(after)),
        _ => None,
    }
}

/// Each layer's instruction text `account`'s `reader` reads, the system's first, then the
/// account's own, then, to a signed-in admin, each other account's.
fn instructions(db: &Db, (account, reader): (AccountId, Reader)) -> DbResult<Vec<Instruction>> {
    let layers = [(Layer::System, None), (Layer::User, Some(account))];
    let mut read = Vec::new();
    for (layer, owner) in layers {
        if let Some(body) = crate::skills::instruction_text(db, owner)? {
            read.push(Instruction {
                layer,
                account: None,
                body,
            });
        }
    }
    if reader == Reader::Admin {
        let others = crate::skills::other_instruction_texts(db, account)?.into_iter();
        read.extend(others.map(|(account, body)| Instruction {
            layer: Layer::User,
            account: Some(account),
            body,
        }));
    }
    Ok(read)
}

/// Which rows a change may alter of what each reader reads.
pub(crate) enum Altered {
    /// These rows, and the rows that depend on them: of a provider, every delegation and
    /// the default delegation; of a delegation, the default delegation; of a target, every
    /// target; of a choice of MCP servers, the servers of its machine, or of the top level.
    Rows(BTreeSet<Row>),
    /// What depends on the machines: every target, and every row of a machine.
    Routes,
}

/// Whether `row` is an entry of `section` of no machine.
fn shared_in(row: &Row, section: &str) -> bool {
    matches!(row, Row::Entry { machine: None, section: held, .. } if held.as_str() == section)
}

impl Altered {
    /// Whether the change may alter what targets may name: as it changes a target, or the
    /// machines.
    fn reroutes(&self) -> bool {
        match self {
            Self::Rows(rows) => rows.iter().any(|row| target_name(row).is_some()),
            Self::Routes => true,
        }
    }

    /// The rows of what `own` reads that the change may alter.
    fn rows(&self, own: &Own<'_, '_>) -> BTreeSet<Row> {
        let both = || own.system.rows.keys().chain(own.user.keys());
        match self {
            Self::Rows(rows) => {
                let mut altered = rows.clone();
                let any = |section: &str| rows.iter().any(|row| shared_in(row, section));
                let section = |section: &'static str| move |row: &&Row| shared_in(row, section);
                if any(PROVIDERS) {
                    altered.extend(both().filter(section(DELEGATIONS)).cloned());
                }
                if any(PROVIDERS) || any(DELEGATIONS) {
                    altered.insert(Row::Value {
                        machine: None,
                        key: DEFAULT_DELEGATION.parse().expect("a key is a name"),
                    });
                }
                if rows.iter().any(|row| target_name(row).is_some()) {
                    altered.extend(both().filter(|row| target_name(row).is_some()).cloned());
                }
                // A choice of the servers of the top level, or of a machine, alters whether
                // each of them starts.
                for row in rows {
                    if let Row::Value { machine, key } = row
                        && key.as_str() == MCP_DEFAULTS
                    {
                        let servers = both().filter(|row| {
                            matches!(row, Row::Entry { machine: of, section, .. }
                                if of == machine && section.as_str() == MCP)
                        });
                        altered.extend(servers.cloned());
                    }
                }
                altered
            }
            Self::Routes => both().filter(|row| judged(row)).cloned().collect(),
        }
    }
}

/// What each reader some subscription of a document follows read of the rows a change
/// may alter, as the turn that makes it began: what differs as it ends is what each is
/// pushed. It holds nothing where nobody follows.
pub(crate) struct Watched {
    altered: Altered,
    held: Vec<Began>,
}

/// One account's rows as the turn began, and what each reader read of the entries
/// and, where the change may alter them, what its targets may name.
struct Began {
    account: AccountId,
    /// Only a change that leaves the account's rows untouched can reuse them.
    unchanged: Option<Rows>,
    readers: Vec<(Reader, Entries, Option<Vec<Routes>>)>,
}

/// What a reader read of each row, none where it read no entry of it.
type Entries = BTreeMap<Row, Option<EffectiveEntry>>;

/// What each reader is pushed of a change, by account and reader.
pub(crate) type Pushes = Vec<((AccountId, Reader), Vec<ConfigurationDelta>)>;

impl Watched {
    /// What each of `followed` reads of `document` in `db` of the rows `altered` names, as
    /// a turn that changes the own rows of the account `changed` names, if any, begins.
    pub(crate) fn before(
        db: &Db,
        (document, shapes): (&Document, &Shapes),
        online: &HashSet<PeerId>,
        followed: Vec<(AccountId, Reader)>,
        (altered, changed): (Altered, Option<AccountId>),
    ) -> DbResult<Self> {
        let mut held = Vec::with_capacity(followed.len());
        if !followed.is_empty() {
            let system = System::read(db, document, shapes, online)?;
            // Notices gives each account's readers together. They see different system
            // entries, but use the same account rows, machines and judgements.
            for followers in followed.chunk_by(|a, b| a.0 == b.0) {
                let account = followers[0].0;
                let own = Own::new(&system, account, own_rows(&system, account)?);
                let rows = altered.rows(&own);
                let mut readers = Vec::with_capacity(followers.len());
                for &(_, reader) in followers {
                    let mut read = BTreeMap::new();
                    for row in &rows {
                        read.insert(row.clone(), own.entry(reader, row)?);
                    }
                    let routes = altered.reroutes().then(|| own.routes(reader)).transpose()?;
                    readers.push((reader, read, routes));
                }
                // A change of machines can move or hide the account's rows too.
                let unchanged = changed != Some(account) && !matches!(altered, Altered::Routes);
                held.push(Began {
                    account,
                    unchanged: unchanged.then_some(own.user),
                    readers,
                });
            }
        }
        Ok(Self { altered, held })
    }

    /// What each follower is pushed: each entry of the rows it watched that is another as
    /// the turn ends, or that it reads no longer.
    pub(crate) fn after(
        self,
        db: &Db,
        (document, shapes): (&Document, &Shapes),
        online: &HashSet<PeerId>,
    ) -> DbResult<Pushes> {
        let mut pushes = Vec::with_capacity(self.held.len());
        if self.held.is_empty() {
            return Ok(pushes);
        }
        let system = System::read(db, document, shapes, online)?;
        for began in self.held {
            let account = began.account;
            let user = match began.unchanged {
                Some(rows) => rows,
                None => own_rows(&system, account)?,
            };
            let own = Own::new(&system, account, user);
            // A machine rename or loss of access also removes old row addresses.
            let mut rows = self.altered.rows(&own);
            if matches!(self.altered, Altered::Routes)
                && let Some((_, held, _)) = began.readers.first()
            {
                rows.extend(held.keys().filter(|row| row.machine().is_some()).cloned());
            }
            for (reader, held, routes) in began.readers {
                let mut deltas = Vec::new();
                for row in &rows {
                    let before = held.get(row).and_then(Option::as_ref);
                    deltas.extend(entry_delta(before, own.entry(reader, row)?));
                }
                if let Some(before) = routes {
                    let after = own.routes(reader)?;
                    if after != before {
                        deltas.push(ConfigurationDelta::Routes(after));
                    }
                }
                pushes.push(((account, reader), deltas));
            }
        }
        Ok(pushes)
    }
}

/// The shared configuration and what its layers may write, by which what a change of
/// machines alters of what each reader reads is read: the rows bound to a machine or
/// routed through one.
pub(crate) struct Routing {
    document: Document,
    shapes: Shapes,
}

impl Routing {
    pub(crate) fn new(products: &skyhook::product::Products) -> Self {
        let document = Document::shared(products);
        let shapes = Shapes::of(&document);
        Self { document, shapes }
    }

    pub(crate) fn machine_rows(
        &self,
        db: &Db,
        machine: PeerId,
        account: Option<AccountId>,
        renamed: Option<&crate::link::MachineName>,
        mut followed: Vec<(AccountId, Reader)>,
    ) -> DbResult<Vec<Theirs>> {
        followed.retain(|(_, reader)| *reader == Reader::Admin);
        if followed.is_empty() {
            return Ok(Vec::new());
        }
        let read = (&self.document, &self.shapes);
        let rows = Rows::machine_keys(db, machine.into(), account, renamed)?;
        rows.into_iter()
            .map(|(owner, keys)| Theirs::before(db, read, owner, &followed, &keys))
            .collect()
    }

    pub(crate) fn changed_rows(&self, db: &Db, watched: Vec<Theirs>) -> DbResult<Pushes> {
        let mut pushes = Vec::new();
        for account in watched {
            pushes.extend(account.after(db, (&self.document, &self.shapes))?);
        }
        Ok(pushes)
    }

    /// What each of `followed` reads of what depends on the machines, as a turn that
    /// changes machines begins.
    pub(crate) fn before(
        &self,
        db: &Db,
        online: &HashSet<PeerId>,
        followed: Vec<(AccountId, Reader)>,
    ) -> DbResult<Watched> {
        let read = (&self.document, &self.shapes);
        Watched::before(db, read, online, followed, (Altered::Routes, None))
    }

    /// What each follower `watched` read is pushed of the turn's change of machines.
    pub(crate) fn after(
        &self,
        watched: Watched,
        db: &Db,
        online: &HashSet<PeerId>,
    ) -> DbResult<Pushes> {
        watched.after(db, (&self.document, &self.shapes), online)
    }
}

#[cfg(test)]
mod tests {
    use skyhook_base::decode::kept_secret;
    use skyhook_display::config::delegation::LeftOut;
    use skyhook_display::config::effective::{Access, Shared};
    use skyhook_display::config::skill::TheirSkills;
    use skyhook_display::mcp::McpDefault;
    use skyhook_display::provider::model::ModelRef;

    use super::*;
    use crate::account::tests::caller;
    use crate::config::tests::{HTTP, PROVIDER, caught_up, entry, machined, value};
    use crate::config::{Change, Grantee, Named};
    use crate::sessions::tests::{Hosted, owned, system};

    fn entry_of<'a>(read: &'a Configuration, row: &Row) -> &'a EffectiveEntry {
        let found = read.entries.iter().find(|entry| entry.row == *row);
        found.unwrap_or_else(|| panic!("no entry of {row}: {read:?}"))
    }

    /// An account reads its own rows as written, each secret written as its value read as
    /// set, and of the system's entries only what its sessions run with: a provider's
    /// models, a mode's capabilities, hint and description, a delegation's model and the
    /// children it offers with what is left out of them, an MCP server's needs and whether it
    /// starts, a target as the `targets` tool shows it, and a product's entry as the product
    /// declares; a value of the system's, and a product's entry it declares nothing of, by
    /// its name alone. No address, dialect, reply limit, credential or mode
    /// instruction of the system's reaches it, nor anything of a central server it is not
    /// granted, its name included, nor any row of a system machine, while an admin reads
    /// the system's rows as written. The built-in mode is the built-in layer's until a
    /// layer declares it.
    #[tokio::test]
    async fn a_user_reads_of_a_system_entry_only_what_cf5_lists() {
        let hosted = Hosted::start().await;
        let _gpu = system(&hosted, "gpu", &["alice"]).await;
        let server = &hosted.app;
        let provider = format!("{PROVIDER}api_key: system-key-41\n");
        let mode = "{capabilities: [read], hint: Reads code, description: For reviews, \
                    instructions: secret-instruction-41}";
        let delegation =
            "{model: shared/m, children: {shared/m: Deep work, shared/gone: gone-hint-41}}";
        let mcp = "{transport: streamable_http, url: 'http://mcp.internal-41/mcp', \
                   headers: {authorization: system-header-41}}";
        let target = "{host: db.internal, transport: {ssh: {user: ops, key: /keys/key-path-41, \
                      password: system-pass-41, options: {ServerAliveInterval: '41'}}}}";
        let system = [
            (entry("providers", "shared"), provider.as_str()),
            (entry("modes", "review"), mode),
            (entry("delegations", "deep"), delegation),
            (entry("mcp", "docs"), mcp),
            (entry("targets", "db"), target),
            (entry("mcp", "withheld-central-41"), HTTP),
            (machined("gpu", "mcp", "gpu-server-41"), HTTP),
            (value("max_child_depth"), "2"),
        ];
        for (row, body) in system {
            hosted.set("root", Layer::System, row, body).await.unwrap();
        }
        let root = caller(&server.accounts, "root").await.admin().unwrap();
        let withdrawn = vec![(
            entry("mcp", "withheld-central-41"),
            Change::Withdraw(Grantee::Every),
        )];
        let withdrawn =
            server
                .configs
                .change(root, Layer::System, Named::Config, withdrawn, Vec::new());
        withdrawn.await.unwrap();
        let own = "{host: box.internal, transport: {ssh: {user: me, password: own-pass-41}}}";
        let own_target = entry("targets", "box");
        hosted
            .set("alice", Layer::User, own_target.clone(), own)
            .await
            .unwrap();
        let read = async |name: &str| {
            let caller = caller(&server.accounts, name).await;
            let leave = caller.admin().unwrap_or_else(|_| caller.leave());
            let followed = server.configs.follow(
                leave.into(),
                caller.account.id,
                (Named::Config, TheirSkills::Hidden),
            );
            followed.await.unwrap().0
        };
        let user = read("alice").await;
        let shared = |row: &Row| match &entry_of(&user, row).shown {
            Shown::Shared(shared) => shared.clone(),
            shown => panic!("{row} is read as written: {shown:?}"),
        };
        let Shared::Provider { models } = shared(&entry("providers", "shared")) else {
            panic!("a provider reads as its models");
        };
        let model = &models[&"m"
            .parse::<skyhook_display::provider::model::ModelName>()
            .unwrap()];
        assert_eq!((model.context.get(), model.images), (4096, false));
        let Shared::Mode {
            hint, description, ..
        } = shared(&entry("modes", "review"))
        else {
            panic!("a mode reads as its capabilities, hint and description");
        };
        let shown = (hint.unwrap(), description.unwrap());
        assert_eq!(
            (shown.0.as_str(), shown.1.as_str()),
            ("Reads code", "For reviews")
        );
        let Shared::Delegation(offered) = shared(&entry("delegations", "deep")) else {
            panic!("a delegation reads as it is offered");
        };
        let children = Vec::from_iter(offered.children.iter().map(|(model, _)| model.to_string()));
        assert_eq!(children, ["shared/m"]);
        let deep = entry_of(&user, &entry("delegations", "deep"));
        let gone: ModelRef = "shared/gone".parse().unwrap();
        let delegation = "deep".parse().unwrap();
        let left_out = LeftOut::Child {
            delegation,
            model: gone,
        };
        assert_eq!(deep.left_out, [left_out]);
        let Shared::Mcp(docs) = shared(&entry("mcp", "docs")) else {
            panic!("an MCP server reads as what it needs");
        };
        assert_eq!(docs.default, McpDefault::On);
        let Shared::Target(db) = shared(&entry("targets", "db")) else {
            panic!("a target reads as a session holds it");
        };
        let db = db.settings();
        assert_eq!(
            (&db["host"], &db["user"], &db["auth"]),
            (&"db.internal".into(), &"ops".into(), &"key".into())
        );
        assert_eq!(shared(&value("max_child_depth")), Shared::Named);
        let general = entry_of(&user, &entry("modes", "general"));
        assert_eq!(
            (&general.layer, general.replaces),
            (&Origin::BuiltIn, false)
        );
        let Shown::Written(written) = &entry_of(&user, &own_target).shown else {
            panic!("an account's own row reads as written");
        };
        let password = &written.value["transport"]["ssh"]["password"];
        assert_eq!((password, written.sources), (&kept_secret(), false));
        let read_by_user = serde_json::to_string(&user).unwrap();
        for hidden in [
            "system-key-41",
            "127.0.0.1",
            "chat_completions",
            "512",
            "secret-instruction-41",
            "mcp.internal-41",
            "system-header-41",
            "system-pass-41",
            "own-pass-41",
            "gone-hint-41",
            "key-path-41",
            "ServerAliveInterval",
            "withheld-central-41",
            "gpu-server-41",
        ] {
            assert!(!read_by_user.contains(hidden), "{hidden}: {read_by_user}");
        }
        let admin = read("root").await;
        let rows = [
            entry("mcp", "withheld-central-41"),
            machined("gpu", "mcp", "gpu-server-41"),
        ];
        for row in &rows {
            entry_of(&admin, row);
        }
        let Shown::Written(written) = &entry_of(&admin, &entry("providers", "shared")).shown else {
            panic!("an admin reads the system's rows as written");
        };
        let value = &written.value;
        assert_eq!(
            (&value["base_url"], &value["api_key"], written.sources),
            (&"http://127.0.0.1:1/v1".into(), &kept_secret(), true)
        );

        let tools = || Named::Product("tools".parse().unwrap());
        let tool = serde_json::json!({"path": "/opt/fmt"});
        let written = vec![
            (entry("tools", "fmt"), Change::Put(tool.clone())),
            (crate::config::tests::value("limit"), Change::Put(4.into())),
        ];
        let written = server
            .configs
            .change(root, Layer::System, tools(), written, Vec::new());
        written.await.unwrap();
        let alice = caller(&server.accounts, "alice").await;
        let followed = (server.configs).follow(
            alice.leave().into(),
            alice.account.id,
            (tools(), TheirSkills::Hidden),
        );
        let product = followed.await.unwrap().0;
        let shown = |row: &Row| entry_of(&product, row).shown.clone();
        let Shown::Shared(Shared::Product(declared)) = shown(&entry("tools", "fmt")) else {
            panic!("a product's entry reads as the product declares");
        };
        assert_eq!(declared.settings(), &tool);
        let limit = crate::config::tests::value("limit");
        assert_eq!(shown(&limit), Shown::Shared(Shared::Named));
    }

    /// Each entry is made from its own row and what that row depends on, and a change
    /// pushes every entry it alters, so a subscriber holds what a fresh read gives: a
    /// provider alters the delegations that offer its models, a delegation the default
    /// delegation, a target the targets routed through it, a system machine's change the
    /// targets started from it, and a machine an account enrols the entries bound to its
    /// name; a target or a machine what a target may name; a system row that does not decode by itself, as a redeploy can leave one,
    /// reads by its name alone and alters nothing else as it goes.
    #[tokio::test]
    async fn a_change_alters_each_entry_that_depends_on_its_row() {
        let hosted = Hosted::start().await;
        let server = &hosted.app;
        let gpu = system(&hosted, "gpu", &["alice"]).await;
        let mut mine = Some(owned(&hosted, "alice", "mine").await);
        let skyhook::display::Sessions::Remote(remote) = &hosted.connect("alice").await else {
            unreachable!("a display connection is remote");
        };
        let set = async |account, layer, row, body: &str| {
            hosted.set(account, layer, row, body).await.unwrap();
        };
        let root = caller(&server.accounts, "root").await.admin().unwrap();
        let alice = caller(&server.accounts, "alice").await.leave();
        let change = async |leave, layer, row, change| {
            let changed =
                server
                    .configs
                    .change(leave, layer, Named::Config, vec![(row, change)], Vec::new());
            changed.await.unwrap();
        };
        // A system mode that no longer decodes, as after a redeploy.
        let stale = entry("modes", "stale");
        let written = (stale.clone(), "{capabilities: [read, gone.capability]}");
        let write =
            move |db: &Db| crate::config::rows::put(db, None, None, &written.0, None, written.1);
        server.layers.system.write(write).await.unwrap();
        let subscribed = crate::tests::bounded(
            remote.subscribe_configuration(Named::Config, TheirSkills::Hidden),
        );
        let mut following = subscribed.await.unwrap();
        let read = |following: &(Configuration, _), row: &Row| entry_of(&following.0, row).clone();
        assert_eq!(read(&following, &stale).shown, Shown::Shared(Shared::Named));
        let local = entry("providers", "local");
        assert!(matches!(
            read(&following, &local).shown,
            Shown::Shared(Shared::Provider { .. })
        ));
        change(root, Layer::System, stale, Change::Delete).await;
        caught_up((remote, TheirSkills::Hidden), &mut following).await;

        let own = entry("delegations", "own");
        set(
            "alice",
            Layer::User,
            own.clone(),
            "{model: local/m, children: {late/m: Later}}",
        )
        .await;
        caught_up((remote, TheirSkills::Hidden), &mut following).await;
        assert_eq!(read(&following, &own).left_out.len(), 1);
        let late = entry("providers", "late");
        set("root", Layer::System, late.clone(), PROVIDER).await;
        caught_up((remote, TheirSkills::Hidden), &mut following).await;
        assert!(read(&following, &own).left_out.is_empty());
        change(root, Layer::System, late, Change::Delete).await;
        caught_up((remote, TheirSkills::Hidden), &mut following).await;
        assert_eq!(read(&following, &own).left_out.len(), 1);

        let default = value("default_delegation");
        set("alice", Layer::User, default.clone(), "absent").await;
        caught_up((remote, TheirSkills::Hidden), &mut following).await;
        assert_eq!(read(&following, &default).left_out.len(), 1);
        set(
            "alice",
            Layer::User,
            entry("delegations", "absent"),
            "{model: local/m, children: {}}",
        )
        .await;
        caught_up((remote, TheirSkills::Hidden), &mut following).await;
        assert!(read(&following, &default).left_out.is_empty());

        let fault = |following: &(Configuration, _), row: &Row| match read(following, row).shown {
            Shown::Written(written) => (written.sources, written.fault),
            shown => panic!("{row} is the account's own: {shown:?}"),
        };
        let jump = entry("targets", "jump");
        set(
            "root",
            Layer::System,
            jump.clone(),
            "{host: jump, transport: {ssh: {}}}",
        )
        .await;
        let routed = entry("targets", "routed");
        set(
            "alice",
            Layer::User,
            routed.clone(),
            "{host: r, transport: {ssh: {}}, via: jump}",
        )
        .await;
        caught_up((remote, TheirSkills::Hidden), &mut following).await;
        assert_eq!(fault(&following, &routed), (false, None));
        change(
            root,
            Layer::System,
            jump,
            Change::Rename("leap".parse().unwrap()),
        )
        .await;
        caught_up((remote, TheirSkills::Hidden), &mut following).await;
        assert!(fault(&following, &routed).1.is_some());

        let started = entry("targets", "started");
        set(
            "alice",
            Layer::User,
            started.clone(),
            "{host: s, transport: {ssh: {}}, origin: gpu}",
        )
        .await;
        caught_up((remote, TheirSkills::Hidden), &mut following).await;
        assert_eq!(fault(&following, &started), (false, None));
        // A target of the account's may name every target and machine a session of it may use,
        // and jump through its SSH targets alone.
        let named = |following: &(Configuration, _), name: &str| {
            let mut routes = following.0.routes.iter();
            let routes = routes.find(|routes| routes.layer == Layer::User).unwrap();
            let named = |names: &[String]| names.iter().any(|held| held == name);
            (named(&routes.origins), named(&routes.jumps))
        };
        assert_eq!(named(&following, "gpu"), (true, false));
        assert_eq!(named(&following, "started"), (true, true));
        // One a session leaves out, as its jump is no target now, is offered as neither.
        assert_eq!(named(&following, "routed"), (false, false));
        let shown = |target| crate::link::MachineSettings {
            target: Some(target),
            ..Default::default()
        };
        let hidden = shown(crate::link::Visibility::Hidden);
        hosted
            .app
            .links
            .set(root, gpu.id.into(), hidden)
            .await
            .unwrap();
        caught_up((remote, TheirSkills::Hidden), &mut following).await;
        assert!(fault(&following, &started).1.is_some());
        assert_eq!(named(&following, "gpu"), (false, false));

        let bound = entry("targets", "bound");
        let target = "{host: b, transport: {ssh: {user: u, password: {env: PW}}}, origin: mine}";
        set("alice", Layer::User, bound.clone(), target).await;
        caught_up((remote, TheirSkills::Hidden), &mut following).await;
        assert_eq!(fault(&following, &bound), (true, None));
        let id = mine.as_ref().map(|mine| mine.id.into()).unwrap();
        let revoked = hosted
            .app
            .links
            .revoke(alice, crate::link::Role::Machine, id);
        revoked.await.unwrap().await;
        drop(mine.take());
        caught_up((remote, TheirSkills::Hidden), &mut following).await;
        assert!(!fault(&following, &bound).0);
        let deleted = hosted
            .app
            .links
            .delete(alice, crate::link::Role::Machine, id);
        deleted.await.unwrap().await;
        let _again = owned(&hosted, "alice", "mine").await;
        caught_up((remote, TheirSkills::Hidden), &mut following).await;
        assert_eq!(fault(&following, &bound), (true, None));
    }

    /// An admin's read says it is an admin's. An admin's own entry carries the system's it
    /// takes the place of, as the admin read it before, which a change of the system's row
    /// moves with it; an account's carries none. Each central server of the system's carries
    /// whom it is granted to, as an admin reads it, and a grant, or a grantee's deletion,
    /// is pushed as a change of it.
    #[tokio::test]
    async fn an_admin_reads_the_system_entry_its_own_replaces_and_each_servers_grants() {
        let hosted = Hosted::start().await;
        let server = &hosted.app;
        let subscribe = async |account: &str| {
            let skyhook::display::Sessions::Remote(remote) = hosted.connect(account).await else {
                unreachable!("a display connection is remote");
            };
            let subscribed = remote.subscribe_configuration(Named::Config, TheirSkills::Hidden);
            let following = crate::tests::bounded(subscribed).await.unwrap();
            (remote, following)
        };
        let set = async |account, layer, row, body: &str| {
            hosted.set(account, layer, row, body).await.unwrap();
        };
        let docs = entry("mcp", "docs");
        set("root", Layer::System, docs.clone(), HTTP).await;
        let (root, mut roots) = subscribe("root").await;
        let (alice, mut alices) = subscribe("alice").await;
        assert_eq!((roots.0.admin, alices.0.admin), (true, false));
        let every = Access {
            every: true,
            accounts: Vec::new(),
        };
        let system = entry_of(&roots.0, &docs).clone();
        let Shown::Written(written) = &system.shown else {
            panic!("an admin reads the system's rows as written: {system:?}");
        };
        assert_eq!(written.granted.as_ref(), Some(&every));
        let own = "{transport: streamable_http, url: 'http://127.0.0.1:2/mcp'}";
        set("root", Layer::User, docs.clone(), own).await;
        set("alice", Layer::User, docs.clone(), own).await;
        caught_up((&root, TheirSkills::Hidden), &mut roots).await;
        caught_up((&alice, TheirSkills::Hidden), &mut alices).await;
        let mine = entry_of(&roots.0, &docs);
        assert_eq!((&mine.layer, mine.replaces), (&Origin::User, true));
        assert_eq!(mine.replaced.as_deref(), Some(&system));
        let shown = roots.0.shown();
        let placed = shown.iter().filter(|entry| entry.row == docs);
        let placed = Vec::from_iter(placed.map(|entry| entry.layer.clone()));
        let alice = Origin::Account("alice".parse().unwrap());
        assert_eq!(placed, [Origin::System, Origin::User, alice]);
        let theirs = entry_of(&alices.0, &docs);
        assert_eq!((theirs.replaces, &theirs.replaced), (true, &None));
        // What the system's delegation leaves out is as it would compose in the admin's place.
        let deep = entry("delegations", "deep");
        let system = "{model: local/m, children: {missing/m: Absent}}";
        set("root", Layer::System, deep.clone(), system).await;
        set(
            "root",
            Layer::User,
            deep.clone(),
            "{model: local/m, children: {}}",
        )
        .await;
        caught_up((&root, TheirSkills::Hidden), &mut roots).await;
        let mine = entry_of(&roots.0, &deep);
        let left_out = LeftOut::Child {
            delegation: "deep".parse().unwrap(),
            model: "missing/m".parse().unwrap(),
        };
        let replaced = mine.replaced.as_deref().map(|replaced| &replaced.left_out);
        assert_eq!(
            (&mine.left_out[..], replaced),
            (&[][..], Some(&vec![left_out]))
        );

        set(
            "root",
            Layer::System,
            docs.clone(),
            "{transport: streamable_http, url: 'http://x/mcp'}",
        )
        .await;
        let root_leave = caller(&server.accounts, "root").await.admin().unwrap();
        let named = Grantee::Account("alice".parse().unwrap());
        let narrowed = vec![
            (docs.clone(), Change::Withdraw(Grantee::Every)),
            (docs.clone(), Change::Grant(named)),
        ];
        let narrowed = (server.configs).change(
            root_leave,
            Layer::System,
            Named::Config,
            narrowed,
            Vec::new(),
        );
        narrowed.await.unwrap();
        caught_up((&root, TheirSkills::Hidden), &mut roots).await;
        let replaced = entry_of(&roots.0, &docs).replaced.clone().unwrap();
        let Shown::Written(written) = replaced.shown else {
            panic!("the system's entry an admin's replaces reads as written");
        };
        assert_eq!(written.value["url"], "http://x/mcp");
        let alice_only = Access {
            every: false,
            accounts: vec!["alice".parse().unwrap()],
        };
        assert_eq!(written.granted, Some(alice_only));
        // A grantee's deletion takes its grants, which is pushed as their servers' change.
        let deleted = server.delete_account(root_leave, "alice".parse().unwrap());
        crate::tests::bounded(deleted).await.unwrap();
        caught_up((&root, TheirSkills::Hidden), &mut roots).await;
        let replaced = entry_of(&roots.0, &docs).replaced.clone().unwrap();
        let Shown::Written(written) = replaced.shown else {
            panic!("the system's entry an admin's replaces reads as written");
        };
        assert_eq!(written.granted, Some(Access::default()));
    }

    /// A signed-in admin reads each other account's own rows as written, each secret as
    /// set, as they change and until the account goes, beside its own row of the same
    /// name, which a change of its own layer writes; an account reads no other's.
    #[tokio::test]
    async fn an_admin_reads_every_accounts_own_rows() {
        let hosted = Hosted::start().await;
        let server = &hosted.app;
        crate::account::tests::account(&server.accounts, "bob", crate::account::Role::User).await;
        let set = async |account, row, body: &str| {
            hosted.set(account, Layer::User, row, body).await.unwrap();
        };
        let subscribe = async |account: &str| {
            let skyhook::display::Sessions::Remote(remote) = hosted.connect(account).await else {
                unreachable!("a display connection is remote");
            };
            let subscribed = remote.subscribe_configuration(Named::Config, TheirSkills::Hidden);
            let following = crate::tests::bounded(subscribed).await.unwrap();
            (remote, following)
        };
        let target = entry("targets", "box");
        let host = "{host: box, transport: {ssh: {user: me, password: own-pass-42}}}";
        set("bob", value("max_child_depth"), "2").await;
        set("alice", target.clone(), host).await;
        set("alice", entry("targets", "above"), host).await;
        set("alice", value("max_child_depth"), "3").await;
        let (root, mut roots) = subscribe("root").await;
        assert!(
            roots
                .0
                .entries
                .iter()
                .map(EffectiveEntry::place)
                .is_sorted()
        );
        let (bob, mut bobs) = subscribe("bob").await;
        let of = |held: &Configuration, origin: Origin| {
            let mut entries = held.entries.iter();
            entries
                .find(|entry| entry.row == target && entry.layer == origin)
                .cloned()
        };
        let alice = || Origin::Account("alice".parse().unwrap());
        let host_of = |entry: Option<EffectiveEntry>| match entry.map(|entry| entry.shown) {
            Some(Shown::Written(written)) => {
                let password = &written.value["transport"]["ssh"]["password"];
                assert!(password.is_null() || *password == kept_secret());
                Some(written.value["host"].clone())
            }
            shown => panic!("another account's row is read as written: {shown:?}"),
        };
        assert_eq!(host_of(of(&roots.0, alice())), Some("box".into()));
        assert!(
            !serde_json::to_string(&roots.0)
                .unwrap()
                .contains("own-pass-42")
        );
        let others = |held: &Configuration| {
            let mut entries = held.entries.iter();
            entries.any(|entry| matches!(entry.layer, Origin::Account(_)))
        };
        assert!(!others(&bobs.0));
        let mine = "{host: mine, transport: {ssh: {}}}";
        set("root", target.clone(), mine).await;
        set(
            "alice",
            target.clone(),
            "{host: moved, transport: {ssh: {}}}",
        )
        .await;
        caught_up((&root, TheirSkills::Hidden), &mut roots).await;
        assert_eq!(host_of(of(&roots.0, Origin::User)), Some("mine".into()));
        assert_eq!(host_of(of(&roots.0, alice())), Some("moved".into()));
        let root_leave = caller(&server.accounts, "root").await.admin().unwrap();
        let deleted = server.delete_account(root_leave, "alice".parse().unwrap());
        crate::tests::bounded(deleted).await.unwrap();
        caught_up((&root, TheirSkills::Hidden), &mut roots).await;
        assert_eq!(of(&roots.0, alice()), None);
        caught_up((&bob, TheirSkills::Hidden), &mut bobs).await;
        assert!(!others(&bobs.0));
    }

    /// An MCP server's entry says whether the reader's new sessions start it, as their
    /// launch decides: as the account's choice of the servers says, the system's where the
    /// account makes none, else as the server's own default, the rows of a machine as a
    /// session on the machine of that name lays them; a change of a choice is pushed as a
    /// change of the servers it chooses among.
    #[tokio::test]
    async fn an_mcp_servers_entry_says_whether_new_sessions_start_it() {
        let hosted = Hosted::start().await;
        let set = async |account, layer, row, body: &str| {
            hosted.set(account, layer, row, body).await.unwrap();
        };
        let search = entry("mcp", "search");
        set("root", Layer::System, search.clone(), HTTP).await;
        let chosen = |body| set("root", Layer::System, value("mcp_defaults"), body);
        chosen("{search: false}").await;
        let skyhook::display::Sessions::Remote(remote) = hosted.connect("alice").await else {
            unreachable!("a display connection is remote");
        };
        let subscribed = remote.subscribe_configuration(Named::Config, TheirSkills::Hidden);
        let mut following = crate::tests::bounded(subscribed).await.unwrap();
        let starts = |held: &Configuration| entry_of(held, &search).starts;
        assert_eq!(starts(&following.0), Some(McpDefault::Off));
        let own = |body| set("alice", Layer::User, value("mcp_defaults"), body);
        own("{other: false}").await;
        caught_up((&remote, TheirSkills::Hidden), &mut following).await;
        assert_eq!(starts(&following.0), Some(McpDefault::On));
        own("{search: false}").await;
        caught_up((&remote, TheirSkills::Hidden), &mut following).await;
        assert_eq!(starts(&following.0), Some(McpDefault::Off));
        // Once withheld, even when a change to defaults revisits the server, it
        // isn't beneath an account's own entry of the same name.
        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let withdrawn = vec![(search.clone(), Change::Withdraw(Grantee::Every))];
        hosted
            .app
            .configs
            .change(root, Layer::System, Named::Config, withdrawn, Vec::new())
            .await
            .unwrap();
        set("alice", Layer::User, search.clone(), HTTP).await;
        own("{search: true}").await;
        caught_up((&remote, TheirSkills::Hidden), &mut following).await;
        assert!(!entry_of(&following.0, &search).replaces);
        assert_eq!(starts(&following.0), Some(McpDefault::On));
        // A server of the account's own machine starts as the account's rows of it say, a
        // system machine of the same name's choice of its servers no part of it.
        let _system = system(&hosted, "desk", &[]).await;
        let _own = owned(&hosted, "alice", "desk").await;
        let on_desk = machined("desk", "mcp", "search");
        set("alice", Layer::User, on_desk.clone(), HTTP).await;
        caught_up((&remote, TheirSkills::Hidden), &mut following).await;
        let desk = |held: &Configuration| entry_of(held, &on_desk).starts;
        assert_eq!(desk(&following.0), Some(McpDefault::On));
        let chosen = Row::Value {
            machine: Some("desk".parse().unwrap()),
            key: "mcp_defaults".parse().unwrap(),
        };
        set("root", Layer::System, chosen, "{search: false}").await;
        caught_up((&remote, TheirSkills::Hidden), &mut following).await;
        assert_eq!(desk(&following.0), Some(McpDefault::On));
    }
}
