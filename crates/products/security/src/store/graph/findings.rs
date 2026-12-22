//! Findings: one write-up per root flaw, written in place.

use schemars::JsonSchema;
use serde::Deserialize;
use skyhook::db::params;

use crate::store::*;

// What a report agent writes of a root flaw, each part markdown but the title, for a reader
// without the run.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewFinding {
    pub(crate) root: FlawId,
    /// The defect and its consequence, in the project's own terms
    pub(crate) title: Text,
    /// Who can do what to whom, and what they must already have or know, in a few sentences that
    /// stand alone as a CVE's description does: name the project, the component and the affected
    /// versions, with no ids, vectors or scores
    pub(crate) summary: Text,
    /// The versions, builds and settings affected, those that are not, and how each was
    /// established
    pub(crate) affected: Text,
    /// The defect at its location: which check should have stopped the input, and why it does not,
    /// each claim with its location
    pub(crate) cause: Text,
    /// The smallest code, input or sequence of actions that shows the bug, how to run it against a
    /// clean copy or instance of the target, and the output to expect. Where nothing has run it,
    /// say so
    pub(crate) reproduction: Text,
    /// The change and where to make it, within the project's own constraints; what limits exposure
    /// until then; the tests that would catch the defect again
    pub(crate) fix: Text,
    /// What the evidence leaves open: variants, platforms and settings not tried, and what would
    /// settle each undecided premise
    pub(crate) not_shown: Text,
}

impl Store {
    /// Write up root flaw `new.root`, or the flaw it was merged into: one finding per root,
    /// rewritten in place.
    pub(crate) fn report(&self, actor: &AgentId, new: &NewFinding) -> Result<FindingId> {
        self.write(|db| {
            let root = live(db, new.root)?;
            audit(db, actor, EventKind::Reported, None, |event| {
                let existing = optional(
                    db,
                    "SELECT node FROM finding WHERE root=?1",
                    params![root],
                    |row| Ok(FindingId(row.get(0)?)),
                )?;
                let finding = match existing {
                    Some(finding) => {
                        db.execute(
                            "UPDATE node SET title=?2,body=?3 WHERE id=?1",
                            params![finding, &new.title, &new.summary],
                        )?;
                        finding
                    }
                    None => FindingId(db.insert(
                        "INSERT INTO node(kind,title,body) VALUES (?1,?2,?3)",
                        params![NodeKind::Finding, &new.title, &new.summary],
                    )?),
                };
                db.execute(
                    "INSERT INTO finding(node,root,affected,cause,reproduction,fix,not_shown,reported) \
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(node) DO UPDATE SET \
                     affected=excluded.affected,cause=excluded.cause,\
                     reproduction=excluded.reproduction,fix=excluded.fix,\
                     not_shown=excluded.not_shown,reported=excluded.reported",
                    params![
                        finding,
                        root,
                        &new.affected,
                        &new.cause,
                        &new.reproduction,
                        &new.fix,
                        &new.not_shown,
                        event
                    ],
                )?;
                crate::store::ledger::bearing::record_scenarios(db, event, root)?;
                let mut marks = Marks::of(finding, EventEffect::Changed);
                marks.text(finding, SearchParts::Words);
                for candidate in rows(
                    db,
                    "SELECT r.candidate FROM candidate_root r JOIN node n ON n.id=r.candidate WHERE \
                     r.root=?1 AND n.merged_into IS NULL",
                    params![root],
                    |row| Ok(NodeId(row.get(0)?)),
                )? {
                    marks.mark(candidate, EventEffect::Concerns);
                }
                Ok((finding, marks))
            })
        })
    }
}
