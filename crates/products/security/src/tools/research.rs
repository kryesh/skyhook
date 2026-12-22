use schemars::JsonSchema;
use serde::Deserialize;
use skyhook::tool::catalog::RegistryError;
use skyhook::tool::{ToolContext, ToolError, ToolRegistryBuilder};
use skyhook_display::tool::policy::Capability;

use super::{Documented, Tool};
use crate::{
    capabilities::SecurityCapability::{Coordinate, Research, Scheduled, Test, Verdict},
    cvss::Cvss40,
    files,
    store::{
        Begin, CandidateId, Edge, Listed, Merge, NewEnvironment, NewEvidence, NewFinding, NewTest,
        NodeId, Phase, StatusChange, Text, Upsert,
    },
};

/// [`Begin`] as one object: its phase beside the subjects the phase takes.
#[derive(Deserialize)]
#[serde(transparent)]
struct BeginArgs(Begin);

impl JsonSchema for BeginArgs {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Begin".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "properties": {
                "phase": generator.subschema_for::<Phase>(),
                "subjects": generator.subschema_for::<Listed<NodeId, 1>>(),
            },
            "required": ["phase", "subjects"],
            "additionalProperties": false,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpsertArgs {
    records: Listed<Upsert>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LinkArgs {
    /// Edges to add; one already there is restated
    #[serde(default)]
    add: Listed<Edge>,
    /// Edges to remove, before any are added
    #[serde(default)]
    remove: Listed<Edge>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EvidenceArgs {
    node: NodeId,
    items: Listed<NewEvidence>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetStatusArgs {
    record: StatusChange,
    note: Text,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AssessArgs {
    candidate: CandidateId,
    /// `CVSS:4.0/AV:_/AC:_/AT:_/PR:_/UI:_/VC:_/VI:_/VA:_/SC:_/SI:_/SA:_`, every base metric once, in that order
    vector: Cvss40,
    note: Text,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RevisionArgs {
    /// The release and the full commit with any uncommitted changes, or whatever else identifies
    /// the target; every one, where it has several
    revision: Text,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AnswerArgs {
    /// Markdown, a few sentences
    answer: Text,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct VerdictArgs {
    candidate: CandidateId,
    verdict: crate::store::Verdict,
    note: Text,
}

pub(super) fn register(builder: &mut ToolRegistryBuilder) -> Result<(), RegistryError> {
    let research = [Research.capability()];
    let write = |name, description| Tool {
        name,
        description,
        requires: &research,
        documented: Documented::Generated,
    };
    Tool {
        name: "research_begin",
        description: "Begin the scheduled work your brief assigns, before anything else; beginning work you or an agent above you already began returns that task, with what changed since it began. Afterwards, job events list changes other agents make to what it rests on; re-read those records before you decide on them\n\nResult: `JobView<{task, scope: the run's scope, {revision?: the revision of the target it examines, components: [{id, title}] (the components in scope), interfaces: [{interface, component}], excluded: [{premise, title}] (failing deployment premises), assumed: [{premise, title, status}] (the other deployment premises)}, changes?: per subject worked before in the phase, what changed since, proposals?: per subject, each result recorded outside this phase for it to decide, premises?: per state checked, the decided premises of the flaws leaving it wrong, owned?: per component whose last look stands, the files and interfaces given to it since that look, leftover?: per component, the input states at its locations no path reads and no sweep recorded}>`",
        requires: &[Scheduled.capability()],
        documented: Documented::Described,
    }
    .writes(builder, |store, actor, BeginArgs(work)| store.begin(actor, &work))?;
    write(
        "research_upsert",
        "Create nodes, `{records: [{kind: \"path\", title, body}]}`, or edit node `id` of its `kind`, the fields given: `{records: [{kind: \"path\", id, title}]}`. Records are written in order, all or none. Omitted fields stay unchanged; null clears a premise's `location` or a flaw's `cwe`. Naming a file or interface moves it to that component. The result is an array in the order of `records`: the id of each node created or edited. Creating an input state at an existing location leaves it unchanged and returns its id, whether it is `reused` or `inactive` (retracted), and whether title, body or trust differs",
    )
    .writes(builder, |store, actor, args: UpsertArgs| store.upserts(actor, &args.records))?;
    write("research_link", "Remove and add edges")
        .writes(builder, |store, actor, args: LinkArgs| {
            store.relink(actor, &args.add, &args.remove)
        })?;
    write(
        "research_evidence",
        "Record observations about one node. The result is their evidence ids",
    )
    .writes(builder, |store, actor, args: EvidenceArgs| {
        store.evidence(actor, args.node, &args.items)
    })?;
    write(
        "research_merge",
        "Fold duplicate `node`, of any kind but a finding, into `into`, a node of its kind: its edges move to `into`",
    )
    .writes(builder, |store, actor, merge: Merge| store.merge(actor, &merge))?;
    Tool {
        documented: Documented::Described,
        ..write(
        "research_set_status",
        "Decide a premise, judge a flaw, mark a path swept or unswept, mark a state `checked` across calls, mark a component `inventoried`, or retract a state, path or component recorded in error: it then stands in no work or count until marked `recorded` (a path `unswept`) again. `{record: {kind: \"path\", id, status: \"swept\"}, note}`. A `checked` state names in `rests_on` the complete set of premises its clearing relies on, replacing the previous set: `{record: {kind: \"state\", id, status: \"checked\", rests_on: [premise ids]}, note}`; one that only checks rest on is settled only once disputed, and one failing or contradicted owes the check again\n\nResult: `JobView<{status: where it stands after the mark, proposed?: a status given outside the work that decides it, owed: [phases still to work it; only one you began is yours], leftover?: [input states left to a component's look]}>`",
    )
    }
    .writes(builder, |store, actor, args: SetStatusArgs| store.set_status(actor, args.record, &args.note))?;
    write(
        "research_assess",
        "Record a candidate's CVSS vector, which the store scores: never compute a score",
    )
    .writes(builder, |store, actor, args: AssessArgs| {
        store.assess(actor, args.candidate, args.vector, &args.note)
    })?;
    write(
        "research_environment",
        "Record a running instance, for one candidate or any: how to work in it, and the interfaces it serves. The result is its environment id",
    )
    .writes(builder, |store, actor, environment: NewEnvironment| store.environment(actor, &environment))?;
    Tool {
        requires: &[Coordinate.capability()],
        ..write(
            "research_revision",
            "Record which revision of the target the run examines from now on. The result is its event id",
        )
    }
    .writes(builder, |store, actor, args: RevisionArgs| store.examined(actor, &args.revision))?;
    Tool {
        requires: &[Coordinate.capability()],
        ..write(
            "research_answer",
            "Answer the user's request at the top of the run's report, replacing your last answer. The result is its event id",
        )
    }
    .writes(builder, |store, actor, args: AnswerArgs| store.answer(actor, &args.answer))?;
    // A verdict judges research, so it needs both authorities; a test needs its own, so an
    // agent that tests and records what it observes never decides verdicts.
    Tool {
        requires: &[Research.capability(), Verdict.capability()],
        ..write("research_verdict", "Record a candidate's review verdict")
    }
    .writes(builder, |store, actor, args: VerdictArgs| {
        store.verdict(actor, args.candidate, args.verdict, &args.note)
    })?;
    // A test's artifacts are hashed on the session's root.
    Tool {
        requires: &[Test.capability()],
        ..write(
            "research_test",
            "Record a candidate's test. The result is its test id",
        )
    }
    .register(builder, |store, context, test: NewTest| async move {
        let digests = files::digests(context.root()?, store.id(), &test.artifacts);
        let digests = unless_cancelled(&context, digests).await?;
        let writer = store.clone();
        let record = move || writer.record_test(context.agent(), &test, &digests);
        store.writing(record).await.map_err(ToolError::failed)
    })?;
    Tool {
        requires: &[Verdict.capability(), Capability::Write],
        ..write(
            "research_report",
            "Write up a root flaw's finding in markdown, replacing its last write-up. The result is its finding id",
        )
    }
    .writes(builder, |store, actor, finding: NewFinding| store.report(actor, &finding))
}

/// What `work` on the session's root comes to, unless its call is cancelled first: the
/// work is then given up where it stands, with whatever it had asked of the root done.
async fn unless_cancelled<T>(
    context: &ToolContext,
    work: impl Future<Output = Result<T, ToolError>>,
) -> Result<T, ToolError> {
    tokio::select! {
        done = work => done,
        () = context.cancelled() => Err(ToolError::cancelled()),
    }
}
