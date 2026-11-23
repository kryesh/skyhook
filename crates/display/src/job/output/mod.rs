//! What a job's saved output presents: pages of its fields, what was left out of them,
//! its captures and the files holding its fields.
mod captures;
mod products;

pub use captures::{CaptureDescriptor, FieldFile, FilePlace};
pub use products::{
    Continuation, ElementPage, LinePage, Match, MatchPage, MemberPage, NumberedLine, OutputPreview,
    OutputTruncation, PageLines,
};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use skyhook_tools::output::FieldPointer;

/// What `start` counts; copy it from the page that returned next_start
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PageUnit {
    Lines,
    Elements,
    Members,
    Matches,
}

impl std::fmt::Display for PageUnit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Lines => "lines",
            Self::Elements => "elements",
            Self::Members => "members",
            Self::Matches => "matches",
        })
    }
}
