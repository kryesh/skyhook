//! What a job's saved output presents: pages of its fields, what was left out of them,
//! its captures and the files holding its fields.
mod captures;
pub use captures::{CaptureDescriptor, FieldFile, FilePlace, Unheld};
pub use skyhook_tools::output::{
    OutputTruncation,
    products::{
        Continuation, ElementPage, LinePage, Match, MatchPage, MemberPage, NumberedLine,
        OutputPreview, PageLines, PageUnit,
    },
};

/// The most lines, values or matches one page returns.
pub const MAX_LIMIT: usize = 1000;
/// How many lines, values, matches or listed jobs one page returns.
pub type PageLimit = skyhook_base::bounded::Bounded<1, { MAX_LIMIT as u64 }>;
