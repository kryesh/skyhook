//! The documents a layer holds rows of, what each decodes as, and what is refused of
//! one, said of the row that wrote it.

use std::{collections::BTreeMap, fmt, sync::Arc};

use serde::Serialize;
use skyhook::config::Refused;
use skyhook::target::{Routes, Unusable};
use skyhook::{
    config::{Config, layer::Merged},
    mcp::McpServerConfig,
    product::{Hosted, Products, Unhosted},
};
use skyhook_base::decode::{
    Context, Decode, Diagnostics, Map, Node, Reach, Segment, Value, named_keys,
};
use skyhook_config::target::{RouteError, TargetConfig, TargetDefinition, TargetEdge};
use skyhook_display::{
    identity::HostName, mcp::McpDefault, tool::policy::HostCapabilityDeclaration,
};

use super::{
    Change, Layer,
    rows::{Name, Row, Rows, Unreadable},
};

/// The shared configuration as the server's layers write it, whose MCP servers each
/// start as their own `default` says, and the account's choice over that, by server
/// name: a launch applies it once its product has configured the servers, so it holds
/// for one the product defines.
pub(crate) struct Shared {
    pub(crate) config: Config,
    pub(crate) mcp_defaults: BTreeMap<String, McpDefault>,
}

/// An MCP server as a layer of the server writes it: a configuration file's server, and
/// whether a new session gets it unless its opening leaves it out.
#[derive(Decode)]
struct LayerMcp {
    #[decode(flatten)]
    server: McpServerConfig,
    default: Option<bool>,
}

const TARGETS: &str = "targets";
const MCP: &str = "mcp";
/// An account's choice of the servers a new session gets unless its opening says
/// otherwise, by name, over each server's own `default`.
const MCP_DEFAULTS: &str = "mcp_defaults";

fn section<T: Decode>(
    map: &Map,
    key: &'static str,
    cx: &mut Context,
) -> Option<BTreeMap<String, T>> {
    match map.get(key) {
        Some(section) => cx.within(Segment::Key(key.into()), |cx| BTreeMap::decode(section, cx)),
        None => Some(BTreeMap::new()),
    }
}

impl Decode for Shared {
    fn decode(node: &Node, cx: &mut Context) -> Option<Self> {
        let Some(map) = node.as_map() else {
            return Config::decode(node, cx).map(|config| Self {
                config,
                mcp_defaults: BTreeMap::new(),
            });
        };
        let mut rest = Map::default();
        let shared = |key: &&String| ![MCP, MCP_DEFAULTS].contains(&key.as_str());
        for (key, entry) in map.iter().filter(|(key, _)| shared(key)) {
            rest.insert(key.clone(), entry.clone());
        }
        let rest = Node {
            value: Value::Map(rest),
            at: node.at.clone(),
        };
        let config = Config::decode(&rest, cx);
        let mcp = section::<LayerMcp>(map, MCP, cx);
        let defaults = section::<bool>(map, MCP_DEFAULTS, cx);
        let (mut config, mcp, defaults) = (config?, mcp?, defaults?);
        let starting = |on| if on { McpDefault::On } else { McpDefault::Off };
        for (name, layered) in mcp {
            let mut server = layered.server;
            server.default = starting(layered.default.unwrap_or(true));
            config.mcp.insert(name, server);
        }
        let mcp_defaults = defaults.into_iter().map(|(name, on)| (name, starting(on)));
        Some(Self {
            config,
            mcp_defaults: mcp_defaults.collect(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Named {
    Config,
    Product(HostName),
}

/// A document of a hosted product, or the shared configuration, whose modes may grant
/// what any hosted product declares.
#[derive(Clone)]
pub(crate) enum Document {
    Config(Arc<[HostCapabilityDeclaration]>),
    Settings(HostName, Arc<dyn Hosted>),
}

/// `merged` as the shared configuration whose modes may grant what `declared` declares,
/// each provider and target of the layer that wrote it.
pub(crate) fn configuration(
    declared: &[HostCapabilityDeclaration],
    merged: Merged,
) -> Result<Shared, Diagnostics> {
    let check = |shared: &Shared| (shared.config).refusals(Some(declared), Routes::Sessions);
    merged.decode(Reach::Document, check)
}

impl fmt::Display for Document {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(_) => formatter.write_str("config"),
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
}

impl Document {
    pub(crate) fn of(named: Named, products: &Products) -> Result<Self, Unhosted> {
        match named {
            Named::Config => Ok(Self::Config(products.capabilities().into())),
            Named::Product(host) => {
                let hosted = products.get(&host)?.clone();
                Ok(Self::Settings(host, hosted))
            }
        }
    }

    pub(crate) fn product(&self) -> Option<&HostName> {
        match self {
            Self::Config(_) => None,
            Self::Settings(product, _) => Some(product),
        }
    }

    pub(crate) fn named(&self) -> Vec<&'static str> {
        match self {
            Self::Config(_) => named_keys::<Config>(),
            Self::Settings(_, hosted) => hosted.named(),
        }
    }

    /// `row` of `layer`'s document, unless the document's sections, or the least trusted
    /// layer its product says writes it, say it cannot be.
    pub(crate) fn place(&self, layer: Layer, row: Row) -> Result<Row, Misplaced> {
        if let Self::Settings(product, hosted) = self
            && layer > hosted.writer()
        {
            return Err(Misplaced::Layer(product.clone()));
        }
        let named = self.named();
        match &row {
            Row::Entry { section, .. } if !named.contains(&section.as_str()) => {
                Err(Misplaced::Value(section.clone()))
            }
            Row::Value { key } if named.contains(&key.as_str()) => {
                Err(Misplaced::Section(key.clone()))
            }
            _ => Ok(row),
        }
    }

    /// The target `change` writes to `row`, whose route is judged where it is written:
    /// one of the shared configuration, which alone holds targets.
    pub(crate) fn target<'a>(&self, row: &'a Row, change: &Change) -> Option<&'a Name> {
        match (self, row, change) {
            (Self::Config(_), Row::Entry { section, name }, Change::Put(_))
                if section.as_str() == TARGETS =>
            {
                Some(name)
            }
            _ => None,
        }
    }

    pub(crate) fn admit(
        &self,
        system: &Rows,
        user: Option<&Rows>,
        judging: Judging<'_>,
    ) -> Result<(), Vec<Diagnostic>> {
        admit(&self.named(), system, user, |merged| {
            self.decode(merged, judging)
        })
    }

    pub(super) fn decode(&self, merged: Merged, judging: Judging<'_>) -> Result<(), Diagnostics> {
        match self {
            // A layer whose mode or model new sessions start with names nothing would
            // fail every launch that seals it, so it is refused where that is written.
            Self::Config(declared) => {
                let check = |Shared { config, .. }: &Shared| {
                    let routes = match judging {
                        Judging::Seed => Routes::Layer,
                        Judging::Change(_) => Routes::Sessions,
                    };
                    let mut refusals = config.refusals(Some(declared), routes);
                    refusals.extend(config.defaults().err());
                    if let Judging::Change(Some(Writing { target, machines })) = judging {
                        let written = written(config, target, machines);
                        let fresh = |refused: &Refused| {
                            refusals.iter().all(|held| held.path != refused.path)
                        };
                        refusals.extend(written.filter(fresh));
                    }
                    refusals
                };
                merged.decode(Reach::Document, check).map(drop)
            }
            Self::Settings(_, hosted) => hosted.admit(&merged),
        }
    }
}

/// What a decode of the configuration refuses of its targets' routes.
#[derive(Clone, Copy)]
pub(crate) enum Judging<'a> {
    /// A seed's: every route fault but a name no target is, which a machine linked later
    /// may be, as a candidate layer's.
    Seed,
    /// A change's: only the route of the target it writes, if it writes one; a route it
    /// breaks of another target is that target's fault.
    Change(Option<Writing<'a>>),
}

/// A target a change writes, and the machines its writer may name then, each as the
/// target it is.
#[derive(Clone, Copy)]
pub(crate) struct Writing<'a> {
    pub(crate) target: &'a str,
    pub(crate) machines: &'a [TargetDefinition],
}

/// What a session given `config`'s targets over `machines` refuses of the target
/// `target`, as a change that writes it is refused: a name its route gives that is
/// neither, as naming no target or machine.
fn written(config: &Config, target: &str, machines: &[TargetDefinition]) -> Option<Refused> {
    let defined = config.targets.entries.iter();
    let defined = defined.filter_map(|(name, entry)| entry.definition(name.clone()).ok());
    let mut judged = skyhook::target::judged(defined.collect(), machines.to_vec());
    let at = |field| skyhook_config::target::at(target.into(), field);
    match judged.remove(target)? {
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

/// Why a layer's target cannot be used now: what its `origin` or `via` names is no target
/// or machine the layer may route through, or is one that cannot be used itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Fault {
    UnknownOrigin(String),
    UnknownVia(String),
    /// Its jump names what no jump is: a machine, or a target of another transport.
    UnjumpableVia(String),
    /// Its route through the link is broken another way: a cycle, a jump that starts from
    /// another origin, or two secrets in one SSH connection.
    UnroutableOrigin(String),
    UnroutableVia(String),
    UnusableOrigin(String),
    UnusableVia(String),
}

/// Why each target of a layer cannot be used now, by name: as a session given its targets,
/// over those of the layers it is laid over and over the machines its owner may name then,
/// leaves it out for its route.
pub(crate) struct Faults(BTreeMap<String, Fault>);

impl Faults {
    pub(crate) fn read(
        db: &skyhook::db::Db,
        owner: Option<crate::account::AccountId>,
        rows: &Rows,
        online: &std::collections::HashSet<crate::link::PeerId>,
    ) -> skyhook::db::DbResult<Self> {
        let system = owner.map(|_| Rows::read(db, None, None)).transpose()?;
        let own = owner.map_or(Layer::System, |_| Layer::User);
        let layers = [(system.as_ref(), Layer::System), (Some(rows), own)];
        let layers = layers
            .into_iter()
            .filter_map(|(rows, layer)| Some((rows?, layer)));
        let mut defined = BTreeMap::new();
        for (rows, layer) in layers {
            for (row, body) in &rows.0 {
                let Row::Entry { section, name } = row else {
                    continue;
                };
                if section.as_str() != TARGETS {
                    continue;
                }
                let source = skyhook_config::target::Source::Host(layer);
                let target = skyhook_config::yaml::parse::<TargetConfig>(body).ok();
                let target = target.and_then(|target| target.check(name.to_string(), source).ok());
                defined.insert(name.to_string(), target);
            }
        }
        let machines = crate::link::machine_targets(db, owner, online)?;
        let judged = skyhook::target::judged(defined.into_values().flatten().collect(), machines);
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
        Ok(Self(judged.into_iter().filter_map(fault).collect()))
    }

    pub(crate) fn fault(&self, row: &Row) -> Option<Fault> {
        match row {
            Row::Entry { section, name } if section.as_str() == TARGETS => {
                self.0.get(name.as_str()).cloned()
            }
            _ => None,
        }
    }
}

/// What `user`'s rows over the system's, of a document whose sections of named entries
/// are `named`, `decode` as, when they decode, a user's values consulting nothing but
/// what they write; else every refusal, of the layer and the row that wrote it.
pub(crate) fn admit<T>(
    named: &[&str],
    system: &Rows,
    user: Option<&Rows>,
    decode: impl FnOnce(Merged) -> Result<T, Diagnostics>,
) -> Result<T, Vec<Diagnostic>> {
    let mut merged = Merged::default();
    merged.overlay(read(system, Layer::System)?, named);
    if let Some(user) = user {
        merged.overlay(read(user, Layer::User)?, named);
    }
    decode(merged).map_err(|diagnostics| {
        let rows = (diagnostics.0.into_iter()).map(|diagnostic| Diagnostic {
            layer: diagnostic.at.layer,
            row: row_of(&diagnostic.path.0, named),
            line: diagnostic.at.line,
            column: diagnostic.at.column,
            path: diagnostic.path.to_string(),
            message: diagnostic.message,
        });
        rows.collect()
    })
}

fn read(rows: &Rows, layer: Layer) -> Result<skyhook::config::layer::Written, Vec<Diagnostic>> {
    rows.layer(layer).map_err(|unreadable| {
        let refused = unreadable.into_iter().map(|unreadable| {
            let Unreadable { row, at, message } = unreadable;
            Diagnostic {
                layer,
                path: row.to_string(),
                row: Some(row),
                line: at.line,
                column: at.column,
                message,
            }
        });
        refused.collect()
    })
}

/// The row a refusal at `path` is of: the entry of a section of named entries its first
/// two keys name, or the value its first names. A refusal of the document or of a
/// section as a whole is of no row.
fn row_of(path: &[Segment], named: &[&str]) -> Option<Row> {
    let name = |key: &String| key.clone().try_into().ok();
    match path {
        [Segment::Key(section), Segment::Key(entry), ..] if named.contains(&section.as_str()) => {
            Some(Row::Entry {
                section: name(section)?,
                name: name(entry)?,
            })
        }
        [Segment::Key(key), ..] if !named.contains(&key.as_str()) => {
            Some(Row::Value { key: name(key)? })
        }
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Diagnostic {
    pub(crate) layer: Layer,
    /// None when the document as a whole is refused.
    #[serde(flatten)]
    pub(crate) row: Option<Row>,
    pub(crate) line: u64,
    pub(crate) column: u64,
    /// The refused setting's path from the document's root.
    pub(crate) path: String,
    pub(crate) message: String,
}

/// `layer providers.local 3:5: `providers.local.codec`: message`.
impl fmt::Display for Diagnostic {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.layer)?;
        if let Some(row) = &self.row {
            write!(formatter, " {row}")?;
        }
        let Self {
            line,
            column,
            path,
            message,
            ..
        } = self;
        write!(formatter, " {line}:{column}: `{path}`: {message}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::{PROVIDER, entry};

    /// An account's row naming a credential's source, which no check passed as it was
    /// written, is refused at launch; the system's is kept.
    #[test]
    fn a_sourced_credential_in_an_accounts_row_is_refused_at_launch() {
        let keyed = format!("{PROVIDER}api_key: {{env: HOME}}\n");
        let launched = |layer| {
            let rows = Rows(vec![(entry("providers", "keyed"), keyed.clone())]);
            let mut merged = Merged::default();
            merged.overlay(rows.layer(layer).ok().unwrap(), &named_keys::<Config>());
            configuration(&[], merged)
        };
        assert!(launched(Layer::User).is_err());
        launched(Layer::System).unwrap();
    }
}
