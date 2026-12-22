//! Automatic presentation of finished results.
use super::*;

/// Preview the saved result within the budget, showing its complete fields and
/// presented diagnostics whole; none when the run saved no result.
pub(super) fn project(
    saved: &mut Saved,
    cancellation: &super::super::CancellationToken,
) -> Result<Option<preview::Preview>, ToolError> {
    let root = FieldPointer::result();
    let Some(result) = saved
        .product
        .as_ref()
        .and_then(|product| product.result.as_ref())
    else {
        return Ok(None);
    };
    let complete = saved.presented.complete().contains(&root);
    if complete || fits_inline(saved, result) {
        if !complete {
            check_cancelled(cancellation)?;
        }
        return Ok(saved.result()?.map(|value| preview::Preview {
            value,
            shape: None,
            truncated: Vec::new(),
        }));
    }
    let presented = &saved.presented;
    let reading = stream::Reading::Sampled { presented };
    let mut input = stream::json_text(saved, &root, result, reading)?;
    let clipped = input.take_clipped();
    Ok(Some(preview::preview(
        input,
        &root,
        presented,
        &clipped,
        cancellation,
    )?))
}

/// The first fit shows every member unchanged if the compact value and an
/// empty list of cuts fit even without exemptions, and no text field needs
/// shortening. Leave splicing and all uncertain fits to the streaming walker.
fn fits_inline(saved: &Saved, result: &Value) -> bool {
    fn within_lines(value: &Value) -> bool {
        match value {
            Value::String(text) => text.lines().nth(preview::TEXT_LINES).is_none(),
            Value::Object(map) => map.values().all(within_lines),
            // Strings inside an array are samples, not line-limited text fields.
            _ => true,
        }
    }
    saved.result_bytes + b"[]".len() <= preview::Accounting::Preview.budget()
        && saved.result_bytes <= preview::TEXT_BYTES
        && saved.fields().next().is_none()
        && within_lines(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        job::{
            JobOutcome,
            output::preview::{SAMPLE_TEXT_BYTES, TEXT_BYTES},
        },
        tool::ToolOutput,
    };
    use skyhook_tools::output::PREVIEW;

    /// A job of `manager` that saved `value` under `schema`, failing with `error`
    /// when one is given.
    async fn fixture(
        manager: &JobManager,
        agent: &crate::job::AgentId,
        value: Value,
        schema: Value,
        error: Option<String>,
    ) -> JobId {
        let output = ToolOutput::new(value);
        let outcome = match error {
            Some(message) => ToolError::failed(message).with_result(output).into(),
            None => JobOutcome::Completed(output.into()),
        };
        super::super::tests::fixture_with(manager, agent, Some(schema), Some(outcome)).await
    }

    /// Inline results and captured results have the same first fit, including
    /// text limits. Inside arrays, newlines alone do not cut strings.
    #[tokio::test]
    async fn inline_projection_agrees_with_the_streaming_preview() {
        let (_root, manager, agent) = crate::job::tests::runtime().await;
        let schema = json!({"type":"object", "properties": {
            "log":{"type":"string", PREVIEW:"ends"},
            "whole":{"type":"string", PREVIEW:"complete"}
        }});
        let lines = "é\r\n".repeat(preview::TEXT_LINES);
        for value in [
            json!(null),
            json!({"log":lines, "items":[format!("{lines}more"), -0.0, 1e100, "😀\\\""]}),
            json!({"log":format!("{lines}more"), "whole":format!("{lines}more")}),
            json!({"nested":{"log":format!("{lines}more")}}),
        ] {
            let id = fixture(&manager, &agent, value.clone(), schema.clone(), None).await;
            let mut saved = manager.test_output(id).await.test_saved();
            let token = crate::job::CancellationToken::new();
            let expected = preview::preview(
                value.to_string().as_bytes(),
                &FieldPointer::result(),
                &saved.presented,
                &Default::default(),
                &token,
            )
            .unwrap();
            let cancelled = token.child_token();
            cancelled.cancel();
            assert!(project(&mut saved, &cancelled).is_err());
            let actual = project(&mut saved, &token).unwrap().unwrap();
            assert_eq!(
                serde_json::to_vec(&actual).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
        }
    }

    /// Follows a truncation marker or page continuation as a new field query.
    fn continuation(id: JobId, position: &Value) -> OutputArgs {
        let mut args = OutputArgs::new(id);
        args.field = Some(
            position["field"]
                .as_str()
                .unwrap_or("/result/stdout")
                .parse()
                .unwrap(),
        );
        args.start = Some(position["next_start"].as_u64().unwrap() as usize);
        args.offset = Some(position["next_offset"].as_u64().unwrap_or(0) as usize);
        args
    }

    fn marker<'a>(view: &'a Value, field: &str) -> &'a Value {
        view["presentation"]["truncated"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["field"] == field)
            .unwrap()
    }

    /// Record text fields keep their own limits outside the JSON budget; strings
    /// inside samples are clipped. Errors and complete fields stay whole, and views
    /// replay unchanged after resume.
    #[tokio::test]
    async fn text_fields_keep_their_limits_and_views_survive_resume() {
        let value = json!({"content":"line\n".repeat(250), "stdout":"é\\\"".repeat(TEXT_BYTES),
            "stderr":"e".repeat(2 * TEXT_BYTES), "extra":["z".repeat(2 * TEXT_BYTES)],
            "instructions":"i".repeat(2 * TEXT_BYTES), "exit":{"code":7}});
        let schema = json!({"type":"object","properties":{"instructions":{PREVIEW:"complete"}}});
        let error = "failure details ".repeat(2000);
        let crate::tests::TestRuntime {
            root,
            jobs: manager,
            agent,
            ..
        } = crate::tests::TestRuntime::new().await;
        let id = fixture(&manager, &agent, value.clone(), schema, Some(error.clone())).await;
        let view = manager
            .present_output(OutputArgs::new(id), &Default::default())
            .await
            .unwrap();
        let result = &view["result"];
        assert_eq!(result["content"], "line\n".repeat(200));
        for field in ["stdout", "stderr"] {
            assert_eq!(result[field].as_str().unwrap().len(), TEXT_BYTES);
        }
        // A string inside an array keeps a sample's prefix once it exceeds the budget.
        assert_eq!(
            result["extra"][0].as_str().unwrap().len(),
            SAMPLE_TEXT_BYTES[0]
        );
        for field in ["instructions", "exit"] {
            assert_eq!(result[field], value[field]);
        }
        let rendered_error = ToolError::failed(error)
            .diagnostic()
            .render(skyhook_tools::diagnostic::TargetView::Hidden);
        assert_eq!(view["error"], rendered_error);
        // Only strings were cut, so there is no shape. What was cut is read first.
        assert!(view["presentation"]["shape"].is_null());
        let text = view.to_string();
        assert!(text.find("\"presentation\"").unwrap() < text.find("\"result\"").unwrap());
        let cut: Vec<_> = view["presentation"]["truncated"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["field"].as_str().unwrap())
            .collect();
        assert_eq!(
            cut,
            [
                "/result/content",
                "/result/stdout",
                "/result/stderr",
                "/result/extra/0"
            ]
        );
        assert_eq!(
            manager.test_snapshot(id).await.unwrap().output.unwrap(),
            value
        );
        let restored = crate::job::tests::reopen(manager, root.path()).await;
        assert_eq!(
            restored
                .present_output(OutputArgs::new(id), &Default::default())
                .await
                .unwrap(),
            view
        );
        for (field, expected, line, offset) in [
            ("/result/content", "line", 201, 0),
            ("/result/stderr", "e", 1, TEXT_BYTES),
            ("/result/extra/0", "z", 1, SAMPLE_TEXT_BYTES[0]),
        ] {
            let entry = marker(&view, field);
            assert_eq!(entry["next_start"], line);
            assert_eq!(entry["next_offset"].as_u64().unwrap_or(0) as usize, offset);
            let page = restored
                .present_output(continuation(id, entry), &Default::default())
                .await
                .unwrap();
            assert!(
                page["presentation"]["preview"]["lines"][0]
                    .as_str()
                    .unwrap()
                    .starts_with(expected)
            );
        }
    }

    /// A stream its schema declares to keep both ends reads its last lines from
    /// storage, and the record continues at the gap.
    #[tokio::test]
    async fn declared_streams_keep_their_last_lines_from_storage() {
        let line = |line: usize| format!("line {line}\n");
        let stdout: String = (1..=20_000).map(line).collect();
        let value = json!({"stdout": stdout, "stderr": "warning\n", "exit": {"code": 1}});
        let ends = json!({"type":"string", PREVIEW:"ends"});
        let schema = json!({"type":"object","properties":{"stdout":ends,"stderr":ends}});
        let (_root, manager, agent) = crate::job::tests::runtime().await;
        let id = fixture(&manager, &agent, value.clone(), schema, None).await;
        let view = manager
            .present_output(OutputArgs::new(id), &Default::default())
            .await
            .unwrap();
        let head: String = (1..=60).map(line).collect();
        let tail: String = (19_861..=20_000).map(line).collect();
        assert_eq!(
            view["result"]["stdout"],
            format!("{head}… lines 61–19860 omitted …\n{tail}")
        );
        assert_eq!(view["result"]["stderr"], value["stderr"]);
        assert_eq!(
            view["presentation"]["truncated"],
            json!([{"field":"/result/stdout","total_lines":20_000,"next_start":61,"tail_start":19_861}])
        );
        let gap = marker(&view, "/result/stdout");
        let page = manager
            .present_output(continuation(id, gap), &Default::default())
            .await
            .unwrap();
        assert_eq!(page["presentation"]["preview"]["lines"][0], "line 61");
    }

    #[tokio::test]
    async fn initial_positions_read_remaining_service_and_container_lines_without_gaps() {
        let schema = json!(true);
        let (_root, manager, agent) = crate::job::tests::runtime().await;
        for (width, count) in [
            (40, 300),
            (223, 150),
            (TEXT_BYTES / 2 + 1, 3),
            (TEXT_BYTES - 1, 2),
        ] {
            let text: String = (1..=count)
                .map(|line| format!("{line:0width$}\r\n"))
                .collect();
            let id = fixture(
                &manager,
                &agent,
                json!({"stdout":text}),
                schema.clone(),
                None,
            )
            .await;
            let view = manager
                .present_output(OutputArgs::new(id), &Default::default())
                .await
                .unwrap();
            let position = marker(&view, "/result/stdout");
            assert_eq!(position["total_lines"], count);
            let prefix = view["result"]["stdout"].as_str().unwrap();
            assert!(text.starts_with(prefix));
            let mut query = continuation(id, position);
            let mut remaining = String::new();
            loop {
                let page = manager
                    .present_output(query.clone(), &Default::default())
                    .await
                    .unwrap();
                let preview = &page["presentation"]["preview"];
                for (index, row) in preview["lines"].as_array().unwrap().iter().enumerate() {
                    remaining.push_str(row.as_str().unwrap());
                    let line = query.start.unwrap() + index;
                    if preview["next_start"].as_u64() != Some(line as u64)
                        || preview["next_offset"] == 0
                    {
                        remaining.push_str("\r\n");
                    }
                }
                if preview["next_start"].is_null() {
                    break;
                }
                query = continuation(id, preview);
            }
            assert_eq!(format!("{prefix}{remaining}"), text);
        }
    }
}
