//! Parse native SSE envelopes into the one Chat choice this codec follows.
use super::super::{NATIVE, wire};
use crate::provider::{
    codec::{
        common::lenient_u64,
        errors::{self, ErrorSignals},
        usage::{Observed, Spelling},
    },
    http::transport::SseEvent,
};
use serde_json::Value;
use skyhook_display::provider::ProviderError;

/// The OpenAI spelling, with the Messages one some servers pass through.
const USAGE: Spelling = Spelling {
    input: &["/prompt_tokens", "/input_tokens"],
    cached: &[
        "/prompt_tokens_details/cached_tokens",
        "/cache_read_input_tokens",
    ],
    written: &[
        "/prompt_tokens_details/cache_write_tokens",
        "/cache_creation_input_tokens",
    ],
    output: &["/completion_tokens", "/output_tokens"],
};

/// `None` marks `[DONE]`. Chunks that carry no recognizable choice or usage
/// decode as empty, so vendor keepalives and metadata packets are harmless.
pub(super) fn decode(
    event: &SseEvent,
    signals: ErrorSignals,
) -> Result<Option<wire::Chunk>, ProviderError> {
    let is_error_event = event.event.as_deref() == Some("error");
    if event.data.trim() == "[DONE]" {
        if is_error_event {
            return Err(NATIVE.error("error event contained [DONE]"));
        }
        return Ok(None);
    }
    let mut value: Value =
        serde_json::from_str(&event.data).map_err(|_| NATIVE.error("invalid SSE JSON"))?;
    if value.get("error").is_some_and(|value| !value.is_null()) || is_error_event {
        let reading = errors::read::<errors::Code>(&value);
        return Err(errors::classify(None, &value, reading, signals, None));
    }
    // Follow choice zero; servers may omit its index or send extra choices.
    let choice = value
        .get_mut("choices")
        .and_then(Value::as_array_mut)
        .and_then(|choices| {
            choices
                .iter_mut()
                .filter(|choice| choice.is_object())
                .find(|choice| match choice.get("index") {
                    None | Some(Value::Null) => true,
                    Some(index) => lenient_u64(index) == Some(0),
                })
        })
        .map(|choice| {
            serde_json::from_value::<wire::Choice>(choice.take())
                .map_err(|_| NATIVE.error("invalid choice shape"))
        })
        .transpose()?;
    let usage = value
        .get("usage")
        .and_then(|usage| Observed::read(usage, &USAGE));
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned);
    Ok(Some(wire::Chunk { id, choice, usage }))
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use serde_json::{Value, json};
    use skyhook_display::provider::protocol::{Outcome, ResponseEvent};

    /// Decodes `packet` before content, after content, and after a normal
    /// finish without producing output or failing the stream.
    fn assert_ignored_at_every_stage(packet: Value) {
        for stage in 0..3 {
            let mut decoder = decoder();
            let prefix = [delta(json!({"content":"answer"})), end("stop")];
            for frame in prefix.into_iter().take(stage) {
                decoder.decode(&frame).unwrap();
            }
            let events = decoder.decode(&event(packet.clone())).unwrap();
            assert!(
                events
                    .iter()
                    .all(|event| matches!(event, ResponseEvent::Usage(_))),
                "{stage}: {packet}"
            );
        }
    }

    #[test]
    fn choice_zero_is_selected_leniently() {
        for choices in [
            json!([{"index":null,"delta":{"content":"answer"}}]),
            json!([{"index":"0","delta":{"content":"answer"}}]),
            json!([{"index":0.0,"delta":{"content":"answer"}}]),
            json!([{"index":1,"delta":{"content":"other"}},{"index":0,"delta":{"content":"answer"}}]),
            json!([{"delta":{"content":"answer"}},{"delta":{"content":"other"}}]),
            json!([null, {"index":0,"delta":{"content":"answer"}}]),
        ] {
            let (items, _, _) = decode(vec![event(json!({"choices":choices})), end("stop")]);
            assert_eq!(contents(&items), [text("answer")], "{choices}");
        }
        for index in [json!(1), json!(-1), json!(0.5), json!(true)] {
            assert_ignored_at_every_stage(
                json!({"choices":[{"index":index,"delta":{"content":"x"}}]}),
            );
        }
    }

    #[test]
    fn malformed_placeholders_are_ignored_but_errors_are_not() {
        let mut packets = vec![
            Value::Null,
            json!(false),
            json!(0),
            json!(""),
            json!([]),
            json!({"choices":[[0, {}, null]]}),
            json!({"usage":[1, 1, 2]}),
            json!({"object":"chat.completion"}),
        ];
        for value in [json!(false), json!(0), json!(""), json!({})] {
            packets.push(json!({ "choices": value }));
            packets.push(json!({"choices":[{"delta":value}]}));
            packets.push(json!({"choices":[{"finish_reason":value}]}));
            packets.push(json!({ "usage": value }));
        }
        for field in [
            "role",
            "content",
            "refusal",
            "reasoning",
            "reasoning_content",
            "tool_calls",
        ] {
            for value in [json!(false), json!(0), json!({})] {
                let mut packet = json!({"choices":[{"delta":{}}]});
                packet["choices"][0]["delta"][field] = value;
                packets.push(packet);
            }
        }
        packets.into_iter().for_each(assert_ignored_at_every_stage);
        for choices in [None, Some(Value::Null), Some(json!([]))] {
            let mut packet = json!({"error":{"type":"server_error","message":"upstream"}});
            if let Some(choices) = &choices {
                packet["choices"] = choices.clone();
            }
            let mut decoder = decoder();
            assert!(decoder.decode(&event(packet)).is_err());
            assert!(decoder.finish().is_err());
        }
        let mut decoder = decoder();
        assert!(decoder.decode(&sse(None, "{not json")).is_err());
        // Unknown fields, and known ones with unusable shapes, beside content.
        for field in [
            "unknown",
            "audio",
            "provider_specific_fields",
            "thinking_blocks",
            "reasoning_details",
        ] {
            for value in [
                json!(""),
                json!(false),
                json!(0),
                json!([]),
                json!({"data":"x"}),
            ] {
                let mut payload = json!({"content":"answer"});
                payload[field] = value;
                let (items, _, _) = decode(vec![delta(payload), end("stop")]);
                assert_eq!(contents(&items), [text("answer")]);
            }
        }
    }

    #[test]
    fn non_stream_choice_output_is_decoded() {
        for choice in [
            json!({"message":{"role":"assistant","content":"answer"}}),
            json!({"message":{"content":"answer"}, "delta":null}),
        ] {
            let mut choice = choice;
            choice["finish_reason"] = json!("stop");
            let (items, _, outcome) = decode(vec![event(json!({ "choices": [choice] }))]);
            assert_eq!(outcome, Outcome::Answer);
            assert_eq!(contents(&items), [text("answer")]);
        }
        // A whole message lists calls, not fragments. Even identical anonymous
        // calls with no input have distinct positions and IDs.
        for function in [json!({"name":"run"}), json!({"name":"run","arguments":""})] {
            let packet = event(json!({"choices":[{"finish_reason":"tool_calls",
                "message":{"tool_calls":[{"function":function}, {"function":function}]}}]}));
            for frames in [
                vec![packet.clone()],
                vec![delta(json!({"content":"answer"})), packet],
            ] {
                let (items, _, outcome) = decode(frames);
                let calls: Vec<_> = items.iter().filter_map(|item| item.call()).collect();
                assert_eq!(outcome, Outcome::ToolUse);
                assert_eq!(calls.len(), 2);
                assert_ne!(calls[0].id(), calls[1].id());
                assert!(
                    calls
                        .iter()
                        .all(|call| call.name() == "run" && call.arguments().is_empty())
                );
            }
        }
    }

    #[test]
    fn native_in_band_errors_are_classified_with_server_text() {
        use skyhook_display::provider::ProviderErrorKind;
        let error = json!({"code":"context_length_exceeded","message":"prompt too long"});
        let mut named = event(error.clone());
        named.event = Some("error".into());
        for frame in [event(json!({ "error": error })), named] {
            let mut decoder = decoder();
            let error = decoder.decode(&frame).unwrap_err();
            assert_eq!(error.kind(), ProviderErrorKind::ContextWindowExceeded);
            assert!(error.message.ends_with(": prompt too long"));
            assert!(decoder.finish().is_err());
        }
    }

    #[test]
    fn full_message_after_streamed_deltas_adds_only_what_is_missing() {
        let call =
            json!([{"id":"c","type":"function","function":{"name":"run","arguments":"{\"a\":1}"}}]);
        let full = |message: Value, finish: &str| {
            event(json!({"choices":[{"delta":{},"message":message,"finish_reason":finish}]}))
        };
        // Only reasoning streamed: the answer and tool call come from the message.
        let (items, _, outcome) = decode(vec![
            delta(json!({"reasoning_content":"thinking"})),
            full(json!({"content":"answer","tool_calls":call}), "tool_calls"),
        ]);
        assert_eq!(outcome, Outcome::ToolUse);
        assert_eq!(items.len(), 3);
        assert_eq!(contents(&items)[1], text("answer"));
        // An identical repeat adds nothing.
        let (items, _, outcome) = decode(vec![
            delta(json!({"content":"hello"})),
            full(json!({"content":"hello"}), "stop"),
        ]);
        assert_eq!(
            (outcome, contents(&items)),
            (Outcome::Answer, vec![text("hello")])
        );
        let streamed =
            json!([{"index":0,"id":"c","function":{"name":"run","arguments":"{\"a\":1}"}}]);
        let (items, _, outcome) = decode(vec![
            delta(json!({"tool_calls":streamed})),
            full(json!({"tool_calls":streamed}), "tool_calls"),
        ]);
        assert_eq!((outcome, items.len()), (Outcome::ToolUse, 1));
        // A repeat that adds a tool call adds just the call.
        let (items, _, _) = decode(vec![
            delta(json!({"content":"answer"})),
            full(json!({"content":"answer","tool_calls":call}), "tool_calls"),
        ]);
        assert_eq!(items.len(), 2);
        assert_eq!(contents(&items)[0], text("answer"));
        // Text the stream did not finish is completed.
        let (items, _, _) = decode(vec![
            delta(json!({"content":"hel"})),
            full(json!({"content":"hello"}), "stop"),
        ]);
        assert_eq!(contents(&items), [text("hello")]);
        // Trimmed or reformatted text leaves the streamed content as it is.
        for (streamed, message, expected) in [
            (
                json!({"content":"\n\nHello"}),
                json!({"content":"Hello"}),
                text("\n\nHello"),
            ),
            (
                json!({"content":"answer"}),
                json!({"content":"other"}),
                text("answer"),
            ),
        ] {
            let (items, _, _) = decode(vec![delta(streamed), full(message, "stop")]);
            assert_eq!(contents(&items), [expected]);
        }
        for id in [Some("c"), None] {
            for (name, input) in [("run", json!({"a":2})), ("runner", json!({"a":1}))] {
                let mut decoder = decoder();
                decoder.decode(&tool_delta(streamed.clone())).unwrap();
                let message =
                    json!({"tool_calls":[{"id":id,"function":{"name":name,"arguments":input}}]});
                let error = decoder.decode(&full(message, "tool_calls")).unwrap_err();
                assert_eq!(
                    error.kind(),
                    skyhook_display::provider::ProviderErrorKind::Protocol
                );
                assert!(error.message.contains("conflict"));
            }
        }
    }

    #[test]
    fn repeated_whole_messages_match_anonymous_calls_by_explicit_index() {
        let message = |n| {
            event(json!({"choices":[{"message":{"tool_calls":[
                {"index":7,"function":{"name":"run","arguments":{"n":n}}}
            ]}}]}))
        };
        let mut decoder = decoder();
        decoder.decode(&message(1)).unwrap();
        let error = decoder.decode(&message(2)).unwrap_err();
        assert_eq!(
            error.kind(),
            skyhook_display::provider::ProviderErrorKind::Protocol
        );
        assert!(error.message.contains("conflict"));
    }

    #[test]
    fn whole_calls_match_streamed_ids_then_positions_without_replaying_fragments() {
        let call =
            |id: &str, args: &str| json!({"id":id,"function":{"name":"run","arguments":args}});
        let first = call("first", r#"{"x":1}"#);
        let second = call("second", "{}");
        let third = call("third", "{}");
        let (items, _, _) = decode(vec![
            tool_delta(json!([first, second])),
            event(json!({"choices":[{"delta":{"content":"hel"},"message":{
                "content":"hello", "tool_calls":[second,third,call("first", r#"{ "x": 1 }"#)]},
                "finish_reason":"tool_calls"}]})),
        ]);
        assert_eq!(
            contents(&items),
            [
                tool("first", "run", json!({"x":1})),
                tool("second", "run", json!({})),
                text("hello"),
                tool("third", "run", json!({})),
            ]
        );
        for calls in [json!([third, second]), json!([second, third])] {
            let (items, _, _) = decode(vec![
                tool_delta(json!([first, second])),
                event(
                    json!({"choices":[{"message":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
                ),
            ]);
            assert_eq!(
                contents(&items),
                [
                    tool("second", "run", json!({})),
                    tool("third", "run", json!({}))
                ]
            );
        }
        // A late ID or a name suffix can finish a partial call in its slot.
        for id in [None, Some("fir"), Some("first")] {
            let (items, _, _) = decode(vec![
                tool_delta(json!([{"index":0,"id":id,"function":{"name":"ru","arguments":"{"}}])),
                event(
                    json!({"choices":[{"message":{"tool_calls":[first]},"finish_reason":"tool_calls"}]}),
                ),
            ]);
            assert_eq!(contents(&items), [tool("first", "run", json!({"x":1}))]);
        }
        // An explicit list authorizes only its members. Repeating a named call
        // does not authorize it twice, unlike separate anonymous positions.
        for (message, expected) in [
            (
                json!({"tool_calls":[second,second]}),
                vec![tool("second", "run", json!({}))],
            ),
            (
                json!({"tool_calls":[third,third]}),
                vec![tool("third", "run", json!({}))],
            ),
            (
                json!({"content":"answer","tool_calls":[]}),
                vec![text("answer")],
            ),
        ] {
            let (items, _, _) = decode(vec![
                tool_delta(json!([first, second])),
                event(json!({"choices":[{"message":message}]})),
                event(json!({"choices":[{"message":message,"finish_reason":"stop"}]})),
            ]);
            assert_eq!(contents(&items), expected);
        }
    }
}
