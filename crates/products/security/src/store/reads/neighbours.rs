//! Each kind's neighbourhood, read in one snapshot.

use std::{collections::BTreeMap, ops::ControlFlow};

use libsql::Row;
use skyhook::db::{Db, enum_column, optional_enum_column, params};
use skyhook_display::identity::SessionId;

use super::{super::*, vector_column, views::*};

fn ref_row(row: &Row) -> Result<Ref> {
    Ok(Ref {
        id: NodeId(row.get(0)?),
        title: row.get(1)?,
    })
}

/// Premises read as `p` joined to their node `n`, decoded by [`premise_ref`].
macro_rules! premise_refs {
    ($from:expr, $filter:literal) => {
        concat!(
            "SELECT p.node,n.title,p.scope,p.status FROM ",
            $from,
            " JOIN premise_standing p ON p.node=x.premise JOIN node n ON n.id=p.node WHERE ",
            $filter,
            " ORDER BY p.node"
        )
    };
}

pub(super) fn premise_ref(row: &Row) -> Result<PremiseRef> {
    Ok(PremiseRef {
        id: PremiseId(row.get(0)?),
        title: row.get(1)?,
        scope: enum_column(row, 2)?,
        status: enum_column(row, 3)?,
    })
}

fn candidate_ref(row: &Row) -> Result<CandidateRef> {
    Ok(CandidateRef {
        id: CandidateId(row.get(0)?),
        title: row.get(1)?,
        status: enum_column(row, 2)?,
    })
}

pub(super) fn evidence(db: &Db, node: NodeId) -> Result<Vec<EvidenceView>> {
    rows(
        db,
        concat!(
            "SELECT v.id,v.stance,v.note,v.event,v.environment,",
            location_columns!(),
            " FROM evidence v",
            location_joins!("v.location"),
            " WHERE v.node=?1 ORDER BY v.id"
        ),
        params![node],
        |row| {
            Ok(EvidenceView {
                id: EvidenceId(row.get(0)?),
                stance: enum_column(row, 1)?,
                note: row.get(2)?,
                event: EventId(row.get(3)?),
                environment: row.get::<Option<i64>>(4)?.map(EnvironmentId),
                location: location_column(row, 5)?,
            })
        },
    )
}

/// A field shared by a node's view and listings. `json_each` reads a single id as
/// one value, or a page of ids as an array. Order by node first so paths can stream
/// steps and accesses from their primary keys without sorting the whole page.
pub(super) struct Members<T> {
    sql: &'static str,
    read: fn(&Row) -> Result<T>,
    field: fn(&mut ListedNode) -> &mut Option<Vec<T>>,
}

impl<T> Members<T> {
    fn one(&self, db: &Db, id: NodeId) -> Result<Vec<T>> {
        rows(db, self.sql, params![id], self.read)
    }

    pub(super) fn fill(&self, db: &Db, ids: &str, nodes: &mut [ListedNode]) -> Result<()> {
        let mut lists: Vec<_> = nodes
            .iter_mut()
            .map(|node| (node.node.id, (self.field)(node).insert(Vec::new())))
            .collect();
        // Both the page and its members are in id order. Skip nodes with no members.
        let mut at = 0;
        db.scan(self.sql, params![ids], |row| {
            let id = NodeId(row.get(0)?);
            while lists[at].0 != id {
                at += 1;
            }
            lists[at].1.push((self.read)(row)?);
            Ok(ControlFlow::Continue(()))
        })
    }
}

pub(super) const STEPS: Members<Step> = Members {
    sql: concat!(
        "SELECT s.path,s.position,s.component,n.title,s.note,",
        location_columns!(),
        " FROM path_step s JOIN node n ON n.id=s.component",
        location_joins!("s.location"),
        " WHERE s.path IN (SELECT value FROM json_each(?1)) ORDER BY s.path,s.position"
    ),
    field: |node| &mut node.steps,
    read: |row| {
        Ok(Step {
            position: row.get(1)?,
            component: Ref {
                id: NodeId(row.get(2)?),
                title: row.get(3)?,
            },
            note: row.get(4)?,
            location: location_column(row, 5)?,
        })
    },
};

impl Step {
    /// Split the steps read in position order at the entry, leaving it and its successors.
    pub(super) fn take_ahead(steps: &mut Vec<Self>) -> Vec<Self> {
        let entry = steps.partition_point(|step| step.position < 0);
        steps.drain(..entry).collect()
    }
}

pub(super) const STATES: Members<AccessRef> = Members {
    sql: concat!(
        "SELECT x.path,s.node,n.title,s.scope,i.trust,s.status,x.access,",
        location_columns!(),
        " FROM path_state x JOIN state s ON s.node=x.state JOIN node n ON n.id=s.node LEFT \
         JOIN input_state i ON i.state=s.node",
        location_joins!("x.location"),
        " WHERE x.path IN (SELECT value FROM json_each(?1)) ORDER BY x.path,x.state,\
         x.access,x.location"
    ),
    field: |node| &mut node.states,
    read: |row| {
        Ok(AccessRef {
            id: StateId(row.get(1)?),
            title: row.get(2)?,
            scope: StateScoped::of(enum_column(row, 3)?, || {
                Ok(Trusted {
                    trust: enum_column(row, 4)?,
                })
            })?,
            status: enum_column(row, 5)?,
            access: enum_column(row, 6)?,
            location: located(row, 7)?,
        })
    },
};

pub(super) fn path_premises(db: &Db, path: NodeId) -> Result<Vec<PremiseRef>> {
    rows(
        db,
        premise_refs!("path_premise x", "x.path=?1"),
        params![path],
        premise_ref,
    )
}

pub(super) fn environments(
    db: &Db,
    sql: &'static str,
    params: Vec<libsql::Value>,
    limit: usize,
) -> Result<Vec<EnvironmentView>> {
    let mut environments = first_rows(db, sql, params, limit, |row| {
        Ok(EnvironmentView {
            id: EnvironmentId(row.get(0)?),
            instructions: row.get(1)?,
            candidate: row.get::<Option<i64>>(2)?.map(CandidateId),
            serves: Vec::new(),
            event: EventId(row.get(3)?),
        })
    })?;
    let ids: Vec<i64> = environments
        .iter()
        .map(|environment| environment.id.0)
        .collect();
    let served = rows(
        db,
        "SELECT j.key,ei.interface,ei.address FROM json_each(?1) j JOIN environment_interface ei \
         ON ei.environment=j.value ORDER BY j.key,ei.interface",
        params![json_list(&ids)?],
        |row| {
            let served = Served {
                interface: row.get::<String>(1)?.parse()?,
                address: row.get::<String>(2)?.parse()?,
            };
            Ok((row.get::<i64>(0)? as usize, served))
        },
    )?;
    for (index, served) in served {
        environments[index].serves.push(served);
    }
    Ok(environments)
}

pub(super) const FILES: Members<String> = Members {
    sql: "SELECT component,file FROM component_file WHERE component IN \
          (SELECT value FROM json_each(?1)) ORDER BY component,file",
    field: |node| &mut node.files,
    read: |row| Ok(row.get(1)?),
};

pub(super) const INTERFACES: Members<InterfaceName> = Members {
    sql: "SELECT component,interface FROM component_interface WHERE component IN \
          (SELECT value FROM json_each(?1)) ORDER BY component,interface",
    field: |node| &mut node.interfaces,
    read: |row| Ok(row.get::<String>(1)?.parse()?),
};

pub(super) fn component(db: &Db, head: Head) -> Result<ComponentView> {
    let id = head.id;
    let (status, in_scope) = stored(
        db,
        "SELECT status,in_scope FROM component WHERE node=?1",
        params![id],
        |row| Ok((enum_column(row, 0)?, row.get(1)?)),
    )?;
    Ok(ComponentView {
        status,
        inventoried: optional(
            db,
            concat!(
                "SELECT li.event,NOT ",
                queues::unlooked!("?1"),
                " FROM component_inventory li WHERE li.component=?1"
            ),
            params![id],
            |row| {
                Ok(LookView {
                    event: EventId(row.get(0)?),
                    current: row.get(1)?,
                })
            },
        )?,
        in_scope,
        files: FILES.one(db, id)?,
        interfaces: INTERFACES.one(db, id)?,
        paths: rows(
            db,
            "SELECT DISTINCT n.id,n.title FROM path_step s JOIN node n ON n.id=s.path WHERE \
             s.component=?1 AND n.merged_into IS NULL ORDER BY n.id",
            params![id],
            ref_row,
        )?,
        flaws: rows(
            db,
            "SELECT f.node,n.title,f.status FROM flaw_standing f JOIN node n ON n.id=f.node WHERE \
             f.component=?1 AND n.merged_into IS NULL ORDER BY f.node",
            params![id],
            flaw_ref,
        )?,
        head,
    })
}

pub(super) fn path(db: &Db, head: Head) -> Result<PathView> {
    let id = head.id;
    let mut steps = STEPS.one(db, id)?;
    Ok(PathView {
        ahead: Step::take_ahead(&mut steps),
        steps,
        states: STATES.one(db, id)?,
        premises: path_premises(db, id)?,
        candidates: rows(
            db,
            "SELECT n.id,n.title,s.state FROM node n CROSS JOIN candidate_held s ON \
             s.candidate=n.id WHERE n.id IN (SELECT candidate FROM candidate_action WHERE \
             path=?1) AND n.merged_into IS NULL ORDER BY n.id",
            params![id],
            candidate_ref,
        )?,
        status: stored(
            db,
            "SELECT status FROM path WHERE node=?1",
            params![id],
            |row| Ok(enum_column(row, 0)?),
        )?,
        head,
    })
}

fn flaw_ref(row: &Row) -> Result<FlawRef> {
    Ok(FlawRef {
        id: FlawId(row.get(0)?),
        title: row.get(1)?,
        status: enum_column(row, 2)?,
    })
}

pub(super) fn state(db: &Db, head: Head) -> Result<StateView> {
    let id = head.id;
    let (scope, status) = stored(
        db,
        "SELECT scope,status FROM state WHERE node=?1",
        params![id],
        |row| Ok((enum_column(row, 0)?, enum_column(row, 1)?)),
    )?;
    let scope = StateScoped::of(scope, || {
        let read = optional(
            db,
            concat!(
                "SELECT i.trust,",
                location_columns!(),
                " FROM input_state i",
                location_joins!("i.location"),
                " WHERE i.state=?1"
            ),
            params![id],
            |row| {
                Ok(InputView {
                    trust: enum_column(row, 0)?,
                    location: located(row, 1)?,
                })
            },
        )?;
        Ok(LiveInput { read })
    })?;
    let accesses = rows(
        db,
        concat!(
            "SELECT n.id,n.title,x.access,",
            location_columns!(),
            " FROM path_state x JOIN node n ON n.id=x.path",
            location_joins!("x.location"),
            " WHERE x.state=?1 ORDER BY x.path,x.access,x.location"
        ),
        params![id],
        |row| {
            Ok(AccessView {
                path: ref_row(row)?,
                access: enum_column(row, 2)?,
                location: located(row, 3)?,
            })
        },
    )?;
    let rests_on = rows(
        db,
        premise_refs!("state_premise x", "x.state=?1"),
        params![id],
        premise_ref,
    )?;
    let check = optional(
        db,
        concat!(
            "SELECT c.event,e.note,NOT ifnull(",
            queues::check_stale!("c.state", "c.event"),
            ",1) FROM state_check c JOIN event e ON e.id=c.event WHERE c.state=?1"
        ),
        params![id],
        |row| {
            Ok(CheckView {
                event: EventId(row.get(0)?),
                note: row.get(1)?,
                current: row.get(2)?,
                rests_on,
            })
        },
    )?;
    Ok(StateView {
        scope,
        status,
        accesses,
        flaws: rows(
            db,
            "SELECT f.node,n.title,f.status FROM flaw_state x JOIN flaw_standing f ON \
             f.node=x.flaw JOIN node n ON n.id=f.node WHERE x.state=?1 ORDER BY f.node",
            params![id],
            flaw_ref,
        )?,
        premises: decided_premises(db, id)?,
        check,
        head,
    })
}

/// The decided premises of the flaws leaving state `state` wrong.
pub(in crate::store) fn decided_premises(db: &Db, state: NodeId) -> Result<Vec<DecidedPremise>> {
    rows(
        db,
        "SELECT p.node,n.title,p.scope,p.status,p.decided,(SELECT max(task) FROM event_task WHERE \
         event=p.decided),(SELECT count(*) FROM evidence WHERE node=p.node) FROM (SELECT DISTINCT \
         fp.premise FROM flaw_state fs JOIN flaw_premise fp ON fp.flaw=fs.flaw WHERE fs.state=?1) \
         x JOIN premise_standing p ON p.node=x.premise JOIN node n ON n.id=p.node WHERE \
         p.status!='undecided' ORDER BY p.node",
        params![state],
        |row| {
            Ok(DecidedPremise {
                premise: premise_ref(row)?,
                decided: EventId(row.get(4)?),
                task: row.get::<Option<i64>>(5)?.map(TaskId),
                evidence: row.get(6)?,
            })
        },
    )
}

/// The proposal of each result on node `?1`: its event, agent and outermost task, then its value.
const PREMISE_PROPOSAL: &str = "SELECT e.id,e.agent,(SELECT max(task) FROM event_task WHERE event=e.id),r.status FROM \
     premise_standing s JOIN premise_decision r ON r.event=s.proposed JOIN event e ON \
     e.id=r.event WHERE s.node=?1";
const FLAW_PROPOSAL: &str = "SELECT e.id,e.agent,(SELECT max(task) FROM event_task WHERE event=e.id),r.status FROM \
     flaw_standing s JOIN flaw_judgement r ON r.event=s.proposed JOIN event e ON e.id=r.event \
     WHERE s.node=?1";
const ASSESSMENT_PROPOSAL: &str = "SELECT e.id,e.agent,(SELECT max(task) FROM event_task WHERE event=e.id),r.vector,\
     r.severity FROM candidate_result s JOIN candidate_assessment r ON \
     r.event=s.assessment_proposed JOIN event e ON e.id=r.event WHERE s.candidate=?1";
const VERDICT_PROPOSAL: &str = "SELECT e.id,e.agent,(SELECT max(task) FROM event_task WHERE event=e.id),r.verdict FROM \
     candidate_result s JOIN candidate_verdict r ON r.event=s.verdict_proposed JOIN event e ON \
     e.id=r.event WHERE s.candidate=?1";

/// Node `node`'s proposal `sql` reads, its value from column 3 on.
fn proposal<T>(
    db: &Db,
    session: SessionId,
    sql: &'static str,
    node: NodeId,
    value: impl FnOnce(&Row) -> Result<T>,
) -> Result<Option<Proposal<T>>> {
    let found = optional(db, sql, params![node], |row| {
        Ok((
            EventId(row.get(0)?),
            row.get::<i64>(1)?,
            row.get::<Option<i64>>(2)?.map(TaskId),
            value(row)?,
        ))
    })?;
    found
        .map(|(event, agent, task, value)| {
            Ok(Proposal {
                value,
                event,
                task,
                agent: crate::store::ledger::events::agent_id(db, session, agent)?,
            })
        })
        .transpose()
}

fn scored(row: &Row) -> Result<Scored> {
    Ok(Scored {
        score: vector_column(row, 3)?.score(),
        vector: row.get(3)?,
        severity: enum_column(row, 4)?,
    })
}

/// Node `node`'s proposals of the results `phase` records on it.
pub(in crate::store) fn proposed(
    db: &Db,
    session: SessionId,
    phase: Phase,
    node: NodeId,
) -> Result<Vec<Proposal<Proposed>>> {
    let found = match phase {
        Phase::Settle => vec![proposal(db, session, PREMISE_PROPOSAL, node, |row| {
            Ok(Proposed::Premise(enum_column(row, 3)?))
        })?],
        Phase::Chain => vec![proposal(db, session, FLAW_PROPOSAL, node, |row| {
            Ok(Proposed::Flaw(enum_column(row, 3)?))
        })?],
        Phase::Review => vec![
            proposal(db, session, ASSESSMENT_PROPOSAL, node, |row| {
                Ok(Proposed::Assessment(scored(row)?))
            })?,
            proposal(db, session, VERDICT_PROPOSAL, node, |row| {
                Ok(Proposed::Verdict(enum_column(row, 3)?))
            })?,
        ],
        Phase::Inventory | Phase::Sweep | Phase::Check | Phase::Test | Phase::Report => Vec::new(),
    };
    Ok(found.into_iter().flatten().collect())
}

pub(super) fn premise(db: &Db, session: SessionId, head: Head) -> Result<PremiseView> {
    let id = head.id;
    let (scope, status, disputed, location) = stored(
        db,
        concat!(
            "SELECT p.scope,p.status,",
            crate::store::ledger::standing::disputed!("p", "decided"),
            ",",
            location_columns!(),
            " FROM premise_standing p",
            location_joins!("p.location"),
            " WHERE p.node=?1"
        ),
        params![id],
        |row| {
            Ok((
                enum_column(row, 0)?,
                enum_column(row, 1)?,
                row.get::<bool>(2)?,
                location_column(row, 3)?,
            ))
        },
    )?;
    Ok(PremiseView {
        scope,
        status,
        proposed: proposal(db, session, PREMISE_PROPOSAL, id, |row| {
            Ok(enum_column(row, 3)?)
        })?,
        disputed,
        location,
        flaws: rows(
            db,
            "SELECT n.id,n.title FROM flaw_premise x JOIN node n ON n.id=x.flaw WHERE x.premise=?1 \
             ORDER BY n.id",
            params![id],
            ref_row,
        )?,
        paths: rows(
            db,
            "SELECT n.id,n.title FROM path_premise x JOIN node n ON n.id=x.path WHERE \
             x.premise=?1 ORDER BY n.id",
            params![id],
            ref_row,
        )?,
        states: rows(
            db,
            "SELECT n.id,n.title FROM state_premise x JOIN node n ON n.id=x.state WHERE \
             x.premise=?1 ORDER BY n.id",
            params![id],
            ref_row,
        )?,
        rests_on: rows(
            db,
            premise_refs!(
                "(SELECT rests_on AS premise FROM premise_basis WHERE premise=?1) x",
                "1"
            ),
            params![id],
            premise_ref,
        )?,
        rested_on_by: rows(
            db,
            premise_refs!("premise_basis x", "x.rests_on=?1"),
            params![id],
            premise_ref,
        )?,
        head,
    })
}

pub(super) fn flaw_premises(db: &Db, flaw: NodeId) -> Result<Vec<PremiseRef>> {
    rows(
        db,
        premise_refs!("flaw_premise x", "x.flaw=?1"),
        params![flaw],
        premise_ref,
    )
}

/// The premises of the chains of the candidates bound as `?1`, where `$filter` holds of `p`.
macro_rules! chained {
    ($filter:literal) => {
        concat!(
            "SELECT p.node,n.title,p.scope,p.status,x.candidate FROM (",
            crate::store::ledger::facts::chain_premises!(each),
            ") x CROSS JOIN premise_standing p ON p.node=x.premise CROSS JOIN node n ON \
             n.id=p.node WHERE ",
            $filter,
            " ORDER BY x.candidate,p.node"
        )
    };
}

/// Each candidate's chain premises, oldest first.
pub(super) fn chain_premises(
    db: &Db,
    candidates: impl Iterator<Item = CandidateId>,
) -> Result<BTreeMap<CandidateId, Vec<PremiseRef>>> {
    chained(db, chained!("true"), candidates)
}

/// Each candidate's undecided chain premises, oldest first.
pub(in crate::store) fn undecided_premises(
    db: &Db,
    candidates: impl Iterator<Item = CandidateId>,
) -> Result<BTreeMap<CandidateId, Vec<PremiseRef>>> {
    chained(db, chained!("p.status='undecided'"), candidates)
}

fn chained(
    db: &Db,
    sql: &'static str,
    candidates: impl Iterator<Item = CandidateId>,
) -> Result<BTreeMap<CandidateId, Vec<PremiseRef>>> {
    let ids: Vec<_> = candidates.collect();
    let mut premises = BTreeMap::<CandidateId, Vec<PremiseRef>>::new();
    if ids.is_empty() {
        return Ok(premises);
    }
    db.scan(sql, params![json_list(&ids)?], |row| -> Result<_> {
        premises
            .entry(CandidateId(row.get(4)?))
            .or_default()
            .push(premise_ref(row)?);
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(premises)
}

pub(super) fn flaw(db: &Db, session: SessionId, head: Head) -> Result<FlawView> {
    let id = head.id;
    let (component, cwe, status, location) = stored(
        db,
        concat!(
            "SELECT f.component,c.title,f.cwe,f.status,",
            location_columns!(),
            " FROM flaw_standing f JOIN node c ON c.id=f.component",
            location_joins!("f.location"),
            " WHERE f.node=?1"
        ),
        params![id],
        |row| {
            Ok((
                Ref {
                    id: NodeId(row.get(0)?),
                    title: row.get(1)?,
                },
                row.get::<Option<u32>>(2)?,
                enum_column(row, 3)?,
                located(row, 4)?,
            ))
        },
    )?;
    Ok(FlawView {
        component,
        cwe,
        status,
        proposed: proposal(db, session, FLAW_PROPOSAL, id, |row| {
            Ok(enum_column(row, 3)?)
        })?,
        location,
        premises: flaw_premises(db, id)?,
        states: rows(
            db,
            "SELECT n.id,n.title FROM flaw_state x JOIN node n ON n.id=x.state WHERE x.flaw=?1 \
             ORDER BY n.id",
            params![id],
            ref_row,
        )?,
        candidates: rows(
            db,
            "SELECT n.id,n.title,cf.position FROM candidate_flaw cf JOIN node n ON \
             n.id=cf.candidate WHERE cf.flaw=?1 AND n.merged_into IS NULL ORDER BY n.id",
            params![id],
            |row| {
                Ok(Chained {
                    id: CandidateId(row.get(0)?),
                    title: row.get(1)?,
                    position: row.get(2)?,
                })
            },
        )?,
        finding: optional(
            db,
            "SELECT node FROM finding WHERE root=?1",
            params![id],
            |row| Ok(FindingId(row.get(0)?)),
        )?,
        head,
    })
}

pub(super) fn candidate(db: &Db, session: SessionId, head: Head) -> Result<CandidateView> {
    let id = head.id;
    let (status, confidence, assessment, verdict) = stored(
        db,
        "SELECT s.state,s.confidence,s.vector,s.severity,a.note,s.verdict,r.note,\
         s.assessed_current,s.reviewed_current FROM candidate_state s LEFT JOIN event a ON \
         a.id=s.assessed LEFT JOIN event r ON r.id=s.reviewed WHERE s.candidate=?1",
        params![id],
        |row| {
            let assessment = match row.get::<Option<String>>(2)? {
                Some(vector) => Some(AssessmentView {
                    score: vector_column(row, 2)?.score(),
                    vector,
                    severity: enum_column(row, 3)?,
                    note: row.get(4)?,
                    current: row.get(7)?,
                }),
                None => None,
            };
            let verdict = (optional_enum_column::<Verdict>(row, 5)?)
                .map(|verdict| -> Result<_> {
                    Ok(VerdictView {
                        verdict,
                        note: row.get(6)?,
                        current: row.get(8)?,
                    })
                })
                .transpose()?;
            Ok((
                enum_column(row, 0)?,
                optional_enum_column(row, 1)?,
                assessment,
                verdict,
            ))
        },
    )?;
    let actions = rows(
        db,
        "SELECT a.path,n.title FROM candidate_action a JOIN node n ON n.id=a.path WHERE \
         a.candidate=?1 ORDER BY a.position",
        params![id],
        ref_row,
    )?;
    let actions = (actions.into_iter())
        .map(|path| {
            let mut steps = STEPS.one(db, path.id)?;
            Ok(ActionView {
                ahead: Step::take_ahead(&mut steps),
                steps,
                states: STATES.one(db, path.id)?,
                premises: path_premises(db, path.id)?,
                path,
            })
        })
        .collect::<Result<_>>()?;
    let chain = rows(
        db,
        "SELECT f.node,n.title,f.status FROM candidate_flaw cf JOIN flaw_standing f ON \
         f.node=cf.flaw JOIN node n ON n.id=f.node WHERE cf.candidate=?1 ORDER BY cf.position",
        params![id],
        flaw_ref,
    )?;
    let chain = (chain.into_iter())
        .map(|flaw| {
            Ok(ChainLink {
                premises: flaw_premises(db, flaw.id.into())?,
                flaw,
            })
        })
        .collect::<Result<_>>()?;
    let mut tests = rows(
        db,
        "SELECT t.id,t.result,e.note,t.environment FROM test t JOIN event e ON e.id=t.event WHERE \
         t.candidate=?1 ORDER BY t.id",
        params![id],
        |row| {
            Ok(TestView {
                id: TestId(row.get(0)?),
                result: enum_column(row, 1)?,
                note: row.get(2)?,
                environment: row.get::<Option<i64>>(3)?.map(EnvironmentId),
                artifacts: Vec::new(),
            })
        },
    )?;
    for test in &mut tests {
        test.artifacts = rows(
            db,
            "SELECT path,role FROM test_artifact WHERE test=?1 ORDER BY path",
            params![test.id],
            |row| {
                Ok(ArtifactView {
                    path: row.get(0)?,
                    role: enum_column(row, 1)?,
                })
            },
        )?;
    }
    Ok(CandidateView {
        actions,
        chain,
        status,
        confidence,
        assessment,
        verdict,
        proposed_assessment: proposal(db, session, ASSESSMENT_PROPOSAL, id, scored)?,
        proposed_verdict: proposal(db, session, VERDICT_PROPOSAL, id, |row| {
            Ok(enum_column(row, 3)?)
        })?,
        tests,
        settling_test: stored(
            db,
            concat!("SELECT ", crate::store::ledger::facts::settling_test!("?1")),
            params![id],
            |row| Ok(row.get::<Option<i64>>(0)?.map(TestId)),
        )?,
        environments: environments(
            db,
            "SELECT id,instructions,candidate,event FROM environment WHERE candidate=?1 ORDER BY \
             event",
            params![id],
            usize::MAX,
        )?,
        head,
    })
}

pub(super) fn finding(db: &Db, head: Head) -> Result<FindingView> {
    let id = head.id;
    let (root, [affected, cause, reproduction, fix, not_shown]) = stored(
        db,
        "SELECT n.id,n.title,f.affected,f.cause,f.reproduction,f.fix,f.not_shown FROM finding f \
         JOIN node n ON n.id=f.root WHERE f.node=?1",
        params![id],
        |row| {
            let written = [
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ];
            Ok((ref_row(row)?, written))
        },
    )?;
    let scenarios = rows(
        db,
        "SELECT s.candidate,n.title,s.state,s.confidence,s.severity FROM finding_scenario s JOIN \
         node n ON n.id=s.candidate WHERE s.root=?1 ORDER BY s.state='unproven',s.rank DESC,\
         s.candidate",
        params![root.id],
        |row| {
            Ok(Scenario {
                candidate: candidate_ref(row)?,
                confidence: optional_enum_column(row, 3)?,
                severity: enum_column(row, 4)?,
            })
        },
    )?;
    let current = stored(
        db,
        concat!("SELECT ", queues::current_finding!("?1")),
        params![id],
        |row| Ok(row.get(0)?),
    )?;
    Ok(FindingView {
        root,
        affected,
        cause,
        reproduction,
        fix,
        not_shown,
        scenarios,
        current,
        head,
    })
}
