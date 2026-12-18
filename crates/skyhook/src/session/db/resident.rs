//! What opening a session reads: every agent's state row with its newest request and
//! model contexts, the calls no result answers yet, the resident jobs' status rows, and
//! the records the root's contract, each agent's todos, the latest mode and delegation
//! editions and the targets' latest revisions are journaled in. Nothing is folded from
//! history.

use skyhook_base::job::JobId;
use skyhook_display::product::Presentation;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use super::{
    agent_state::agent_states,
    decode::*,
    history::since_agent_request,
    job::{JobRow, job_rows},
    message::Scope,
    requests::{Named, named_requests},
    *,
};
use crate::{
    job::JobSeeds,
    session::{
        agent_state::AgentState,
        todo::{self, AgentTodos},
    },
};
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::session::{
    ContextGauge, EntryKind, EventRecord, ModelCallOrigin, ModelPurpose, RecordSeq, ResidentLedger,
};

/// What a session opens to, read from its rows.
pub(in crate::session) struct Opening {
    pub ledger: ResidentLedger,
    pub agents: HashMap<AgentId, AgentState>,
    /// The records the root's contract, the latest mode and delegation editions and each
    /// agent's todos are journaled in, in sequence order, and the root's highest child
    /// index.
    pub records: Vec<Arc<EventRecord>>,
    pub children: u32,
    pub todos: BTreeMap<AgentId, AgentTodos>,
    pub context: ContextGauge,
    /// The resident jobs, with their ancestors.
    pub jobs: Vec<JobRow>,
    pub seeds: JobSeeds,
    /// The title and the reply its list row shows, and its first prompt.
    pub title: Option<skyhook_display::session::SessionTitle>,
    pub reply: Option<skyhook_display::session::ReplyLine>,
    pub prompt: Option<skyhook_display::session::FirstPrompt>,
    /// How many entries each agent's transcript holds.
    pub entries: BTreeMap<AgentId, u64>,
    /// The spill files the session's runs had their targets create, each as its run's
    /// route and its path's components.
    pub spills: Vec<(skyhook_config::target::Revisions, Vec<String>)>,
    pub targets: Vec<crate::target::TargetDefinition>,
    pub saves: crate::session::agent_state::Saves,
}

/// What `session`, presented as `presentation`, reopens to.
pub(in crate::session) fn opening(
    db: &Db,
    session: SessionId,
    presentation: Presentation,
) -> DbResult<Opening> {
    let agents = agent_paths(db, session, Scope::All)?;
    let agent = |row: i64| (agents.get(&row).cloned()).ok_or_else(|| corrupt("agent is missing"));
    let states = agent_states(db, &agents)?;
    let profiles = super::contract::profiles(db)?;
    let mut contexts: HashMap<AgentId, HashMap<_, _>> = HashMap::new();
    for (row, purpose, context, profile) in db.query(
        "SELECT x.agent, x.purpose, x.context, c.profile FROM agent_context x \
         JOIN model_context c ON c.entry = x.context",
        Vec::new(),
        |row| {
            let purpose: ModelPurpose = enum_column(row, 1)?;
            Ok((
                row.get(0)?,
                purpose,
                sequence(row.get(2)?),
                row.get::<i64>(3)?,
            ))
        },
    )? {
        let profile = (profiles.get(&profile).cloned())
            .ok_or_else(|| corrupt("a context names no profile"))?;
        let purposes = contexts.entry(agent(row)?).or_default();
        purposes.insert(purpose, (context, profile));
    }
    let mut calls = HashMap::new();
    let mut unanswered = indexmap::IndexMap::new();
    for call in unanswered_calls(db)? {
        if let Some(job) = call.job {
            calls.insert(call.origin.clone(), job);
        }
        let key = (agent(call.row)?, call.origin.call_id);
        unanswered.insert(key, (call.origin.message, call.name));
    }
    let awaiting = "SELECT agent FROM agent_state WHERE awaiting";
    let awaiting = db.query(awaiting, Vec::new(), |row| agent(row.get(0)?))?;
    let awaiting = awaiting.into_iter().collect();
    let requests = named_requests(db, &agents, &profiles, Named::Latest)?
        .into_iter()
        .collect();
    let modes = db.query(
        "SELECT s.agent, m.mode_name FROM agent_state s JOIN agent_mode m ON m.entry = s.granted",
        Vec::new(),
        |row| {
            let mode = row.get::<String>(1)?.parse();
            let mode = mode.map_err(|_| corrupt("an agent's mode is not a mode name"))?;
            Ok((agent(row.get(0)?)?, mode))
        },
    )?;
    let modes = modes.into_iter().collect();
    let ledger = ResidentLedger::opened(requests, contexts, modes, unanswered, awaiting);
    let context = {
        let older = named_requests(db, &agents, &profiles, Named::OtherGauge)?;
        let latest = states
            .values()
            .filter_map(|state| ledger.get(state.gauged?));
        ContextGauge::opened(older.iter().map(|(_, request)| request).chain(latest))
    };
    let mut wanted = db.query(
        "SELECT m.entry FROM mode m \
         WHERE m.version = (SELECT max(version) FROM mode WHERE name = m.name) \
         UNION ALL SELECT d.entry FROM delegation d \
         WHERE d.version = (SELECT max(version) FROM delegation WHERE name = d.name)",
        Vec::new(),
        entry,
    )?;
    wanted.extend(states.values().filter_map(|state| state.todos));
    let mut children = 0;
    let root = agents.iter().find(|(_, agent)| agent.depth() == 0);
    if let Some((&row, root)) = root
        && let Some(state) = states.get(root)
    {
        let context = ledger.context(root, ModelPurpose::Agent);
        wanted.extend(contract_entries(
            db,
            row,
            state.profiled,
            state.granted,
            context,
        )?);
        children = highest_child(db, row)?;
    }
    wanted.sort_unstable();
    wanted.dedup();
    let records = decode_with_agents(db, session, Scope::Only(&wanted), Some(&agents))?;
    let mut todos = BTreeMap::new();
    for record in &records {
        todo::apply(&mut todos, record);
    }
    let resident = db.query(
        "WITH RECURSIVE chain(id) AS (SELECT job FROM job_status WHERE resident \
           UNION SELECT j.parent FROM job j JOIN chain ON j.id = chain.id \
           WHERE j.parent IS NOT NULL) \
         SELECT id FROM chain ORDER BY id",
        Vec::new(),
        |row| job(row.get(0)?),
    )?;
    let entries = db.query(
        "SELECT a.id, (SELECT coalesce(max(e.agent_ordinal) + 1, 0) FROM entry e \
           WHERE e.agent = a.id) FROM agent a",
        Vec::new(),
        |row| Ok((row.get::<i64>(0)?, u64_of(row.get(1)?))),
    )?;
    let entries = (entries.into_iter())
        .map(|(row, entries)| Ok((agent(row)?, entries)))
        .collect::<DbResult<_>>()?;
    let (title, prompt) = super::summary::title_and_prompt(db, true)?;
    Ok(Opening {
        context,
        ledger,
        agents: states,
        records,
        children,
        todos,
        jobs: job_rows(db, session, &resident, Some(&agents))?,
        seeds: job_seeds(db, &agents, calls)?,
        title,
        reply: super::summary::reply(db, presentation)?,
        prompt,
        entries,
        spills: super::output::own_spills(db)?,
        targets: super::contract::definitions(db)?,
        saves: super::changes::saves(db)?,
    })
}

struct Unanswered {
    row: i64,
    origin: ModelCallOrigin,
    name: String,
    job: Option<JobId>,
}

/// The calls committed since each agent's latest agent request that no result answers
/// yet, in commit order. Each agent's commits are read from its bound by index, never
/// by scanning the journal.
fn unanswered_calls(db: &Db) -> DbResult<Vec<Unanswered>> {
    db.query(
        format!(
            "SELECT s.agent, e.seq, c.call_id, c.name, j.id FROM agent_state s \
             CROSS JOIN entry e ON e.agent = s.agent AND e.kind = ?1 AND e.seq > {} \
             JOIN message_commit m ON m.entry = e.seq \
             JOIN assistant_item i ON i.message = m.message JOIN tool_call c ON c.item = i.id \
             LEFT JOIN job j ON j.origin_call = c.item AND j.agent = s.agent \
             WHERE NOT EXISTS (SELECT 1 FROM tool_result r WHERE r.call = c.item) \
             ORDER BY e.seq, i.position",
            since_agent_request("s.agent", "")
        ),
        params![
            EntryKind::MessageCommitted,
            EntryKind::ModelRequested,
            ModelPurpose::Agent
        ],
        |row| {
            Ok(Unanswered {
                row: row.get(0)?,
                origin: ModelCallOrigin {
                    message: sequence(row.get(1)?).message(),
                    call_id: row.get(2)?,
                },
                name: row.get(3)?,
                job: job_at(row, 4)?,
            })
        },
    )
}

/// Read the start and the editions still held. The last context in this mode
/// lets an identical request context reuse its record across openings.
fn contract_entries(
    db: &Db,
    row: i64,
    profiled: RecordSeq,
    granted: RecordSeq,
    context: Option<RecordSeq>,
) -> DbResult<Vec<RecordSeq>> {
    let context = context.filter(|context| *context > granted);
    let mut entries = db.query(
        "SELECT seq FROM entry WHERE agent = ?1 AND kind = ?2 \
         UNION ALL SELECT d.entry FROM agent_delegation a \
           JOIN delegation d ON d.name = a.delegation_name AND d.version = a.delegation_version \
           WHERE a.entry = ?3 \
         UNION ALL SELECT m.entry FROM agent_mode am \
           JOIN mode m ON m.name = am.mode_name AND m.version = am.mode_version \
           WHERE am.entry = ?4",
        params![row, EntryKind::AgentStarted, profiled, granted],
        entry,
    )?;
    entries.extend([profiled, granted]);
    entries.extend(context);
    Ok(entries)
}

/// The highest index among the children of the agent at `row`.
fn highest_child(db: &Db, row: i64) -> DbResult<u32> {
    let children = db.query_row(
        "SELECT coalesce(max(child_index), 0) FROM agent WHERE parent = ?1",
        params![row],
        |row| Ok(row.get::<u32>(0)?),
    )?;
    Ok(children.unwrap_or_default())
}

/// What an agent's journal leaves of its contract, read as its loop starts: the records
/// it is journaled in, in sequence order, and the highest index among its children.
pub(crate) struct AgentRecords {
    pub(crate) records: Vec<Arc<EventRecord>>,
    pub(crate) children: u32,
}

/// The contract of `agent`, whose `profiled` and `granted` entries and agent model
/// `context` its state names; none for an agent the journal never started.
pub(in crate::session) fn agent(
    db: &Db,
    session: SessionId,
    agent: &AgentId,
    [profiled, granted]: [RecordSeq; 2],
    context: Option<RecordSeq>,
) -> DbResult<Option<AgentRecords>> {
    let Some(row) = agent_row(db, agent)? else {
        return Ok(None);
    };
    let mut entries = contract_entries(db, row, profiled, granted, context)?;
    entries.sort_unstable();
    entries.dedup();
    let records = decode_records(db, session, Scope::Only(&entries))?;
    let children = highest_child(db, row)?;
    Ok(Some(AgentRecords { records, children }))
}

/// What the job folds count across the whole journal, for the `loaded` jobs:
/// every child launch and installed name (one each per child agent), and the
/// highest job id.
fn job_seeds(
    db: &Db,
    agents: &HashMap<i64, AgentId>,
    calls: HashMap<ModelCallOrigin, JobId>,
) -> DbResult<JobSeeds> {
    let agent =
        |row: i64| (agents.get(&row).cloned()).ok_or_else(|| corrupt("job agent is missing"));
    let last = db.query_row("SELECT coalesce(max(id), 0) FROM job", Vec::new(), |row| {
        Ok(u64_of(row.get(0)?))
    })?;
    let last = last.unwrap_or_default();
    let launches = db.query(
        // From the agents: one job per child, whatever the jobs' history.
        "SELECT a.id, j.id, e.agent, j.name FROM agent a CROSS JOIN job j ON j.id = a.owner_job \
         JOIN entry e ON e.seq = j.created ORDER BY a.owner_job",
        Vec::new(),
        |row| {
            let name = parsed_at(row, 3)?;
            Ok((
                agent(row.get(0)?)?,
                job(row.get(1)?)?,
                agent(row.get(2)?)?,
                name,
            ))
        },
    )?;
    Ok(JobSeeds {
        last,
        launches,
        calls,
    })
}

#[cfg(test)]
mod tests {
    use super::{ModelPurpose, Presentation, opening};
    use crate::session::{
        Contracts,
        db::tests::Fixture,
        tests::{context, profile},
    };
    use skyhook_display::session::{DelegationSelection, SessionEvent};

    #[test]
    fn reopened_contract_matches_live_after_each_selection() {
        let mut fixture = Fixture::new();
        let root = fixture.start("/");
        let mut live = Contracts::opened(&fixture.records, 0);
        let children = [(profile().name, "Deep".parse().unwrap())]
            .into_iter()
            .collect();
        let choices = [Some(Default::default()), None, Some(children)].map(|offer| {
            SessionEvent::ModelChanged {
                profile: profile(),
                delegation: offer.map(|definition| DelegationSelection {
                    name: "pair".parse().unwrap(),
                    definition: Some(definition),
                }),
            }
        });
        let original = context(ModelPurpose::Agent, "test", "test", "original");
        for first in &choices {
            for next in &choices {
                for mut event in [first, &original, next, first].map(Clone::clone) {
                    if let SessionEvent::ModelChanged {
                        delegation: Some(offer),
                        ..
                    } = &mut event
                    {
                        live.editions
                            .delegations
                            .deduplicate(&mut Default::default(), offer);
                    }
                    fixture.one(root.clone(), event);
                    live.observe(fixture.records.last().unwrap());
                    let read =
                        opening(&fixture.db, root.session(), Presentation::Workbench).unwrap();
                    let reopened = Contracts::opened(&read.records, read.children);
                    assert_eq!(reopened.get(&root), live.get(&root));
                }
            }
        }
    }
}
