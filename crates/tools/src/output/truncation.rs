use super::FieldPointer;
use crate::schema::Absence;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// What an automatic preview left out of one field, in that field's own unit
#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(untagged)]
pub enum OutputTruncation {
    /// A string showing its first and last lines around a marker line: the lines
    /// from `next_start` up to, but not including, `tail_start` are left out
    TextGap {
        field: FieldPointer,
        total_lines: usize,
        #[schemars(range(min = 1))]
        next_start: usize,
        #[schemars(range(min = 2))]
        tail_start: usize,
    },
    /// A string, continued by line position
    Text {
        field: FieldPointer,
        total_lines: usize,
        #[schemars(range(min = 1))]
        next_start: usize,
        /// Bytes into the `next_start` line, when a long line was cut
        #[schemars(range(min = 1), transform = Absence::Zero)]
        next_offset: Option<usize>,
    },
    /// An array's leading elements, plus any `kept` ranges holding complete fields
    Elements {
        field: FieldPointer,
        shown: usize,
        total_elements: usize,
        kept: Option<Vec<[usize; 2]>>,
    },
    /// An object's shown members: a collection's leading ones in source order, or
    /// none of a record emptied to fit
    Members {
        field: FieldPointer,
        shown: usize,
        total_members: usize,
        kept: Option<Vec<[usize; 2]>>,
    },
    /// Further cuts within `field`, too many to list
    Summary { field: FieldPointer, cuts: usize },
}

impl OutputTruncation {
    pub fn field(&self) -> &FieldPointer {
        match self {
            Self::TextGap { field, .. }
            | Self::Text { field, .. }
            | Self::Elements { field, .. }
            | Self::Members { field, .. }
            | Self::Summary { field, .. } => field,
        }
    }
}
