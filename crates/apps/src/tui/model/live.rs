//! Live response cards, reasoning expansion, and stable native block identities.

use super::entries::{Inputs, status_entry};
use super::{
    AgentDisplayState, Changes, Entry, EntryBody, EntryKey, EntryView, ResponseRef, Surface, Title,
    View,
};
use crate::tui::format::Timing;
use skyhook_display::Refresh;
use skyhook_display::identity::AgentId;
use skyhook_display::provider::protocol::{BlockRef, ItemKind, LiveBlock};
use skyhook_display::reasoning::{self, Part, ReasoningStatus, Shown};
use skyhook_display::session::ObservedResponse;
use skyhook_display::session::{RequestPhase, RequestRecord, RequestSeq};
use skyhook_markdown::Section;
use std::collections::HashMap;

fn working_entry(inputs: Inputs<'_>, agent: &AgentId, streaming: bool) -> Option<Entry> {
    if streaming {
        return None;
    }
    let snapshot = inputs.live;
    // A request's own status card carries failure and recovery at its journal
    // position, including the short transition between the two.
    let latest = snapshot
        .requests
        .latest(agent)
        .and_then(|request| inputs.request(request))
        .map(|record| &record.phase);
    if latest.is_some_and(has_status_card) {
        return None;
    }
    let activity = snapshot.activity.get(agent)?;
    let state = match AgentDisplayState::of_activity(&activity.state) {
        // A committed answer needs no indicator under it while activity catches up.
        AgentDisplayState::Working
            if !matches!(
                latest,
                Some(
                    RequestPhase::Completed { .. }
                        | RequestPhase::Open {
                            message: Some(_),
                            ..
                        }
                )
            ) =>
        {
            AgentDisplayState::Working
        }
        state @ (AgentDisplayState::Reconnecting { .. } | AgentDisplayState::Compacting) => state,
        _ => return None,
    };
    let mut entry = Entry::new(
        EntryKey::Working(agent.clone()),
        state.label(),
        Surface::Muted,
    );
    entry.timing = Timing::Since(activity.since);
    Some(entry)
}

/// One entry per part of a reasoning block.
pub(super) fn reasoning_entries(
    response: ResponseRef,
    block: &BlockRef,
    text: &str,
    view: &View,
    status: ReasoningStatus,
) -> Vec<Entry> {
    let parts = reasoning::parts(text, status).into_iter().enumerate();
    let entries = parts.map(|(index, Part { section, status })| {
        let key = EntryKey::Reasoning {
            response,
            block: block.clone(),
            section: index,
        };
        reasoning_entry(key, section, view, status)
    });
    entries.collect()
}

fn reasoning_entry(
    key: EntryKey,
    section: Section<'_>,
    view: &View,
    status: ReasoningStatus,
) -> Entry {
    let part = Part { section, status };
    let timing = match part.status {
        ReasoningStatus::Running { since } => Timing::Since(since),
        ReasoningStatus::Complete | ReasoningStatus::Incomplete => Timing::Untimed,
    };
    let mut entry = match part.shown() {
        Shown::Inline(source) => Entry::new(key, source.markdown(), Surface::Reasoning),
        Shown::Folded { title, body } => {
            let open = view.is_expanded(&key, part.opens());
            let mut title = match title {
                Some(title) => Title::markdown(title.text, title.definitions.as_str(), open),
                None => Title::disclosed(skyhook_display::words::REASONING, open),
            };
            title.suffix = part.suffix();
            let body = if open { body.markdown() } else { String::new() };
            Entry::titled(key, title, body, Surface::Reasoning)
        }
    };
    entry.timing = timing;
    entry
}

/// Native block identity remains stable from live response through journal commit.
pub(super) fn block_key(response: ResponseRef, block: &BlockRef) -> EntryKey {
    EntryKey::Block {
        response,
        block: block.clone(),
    }
}

/// Each block occupies a consecutive run in the tail, possibly empty.
pub(super) struct Live {
    pub request: RequestSeq,
    blocks: Vec<Run>,
}

#[derive(Default)]
struct Run {
    entries: usize,
    /// Source bytes consumed, before removing terminal controls.
    bytes: usize,
}

/// Patch growth between frames. A different set of requests or any replacement
/// must instead rebuild the tail. Check all of them before touching the entries.
pub(super) fn grow_tail(
    inputs: Inputs<'_>,
    live: &mut [Live],
    dirty: &HashMap<RequestSeq, Refresh>,
    entries: &mut Vec<Entry>,
    start: usize,
    changes: &mut Changes,
) -> bool {
    let EntryView { agent, view, .. } = inputs.presentation;
    if dirty.is_empty()
        || !inputs.live.phase.runs()
        || dirty.len() != live.len()
        || live.iter().any(|shown| {
            !matches!(dirty.get(&shown.request), Some(Refresh::Blocks(_)))
                || !matches!(
                    live_tail_response(inputs, agent, shown.request),
                    Some((_, ObservedResponse::Streaming(_)))
                )
        })
    {
        return false;
    }
    let mut at = start;
    for shown in live {
        let request = shown.request;
        let (record, response) = live_tail_response(inputs, agent, request).unwrap();
        let Refresh::Blocks(indices) = &dirty[&request] else {
            unreachable!()
        };
        shown
            .blocks
            .resize_with(response.blocks().len(), Run::default);
        let mut indices = indices.iter().copied().peekable();
        for (index, run) in shown.blocks.iter_mut().enumerate() {
            if indices.next_if_eq(&index).is_some() {
                let block = &response.blocks()[index];
                if block.kind == ItemKind::Text
                    && run.entries == 1
                    && let EntryBody::Text { body, .. } = &mut entries[at].body
                {
                    if body.append(&block.text[run.bytes..]) {
                        changes.appended(at);
                    }
                } else {
                    let new = block_entries(
                        request,
                        response,
                        block,
                        view,
                        inputs.projection.agent_name(agent),
                        record.requested_millis,
                    );
                    let range = at..at + run.entries;
                    changes.replace(&entries[range.clone()], &new, at);
                    run.entries = new.len();
                    entries.splice(range, new);
                }
                run.bytes = block.text.len();
            }
            at += run.entries;
        }
    }
    let streaming = entries[start..at].iter().any(|entry| entry.timing.live());
    let working = working_entry(inputs, agent, streaming);
    changes.replace(&entries[at..], working.as_slice(), at);
    entries.truncate(at);
    entries.extend(working);
    true
}

/// The live tail after history: the responses of `requests` still streaming there,
/// then the working indicator unless reasoning streams. Returns the requests shown.
pub(super) fn live_tail(
    inputs: Inputs<'_>,
    requests: impl IntoIterator<Item = RequestSeq>,
    entries: &mut Vec<Entry>,
) -> Vec<Live> {
    let EntryView { agent, view, .. } = inputs.presentation;
    let agent_name = inputs.projection.agent_name(agent);
    let start = entries.len();
    let mut shown = Vec::new();
    for request in requests {
        if let Some((record, response)) = live_tail_response(inputs, agent, request) {
            let blocks = response
                .blocks()
                .iter()
                .map(|block| {
                    let new = block_entries(
                        request,
                        response,
                        block,
                        view,
                        agent_name,
                        record.requested_millis,
                    );
                    let count = new.len();
                    entries.extend(new);
                    Run {
                        entries: count,
                        bytes: block.text.len(),
                    }
                })
                .collect();
            shown.push(Live { request, blocks });
        }
    }
    let streaming = entries[start..].iter().any(|entry| entry.timing.live());
    entries.extend(working_entry(inputs, agent, streaming));
    // The session's conversation, and only it, shows what stopped it.
    if agent.path().is_empty()
        && let Some(failure) = inputs.live.phase.failure()
    {
        entries.push(status_entry(EntryKey::JournalFailed, failure));
    }
    shown
}

/// A response streams at the tail until its commit is observed; failures and
/// interruptions move it into the request's status card at its journal position.
/// Whether a status card reports the request's failure or recovery.
fn has_status_card(phase: &RequestPhase) -> bool {
    matches!(
        phase,
        RequestPhase::Failed { .. } | RequestPhase::Retrying { .. }
    )
}

/// Whether its response streams at the live tail: nothing settled or committed it.
fn is_live_tail(phase: &RequestPhase) -> bool {
    matches!(
        phase,
        RequestPhase::Requested | RequestPhase::Open { message: None, .. }
    )
}

/// Whether its response stays at its journal position rather than in a status card:
/// it completed or was interrupted.
pub(super) fn settled_in_place(phase: &RequestPhase) -> bool {
    matches!(
        phase,
        RequestPhase::Completed { .. } | RequestPhase::Interrupted { .. }
    )
}

fn live_tail_response<'a>(
    inputs: Inputs<'a>,
    agent: &AgentId,
    request: RequestSeq,
) -> Option<(&'a RequestRecord, &'a ObservedResponse)> {
    let record = (inputs.request(request)).filter(|record| is_live_tail(&record.phase))?;
    Some((
        record,
        inputs.live.views.responses.get(&(agent.clone(), request))?,
    ))
}

pub(super) fn live_tail_responses(inputs: Inputs<'_>, agent: &AgentId) -> Vec<RequestSeq> {
    let mut requests: Vec<_> = inputs
        .live
        .views
        .responses
        .keys()
        .filter(|(owner, request)| {
            owner == agent && live_tail_response(inputs, agent, *request).is_some()
        })
        .map(|(_, request)| *request)
        .collect();
    requests.sort_unstable();
    requests
}

pub(super) fn response_entries(
    request: RequestSeq,
    response: &ObservedResponse,
    view: &View,
    agent_name: &str,
    since: i64,
) -> Vec<Entry> {
    response
        .blocks()
        .iter()
        .flat_map(|block| block_entries(request, response, block, view, agent_name, since))
        .collect()
}

fn block_entries(
    request: RequestSeq,
    response: &ObservedResponse,
    block: &LiveBlock,
    view: &View,
    agent_name: &str,
    since: i64,
) -> Vec<Entry> {
    let response_ref = ResponseRef::Request(request);
    match block.kind {
        ItemKind::Reasoning => {
            // Reasoning keeps streaming until a later block takes over or the
            // response ends.
            reasoning_entries(
                response_ref,
                &block.block,
                &block.text,
                view,
                if response.streaming(block) {
                    ReasoningStatus::Running { since }
                } else if response.incomplete() {
                    ReasoningStatus::Incomplete
                } else {
                    ReasoningStatus::Complete
                },
            )
        }
        ItemKind::Text if !block.text.trim().is_empty() => {
            let (title, surface) = if response.incomplete() {
                ("Incomplete response", Surface::Error)
            } else {
                (agent_name, Surface::Agent)
            };
            vec![Entry::titled(
                block_key(response_ref, &block.block),
                Title::plain(title),
                block.text.clone(),
                surface,
            )]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_display::provider::protocol::{
        AssistantItem, BlockId, Completion, ItemId, LiveResponse, ResponseEvent, Step,
    };
    use skyhook_display::session::{Failure, Settlement, TurnFailure};
    use skyhook_display::session::{MessageSeq, RequestSeq};
    use skyhook_markdown::sections;

    /// A settled answer of `text`, observed for a request that is never journaled.
    fn response(text: &str) -> ObservedResponse {
        let ended = Completion::answer(vec![AssistantItem::text("text", 0, text)]).unwrap();
        let Step::Ended { blocks, .. } = LiveResponse::default().push(ResponseEvent::End(ended), 0)
        else {
            unreachable!("an end ends the response")
        };
        ObservedResponse::Ended(blocks)
    }

    fn block() -> BlockRef {
        BlockRef {
            item: ItemId::try_from("item".to_owned()).unwrap(),
            block: BlockId::try_from("block".to_owned()).unwrap(),
        }
    }

    #[test]
    fn reasoning_expansion_respects_defaults_and_explicit_overrides() {
        use ReasoningStatus::Complete;
        let mut view = View::default();
        let key = EntryKey::Reasoning {
            response: ResponseRef::Request(RequestSeq::default()),
            block: block(),
            section: 0,
        };
        let entry = |view: &View, text, status| {
            let section = sections(text).pop().unwrap();
            reasoning_entry(key.clone(), section, view, status)
        };
        // Streaming reasoning counts from its request.
        let running = ReasoningStatus::Running { since: 1_000 };
        let active = entry(&view, "\nFirst\nSecond\r\n", running);
        assert_eq!(active.title(), Some(&Title::disclosed("Reasoning", true)));
        assert_eq!(active.body(), "First\nSecond");
        assert_eq!(active.text(), "▾ Reasoning\nFirst\nSecond");
        assert_eq!(active.timing, Timing::Since(1_000));
        view.set_expanded(key.clone(), false);
        let collapsed = entry(&view, "First\nSecond", running);
        assert_eq!(
            collapsed.title(),
            Some(&Title::disclosed("Reasoning", false))
        );
        assert_eq!(
            (collapsed.body(), collapsed.text().as_str()),
            ("", "▸ Reasoning")
        );
        view.clear_collapsed();
        let complete = entry(&view, "First\nSecond", Complete);
        assert_eq!(
            complete.title(),
            Some(&Title::disclosed("Reasoning", false))
        );
        assert!(!complete.timing.live());
        view.set_expanded(key.clone(), true);
        assert_eq!(
            entry(&view, "First\nSecond", Complete).body(),
            "First\nSecond"
        );
    }

    /// Each part of a block is an entry keyed by its section's place, a titled part's title
    /// its Markdown with the link definitions it reads, and only the last part timed while it
    /// streams. Which parts are inline, open or incomplete is the display crate's
    /// (`reasoning::tests::a_blocks_sections_are_its_parts_inline_or_folded`).
    #[test]
    fn reasoning_titles_disclose_the_sections_they_open() {
        let text = "[ref]: http://example.invalid\n\n**First [ref]**\n\nbody\n\n*Third*\n\ntail";
        let (response, block) = (ResponseRef::Request(RequestSeq::default()), block());
        let running = ReasoningStatus::Running { since: 1_000 };
        let running = reasoning_entries(response, &block, text, &View::default(), running);
        let keys: Vec<_> = running.iter().map(|entry| entry.key().clone()).collect();
        let expected: Vec<_> = (0..2)
            .map(|section| EntryKey::Reasoning {
                response,
                block: block.clone(),
                section,
            })
            .collect();
        assert_eq!(keys, expected);
        let definitions = "[ref]: http://example.invalid\n\n";
        let titles: Vec<_> = running.iter().map(Entry::title).collect();
        let first = Title::markdown("**First [ref]**", definitions, false);
        let third = Title::markdown("*Third*", definitions, true);
        assert_eq!(titles, [Some(&first), Some(&third)]);
        let timing: Vec<_> = running.iter().map(|entry| entry.timing).collect();
        assert_eq!(timing, [Timing::Untimed, Timing::Since(1_000)]);
    }

    #[test]
    fn text_visibility_preserves_whitespace_and_failed_response_attribution() {
        let rows = |live: &ObservedResponse| {
            response_entries(RequestSeq::default(), live, &View::default(), "Agent", 0)
        };
        for text in ["", "\n\n", "  "] {
            assert!(rows(&response(text)).is_empty());
        }
        let blocks = response("\n\n  Actual answer.\n").blocks().to_vec();
        let disconnected = TurnFailure::from(Failure::Other("disconnected".into()));
        for (how, label, surface) in [
            (
                Settlement::Committed(MessageSeq::default()),
                "Agent",
                Surface::Agent,
            ),
            (
                Settlement::Failed(disconnected),
                "Incomplete response",
                Surface::Error,
            ),
        ] {
            let live = ObservedResponse::Settled {
                blocks: blocks.clone(),
                how,
            };
            let rows = rows(&live);
            assert_eq!(rows[0].title(), Some(&Title::plain(label)));
            assert_eq!(rows[0].body(), "\n\n  Actual answer.\n");
            assert_eq!(rows[0].surface, surface);
        }
    }
}
