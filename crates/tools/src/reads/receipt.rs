//! A local read is rendered once, before the script sees it. Keep the inline
//! data typed until both the script and journal have their respective views.
use super::*;
use crate::{
    builtins::{Glob, Read, Search},
    output::{CaptureKind, FieldPointer, TextCaptureField},
    spec::{LocalRead, TargetTool},
};
use skyhook_worker::op::SpilledStream;

const HEAD: usize = 512;

pub enum Collected {
    File(String),
    Directory(DirectoryGroups),
    Glob,
    Search(Vec<Skipped>),
}

impl Collected {
    /// Whether the whole response, including its inline metadata, is small.
    pub fn small(&self, capture: Option<&[u8]>) -> bool {
        self.inline(capture) && !matches!(self, Self::Search(skipped) if !skipped.is_empty())
    }

    fn inline(&self, capture: Option<&[u8]>) -> bool {
        match self {
            Self::File(text) => text.len() <= HEAD,
            Self::Glob | Self::Search(_) => capture.is_some_and(|json| json.len() <= HEAD),
            Self::Directory(_) => false,
        }
    }

    /// The receipt and the script's full result. A JSON capture is spliced
    /// into its placeholder after projection, without parsing it into a Value.
    pub fn finish(
        self,
        capture: Option<&[u8]>,
        save: impl FnOnce(&[u8]) -> Option<SpilledStream>,
    ) -> Option<(Receipt, Value)> {
        let small = self.inline(capture);
        let receipt = match self {
            Self::File(text) if small => Receipt::Inline(text),
            Self::File(text) => {
                // A continuation cannot start within a character or CRLF.
                let end = if text.as_bytes().get(HEAD - 1..=HEAD) == Some(b"\r\n") {
                    HEAD - 1
                } else {
                    text.floor_char_boundary(HEAD)
                };
                let receipt = Receipt::Text {
                    file: save(text.as_bytes())?,
                    head: text[..end].to_owned(),
                };
                // Move, rather than copy, the entire file into the projected result.
                let mut result = serde_json::to_value(receipt.projected()).ok()?;
                result["content"] = Value::String(text);
                return Some((receipt, result));
            }
            Self::Directory(entries) => Receipt::Directory { entries },
            Self::Glob if small => Receipt::Paths(serde_json::from_slice(capture?).ok()?),
            Self::Search(skipped) if small => Receipt::Matches {
                matches: serde_json::from_slice(capture?).ok()?,
                skipped,
            },
            Self::Glob => Receipt::Glob(save(capture?)?),
            Self::Search(skipped) => Receipt::Search {
                file: save(capture?)?,
                skipped,
            },
        };
        let result = serde_json::to_value(receipt.projected()).ok()?;
        Some((receipt, result))
    }
}

/// Only data not implied by the result travels with a completed call. In
/// particular the two JSON fields never have a replicated prefix.
#[derive(Debug, Serialize, Deserialize)]
pub enum Receipt {
    Directory {
        // Keep the names of the optional groups on the positional wire.
        #[serde(flatten)]
        entries: DirectoryGroups,
    },
    Inline(String),
    Text {
        file: SpilledStream,
        head: String,
    },
    Glob(SpilledStream),
    Search {
        file: SpilledStream,
        skipped: Vec<Skipped>,
    },
    Paths(Vec<String>),
    Matches {
        matches: IndexMap<String, Vec<String>>,
        skipped: Vec<Skipped>,
    },
}

impl Receipt {
    pub fn tool(&self) -> ReadTool {
        match self {
            Self::Directory { .. } | Self::Inline(_) | Self::Text { .. } => Read::TOOL,
            Self::Glob(_) | Self::Paths(_) => Glob::TOOL,
            Self::Search { .. } | Self::Matches { .. } => Search::TOOL,
        }
    }

    pub fn file(&self) -> Option<&SpilledStream> {
        match self {
            Self::Text { file, .. } | Self::Glob(file) | Self::Search { file, .. } => Some(file),
            _ => None,
        }
    }

    /// JSON fields have already been rendered and are spliced in after projection.
    fn projected(&self) -> impl Serialize + '_ {
        #[derive(Serialize)]
        #[serde(untagged)]
        enum Payload<'a> {
            Read(ReadOutput<'a>),
            Glob(GlobOutput),
            Search(SearchOutput<'a>),
        }
        match self {
            Self::Directory { entries } => Payload::Read(ReadOutput::Directory { entries }),
            Self::Inline(content) => Payload::Read(ReadOutput::File { content }),
            Self::Text { .. } => Payload::Read(ReadOutput::File { content: "" }),
            Self::Glob(_) | Self::Paths(_) => Payload::Glob(GlobOutput::default()),
            Self::Search { skipped, .. } | Self::Matches { skipped, .. } => {
                Payload::Search(SearchOutput::captured(skipped))
            }
        }
    }

    /// The ordinary producer result, with a placeholder for any field on the root.
    pub fn into_saved(self) -> (String, Option<Snapshot>) {
        fn encode(result: impl Serialize) -> String {
            serde_json::to_string(&result).expect("read results serialize")
        }
        let result = match self {
            Self::Paths(paths) => return (encode(GlobOutput { paths }), None),
            Self::Matches { matches, skipped } => {
                let result = SearchOutput {
                    matches,
                    skipped: &skipped,
                };
                return (encode(result), None);
            }
            _ => encode(self.projected()),
        };
        let snapshot = match self {
            Self::Text { file, head } => Some(Snapshot {
                field: TextCaptureField::Content.pointer(),
                kind: CaptureKind::Text,
                file,
                head: head.into_bytes(),
            }),
            Self::Glob(file) => Some(Snapshot::json(file, Glob::FIELD)),
            Self::Search { file, .. } => Some(Snapshot::json(file, Search::FIELD)),
            _ => None,
        };
        (result, snapshot)
    }
}

pub struct Snapshot {
    pub field: FieldPointer,
    pub kind: CaptureKind,
    pub file: SpilledStream,
    pub head: Vec<u8>,
}

impl Snapshot {
    fn json(file: SpilledStream, field: &str) -> Self {
        Self {
            field: FieldPointer::result().property(field),
            kind: CaptureKind::Json,
            file,
            head: Vec::new(),
        }
    }
}

/// Only these layouts have a single JSON capture and no other inline fields
/// besides those the root supplied. A saved job may have an older layout.
pub fn json_field(tool: &str, result: &Value) -> Option<&'static str> {
    let mut keys = result.as_object()?.keys().map(String::as_str);
    match (tool, keys.next()?, keys.next(), keys.next()) {
        (Glob::NAME, Glob::FIELD, None, None) => Some(Glob::FIELD),
        (Search::NAME, Search::FIELD, None | Some("skipped"), None) => Some(Search::FIELD),
        _ => None,
    }
}
