//! Decompose session events into normalized rows inside the caller's transaction.
//! Each schema section's module writes the rows of its own events.
use std::collections::HashMap;
use std::sync::{Arc, Weak};

use serde::Serialize;

use super::{Db, DbResult, corrupt, params, rejected};
use crate::session::{Schema, todo::StateTodos};
use crate::target::TargetDefinition;
use skyhook_config::target::TargetRef;
use skyhook_display::identity::AgentId;
use skyhook_display::session::{EventRecord, RecordSeq, SessionEvent};

pub(super) fn json(value: &impl Serialize) -> DbResult<String> {
    serde_json::to_string(value).map_err(|error| corrupt(error.to_string()))
}

/// The entry an event's rows belong to.
#[derive(Clone, Copy)]
pub(super) struct Entry {
    pub seq: u64,
    pub agent: i64,
    pub todos: Option<RecordSeq>,
}

/// A shared definition by its allocation. Holding it keeps the key valid.
pub(super) struct Shared<T>(pub(super) Arc<T>);

impl<T> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T> Eq for Shared<T> {}

impl<T> std::hash::Hash for Shared<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

/// Encodes records into one open transaction. Surrogate-key caches are only
/// valid for committed rows; the writer resets them after a rollback.
#[derive(Default)]
pub(in crate::session) struct Encoder {
    agents: HashMap<Vec<u32>, i64>,
    targets: HashMap<TargetRef, i64>,
    /// Tool definitions by the allocation contexts share them in.
    pub(super) tools: HashMap<Shared<skyhook_display::tool::ToolDefinition>, i64>,
    /// A weak reference keeps the address unique without keeping a call's schema alive.
    pub(super) schemas: HashMap<usize, (Weak<serde_json::Value>, skyhook_media::BlobDigest)>,
    /// Each agent's next entry ordinal, seeded from the journal on its first entry.
    ordinals: HashMap<i64, i64>,
}

impl Encoder {
    pub(in crate::session) fn reset(&mut self) {
        self.agents.clear();
        self.targets.clear();
        self.tools.clear();
        self.schemas.clear();
        self.ordinals.clear();
    }

    /// Start all agents first, since every entry references its agent. Consume
    /// the transaction's target definitions once, in the order their pins occur.
    pub(in crate::session) fn records(
        &mut self,
        db: &Db,
        records: &[Arc<EventRecord>],
        defined: &[TargetDefinition],
        state_todos: Option<StateTodos>,
        schema: &Schema,
    ) -> DbResult<()> {
        for record in records {
            if let SessionEvent::SessionStarted { host, blocked, .. } = &record.event {
                db.execute(
                    "INSERT INTO session (singleton, public_id, host, extension) \
                     VALUES (1, ?1, ?2, ?3)",
                    params![
                        record.agent.session().to_bytes().to_vec(),
                        host.as_str(),
                        schema.extension()
                    ],
                )?;
                for capability in blocked.iter() {
                    super::codes::record_capability(db, capability)?;
                    db.execute(
                        "INSERT INTO session_blocked (capability) VALUES (?1)",
                        params![capability],
                    )?;
                }
            }
            self.start_agent(db, record)?;
        }
        let mut targets = defined.iter();
        for record in records {
            self.record(db, record, &mut targets, state_todos)?;
        }
        if targets.next().is_some() {
            return Err(rejected("unreferenced target definition"));
        }
        Ok(())
    }

    fn record(
        &mut self,
        db: &Db,
        record: &EventRecord,
        defined: &mut std::slice::Iter<'_, TargetDefinition>,
        state_todos: Option<StateTodos>,
    ) -> DbResult<()> {
        let kind = record.event.kind();
        let entry = Entry {
            seq: record.sequence.get(),
            agent: self.agent(db, &record.agent)?,
            todos: state_todos
                .filter(|state| state.entry == record.sequence)
                .map(|state| state.edition),
        };
        let ordinal = self.ordinal(db, entry.agent)?;
        db.execute(
            "INSERT INTO entry (seq, agent, agent_ordinal, created_millis, kind) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                entry.seq,
                entry.agent,
                ordinal,
                record.timestamp_millis,
                kind
            ],
        )
        .and_then(|_| self.subtype(db, entry, &record.event))
        .and_then(|_| self.targets(db, entry.seq, record.event.pins(), defined))
        .map_err(|error| match error {
            super::DbError::Sql(error) => {
                rejected(format!("{kind} entry {}: {error}", record.sequence))
            }
            error => error,
        })
    }

    fn start_agent(&mut self, db: &Db, record: &EventRecord) -> DbResult<()> {
        if let SessionEvent::AgentStarted {
            owner_job,
            available_depth,
            ..
        } = &record.event
        {
            let parent = record
                .agent
                .parent()
                .map(|parent| self.agent(db, &parent))
                .transpose()?;
            let id = db.insert(
                "INSERT INTO agent (parent, child_index, owner_job, available_depth) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    parent,
                    record.agent.path().last().copied(),
                    owner_job.map(|job| job.get()),
                    *available_depth,
                ],
            )?;
            self.agents.insert(record.agent.path().to_vec(), id);
        }
        Ok(())
    }

    fn subtype(&mut self, db: &Db, entry: Entry, event: &SessionEvent) -> DbResult<()> {
        use SessionEvent as E;
        match event {
            E::AgentStarted { .. }
            | E::ModeChanged { .. }
            | E::ModelChanged { .. }
            | E::ModelContext { .. } => self.contract(db, entry, event),
            E::TitleSet { title, source } => db
                .execute(
                    "INSERT INTO title (entry, source, text) VALUES (?1, ?2, ?3)",
                    params![entry.seq, *source, title],
                )
                .map(drop),
            E::Status { message } => db
                .execute(
                    "INSERT INTO entry_text (entry, text) VALUES (?1, ?2)",
                    params![entry.seq, message],
                )
                .map(drop),
            E::TodosReplaced { items } => super::message::todos(db, entry.seq, items),
            E::MessageCommitted { message } => {
                let message = self.message_for(db, entry, message)?;
                db.execute(
                    "INSERT INTO message_commit (entry, message) VALUES (?1, ?2)",
                    params![entry.seq, message],
                )
                .map(drop)
            }
            E::ModelRequested { .. }
            | E::ModelAttemptStarted(_)
            | E::ModelFailed { .. }
            | E::ModelAttemptInterrupted(_)
            | E::ResponseCompleted { .. }
            | E::Usage { .. }
            | E::Compaction { .. }
            | E::CompactionFailed { .. }
            | E::AgentFailed { .. } => self.request(db, entry, event),
            E::JobCreated { .. }
            | E::JobStateChanged { .. }
            | E::JobFinished { .. }
            | E::JobClaimed { .. }
            | E::JobCancelRequested { .. }
            | E::JobReleased { .. }
            | E::JobMessageReleased { .. }
            | E::JobInjected { .. }
            | E::JobMessageDelivered { .. } => self.job(db, entry, event),
            E::FilesChanged { .. } | E::JobChanging { .. } => self.changes(db, entry, event),
            E::SessionStarted { .. }
            | E::TargetsUpserted { .. }
            | E::TitleCleared
            | E::AgentCompleted
            | E::AgentInterrupted => Ok(()),
        }
    }

    /// The ordinal `agent`'s next entry takes.
    fn ordinal(&mut self, db: &Db, agent: i64) -> DbResult<i64> {
        let next = match self.ordinals.entry(agent) {
            std::collections::hash_map::Entry::Occupied(next) => next.into_mut(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let seeded = super::pages::transcript_length(db, agent)?;
                slot.insert(i64::try_from(seeded).unwrap_or(i64::MAX))
            }
        };
        *next += 1;
        Ok(*next - 1)
    }

    pub(super) fn agent(&mut self, db: &Db, agent: &AgentId) -> DbResult<i64> {
        if let Some(id) = self.agents.get(agent.path()) {
            return Ok(*id);
        }
        // Admission refuses an entry naming an unstarted agent, so only an agent the
        // core started under an unstarted parent reaches this.
        let id = agent_row(db, agent)?
            .ok_or_else(|| rejected(format!("agent {agent} has not started")))?;
        self.agents.insert(agent.path().to_vec(), id);
        Ok(id)
    }

    pub(super) fn target(&mut self, db: &Db, target: &TargetRef) -> DbResult<i64> {
        if let Some(id) = self.targets.get(target) {
            return Ok(*id);
        }
        db.execute(
            "INSERT INTO target (name) VALUES (?1) ON CONFLICT (name) DO NOTHING",
            params![target],
        )?;
        let id = db
            .select_one::<i64>("SELECT id FROM target WHERE name = ?1", params![target])?
            .ok_or_else(|| corrupt("target row is missing"))?;
        self.targets.insert(target.clone(), id);
        Ok(id)
    }
}

/// `agent`'s journal row, once it has started; an extension's tables reference it.
pub fn agent_row(db: &Db, agent: &AgentId) -> DbResult<Option<i64>> {
    let mut id = db.select_one::<i64>("SELECT id FROM agent WHERE parent IS NULL", Vec::new())?;
    for segment in agent.path() {
        let Some(parent) = id else { break };
        id = db.select_one::<i64>(
            "SELECT id FROM agent WHERE parent = ?1 AND child_index = ?2",
            params![parent, *segment],
        )?;
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    // Encode -> decode round trip of every session event kind.
    use serde_json::json;

    use crate::{
        provider::codec::common::tests::envelope,
        session::{
            db::tests::{Fixture, result, user},
            tests::{child_started, profile},
        },
    };
    use skyhook_base::{job::JobId, process::ExitStatus};
    use skyhook_config::target::TargetRef;
    use skyhook_display::job::Outcome;
    use skyhook_display::{job::JobRole, tool::ToolDefinition};
    use skyhook_display::{
        job::{JobEnd, JobState, JobTransition, JobView},
        provider::protocol::{
            AssistantItem, Binding, HistoryLifetime, ReplayFormat, ResponseSchema, SystemSegment,
            ToolCall, Usage,
        },
        session::{
            AttemptRef, ChangeAuthor, ChangeKind, CompactionCheckpoint, CompactionFailure,
            CompactionFault, CompactionSummary, CompletedOutcome, FileChange, JobEvent, Message,
            ModelCallOrigin, ModelContext, ModelPurpose, RecordSeq, RuntimeState, SessionEvent,
            StateJob, StateJobKind, SummarySection, TitleSource, Truncation, UserPart,
        },
    };
    use skyhook_media::{AttachmentRef, ImageFormat, ImageRef, TextRef};
    use skyhook_tools::target::ExecutionLocation;

    #[test]
    fn every_event_kind_round_trips() {
        let mut fixture = Fixture::new();
        let root = fixture.start("/workspace");
        macro_rules! one {
            ($event:expr $(,)?) => {
                fixture.one(root.clone(), $event)
            };
        }
        let image = fixture.blob(&crate::tests::png_bytes(b"image"));
        let notes = fixture.blob(b"notes");
        let png = ImageRef {
            file: Some("image.png".into()),
            format: ImageFormat::Png,
            blob: image,
        };
        let mut profile = profile();
        profile.profile.reasoning = Some(skyhook_display::provider::model::Effort::High);
        let agent_context = ModelContext {
            purpose: ModelPurpose::Agent,
            profile: profile.clone(),
            system: vec![SystemSegment {
                text: "system".into(),
                cache: true,
            }],
            tools: vec![std::sync::Arc::new(ToolDefinition {
                name: "read".into(),
                description: "read a file".into(),
                input_schema: json!({"type": "object"}),
            })],
            response_schema: None,
        };
        let context = one!(SessionEvent::ModelContext {
            context: agent_context.clone(),
        });
        // A mode that grants nothing still records the change. An entry with a
        // definition records its name's next edition; one without names the latest.
        let edition = |instructions: Option<&str>| skyhook_display::config::mode::Edition {
            capabilities: instructions
                .map(|_| skyhook_display::tool::policy::Capability::Read)
                .into_iter()
                .collect::<skyhook_display::tool::policy::CapabilitySet>()
                .try_into()
                .unwrap(),
            instructions: instructions.map(|text| text.parse().unwrap()),
            hint: instructions.map(|_| "Read-only.".parse().unwrap()),
        };
        let editions = [
            ("look", edition(Some("Only look."))),
            ("none", edition(None)),
            ("look", edition(Some("Look closer."))),
        ];
        for (mode, definition) in editions {
            let capabilities: skyhook_display::tool::policy::CapabilitySet =
                definition.capabilities.clone().into();
            for definition in [Some(definition), None] {
                one!(SessionEvent::ModeChanged {
                    mode: skyhook_display::session::ModeSelection {
                        name: mode.parse().unwrap(),
                        definition,
                    },
                    capabilities: capabilities.clone(),
                });
            }
        }
        // So does a delegation a model change offers, an edition that offers no model
        // among them; one offering none decodes with none.
        let offered: [skyhook_display::config::delegation::Delegates; 2] = [
            [(profile.name.clone(), "Deep".parse().unwrap())]
                .into_iter()
                .collect(),
            Default::default(),
        ];
        for definition in offered {
            for definition in [Some(definition), None] {
                one!(SessionEvent::ModelChanged {
                    profile: profile.clone(),
                    delegation: Some(skyhook_display::session::DelegationSelection {
                        name: "pair".parse().unwrap(),
                        definition,
                    }),
                });
            }
        }
        one!(SessionEvent::ModelChanged {
            profile: profile.clone(),
            delegation: None,
        });
        let prompt = one!(SessionEvent::MessageCommitted {
            message: Message::User(vec![
                UserPart::SentBeforeReply,
                UserPart::Text {
                    text: "look".into(),
                },
                UserPart::Attachment {
                    attachment: AttachmentRef::Image(png.clone()),
                },
                UserPart::Attachment {
                    attachment: AttachmentRef::Text(TextRef {
                        file: None,
                        blob: notes,
                    }),
                },
                UserPart::ParentInput {
                    text: "parent".into(),
                },
            ]),
        });
        let request = one!(SessionEvent::ModelRequested {
            context,
            checkpoint: None,
            through: Some(prompt.message()),
            from: None,
            tail: vec![user("tail")],
            history_lifetime: HistoryLifetime::Detached,
        });
        let attempt = |attempt| AttemptRef {
            request: request.request(),
            attempt,
        };
        one!(SessionEvent::ModelAttemptStarted(attempt(1)));
        one!(SessionEvent::ModelFailed {
            attempt: attempt(1),
            failure: skyhook_display::session::AttemptFailure::Retrying {
                message: "lost".into(),
                kind: skyhook_display::provider::ProviderErrorKind::Transport,
                delay: std::time::Duration::from_secs(1).into(),
            },
        });
        // An attempt ends once.
        fixture.reject(
            root.clone(),
            SessionEvent::ModelAttemptInterrupted(attempt(1)),
        );
        one!(SessionEvent::ModelAttemptStarted(attempt(2)));
        let payload = json!({"encrypted": "opaque"});
        let replay = envelope(
            ReplayFormat::Responses,
            "model",
            payload,
            Binding::Conversation,
        );
        let assistant = one!(SessionEvent::MessageCommitted {
            message: Message::Assistant(vec![
                AssistantItem::reasoning("reason", 0, "thinking", Some(replay)),
                AssistantItem::text("answer", 1, "text"),
                AssistantItem::tool_call(
                    "call-a",
                    2,
                    ToolCall::new("a", "read", json!({"path": "a"})).unwrap(),
                ),
                AssistantItem::tool_call(
                    "call-b",
                    3,
                    ToolCall::new("b", "read", json!({"path": "b"})).unwrap(),
                ),
            ]),
        });
        one!(SessionEvent::Usage {
            request: request.request(),
            usage: Usage::prompted(10, 2, 1, 3),
        });
        let span = |item: &str| skyhook_display::provider::protocol::ReasoningSpan {
            item: item.parse().unwrap(),
            began: 1_700_000_000_000,
            ended: 1_700_000_014_000,
        };
        let completed = |item| SessionEvent::ResponseCompleted {
            attempt: attempt(2),
            message: assistant.message(),
            outcome: CompletedOutcome::Cut(Truncation::MaxTokens),
            reasoning: vec![span(item)],
        };
        // A span times a reasoning item of the response's own message.
        fixture.reject(root.clone(), completed("answer"));
        one!(completed("reason"));
        let move_span = |item: &str| {
            let sql = "UPDATE reasoning_span SET item = \
                       (SELECT id FROM assistant_item WHERE provider_id = ?1)";
            fixture.db.execute(sql, crate::db::params![item]).unwrap();
        };
        // A span read back from another kind of item is corrupt.
        move_span("answer");
        assert!(matches!(
            fixture.decode(),
            Err(crate::db::DbError::Corrupt(_))
        ));
        move_span("reason");
        let job = JobId::new(1).unwrap();
        // Original and repaired model arguments, and a script's own arguments.
        let schema = std::sync::Arc::new(json!({"type": "object"}));
        let read = |id, parent, call: Option<&str>, arguments| {
            let spec = skyhook_display::job::JobSpec {
                parent,
                origin: call.map(|call| ModelCallOrigin {
                    message: assistant.message(),
                    call_id: call.into(),
                }),
                name: Some("reader".parse().unwrap()),
                arguments,
                output_schema: Some(schema.clone()),
                background: true,
                location: ExecutionLocation::named("build".parse().unwrap(), "/srv".into()),
                ..crate::tests::job_spec("read")
            };
            let job = JobId::new(id).unwrap();
            SessionEvent::job_created(job, std::sync::Arc::new(spec))
        };
        one!(read(1, None, Some("b"), json!({"path": "b"})));
        one!(read(3, None, Some("a"), json!({"path": "a/"})));
        one!(read(4, Some(job), None, json!({"path": "b"})));
        one!(SessionEvent::JobStateChanged {
            job,
            state: JobTransition::Running,
        });
        one!(result("b", "read", vec![png.clone()]));
        one!(result("a", "read", Vec::new()));
        one!(SessionEvent::JobFinished {
            job,
            state: JobEnd::Interrupted,
            diagnostic: None,
            images: vec![png.clone()],
            outcome: Some(Outcome::Exit(ExitStatus::Terminated(15))),
        });
        one!(SessionEvent::JobFinished {
            job,
            state: JobEnd::Cancelled,
            diagnostic: None,
            images: Vec::new(),
            outcome: Some(Outcome::Exit(ExitStatus::Exited(3))),
        });
        let change = |path: &str, kind| FileChange {
            path: path.into(),
            kind,
        };
        let changing = vec![
            change("/srv/a", ChangeKind::Written),
            change("/srv/b", ChangeKind::Removed),
        ];
        let launched = one!(SessionEvent::JobChanging {
            job,
            target: "build".parse().unwrap(),
            changes: changing.clone(),
        });
        // A job's change is of what its status row names it launched to change, which
        // the job fold, not run here, writes.
        let changed = SessionEvent::FilesChanged {
            by: ChangeAuthor::Job(job),
            target: "build".parse().unwrap(),
            changes: changing,
        };
        fixture.reject(root.clone(), changed.clone());
        let status = "INSERT INTO job_status (job, agent, root, state, terminal, invocation, \
            background, cancel_recorded, resident, changing) \
            SELECT id, agent, root, 'running', 0, 0, 0, 0, 0, ?2 FROM job WHERE id = ?1";
        let named = crate::db::params![job.get(), launched.get()];
        fixture.db.execute(status, named).unwrap();
        one!(changed);
        one!(SessionEvent::FilesChanged {
            by: ChangeAuthor::Host,
            target: TargetRef::Root,
            changes: vec![change("/workspace/report.md", ChangeKind::Written)],
        });
        one!(SessionEvent::FilesChanged {
            by: ChangeAuthor::Viewer,
            target: TargetRef::Root,
            changes: vec![change("/workspace/notes.md", ChangeKind::Written)],
        });
        // Every transport, authentication, trust and password form journals as given.
        let ssh = |ssh| json!({"host": "h", "transport": {"ssh": ssh}});
        let winrm = |winrm| json!({"host": "h", "transport": {"winrm": winrm}});
        let given = [
            ssh(json!({})),
            ssh(json!({"forward_agent": true, "password": "pw"})),
            ssh(json!({"key": "/k", "password": "literal"})),
            ssh(json!({"password": {"env": "PASSWORD"}})),
            ssh(json!({"password": {"command": "pass show build"}})),
            ssh(json!({"password": {"command": ["pass", "show", "build"]}})),
            ssh(json!({"key": "~/k", "password": {"file": "~/password"}})),
            winrm(json!({"user": "CORP\\u", "password": "pw", "auth": "negotiate", "tls": "off"})),
            winrm(
                json!({"user": "u", "password": {"env": "PW"}, "auth": "basic",
                "tls": {"ca": "~/ca.pem"}, "port": 15986}),
            ),
            winrm(
                json!({"user": "u@corp", "password": {"command": ["pass"]}, "auth": "kerberos",
                "kdc": "dc:750", "tls": {"fingerprint": "0a".repeat(32)}}),
            ),
            winrm(json!({"user": "u@corp", "password": "pw", "auth": "kerberos", "tls": "system"})),
            winrm(json!({"user": "u", "password": "pw", "tls": "insecure"})),
        ];
        // A configured target journals that it reads a password, not the password.
        let configured = [
            ssh(json!({"password": "pw"})),
            ssh(json!({"key": "/k", "password": "pw"})),
            winrm(json!({"user": "u", "password": "pw"})),
        ];
        use crate::target::Source;
        let definition = |name: String, config, source| {
            let config = serde_json::from_value(config).unwrap();
            skyhook_config::target::TargetConfig::check(&config, name, source).unwrap()
        };
        let given = (given.into_iter().enumerate()).map(|(index, config)| {
            let source = [Source::Session, Source::RootFile][index % 2];
            definition(format!("t{index}"), config, source)
        });
        let configured = (configured.into_iter().enumerate()).map(|(index, config)| {
            definition(
                format!("c{index}"),
                config,
                crate::target::tests::CONFIGURED,
            )
        });
        let configured = crate::target::ConfiguredTargets::of(configured.collect());
        let machine = crate::target::tests::daemon("lab", 7);
        let mut behind = crate::target::tests::definition("behind", ".", None);
        crate::target::tests::remote_mut(&mut behind).origin =
            skyhook_config::target::Origin::Machine {
                name: "former".parse().unwrap(),
                id: skyhook_base::machine::MachineId(7),
            };
        let mut targets: Vec<_> = (given.chain(configured.targets.into_values()))
            .chain([machine, behind])
            .collect();
        let pinned = SessionEvent::TargetsUpserted {
            targets: crate::target::pins(&targets),
        };
        fixture
            .commit_defining(vec![(root.clone(), pinned)], &targets, None)
            .unwrap();
        let mut defined = super::super::contract::definitions(&fixture.db).unwrap();
        defined.sort_by(|a, b| a.name.cmp(&b.name));
        targets.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(defined, targets);
        one!(SessionEvent::JobClaimed { job });
        one!(SessionEvent::JobCancelRequested { job });
        one!(SessionEvent::JobReleased { job });
        one!(SessionEvent::JobMessageReleased { job });
        one!(SessionEvent::JobInjected { job });
        one!(SessionEvent::JobMessageDelivered {
            job,
            source: assistant.message(),
            notification: Some(prompt.message()),
        });
        one!(SessionEvent::JobMessageDelivered {
            job,
            source: assistant.message(),
            notification: None,
        });
        one!(SessionEvent::TodosReplaced {
            items: vec![skyhook_display::session::TodoItem {
                text: "todo".parse().unwrap(),
                status: skyhook_display::session::TodoStatus::InProgress,
            }],
        });
        one!(SessionEvent::TodosReplaced { items: Vec::new() });
        // A compaction summary request and its checkpoint.
        let frontier = RecordSeq::new(fixture.records.len() as u64);
        let summary_context = one!(SessionEvent::ModelContext {
            context: ModelContext {
                purpose: ModelPurpose::Compaction,
                profile,
                tools: Vec::new(),
                response_schema: Some(
                    ResponseSchema::new("summary", json!({"type": "object"})).unwrap()
                ),
                ..agent_context
            },
        });
        let summary = one!(SessionEvent::ModelRequested {
            context: summary_context,
            checkpoint: None,
            through: Some(assistant.message()),
            from: None,
            tail: vec![user("summarize")],
            history_lifetime: HistoryLifetime::Detached,
        });
        let summary_attempt = AttemptRef {
            request: summary.request(),
            attempt: 1,
        };
        one!(SessionEvent::ModelAttemptStarted(summary_attempt));
        let reconciled = vec![skyhook_display::session::TodoItem {
            text: "kept".parse().unwrap(),
            status: skyhook_display::session::TodoStatus::Pending,
        }];
        // Entries keep their sections and order, an empty one and text after a NUL
        // included. A handed-over job takes its arguments from its call or, repaired,
        // from its own row.
        let handed = |id, path: &str| skyhook_display::session::Handover {
            view: JobView {
                id: Some(JobId::new(id).unwrap()),
                state: Some(JobState::Completed),
                result: Some(json!({"content": "kept"})),
                ..JobView::default()
            },
            arguments: json!({"path": path}),
        };
        let checkpoint = one!(SessionEvent::Compaction {
            checkpoint: CompactionCheckpoint {
                frontier,
                summary: CompactionSummary::from_fn(|section| match section {
                    SummarySection::Objective => vec!["summary".into()],
                    SummarySection::Findings => {
                        vec!["first\0finding".into(), String::new(), "third".into()]
                    }
                    _ => Vec::new(),
                }),
                handover: vec![handed(3, "a/"), handed(1, "b")],
                launched: vec![JobId::new(4).unwrap()],
                todos: reconciled.clone(),
                retained: vec![prompt.message()],
                attempt: summary_attempt,
                trigger: skyhook_display::session::CompactionTrigger::Occupancy(100),
            },
        });
        one!(SessionEvent::ModelRequested {
            context,
            checkpoint: Some(checkpoint),
            through: Some(prompt.message()),
            from: None,
            tail: Vec::new(),
            history_lifetime: HistoryLifetime::Extends,
        });
        for (failure, error) in [
            (
                CompactionFailure::BeforeRequest,
                CompactionFault::Checkpoint(skyhook_display::session::CheckpointError::StaleTodos),
            ),
            (
                CompactionFailure::Requested(summary.request()),
                CompactionFault::Truncated,
            ),
            (
                CompactionFailure::Attempted(summary_attempt),
                CompactionFault::Continuation("missing field".into()),
            ),
        ] {
            one!(SessionEvent::CompactionFailed { failure, error });
        }
        // A child agent with an owner job and its own events.
        let child = root.child(1);
        let owner = JobId::new(2).unwrap();
        let spec = skyhook_display::job::JobSpec {
            role: JobRole::Agent,
            arguments: json!({"prompt": "work"}),
            accepts_input: true,
            location: ExecutionLocation::root("/workspace".into()),
            ..crate::tests::job_spec("agent")
        };
        let spec = std::sync::Arc::new(spec);
        one!(SessionEvent::job_created(owner, spec));
        // Runtime content names journaled jobs, targets and message sources.
        let progress = skyhook_display::job::AgentProgress {
            turns: 2,
            tool_calls: 5,
        };
        let reader = StateJob {
            job,
            kind: StateJobKind::Tool {
                tool: "read".into(),
            },
            name: Some("reader".parse().unwrap()),
            state: JobState::Queued,
            target: Some(TargetRef::Root),
            age_seconds: 1,
        };
        let state = RuntimeState {
            time: "2026-09-23T08:15:30.250Z".parse().unwrap(),
            jobs: vec![
                StateJob {
                    job: owner,
                    kind: StateJobKind::Agent {
                        progress,
                        agents: 3,
                    },
                    name: None,
                    state: JobState::Running,
                    target: None,
                    age_seconds: 4,
                },
                reader,
            ],
            todos: reconciled,
            host: None,
        };
        let events = vec![
            JobEvent::Message(skyhook_display::job::AgentMessage {
                id: owner,
                name: Some("worker".parse().unwrap()),
                message: assistant.message(),
                text: "progress".into(),
            }),
            JobEvent::Job(Box::new(JobView {
                id: Some(job),
                state: Some(JobState::Failed),
                result: None,
                error: Some("denied".into()),
                meta: None,
                presentation: None,
            })),
            JobEvent::Job(Box::new(JobView {
                id: Some(owner),
                state: Some(JobState::Completed),
                result: Some(json!({"answer": 1})),
                error: None,
                meta: None,
                presentation: None,
            })),
            JobEvent::Edited {
                paths: vec!["/workspace/a".into(), "/workspace/b".into()],
            },
        ];
        let committed = SessionEvent::MessageCommitted {
            message: Message::State(state),
        };
        fixture.reject(root.clone(), committed.clone());
        let captured = super::StateTodos {
            entry: fixture.records.last().unwrap().sequence.next(),
            edition: checkpoint,
        };
        fixture
            .commit_defining(vec![(root.clone(), committed)], &[], Some(captured))
            .unwrap();
        one!(SessionEvent::MessageCommitted {
            message: Message::User(vec![UserPart::JobEvents { events }]),
        });
        let location = ExecutionLocation::root("/workspace".into());
        let failed = SessionEvent::AgentFailed {
            failure: skyhook_display::session::Failure::Refused("filtered".into()),
        };
        let started = child_started(Some(owner), location);
        let child_events = [started, failed].map(|event| (child.clone(), event));
        fixture.commit(child_events.into()).unwrap();
        for event in [
            SessionEvent::Status {
                message: "status".into(),
            },
            SessionEvent::TitleSet {
                title: "prompt".into(),
                source: TitleSource::Prompt,
            },
            SessionEvent::TitleSet {
                title: "user".into(),
                source: TitleSource::User,
            },
            SessionEvent::TitleSet {
                title: "generated".into(),
                source: TitleSource::Generated,
            },
            SessionEvent::TitleCleared,
            SessionEvent::AgentCompleted,
            SessionEvent::AgentInterrupted,
        ] {
            one!(event);
        }
        fixture.assert_round_trip();
        // Walk back across the same entries as the live viewer, including the
        // child's own ordinals. Only the saved replies shed replay and job calls.
        use skyhook_display::session::{ConversationRecord, Page, Presented};
        for agent in [&root, &child] {
            let mut live = fixture.records.iter().filter(|r| &r.agent == agent).rev();
            let mut page = Page::Last;
            loop {
                let saved = super::super::conversation(&fixture.db, agent, page, 5).unwrap();
                for record in saved.records.iter().rev() {
                    let update = ConversationRecord::project(live.next().unwrap());
                    assert_eq!(record.sequence(), update.sequence());
                    match (record.presented(), update.presented()) {
                        (Presented::Assistant(read), Presented::Assistant(sent)) => {
                            assert_eq!(read.answers(), sent.answers());
                            let mut items = sent.items.to_vec();
                            items.retain(|item| item.call().is_none());
                            items.iter_mut().for_each(AssistantItem::unbind);
                            assert_eq!(read.items, items);
                            assert_eq!(read.first(), items.first());
                        }
                        (read, sent) => assert_eq!(read, sent),
                    }
                }
                if saved.first == 0 {
                    break;
                }
                page = Page::Before(saved.first);
            }
            assert!(live.next().is_none());
        }
        // Per-message decode reads what the whole journal's decode does.
        let committed: Vec<_> = (fixture.records.iter())
            .filter(|record| record.agent == root)
            .filter_map(|record| match &record.event {
                SessionEvent::MessageCommitted { message } => {
                    Some((record.sequence.message(), message.clone()))
                }
                _ => None,
            })
            .collect();
        let commits: Vec<_> = committed.iter().map(|(commit, _)| *commit).collect();
        let by_commit = super::super::message::committed(&fixture.db, &commits).unwrap();
        assert_eq!(by_commit, committed.into_iter().collect());
    }
}
