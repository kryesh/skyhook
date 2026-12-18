//! Canonical output query and presentation products.
use super::{FieldPointer, PageUnit, Value};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook_tools::schema::Absence;

/// A page of a saved field: text lines, or a JSON container's elements or
/// members. A model page omits `field` when it is the field that was requested
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(untagged)]
pub enum OutputPreview {
    Lines(LinePage),
    Elements(ElementPage),
    Members(MemberPage),
    Matches(MatchPage),
}

/// Consecutive source lines. At end of output `next_start` is absent
#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
pub struct LinePage {
    pub field: Option<FieldPointer>,
    pub lines: PageLines,
    /// The field's lines so far; none when its output is unavailable
    pub total_lines: Option<usize>,
    #[schemars(range(min = 1))]
    pub next_start: Option<usize>,
    /// Bytes into the `next_start` line, when a long line was cut
    #[schemars(range(min = 1))]
    pub next_offset: Option<usize>,
}

/// Whole consecutive array elements; one too large for a page is sampled, with
/// its shape and cuts at their source pointers. `next_start` is absent at the end
#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
pub struct ElementPage {
    pub field: Option<FieldPointer>,
    pub elements: Vec<Value>,
    pub total_elements: usize,
    #[schemars(range(min = 1))]
    pub next_start: Option<usize>,
    pub shape: Option<Value>,
    #[schemars(transform = Absence::List)]
    pub truncated: Option<Vec<OutputTruncation>>,
}

/// Whole consecutive object members in source order, like an `ElementPage`
#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
pub struct MemberPage {
    pub field: Option<FieldPointer>,
    pub members: serde_json::Map<String, Value>,
    pub total_members: usize,
    #[schemars(range(min = 1))]
    pub next_start: Option<usize>,
    pub shape: Option<Value>,
    #[schemars(transform = Absence::List)]
    pub truncated: Option<Vec<OutputTruncation>>,
}

/// A JSONPath query's matches in document order, duplicates included, or the
/// elements or members a pattern keeps, paged like an `ElementPage`. Each `at`
/// is the match's pointer in the saved output
#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
pub struct MatchPage {
    pub field: Option<FieldPointer>,
    pub matches: Vec<Match>,
    pub total_matches: usize,
    #[schemars(range(min = 1))]
    pub next_start: Option<usize>,
    pub shape: Option<Value>,
    #[schemars(transform = Absence::List)]
    pub truncated: Option<Vec<OutputTruncation>>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
pub struct Match {
    pub at: FieldPointer,
    pub value: Value,
}

/// A page's source lines: consecutive for a plain read, or each with its
/// one-based line number for a pattern search
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(untagged)]
pub enum PageLines {
    Text(Vec<String>),
    Numbered(Vec<NumberedLine>),
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
pub struct NumberedLine {
    pub line: usize,
    pub text: String,
}

/// Where a field's next page starts, in its own unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Continuation<'a> {
    /// None when the page is of the field that was requested.
    pub field: Option<&'a FieldPointer>,
    pub start: usize,
    pub unit: PageUnit,
    /// Bytes into the `start` line of text, when a long line was cut.
    pub offset: Option<usize>,
}

impl OutputPreview {
    /// Whether the page shows nothing of its field.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Lines(page) => match &page.lines {
                PageLines::Text(lines) => lines.is_empty(),
                PageLines::Numbered(lines) => lines.is_empty(),
            },
            Self::Elements(page) => page.elements.is_empty(),
            Self::Members(page) => page.members.is_empty(),
            Self::Matches(page) => page.matches.is_empty(),
        }
    }

    /// None when the page is of the field that was requested.
    pub fn field(&self) -> Option<&FieldPointer> {
        match self {
            Self::Lines(page) => page.field.as_ref(),
            Self::Elements(page) => page.field.as_ref(),
            Self::Members(page) => page.field.as_ref(),
            Self::Matches(page) => page.field.as_ref(),
        }
    }

    pub fn clear_field(&mut self) {
        match self {
            Self::Lines(page) => page.field = None,
            Self::Elements(page) => page.field = None,
            Self::Members(page) => page.field = None,
            Self::Matches(page) => page.field = None,
        }
    }

    /// The shape of a value the page shows sampled.
    pub fn shape(&self) -> Option<&Value> {
        match self {
            Self::Lines(_) => None,
            Self::Elements(page) => page.shape.as_ref(),
            Self::Members(page) => page.shape.as_ref(),
            Self::Matches(page) => page.shape.as_ref(),
        }
    }

    /// What the page left out of the values it shows.
    pub fn truncated(&self) -> &[OutputTruncation] {
        let truncated = match self {
            Self::Lines(_) => None,
            Self::Elements(page) => page.truncated.as_deref(),
            Self::Members(page) => page.truncated.as_deref(),
            Self::Matches(page) => page.truncated.as_deref(),
        };
        truncated.unwrap_or_default()
    }

    /// The next page's position; none at end of output.
    pub fn continuation(&self) -> Option<Continuation<'_>> {
        let field = self.field();
        let (start, unit, offset) = match self {
            Self::Lines(page) => (page.next_start, PageUnit::Lines, page.next_offset),
            Self::Elements(page) => (page.next_start, PageUnit::Elements, None),
            Self::Members(page) => (page.next_start, PageUnit::Members, None),
            Self::Matches(page) => (page.next_start, PageUnit::Matches, None),
        };
        Some(Continuation {
            field,
            start: start?,
            unit,
            offset,
        })
    }
}

impl LinePage {
    /// The page's text, without search line numbers.
    pub fn lines(&self) -> Vec<&str> {
        match &self.lines {
            PageLines::Text(lines) => lines.iter().map(String::as_str).collect(),
            PageLines::Numbered(lines) => lines.iter().map(|line| line.text.as_str()).collect(),
        }
    }
}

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
