//! The Research tab's record sections: what the run holds of each kind, the first of them
//! once a section is open, and the full record once the viewer opens it.
use std::fmt::Display;

use chrono::{DateTime, Utc};
use skyhook_display::Direction;
use skyhook_display::job::JobState;
use skyhook_display::product::page::{
    Align, Block, Cell, Column, Detail, Disclosed, Page, Record, RecordDetail, RecordKey, Section,
    SectionKey, SortKind, Tone,
};

use super::words;
use crate::cvss::Severity;
use crate::store::{
    Assessed, Behind, CandidateView, ConfidenceTier, Currency, EventId, EvidenceView, FlawStatus,
    GroupMember, LastTask, ListedTask, LiveInput, NodeId, NodeKind, NodeOrder, NodeStatus,
    NodeView, OpenTest, Owing, PathStatus, PremiseRef, PremiseStatus, Proposal, RecordStatus,
    RunState, ShelfRow, StateScoped, Status, Store, TaskDetail, TaskId, TaskOrder,
};

type Result<T> = std::result::Result<T, crate::store::Error>;

#[derive(Clone, Copy)]
enum ShelfKind {
    Nodes(NodeKind),
    Tasks,
}

/// The kinds of record the tab lists, in reading order, with their sections' keys and titles.
const SHELVES: [(ShelfKind, &str, &str); 8] = [
    (ShelfKind::Tasks, "tasks", "Tasks"),
    (
        ShelfKind::Nodes(NodeKind::Candidate),
        "candidates",
        "Candidates",
    ),
    (ShelfKind::Nodes(NodeKind::Finding), "findings", "Findings"),
    (ShelfKind::Nodes(NodeKind::Path), "paths", "Paths"),
    (ShelfKind::Nodes(NodeKind::Flaw), "flaws", "Flaws"),
    (ShelfKind::Nodes(NodeKind::Premise), "premises", "Premises"),
    (
        ShelfKind::Nodes(NodeKind::Component),
        "components",
        "Components",
    ),
    (ShelfKind::Nodes(NodeKind::State), "states", "States"),
];

impl ShelfKind {
    fn columns(self) -> Vec<Column> {
        match self {
            Self::Tasks => headings(TASK_FIELDS),
            Self::Nodes(kind) => headings(node_fields(kind)),
        }
    }

    /// Read just the detail of a record on the previous page. Its key came from
    /// `record`, not from the viewer's disclosure, which can name arbitrary keys.
    fn detail(self, store: &Store, key: &RecordKey, limit: usize) -> Result<RecordDetail> {
        let id: i64 = key.0.parse().expect("record keys are decimal row ids");
        match self {
            Self::Tasks => task_detail(store, TaskId::try_from(id)?, limit),
            Self::Nodes(kind) => {
                let node = NodeId::try_from(id)?;
                let behind = match kind {
                    NodeKind::Candidate => store.behind(&[node])?.remove(&node),
                    _ => None,
                };
                node_record_detail(store, kind, node, behind)
            }
        }
    }
}

/// A section's column: its heading, its [`Column::priority`], what the store orders the rows
/// by where the column sorts them, and the cell it shows of each of its rows, so a section's
/// columns, its records' cells and its orders come from one list.
type ColumnOf<R, O> = (&'static str, u8, Option<O>, fn(&mut R) -> Cell);

/// An order the store reads a section's rows in, as its column says it sorts.
trait Order: Copy {
    fn kind(self) -> SortKind;
}

impl Order for NodeOrder {
    fn kind(self) -> SortKind {
        match self {
            Self::Id | Self::Score | Self::Owes | Self::LastTask => SortKind::Number,
            Self::Title | Self::Status => SortKind::Text,
        }
    }
}

impl Order for TaskOrder {
    fn kind(self) -> SortKind {
        match self {
            Self::Id => SortKind::Number,
            Self::Status => SortKind::Text,
            Self::When => SortKind::Time,
        }
    }
}

fn headings<R, O: Order>(fields: &[ColumnOf<R, O>]) -> Vec<Column> {
    (fields.iter())
        .map(|(title, priority, order, _)| Column {
            title: (*title).to_owned(),
            priority: *priority,
            align: Align::Left,
            sort: order.map(Order::kind),
        })
        .collect()
}

fn cells<R, O>(fields: &[ColumnOf<R, O>], mut row: R) -> Vec<Cell> {
    fields
        .iter()
        .map(|(_, _, _, cell)| cell(&mut row))
        .collect()
}

/// The order `open` reads section `key` in, of those its `fields` sort by.
fn order<R, O: Order>(
    fields: &[ColumnOf<R, O>],
    open: &Disclosed,
    key: &SectionKey,
) -> Option<(O, Direction)> {
    let (column, direction) = open.sort(key)?;
    Some((fields.get(column)?.2?, direction))
}

type TaskColumn = ColumnOf<ListedTask, TaskOrder>;
type NodeColumn = ColumnOf<NodeRow, NodeOrder>;

/// A task's columns; a live task's are pinned above those that ended, whatever the order.
const TASK_FIELDS: &[TaskColumn] = &[
    ("ID", 0, Some(TaskOrder::Id), |listed| id(listed.task.id)),
    ("Phase", 0, None, |listed| words(listed.task.phase).into()),
    ("Status", 0, Some(TaskOrder::Status), |listed| {
        job_state(listed.task.state)
    }),
    ("Start/end (UTC)", 1, Some(TaskOrder::When), |listed| {
        at(listed.task.ended.unwrap_or(listed.task.began))
    }),
    // The first few subjects and how many more there are: the opened record lists them all,
    // and a cell as long as a bundle's list would cost every row its column.
    ("Item IDs", 3, None, |listed| {
        let subjects = &listed.task.subjects;
        let shown = ids(subjects.iter().take(3));
        match subjects.len().saturating_sub(3) {
            0 => shown.into(),
            more => format!("{shown} +{more}").into(),
        }
    }),
    // The brief's first line; the brief runs long, so it comes last, where the row's remaining
    // width clips it.
    ("Brief", 0, None, |listed| {
        listed.brief.take().map_or_else(dash, Cell::from)
    }),
];

/// A node's row, with the open test, the assessment and what a candidate waits behind.
struct NodeRow {
    row: ShelfRow,
    test: Option<OpenTest>,
    assessed: Option<Assessed>,
    behind: Option<Behind>,
}

const NODE_ID: NodeColumn = ("ID", 0, Some(NodeOrder::Id), |node| id(node.row.node.id));
const NODE_STATUS: NodeColumn = ("Status", 0, Some(NodeOrder::Status), |node| {
    let currency = node
        .assessed
        .map_or(Currency::Current, |assessed| assessed.currency);
    let cell =
        (node.row.node.status).map_or_else(dash, |status| standing(status, node.test, currency));
    match node.behind {
        Some(Behind::Noted { lead }) => Cell::new(format!("{} ↑{lead}", cell.text), cell.tone),
        _ => cell,
    }
});
const NODE_OWES: NodeColumn = ("Work left", 1, Some(NodeOrder::Owes), |node| {
    let cell = owing(&node.row.owing);
    let lead = match node.behind {
        Some(Behind::Test { lead } | Behind::PremiseTest { lead, .. }) => lead,
        _ => return cell,
    };
    let waiting = format!("test ↑{lead}");
    match node.row.owing.is_empty() {
        true => Cell::new(waiting, Tone::Muted),
        false => Cell::new(format!("{}, {waiting}", cell.text), cell.tone),
    }
});
const NODE_LAST: NodeColumn = ("Last task", 2, Some(NodeOrder::LastTask), |node| {
    last_task(node.row.last)
});
const NODE_TITLE: NodeColumn = ("Title", 0, Some(NodeOrder::Title), |node| {
    std::mem::take(&mut node.row.node.title).into()
});
const NODE_SCORE: NodeColumn = ("CVSS", 0, Some(NodeOrder::Score), |node| {
    (node.assessed).map_or_else(dash, |assessed| {
        score(assessed.vector.severity(), assessed.vector.score())
    })
});

/// The columns of a section of `kind`'s nodes; a finding has no standing or work of its own,
/// and a candidate leads with its score.
fn node_fields(kind: NodeKind) -> &'static [NodeColumn] {
    match kind {
        NodeKind::Finding => &[NODE_ID, NODE_TITLE],
        NodeKind::Candidate => &[
            NODE_ID,
            NODE_SCORE,
            NODE_STATUS,
            NODE_OWES,
            NODE_LAST,
            NODE_TITLE,
        ],
        _ => &[NODE_ID, NODE_STATUS, NODE_OWES, NODE_LAST, NODE_TITLE],
    }
}

/// A rating's colour: critical red, high orange, medium yellow.
fn rated(severity: Severity) -> Tone {
    match severity {
        Severity::Critical => Tone::Error,
        Severity::High => Tone::Caution,
        Severity::Medium => Tone::Warning,
        Severity::Low => Tone::Normal,
        Severity::None => Tone::Muted,
    }
}

/// A score in bold, coloured by its rating.
fn score(severity: Severity, score: f64) -> Cell {
    Cell::new(format!("{score:.1}"), rated(severity)).strong()
}

/// Every section in reading order, with records and detail for what `open` shows; a
/// candidate with an open test shows it as proving, or abandoned once its job ended.
pub(crate) fn sections(
    store: &Store,
    state: &RunState,
    open: &Disclosed,
    previous: Option<(&Disclosed, &Page)>,
) -> Result<Vec<Block>> {
    let work = &state.facts.summary;
    let mut blocks = Vec::with_capacity(SHELVES.len());
    for (shelf, key, title) in SHELVES {
        let key = SectionKey::new(key);
        if let Some((before, page)) = previous
            && open.limit(&key) == before.limit(&key)
            && open.sort(&key) == before.sort(&key)
            && let Some(section) = page.blocks.iter().find_map(|block| match block {
                Block::Section(section) if section.key == key => Some(section),
                _ => None,
            })
        {
            let mut section = section.clone();
            if !open.same_section(before, &key) {
                for record in &mut section.records {
                    let shown = open.detail(&key, &record.key);
                    if shown != before.detail(&key, &record.key) {
                        record.detail = shown
                            .map(|limit| shelf.detail(store, &record.key, limit))
                            .transpose()?;
                    }
                }
            }
            blocks.push(Block::Section(section));
            continue;
        }
        let summary = match shelf {
            ShelfKind::Nodes(kind) => work.owing(kind),
            ShelfKind::Tasks => None,
        };
        let summary = summary.map(|owed| Cell::new(format!("{owed} pending"), Tone::Muted));
        let (total, records) = match (shelf, open.limit(&key)) {
            (ShelfKind::Tasks, limit) => (
                state.coverage.tasks.values().sum(),
                limit
                    .map(|limit| tasks(store, &key, limit, open))
                    .transpose()?,
            ),
            (ShelfKind::Nodes(kind), Some(limit)) => {
                let order = order(node_fields(kind), open, &key);
                let read = store.shelf(work, (kind, order), limit)?;
                let behind = match kind {
                    NodeKind::Candidate => {
                        let ids: Vec<NodeId> = read.rows.iter().map(|row| row.node.id).collect();
                        store.behind(&ids)?
                    }
                    _ => Default::default(),
                };
                let assessments = read.assessed;
                let records = (read.rows.into_iter())
                    .map(|row| {
                        let id = row.node.id;
                        let extra = (assessments.get(&id).copied(), behind.get(&id).copied());
                        node_record(store, (&key, kind), (row, extra), open, &state.open_tests)
                    })
                    .collect::<Result<_>>()?;
                (read.total, Some(records))
            }
            (ShelfKind::Nodes(kind), None) => (store.shelf_total(kind)?, None),
        };
        blocks.push(Block::Section(Section {
            key,
            title: title.to_owned(),
            summary,
            total,
            columns: shelf.columns(),
            records: records.unwrap_or_default(),
        }));
    }
    Ok(blocks)
}

/// A record keyed by `id`, with its detail while it is open.
fn record(
    section: &SectionKey,
    id: impl Display,
    cells: Vec<Cell>,
    open: &Disclosed,
    detail: impl FnOnce(usize) -> Result<RecordDetail>,
) -> Result<Record> {
    let key = RecordKey(id.to_string());
    let detail = (open.detail(section, &key)).map(detail).transpose()?;
    Ok(Record { key, cells, detail })
}

fn node_record(
    store: &Store,
    (section, kind): (&SectionKey, NodeKind),
    (row, (assessed, behind)): (ShelfRow, (Option<Assessed>, Option<Behind>)),
    open: &Disclosed,
    tests: &[OpenTest],
) -> Result<Record> {
    let node = row.node.id;
    let test = (tests.iter())
        .find(|test| NodeId::from(test.candidate) == node)
        .copied();
    let row = NodeRow {
        row,
        test,
        assessed,
        behind,
    };
    let cells = cells(node_fields(kind), row);
    record(section, node, cells, open, |_| {
        node_record_detail(store, kind, node, behind)
    })
}

fn node_record_detail(
    store: &Store,
    kind: NodeKind,
    node: NodeId,
    behind: Option<Behind>,
) -> Result<RecordDetail> {
    let mut lines = node_detail(&store.node(node)?);
    if kind == NodeKind::Candidate {
        lines.extend(group_detail(&store.root_group(node)?, behind));
    }
    Ok(lines.into())
}

fn tasks(
    store: &Store,
    section: &SectionKey,
    limit: usize,
    open: &Disclosed,
) -> Result<Vec<Record>> {
    let order = order(TASK_FIELDS, open, section);
    (store.tasks(order, limit)?.into_iter())
        .map(|listed| {
            let task = listed.task.id;
            let cells = cells(TASK_FIELDS, listed);
            record(section, task, cells, open, |events| {
                task_detail(store, task, events)
            })
        })
        .collect()
}

/// A task's subjects in full, its brief, its child's reply, and the first `events` records its
/// child made.
fn task_detail(store: &Store, task: TaskId, events: usize) -> Result<RecordDetail> {
    let TaskDetail {
        task,
        brief,
        reply,
        events,
        more,
        ..
    } = store.task(task, events)?;
    let mut lines = vec![
        line("item IDs", vec![ids(task.subjects.iter()).into()]),
        line("brief", vec![brief.map_or_else(dash, Cell::from)]),
        line(
            "reply",
            vec![reply.map_or_else(|| Cell::new("none", Tone::Muted), Cell::from)],
        ),
    ];
    lines.extend(listed(
        "records",
        events.into_iter().map(|event| {
            let nodes = ids(event.nodes.iter().map(|mark| mark.node));
            let mut cells = vec![
                at(event.at),
                Cell::new(words(event.kind), Tone::Accent),
                Cell::new(nodes, Tone::Muted),
            ];
            cells.extend(event.note.map(Cell::from));
            cells
        }),
    ));
    Ok(RecordDetail { lines, more })
}

/// A node's body, its own fields and its neighbours.
fn node_detail(view: &NodeView) -> Vec<Detail> {
    let head = view.head();
    let mut lines = vec![line("description", vec![head.body.clone().into()])];
    if let Some(into) = head.merged_into {
        lines.push(line("merged into", vec![id(into)]));
    }
    match view {
        NodeView::Component(component) => {
            lines.push(line(
                "status",
                vec![
                    record_status(component.status),
                    match component.in_scope {
                        true => "in scope".into(),
                        false => Cell::new("outside scope", Tone::Muted),
                    },
                ],
            ));
            lines.extend(
                (component.inventoried).map(|look| stands("inventoried", look.event, look.current)),
            );
            lines.push(line("files", vec![component.files.join(" ").into()]));
            lines.push(line(
                "paths",
                vec![ids(component.paths.iter().map(|p| p.id)).into()],
            ));
            lines.extend(listed(
                "flaws",
                (component.flaws.iter()).map(|flaw| vec![id(flaw.id), flaw_status(flaw.status)]),
            ));
        }
        NodeView::Path(path) => {
            lines.push(line("status", vec![path_status(path.status)]));
            for (label, steps) in [("before entry", &path.ahead), ("steps", &path.steps)] {
                lines.extend(listed(
                    label,
                    (steps.iter().enumerate()).map(|(index, step)| {
                        vec![
                            Cell::new(format!("{}.", index + 1), Tone::Muted),
                            id(step.component.id),
                            step.location
                                .as_ref()
                                .map_or_else(dash, |at| at.to_string().into()),
                            step.note.clone().into(),
                        ]
                    }),
                ));
            }
            lines.extend(listed(
                "states",
                (path.states.iter()).map(|state| {
                    vec![
                        id(state.id),
                        words(state.access).into(),
                        state.location.to_string().into(),
                    ]
                }),
            ));
            lines.extend(premises("premises", &path.premises));
            lines.extend(listed(
                "candidates",
                (path.candidates.iter()).map(|c| vec![id(c.id), status(c.status)]),
            ));
        }
        NodeView::State(state) => {
            lines.push(line(
                "status",
                vec![
                    record_status(state.status),
                    words(state.scope.kind()).into(),
                ],
            ));
            if let StateScoped::Input(LiveInput { read: Some(input) }) = &state.scope {
                lines.push(line("read at", vec![input.location.to_string().into()]));
                lines.push(line("trust", vec![words(input.trust).into()]));
            }
            lines.extend(listed(
                "accesses",
                (state.accesses.iter()).map(|access| {
                    vec![
                        id(access.path.id),
                        words(access.access).into(),
                        access.location.to_string().into(),
                    ]
                }),
            ));
            lines.extend(listed(
                "affected by",
                (state.flaws.iter()).map(|flaw| vec![id(flaw.id), flaw_status(flaw.status)]),
            ));
            lines.extend(
                (state.check.as_ref()).map(|check| stands("checked", check.event, check.current)),
            );
        }
        NodeView::Premise(premise) => {
            lines.push(line(
                "status",
                vec![
                    premise_status(premise.status),
                    words(premise.scope).into(),
                    match premise.disputed {
                        true => Cell::new("disputed", Tone::Warning),
                        false => dash(),
                    },
                ],
            ));
            lines.extend((premise.proposed.as_ref()).map(|p| proposed(premise_status(p.value), p)));
            if let Some(location) = &premise.location {
                lines.push(line("location", vec![location.to_string().into()]));
            }
            lines.push(line(
                "flaws",
                vec![ids(premise.flaws.iter().map(|f| f.id)).into()],
            ));
            lines.push(line(
                "paths",
                vec![ids(premise.paths.iter().map(|p| p.id)).into()],
            ));
        }
        NodeView::Flaw(flaw) => {
            lines.push(line(
                "location",
                vec![id(flaw.component.id), flaw.location.to_string().into()],
            ));
            lines.push(line(
                "status",
                vec![
                    flaw_status(flaw.status),
                    flaw.cwe
                        .map_or_else(dash, |cwe| format!("CWE-{cwe}").into()),
                ],
            ));
            lines.extend((flaw.proposed.as_ref()).map(|p| proposed(flaw_status(p.value), p)));
            lines.extend(premises("premises", &flaw.premises));
            lines.push(line(
                "affected states",
                vec![ids(flaw.states.iter().map(|s| s.id)).into()],
            ));
            lines.push(line(
                "candidates",
                vec![ids(flaw.candidates.iter().map(|c| c.id)).into()],
            ));
            if let Some(finding) = flaw.finding {
                lines.push(line("finding", vec![id(finding)]));
            }
        }
        NodeView::Candidate(candidate) => lines.extend(candidate_detail(candidate)),
        NodeView::Finding(finding) => {
            lines.push(line(
                "report",
                vec![match finding.current {
                    true => Cell::new("current", Tone::Success),
                    false => Cell::new("stale", Tone::Warning),
                }],
            ));
            lines.push(line("root flaw", vec![id(finding.root.id)]));
            lines.extend(listed(
                "scenarios",
                (finding.scenarios.iter()).map(|scenario| {
                    vec![
                        id(scenario.candidate.id),
                        status(scenario.candidate.status),
                        words(scenario.severity).into(),
                        scenario
                            .confidence
                            .map_or_else(dash, |tier| words(tier).into()),
                    ]
                }),
            ));
        }
    }
    lines.extend(evidence(&head.evidence));
    if !head.tasks.is_empty() {
        lines.push(line("tasks", vec![ids(head.tasks.iter()).into()]));
    }
    lines
}

/// A candidate's root group, most severe first, and what it waits behind.
fn group_detail(members: &[GroupMember], behind: Option<Behind>) -> Vec<Detail> {
    let member = |member: &GroupMember| {
        let severity = member
            .severity
            .map_or_else(|| "unassessed".to_owned(), words);
        let state = match member.confidence {
            Some(tier @ ConfidenceTier::Demonstrated) => words(tier),
            _ => words(member.state),
        };
        format!("#{} {severity}, {state}", member.candidate)
    };
    let mut lines = vec![line(
        "root group",
        vec![
            members
                .iter()
                .map(member)
                .collect::<Vec<_>>()
                .join(" · ")
                .into(),
        ],
    )];
    let waiting = match behind {
        Some(Behind::Noted { lead }) => Some(format!("#{lead} reports this root flaw")),
        Some(Behind::Test { lead }) => Some(format!("#{lead} is tested first in this group")),
        Some(Behind::PremiseTest { lead, premise }) => {
            Some(format!("#{lead} is tested first for premise #{premise}"))
        }
        None => None,
    };
    lines.extend(waiting.map(|text| line("priority", vec![text.into()])));
    lines
}

fn candidate_detail(candidate: &CandidateView) -> Vec<Detail> {
    let mut lines = vec![line(
        "status",
        vec![
            status(candidate.status),
            candidate
                .confidence
                .map_or_else(dash, |tier| words(tier).into()),
        ],
    )];
    for (position, action) in candidate.actions.iter().enumerate() {
        lines.push(Detail {
            label: (position == 0).then(|| "actions".to_owned()),
            cells: vec![
                Cell::new(format!("{}.", position + 1), Tone::Muted),
                id(action.path.id),
                action.path.title.clone().into(),
            ],
        });
        lines.extend(premises("", &action.premises));
    }
    for (position, link) in candidate.chain.iter().enumerate() {
        lines.push(Detail {
            label: (position == 0).then(|| "chain".to_owned()),
            cells: vec![
                Cell::new(format!("{}.", position + 1), Tone::Muted),
                id(link.flaw.id),
                flaw_status(link.flaw.status),
                link.flaw.title.clone().into(),
            ],
        });
        lines.extend(premises("", &link.premises));
    }
    let stale = |current: bool| (!current).then(|| Cell::new("stale", Tone::Warning));
    if let Some(assessment) = &candidate.assessment {
        let mut cells = vec![
            Cell::new(words(assessment.severity), rated(assessment.severity)).strong(),
            score(assessment.severity, assessment.score),
            Cell::new(assessment.vector.clone(), Tone::Muted),
        ];
        cells.extend(stale(assessment.current));
        lines.push(line("assessed", cells));
        lines.extend(
            assessment
                .note
                .clone()
                .map(|note| line("", vec![note.into()])),
        );
    }
    lines.extend((candidate.proposed_assessment.as_ref()).map(|p| {
        let value = format!("{} {:.1}", words(p.value.severity), p.value.score);
        proposed(Cell::new(value, rated(p.value.severity)), p)
    }));
    if let Some(verdict) = &candidate.verdict {
        let mut cells = vec![words(verdict.verdict).into()];
        cells.extend(stale(verdict.current));
        cells.extend(verdict.note.clone().map(Cell::from));
        lines.push(line("verdict", cells));
    }
    lines.extend((candidate.proposed_verdict.as_ref()).map(|p| proposed(words(p.value).into(), p)));
    lines.extend(listed(
        "tests",
        (candidate.tests.iter()).map(|test| {
            let mut cells = vec![id(test.id), words(test.result).into()];
            cells.extend(test.note.clone().map(Cell::from));
            cells
        }),
    ));
    lines.push(line(
        "environments",
        vec![ids(candidate.environments.iter().map(|e| e.id)).into()],
    ));
    lines
}

fn premises(label: &str, premises: &[PremiseRef]) -> Vec<Detail> {
    listed(
        label,
        (premises.iter()).map(|premise| {
            vec![
                id(premise.id),
                premise_status(premise.status),
                Cell::new(words(premise.scope), Tone::Muted),
                premise.title.clone().into(),
            ]
        }),
    )
}

fn evidence(evidence: &[EvidenceView]) -> Vec<Detail> {
    listed(
        "evidence",
        (evidence.iter()).map(|item| {
            vec![
                Cell::new(words(item.stance), Tone::Muted),
                item.location
                    .as_ref()
                    .map_or_else(dash, |at| at.to_string().into()),
                item.note.clone().into(),
            ]
        }),
    )
}

/// A result its phase has yet to decide: its value, then the event, task and agent recording it.
fn proposed<T>(value: Cell, proposal: &Proposal<T>) -> Detail {
    let mut cells = vec![value, id(proposal.event)];
    cells.extend(proposal.task.map(id));
    cells.push(Cell::new(proposal.agent.to_string(), Tone::Muted));
    line("proposed", cells)
}

fn line(label: &str, cells: Vec<Cell>) -> Detail {
    Detail {
        label: (!label.is_empty()).then(|| label.to_owned()),
        cells,
    }
}

/// One line per item, the first labelled.
fn listed(label: &str, items: impl Iterator<Item = Vec<Cell>>) -> Vec<Detail> {
    (items.enumerate())
        .map(|(index, cells)| Detail {
            label: (index == 0 && !label.is_empty()).then(|| label.to_owned()),
            cells,
        })
        .collect()
}

/// A result recorded by `event`, and whether it stands.
fn stands(label: &str, event: EventId, current: bool) -> Detail {
    line(
        label,
        vec![
            id(event),
            match current {
                true => Cell::new("current", Tone::Success),
                false => Cell::new("stale", Tone::Warning),
            },
        ],
    )
}

fn dash() -> Cell {
    Cell::new("—", Tone::Muted)
}

fn id(id: impl Display) -> Cell {
    Cell::new(format!("#{id}"), Tone::Muted)
}

fn ids(ids: impl Iterator<Item = impl Display>) -> String {
    let ids: Vec<String> = ids.map(|id| format!("#{id}")).collect();
    match ids.is_empty() {
        true => "—".to_owned(),
        false => ids.join(" "),
    }
}

fn at(at: DateTime<Utc>) -> Cell {
    Cell::new(at.format("%Y-%m-%d %H:%M").to_string(), Tone::Muted)
}

/// The phases a node owes now: at work, or exhausted until what it rests on changes.
fn owing(owing: &[Owing]) -> Cell {
    if owing.is_empty() {
        return dash();
    }
    let text: Vec<String> = (owing.iter())
        .map(|owing| match owing.exhausted {
            true => format!("{} (out of retries)", owing.phase),
            false => owing.phase.to_string(),
        })
        .collect();
    let tone = match owing.iter().any(|owing| owing.exhausted) {
        true => Tone::Warning,
        false => Tone::Accent,
    };
    Cell::new(text.join(", "), tone)
}

/// A job's state: live is at work, completed succeeded, any other end fell short.
fn job_state(state: JobState) -> Cell {
    let tone = match state {
        JobState::Completed => Tone::Success,
        state if state.is_terminal() => Tone::Warning,
        _ => Tone::Accent,
    };
    Cell::new(words(state), tone)
}

/// A node's latest task, by its id, phase and its job's state.
fn last_task(task: Option<LastTask>) -> Cell {
    task.map_or_else(dash, |task| {
        let cell = job_state(task.state);
        Cell::new(
            format!("#{} {} {}", task.id, task.phase, cell.text),
            cell.tone,
        )
    })
}

/// A node's own status; a candidate shows the group its results last left it in, marked stale
/// while one of them no longer stands, and an open test as proving, or abandoned once its job
/// ended.
fn standing(status: NodeStatus, test: Option<OpenTest>, currency: Currency) -> Cell {
    match (status, test) {
        (NodeStatus::Candidate(status), Some(test)) => {
            let (note, tone) = match test.live {
                true => ("under test", Tone::Accent),
                false => ("unfinished test", Tone::Warning),
            };
            Cell::new(format!("{} ({note})", words(status)), tone)
        }
        (NodeStatus::Candidate(candidate), None) => match currency {
            Currency::Current => self::status(candidate),
            Currency::Stale => {
                let group = self::status(candidate);
                Cell::new(format!("{} (stale)", group.text), group.tone)
            }
        },
        (NodeStatus::Record(status), _) => record_status(status),
        (NodeStatus::Path(path), _) => path_status(path),
        (NodeStatus::Premise(premise), _) => premise_status(premise),
        (NodeStatus::Flaw(flaw), _) => flaw_status(flaw),
    }
}

fn status(status: Status) -> Cell {
    let tone = match status {
        Status::Validated | Status::Noted => Tone::Success,
        Status::Shortlisted => Tone::Accent,
        Status::Conditional | Status::Unproven => Tone::Warning,
        Status::Identified
        | Status::BelowThreshold
        | Status::Disproved
        | Status::Excluded
        | Status::Merged => Tone::Muted,
    };
    Cell::new(words(status), tone)
}

fn record_status(status: RecordStatus) -> Cell {
    let tone = match status {
        RecordStatus::Recorded => Tone::Normal,
        RecordStatus::Retracted => Tone::Muted,
    };
    Cell::new(words(status), tone)
}

fn path_status(status: PathStatus) -> Cell {
    let tone = match status {
        PathStatus::Swept => Tone::Success,
        PathStatus::Unswept => Tone::Accent,
        PathStatus::Retracted => Tone::Muted,
    };
    Cell::new(words(status), tone)
}

fn premise_status(status: PremiseStatus) -> Cell {
    let tone = match status {
        PremiseStatus::Holds => Tone::Success,
        PremiseStatus::Fails => Tone::Warning,
        PremiseStatus::Undecided => Tone::Accent,
    };
    Cell::new(words(status), tone)
}

fn flaw_status(status: FlawStatus) -> Cell {
    let tone = match status {
        FlawStatus::Suspected => Tone::Accent,
        FlawStatus::Confirmed | FlawStatus::Refuted => Tone::Muted,
    };
    Cell::new(words(status), tone)
}

#[cfg(test)]
mod tests {
    use skyhook_display::product::page::Toggle;

    use super::*;
    use crate::store::{
        Begin, Edge, Listed, PremiseScope, Verdict,
        tests::{
            HIGH, assess, begun, component, edit, fixture, job_state as set_job, path, premise,
            review_at, scenario, sweep, unlooked, write_up,
        },
    };

    fn section<'a>(blocks: &'a [Block], key: &'static str) -> &'a Section {
        (blocks.iter())
            .find_map(|block| match block {
                Block::Section(section) if section.key == SectionKey::new(key) => Some(section),
                _ => None,
            })
            .unwrap()
    }

    fn opened(store: &Store, open: &Disclosed) -> Vec<Block> {
        sections(store, &store.run_state().unwrap(), open, None).unwrap()
    }

    /// Sections are read only while open: an open section lists its most relevant records first,
    /// a validated candidate before an unassessed one, a stale result in its group marked stale,
    /// with detail for the record opened, marking a result that no longer stands, and a
    /// closed one only its total. A candidate's second column is its score in bold, coloured by
    /// its rating, as its rating and score are where it is opened; an unassessed one shows none.
    #[test]
    fn open_sections_list_records_in_order_with_detail_for_open_records() {
        let (_session, store, actor) = fixture();
        let [first, second] = ["decoder", "parser"].map(|name| scenario(&store, &actor, name));
        review_at(&store, second.candidate, HIGH, Verdict::Validated);
        let rests = Edge::FlawPremise {
            flaw: second.flaw,
            premise: premise(&store, &actor, PremiseScope::Code),
        };
        store.relink(&actor, &[rests], &[]).unwrap();
        let candidates = SectionKey::new("candidates");
        let mut open = Disclosed::default();
        open.apply(&Toggle::Section(candidates.clone()));
        let state = store.run_state().unwrap();
        let listed = Page {
            blocks: sections(&store, &state, &open, None).unwrap(),
        };
        let mut expanded = open.clone();
        expanded.apply(&Toggle::Record(
            candidates,
            RecordKey(second.candidate.to_string()),
        ));
        let page = Page {
            blocks: sections(&store, &state, &expanded, Some((&open, &listed))).unwrap(),
        };
        assert_eq!(
            page.blocks,
            sections(&store, &state, &expanded, None).unwrap()
        );
        assert_eq!(
            sections(&store, &state, &open, Some((&expanded, &page))).unwrap(),
            listed.blocks
        );
        let blocks = page.blocks;
        let section_of_candidates = section(&blocks, "candidates");
        let keys = (section_of_candidates.records.iter()).map(|record| record.key.0.clone());
        assert_eq!(
            Vec::from_iter(keys),
            [second.candidate, first.candidate].map(|id| id.to_string())
        );
        let listing = blocks.iter().filter(|block| match block {
            Block::Section(section) => !section.records.is_empty(),
            _ => true,
        });
        assert_eq!(listing.count(), 1, "only the open section lists records");
        assert_eq!(section_of_candidates.columns[1].title, "CVSS");
        let records = &section_of_candidates.records;
        let scores: Vec<&Cell> = records.iter().map(|record| &record.cells[1]).collect();
        assert_eq!(scores, [&Cell::new("9.3", Tone::Error).strong(), &dash()]);
        assert!(records[1].detail.is_none());
        let status = |record: &Record| record.cells[2].text.clone();
        assert_eq!(
            (status(&records[0]), status(&records[1])),
            ("validated (stale)".to_owned(), "identified".to_owned()),
            "a stale result keeps its group, marked stale; one never assessed is identified"
        );
        let detail = records[0].detail.as_ref().unwrap();
        let labels: Vec<_> = (detail.lines.iter())
            .filter_map(|line| line.label.as_deref())
            .collect();
        let stale = |label: &str| {
            (detail.lines.iter())
                .find(|line| line.label.as_deref() == Some(label))
                .unwrap_or_else(|| panic!("{label} in {labels:?}"))
                .cells
                .iter()
                .any(|cell| cell.text == "stale")
        };
        assert_eq!(
            (stale("assessed"), stale("verdict")),
            (false, true),
            "a premise linked since stales the review's verdict, not its assessment"
        );
        let assessed = (detail.lines.iter())
            .find(|line| line.label.as_deref() == Some("assessed"))
            .unwrap();
        assert_eq!(
            assessed.cells[..2],
            [
                Cell::new("critical", Tone::Error).strong(),
                Cell::new("9.3", Tone::Error).strong()
            ],
            "the opened record shows its rating and score in the rating's colour"
        );
        let flaws = section(&blocks, "flaws");
        assert_eq!(flaws.total, 2);
    }

    /// Open and closed sections count the same records. Every record has one cell per
    /// column, with component and state titles under the title heading.
    #[test]
    fn records_fill_their_sections_columns() {
        let (_session, store, actor) = fixture();
        let scenario = scenario(&store, &actor, "decoder");
        write_up(&store, &actor, scenario.flaw, "overflow");
        let sweep = Begin::Sweep(Listed::of([scenario.path]));
        let (_, ended, _) = begun(&store, &sweep);
        set_job(&store, ended, JobState::Completed);
        begun(&store, &sweep);
        for scope in [PremiseScope::Code, PremiseScope::Deployment] {
            premise(&store, &actor, scope);
        }
        let mut open = Disclosed::default();
        for (_, key, _) in SHELVES {
            open.apply(&Toggle::Section(SectionKey::new(key)));
        }
        let closed = opened(&store, &Disclosed::default());
        let blocks = opened(&store, &open);
        for (_, key, title) in SHELVES {
            let total = section(&closed, key).total;
            let section = section(&blocks, key);
            assert_eq!(section.total, total, "{title}");
            assert_eq!(section.records.len() as u64, total, "{title}");
            let widths: Vec<usize> = (section.records.iter())
                .map(|record| record.cells.len())
                .collect();
            assert!(
                !widths.is_empty() && widths.iter().all(|width| *width == section.columns.len()),
                "{title}: {widths:?}"
            );
        }
        for key in ["components", "states"] {
            let section = section(&blocks, key);
            let title = (section.columns.iter())
                .position(|column| column.title == "Title")
                .unwrap();
            assert_eq!(section.records[0].cells[title].text, "decoder");
        }
    }

    /// A sortable column orders its open section's records in place of their relevance: the
    /// candidates sorted by score twice descend, an unassessed one last.
    #[test]
    fn candidates_sorted_by_score_descend() {
        let (_session, store, actor) = fixture();
        let [unassessed, minor, severe] =
            ["a", "b", "c"].map(|name| scenario(&store, &actor, name));
        let medium = "CVSS:4.0/AV:N/AC:L/AT:N/PR:L/UI:N/VC:L/VI:L/VA:N/SC:N/SI:N/SA:N";
        assess(&store, minor.candidate, medium);
        assess(&store, severe.candidate, HIGH);
        let key = SectionKey::new("candidates");
        let score = (node_fields(NodeKind::Candidate).iter())
            .position(|(title, ..)| *title == "CVSS")
            .unwrap();
        let mut open = Disclosed::default();
        open.apply(&Toggle::Section(key.clone()));
        let sort = Toggle::Sort(key, score);
        open.apply(&sort);
        open.apply(&sort);
        let blocks = opened(&store, &open);
        let candidates = section(&blocks, "candidates");
        assert_eq!(candidates.columns[score].sort, Some(SortKind::Number));
        let keys: Vec<_> = (candidates.records.iter())
            .map(|record| record.key.0.clone())
            .collect();
        assert_eq!(
            keys,
            [severe.candidate, minor.candidate, unassessed.candidate].map(|id| id.to_string())
        );
    }

    #[test]
    fn component_detail_tracks_its_scope_and_look() {
        let (_session, store, actor) = fixture();
        let id = component(&store, &actor, "decoder");
        let shows = |text: &str| {
            let lines = node_detail(&store.node(id.into()).unwrap());
            lines
                .iter()
                .any(|line| line.cells.iter().any(|cell| cell.text == text))
        };
        assert!(shows("in scope") && shows("current"));
        let given = serde_json::json!({"in_scope": false, "files": ["decoder/new.c"]});
        edit(&store, &actor, id, given).unwrap();
        assert!(shows("outside scope") && shows("stale"));
    }

    /// Paths list unswept first, each with the work it owes and its latest task; the section
    /// counts those owing work no task of it runs.
    #[test]
    fn paths_list_unswept_first_with_their_work() {
        let (_session, store, actor) = fixture();
        let decoder = component(&store, &actor, "decoder");
        let [first, second, third] =
            ["stream", "file", "pipe"].map(|name| path(&store, &actor, name, &[decoder]));
        sweep(&store, first);
        let (_, _, task) = begun(&store, &Begin::Sweep(Listed::of([second])));
        let mut open = Disclosed::default();
        open.apply(&Toggle::Section(SectionKey::new("paths")));
        let blocks = opened(&store, &open);
        let paths = section(&blocks, "paths");
        assert_eq!(paths.summary, Some(Cell::new("1 pending", Tone::Muted)));
        let rows: Vec<Vec<String>> = (paths.records.iter())
            .map(|record| record.cells.iter().map(|cell| cell.text.clone()).collect())
            .collect();
        assert_eq!(
            rows,
            [
                vec![
                    format!("#{second}"),
                    "unswept".to_owned(),
                    "—".to_owned(),
                    format!("#{task} sweep running"),
                    "file".to_owned()
                ],
                vec![
                    format!("#{third}"),
                    "unswept".to_owned(),
                    "sweep".to_owned(),
                    "—".to_owned(),
                    "pipe".to_owned()
                ],
                vec![
                    format!("#{first}"),
                    "swept".to_owned(),
                    "—".to_owned(),
                    "—".to_owned(),
                    "stream".to_owned()
                ],
            ]
        );

        for (title, kind, [a, b, c]) in [
            // Only the path counted as owed leads, not the one with a sweep in progress.
            ("Work left", SortKind::Number, [third, first, second]),
            ("Status", SortKind::Text, [first, second, third]),
            ("Last task", SortKind::Number, [first, third, second]),
        ] {
            let column = paths
                .columns
                .iter()
                .position(|column| column.title == title)
                .unwrap();
            assert_eq!(paths.columns[column].sort, Some(kind));
            let sort = Toggle::Sort(paths.key.clone(), column);
            for expected in [[a, b, c], [c, b, a]] {
                open.apply(&sort);
                let blocks = opened(&store, &open);
                let keys: Vec<_> = section(&blocks, "paths")
                    .records
                    .iter()
                    .map(|record| record.key.0.clone())
                    .collect();
                assert_eq!(keys, expected.map(|id| id.to_string()), "{title}");
            }
        }
    }

    /// Live tasks stay above ended ones when sorted. Each group defaults to newest first.
    /// An open task shows its subjects in full, its brief, its reply and what its child recorded.
    #[test]
    fn live_tasks_list_above_ended_ones_newest_first() {
        let (_session, store, actor) = fixture();
        let decoder = unlooked(&store, &actor, "decoder");
        let stream = path(&store, &actor, "stream", &[decoder]);
        let more = ["open", "read", "close"].map(|title| path(&store, &actor, title, &[decoder]));
        let bundle = Begin::Sweep(Listed::of([stream, more[0], more[1], more[2]]));
        let work = Begin::Sweep(Listed::of([path(&store, &actor, "lone", &[decoder])]));
        let (_, job, failed) = begun(&store, &work);
        set_job(&store, job, JobState::Failed);
        let (_, _, running) = begun(&store, &bundle);
        let (_, job, cancelled) = begun(&store, &work);
        set_job(&store, job, JobState::Cancelled);
        let key = SectionKey::new("tasks");
        let mut open = Disclosed::default();
        open.apply(&Toggle::Section(key.clone()));
        open.apply(&Toggle::Record(key.clone(), RecordKey(failed.to_string())));
        let blocks = opened(&store, &open);
        let tasks = section(&blocks, "tasks");
        let keys = |tasks: &Section| {
            (tasks.records.iter())
                .map(|record| record.key.0.clone())
                .collect::<Vec<_>>()
        };
        let newest = [running, cancelled, failed].map(|task| task.to_string());
        let oldest = [running, failed, cancelled].map(|task| task.to_string());
        assert_eq!(keys(tasks), newest);
        let subjects = &tasks.records[0].cells[4].text;
        let [first, second, _] = more;
        assert_eq!(*subjects, format!("#{stream} #{first} #{second} +1"));
        assert_eq!(tasks.total, 3);
        let detail = tasks.records[2].detail.as_ref().unwrap();
        let labels: Vec<_> = (detail.lines.iter())
            .filter_map(|line| line.label.as_deref())
            .collect();
        assert_eq!(labels, ["item IDs", "brief", "reply", "records"]);

        // Both jobs ended at the same instant, so task ids break the tie in either direction.
        for kind in [SortKind::Number, SortKind::Time] {
            let column = tasks
                .columns
                .iter()
                .position(|column| column.sort == Some(kind))
                .unwrap();
            let sort = Toggle::Sort(key.clone(), column);
            open.apply(&sort);
            assert_eq!(keys(section(&opened(&store, &open), "tasks")), oldest);
            open.apply(&sort);
            assert_eq!(keys(section(&opened(&store, &open), "tasks")), newest);
        }

        // Status sorts within each group before the page is cut, with task IDs breaking ties.
        let (_, job, retry) = begun(&store, &work);
        set_job(&store, job, JobState::Failed);
        let status = tasks
            .columns
            .iter()
            .position(|column| column.title == "Status")
            .unwrap();
        assert_eq!(tasks.columns[status].sort, Some(SortKind::Text));
        let sort = Toggle::Sort(key.clone(), status);
        for expected in [[running, cancelled, failed], [running, retry, failed]] {
            open.apply(&sort);
            let records = super::tasks(&store, &key, 3, &open).unwrap();
            let ids: Vec<_> = records.into_iter().map(|record| record.key.0).collect();
            assert_eq!(ids, expected.map(|id| id.to_string()));
        }
    }
}
