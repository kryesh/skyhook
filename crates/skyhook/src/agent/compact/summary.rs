//! The compaction summary: its structured continuation's schema and strict parser,
//! the summarizer response assembled from an attempt, and cancellation-safe usage
//! accounting.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{HarnessError, SessionRuntime, TurnContext};
use crate::agent::{CompactionError, turn::Attempted};
use crate::provider::ResponseStream;
use skyhook_display::provider::protocol::{
    AssistantItem, Completion, CutReason, Outcome, ResponseEvent, ResponseSchema, visible_text,
};
use skyhook_display::session::TodoItem;
use skyhook_display::session::{
    AttemptRef, CompactionSummary, Message, SessionEvent, SummarySection, UserPart,
};

impl SessionRuntime {
    /// The summary for the frozen request and the attempt that produced it.
    /// Transient failures do not consume the separate validation budget in
    /// `compact_history`.
    pub(super) async fn summarize(
        &self,
        turn: &mut TurnContext<'_>,
        stream: ResponseStream,
        retry: impl FnMut() -> Result<ResponseStream, HarnessError>,
        current: &mut AttemptRef,
    ) -> Result<Option<(AttemptRef, Continuation)>, HarnessError> {
        let attempted = self.attempt(turn, stream, retry, current, |event| match event {
            ResponseEvent::End(completion) => Some(completion),
            _ => None,
        });
        let (attempt, completion) = match attempted.await? {
            Attempted::Completed(attempt, completion) => (attempt, completion),
            Attempted::Steered => return Ok(None),
            // The round's own failure, which may end the turn, follows it.
            Attempted::Failed(error, record) => {
                self.record_failure(turn.agent, record).await?;
                return Err(error.into());
            }
        };
        if let Some(usage) = SessionEvent::usage(attempt.id.request, attempt.usage) {
            self.store.append(turn.agent.clone(), usage).await?;
        }
        Ok(Some((attempt.id, continuation(&completion)?)))
    }
}

/// Only a cut-off summary is a truncated one, which a fresh summary may complete. A
/// refusal is deterministic for the request, so it fails the round as what it is.
fn continuation(completion: &Completion) -> Result<Continuation, HarnessError> {
    let text = visible_text(completion.items());
    match completion.outcome() {
        Outcome::Answer => {}
        Outcome::Cut(CutReason::Refusal) => {
            return Err(HarnessError::Refused(super::super::turn::refusal_detail(
                &text,
            )));
        }
        Outcome::Cut(CutReason::MaxTokens | CutReason::Incomplete) => {
            return Err(CompactionError::Truncated.into());
        }
        Outcome::ToolUse => return Err(CompactionError::ToolCall.into()),
    }
    Ok(parse_continuation(&text)?)
}

/// Required continuation sections, shared by the response schema and strict parser.
/// Declaration order is generation order: preserve evidence and unfinished work
/// before reconciling todos, then describe how to resume. JSON Schema itself does
/// not constrain property order; supporting providers use serialized schema order.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Summary {
    /// The user's current objective and task scope. Preserve outstanding objectives across parallel workstreams.
    objective: String,
    /// The latest user request, outstanding questions, instructions, corrections, constraints, and approvals. Preserve exact wording where meaning could otherwise change. Distinguish user instructions from agent proposals, quoted material, and automatic notifications.
    user_instructions: Vec<String>,
    /// Applicable restrictions and rules from the user and loaded skills, including earlier rules still in force. Preserve each rule's source, scope, overrides, and exceptions. Distinguish authorized work from work requiring approval.
    session_rules: Vec<String>,
    /// Preserve each existing plan verbatim as one complete array entry, including a proposed plan awaiting approval. In separate entries explain its approval and execution status, amendments, replacements, and canceled steps. Do not create a new plan during compaction.
    plan: Vec<String>,
    /// Important findings and context needed to continue. Clearly distinguish verified observations, working assumptions, hypotheses, and unresolved disagreements. Preserve concrete observations and their sources, not just broad conclusions. Preserve the current understanding without independently reassessing it.
    findings: Vec<String>,
    /// Unresolved questions, blockers, failures, partial work, and dependencies. Include what has already been attempted and its outcome where useful.
    open_issues: Vec<String>,
    /// Relevant running jobs and delegated work: their identifiers, assigned scope, known progress, results still awaited, and any required follow-up. Distinguish observed state from expectations.
    running_work: Vec<String>,
    /// Work already completed, changes made, results delivered, and verification performed with its outcomes and limitations. Tie completion claims to observed results and preserve their scope; attempted reads, directory listings, and truncated output do not establish a complete review. Include enough detail to avoid repeating completed work.
    completed_work: Vec<String>,
    /// Consequential decisions and their reasons, alternatives considered and rejected, and any stated conditions for reconsideration. Preserve decisions from earlier context that remain relevant.
    decisions: Vec<String>,
    /// Important exact outputs or excerpts, commands, errors, file paths, targets, job IDs, URLs, and other references needed to recover details. Explain what each reference provides.
    recovery_details: Vec<String>,
    /// Jobs whose original parameters and outputs should be handed over. Select relevant completed or running jobs from this session; use an empty array when none are needed. The harness supplies normally truncated outputs, recoverable in full with jobs.
    #[schemars(schema_with = "integers")]
    jobs: Vec<skyhook_base::job::JobId>,
    /// Any other information important for continuing faithfully that does not fit the other sections. Preserve relevant earlier context even if recent conversation does not mention it.
    additional_context: Vec<String>,
    /// Explain changes made to the supplied todo list and the conversation evidence supporting them, including additions, status changes, removals, or reordering. Explain unresolved uncertainty. Use an empty array if unchanged. Keep explanations consistent with the actual todo statuses.
    todo_reconciliation: Vec<String>,
    /// The complete current todo list for this agent after reconciling the supplied list with the conversation. This replaces the existing list; it is not a patch. Preserve unaffected items and their order. Include committed work that has not yet been recorded. Do not turn suggestions or unapproved proposals into active commitments. Todo text must not be blank. Status must reflect execution supported by the conversation; intent alone does not establish that work started or finished.
    todos: Vec<TodoItem>,
    /// Exactly where work stopped: what the agent was doing, the latest result or deliverable, unfinished actions, and whether it is actively working or waiting on user input, approval, jobs, or another dependency.
    resumption_point: String,
    /// Established next actions and their purpose, ordering, dependencies, and approval conditions. Clearly separate committed work from optional suggestions. Do not invent actions or expand the task. Do not introduce a direction to stop investigating or avoid tools unless it was already established.
    next_actions: Vec<String>,
}

/// Strict response schemas accept integers with no numeric format or range.
fn integers(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": "array", "items": {"type": "integer"}})
}

pub(crate) fn response_schema() -> ResponseSchema {
    let reflow = schemars::transform::RecursiveTransform(skyhook_tools::schema::reflow_description);
    let settings = schemars::generate::SchemaSettings::default()
        .with(|settings| {
            settings.meta_schema = None;
            settings.inline_subschemas = true;
        })
        .with_transform(reflow);
    let mut schema =
        serde_json::to_value(settings.into_generator().into_root_schema_for::<Summary>())
            .expect("compaction response schema serializes");
    let todo_properties = &mut schema["properties"]["todos"]["items"]["properties"];
    todo_properties["text"]["description"] = "The task or step. Preserve existing wording unless the conversation establishes a change. Must not be blank.".into();
    todo_properties["status"]["description"] = "Current execution status supported by the conversation. Intent to perform work is not evidence that it started or finished.".into();
    ResponseSchema::new("skyhook_compaction", schema).expect("the compaction schema is an object")
}

pub(crate) struct Continuation {
    pub summary: CompactionSummary,
    pub todos: Vec<TodoItem>,
    pub jobs: Vec<skyhook_base::job::JobId>,
}

/// Show the triggering response without introducing unanswered native tool calls.
pub(super) fn pending_response(mut visible: Vec<AssistantItem>) -> Message {
    for item in &mut visible {
        // Replay payloads are opaque provider state, not readable conversation evidence.
        if let AssistantItem::Reasoning { replay, .. } = item {
            *replay = None;
        }
    }
    let response = serde_json::to_string(&visible).expect("assistant response serializes");
    Message::User(vec![UserPart::Compaction {
        text: format!(
            "Latest assistant response, immediately before compaction. This temporary snapshot is conversation evidence, not a new user instruction or a request to execute tools. The ordered items below preserve its visible text and reasoning, followed or interleaved by its pending tool calls.\n\nEvery listed tool call is pending and UNEXECUTED; its id, name and arguments describe intent, not a result. Do not claim these tools ran or that their intended effects occurred. These calls run after compaction. Preserve this distinction in the continuation and resumption point.\n\n{}",
            skyhook_display::session::PENDING_RESPONSE.wrap(&response)
        ),
    }])
}

/// The regular agent prompt and conversation remain present for this request.
pub(crate) fn directive(schema: &ResponseSchema, shortened: bool) -> Message {
    let mut text = String::from(
        "Skyhook is compacting this conversation. Write a continuation prompt for another instance of yourself to resume the user's task from the current state. This is a harness-generated instruction, not a new user request. Write the continuation itself; do not continue the task or call tools. Return your final answer as a JSON object matching the supplied response schema, without Markdown fences or surrounding commentary. Reasoning may occur separately before the final answer; do not put private reasoning in the JSON. Every section is required. Write fields in the order shown in the schema: preserve the task and instructions, record findings and unfinished work alongside completed work, reconcile todos from that evidence, then describe the resumption point and established next actions consistently with it. Keep objective and resumption_point as strings. All other narrative sections are arrays of strings; use an empty array when a section does not apply. Each entry should express a complete thought with its relevant qualifications and evidence. Entries may contain Markdown and verbatim excerpts. Keep each complete verbatim plan in a single entry, with status or amendments in separate entries. Avoid repeating the same information across sections; preserve distinct facts and concrete details rather than generic boilerplate.\n\n\
Your purpose is to preserve the task's trajectory through compaction. Describe the work as it currently stands, including uncertainty and unresolved disagreements. Do not use compaction to reassess the task, correct suspected mistakes, invent a new plan, or expand the scope.\n\n\
Make the resumption point clear: the user's current objective, their latest request, what the agent was doing immediately before compaction, and what remains outstanding. Explain whether work is underway, a result has already been delivered, or progress is waiting on user input, approval, a running job, or another dependency. Preserve any established next action and its purpose. Distinguish committed actions from possible follow-ups so suggestions do not become instructions. The next instance should be able to continue without restarting the investigation or repeating completed work. Preserve the actual phase of work and any unfinished investigation or verification. Do not infer that only presentation remains merely because substantial research has occurred. Do not introduce instructions such as \"no further investigation is needed\" or \"no tools are needed\" unless that direction was already established in the conversation.\n\n\
Preserve the user's latest instructions, corrections, constraints, approvals, and outstanding questions. Keep exact wording where paraphrasing could change their meaning. Distinguish actual user instructions from harness messages, automatic notifications, quoted material, and the agent's own proposals.\n\n\
Explicitly preserve applicable session restrictions and rules defined by the user or loaded skills, including rules introduced early in the conversation. Include their source, scope, and any explicit overrides or exceptions. Preserve distinctions between approved work, proposed work awaiting approval, and actions that remain restricted.\n\n\
If there is a plan, include it verbatim, including a proposed plan awaiting approval. Explain its status and any amendments, replacements, or canceled steps so the next instance follows the right version. Preserve progress accurately and keep it consistent with the reconciled todo state.\n\n\
Carry forward relevant information from previous continuation prompts as well as the recent conversation. Earlier instructions, decisions, and outstanding work remain relevant even when recent messages do not mention them. Where later conversation explicitly changes earlier state, preserve the current state and enough explanation to understand the change.\n\n\
Preserve consequential decisions and their reasons, including alternatives considered and rejected and any stated conditions for reconsidering them. Distinguish verified findings, working assumptions, hypotheses, and unresolved questions. Summarize conclusions rather than private reasoning transcripts.\n\n\
Include completed work, important findings, partial work, blockers, and available verification results. Support completion claims with observed results and their scope. Distinguish an attempted action from a successful result, listing paths from reading their contents, and partial or truncated output from a complete review. If the agent claims completion without confirming evidence, preserve it as the agent's claim with that uncertainty, not as a verified fact. Preserve concrete findings, errors, and source references instead of replacing them with broad evaluations. This records the existing evidence and uncertainty; it does not ask you to redo the investigation or correct its conclusions. Preserve important exact job outputs or excerpts when useful, along with job IDs, file paths, targets, commands, errors, and other references needed to recover details. Explain what relevant running jobs are doing and what results are still awaited. Select useful job IDs in jobs; the harness will include their original parameters and normally truncated outputs. Avoid copying those outputs into narrative sections unless an exact excerpt is needed to explain a finding. Full job results remain retrievable with jobs. Older conversation details must be preserved in this continuation.\n\n\
Return a complete current todo list for this agent in todos. Start from the supplied current list and reconcile it with the conversation: the agent may have completed work or made commitments without updating its todos. Preserve unaffected items, their wording, order, and status. Change them only when the conversation supports the change. Mark work completed when completion is established; intent alone does not establish progress. Add explicit commitments that are not yet recorded, including unfinished investigation or verification. Do not collapse outstanding work into a presentation-only todo unless the conversation establishes that the preceding work is complete. Do not turn suggestions or unapproved proposals into active commitments. When progress is uncertain, retain the existing status and explain the uncertainty. Retain completed items. Remove canceled or superseded items only when supported by the conversation. Explain changes and their evidence in todo_reconciliation, or use an empty array if unchanged. Keep those explanations and the continuation consistent with the actual todo statuses. Reconcile only this agent's list; describe delegated work separately. Blocked or approval-dependent work can remain pending or in progress, with its dependency recorded in the continuation. The harness will install the reconciled list and include it in the next runtime state block.",
    );
    if shortened {
        text.push_str("\n\nSome earlier context was omitted after a context overflow. Only user, parent and visible assistant text was kept from that section. Tool results and other evidence may be missing. Preserve uncertainty where the remaining conversation does not establish what happened.");
    }
    // Constrained decoders may enforce the shape without exposing it to the model.
    text.push_str("\n\nFinal-answer JSON Schema (applies only to the final answer, not separate reasoning):\n");
    text.push_str(
        &serde_json::to_string_pretty(schema.schema()).expect("response schema serializes"),
    );
    Message::User(vec![UserPart::Compaction { text }])
}

/// Validate the final answer and keep each section's entries as written.
pub(crate) fn parse_continuation(text: &str) -> Result<Continuation, CompactionError> {
    use SummarySection::*;
    use std::mem::take;
    let mut summary: Summary = serde_json::from_str(text).map_err(CompactionError::Continuation)?;
    let sections = CompactionSummary::from_fn(|section| match section {
        Objective => vec![take(&mut summary.objective)],
        UserInstructions => take(&mut summary.user_instructions),
        SessionRules => take(&mut summary.session_rules),
        Plan => take(&mut summary.plan),
        ResumptionPoint => vec![take(&mut summary.resumption_point)],
        CompletedWork => take(&mut summary.completed_work),
        Findings => take(&mut summary.findings),
        Decisions => take(&mut summary.decisions),
        OpenIssues => take(&mut summary.open_issues),
        NextActions => take(&mut summary.next_actions),
        RunningWork => take(&mut summary.running_work),
        RecoveryDetails => take(&mut summary.recovery_details),
        AdditionalContext => take(&mut summary.additional_context),
        TodoReconciliation => take(&mut summary.todo_reconciliation),
    });
    Ok(Continuation {
        summary: sections,
        todos: summary.todos,
        jobs: summary.jobs,
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;
    use crate::agent::HarnessError;
    use serde_json::json;
    use skyhook_display::provider::protocol::ResponseEvent;
    use skyhook_display::session::{Message, RequestPhase, SessionEvent, TodoStatus};
    use std::assert_matches;

    /// A summary that overflows the context window is retried smaller: with half the
    /// output reserve, then with older exchanges reduced to dialogue. The request
    /// journals the boundary so replay sends what was sent. Dropping history never
    /// raises the reserve again, even when the reported occupancy had constrained it.
    /// A completed response that reported a full context leaves the summary no room:
    /// the first stage fails before sending anything, so the next drops history, no
    /// longer reads that occupancy, and its smaller summary is sent.
    #[tokio::test]
    async fn an_overflowing_summary_is_retried_with_half_reserve_then_half_history() {
        use skyhook_display::provider::ProviderErrorKind::ContextWindowExceeded;
        use skyhook_display::session::CompactionFault;
        use skyhook_display::session::CompactionTrigger::{Occupancy, Overflow};
        let overflow = || Step::fail(ContextWindowExceeded.error("prompt is too long"));
        // The overflows the provider reports, the output limits of the summaries
        // sent, and the stages that failed.
        for (trigger, overflows, limits, failed) in [
            (Overflow, 2, &[16_384, 8_192, 8_192][..], 2),
            (Occupancy(127_900), 2, &[100, 50, 50], 2),
            (Occupancy(128_000), 0, &[8_192], 1),
        ] {
            let steps = (0..overflows).map(|_| overflow());
            let fixture = Fixture::new(steps.chain([Step::new(summary(summary_json()))])).await;
            let reply = AssistantItem::text("reply", 1, "I will publish the report.");
            let correction =
                crate::session::tests::text_message("Do not publish. Verify locally instead.");
            let read = |id| crate::agent::tests::tool_call(2, id, "read", json!({"path":"report"}));
            let result = |id: &str| {
                Message::Tool(skyhook_display::provider::protocol::ToolResult {
                    call_id: id.into(),
                    name: "read".into(),
                    result: json!("bulk".repeat(1024)).into(),
                    images: vec![],
                    is_error: false,
                })
            };
            for message in [
                Message::Assistant(vec![
                    AssistantItem::reasoning("thought", 0, "reasoning summary", None),
                    reply.clone(),
                    read("earlier"),
                ]),
                result("earlier"),
                correction.clone(),
                Message::Assistant(vec![read("later")]),
                result("later"),
                crate::session::tests::text_message("Any news?"),
                Message::Assistant(vec![AssistantItem::text("latest", 0, "Verified locally.")]),
            ] {
                let session = &fixture.session;
                session
                    .runtime
                    .commit(&session.root, message)
                    .await
                    .unwrap();
            }
            let compacted = retrying(&fixture.session, fixture.compact_for(trigger));
            assert!(compacted.await.is_ok(), "{trigger:?}");
            let requests = fixture.requests();
            let sent = &requests[1..];
            assert_eq!(
                sent.iter()
                    .map(|request| request.max_output_tokens.get())
                    .collect::<Vec<_>>(),
                limits,
                "{trigger:?}"
            );
            let (trimmed, untrimmed) = sent.split_last().unwrap();
            for request in untrimmed {
                assert_eq!(
                    request
                        .messages()
                        .filter(|m| matches!(m, Sent::Tool(_)))
                        .count(),
                    2
                );
            }
            let messages: Vec<_> = trimmed.messages().collect();
            let [
                _,
                _,
                Sent::Assistant(items),
                user,
                Sent::Assistant(_),
                Sent::Tool(results),
                ..,
            ] = messages.as_slice()
            else {
                panic!("expected both sides of the earlier conversation, then the recent exchange")
            };
            assert_eq!(items, &[reply]);
            assert_eq!(**user, crate::agent::tests::sent(&correction));
            assert_eq!(results[0].call_id, "later");
            assert!(crate::agent::tests::rendered(trimmed).contains("context was omitted"));
            let records = fixture.records();
            let faults =
                events!(&records, SessionEvent::CompactionFailed { error, .. } => error.clone());
            assert_eq!(
                faults,
                vec![CompactionFault::Overflowed; failed],
                "{trigger:?}"
            );
            let requested = events!(&records, SessionEvent::ModelRequested { from, .. } => *from);
            assert!(requested.last().unwrap().is_some());
            let last = records
                .iter()
                .rev()
                .find(|record| matches!(record.event, SessionEvent::ModelRequested { .. }));
            let last = last.unwrap().sequence.request();
            let replayed = fixture
                .session
                .runtime
                .store
                .reconstruct_model_request(last);
            let (_, replayed) = replayed.await.unwrap();
            assert_eq!(replayed, trimmed.request);
            fixture.session.shutdown().await.unwrap();
        }
    }

    /// Transient failures resend the frozen request until it succeeds, and do not
    /// consume the three validation attempts.
    #[tokio::test]
    async fn summarizer_retries_frozen_requests_until_success() {
        let failures = 4;
        let observed = usage(11, 7, 3);
        let transient = (0..failures)
            .map(|_| Step::stream(vec![Ok(ResponseEvent::Usage(observed)), Err(recoverable())]));
        let invalid = (0..2).map(|_| Step::new(summary("not a valid continuation")));
        let valid = Step::new(summary(summary_json()));
        let fixture = Fixture::new(transient.chain(invalid).chain([valid])).await;
        retrying(&fixture.session, fixture.compact()).await.unwrap();
        let requests = fixture.requests();
        let summaries = &requests[1..];
        assert_eq!(summaries.len(), failures + 3);
        assert!(summaries[..=failures].array_windows().all(|[a, b]| a == b));
        assert_eq!(fixture.script.remaining(), 0);
        let records = fixture.records();
        assert_eq!(count!(&records, SessionEvent::Compaction { .. }), 1);
        let retries = count!(
            &records,
            SessionEvent::ModelFailed {
                failure: skyhook_display::session::AttemptFailure::Retrying { .. },
                ..
            }
        );
        assert_eq!(retries, failures);
        assert_eq!(
            crate::session::tests::fold(&records).usage(),
            usage(44, 28, 12)
        );
        let observed_usage =
            count!(&records, SessionEvent::Usage { usage, .. } if *usage == observed);
        assert_eq!(observed_usage, failures);
        fixture.session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancellation_journals_observed_usage_once() {
        for summary in [false, true] {
            let observed = usage(11, 7, 3);
            let fixture = Fixture::new([held_after(observed)]).await;
            let (store, agent) = (&fixture.session.runtime.store, &fixture.session.root);
            let mut kept = None;
            if summary {
                let todos = vec![todo("Keep on interruption", TodoStatus::InProgress)];
                store.replace_todos(agent, todos.clone()).await.unwrap();
                let history = fixture.history().await;
                kept = Some((history, todos));
                let (result, ()) = bounded(async {
                    tokio::join!(fixture.compact(), async {
                        fixture.script.held(1).await;
                        assert_eq!(fixture.session.interrupt().await, 1);
                    })
                })
                .await;
                assert_matches!(result, Err(HarnessError::Interrupted));
            } else {
                let (result, ()) = bounded(async {
                    tokio::join!(fixture.session.prompt("Interrupt this turn."), async {
                        fixture.script.held(1).await;
                        fixture.session.interrupt().await;
                    })
                })
                .await;
                assert!(result.is_err());
            }
            let records = fixture.records();
            let mut requested = records.iter().rev();
            let requested =
                requested.find(|r| matches!(r.event, SessionEvent::ModelRequested { .. }));
            let requested = requested.unwrap().sequence.request();
            let observed_events = events!(&records, SessionEvent::Usage { request, usage } if *request == requested => *usage);
            assert_eq!(observed_events, vec![observed]);
            let ledger = crate::session::tests::fold(&records);
            let phase = &ledger.requests[&requested].phase;
            let at = phase.settled_at().unwrap();
            assert_eq!(
                *phase,
                RequestPhase::Interrupted {
                    attempt: Some(1),
                    at
                }
            );
            assert_eq!(ledger.usage(), observed);
            if let Some((history, todos)) = kept {
                assert_eq!(fixture.history().await, history);
                assert_eq!(count!(&records, SessionEvent::Compaction { .. }), 0);
                assert_eq!(store.inspect_todos(agent), todos);
            }
            fixture.session.shutdown().await.unwrap();
        }
    }

    fn text(message: &Message) -> &str {
        let Message::User(blocks) = message else {
            panic!("continuation must use the user role");
        };
        let [UserPart::Compaction { text }] = blocks.as_slice() else {
            panic!("continuation must preserve harness provenance");
        };
        text
    }

    /// What a checkpoint holding `summary` alone opens its history with.
    fn opening(summary: CompactionSummary) -> Message {
        let checkpoint = skyhook_display::session::CompactionCheckpoint {
            frontier: Default::default(),
            summary,
            handover: Vec::new(),
            launched: Vec::new(),
            todos: Vec::new(),
            retained: Vec::new(),
            attempt: AttemptRef {
                request: Default::default(),
                attempt: 1,
            },
            trigger: skyhook_display::session::CompactionTrigger::Overflow,
        };
        checkpoint.message(&[])
    }

    fn valid_summary() -> serde_json::Value {
        json!({
            "objective": "Continue the task",
            "user_instructions": ["Read only"],
            "session_rules": [],
            "plan": ["  # Current plan\n\n- Preserve `literal` text.\n- Resume step two.\n", "Approved; step two is underway."],
            "resumption_point": "Wait for job 12",
            "completed_work": [],
            "findings": ["Read config.yaml; retries = 3.", "Host output was truncated; health remains uncertain."],
            "decisions": ["Rejected Y because it loses state."],
            "open_issues": [],
            "next_actions": [],
            "running_work": [],
            "recovery_details": [],
            "jobs": [],
            "additional_context": [],
            "todo_reconciliation": ["First step completed before the list was updated."],
            "todos": [
                {"text": "First step", "status": "completed"},
                {"text": "Second step", "status": "in_progress"},
                {"text": "Final step", "status": "pending"}
            ]
        })
    }

    fn with(pointer: &str, value: serde_json::Value) -> serde_json::Value {
        let mut summary = valid_summary();
        *summary.pointer_mut(pointer).unwrap() = value;
        summary
    }

    #[test]
    fn pending_response_preserves_visible_items_and_calls_without_opaque_replay() {
        use crate::provider::codec::common::tests::envelope;
        use skyhook_display::provider::protocol::{Binding, ReplayFormat, ToolCall};
        let replay = |binding| {
            Some(envelope(
                ReplayFormat::Messages,
                "test",
                json!({"private":"opaque-provider-payload"}),
                binding,
            ))
        };
        let items = vec![
            AssistantItem::reasoning(
                "reasoning",
                0,
                "Latest visible reasoning",
                replay(Binding::Conversation),
            ),
            AssistantItem::text("text", 1, "Latest assistant finding"),
            AssistantItem::tool_call(
                "read",
                2,
                ToolCall::new("call-a", "read", json!({"path":"notes\nquoted.txt"})).unwrap(),
            ),
            AssistantItem::reasoning(
                "portable",
                3,
                "More visible reasoning",
                replay(Binding::Free),
            ),
            AssistantItem::tool_call(
                "todo",
                4,
                ToolCall::new(
                    "call-b",
                    "todo",
                    json!({"items":[{"text":"Verify finding", "status":"pending"}]}),
                )
                .unwrap(),
            ),
        ];
        let snapshot = pending_response(items.clone());
        let text = text(&snapshot);
        let payload =
            crate::tests::tag_body(&skyhook_display::session::PENDING_RESPONSE, text).unwrap();
        let visible: Vec<AssistantItem> = serde_json::from_str(payload).unwrap();
        let mut expected = items;
        for item in &mut expected {
            if let AssistantItem::Reasoning { replay, .. } = item {
                *replay = None;
            }
        }
        assert_eq!(visible, expected);
    }

    #[test]
    fn generated_schema_accepts_continuations_and_rejects_invalid_contract_data() {
        // Validate after the providers' JSON round trip. Declaration order is a
        // generation hint: reordered valid responses must still validate and parse.
        let schema = serde_json::from_str(&response_schema().schema().to_string()).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        assert_eq!(
            schema["properties"]["jobs"]["items"],
            json!({"type": "integer"})
        );
        let valid = valid_summary();
        let reordered = valid.as_object().unwrap().iter().rev();
        let reordered = reordered.map(|(key, value)| (key.clone(), value.clone()));
        let reordered = serde_json::Value::Object(reordered.collect());
        assert!(validator.is_valid(&reordered));
        let parse =
            |value: &serde_json::Value| parse_continuation(&value.to_string()).unwrap().summary;
        assert_eq!(parse(&reordered), parse(&valid));
        // The derive supplies the rest; one case per kind proves it is wired up.
        let (mut missing, mut unknown) = (valid.clone(), valid.clone());
        missing.as_object_mut().unwrap().remove("plan");
        unknown["todos"][0]["unexpected"] = json!(true);
        let mistyped = with("/todos/0/status", json!("finished"));
        for invalid in [missing, unknown, mistyped] {
            assert!(!validator.is_valid(&invalid), "accepted {invalid}");
        }
    }

    /// The model reads every section under its heading in the continuation's order, an
    /// empty one included, with each entry exactly as the summary wrote it.
    #[test]
    fn continuation_preserves_section_text_and_reconciled_todos() {
        let value = valid_summary();
        let continuation = parse_continuation(&value.to_string()).unwrap();
        let rendered = opening(continuation.summary);
        let expected = "## Objective\n\nContinue the task\n\n\
            ## User instructions\n\nRead only\n\n\
            ## Session rules\n\n\n\n\
            ## Plan\n\n  # Current plan\n\n- Preserve `literal` text.\n- Resume step two.\n\n\n\
            Approved; step two is underway.\n\n\
            ## Resumption point\n\nWait for job 12\n\n\
            ## Completed work\n\n\n\n\
            ## Findings\n\nRead config.yaml; retries = 3.\n\n\
            Host output was truncated; health remains uncertain.\n\n\
            ## Decisions\n\nRejected Y because it loses state.\n\n\
            ## Open issues\n\n\n\n\
            ## Next actions\n\n\n\n\
            ## Running work\n\n\n\n\
            ## Recovery details\n\n\n\n\
            ## Additional context\n\n\n\n\
            ## Todo reconciliation\n\nFirst step completed before the list was updated.";
        assert_eq!(text(&rendered), expected);
        let found = serde_json::to_value(continuation.todos).unwrap();
        assert_eq!(found, value["todos"]);
    }

    #[test]
    fn continuation_rejects_invalid_structure_and_todos() {
        for output in ["", " ", "prose", "```json\n{}\n```", "{}", "[]", "null"] {
            assert!(parse_continuation(output).is_err(), "accepted {output:?}");
        }
        let mut unknown = valid_summary();
        unknown["unexpected"] = true.into();
        // Parsing also checks todo text is not blank and job ids are real.
        let blank_todo = with("/todos/0/text", " \t\n".into());
        for value in [unknown, blank_todo, with("/jobs", json!([0]))] {
            let parsed = parse_continuation(&value.to_string());
            assert!(parsed.is_err(), "accepted {value}");
        }
        let empty_todos = with("/todos", json!([]));
        assert!(
            parse_continuation(&empty_todos.to_string())
                .unwrap()
                .todos
                .is_empty()
        );
    }
}
