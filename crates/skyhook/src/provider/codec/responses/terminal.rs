//! Terminal status, the terminal output as each item's latest statement, usage
//! accounting, and safe tool discard.
use super::decoder::Item;
use super::events::Event;
use super::native::{self, ItemStatus, NativeItem, is_foreign};
use super::*;
use crate::provider::codec::{
    common::{StopReason, position},
    usage::{Counters, InputAccounting, Observed, Spelling},
};

const USAGE: Spelling = Spelling {
    input: &["/input_tokens"],
    cached: &["/input_tokens_details/cached_tokens"],
    written: &["/input_tokens_details/cache_write_tokens"],
    output: &["/output_tokens"],
};

impl Decoder {
    /// Complete the response from its terminal event.
    pub(super) fn terminal(
        &mut self,
        event: &Value,
        kind: Event,
        events: &mut Vec<ResponseEvent>,
    ) -> Result<(), ProviderError> {
        let response = event
            .get("response")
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
        // An output that holds items is the response, in its order, whatever IDs it
        // regenerated and however few of its items are represented; some services
        // leave the output empty, and the items as streamed stand.
        let output = match response.get("output") {
            None => &[][..],
            Some(_) => array(response, "output")?.as_slice(),
        };
        let mut named = Vec::new();
        for raw in output.iter().filter(|raw| !is_foreign(raw)) {
            let native = NativeItem::parse(raw)?;
            let at = self.item(Some(native.id), None, native.kind)?;
            let item = self.items.get_mut(&at).expect("resolved item");
            item.state(raw, native.status);
            named.push(at);
        }
        if !output.is_empty() {
            // Each item keeps its position unless that would put it before one the
            // output names earlier. Positions move only here, after the last lookup
            // by ID or output index, which the end of the response leaves behind.
            let mut items = BTreeMap::new();
            let mut next = 0;
            for at in named {
                if let Some(item) = self.items.remove(&at) {
                    let at = at.max(next);
                    next = at
                        .checked_add(1)
                        .ok_or_else(|| NATIVE.error("output index overflow"))?;
                    items.insert(at, item);
                }
            }
            self.items = items;
        }
        // Even syntactically complete tools are unsafe on an abnormal stop; they
        // never become executable calls.
        let truncated = finish != Finish::Normal;
        let mut items = Vec::new();
        for (at, item) in &self.items {
            if truncated && item.kind == ItemKind::ToolCall {
                continue;
            }
            // An item the server never stated did not provably finish, and tolerating
            // omitted fields never overrides an item's own word that it stopped short.
            match (&item.statement, item.status) {
                _ if truncated => {}
                (None, _) => {
                    return Err(NATIVE.error("terminal response omitted a streamed output item"));
                }
                (Some(_), Some(ItemStatus::InProgress | ItemStatus::Incomplete)) => {
                    return Err(NATIVE.error("normal response holds an unfinished output item"));
                }
                (Some(_), None | Some(ItemStatus::Completed)) => {}
            }
            items.push(self.build(*at, item)?);
        }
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

    /// An item as its latest statement says, with the text it leaves out as streamed.
    fn build(&self, at: usize, item: &Item) -> Result<AssistantItem, ProviderError> {
        let (id, position) = (item.id.clone(), position(at)?);
        let stated = match (&item.statement, item.kind) {
            (statement, ItemKind::ToolCall) => {
                let raw = statement
                    .as_ref()
                    .expect("calls are built only once stated");
                let call = native::function_call(raw)?;
                // Placeholder final arguments must not erase streamed ones.
                let call = if call.arguments().is_empty() && !item.arguments.trim().is_empty() {
                    let arguments = Value::Object(arguments(&item.arguments)?);
                    ToolCall::new(call.id(), call.name(), arguments)
                        .map_err(|error| NATIVE.error(error.to_string()))?
                } else {
                    call
                };
                return Ok(AssistantItem::ToolCall { id, position, call });
            }
            (None, _) => BTreeMap::new(),
            (Some(raw), kind) => final_parts(raw, kind)?,
        };
        let mut parts = item.parts.clone();
        parts.extend(stated.clone());
        if item.kind == ItemKind::Reasoning {
            let received: Vec<_> = item.parts.keys().copied().collect();
            if let Some(content) = reasoning::restated(&parts, &stated, &received) {
                parts.retain(|part, _| reasoning::in_content(*part) != content);
            }
        }
        let blocks = parts
            .iter()
            .map(|(part, text)| {
                Ok(TextBlock {
                    id: item.block_ref(*part).block,
                    position: crate::provider::codec::common::position(*part)?,
                    text: text.clone(),
                })
            })
            .collect::<Result<Vec<_>, ProviderError>>()?;
        Ok(match item.kind {
            ItemKind::Reasoning => AssistantItem::Reasoning {
                id,
                position,
                blocks,
                replay: item.statement.as_ref().map(|raw| {
                    let payload = reasoning::replayed(raw, &parts);
                    replay(
                        ReplayFormat::Responses,
                        &self.model,
                        &self.scope,
                        payload,
                        Binding::Free,
                    )
                }),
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
    fn abnormal_terminal_discards_tools_but_preserves_reasoning_and_usage() {
        let (partial, whole) = ("{\"query\":", "{\"query\":\"rust\"}");
        let (max_tokens, refusal) = (
            ("max_output_tokens", CutReason::MaxTokens),
            ("content_filter", CutReason::Refusal),
        );
        for (tag, restated, output_done, (detail, reason), args) in [
            ("response.incomplete", true, false, max_tokens, partial),
            ("response.incomplete", false, true, refusal, partial),
            ("response.completed", false, true, refusal, whole),
            ("response.completed", true, false, max_tokens, whole),
        ] {
            let native = reasoning_item();
            let text = message("text", "partial answer");
            let mut call = call_item();
            call["arguments"] = json!(args);
            let mut initial_call = call.clone();
            initial_call["arguments"] = json!("");
            let mut frames = vec![
                added(0, native.clone()),
                done(0, native.clone()),
                added(1, initial_call),
                added(2, text.clone()),
                done(2, text.clone()),
                json!({"type":"response.function_call_arguments.delta", "output_index":1,
                    "item_id":"fc_1", "delta":args}),
                json!({"type":"response.function_call_arguments.done", "output_index":1,
                    "item_id":"fc_1", "arguments":args}),
            ];
            if output_done {
                frames.push(done(1, call.clone()));
            }
            // Cached tokens are clamped to the prompt, and an unusable counter is absent.
            let (reported, cached) = if tag == "response.completed" {
                (json!(30), Some(20))
            } else {
                (json!("garbage"), None)
            };
            let usage = json!({"input_tokens":20,"output_tokens":11,
                "input_tokens_details":{"cached_tokens":reported}});
            frames.push(json!({"type":tag, "response":{
                "status":"incomplete", "incomplete_details":{"reason":detail},
                "output":if restated { vec![native.clone(), call, text] } else { vec![] },
                "usage":usage}}));
            let case = format!("{tag} {restated} {output_done} {detail}");
            let reduced = assemble_with(decoder(), frames).unwrap();
            assert_eq!(reduced.completion.outcome(), Outcome::Cut(reason), "{case}");
            let usage = reduced.usage;
            assert_eq!(usage.output_tokens.unwrap(), 11);
            let input = 20 - cached.unwrap_or_default();
            assert_eq!(usage.input_tokens, Some(input), "{case}");
            assert_eq!(usage.cached_input_tokens, cached, "{case}");
            let items = reduced.items();
            assert_eq!(items.len(), 2, "{case}");
            assert!(items.iter().all(|item| item.call().is_none()));
            assert_eq!(items[1].text_content().as_deref(), Some("partial answer"));
            assert_eq!(items[0].replay().unwrap().payload, native);
            // The call streamed for display before it was cut.
            assert_eq!(reduced.streamed(ItemKind::ToolCall), [args], "{case}");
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
    fn an_output_of_unrepresented_items_replaces_the_streamed_ones() {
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
        assert!(reduced.items().is_empty());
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

    /// A completed status that still says why the response stopped is a cut; a null
    /// reason says nothing.
    #[test]
    fn a_completed_status_with_a_reason_to_stop_is_a_cut() {
        for (details, outcome, calls) in [
            (
                json!({"reason":"max_output_tokens"}),
                Outcome::Cut(CutReason::MaxTokens),
                0,
            ),
            (json!({"reason":null}), Outcome::ToolUse, 1),
            (Value::Null, Outcome::ToolUse, 1),
        ] {
            let frames = vec![
                added(0, call_item()),
                done(0, call_item()),
                json!({"type":"response.completed", "response":{"status":"completed",
                "incomplete_details":details, "output":[call_item()]}}),
            ];
            let reduced = assemble(frames).unwrap();
            assert_eq!(reduced.completion.outcome(), outcome);
            let items = reduced.items();
            assert_eq!(
                items.iter().filter(|item| item.call().is_some()).count(),
                calls
            );
        }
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
