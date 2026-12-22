//! Output queries: what a page selects, and the bounds every query is admitted within.
use super::*;
pub(super) use skyhook_tools::output::page::Query;
use skyhook_tools::output::page::{Expression, Request};

pub use skyhook_display::job::output::PageLimit;

/// What a page returns unless the query sets `limit`.
pub(crate) const DEFAULT_LIMIT: PageLimit = PageLimit::new::<100>();
/// The most context lines a match carries.
pub(crate) const MAX_CONTEXT: usize = 20;
/// How many `limit` is.
pub(crate) fn count(limit: PageLimit) -> usize {
    // Lossless: the bound is a `usize`.
    u64::from(limit) as usize
}

/// Paging selectors as a query sets them.
#[derive(Clone, Copy)]
pub(crate) struct Selectors {
    pub(crate) start: Option<usize>,
    pub(crate) offset: Option<usize>,
    pub(crate) context: Option<usize>,
}

impl Selectors {
    pub(crate) fn is_set(self) -> bool {
        let Self {
            start,
            offset,
            context,
        } = self.chosen();
        start.or(offset).or(context).is_some()
    }

    /// The selectors that differ from their defaults. One restating its default
    /// selects nothing, so a model that fills in schema defaults can query JSON, or
    /// list jobs.
    fn chosen(self) -> Self {
        let chosen = |value: Option<usize>, default| value.filter(|&value| value != default);
        Self {
            start: chosen(self.start, 1),
            offset: chosen(self.offset, 0),
            context: chosen(self.context, 0),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct OutputArgs {
    pub job: JobId,
    pub field: Option<FieldPointer>,
    pub start: Option<usize>,
    /// The unit of the page `start` continues; JSON pages past the first need it.
    pub unit: Option<PageUnit>,
    pub limit: Option<PageLimit>,
    pub pattern: Option<String>,
    pub context: Option<usize>,
    pub offset: Option<usize>,
    /// JSONPath (RFC 9535) query over a JSON field, rooted at it.
    pub query: Option<String>,
    /// Where in the field's bytes a page of lines starts, as the page before said: a
    /// viewer's, which a field its root keeps is read from.
    pub byte: Option<u64>,
}

/// A viewer's selection: what a model's read selects but a pattern's context and a
/// query.
impl From<skyhook_display::Output> for OutputArgs {
    fn from(output: skyhook_display::Output) -> Self {
        let skyhook_display::Output {
            job,
            field,
            start,
            unit,
            offset,
            byte,
            limit,
            pattern,
        } = output;
        Self {
            field,
            start,
            unit,
            offset,
            byte,
            limit,
            pattern,
            ..Self::new(job)
        }
    }
}

impl OutputArgs {
    pub fn new(job: JobId) -> Self {
        Self {
            job,
            field: None,
            start: None,
            unit: None,
            limit: None,
            pattern: None,
            context: None,
            offset: None,
            query: None,
            byte: None,
        }
    }

    /// Attachment intent depends on presence, never on equality to default values:
    /// any explicit field/page selector, including explicitly supplied defaults,
    /// yields a text page without images.
    pub fn selection(&self) -> OutputSelection {
        if self.field.is_some()
            || self.start.is_some()
            || self.unit.is_some()
            || self.limit.is_some()
            || self.pattern.is_some()
            || self.offset.is_some()
            || self.query.is_some()
        {
            OutputSelection::Explicit
        } else if self.context.is_some() {
            OutputSelection::Whole
        } else {
            OutputSelection::WholeWithImages
        }
    }

    /// The page this query selects, validated even when no output exists yet.
    pub(super) fn admit(self) -> Result<Query, ToolError> {
        let paging = Selectors {
            start: self.start,
            offset: self.offset,
            context: self.context,
        }
        .chosen();
        if paging.start == Some(0) || paging.context.is_some_and(|context| context > MAX_CONTEXT) {
            return Err(ToolError::invalid_arguments(format!(
                "start must be positive and context 0-{MAX_CONTEXT}"
            )));
        }
        if paging.context.is_some() && self.pattern.is_none() {
            return Err(ToolError::invalid_arguments("context requires pattern"));
        }
        let start = paging.start.unwrap_or(1);
        let filter = match self.query {
            Some(_)
                if self.pattern.is_some()
                    || paging.offset.is_some()
                    || paging.context.is_some() =>
            {
                return Err(ToolError::invalid_arguments(
                    "query selects JSON matches: page them with start and limit, not pattern, offset or context",
                ));
            }
            Some(query) => Some(Expression::Path(query)),
            None => self.pattern.map(Expression::Pattern),
        };
        Ok(Request {
            field: self.field.unwrap_or_else(FieldPointer::result),
            limit: count(self.limit.unwrap_or(DEFAULT_LIMIT)),
            start,
            offset: paging.offset.unwrap_or(0),
            context: paging.context.unwrap_or(0),
            filter,
            unit: self.unit,
            byte: self.byte,
        }
        .compile()?)
    }
}
