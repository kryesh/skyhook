//! The documents a layer holds rows of, what each decodes as, and what is refused of
//! one, said of the row that wrote it.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};

use serde::Serialize;
use skyhook::target::{Routes, TargetsConfig, Unusable};
use skyhook::{
    config::{
        Config, Refused,
        layer::{Merged, Written},
        undeclared_capabilities,
    },
    mcp::McpServerConfig,
    product::{Hosted, Products, Unhosted},
};
use skyhook_base::decode::{
    Context, Decode, Diagnostics, Field, Fields, LeftOut, Map, Node, Path, Reach, Record, Segment,
    Shape, Value, named_keys,
};
use skyhook_config::target::{MachineName, RouteError, TargetConfig, TargetDefinition, TargetEdge};
use skyhook_display::{
    MachineId, identity::HostName, mcp::McpDefault, tool::policy::HostCapabilityDeclaration,
};

pub(crate) use skyhook_display::config::row::{Fault, MACHINES, Named};

use super::{
    Layer,
    rows::{self, Name, Row, Rows},
};
use crate::link::Machines;

/// The shared configuration as the server's layers write it, whose MCP servers each
/// start as their own `default` says, and the account's choice over that, by server
/// name: a launch applies it once its product has configured the servers, so it holds
/// for one the product defines. Each machine's servers and choice are its own, for the
/// sessions rooted on it ([`Shared::rooted`]).
pub(crate) struct Shared {
    pub(crate) config: Config,
    pub(crate) mcp_defaults: BTreeMap<String, McpDefault>,
    machines: BTreeMap<MachineName, Machined>,
}

/// An MCP server as a layer of the server writes it: a configuration file's server, and
/// whether a new session gets it unless its opening leaves it out.
#[derive(Serialize, Decode)]
struct LayerMcp {
    #[serde(flatten)]
    #[decode(flatten)]
    server: McpServerConfig,
    #[decode(label = "On by default")]
    default: Option<bool>,
}

impl LayerMcp {
    /// The server, starting on unless its entry says otherwise.
    fn server(self) -> McpServerConfig {
        let mut server = self.server;
        server.default = starting(self.default.unwrap_or(true));
        server
    }
}

/// The rows a layer of the server holds for one machine: the servers of the sessions
/// rooted on it, and the account's choice of them.
#[derive(Default, Decode)]
#[serde(default)]
struct LayerMachine {
    #[decode(label = "MCP servers", key_label = "Name")]
    mcp: BTreeMap<String, LayerMcp>,
    #[decode(label = "MCP servers on by default")]
    mcp_defaults: Choices,
}

/// A choice of the servers a new session gets, by name.
#[derive(Default, Serialize)]
struct Choices(BTreeMap<String, McpDefault>);

/// Set whole, as a value, where a mapping of names would be set one name at a time.
impl Decode for Choices {
    fn decode(node: &Node, cx: &mut Context) -> Option<Self> {
        let on = BTreeMap::<String, bool>::decode(node, cx)?;
        let on = on.into_iter().map(|(name, on)| (name, starting(on)));
        Some(Self(on.collect()))
    }

    fn describe(reach: Reach) -> Shape {
        BTreeMap::<String, bool>::describe(reach)
    }
}

/// A machine's servers, and the choice of them.
struct Machined {
    servers: BTreeMap<String, McpServerConfig>,
    choices: Choices,
}

pub(super) const TARGETS: &str = "targets";
pub(crate) const MCP: &str = "mcp";
/// An account's choice of the servers a new session gets unless its opening says
/// otherwise, by name, over each server's own `default`.
pub(crate) const MCP_DEFAULTS: &str = "mcp_defaults";

/// The sections of named entries of a machine's rows.
pub(crate) fn machine_named() -> Vec<&'static str> {
    named_keys::<LayerMachine>()
}

fn starting(on: bool) -> McpDefault {
    if on { McpDefault::On } else { McpDefault::Off }
}

fn section<K: Decode + Ord, T: Decode>(
    map: &Map,
    key: &'static str,
    cx: &mut Context,
) -> Option<BTreeMap<K, T>> {
    match map.get(key) {
        Some(section) => cx.within(Segment::Key(key.into()), |cx| BTreeMap::decode(section, cx)),
        None => Some(BTreeMap::new()),
    }
}

/// The servers of the top level, each [central](McpServerConfig::central): offered
/// wherever a session is rooted and called from the server's own process, so one that
/// would start a process is refused, belonging to the machine it runs on.
fn central(
    map: &Map,
    servers: BTreeMap<String, LayerMcp>,
    cx: &mut Context,
) -> BTreeMap<String, McpServerConfig> {
    let written = map.get(MCP).and_then(Node::as_map);
    let mut central = BTreeMap::new();
    for (name, layered) in servers {
        if let Some(server) = layered.server().central() {
            central.insert(name, server);
            continue;
        }
        let Some(node) = written.and_then(|written| written.get(&name)) else {
            continue;
        };
        let message = format!(
            "only a server reached over HTTP without a command to start is admitted here; one \
             that runs a command is set under the machine it runs on, as \
             `machines.<machine>.mcp.{name}`"
        );
        cx.within(Segment::Key(MCP.into()), |cx| {
            cx.within(Segment::Key(name), |cx| cx.error(node, message));
        });
    }
    central
}

impl Decode for Shared {
    fn decode(node: &Node, cx: &mut Context) -> Option<Self> {
        let Some(map) = node.as_map() else {
            return Config::decode(node, cx).map(|config| Self {
                config,
                mcp_defaults: BTreeMap::new(),
                machines: BTreeMap::new(),
            });
        };
        let mut rest = Map::default();
        let shared = |key: &&String| ![MCP, MCP_DEFAULTS, MACHINES].contains(&key.as_str());
        for (key, entry) in map.iter().filter(|(key, _)| shared(key)) {
            rest.insert(key.clone(), entry.clone());
        }
        let rest = Node {
            value: Value::Map(rest),
            at: node.at.clone(),
        };
        let config = Config::decode(&rest, cx);
        let mcp = section::<String, LayerMcp>(map, MCP, cx);
        let mcp = mcp.map(|mcp| central(map, mcp, cx));
        let defaults = section::<String, bool>(map, MCP_DEFAULTS, cx);
        let machines = section::<MachineName, LayerMachine>(map, MACHINES, cx);
        let (mut config, mcp, defaults, machines) = (config?, mcp?, defaults?, machines?);
        config.mcp.extend(mcp);
        let mcp_defaults = defaults.into_iter().map(|(name, on)| (name, starting(on)));
        let machines = machines.into_iter().map(|(machine, layered)| {
            let servers = layered.mcp.into_iter();
            let machined = Machined {
                servers: servers
                    .map(|(name, layered)| (name, layered.server()))
                    .collect(),
                choices: layered.mcp_defaults,
            };
            (machine, machined)
        });
        Some(Self {
            config,
            mcp_defaults: mcp_defaults.collect(),
            machines: machines.collect(),
        })
    }

    /// The servers of the top level are described as they may be written, central:
    /// reached over HTTP, starting nothing; and an account's targets and machines' rows as
    /// it may write them bound to a machine it owns.
    fn describe(reach: Reach) -> Shape {
        let mut record = Record::default();
        <Config as Fields>::describe_fields(reach, &mut record);
        record.field_mut(TARGETS).shape =
            bindable(reach, |reach| TargetsConfig::describe(reach).keyed("Name"));
        let mut servers = BTreeMap::<String, LayerMcp>::describe(reach).keyed("Name");
        if let Shape::Map { value, .. } = &mut servers
            && let Shape::Record(server) = &mut **value
        {
            McpServerConfig::unstarted(server);
        }
        record.field_mut(MCP).shape = servers;
        let field = |key: &str, label: &str, shape| Field {
            key: key.into(),
            label: Some(label.into()),
            group: None,
            left_out: LeftOut::Allowed,
            null: false,
            applies: None,
            shape,
            text: skyhook_base::decode::Writing::Machine,
        };
        record.fields.push(field(
            MCP_DEFAULTS,
            "MCP servers on by default",
            BTreeMap::<String, bool>::describe(reach),
        ));
        let machines = bindable(reach, BTreeMap::<MachineName, LayerMachine>::describe);
        record
            .fields
            .push(field(MACHINES, "Machines", machines.keyed("Machine")));
        Shape::Record(record)
    }
}

/// What `describe` says a value that may be [bound](Reading) to a machine its writer owns may
/// write, where a value its user writes may have the process consult what `reach` allows:
/// what a value the process's own may, each secret read from its sources only where the
/// value is bound, unless the process may consult anything for it anyway.
fn bindable(reach: Reach, describe: impl FnOnce(Reach) -> Shape) -> Shape {
    let mut shape = describe(Reach::Process);
    if reach == Reach::Document {
        shape.bind();
    }
    shape
}

fn machine_path(name: &MachineName) -> Vec<Segment> {
    vec![
        Segment::Key(MACHINES.into()),
        Segment::Key(name.to_string()),
    ]
}

impl Shared {
    /// Check each machine's servers before selecting a root or replacing central entries.
    fn refusals(&self, declared: &[HostCapabilityDeclaration], routes: Routes) -> Vec<Refused> {
        let mut refused = self.config.refusals(Some(declared), routes);
        for (name, machine) in &self.machines {
            for mut fault in undeclared_capabilities([], &machine.servers, declared) {
                fault.path.0.splice(..0, machine_path(name));
                refused.push(fault);
            }
        }
        refused
    }

    /// A launch and a preview each select only one machine's rows before merging.
    /// Its servers replace central servers of the same name, with their own defaults.
    pub(crate) fn rooted(self) -> (Config, BTreeMap<String, McpDefault>) {
        let Self {
            mut config,
            mut mcp_defaults,
            machines,
        } = self;
        let Some(machined) = machines.into_values().next() else {
            return (config, mcp_defaults);
        };
        let Choices(choices) = machined.choices;
        for (name, server) in machined.servers {
            match choices.get(&name) {
                Some(chosen) => mcp_defaults.insert(name.clone(), *chosen),
                None => mcp_defaults.remove(&name),
            };
            config.mcp.insert(name, server);
        }
        (config, mcp_defaults)
    }
}

/// Start each of `servers` as `chosen`, a choice of them by name, says, where it names it.
pub(crate) fn choose(
    servers: &mut BTreeMap<String, McpServerConfig>,
    chosen: &BTreeMap<String, McpDefault>,
) {
    for (name, server) in servers {
        if let Some(chosen) = chosen.get(name) {
            server.default = *chosen;
        }
    }
}

/// A hosted product's settings or the shared configuration of all hosted products.
#[derive(Clone)]
pub(crate) enum Document {
    /// The host capabilities its modes and MCP servers may name, also offered in its description.
    Config(
        Arc<[HostCapabilityDeclaration]>,
        Arc<[skyhook_base::decode::Named]>,
    ),
    Settings(HostName, Arc<dyn Hosted>),
}

/// How a document's rows lie in it: its top-level sections of named entries, and whether
/// it holds rows of machines.
pub(crate) struct Layout {
    pub(crate) named: Vec<&'static str>,
    pub(crate) machined: bool,
}

impl Layout {
    /// The shared configuration's.
    pub(crate) fn shared() -> Self {
        Self {
            named: named_keys::<Config>(),
            machined: true,
        }
    }

    /// A product's settings', which hold no machine's rows.
    pub(crate) fn settings(hosted: &dyn Hosted) -> Self {
        Self {
            named: hosted.named(),
            machined: false,
        }
    }
}

/// `merged` as the shared configuration whose modes may grant what `declared` declares,
/// each provider and target of the layer that wrote it.
pub(crate) fn configuration(
    declared: &[HostCapabilityDeclaration],
    merged: Merged,
) -> Result<Shared, Diagnostics> {
    let check = |shared: &Shared| shared.refusals(declared, Routes::Sessions);
    merged.decode(Reach::Document, check)
}

/// [`configuration`] of `merged` with `modes`, a workspace's file's settings of its
/// sessions' modes, laid over it where there are any, as every file is laid over another:
/// a mode of a name replaced whole in its place, the others following, and its default
/// mode set. What that makes is refused, besides, where its default mode names no mode.
pub(crate) fn moded(
    declared: &[HostCapabilityDeclaration],
    mut laid: Merged,
    modes: Option<Written>,
) -> Result<Shared, Diagnostics> {
    let Some(modes) = modes else {
        return configuration(declared, laid);
    };
    laid.overlay(modes, &named_keys::<Config>());
    let check = |shared: &Shared| {
        let mut refused = shared.refusals(declared, Routes::Sessions);
        refused.extend(shared.config.undeclared_default());
        refused
    };
    laid.decode(Reach::Document, check)
}

/// What the server may consult for a value `layer` writes: anything for the system's, and
/// nothing but what it writes for an account's.
pub(crate) fn reach(layer: Layer) -> Reach {
    match layer {
        Layer::System => Reach::Process,
        Layer::User => Reach::Document,
    }
}

impl fmt::Display for Document {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(..) => formatter.write_str("config"),
            Self::Settings(product, _) => write!(formatter, "{product}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Misplaced {
    #[error("`{0}` holds named entries: each is set by its name")]
    Section(Name),
    #[error("`{0}` holds no named entries: it is set whole")]
    Value(Name),
    #[error("`{0}`'s settings are set in the system layer alone")]
    Layer(HostName),
    #[error("`machines` holds each machine's own rows, each set under its machine")]
    Machines,
    #[error("`{0}`'s settings are not set by machine")]
    Unmachined(HostName),
    #[error("only an entry of the system layer's `mcp` is granted to accounts")]
    Ungranted,
}

impl Document {
    /// The shared configuration, whose modes may grant what `products` declare.
    pub(crate) fn shared(products: &Products) -> Self {
        Self::Config(products.capabilities().into(), products.offered().into())
    }

    pub(crate) fn of(named: Named, products: &Products) -> Result<Self, Unhosted> {
        match named {
            Named::Config => Ok(Self::shared(products)),
            Named::Product(host) => {
                let hosted = products.get(&host)?.clone();
                Ok(Self::Settings(host, hosted))
            }
        }
    }

    pub(crate) fn named(&self) -> Named {
        match self {
            Self::Config(..) => Named::Config,
            Self::Settings(product, _) => Named::Product(product.clone()),
        }
    }

    pub(crate) fn product(&self) -> Option<&HostName> {
        match self {
            Self::Config(..) => None,
            Self::Settings(product, _) => Some(product),
        }
    }

    pub(crate) fn layout(&self) -> Layout {
        match self {
            Self::Config(..) => Layout::shared(),
            Self::Settings(_, hosted) => Layout::settings(&**hosted),
        }
    }

    /// The least trusted layer that writes the document.
    pub(crate) fn writer(&self) -> Layer {
        match self {
            Self::Config(..) => Layer::User,
            Self::Settings(_, hosted) => hosted.writer(),
        }
    }

    /// What `layer` may write of the document, offering each host capability the
    /// document's modes and servers may name.
    pub(crate) fn describe(&self, layer: Layer) -> Shape {
        let reach = reach(layer);
        let (mut shape, offered) = match self {
            Self::Config(_, offered) => (Shared::describe(reach), offered.to_vec()),
            Self::Settings(_, hosted) => {
                let profile = hosted.profile();
                let by =
                    |declared: &HostCapabilityDeclaration| declared.offered(&profile.display_name);
                let offered = profile.capabilities.iter().map(by).collect();
                (hosted.describe(reach), offered)
            }
        };
        shape.declare(&offered);
        shape
    }

    /// Refuse `layer`'s writing the document at all, where its product says a more
    /// trusted layer writes it.
    pub(crate) fn written(&self, layer: Layer) -> Result<(), Misplaced> {
        match self {
            Self::Settings(product, _) if layer > self.writer() => {
                Err(Misplaced::Layer(product.clone()))
            }
            _ => Ok(()),
        }
    }

    /// `row` of `layer`'s document, unless the document's sections, its machines' or the
    /// least trusted layer its product says writes it, say it cannot be.
    pub(crate) fn place(&self, layer: Layer, row: Row) -> Result<Row, Misplaced> {
        self.written(layer)?;
        let layout = self.layout();
        let named = match (row.machine(), self) {
            (None, _) => layout.named,
            (Some(_), Self::Config(..)) => machine_named(),
            (Some(_), Self::Settings(product, _)) => {
                return Err(Misplaced::Unmachined(product.clone()));
            }
        };
        match &row {
            Row::Entry {
                machine: None,
                section: key,
                ..
            }
            | Row::Value { machine: None, key }
                if layout.machined && key.as_str() == MACHINES =>
            {
                Err(Misplaced::Machines)
            }
            Row::Entry { section, .. } if !named.contains(&section.as_str()) => {
                Err(Misplaced::Value(section.clone()))
            }
            Row::Value { key, .. } if named.contains(&key.as_str()) => {
                Err(Misplaced::Section(key.clone()))
            }
            _ => Ok(row),
        }
    }

    /// Refuse a grant of `row` of `layer`'s document unless it is a central MCP server of
    /// the system's, which alone is granted.
    pub(crate) fn granted(&self, layer: Layer, row: &Row) -> Result<(), Misplaced> {
        match (self, layer, row) {
            (
                Self::Config(..),
                Layer::System,
                Row::Entry {
                    machine: None,
                    section,
                    ..
                },
            ) if section.as_str() == MCP => Ok(()),
            _ => Err(Misplaced::Ungranted),
        }
    }

    pub(crate) fn admit(
        &self,
        system: &Rows,
        user: Option<&Rows>,
        judging: Judging<'_>,
    ) -> Result<(), Vec<Diagnostic>> {
        let reading = match (self, judging) {
            (Self::Config(..), Judging::Change(writing)) => Some(Reading {
                written: writing.rows,
                routes: &writing.machines.targets,
                ..Reading::owning(&writing.machines.owned, writing.shape)
            }),
            _ => None,
        };
        admit(&self.layout(), system, user, reading, |merged| {
            self.decode(merged, judging)
        })
    }

    pub(super) fn decode(&self, merged: Merged, judging: Judging<'_>) -> Result<(), Diagnostics> {
        match self {
            // A layer whose mode or model new sessions start with names nothing would
            // fail every launch that seals it, so it is refused where that is written.
            Self::Config(declared, _) => {
                let check = |shared: &Shared| {
                    let routes = match judging {
                        Judging::Seed => Routes::Complete,
                        Judging::Change(_) => Routes::Sessions,
                    };
                    let mut refusals = shared.refusals(declared, routes);
                    refusals.extend(shared.config.defaults().err());
                    match judging {
                        Judging::Change(writing) => writing.routes(&shared.config, &mut refusals),
                        Judging::Seed => refusals.extend(shared.machines.keys().map(|name| {
                            Refused::new(
                                machine_path(name),
                                "enrol the machine with a token before configuring it",
                            )
                        })),
                    }
                    refusals
                };
                merged.decode(Reach::Document, check).map(drop)
            }
            Self::Settings(_, hosted) => hosted.admit(&merged).map(drop),
        }
    }
}

/// What a decode of the configuration refuses of its targets' routes.
#[derive(Clone, Copy)]
pub(crate) enum Judging<'a> {
    /// A seed must stand alone: no machine is enrolled yet.
    Seed,
    /// A change's: only the routes of the targets it writes; a route it breaks of another
    /// target is that target's fault.
    Change(Writing<'a>),
}

/// The rows a change writes, of a document `shape` describes;
/// the machines its writer may name then, each as the target it is; the names of the
/// machines it may root a session on; and those it owns.
#[derive(Clone, Copy)]
pub(crate) struct Writing<'a> {
    pub(crate) rows: &'a [Row],
    pub(crate) shape: &'a Shape,
    pub(crate) machines: &'a Machines,
}

impl Writing<'_> {
    /// Judge the composition once. Only the routes the change writes can refuse it,
    /// in the order it writes them, and only once per target.
    fn routes(&self, config: &Config, refusals: &mut Vec<Refused>) {
        let mut targets = self.rows.iter().filter_map(target_name).peekable();
        if targets.peek().is_none() {
            return;
        }
        let defined = config.targets.entries.iter();
        let defined = defined.filter_map(|(name, entry)| entry.definition(name.clone()).ok());
        let mut judged = skyhook::target::judged(defined.collect(), self.machines.targets.clone());
        for target in targets {
            if let Some(unusable) = judged.remove(target)
                && let Some(refused) = written(target, unusable)
                && refusals.iter().all(|held| held.path != refused.path)
            {
                refusals.push(refused);
            }
        }
    }

    /// What is refused of `row`, which a change writes: a machine's row naming no machine
    /// its writer may root a session on, where it names it.
    pub(crate) fn unnamed(&self, layer: Layer, row: &Row) -> Option<Diagnostic> {
        let machine = row.machine()?;
        if self.machines.root(machine).is_some() {
            return None;
        }
        let path = vec![
            Segment::Key(MACHINES.into()),
            Segment::Key(machine.to_string()),
        ];
        Some(Diagnostic {
            layer,
            row: Some(row.clone()),
            path,
            message: format!("no machine named `{machine}`"),
        })
    }
}

/// A written target's own route fault, not that of a target it routes through.
fn written(target: &str, unusable: Unusable) -> Option<Refused> {
    let at = |field| skyhook_config::target::at(target.into(), field);
    match unusable {
        Unusable::Refused(error) => Some(Refused::new(at(error.field()), error)),
        Unusable::Unroutable(
            RouteError::UnknownReference {
                edge, reference, ..
            },
            ..,
        ) => {
            let message = format!("no target or machine named `{reference}`");
            Some(Refused::new(at(vec![edge.as_str()]), message))
        }
        Unusable::Unroutable(error, ..) => {
            Some(Refused::new(at(error.field().into_iter().collect()), error))
        }
        Unusable::Rerouted | Unusable::Through(..) => None,
    }
}

/// Why each target of a layer cannot be used now, by name: as a session given its targets,
/// over those of the layers it is laid over and over the machines its owner may name then,
/// leaves it out for its route.
pub(crate) struct Faults(BTreeMap<String, Fault>);

impl Faults {
    /// Of the targets `defined`, each by its row, the system's before an account's, over
    /// the machines `machines` their owner may name now, each as the target it is, with
    /// the targets of `absent` and of their names left out, as a session leaves them out.
    pub(crate) fn read<'a>(
        defined: impl IntoIterator<Item = &'a Defined>,
        machines: Vec<TargetDefinition>,
        absent: &[Row],
    ) -> Self {
        let judged = skyhook::target::judged(configured(defined, absent), machines);
        let fault = |(name, unusable): (skyhook_config::target::TargetName, Unusable)| {
            let fault = match unusable {
                Unusable::Unroutable(error, edge, link) => {
                    let link = link.into();
                    match (error, edge) {
                        (RouteError::UnknownReference { .. }, TargetEdge::Origin) => {
                            Fault::UnknownOrigin(link)
                        }
                        (RouteError::UnknownReference { .. }, TargetEdge::Via) => {
                            Fault::UnknownVia(link)
                        }
                        (RouteError::NotJumpable { .. }, _) => Fault::UnjumpableVia(link),
                        (
                            RouteError::OriginMismatch { .. }
                            | RouteError::Cycle(_)
                            | RouteError::SecretsInOneConnection { .. },
                            TargetEdge::Origin,
                        ) => Fault::UnroutableOrigin(link),
                        (
                            RouteError::OriginMismatch { .. }
                            | RouteError::Cycle(_)
                            | RouteError::SecretsInOneConnection { .. },
                            TargetEdge::Via,
                        ) => Fault::UnroutableVia(link),
                    }
                }
                Unusable::Through(TargetEdge::Origin, next) => Fault::UnusableOrigin(next.into()),
                Unusable::Through(TargetEdge::Via, next) => Fault::UnusableVia(next.into()),
                // Neither is for a route: a definition refused by itself is refused where
                // it is written, and only a system target is rerouted, by an account's
                // layer, whose reader is shown its own targets alone.
                Unusable::Refused(_) | Unusable::Rerouted => return None,
            };
            Some((name.into(), fault))
        };
        Self(judged.into_iter().filter_map(fault).collect())
    }

    pub(crate) fn fault(&self, row: &Row) -> Option<Fault> {
        match row {
            Row::Entry {
                machine: None,
                section,
                name,
            } if section.as_str() == TARGETS => self.0.get(name.as_str()).cloned(),
            _ => None,
        }
    }
}

/// How an account's rows of the shared configuration are read. A row bound to a machine
/// the account owns, by the server's record of that machine, is read there alone, which
/// reads what a credential in it names as it reads its own: the rows of the machines
/// `owned` names, and each target whose `origin` names one of them while no
/// target of the layers has that name, nor routes to another machine of `routes`. A
/// machine's row or a target that is bound to none and names a credential's source is
/// left out, unless it is one of `written`, the rows a change writes, which is then
/// decoded and refused as written.
#[derive(Clone, Copy)]
pub(crate) struct Reading<'a> {
    pub(super) owned: &'a BTreeMap<MachineName, MachineId>,
    /// The machines the account's targets may route through now, each as the target it
    /// is, as far as the reader has read them.
    pub(crate) routes: &'a [TargetDefinition],
    pub(crate) written: &'a [Row],
    /// What the account's layer may write, which says where a row's secrets are.
    pub(crate) shape: &'a Shape,
}

/// How a row is read.
pub(crate) enum Read {
    Written,
    /// Read only on this machine, which reads what it names.
    Bound(MachineId),
    /// Left out, for this fault, with whatever of another layer has its place.
    LeftOut(Fault),
}

impl<'a> Reading<'a> {
    /// The rows read wherever they are, of an account that owns the machines `owned`.
    pub(crate) fn owning(owned: &'a BTreeMap<MachineName, MachineId>, shape: &'a Shape) -> Self {
        Self {
            owned,
            routes: &[],
            written: &[],
            shape,
        }
    }

    /// How `row`, which writes `value`, is read, where `targets` names the targets of the
    /// layers.
    pub(crate) fn read(&self, row: &Row, value: &Node, targets: &BTreeSet<&str>) -> Read {
        let (machine, fault) = match row {
            Row::Entry {
                machine: Some(machine),
                ..
            }
            | Row::Value {
                machine: Some(machine),
                ..
            } => (
                self.owned.get(machine).copied(),
                Fault::UnownedMachine(machine.clone()),
            ),
            Row::Entry { section, .. } if section.as_str() == TARGETS => {
                let Some(origin) = (value.as_map())
                    .and_then(|target| target.get(TargetEdge::Origin.as_str()))
                    .and_then(Node::as_str)
                else {
                    return Read::Written;
                };
                let routed = |machine: &MachineId| {
                    let route = self
                        .routes
                        .iter()
                        .find(|route| route.name.as_str() == origin);
                    route.is_none_or(|route| route.machine() == Some(*machine))
                };
                let machine = (!targets.contains(origin))
                    .then(|| self.owned.get(origin).copied())
                    .flatten()
                    .filter(routed);
                (machine, Fault::UnownedOrigin(origin.to_owned()))
            }
            Row::Entry { .. } | Row::Value { .. } => return Read::Written,
        };
        let sourced = || {
            let shape = row.shape(self.shape);
            shape.is_some_and(|shape| shape.sourced(&mut skyhook_base::decode::json(value)))
        };
        match machine {
            Some(machine) => Read::Bound(machine),
            None if self.written.contains(row) || !sourced() => Read::Written,
            None => Read::LeftOut(fault),
        }
    }
}

/// What `user`'s rows over the system's, of a document laid out as `layout` says,
/// `decode` as, when they decode, a user's values consulting nothing but what they
/// write, but as `reading` reads them where it does; else every refusal, of the layer and
/// the row that wrote it.
pub(crate) fn admit<T>(
    layout: &Layout,
    system: &Rows,
    user: Option<&Rows>,
    reading: Option<Reading<'_>>,
    decode: impl FnOnce(Merged) -> Result<T, Diagnostics>,
) -> Result<T, Vec<Diagnostic>> {
    let targets = BTreeSet::from_iter([Some(system), user].into_iter().flatten().flat_map(targets));
    let system = parsed(system, Layer::System)?;
    let user = user.map(|user| parsed(user, Layer::User)).transpose()?;
    admit_parsed(layout, (system, user), &targets, reading, decode)
}

/// Each of a layer's rows beside the value it writes.
pub(crate) type Parsed<'a> = Vec<(&'a Row, Node)>;

/// [`admit`] of rows each beside the value it writes, where `targets` names the targets
/// of both layers.
pub(crate) fn admit_parsed<T>(
    layout: &Layout,
    (system, user): (Parsed<'_>, Option<Parsed<'_>>),
    targets: &BTreeSet<&str>,
    reading: Option<Reading<'_>>,
    decode: impl FnOnce(Merged) -> Result<T, Diagnostics>,
) -> Result<T, Vec<Diagnostic>> {
    let mut merged = Merged::default();
    let mut absent = BTreeSet::new();
    let user = Vec::from_iter(user.into_iter().flatten().map(|(row, value)| {
        let read = match &reading {
            Some(reading) => reading.read(row, &value, targets),
            None => Read::Written,
        };
        if matches!(read, Read::LeftOut(_)) {
            absent.insert(row);
        }
        (row, value, read)
    }));
    // A row left out keeps its place: nothing of the system's has it in its stead.
    let system = system.into_iter().filter(|(row, _)| !absent.contains(row));
    let system = system.map(|(row, value)| (row, value, Read::Written));
    rows::lay(system, &mut merged, Layer::System, layout);
    rows::lay(user, &mut merged, Layer::User, layout);
    decode(merged).map_err(|diagnostics| {
        let rows = (diagnostics.0.into_iter()).map(|diagnostic| Diagnostic {
            layer: diagnostic.at.layer,
            row: row_of(&diagnostic.path.0, layout),
            path: diagnostic.path.0,
            message: diagnostic.message,
        });
        rows.collect()
    })
}

/// A target by its row, as it holds by itself: none where it does not.
pub(crate) type Defined = (Row, Option<TargetDefinition>);

/// The targets of `defined`, the system's before an account's, a session is given, one of a
/// name, those of `absent` and of their names left out, as a session leaves them out.
pub(crate) fn configured<'a>(
    defined: impl IntoIterator<Item = &'a Defined>,
    absent: &[Row],
) -> Vec<TargetDefinition> {
    let mut configured = BTreeMap::new();
    for (row, target) in defined {
        let Some(name) = target_name(row) else {
            continue;
        };
        if !absent.contains(row) {
            configured.insert(name.to_owned(), target.clone());
        }
    }
    configured.into_values().flatten().collect()
}

/// The target `row`, `layer`'s, which writes `node`, as it holds by itself.
pub(crate) fn defined(layer: Layer, row: &Row, node: &Node) -> Defined {
    let target = target_name(row).and_then(|name| {
        let mut cx = Context::default();
        let target = TargetConfig::decode(node, &mut cx);
        let target = cx.finish(target).ok()?;
        target
            .check(name.to_owned(), skyhook_config::target::Source::Host(layer))
            .ok()
    });
    (row.clone(), target)
}

/// The names of the targets `rows` write.
pub(crate) fn targets(rows: &Rows) -> impl Iterator<Item = &str> {
    rows.keys().filter_map(target_name)
}

/// The name of the target `row` is, where it is one: an entry of the top level's
/// `targets`.
pub(crate) fn target_name(row: &Row) -> Option<&str> {
    match row {
        Row::Entry {
            machine: None,
            section,
            name,
        } if section.as_str() == TARGETS => Some(name.as_str()),
        _ => None,
    }
}

pub(super) fn parse(layer: Layer, row: &Row, body: &str) -> Result<Node, Vec<Diagnostic>> {
    skyhook_config::yaml::read(body, None).map_err(|error| {
        vec![Diagnostic {
            layer,
            path: row.path(),
            row: Some(row.clone()),
            message: format!("invalid YAML: {error}"),
        }]
    })
}

/// Each of `rows`, `layer`'s, beside the value it writes, unless one is no YAML.
fn parsed(rows: &Rows, layer: Layer) -> Result<Parsed<'_>, Vec<Diagnostic>> {
    let (mut parsed, mut refused) = (Vec::new(), Vec::new());
    for (row, body) in rows.bodies() {
        match parse(layer, row, body) {
            Ok(value) => parsed.push((row, value)),
            Err(errors) => refused.extend(errors),
        }
    }
    if refused.is_empty() {
        Ok(parsed)
    } else {
        Err(refused)
    }
}

/// The row a refusal at `path` is of: the entry of a section of named entries its first
/// two keys name, or the value its first names, of the document's top level or of the
/// machine its first two name. A refusal of the document, a section or a machine as a
/// whole is of no row.
fn row_of(path: &[Segment], layout: &Layout) -> Option<Row> {
    let name = |key: &String| key.clone().try_into().ok();
    let machines = |key: &String| layout.machined && key == MACHINES;
    let (machine, within, named) = match path {
        [Segment::Key(key), Segment::Key(machine), within @ ..] if machines(key) => {
            (Some(machine.parse().ok()?), within, machine_named())
        }
        [Segment::Key(key), ..] if machines(key) => return None,
        _ => (None, path, layout.named.clone()),
    };
    match within {
        [Segment::Key(section), Segment::Key(entry), ..] if named.contains(&section.as_str()) => {
            Some(Row::Entry {
                machine,
                section: name(section)?,
                name: name(entry)?,
            })
        }
        [Segment::Key(key), ..] if !named.contains(&key.as_str()) => Some(Row::Value {
            machine,
            key: name(key)?,
        }),
        _ => None,
    }
}

/// What is refused of a change: of the layer and the row that writes it, at the path of
/// the refused setting from the document's root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Diagnostic {
    pub(crate) layer: Layer,
    /// None when the document, a section or a machine as a whole is refused.
    #[serde(flatten)]
    pub(crate) row: Option<Row>,
    pub(crate) path: Vec<Segment>,
    pub(crate) message: String,
}

/// `layer providers.local: `providers.local.codec`: message`.
impl fmt::Display for Diagnostic {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.layer)?;
        if let Some(row) = &self.row {
            write!(formatter, " {row}")?;
        }
        match self.path.is_empty() {
            true => write!(formatter, ": {}", self.message),
            false => {
                let path = Path(self.path.clone());
                write!(formatter, ": `{path}`: {}", self.message)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A layer of the server describes the configuration with each MCP server's
    /// `default`, an account's choice of the servers a new session gets, and each
    /// machine's servers and choice of them; the servers of the top level, central in
    /// either layer, are reached over HTTP alone, and start nothing while unreachable.
    #[test]
    fn a_layer_is_described_with_its_servers_default_and_the_accounts_choice() {
        let described = |reach| {
            let Shape::Record(layer) = Shared::describe(reach) else {
                panic!("a layer is a record");
            };
            layer
        };
        let servers = |shape: &Shape| {
            let Shape::Map { key, value, .. } = shape.clone() else {
                panic!("servers are named");
            };
            let Shape::Record(server) = *value else {
                panic!("a server is a record");
            };
            (key, server)
        };
        let transports = |server: &Record| {
            let tag = server.tag.as_ref().unwrap();
            let variants = tag.variants.iter().map(|variant| {
                let keys = variant.record.fields.iter().map(|field| field.key.clone());
                (variant.name.clone(), Vec::from_iter(keys))
            });
            Vec::from_iter(variants)
        };
        let choice_of = Shape::Map {
            key: None,
            names: None,
            value: Box::new(Shape::Bool),
            ordered: false,
            called: None,
        };
        let central = [(
            "streamable_http".to_owned(),
            ["url", "headers"].map(String::from).to_vec(),
        )];
        for reach in [Reach::Process, Reach::Document] {
            let layer = described(reach);
            let (key, server) = servers(&layer.field(MCP).unwrap().shape);
            assert_eq!(key.as_deref(), Some("Name"));
            assert_eq!(server.field("default").unwrap().shape, Shape::Bool);
            assert_eq!(transports(&server), central);
            assert_eq!(layer.field(MCP_DEFAULTS).unwrap().shape, choice_of);
            let Shape::Map { key, value, .. } = layer.field(MACHINES).unwrap().shape.clone() else {
                panic!("machines are named");
            };
            assert_eq!(key.as_deref(), Some("Machine"));
            let Shape::Record(machine) = *value else {
                panic!("a machine's rows are a record");
            };
            let (_, machined) = servers(&machine.field(MCP).unwrap().shape);
            let machined = transports(&machined).into_iter().map(|(name, _)| name);
            assert!(machined.eq(["stdio", "streamable_http"]));
            assert_eq!(machine.field(MCP_DEFAULTS).unwrap().shape, choice_of);
        }
    }

    /// Every document of the products the server's binary hosts is described for each
    /// layer, its capabilities offering each host capability it may name: the shared
    /// configuration's every hosted product's, and a product's settings its own.
    #[test]
    fn every_document_is_described_for_each_layer_with_its_hosts_capabilities() {
        let products = Products::default().with(skyhook::product::Skyhook).unwrap();
        let products = products.with(skyhook_security::Security).unwrap();
        let products = products.with(skyhook_chat::Chat).unwrap();
        let declared = products.capabilities();
        let named = products.hosts().cloned().map(Named::Product);
        for named in [Named::Config].into_iter().chain(named) {
            let document = Document::of(named.clone(), &products).unwrap();
            let offered = match &document {
                Document::Config(..) => declared.clone(),
                Document::Settings(_, hosted) => hosted.profile().capabilities,
            };
            let offered = Vec::from_iter(offered.iter().map(|declared| declared.name.clone()));
            for layer in [Layer::System, Layer::User] {
                let described = serde_json::to_string(&document.describe(layer)).unwrap();
                assert!(!described.contains("\"open\""), "{named:?}");
                for capability in &offered {
                    let name = format!("\"{}\"", capability.as_str());
                    assert!(described.contains(&name), "{named:?} {name}");
                }
            }
        }
        assert!(!declared.is_empty());
    }

    /// A machine's servers may require capabilities declared by any hosted product.
    /// An undeclared one refuses both a change and the load of a stored configuration.
    #[test]
    fn a_machines_mcp_capabilities_must_be_declared() {
        let products = Products::default().with(skyhook::product::Skyhook).unwrap();
        let products = products.with(skyhook_security::Security).unwrap();
        let document = Document::shared(&products);
        let row = crate::config::tests::machined("gpu", MCP, "docs");
        let change = Judging::Change(Writing {
            rows: std::slice::from_ref(&row),
            shape: &document.describe(Layer::System),
            machines: &Machines::default(),
        });
        let mut system = Rows::default();
        let server =
            "transport: stdio\nstart_command: [docs]\ncapabilities: [security.verdict, read]";
        system.put(row.clone(), server.into());
        document.admit(&system, None, change).unwrap();
        system.put(row.clone(), server.replace("read", "unknown.feature"));
        let mut path = row.path();
        path.extend([Segment::Key("capabilities".into()), Segment::Index(1)]);
        let load = |merged| configuration(&products.capabilities(), merged).map(drop);
        for result in [
            document.admit(&system, None, change),
            admit(&document.layout(), &system, None, None, load),
        ] {
            let refused = result.unwrap_err();
            let [fault] = &refused[..] else {
                panic!("{refused:?}");
            };
            assert_eq!(fault.row.as_ref(), Some(&row));
            assert_eq!(fault.layer, Layer::System);
            assert_eq!(fault.path, path);
            assert!(fault.message.contains("`unknown.feature`"));
        }
    }

    /// A workspace's modes are laid over the configuration as a command line lays its file
    /// over a user's: a mode of a name the configuration holds replaced whole in its place,
    /// a new one following, and its default mode set. One whose modes do not decode over
    /// the configuration, or whose default mode names none, is refused where it writes it.
    #[test]
    fn a_workspaces_modes_are_laid_over_the_configuration() {
        let file = std::path::Path::new("/work/.skyhook/config.yaml");
        let layer = |text: &str, file: Option<&std::path::Path>| {
            let node = skyhook_config::yaml::read(text, file.map(Into::into)).unwrap();
            let Value::Map(entries) = node.value else {
                panic!("a layer is a mapping");
            };
            let layer = skyhook_base::decode::Layer::User;
            Written {
                entries,
                at: node.at,
                layer,
            }
        };
        let mut merged = Merged::default();
        let account = layer("modes: {review: {capabilities: [read]}}", None);
        merged.overlay(account, &named_keys::<Config>());
        let laid = |workspace: &str| moded(&[], merged.clone(), Some(layer(workspace, Some(file))));
        let workspace = "default_mode: look\nmodes:\n  general: {capabilities: [read]}\n  \
                         look: {capabilities: [read, write]}\n";
        let config = laid(workspace).unwrap().config;
        let modes = config.modes.iter().map(|(name, mode)| {
            let capabilities = mode.capabilities.iter().map(|held| held.as_str());
            (name.as_str(), capabilities.collect::<Vec<_>>().join(" "))
        });
        let modes = Vec::from_iter(modes);
        let expected = [
            ("general", "read"),
            ("review", "read"),
            ("look", "read write"),
        ];
        assert_eq!(modes, expected.map(|(name, held)| (name, held.to_owned())));
        assert_eq!(config.default_mode.as_str(), "look");
        for (workspace, said) in [
            (
                "modes:\n  look: {capabilities: [wirte]}\n",
                "/work/.skyhook/config.yaml:2:25: `modes.look.capabilities[0]`",
            ),
            (
                "default_mode: gone\n",
                "/work/.skyhook/config.yaml:1:15: `default_mode`: default_mode is not a declared",
            ),
        ] {
            let refused = laid(workspace).err().unwrap().to_string();
            assert!(refused.starts_with(said), "{refused}");
        }
    }
}
