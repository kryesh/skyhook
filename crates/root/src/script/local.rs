//! The root's share of a script's tool calls. Only the session can authorize a
//! tool or grant access beyond the root. A successful read within that grant
//! returns its whole result to the script and just a receipt to the session.

use std::{
    io::{self, Write},
    sync::{Arc, LazyLock, Mutex},
    time::SystemTime,
};

use serde::{Deserialize, Serialize, ser::SerializeMap};
use serde_json::Value;
use skyhook_base::{job::JobId, path::TargetPath};
use skyhook_script::{HostRequest, HostResponse};
use skyhook_tools::{
    arguments::{
        ArgumentValidator, Arguments, Author, admit_arguments, argument_validator,
        deserialize_arguments,
    },
    builtins::{Glob, Read, Search},
    output::{CaptureEvent, OutputContext, OutputEvent, OutputSink, SettledView},
    reads::{Receipt, json_field},
    schema::shared_input_schema,
    spec::{Call, LocalRead, ReadTool, Spills, TargetTool, run_local},
    target::ExecutionLocation,
};
use skyhook_worker::{
    fs::spill,
    local::Local,
    op::{Extent, SpilledStream},
};
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Scope {
    pub session: String,
    pub parent: JobId,
    pub workspace: TargetPath,
    pub tools: Vec<ReadTool>,
    pub view: Arc<SettledView>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Record {
    pub arguments: Arguments,
    pub started: i64,
    pub ended: i64,
    pub receipt: Receipt,
}

struct Schemas {
    input: Arc<Value>,
    validator: ArgumentValidator,
}

impl Schemas {
    fn of<S: TargetTool>() -> Self {
        let input = shared_input_schema::<S::Input>();
        let validator = argument_validator(&input).expect("built-in schema compiles");
        Self {
            input,
            validator: ArgumentValidator::Compiled(validator),
        }
    }
}

pub(super) struct Reads {
    local: Local,
    location: ExecutionLocation,
    tools: Vec<ReadTool>,
    spills: Spills,
    view: Arc<SettledView>,
}

// Keep just the decoded arguments and tool until the entire turn qualifies,
// rather than staging a filesystem future for each sibling.
pub(super) struct Prepared<'a> {
    reads: &'a Reads,
    tool: ReadTool,
    arguments: Arguments,
}

impl Prepared<'_> {
    pub(super) async fn execute(self, stop: CancellationToken) -> Option<(String, Record)> {
        let Self {
            reads,
            tool,
            arguments,
        } = self;
        static READ: LazyLock<Schemas> = LazyLock::new(Schemas::of::<Read>);
        static GLOB: LazyLock<Schemas> = LazyLock::new(Schemas::of::<Glob>);
        static SEARCH: LazyLock<Schemas> = LazyLock::new(Schemas::of::<Search>);
        // Only these read-only operations may fall back after trying locally.
        match tool {
            ReadTool::Read => reads.run::<Read>(&READ, arguments, stop).await,
            ReadTool::Glob => reads.run::<Glob>(&GLOB, arguments, stop).await,
            ReadTool::Search => reads.run::<Search>(&SEARCH, arguments, stop).await,
        }
    }
}

impl Reads {
    pub(super) fn new(scope: Scope, local: Local) -> Self {
        let spills = Spills::new(&scope.session, scope.parent, Default::default());
        Self {
            local,
            location: ExecutionLocation::root(scope.workspace),
            tools: scope.tools,
            spills,
            view: scope.view,
        }
    }

    fn tool(&self, name: &str) -> Option<ReadTool> {
        self.tools.iter().copied().find(|tool| tool.name() == name)
    }

    // tools.js writes the name before the arguments. Use that prefix only to
    // rule out local work, never to admit it. Escapes or a different layout
    // leave the decision to the full HostRequest decode in prepare.
    fn host_only(&self, request: &str) -> bool {
        let Some((name, _)) = request
            .strip_prefix(r#"{"type":"call","name":""#)
            .and_then(|rest| rest.split_once('"'))
        else {
            return request == r#"{"type":"receive"}"#;
        };
        !name.contains('\\') && self.tool(name).is_none()
    }

    pub(super) fn prepare_turn(&self, turn: &super::Turn) -> Option<Vec<Prepared<'_>>> {
        if turn.iter().any(|(body, _)| self.host_only(body)) {
            return None;
        }
        turn.iter().map(|(body, _)| self.prepare(body)).collect()
    }

    fn prepare(&self, request: &str) -> Option<Prepared<'_>> {
        let HostRequest::Call { name, arguments } = serde_json::from_str(request).ok()? else {
            return None;
        };
        let tool = self.tool(&name)?;
        if arguments.contains_key("target") {
            return None;
        }
        Some(Prepared {
            reads: self,
            tool,
            arguments,
        })
    }

    async fn run<S: LocalRead>(
        &self,
        schemas: &'static Schemas,
        arguments: Arguments,
        stop: CancellationToken,
    ) -> Option<(String, Record)> {
        let view = self.view.clone();
        let started = now();
        let arguments = admit_arguments(
            &schemas.input,
            schemas.validator.get().ok()?,
            Author::Program,
            Value::Object(arguments),
        )
        .ok()?;
        let input = deserialize_arguments::<S::Input>(&schemas.input, &arguments).ok()?;
        let sink = Arc::new(Sink::default());
        let call = Call::new(
            self.location.clone(),
            Default::default(),
            stop,
            OutputContext::new(sink.clone()),
            self.spills.clone(),
        );
        let output = run_local::<S>(&self.local, input, call).await.ok()?;
        let capture = sink.0.lock().unwrap().take();
        let small = output.small(capture.as_deref());
        let local = self.local.clone();
        let spills = self.spills.clone();
        let respond = move || {
            // JavaScript needs all the bytes anyway. Publish only completed reads
            // that the session won't be keeping in full.
            let save = |bytes: &[u8]| {
                let path = spill::place(local.spills(), &spills.name("script"))
                    .ok()?
                    .path;
                let mut staged = NamedTempFile::new_in(path.native().parent()?).ok()?;
                staged.write_all(bytes).ok()?;
                staged.persist_noclobber(path.native()).ok()?;
                Some(SpilledStream {
                    path,
                    extent: Extent::default().after(bytes),
                    tail: Vec::new(),
                })
            };
            let (receipt, result) = output.finish(capture.as_deref(), save)?;
            let record = Record {
                arguments,
                started,
                ended: now(),
                receipt,
            };
            // A capture has no child annotations. Project its empty container
            // and serialize the renderer's JSON in its place.
            let view = view.project(result, S::TOOL.result_schema());
            let response = response(view, capture, S::TOOL)?;
            Some((response, record))
        };
        if small {
            respond()
        } else {
            skyhook_base::blocking(respond).await
        }
    }
}

fn now() -> i64 {
    SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_millis() as i64
}

/// A glob or search produces one JSON capture. Files and directories
/// arrive whole.
#[derive(Default)]
struct Sink(Mutex<Option<Vec<u8>>>);

impl OutputSink for Sink {
    fn send(&self, event: OutputEvent) -> io::Result<()> {
        let OutputEvent::Capture(event) = event else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        let mut capture = self.0.lock().unwrap();
        match event {
            CaptureEvent::Open { .. } => *capture = Some(Vec::new()),
            CaptureEvent::Write { data, .. } => {
                let bytes = capture.as_mut().unwrap();
                if bytes.is_empty() {
                    *bytes = data;
                } else {
                    bytes.extend(data);
                }
            }
            CaptureEvent::Discard { .. } => *capture = None,
            CaptureEvent::Finish { .. } | CaptureEvent::Latest { .. } => {}
        }
        Ok(())
    }
}

fn response(view: SettledView, capture: Option<Vec<u8>>, tool: ReadTool) -> Option<String> {
    let SettledView {
        value,
        presented,
        absent,
    } = view;
    let Some(capture) = capture else {
        return serde_json::to_string(&HostResponse::Ok {
            value,
            presented,
            absent,
        })
        .ok();
    };
    // Only the shared renderer's complete JSON value is serialized as bytes;
    // the surrounding envelope contains ordinary JSON values. Keep this local:
    // serde_json's raw_value feature reserves a key in every Value deserializer.
    struct CaptureFormat;
    impl serde_json::ser::Formatter for CaptureFormat {
        fn write_byte_array<W: Write + ?Sized>(
            &mut self,
            writer: &mut W,
            bytes: &[u8],
        ) -> io::Result<()> {
            writer.write_all(bytes)
        }
    }

    let result = WithField {
        object: value["result"].as_object()?,
        name: json_field(tool.name(), &value["result"])?,
        value: serde_bytes::Bytes::new(&capture),
    };
    let value = WithField {
        object: value.as_object()?,
        name: "result",
        value: result,
    };
    let response = HostResponse::Ok {
        value,
        presented,
        absent,
    };
    let mut json = Vec::with_capacity(capture.len() + 512);
    response
        .serialize(&mut serde_json::Serializer::with_formatter(
            &mut json,
            CaptureFormat,
        ))
        .ok()?;
    String::from_utf8(json).ok()
}

/// Serialize one field differently, keeping the projected object's key order.
struct WithField<'a, T> {
    object: &'a serde_json::Map<String, Value>,
    name: &'static str,
    value: T,
}

impl<T: Serialize> Serialize for WithField<'_, T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.object.len()))?;
        for (key, value) in self.object {
            if key == self.name {
                map.serialize_entry(key, &self.value)?;
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use serde_json::json;
    use skyhook_tools::output::{CaptureKind, FieldPointer};

    fn fixture(tools: &[ReadTool]) -> (tempfile::TempDir, Reads) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        let scope = Scope {
            session: "session".into(),
            parent: JobId::new(1).unwrap(),
            workspace: TargetPath::new(root.to_str().unwrap()),
            tools: tools.to_vec(),
            view: SettledView::new(&json!({})).into(),
        };
        let local =
            Local::new(root.canonicalize().unwrap()).spilling_in(Some(dir.path().join("spill")));
        (dir, Reads::new(scope, local))
    }

    fn call(name: &str, arguments: Value) -> String {
        json!({"type":"call","name":name,"arguments":arguments}).to_string()
    }

    async fn execute(reads: &Reads, name: &str, arguments: Value) -> (Value, Record) {
        let request = call(name, arguments.clone());
        let read = reads.prepare(&request).unwrap();
        let (response, record) = read.execute(CancellationToken::new()).await.unwrap();
        assert_eq!(record.receipt.tool().name(), name);
        assert_eq!(Some(&record.arguments), arguments.as_object());
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["outcome"], "ok");
        (response, record)
    }

    #[tokio::test]
    async fn text_is_whole_in_the_script_and_kept_as_read_on_the_root() {
        let (dir, reads) = fixture(&[Read::TOOL]);
        let source = dir.path().join("root/test.txt");
        let prefix = "a".repeat(511);
        let first = format!("{prefix}€\r\n");
        let fill = "b".repeat(skyhook_worker::op::CHUNK_BYTES - first.len() - 1);
        let original = format!("{first}{fill}€{}", "line\n".repeat(10000));
        fs::write(&source, &original).unwrap();
        let (response, record) = execute(&reads, "read", json!({"path":"test.txt"})).await;
        assert_eq!(response["value"]["result"]["content"], original);
        let (saved, snapshot) = record.receipt.into_saved();
        assert_eq!(
            serde_json::from_str::<Value>(&saved).unwrap(),
            json!({"kind":"file","content":""})
        );
        let snapshot = snapshot.unwrap();
        assert_eq!(snapshot.field.as_str(), "/result/content");
        assert_eq!(snapshot.head, prefix.as_bytes());
        assert_eq!(snapshot.file.extent.lines(), 10001);

        // A binary discovered even after staging text goes back to the session.
        let request = call("read", json!({"path":"test.txt"}));
        let mut split = vec![b'a'; skyhook_worker::op::CHUNK_BYTES];
        *split.last_mut().unwrap() = 0xc3;
        for bytes in [
            b"GIF89a with valid UTF-8".as_slice(),
            b"hi\0",
            b"bad\xff",
            &split,
            format!("{original}\0").as_bytes(),
        ] {
            fs::write(&source, bytes).unwrap();
            let read = reads.prepare(&request).unwrap();
            assert!(read.execute(CancellationToken::new()).await.is_none());
        }
        for text in ["", "€", "12345678901", "123456789012", &"é".repeat(256)] {
            fs::write(&source, text).unwrap();
            let (response, record) = execute(&reads, "read", json!({"path":"test.txt"})).await;
            assert_eq!(response["value"]["result"]["content"], text);
            assert!(matches!(&record.receipt, Receipt::Inline(content) if content == text));
            let (saved, inline) = record.receipt.into_saved();
            assert!(inline.is_none());
            assert_eq!(
                serde_json::from_str::<Value>(&saved).unwrap(),
                response["value"]["result"]
            );
        }
        let path = snapshot.file.path.native();
        let saved: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(saved, [path.to_owned()]);
        assert_eq!(fs::read(path).unwrap(), original.as_bytes());
    }

    #[tokio::test]
    async fn reads_over_the_inline_limit_respect_cancellation_and_crlf() {
        let (dir, reads) = fixture(&[Read::TOOL]);
        let source = dir.path().join("root/test.txt");
        let request = call("read", json!({"path":"test.txt"}));
        fs::write(&source, "a".repeat(513)).unwrap();
        let stop = CancellationToken::new();
        stop.cancel();
        let read = reads.prepare(&request).unwrap();
        assert!(read.execute(stop).await.is_none());
        let (_, record) = execute(&reads, "read", json!({"path":"test.txt"})).await;
        assert!(matches!(record.receipt, Receipt::Text {head, ..} if head.len() == 512));
        fs::write(&source, format!("{}\r\nend", "x".repeat(511))).unwrap();
        let (_, record) = execute(&reads, "read", json!({"path":"test.txt"})).await;
        assert!(matches!(record.receipt, Receipt::Text {head, ..} if head.len() == 511));
    }

    #[tokio::test]
    async fn local_json_reads_keep_small_results_inline_and_snapshot_larger_fields() {
        let (dir, mut reads) = fixture(&[Read::TOOL, Glob::TOOL, Search::TOOL]);
        fs::write(dir.path().join("root/test.txt"), "needle\nneedle \"é\"\\").unwrap();
        let (listing, record) = execute(&reads, "read", json!({"path":"."})).await;
        let (result, _) = record.receipt.into_saved();
        let inline: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(inline["entries"]["files"][0]["name"], "test.txt");
        assert_eq!(listing["absent"]["/result/entries/other"], json!([]));

        reads.view = SettledView::new(&json!({"properties":{
            "result":{"x-skyhook-preview":"complete"}, "state":{}, "other":{"x-skyhook-absent":[]}
        }}))
        .into();
        let (glob, paths) = execute(&reads, "glob", json!({"pattern":"*.txt"})).await;
        let (search, matches) = execute(&reads, "search", json!({"pattern":"needle"})).await;
        assert_eq!(search["absent"]["/result/skipped"], json!([]));
        let (empty, nothing) = execute(&reads, "search", json!({"pattern":"none"})).await;
        let (absent, no_paths) = execute(&reads, "glob", json!({"pattern":"*.missing"})).await;
        fs::write(dir.path().join("root/binary"), b"needle\0").unwrap();
        let (partial, incomplete) = execute(&reads, "search", json!({"pattern":"needle"})).await;
        assert_eq!(
            partial["value"]["result"]["skipped"],
            json!([{"path":"binary","reason":"binary"}])
        );
        let hits = json!({"test.txt":["1: needle", "2: needle \"é\"\\"]});
        for (response, record, field, expected) in [
            (glob, paths, "paths", json!(["test.txt"])),
            (search, matches, "matches", hits.clone()),
            (partial, incomplete, "matches", hits),
            (empty, nothing, "matches", json!({})),
            (absent, no_paths, "paths", json!([])),
        ] {
            let schema = record.receipt.tool().result_schema();
            let (result, snapshot) = record.receipt.into_saved();
            assert!(snapshot.is_none());
            let result: Value = serde_json::from_str(&result).unwrap();
            assert_eq!(result[field], expected);

            // Compare against projection of the complete result, including key order
            // and any annotations that a future schema might add inside the capture.
            let SettledView {
                value,
                presented,
                absent,
            } = reads.view.project(result, schema);
            let full = HostResponse::Ok {
                value,
                presented,
                absent,
            };
            assert_eq!(response.to_string(), serde_json::to_string(&full).unwrap());
        }

        assert!(!dir.path().join("spill").exists());
        for i in 0..40 {
            fs::write(
                dir.path().join(format!("root/more-files-{i}.txt")),
                "needle",
            )
            .unwrap();
        }
        for (tool, pattern, field, placeholder) in [
            ("glob", "*.txt", "paths", json!([])),
            ("search", "needle", "matches", json!({})),
        ] {
            let (response, record) = execute(&reads, tool, json!({"pattern":pattern})).await;
            let (result, snapshot) = record.receipt.into_saved();
            let mut result: Value = serde_json::from_str(&result).unwrap();
            assert_eq!(result[field], placeholder);
            let snapshot = snapshot.unwrap();
            assert_eq!(snapshot.kind, CaptureKind::Json);
            assert_eq!(snapshot.field, FieldPointer::result().property(field));
            let kept = fs::read(snapshot.file.path.native()).unwrap();
            result[field] = serde_json::from_slice(&kept).unwrap();
            assert_eq!(result.to_string(), response["value"]["result"].to_string());
        }
    }

    #[test]
    fn routing_uses_the_decoded_tool_and_arguments() {
        let (_dir, reads) = fixture(&[Read::TOOL]);
        for (body, local) in [
            (
                r#"{"type":"call","name":"\u0072ead","arguments":{"path":"."}}"#,
                true,
            ),
            (
                r#"{"arguments":{"path":"."},"name":"read","type":"call"}"#,
                true,
            ),
            (
                r#"{"type":"call","name":"read","arguments":{"targ\u0065t":"root"}}"#,
                false,
            ),
            (
                r#"{"type":"call","name":"read","name":"exec","arguments":{}}"#,
                false,
            ),
            (r#"{"type":"call","name":"read","arguments":"#, false),
        ] {
            let turn = vec![(body.to_owned(), tokio::sync::oneshot::channel().0)];
            assert_eq!(reads.prepare_turn(&turn).is_some(), local, "{body}");
        }
    }

    #[tokio::test]
    async fn only_valid_in_scope_calls_complete_locally() {
        let (dir, reads) = fixture(&[Read::TOOL]);
        fs::write(dir.path().join("outside"), "elsewhere").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("../outside", dir.path().join("root/link")).unwrap();
        for request in [
            call("glob", json!({"pattern":"*"})),
            call("write", json!({"path":"x","content":"x"})),
            call("read", json!({"path":"../outside"})),
            #[cfg(unix)]
            call("read", json!({"path":"link"})),
            call("read", json!({"path":".","target":"root"})),
            call("read", json!({"path":".","unknown":true})),
            call("read", json!({"path":"missing"})),
            json!({"type":"receive"}).to_string(),
        ] {
            if let Some(read) = reads.prepare(&request) {
                assert!(
                    read.execute(CancellationToken::new()).await.is_none(),
                    "{request}"
                );
            }
        }
    }
}
