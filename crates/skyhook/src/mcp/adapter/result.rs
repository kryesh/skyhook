//! Preserve MCP result envelopes and persist bounded image attachments.
use crate::{
    session::SessionStore,
    tool::{ToolError, ToolOutput, catalog::ResultSchema},
};
use rmcp::model::{CallToolResult, ContentBlock};
use serde::Serialize;
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_media::{
    Base64Error, BlobDigest, Image, ImageFormat, ImageRef, MAX_IMAGE_BYTES, decode_base64_bounded,
};
use skyhook_tools::diagnostic::PartialContext;

/// The model-visible object for an imported image. Its shape belongs to the MCP
/// result, independent of how the journal serializes the stored `ImageRef`.
#[derive(Serialize)]
struct McpImage {
    sha256: BlobDigest,
    media_type: &'static str,
    name: String,
    bytes: u64,
}

impl McpImage {
    fn new(index: usize, image: &ImageRef) -> Self {
        Self {
            sha256: image.blob.sha256,
            media_type: image.format.as_str(),
            name: format!("mcp-image-{index}.{}", image.format.extension()),
            bytes: image.blob.bytes,
        }
    }
}

/// The stored result's shape, as far as presentation needs it: text blocks may
/// hold the JSON they are read as.
pub(super) static SCHEMA: std::sync::LazyLock<ResultSchema> = std::sync::LazyLock::new(|| {
    let text = serde_json::json!({
        "type": "object",
        "properties": {"type": {"const": "text"}, "text": skyhook_tools::output::JsonText::schema()},
        "required": ["type", "text"]
    });
    serde_json::json!({
        "type": "object",
        "properties": {"content": {"type": "array", "items": {"anyOf": [text, {}]}}}
    })
    .into()
});

/// Serialize the upstream envelope without any image payloads. Only image
/// blocks change: data gives way to a stored reference or an import error.
pub(super) async fn map_result(
    mut result: CallToolResult,
    store: &SessionStore,
) -> Result<ToolOutput, ToolError> {
    let mut sources = Vec::new();
    for (index, block) in result.content.iter_mut().enumerate() {
        if let ContentBlock::Image(image) = block {
            let data = std::mem::take(&mut image.data);
            sources.push((index, image.mime_type.clone(), data));
        }
    }
    let is_error = result.is_error == Some(true);
    let mut value = serde_json::to_value(result)?;
    // Keep content last in the model-visible envelope.
    let fields = value.as_object_mut().expect("MCP result object");
    let mut content = fields.shift_remove("content").expect("MCP result content");
    let mut images = Vec::new();
    let mut budget = crate::agent::ImageBudget::default();
    let mut failure = None;
    for (index, mime_type, source) in sources {
        let block = content[index].as_object_mut().expect("MCP image block");
        block.shift_remove("data");
        let subject = Subject::Label(format!("MCP image block {index}"));
        match import_image(&source, &mime_type, &mut budget, store, &subject).await {
            Ok(reference) => {
                let image = McpImage::new(index, &reference);
                block.insert("image".into(), serde_json::to_value(image)?);
                images.push(reference);
            }
            Err(error) => {
                block.insert("imageError".into(), error.to_string().into());
                failure.get_or_insert(error);
            }
        }
    }
    fields.insert("content".into(), content);
    let output = ToolOutput::new(value).with_images(images);
    if let Some(error) = failure {
        Err(error.with_result(output))
    } else if is_error {
        Err(ToolError::with_output("MCP tool reported an error", output))
    } else {
        Ok(output)
    }
}

async fn import_image(
    source: &str,
    mime_type: &str,
    budget: &mut crate::agent::ImageBudget,
    store: &SessionStore,
    subject: &Subject,
) -> Result<ImageRef, ToolError> {
    let context = |operation| {
        PartialContext::new(operation, subject.clone()).effects(Effects::OutputIncomplete)
    };
    let import_context = context(Operation::Deserialize);
    let exceeded = || ToolError::failed("MCP images exceed attachment limits");
    if budget.full() {
        return Err(exceeded().context(import_context));
    }
    let limit = usize::try_from(MAX_IMAGE_BYTES).expect("image limit fits usize");
    let bytes = decode_base64_bounded(source, limit).map_err(|error| {
        match error {
            Base64Error::TooLarge => exceeded(),
            other => ToolError::failed(format!("invalid MCP image encoding: {other}")),
        }
        .context(import_context.clone())
    })?;
    // The declared type governs admission; source bytes of another format are
    // invalid rather than silently re-typed.
    let declared = mime_type.parse::<ImageFormat>().map_err(|_| {
        ToolError::failed("unsupported MCP image type").context(import_context.clone())
    })?;
    if ImageFormat::sniff(&bytes) != Some(declared) {
        return Err(ToolError::failed(
            "invalid MCP image: data does not match its declared image type",
        )
        .context(import_context));
    }
    let image = Image::decode(bytes).await.map_err(|error| {
        ToolError::failed(format!("invalid MCP image: {error}")).context(import_context.clone())
    })?;
    if !budget.take(image.bytes().len() as u64) {
        return Err(exceeded().context(import_context));
    }
    store
        .store_image(None, &image)
        .await
        .map_err(|error| ToolError::from(error).context(context(Operation::StoreImage)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{tests::TestRuntime, tool::ToolOutput};
    use serde_json::{Value, json};

    use base64::Engine as _;

    /// A 1x1 PNG, base64-encoded.
    fn png() -> String {
        base64::engine::general_purpose::STANDARD.encode(crate::tests::png_bytes(b""))
    }

    async fn map(value: &Value, runtime: &TestRuntime) -> Result<ToolOutput, ToolError> {
        map_result(
            serde_json::from_value(value.clone()).unwrap(),
            &runtime.store,
        )
        .await
    }

    fn failed(mapped: Result<ToolOutput, ToolError>) -> (String, ToolOutput) {
        let error = mapped.expect_err("MCP error must retain output");
        let message = error.to_string();
        let (_, output) = error.into_parts();
        (message, output.expect("MCP error must retain output"))
    }

    #[tokio::test]
    async fn result_envelope_and_errors_preserve_upstream_content() {
        let runtime = TestRuntime::new().await;
        for flag in [None, Some(false), Some(true)] {
            let mut value = json!({
                "content":[{"type":"text","text":"details"},{"type":"resource","resource":{"uri":"test:///item","text":"body"}},{"type":"audio","mimeType":"audio/wav","data":"YWJj"}],
                "structuredContent":{"answer":42},"_meta":{"example":"value"}
            });
            if let Some(flag) = flag {
                value["isError"] = json!(flag);
            }
            let mapped = map(&value, &runtime).await;
            let output = if flag == Some(true) {
                failed(mapped).1
            } else {
                mapped.unwrap()
            };
            assert_eq!(output.value, value);
            assert!(output.images.is_empty());
        }
    }

    #[tokio::test]
    async fn partial_image_failures_use_persistent_blobs_and_never_serialize_raw_sources() {
        let bytes = crate::tests::png_bytes(b"");
        let png = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let runtime = TestRuntime::new().await;
        for failed_index in 0..4 {
            let rejected = format!("RAW_REJECTED_MCP_IMAGE_{failed_index}!");
            let mut content = vec![json!({"type":"text","text":"before"})];
            for index in 0..3 {
                content.push(json!({"type":"image","mimeType":"image/png",
                    "data": if index == failed_index { &rejected } else { &png },
                    "annotations":{"audience":["user"],"priority":0.75},
                    "_meta":{"vendor":{"index":index,"opaque":[true,null]}}
                }));
                content.push(json!({"type":"text","text":format!("after {index}")}));
            }
            let upstream = json!({"content":content,"isError":true,"resultType":"complete",
                "structuredContent":{"vendor":{"arbitrary":[1,"two",null]}},
                "_meta":{"vendor":{"opaque":true}}
            });
            // Even an entirely successful import keeps the upstream error flag.
            let (message, output) = failed(map(&upstream, &runtime).await);
            let mut images = output.images.iter();
            assert!(!message.contains(&rejected));
            let mut expected = upstream;
            for index in 0..3 {
                let position = index * 2 + 1;
                let block = &mut expected["content"][position];
                block.as_object_mut().unwrap().shift_remove("data");
                if index == failed_index {
                    assert!(message.contains("invalid MCP image encoding"));
                    block["imageError"] = json!(message);
                } else {
                    let image = images.next().unwrap();
                    assert_eq!(image.file, None);
                    assert_eq!(image.format, ImageFormat::Png);
                    let stored = runtime
                        .store
                        .read_blob(&image.blob, MAX_IMAGE_BYTES as usize);
                    assert_eq!(stored.await.unwrap(), bytes);
                    block["image"] = json!({
                        "sha256":image.blob.sha256.to_string(), "media_type":"image/png",
                        "name":format!("mcp-image-{position}.png"), "bytes":image.blob.bytes,
                    });
                }
            }
            assert!(images.next().is_none());
            assert_eq!(output.value, expected);
        }
    }

    #[tokio::test]
    async fn declared_image_type_governs_admission_and_must_match_the_bytes() {
        let runtime = TestRuntime::new().await;
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(1, 1)
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        let jpeg = base64::engine::general_purpose::STANDARD.encode(jpeg.into_inner());
        let result = json!({"content":[{"type":"image","mimeType":"image/jpeg","data":jpeg}]});
        let output = map(&result, &runtime).await.unwrap();
        let [stored] = output.images.as_slice() else {
            panic!("expected the declared JPEG")
        };
        assert_eq!(stored.format, skyhook_media::ImageFormat::Jpeg);
        assert_eq!(
            output.value["content"][0]["image"],
            json!({
                "sha256": stored.blob.sha256.to_string(),
                "media_type": "image/jpeg",
                "name": "mcp-image-0.jpg",
                "bytes": stored.blob.bytes,
            })
        );
        // The declaration names the source format, though an animation is stored as PNG.
        let gif = base64::engine::general_purpose::STANDARD.encode(crate::tests::animated_gif());
        let result = json!({"content":[{"type":"image","mimeType":"image/gif","data":gif}]});
        let output = map(&result, &runtime).await.unwrap();
        assert_eq!(output.images[0].format, skyhook_media::ImageFormat::Png);
        // Valid bytes under an unsupported or mismatched declaration are rejected.
        let mismatch = "invalid MCP image: data does not match its declared image type";
        for (mime, data, message) in [
            ("image/svg+xml", png(), "unsupported MCP image type"),
            ("image/jpeg", png(), mismatch),
            ("image/png", gif, mismatch),
        ] {
            let result = json!({"content":[{"type":"image","mimeType":mime,"data":data}]});
            let (error, output) = failed(map(&result, &runtime).await);
            assert!(error.contains(message), "{error}");
            assert!(output.images.is_empty());
            assert_eq!(output.value["content"][0]["imageError"], error);
            assert_eq!(output.value["content"][0]["mimeType"], mime);
        }
    }

    #[tokio::test]
    async fn oversized_images_fail_safely() {
        let runtime = TestRuntime::new().await;
        let oversized = "AAAA".repeat(MAX_IMAGE_BYTES as usize / 3 + 1);
        let result = json!({"content":[
            {"type":"image","mimeType":"image/png","data":oversized},
            {"type":"image","mimeType":"image/png","data":"YWJj"},
            {"type":"text","text":"preserved"}
        ]});
        let (error, output) = failed(map(&result, &runtime).await);
        assert!(output.images.is_empty());
        assert!(error.contains("MCP images exceed attachment limits"));
        for index in 0..2 {
            assert!(output.value["content"][index].get("data").is_none());
        }
        assert_eq!(output.value["content"][0]["imageError"], error);
        assert!(
            output.value["content"][1]["imageError"]
                .as_str()
                .unwrap()
                .contains("does not match its declared image type")
        );
        assert_eq!(output.value["content"][2]["text"], "preserved");
        // An image past the count is refused before its data is read.
        let image = json!({"type":"image","mimeType":"image/png","data":png()});
        let mut content = vec![image; crate::agent::ImageBudget::MAX_IMAGES];
        content.push(json!({"type":"image","mimeType":"image/png","data":"not base64!"}));
        let (error, output) = failed(map(&json!({ "content": content }), &runtime).await);
        assert!(
            error.contains("MCP images exceed attachment limits"),
            "{error}"
        );
        assert_eq!(output.images.len(), crate::agent::ImageBudget::MAX_IMAGES);
    }

    #[tokio::test]
    async fn image_storage_failure_preserves_the_envelope() {
        let runtime = TestRuntime::new().await;
        runtime.store.outputs().test_batch(
            "CREATE TEMP TRIGGER reject_mcp_image BEFORE INSERT ON blob \
             BEGIN SELECT RAISE(ABORT, 'rejected'); END;",
        );
        let upstream = json!({"content":[
            {"type":"image", "mimeType":"image/png", "data":png()},
            {"type":"text", "text":"unchanged content"}
        ], "isError":false, "structuredContent":{"retained":true}});
        let error = map(&upstream, &runtime).await.unwrap_err();
        let context = error.diagnostic().context;
        assert_eq!(context.operation, Operation::StoreImage);
        assert_eq!(context.effects, Effects::OutputIncomplete);
        let (_, output) = failed(Err(error));
        assert!(output.images.is_empty());
        assert!(output.value["content"][0].get("data").is_none());
        assert_eq!(output.value["content"][1], upstream["content"][1]);
        assert_eq!(
            output.value["structuredContent"],
            upstream["structuredContent"]
        );
    }
}
