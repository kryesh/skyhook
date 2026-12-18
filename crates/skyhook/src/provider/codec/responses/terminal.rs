//! Terminal status, the terminal output as each item's latest statement, usage
//! accounting, and safe tool discard.
use super::decoder::Item;
use super::events::Event;
use super::native::{self, ItemStatus};
use super::*;
use crate::provider::codec::{
    common::{StopReason, position},
    usage::{Counters, InputAccounting, Observed, Spelling},
};
use std::collections::btree_map::Entry;

const USAGE: Spelling = Spelling {
    input: &["/input_tokens"],
    cached: &["/input_tokens_details/cached_tokens"],
    written: &["/input_tokens_details/cache_write_tokens"],
    output: &["/output_tokens"],
};

impl Item {
    fn complete(&self) -> bool {
        self.statement.is_some() && matches!(self.status, None | Some(ItemStatus::Completed))
    }

    fn finish_parts(&mut self) -> Result<(), ProviderError> {
        if self.kind == ItemKind::ToolCall {
            return Ok(());
        }
        let mut stated = match &self.statement {
            Some(raw) => final_parts(raw, self.kind)?,
            None => BTreeMap::new(),
        };
        stated.retain(|part, text| !text.is_empty() || !self.parts.contains_key(part));
        if self.kind == ItemKind::Reasoning {
            reasoning::merge(&mut self.parts, stated);
        } else {
            self.parts.extend(stated);
        }
        Ok(())
    }

    fn readable(&self) -> Option<(bool, String)> {
        let text = self.parts.values().map(String::as_str).collect::<String>();
        (!text.is_empty()).then_some((self.kind == ItemKind::Reasoning, text))
    }
}

impl Decoder {
    /// Complete the response from its terminal event.
    pub(super) fn terminal(
        &mut self,
        event: &mut Value,
        kind: Event,
        events: &mut Vec<ResponseEvent>,
    ) -> Result<(), ProviderError> {
        let response = event
            .get_mut("response")
            .ok_or_else(|| NATIVE.error("missing final response"))?;
        let reason = response
            .pointer("/incomplete_details/reason")
            .filter(|reason| !reason.is_null());
        // An incomplete response names why, and never a normal finish.
        let cut = || {
            Finish::of(
                reason
                    .and_then(Value::as_str)
                    .and_then(StopReason::read)
                    .filter(|reason| *reason != StopReason::Normal),
            )
        };
        let finish = match NATIVE.string(response, "status")? {
            "incomplete" => cut(),
            "completed" if kind == Event::Completed && reason.is_none() => Finish::Normal,
            // A completed response that still says why it stopped short was cut.
            "completed" if kind == Event::Completed => cut(),
            _ => return Err(NATIVE.error("terminal response status disagrees with event")),
        };
        // An error finish fails the attempt whatever state its output is in.
        if let Finish::Error(_) = finish {
            return finish.complete(Vec::new()).map(drop);
        }
        // A nonempty list names the executable calls, even if it consists
        // entirely of hosted tools. Some services leave the list empty.
        let output = match response.get_mut("output").map(Value::take) {
            None => Vec::new(),
            Some(Value::Array(output)) => output,
            Some(_) => return Err(NATIVE.error("missing or invalid output")),
        };
        let items = self.reconcile(output, finish)?;
        // The one report is final; the prompt total includes its cached part.
        if let Some(usage) = response
            .get("usage")
            .and_then(|usage| Observed::read(usage, &USAGE))
        {
            let usage = Counters::new(InputAccounting::PromptTotal).observe(usage);
            events.push(ResponseEvent::Usage(usage));
        }
        self.completed = true;
        events.push(ResponseEvent::End(finish.complete(items)?));
        Ok(())
    }

    fn reconcile(
        &mut self,
        output: Vec<Value>,
        finish: Finish,
    ) -> Result<Vec<AssistantItem>, ProviderError> {
        let last_streamed = self.items.keys().next_back().copied();
        let named: Vec<_> = if output.is_empty() {
            std::mem::take(&mut self.items).into_iter().collect()
        } else {
            // Resolve all statements before taking each item in first mention order.
            let mut order = Vec::new();
            for raw in output {
                if let Some(at) = self.output_item(raw, None, true)? {
                    order.push(at);
                }
            }
            order
                .into_iter()
                .filter_map(|at| self.items.remove_entry(&at))
                .collect()
        };
        let mut items = BTreeMap::new();
        let mut omitted = BTreeMap::<_, Vec<usize>>::new();
        for (at, mut item) in std::mem::take(&mut self.items).into_iter().rev() {
            if item.kind == ItemKind::ToolCall || !item.complete() {
                continue;
            }
            item.finish_parts()?;
            if let Some(text) = item.readable() {
                omitted.entry(text).or_default().push(at);
                items.insert(at, item);
            }
        }
        let mut next = 0;
        for (mut at, mut item) in named {
            if finish == Finish::Normal {
                if item.statement.is_none() {
                    return Err(NATIVE.error("terminal response omitted a streamed output item"));
                }
                if !item.complete() {
                    return Err(NATIVE.error("normal response holds an unfinished output item"));
                }
            } else if item.kind == ItemKind::ToolCall {
                // Even syntactically complete calls are discarded on a cut.
                continue;
            }
            item.finish_parts()?;
            // A new ID restating the same readable text takes the place of
            // one omitted occurrence, earliest first.
            if !omitted.is_empty()
                && last_streamed.is_some_and(|last| at > last)
                && let Some(text) = item.readable()
                && let Some(previous) = omitted.get_mut(&text).and_then(Vec::pop)
            {
                items.remove(&previous);
                at = previous;
            }
            // Respect terminal order without displacing omitted readable items.
            next = next.max(at);
            loop {
                let slot = items.entry(next);
                next = next
                    .checked_add(1)
                    .ok_or_else(|| NATIVE.error("output index overflow"))?;
                if let Entry::Vacant(slot) = slot {
                    slot.insert(item);
                    break;
                }
            }
        }
        items
            .into_iter()
            .map(|(at, item)| self.build(at, item))
            .collect()
    }

    fn build(&self, at: usize, item: Item) -> Result<AssistantItem, ProviderError> {
        let Item {
            id,
            kind,
            parts,
            statement,
            function,
            ..
        } = item;
        let position = position(at)?;
        if let (Some(raw), ItemKind::ToolCall) = (&statement, kind) {
            let call = function.finish(raw)?;
            return Ok(AssistantItem::ToolCall { id, position, call });
        }
        let replay = if kind == ItemKind::Reasoning {
            statement.map(|raw| {
                replay(
                    ReplayFormat::Responses,
                    &self.model,
                    &self.scope,
                    reasoning::replayed(raw, &parts),
                    Binding::Free,
                )
            })
        } else {
            None
        };
        let blocks = parts
            .into_iter()
            .map(|(part, text)| {
                Ok(TextBlock {
                    id: native::part_id(kind, part),
                    position: crate::provider::codec::common::position(part)?,
                    text,
                })
            })
            .collect::<Result<_, ProviderError>>()?;
        Ok(match kind {
            ItemKind::Reasoning => AssistantItem::Reasoning {
                id,
                position,
                blocks,
                replay,
            },
            _ => AssistantItem::Text {
                id,
                position,
                blocks,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;
    use skyhook_display::provider::ProviderErrorKind;

    #[test]
    fn only_normal_terminal_output_authorizes_complete_calls() {
        let incomplete = Outcome::Cut(CutReason::Incomplete);
        for (event, status, implicit) in [
            ("response.completed", "completed", Outcome::ToolUse),
            ("response.completed", "incomplete", incomplete),
            ("response.incomplete", "incomplete", incomplete),
        ] {
            for (reason, outcome) in [
                (None, implicit),
                (
                    Some("max_output_tokens"),
                    Outcome::Cut(CutReason::MaxTokens),
                ),
                (Some("content_filter"), Outcome::Cut(CutReason::Refusal)),
            ] {
                assert_terminal(event, status, reason, outcome);
            }
        }
    }

    fn assert_terminal(event: &str, status: &str, reason: Option<&str>, outcome: Outcome) {
        for (args, complete) in [(r#"{"n":1}"#, true), ("{", false)] {
            let call = function("f", "call", args);
            let malformed = function("f", "call", "{");
            let mut silent = call.clone();
            silent.as_object_mut().unwrap().remove("arguments");
            // The same input can come solely from the item, the terminal,
            // or the stream. Silence cannot turn malformed input into {}.
            for (stream, done_item, output, valid) in [
                (Some(args), Some(&call), None, complete),
                (Some(args), None, Some(&call), complete),
                (None, Some(&malformed), Some(&call), complete),
                (Some(args), Some(&silent), Some(&silent), complete),
                (None, Some(&call), Some(&silent), complete),
                (Some("{"), Some(&call), Some(&silent), complete),
                (Some(r#"{"old":1}"#), Some(&call), Some(&silent), false),
            ] {
                let mut frames = vec![added(0, function("f", "call", ""))];
                if let Some(text) = stream {
                    frames.push(json!({"type":"response.function_call_arguments.delta", "item_id":"f", "delta":text}));
                    frames.push(json!({"type":"response.function_call_arguments.done", "item_id":"f", "arguments":text}));
                }
                if let Some(item) = done_item {
                    frames.push(done(0, item.clone()));
                }
                frames.push(json!({"type":event, "response":{"status":status,
                        "incomplete_details":{"reason":reason}, "output":output.as_slice()}}));
                let result = assemble(frames);
                if outcome == Outcome::ToolUse && !valid {
                    assert_eq!(result.err().unwrap().kind(), ProviderErrorKind::Protocol);
                    continue;
                }
                let reduced = result.unwrap();
                assert_eq!(reduced.streamed(ItemKind::ToolCall), stream.as_slice());
                assert_eq!(
                    reduced.completion.outcome(),
                    outcome,
                    "{event} {status} {reason:?}"
                );
                let expected = (outcome == Outcome::ToolUse).then(|| {
                    AssistantItem::tool_call(
                        "f",
                        0,
                        ToolCall::new("call", "lookup", json!({"n":1})).unwrap(),
                    )
                });
                assert_eq!(reduced.items(), expected.as_slice());
            }
        }
    }

    #[test]
    fn a_cut_preserves_text_reasoning_replay_and_usage() {
        let native = reasoning_item();
        let text = message("text", "partial answer");
        for (reported, cached) in [(json!(30), Some(20)), (json!("garbage"), None)] {
            let reduced = assemble(vec![
                done(0, native.clone()),
                done(1, call_item()),
                done(2, text.clone()),
                json!({"type":"response.incomplete", "response":{"status":"incomplete",
                    "incomplete_details":{"reason":"max_output_tokens"},"output":[],
                    "usage":{"input_tokens":20,"output_tokens":11,
                        "input_tokens_details":{"cached_tokens":reported}}}}),
            ])
            .unwrap();
            assert_eq!(reduced.usage.output_tokens, Some(11));
            assert_eq!(
                reduced.usage.input_tokens,
                Some(20 - cached.unwrap_or_default())
            );
            assert_eq!(reduced.usage.cached_input_tokens, cached);
            let items = reduced.items();
            assert_eq!(items.len(), 2);
            assert_eq!(items[1].text_content().as_deref(), Some("partial answer"));
            assert_eq!(items[0].replay().unwrap().payload, native);
        }
    }

    /// A terminal output may leave out streamed items only once every one has finished.
    #[test]
    fn an_empty_terminal_output_needs_every_streamed_item_finished() {
        let text = message("msg", "hello");
        let finished = vec![added(0, text.clone()), done(0, text), completed(vec![])];
        assert!(assemble_with(decoder(), finished).is_ok());
        let open = json!({"type":"message", "id":"msg", "role":"assistant", "content":[]});
        let frames = vec![added(0, open), delta("msg", "hel"), completed(vec![])];
        let error = assemble_with(decoder(), frames).err().unwrap();
        assert_eq!(error.kind(), ProviderErrorKind::Protocol);
    }

    /// An output of items this codec does not represent is still the response: a call
    /// it leaves out never runs.
    #[test]
    fn an_output_of_unrepresented_items_preserves_text_but_not_calls() {
        let hosted = json!({"type":"web_search_call", "id":"ws_1", "status":"completed"});
        let text = message("msg", "hello");
        let frames = vec![
            added(0, call_item()),
            done(0, call_item()),
            added(1, text.clone()),
            done(1, text),
            completed(vec![hosted]),
        ];
        let reduced = assemble(frames).unwrap();
        assert_eq!(reduced.completion.outcome(), Outcome::Answer);
        assert_eq!(reduced.items().len(), 1);
        assert_eq!(reduced.items()[0].text_content().as_deref(), Some("hello"));
    }

    #[test]
    fn terminal_messages_only_replace_the_items_they_restate() {
        let hosted = json!({"type":"web_search_call", "id":"ws_1"});
        for (terminal, expected) in [
            (message("b", "second"), vec!["first", "second"]),
            (message("fresh", "first"), vec!["first", "second"]),
            (message("fresh", "second"), vec!["first", "second"]),
            (message("fresh", "third"), vec!["first", "second", "third"]),
        ] {
            let reduced = assemble(vec![
                done(0, message("a", "first")),
                done(1, message("b", "second")),
                done(2, call_item()),
                completed(vec![hosted.clone(), terminal]),
            ])
            .unwrap();
            let texts: Vec<_> = reduced
                .items()
                .iter()
                .map(|item| item.text_content().unwrap())
                .collect();
            assert_eq!(texts, expected);
        }
        // A regenerated ID replaces the first matching omission. The next
        // terminal item must cross any remaining omissions to stay in order.
        let reduced = assemble(vec![
            done(0, message("a", "first")),
            done(1, message("b", "same")),
            done(2, message("c", "same")),
            completed(vec![message("fresh", "same"), message("a", "first")]),
        ])
        .unwrap();
        let ids: Vec<_> = reduced
            .items()
            .iter()
            .map(|item| item.id().as_str())
            .collect();
        assert_eq!(ids, ["fresh", "c", "a"]);
    }

    #[test]
    fn empty_terminal_parts_leave_completed_text_in_place() {
        let reduced = assemble(vec![
            done(0, message("m", "hello")),
            completed(vec![message("m", "")]),
        ])
        .unwrap();
        assert_eq!(reduced.items()[0].text_content().as_deref(), Some("hello"));
    }

    #[test]
    fn a_restated_call_must_agree_even_if_its_item_id_changes() {
        let call = function("streamed", "call", r#"{"x":1}"#);
        let other = function("other", "new", "{}");
        for id in ["streamed", "fresh"] {
            let repeated = function(id, "call", r#"{ "x": 1 }"#);
            let frames = |item| vec![done(0, call.clone()), completed(vec![other.clone(), item])];
            let reduced = assemble(frames(repeated.clone())).unwrap();
            let ids: Vec<_> = reduced.completion.calls().map(ToolCall::id).collect();
            assert_eq!(ids, ["new", "call"]);
            for (key, value) in [("name", "different"), ("arguments", r#"{"x":2}"#)] {
                let mut changed = repeated.clone();
                changed[key] = json!(value);
                let error = assemble(frames(changed)).err().unwrap();
                assert_eq!(error.kind(), ProviderErrorKind::Protocol);
                assert!(error.message.contains("conflict"));
            }
        }
    }

    #[test]
    fn a_complete_call_must_agree_with_its_added_header() {
        let initial = added(0, function("f", "call", ""));
        let arguments = json!({"type":"response.function_call_arguments.done", "item_id":"f", "arguments":r#"{"n":1}"#});
        for (key, value) in [("name", "search"), ("call_id", "other")] {
            let mut terminal = function("f", "call", r#"{"n":1}"#);
            terminal[key] = json!(value);
            let error = assemble(vec![
                initial.clone(),
                arguments.clone(),
                completed(vec![call_item(), terminal]),
            ])
            .err()
            .unwrap();
            assert_eq!(error.kind(), ProviderErrorKind::Protocol);
            assert!(error.message.contains("conflict"));
        }
    }

    #[test]
    fn complete_arguments_must_agree_across_statements() {
        let initial = added(0, function("f", "call", ""));
        let delta = json!({"type":"response.function_call_arguments.delta", "item_id":"f", "delta":r#"{"n":1}"#});
        let stated = |n| json!({"type":"response.function_call_arguments.done", "item_id":"f", "arguments":json!({"n":n}).to_string()});
        for (stream, args) in [
            (vec![delta.clone()], r#"{"n":2}"#),
            (vec![stated(1)], r#"{"n":2}"#),
            (vec![stated(1), delta.clone()], r#"{"n":2}"#),
            (
                vec![stated(1), done(0, function("f", "call", "{"))],
                r#"{"n":2}"#,
            ),
            (vec![delta, stated(2)], ""),
        ] {
            for id in ["f", "fresh"] {
                let mut frames = vec![initial.clone()];
                frames.extend(stream.clone());
                frames.push(completed(vec![call_item(), function(id, "call", args)]));
                let error = assemble(frames).err().unwrap();
                assert_eq!(error.kind(), ProviderErrorKind::Protocol);
                assert!(error.message.contains("conflict"));
            }
        }
    }

    /// An item's own word that it stopped short contradicts a normal finish, so it
    /// never runs, whether the terminal output restates it, restates it silent on its
    /// status or leaves it out; a cut keeps such text and drops such a call, as for
    /// any cut.
    #[test]
    fn an_unfinished_item_fails_a_normal_finish_and_survives_a_cut() {
        for status in ["incomplete", "in_progress"] {
            for item in [call_item(), message("msg", "partial")] {
                let text = item["type"] == "message";
                let mut unfinished = item.clone();
                unfinished["status"] = json!(status);
                let mut silent = item.clone();
                silent.as_object_mut().unwrap().remove("status");
                for output in [vec![unfinished.clone()], vec![silent], vec![]] {
                    let frames = |terminal| {
                        vec![
                            added(0, item.clone()),
                            done(0, unfinished.clone()),
                            terminal,
                        ]
                    };
                    let error = assemble(frames(completed(output.clone()))).err().unwrap();
                    assert_eq!(error.kind(), ProviderErrorKind::Protocol, "{status}");
                    let cut = json!({"type":"response.incomplete", "response":{"status":"incomplete",
                        "incomplete_details":{"reason":"max_output_tokens"}, "output":output}});
                    let reduced = assemble(frames(cut)).unwrap();
                    assert_eq!(
                        reduced.completion.outcome(),
                        Outcome::Cut(CutReason::MaxTokens)
                    );
                    let items = reduced.items();
                    assert!(items.iter().all(|item| item.call().is_none()));
                    assert_eq!(items.len(), usize::from(text), "{status}");
                }
            }
        }
        let mut unknown = call_item();
        unknown["status"] = json!("paused");
        assert!(assemble(vec![added(0, unknown)]).is_err());
    }

    #[test]
    fn context_overflow_wins_over_open_items() {
        let text = json!({"type":"message", "id":"msg", "role":"assistant", "content":[]});
        let frames = vec![
            added(0, text),
            delta("msg", "partial"),
            json!({"type":"response.incomplete", "response":{"status":"incomplete",
            "incomplete_details":{"reason":"model_context_window_exceeded"}, "output":[]}}),
        ];
        let error = assemble_with(decoder(), frames).err().unwrap();
        assert_eq!(error.kind(), ProviderErrorKind::ContextWindowExceeded);
    }
}
