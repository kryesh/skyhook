//! Targets and the journaled contract: agent starts, modes, delegations, profiles and
//! model contexts.

use std::collections::HashMap;

use super::{decode::*, encode::*, *};
use crate::target::TargetDefinition;
use skyhook_base::machine::MachineId;
use skyhook_base::path::TargetPath;
use skyhook_config::target::Revisions;
use skyhook_config::target::{
    Connection, Endpoint, Origin, Password, Remote, SshAuth, SshAuthKind, SshOptions, TargetName,
    TargetType, WinrmOptions,
};
use skyhook_display::tool::ToolDefinition;
use skyhook_display::tool::policy::CapabilitySet;
use skyhook_display::{
    config::{delegation::Delegates, mode::Edition},
    provider::{
        model::{ModelProfile, ModelRef},
        protocol::{ResponseSchema, SystemSegment},
    },
    session::{
        DelegationSelection, Edited, ModeSelection, ModelContext, ProfileSnapshot, SessionEvent,
    },
    tool::policy::InteractiveListed,
};
use skyhook_worker::{
    origin::{
        ssh::SshUser,
        winrm::{Auth, AuthKind, Fingerprint, Tls, TlsKind},
    },
    secret::Credential,
};

fn digest(value: &impl serde::Serialize) -> DbResult<Vec<u8>> {
    use sha2::Digest as _;
    let bytes = serde_json::to_vec(value).map_err(|error| corrupt(error.to_string()))?;
    Ok(sha2::Sha256::digest(bytes).to_vec())
}

fn known(db: &Db, table: &str, digest: Vec<u8>) -> DbResult<Option<i64>> {
    db.query_row(
        format!("SELECT id FROM {table} WHERE digest = ?1"),
        params![digest],
        |row| Ok(row.get::<i64>(0)?),
    )
}

fn by_digest(db: &Db, table: &str, digest: Vec<u8>) -> DbResult<i64> {
    known(db, table, digest)?.ok_or_else(|| corrupt(format!("{table} row is missing")))
}

impl Encoder {
    pub(super) fn contract(&mut self, db: &Db, entry: Entry, event: &SessionEvent) -> DbResult<()> {
        let seq = entry.seq;
        match event {
            SessionEvent::AgentStarted {
                profile,
                mode,
                delegation,
                capabilities,
                location,
                ..
            } => {
                let profile = self::profile(db, profile)?;
                let target = self.target(db, &location.target)?;
                db.execute(
                    "INSERT INTO agent_start (entry, profile, location_target, \
                     location_workspace) VALUES (?1, ?2, ?3, ?4)",
                    params![seq, profile, target, location.workspace.as_str()],
                )?;
                if let Some(mode) = mode {
                    self::mode(db, seq, mode)?;
                }
                if let Some(delegation) = delegation {
                    self::delegation(db, seq, delegation)?;
                }
                self::capabilities(db, seq, capabilities)
            }
            SessionEvent::ModeChanged { mode, capabilities } => {
                self::mode(db, seq, mode)?;
                self::capabilities(db, seq, capabilities)
            }
            SessionEvent::ModelChanged {
                profile,
                delegation,
            } => {
                let profile = self::profile(db, profile)?;
                db.execute(
                    "INSERT INTO model_selection (entry, profile) VALUES (?1, ?2)",
                    params![seq, profile],
                )?;
                match delegation {
                    Some(delegation) => self::delegation(db, seq, delegation),
                    None => Ok(()),
                }
            }
            SessionEvent::ModelContext { context } => self.context(db, seq, context),
            _ => unreachable!("{} is not a contract event", event.kind()),
        }
    }

    pub(super) fn targets(
        &mut self,
        db: &Db,
        entry: u64,
        pins: &[(TargetName, u64)],
        defined: &mut std::slice::Iter<'_, TargetDefinition>,
    ) -> DbResult<()> {
        for (name, revision) in pins {
            let definition = defined
                .next()
                .filter(|target| target.name == *name && target.revision == *revision)
                .ok_or_else(|| rejected(format!("{name} revision {revision} is not defined")))?;
            let target = self.target(db, &definition.name.clone().into())?;
            let mut named = |name: Option<&TargetName>| {
                name.map(|name| self.target(db, &name.clone().into()))
                    .transpose()
            };
            let (via, origin) = (named(definition.via())?, named(definition.origin())?);
            let remote = definition.remote();
            let revision = db.insert(
                "INSERT INTO target_revision (target, entry, revision, source, host, os, \
                 workspace, transport, via, origin, origin_machine) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    target,
                    entry,
                    definition.revision,
                    definition.source,
                    remote.map(|remote| remote.host.as_str()),
                    definition.os,
                    definition.workspace.as_str(),
                    definition.kind(),
                    via,
                    origin,
                    definition.origin_machine().map(|id| id.0),
                ],
            )?;
            match &definition.endpoint {
                Endpoint::Remote(remote) => {
                    match &remote.connection {
                        Connection::Ssh(ssh) => self::ssh(db, revision, ssh)?,
                        Connection::Winrm(winrm) => self::winrm(db, revision, winrm)?,
                    }
                    if let Some(password) = remote.connection.password() {
                        self::password(db, revision, password)?;
                    }
                }
                Endpoint::Daemon(machine) => drop(db.execute(
                    "INSERT INTO target_daemon (revision, machine) VALUES (?1, ?2)",
                    params![revision, machine.0],
                )?),
            }
        }
        Ok(())
    }
}

fn ssh(db: &Db, revision: i64, ssh: &SshOptions) -> DbResult<()> {
    let key = match &ssh.auth {
        SshAuth::Key { path, .. } => Some(path.as_str()),
        _ => None,
    };
    db.execute(
        "INSERT INTO target_ssh (revision, user, port, auth, key_path, forward_agent) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            revision,
            ssh.user.as_ref().map(SshUser::as_str),
            ssh.port.map(std::num::NonZeroU16::get),
            ssh.auth.kind(),
            key,
            ssh.forward_agent,
        ],
    )?;
    for (key, value) in &ssh.options {
        db.execute(
            "INSERT INTO target_ssh_option (revision, key, value) VALUES (?1, ?2, ?3)",
            params![revision, key.as_str(), value.as_str()],
        )?;
    }
    Ok(())
}

fn winrm(db: &Db, revision: i64, winrm: &WinrmOptions) -> DbResult<()> {
    let (ca, fingerprint) = match &winrm.tls {
        Tls::Ca(path) => (Some(path.as_str()), None),
        Tls::Fingerprint(fingerprint) => (None, Some(fingerprint.as_bytes().to_vec())),
        Tls::System | Tls::Insecure | Tls::Off => (None, None),
    };
    db.execute(
        "INSERT INTO target_winrm (revision, user, auth, kdc, tls, ca_path, fingerprint, port) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            revision,
            winrm.auth.user(),
            winrm.auth.kind(),
            winrm.auth.kdc().map(ToString::to_string),
            winrm.tls.kind(),
            ca,
            fingerprint,
            winrm.port.map(std::num::NonZeroU16::get),
        ],
    )
    .map(drop)
}

/// Journal the password a revision reads: a credential its definition gives, as given,
/// and of the configuration's only that the revision reads it.
fn password(db: &Db, revision: i64, password: &Password) -> DbResult<()> {
    let (kind, text, file, argv) = match password.given().map(Credential::parts) {
        Some((kind, text, file, argv)) => (Some(kind), text, file, argv),
        None => (None, None, None, &[][..]),
    };
    db.execute(
        "INSERT INTO target_password (revision, source, text, file) VALUES (?1, ?2, ?3, ?4)",
        params![revision, kind, text, file.map(TargetPath::as_str)],
    )?;
    for (position, value) in argv.iter().enumerate() {
        db.execute(
            "INSERT INTO target_password_argument (revision, position, value) VALUES (?1, ?2, ?3)",
            params![revision, position as i64, value],
        )?;
    }
    Ok(())
}

/// Apply `edited`, whose editions `table` keeps and whose applications `agent_{table}`
/// does: an entry with a definition records the name's next edition, first applied by
/// the entry, its `columns` given beside it; every entry names the latest edition.
fn edited<N: std::fmt::Debug + std::borrow::Borrow<str>, E>(
    db: &Db,
    table: &str,
    entry: u64,
    edited: &Edited<N, E>,
    columns: impl FnOnce(&E) -> Vec<(&'static str, Value)>,
) -> DbResult<()> {
    let name: &str = edited.name.borrow();
    if let Some(definition) = &edited.definition {
        let (columns, values): (Vec<_>, Vec<_>) = columns(definition).into_iter().unzip();
        let columns: String = columns.iter().map(|column| format!(", {column}")).collect();
        let slots: String = (3..3 + values.len())
            .map(|slot| format!(", ?{slot}"))
            .collect();
        db.execute(
            format!(
                "INSERT INTO {table} (name, version, entry{columns}) \
                 SELECT ?1, coalesce(max(version), 0) + 1, ?2{slots} FROM {table} WHERE name = ?1"
            ),
            [params![name, entry], values].concat(),
        )?;
    }
    let inserted = db.execute(
        format!(
            "INSERT INTO agent_{table} (entry, {table}_name, {table}_version) \
             SELECT ?1, name, max(version) FROM {table} WHERE name = ?2 GROUP BY name"
        ),
        params![entry, name],
    )?;
    if inserted == 0 {
        return Err(rejected(format!(
            "{table} {:?} has no edition recorded in the session",
            edited.name
        )));
    }
    Ok(())
}

/// Apply a mode, its capabilities listed with a new edition.
fn mode(db: &Db, entry: u64, mode: &ModeSelection) -> DbResult<()> {
    edited(db, "mode", entry, mode, |definition| {
        let instructions = Sql::sql(definition.instructions.as_ref());
        vec![
            ("instructions", instructions),
            ("hint", Sql::sql(definition.hint.as_ref())),
        ]
    })?;
    for capability in (mode.definition.iter()).flat_map(|definition| definition.capabilities.iter())
    {
        codes::record_capability(db, capability)?;
        db.execute(
            "INSERT INTO mode_capability (mode_name, mode_version, capability) \
             SELECT name, version, ?2 FROM mode WHERE entry = ?1",
            params![entry, capability],
        )?;
    }
    Ok(())
}

/// Offer a delegation, its children listed with a new edition.
fn delegation(db: &Db, entry: u64, delegation: &DelegationSelection) -> DbResult<()> {
    edited(db, "delegation", entry, delegation, |_| Vec::new())?;
    for (position, (model, hint)) in delegation
        .definition
        .iter()
        .flat_map(Delegates::iter)
        .enumerate()
    {
        let model = self::model(db, model)?;
        db.execute(
            "INSERT INTO delegation_child (delegation_name, delegation_version, position, \
             model, hint) SELECT name, version, ?2, ?3, ?4 FROM delegation WHERE entry = ?1",
            params![entry, position, model, hint],
        )?;
    }
    Ok(())
}

/// The row of `model`, inserted unless an entry recorded it before.
fn model(db: &Db, model: &ModelRef) -> DbResult<i64> {
    let named = || params![&model.provider, &model.model];
    db.execute(
        "INSERT INTO model (provider, name) VALUES (?1, ?2) ON CONFLICT (provider, name) DO NOTHING",
        named(),
    )?;
    let row = db.query_row(
        "SELECT id FROM model WHERE provider = ?1 AND name = ?2",
        named(),
        |row| Ok(row.get::<i64>(0)?),
    )?;
    row.ok_or_else(|| corrupt("model row is missing"))
}

fn capabilities(db: &Db, entry: u64, capabilities: &CapabilitySet) -> DbResult<()> {
    for capability in capabilities.iter() {
        codes::record_capability(db, capability)?;
        db.execute(
            "INSERT INTO agent_capability (entry, capability) VALUES (?1, ?2)",
            params![entry, capability],
        )?;
    }
    Ok(())
}

/// The row of `snapshot`, inserted unless an entry recorded it before.
fn profile(db: &Db, snapshot: &ProfileSnapshot) -> DbResult<i64> {
    let digest = digest(snapshot)?;
    if let Some(profile) = known(db, "model_profile", digest.clone())? {
        return Ok(profile);
    }
    let model = self::model(db, &snapshot.name)?;
    let profile = &snapshot.profile;
    db.insert(
        "INSERT INTO model_profile (model, served, reasoning, max_context, max_output, \
         supports_images, state_mode, digest) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            model,
            &profile.model,
            profile.reasoning,
            profile.max_context.get(),
            profile.max_output.get(),
            profile.supports_images,
            profile.state_mode,
            digest,
        ],
    )
}

/// A tool definition by its allocation, which it keeps: the surface that generated it
/// shares it with every context it opens.
pub(super) struct Shared(std::sync::Arc<ToolDefinition>);

impl PartialEq for Shared {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Shared {}

impl std::hash::Hash for Shared {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::sync::Arc::as_ptr(&self.0).hash(state);
    }
}

impl Encoder {
    fn context(&mut self, db: &Db, seq: u64, context: &ModelContext) -> DbResult<()> {
        self::context(db, seq, context)?;
        for (position, tool) in context.tools.iter().enumerate() {
            let shared = Shared(tool.clone());
            let tool = match self.tools.get(&shared) {
                Some(tool) => *tool,
                None => {
                    let id = self::tool(db, tool)?;
                    *self.tools.entry(shared).or_insert(id)
                }
            };
            db.execute(
                "INSERT INTO model_context_tool (context, position, tool) VALUES (?1, ?2, ?3)",
                params![seq, position, tool],
            )?;
        }
        Ok(())
    }
}

/// The row of `tool`, inserted unless a context recorded it before.
fn tool(db: &Db, tool: &ToolDefinition) -> DbResult<i64> {
    let digest = digest(tool)?;
    let known = db.query_row(
        "SELECT id FROM tool_definition WHERE digest = ?1",
        params![digest.clone()],
        |row| Ok(row.get::<i64>(0)?),
    )?;
    // Most contexts repeat known tools: only a new one's schema is serialized.
    match known {
        Some(tool) => Ok(tool),
        None => db.insert(
            "INSERT INTO tool_definition (name, description, input_schema, digest) \
             VALUES (?1, ?2, ?3, ?4)",
            params![
                &tool.name,
                &tool.description,
                json(&tool.input_schema)?,
                digest
            ],
        ),
    }
}

/// `context`'s own rows, but for its tools.
fn context(db: &Db, seq: u64, context: &ModelContext) -> DbResult<()> {
    let profile = profile(db, &context.profile)?;
    let prompt_digest = digest(&context.system)?;
    let inserted = db.execute(
        "INSERT INTO system_prompt (digest) VALUES (?1) ON CONFLICT (digest) DO NOTHING",
        params![prompt_digest.clone()],
    )? == 1;
    let prompt = by_digest(db, "system_prompt", prompt_digest)?;
    if inserted {
        for (position, segment) in context.system.iter().enumerate() {
            db.execute(
                "INSERT INTO system_segment (prompt, position, text, cache) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![prompt, position, &segment.text, segment.cache],
            )?;
        }
    }
    let (schema_name, schema) = match &context.response_schema {
        Some(schema) => (Some(schema.name().to_owned()), Some(json(schema.schema())?)),
        None => (None, None),
    };
    db.execute(
        "INSERT INTO model_context (entry, purpose, profile, system_prompt, \
         response_schema_name, response_schema) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![seq, context.purpose, profile, prompt, schema_name, schema],
    )
    .map(drop)
}

pub(super) fn profiles(db: &Db) -> DbResult<HashMap<i64, ProfileSnapshot>> {
    profiles_for(db, &Scope::All, message::Owner::Column("p.id"))
}

pub(super) fn profiles_for(
    db: &Db,
    scope: &Scope<String>,
    selected: message::Owner,
) -> DbResult<HashMap<i64, ProfileSnapshot>> {
    let limit =
        |tokens: u64| std::num::NonZeroU64::new(tokens).ok_or_else(|| corrupt("zero model limit"));
    keyed(
        db,
        scope.query(
            "SELECT p.id, m.provider, m.name, p.served, p.reasoning, p.max_context, \
             p.max_output, p.supports_images, p.state_mode \
             FROM model_profile p JOIN model m ON m.id = p.model {scope}",
            selected,
        ),
        |row| {
            Ok(ProfileSnapshot {
                name: model_ref(&row.get::<String>(1)?, &row.get::<String>(2)?)?,
                profile: ModelProfile {
                    model: parsed(row.get(3)?)?,
                    reasoning: optional_enum_column(row, 4)?,
                    max_context: limit(row.get(5)?)?,
                    max_output: limit(row.get(6)?)?,
                    supports_images: row.get(7)?,
                    state_mode: enum_column(row, 8)?,
                },
            })
        },
    )
}

/// The target revisions each entry in scope pins, in the order it pinned them.
pub(super) fn pins(events: &Events) -> DbResult<HashMap<i64, Revisions>> {
    let pins = events.scoped(
        "SELECT r.entry, t.name, r.revision FROM target_revision r \
         JOIN target t ON t.id = r.target {scope} ORDER BY r.entry, r.id",
        "r.entry",
    );
    grouped(events.db, pins, |row| {
        Ok((parsed(row.get(1)?)?, u64_of(row.get(2)?)))
    })
}

/// Each target's latest definition. A target's revisions count up as they are
/// journaled, so its newest row is its latest.
pub(in crate::session) fn definitions(db: &Db) -> DbResult<Vec<TargetDefinition>> {
    let options = grouped(
        db,
        "SELECT revision, key, value FROM target_ssh_option \
         WHERE revision IN (SELECT max(id) FROM target_revision GROUP BY target) \
         ORDER BY revision, key",
        |row| {
            let (key, value) = (row.get::<String>(1)?.parse(), row.get::<String>(2)?.parse());
            key.ok()
                .zip(value.ok())
                .ok_or_else(|| corrupt("SSH option is invalid"))
        },
    )?;
    let arguments = grouped(
        db,
        "SELECT revision, value FROM target_password_argument \
         WHERE revision IN (SELECT max(id) FROM target_revision GROUP BY target) \
         ORDER BY revision, position",
        |row| Ok(row.get::<String>(1)?),
    )?;
    let passwords = keyed(
        db,
        "SELECT revision, source, text, file FROM target_password \
         WHERE revision IN (SELECT max(id) FROM target_revision GROUP BY target)",
        |row| {
            let Some(kind) = optional_enum_column(row, 1)? else {
                return Ok(Password::Configured);
            };
            let file = row.get::<Option<String>>(3)?.map(TargetPath::from);
            let argv = (arguments.get(&row.get::<i64>(0)?).cloned()).unwrap_or_default();
            (Credential::from_parts(kind, row.get(2)?, file, argv).map(Password::Given))
                .ok_or_else(|| corrupt("target password is inconsistent"))
        },
    )?;
    let port = |row: &Row, index| -> DbResult<_> {
        let port = row.get::<Option<u32>>(index)?;
        Ok(port
            .and_then(|port| u16::try_from(port).ok())
            .and_then(std::num::NonZeroU16::new))
    };
    let mut ssh = keyed(
        db,
        "SELECT revision, user, port, auth, key_path, forward_agent FROM target_ssh \
         WHERE revision IN (SELECT max(id) FROM target_revision GROUP BY target)",
        |row| {
            let revision = row.get::<i64>(0)?;
            let password = passwords.get(&revision).cloned();
            let key = row.get::<Option<String>>(4)?;
            let auth = match (enum_column(row, 3)?, key, password) {
                (SshAuthKind::Agent, None, None) => SshAuth::Agent,
                (SshAuthKind::Key, Some(key), password) => SshAuth::Key {
                    path: key.into(),
                    password,
                },
                (SshAuthKind::Password, None, Some(password)) => SshAuth::Password { password },
                _ => return Err(corrupt("target authentication is inconsistent")),
            };
            Ok(SshOptions {
                user: (row.get::<Option<String>>(1)?)
                    .map(|user| user.parse().map_err(|_| corrupt("SSH user is invalid")))
                    .transpose()?,
                port: port(row, 2)?,
                auth,
                forward_agent: row.get(5)?,
                options: (options.get(&revision).into_iter().flatten().cloned()).collect(),
            })
        },
    )?;
    let mut winrm = keyed(
        db,
        "SELECT revision, user, auth, kdc, tls, ca_path, fingerprint, port FROM target_winrm \
         WHERE revision IN (SELECT max(id) FROM target_revision GROUP BY target)",
        |row| {
            let inconsistent = || corrupt("target authentication is inconsistent");
            let password =
                (passwords.get(&row.get::<i64>(0)?).cloned()).ok_or_else(inconsistent)?;
            let user = row.get::<String>(1)?;
            let kdc = parsed_at(row, 3)?;
            let auth = match (enum_column(row, 2)?, kdc) {
                (AuthKind::Kerberos, kdc) => Auth::Kerberos {
                    principal: parsed(user)?,
                    password,
                    kdc,
                },
                (AuthKind::Negotiate, None) => Auth::Negotiate { user, password },
                (AuthKind::Basic, None) => Auth::Basic { user, password },
                _ => return Err(inconsistent()),
            };
            let (ca, fingerprint) = (row.get::<Option<String>>(5)?, row.get(6)?);
            let tls = match (enum_column(row, 4)?, ca, fingerprint) {
                (TlsKind::System, None, None) => Tls::System,
                (TlsKind::Insecure, None, None) => Tls::Insecure,
                (TlsKind::Off, None, None) => Tls::Off,
                (TlsKind::Ca, Some(path), None) => Tls::Ca(path.into()),
                (TlsKind::Fingerprint, None, Some(fingerprint)) => {
                    Tls::Fingerprint(Fingerprint::from_bytes(bytes(fingerprint)?))
                }
                _ => return Err(corrupt("target TLS is inconsistent")),
            };
            let port = port(row, 7)?;
            Ok(WinrmOptions { auth, tls, port })
        },
    )?;
    let mut daemon = keyed(
        db,
        "SELECT revision, machine FROM target_daemon \
         WHERE revision IN (SELECT max(id) FROM target_revision GROUP BY target)",
        |row| Ok(MachineId(row.get(1)?)),
    )?;
    let latest = "SELECT r.id, t.name, r.revision, r.source, r.host, r.workspace, v.name, \
         o.name, r.os, r.transport, r.origin_machine \
         FROM target_revision r JOIN target t ON t.id = r.target \
         LEFT JOIN target v ON v.id = r.via LEFT JOIN target o ON o.id = r.origin \
         WHERE r.id IN (SELECT max(id) FROM target_revision GROUP BY target)";
    db.query(latest, Vec::new(), |row| {
        let revision = row.get::<i64>(0)?;
        let (ssh, winrm) = (ssh.remove(&revision), winrm.remove(&revision));
        let (machine, host) = (daemon.remove(&revision), row.get::<Option<String>>(4)?);
        let remote = |connection| -> DbResult<_> {
            let origin = match (parsed_at(row, 7)?, row.get::<Option<i64>>(10)?) {
                (Some(name), Some(id)) => Origin::Machine {
                    name,
                    id: MachineId(id),
                },
                (Some(name), None) => Origin::Target(name),
                (None, None) => Origin::Root,
                (None, Some(_)) => return Err(corrupt("a machine origin has no name")),
            };
            let host = host.ok_or_else(|| corrupt("a remote target has no host"))?;
            let via = parsed_at(row, 6)?;
            let remote = Remote {
                host,
                connection,
                via,
                origin,
            };
            Ok(Endpoint::Remote(Box::new(remote)))
        };
        let endpoint = match (enum_column(row, 9)?, ssh, winrm, machine) {
            (TargetType::Ssh, Some(ssh), None, None) => remote(Connection::Ssh(ssh))?,
            (TargetType::Winrm, None, Some(winrm), None) => remote(Connection::Winrm(winrm))?,
            (TargetType::Daemon, None, None, Some(machine)) => Endpoint::Daemon(machine),
            _ => return Err(corrupt("target settings are not its transport's")),
        };
        Ok(TargetDefinition {
            name: parsed(row.get(1)?)?,
            os: enum_column(row, 8)?,
            workspace: row.get::<String>(5)?.into(),
            endpoint,
            source: enum_column(row, 3)?,
            revision: row.get(2)?,
        })
    })
}

/// Agent starts, mode and model changes, the delegations they offer, and model contexts.
pub(super) fn events(
    events: &mut Events,
    [starts, modes, models, contexts]: [bool; 4],
) -> DbResult<()> {
    let db = events.db;
    let selects = starts || models;
    let profiles = if selects || contexts {
        let selected = message::Owner::Related(
            "WHERE p.id IN (SELECT profile FROM agent_start WHERE entry {keys} \
              UNION ALL SELECT profile FROM model_selection WHERE entry {keys} \
              UNION ALL SELECT profile FROM model_context WHERE entry {keys})",
        );
        profiles_for(db, &events.scope, selected)?
    } else {
        HashMap::new()
    };
    let profile = |id: i64| {
        profiles
            .get(&id)
            .cloned()
            .ok_or_else(|| corrupt("model profile is missing"))
    };
    let mut offers = if selects {
        offers(events)?
    } else {
        HashMap::new()
    };
    if starts || modes {
        let mut capabilities = grouped(
            db,
            events.scoped(
                "SELECT entry, capability FROM agent_capability {scope}",
                "entry",
            ),
            |row| parsed(row.get(1)?),
        )?;
        // Mode editions by the entry that recorded them.
        let mut mode_capabilities = grouped(
            db,
            events.scoped(
                "SELECT m.entry, c.capability FROM mode_capability c \
                 JOIN mode m ON m.name = c.mode_name AND m.version = c.mode_version {scope}",
                "m.entry",
            ),
            |row| parsed(row.get(1)?),
        )?;
        let editions = events.scoped(
            "SELECT entry, instructions, hint FROM mode {scope}",
            "entry",
        );
        let mut editions = keyed(db, editions, |row| {
            let capabilities = take(&mut mode_capabilities, row.get(0)?);
            Ok(Edition {
                capabilities: capabilities
                    .into_iter()
                    .collect::<CapabilitySet>()
                    .try_into()
                    .map_err(|error: InteractiveListed| corrupt(error.to_string()))?,
                instructions: parsed_at(row, 1)?,
                hint: parsed_at(row, 2)?,
            })
        })?;
        let modes = events.scoped("SELECT entry, mode_name FROM agent_mode {scope}", "entry");
        let mut modes = keyed(db, modes, |row| {
            Ok(ModeSelection {
                name: parsed(row.get(1)?)?,
                definition: editions.remove(&row.get(0)?),
            })
        })?;
        if starts {
            events.load(
                "SELECT s.entry, a.owner_job, a.available_depth, t.name, s.location_workspace, \
                 s.profile FROM agent_start s \
                 JOIN entry e ON e.seq = s.entry JOIN agent a ON a.id = e.agent \
                 JOIN target t ON t.id = s.location_target {scope}",
                "s.entry",
                |row| {
                    let entry = row.get(0)?;
                    Ok(SessionEvent::AgentStarted {
                        owner_job: job_at(row, 1)?,
                        profile: profile(row.get(5)?)?,
                        available_depth: row.get(2)?,
                        mode: modes.remove(&entry),
                        delegation: offers.remove(&entry),
                        capabilities: take(&mut capabilities, entry).into_iter().collect(),
                        location: location(row.get(3)?, row.get(4)?)?,
                    })
                },
            )?;
        }
        // Every other entry that applied a mode changed it.
        for (entry, mode) in modes {
            let capabilities = take(&mut capabilities, entry).into_iter().collect();
            events.insert(entry, SessionEvent::ModeChanged { mode, capabilities })?;
        }
        if !editions.is_empty() || !capabilities.is_empty() {
            return Err(corrupt("mode rows belong to an entry that applied no mode"));
        }
    }
    if models {
        let selections = "SELECT entry, profile FROM model_selection {scope}";
        events.load(selections, "entry", |row| {
            Ok(SessionEvent::ModelChanged {
                profile: profile(row.get(1)?)?,
                delegation: offers.remove(&row.get(0)?),
            })
        })?;
    }
    if !offers.is_empty() {
        return Err(corrupt(
            "delegation rows belong to an entry that offered no delegation",
        ));
    }
    if !contexts {
        return Ok(());
    }
    let prompts = grouped(
        db,
        events.scoped(
            "SELECT prompt, text, cache FROM system_segment \
             WHERE prompt IN (SELECT c.system_prompt FROM model_context c {scope}) \
             ORDER BY prompt, position",
            "c.entry",
        ),
        |row| {
            Ok(SystemSegment {
                text: row.get(1)?,
                cache: row.get(2)?,
            })
        },
    )?;
    // Each definition is decoded once, and shared by the contexts this decode reads.
    let mut decoded = HashMap::new();
    let mut tools = grouped(
        db,
        events.scoped(
            "SELECT t.context, t.tool, d.name, d.description, d.input_schema \
             FROM model_context_tool t JOIN tool_definition d ON d.id = t.tool \
             WHERE t.context IN (SELECT c.entry FROM model_context c {scope}) \
             ORDER BY t.context, t.position",
            "c.entry",
        ),
        |row| {
            let id = row.get::<i64>(1)?;
            if let Some(tool) = decoded.get(&id) {
                return Ok(std::sync::Arc::clone(tool));
            }
            let tool = std::sync::Arc::new(ToolDefinition {
                name: row.get(2)?,
                description: row.get(3)?,
                input_schema: parse_json(&row.get::<String>(4)?)?,
            });
            decoded.insert(id, tool.clone());
            Ok(tool)
        },
    )?;
    events.load(
        "SELECT c.entry, c.purpose, c.profile, c.system_prompt, c.response_schema_name, \
         c.response_schema FROM model_context c {scope}",
        "c.entry",
        |row| {
            let response_schema =
                match (row.get::<Option<String>>(4)?, row.get::<Option<String>>(5)?) {
                    (Some(name), Some(schema)) => Some(
                        ResponseSchema::new(name, parse_json(&schema)?)
                            .map_err(|error| corrupt(error.to_string()))?,
                    ),
                    _ => None,
                };
            Ok(SessionEvent::ModelContext {
                context: ModelContext {
                    purpose: enum_column(row, 1)?,
                    profile: profile(row.get(2)?)?,
                    system: (prompts.get(&row.get::<i64>(3)?).cloned()).unwrap_or_default(),
                    tools: take(&mut tools, row.get(0)?),
                    response_schema,
                },
            })
        },
    )
}

fn offers(events: &Events) -> DbResult<HashMap<i64, DelegationSelection>> {
    let db = events.db;
    // Delegation editions by the entry that recorded them; an edition may offer none.
    let mut children = grouped(
        db,
        events.scoped(
            "SELECT d.entry, m.provider, m.name, c.hint FROM delegation_child c \
             JOIN delegation d ON d.name = c.delegation_name AND d.version = c.delegation_version \
             JOIN model m ON m.id = c.model {scope} ORDER BY d.entry, c.position",
            "d.entry",
        ),
        |row| {
            let model = model_ref(&row.get::<String>(1)?, &row.get::<String>(2)?)?;
            Ok((model, parsed(row.get(3)?)?))
        },
    )?;
    let delegations = events.scoped("SELECT entry FROM delegation {scope}", "entry");
    let mut delegations: HashMap<_, Delegates> = keyed(db, delegations, |row| {
        Ok(take(&mut children, row.get(0)?).into_iter().collect())
    })?;
    let offers = "SELECT entry, delegation_name FROM agent_delegation {scope}";
    let offers = keyed(db, events.scoped(offers, "entry"), |row| {
        Ok(Edited {
            name: parsed(row.get(1)?)?,
            definition: delegations.remove(&row.get(0)?),
        })
    })?;
    if !delegations.is_empty() || !children.is_empty() {
        return Err(corrupt(
            "delegation rows belong to an entry that offered no delegation",
        ));
    }
    Ok(offers)
}
