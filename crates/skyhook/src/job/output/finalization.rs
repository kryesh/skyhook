//! Admission of completed, destination-bound capture receipts into saved output.
use super::*;
use std::io;

/// Prepare a terminal product, referencing only its explicitly completed captures.
/// JSON containers are referenced; JSON scalars are decoded inline. Existing
/// null/bool/number fields remain authoritative; a capture can install a missing
/// field.
///
/// A receipt that fails validation never fails the terminal product: its capture
/// stays unreferenced and is reported incomplete. Only reading a capture it
/// references can fail, a storage failure. The fields the schema declares join
/// the `presented` the producer reported.
pub(crate) fn prepare_completed(
    output: &Output,
    schema: &Value,
    mut product: crate::session::Product,
    mut completed: Vec<CompletedCapture>,
    mut presented: Presented,
) -> io::Result<OutputRows> {
    // An unreadable inventory leaves every receipt unbound (and so incomplete).
    let registered = output.reads.registered(output.run()).unwrap_or_default();
    let has_result = product.result.is_some();
    let mut document = product.take_document();
    let mut references = BTreeMap::new();
    completed.retain(|capture| capture.bound(output, registered.get(&capture.field)));
    for capture in &completed {
        let field = &capture.field;
        // A terminal primitive abandons even a completed capture.
        if let Some(Value::Null | Value::Bool(_) | Value::Number(_)) =
            document.pointer(field.as_str())
        {
            continue;
        }
        let Some(content) = capture.content() else {
            continue;
        };
        let Some(value) = admitted_value(output, capture.capture, content) else {
            continue;
        };
        let stored = matches!(content, captures::Content::Text { .. })
            || value.is_array()
            || value.is_object();
        if install(&mut document, field, value) && stored {
            references.insert(field.clone(), content);
        }
    }
    let root = FieldPointer::result();
    // Cut-off output is never taken as JSON, however it happens to end, and neither
    // is a field whose capture holds only the first bytes of a file.
    let mut candidates = BTreeSet::new();
    skyhook_tools::output::annotate(
        &document["result"],
        &root,
        schema,
        &mut presented,
        product.captures_complete.then_some(&mut candidates),
    );
    let files = completed
        .into_iter()
        .filter_map(|capture| {
            let file = capture.file?;
            candidates.remove(&capture.field);
            Some(crate::session::WrittenCapture::Registered(
                capture.capture,
                file,
            ))
        })
        .collect();
    product.result = has_result.then(|| document["result"].take());
    prepare_document(
        output,
        &registered,
        product,
        Stored {
            referenced: &references,
            candidates: &candidates,
            presented,
            files,
        },
    )
}

/// JSON scalars are decoded inline. For a split container validate the entire
/// stream without constructing its tree, including any trailing bytes.
fn admitted_value(output: &Output, id: i64, content: captures::Content) -> Option<Value> {
    let captures::Content::Json { first, validated } = content else {
        return Some(Value::String(String::new()));
    };
    let source = || BufReader::new(reader::CaptureReader::new(output.reads.clone(), id));
    if !matches!(first, b'{' | b'[') {
        return serde_json::from_reader(source()).ok();
    }
    if !validated {
        serde_json::from_reader::<_, serde::de::IgnoredAny>(source()).ok()?;
    }
    Some(if first == b'{' { json!({}) } else { json!([]) })
}

/// Missing ancestors become objects. The whole path is checked before mutation,
/// so a rejected field leaves the document unchanged.
fn install(document: &mut Value, field: &FieldPointer, value: Value) -> bool {
    if field.is_root() {
        *document = value;
        return true;
    }
    let keys = field.segments().collect::<Vec<_>>();
    let (last, ancestors) = keys.split_last().expect("split yields a component");
    let mut probe = Some(&*document);
    for key in &keys {
        let Some(current) = probe else {
            break;
        };
        let Value::Object(map) = current else {
            return false;
        };
        probe = map.get(key);
    }
    let mut cursor = document;
    for key in ancestors {
        cursor = slot(cursor, key);
    }
    *slot(cursor, last) = value;
    true
}

fn slot<'a>(cursor: &'a mut Value, key: &str) -> &'a mut Value {
    let Value::Object(map) = cursor else {
        unreachable!("checked capture ancestor")
    };
    map.entry(key).or_insert_with(|| json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{AgentId, output::tests::fixture_with, tests::runtime};
    use crate::tool::ToolOutput;

    async fn output(manager: &JobManager, agent: &AgentId) -> Output {
        let job = fixture_with(manager, agent, None, None).await;
        manager.test_output(job).await
    }

    fn completed(
        output: &Output,
        field: &str,
        kind: CaptureKind,
        bytes: &[u8],
    ) -> CompletedCapture {
        let mut capture =
            crate::job::output::tests::StoredCapture::reserve(output, &pointer(field), kind)
                .unwrap();
        capture.append(bytes).unwrap();
        capture.finish().unwrap()
    }

    /// Complete `output`'s job with `result` and the receipts `captures`.
    async fn finish(
        manager: &JobManager,
        output: &Output,
        result: Value,
        captures: Vec<CompletedCapture>,
    ) {
        let completed = ToolOutput::new(result).with_captures(captures);
        manager.test_complete(output.job, completed).await;
    }

    fn pointer(field: &str) -> FieldPointer {
        field.parse().unwrap()
    }

    fn document(output: &Output) -> Value {
        output.test_document().unwrap()
    }

    fn saved(output: &Output) -> Saved {
        Saved::load(output).unwrap()
    }

    #[tokio::test]
    async fn completed_receipts_install_omitted_fields_and_preserve_existing_wire_references() {
        let (_root, manager, agent) = runtime().await;
        let output = output(&manager, &agent).await;
        let captures = [
            ("/result/text", CaptureKind::Text, "é\ntext".as_bytes()),
            ("/result/matches", CaptureKind::Json, br#"{"a":[1,true]}"#),
            ("/result/a~1b/~0key", CaptureKind::Json, br#"[null,"x"]"#),
        ]
        .map(|(field, kind, bytes)| completed(&output, field, kind, bytes));
        finish(&manager, &output, json!({}), captures.into()).await;
        let document = document(&output);
        assert_eq!(
            document["result"],
            json!({"text":"","matches":{},"a/b":{"~key":[]}})
        );
        let referenced = output.test_fields();
        assert_eq!(
            referenced
                .iter()
                .map(FieldPointer::as_str)
                .collect::<Vec<_>>(),
            ["/result/a~1b/~0key", "/result/matches", "/result/text"]
        );
        let hydrated = saved(&output).result().unwrap().unwrap();
        let expected = json!({"text":"é\ntext","matches":{"a":[1,true]},"a/b":{"~key":[null,"x"]}});
        assert_eq!(hydrated, expected);
        let mut args = OutputArgs::new(output.job);
        args.field = Some(FieldPointer::root());
        let view = manager
            .inspect_output(args, Default::default(), &Default::default())
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_vec(&view["presentation"]["preview"]["members"]).unwrap(),
            serde_json::to_vec(&json!({"result": expected})).unwrap()
        );
        assert!(
            captures::available_captures(&saved(&output), true)
                .iter()
                .all(|capture| capture.complete)
        );
    }

    /// Invalid receipts never fail terminal publication: the product is saved, and
    /// each rejected capture stays unreferenced (reported incomplete while its row
    /// still exists). JSON validation covers the full payload, not only its prefix.
    #[tokio::test]
    async fn invalid_capture_receipts_publish_the_product_with_incomplete_captures() {
        let (_root, manager, agent) = runtime().await;
        for (failure, bytes) in [
            ("missing", &b"valid"[..]),
            ("replaced", &b"valid"[..]),
            ("json", &b"{} trailing"[..]),
            ("split", &b"[] trailing"[..]),
            ("lost", &b"valid"[..]),
            ("utf8", &b"ok\xff"[..]),
            ("ancestor", &b"valid"[..]),
            // A terminal primitive still wins over a receipt.
            ("existing", &b"\xff"[..]),
        ] {
            let mut output = output(&manager, &agent).await;
            if failure == "lost" {
                output.spill.bytes = 4;
            }
            let kind = if matches!(failure, "json" | "split") {
                CaptureKind::Json
            } else {
                CaptureKind::Text
            };
            let field = match failure {
                "ancestor" => "/result/scalar/raw",
                "existing" => "/result/number",
                _ => "/result/raw",
            };
            let mut raw =
                crate::job::output::tests::StoredCapture::reserve(&output, &pointer(field), kind)
                    .unwrap();
            for part in bytes.chunks(if failure == "split" { 2 } else { bytes.len() }) {
                raw.append(part).unwrap();
            }
            let mut proofs = vec![raw.finish().unwrap()];
            // A valid sibling receipt is still referenced beside a rejected one.
            proofs.push(completed(&output, "/result/ok", CaptureKind::Text, b"fine"));
            if failure == "lost" {
                let crate::session::CaptureBytes::Spilled { path, .. } =
                    &saved(&output).captures[&pointer(field)].bytes
                else {
                    panic!("expected spill")
                };
                std::fs::remove_file(path).unwrap();
            }
            if failure == "missing" {
                let raw = saved(&output).captures[&pointer(field)].id;
                output.db.delete_capture(raw).unwrap();
            }
            if failure == "replaced" {
                output.test_capture(field, CaptureKind::Text, b"other bytes");
            }
            let result = json!({"scalar":"text", "number":4});
            finish(&manager, &output, result, proofs).await;
            let document = document(&output);
            assert_eq!(document["result"]["scalar"], "text", "{failure}");
            let kept = (failure == "existing").then(|| json!(4));
            assert_eq!(document.pointer(field), kept.as_ref(), "{failure}");
            let referenced = output.test_fields();
            assert_eq!(
                referenced
                    .iter()
                    .map(FieldPointer::as_str)
                    .collect::<Vec<_>>(),
                ["/result/ok"],
                "{failure}"
            );
            let captures = captures::available_captures(&saved(&output), true);
            let raw = captures
                .iter()
                .find(|capture| capture.field.as_str() == field);
            match failure {
                "missing" => assert!(raw.is_none()),
                _ => assert!(raw.is_some_and(|capture| !capture.complete), "{failure}"),
            }
        }
    }

    #[tokio::test]
    async fn unrelated_capture_is_neither_adopted_nor_overwritten_by_ordinary_results() {
        let (_root, manager, agent) = runtime().await;
        let output = output(&manager, &agent).await;
        let _unreferenced = completed(
            &output,
            "/result/raw",
            CaptureKind::Text,
            b"abandoned raw bytes",
        );
        let result = json!({"raw":"ordinary value".repeat(1000)});
        finish(&manager, &output, result.clone(), vec![]).await;
        assert_eq!(document(&output)["result"], result);
        assert!(output.test_fields().is_empty());
        assert_eq!(
            output.test_bytes("/result/raw").unwrap(),
            b"abandoned raw bytes"
        );
    }
}
