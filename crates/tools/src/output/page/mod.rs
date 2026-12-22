//! Explicit pages of a saved field: the session and its root use the same
//! selection rules, sampler, and continuation positions.
mod elements;
mod query;

use super::{
    FieldPointer, Presented,
    preview::{self, Clipped, check_cancelled, saved_json},
    products::{LinePage, OutputPreview, PageLines, PageUnit},
    text::{self, IO_BUFFER_BYTES, Lines, Refusal, Text},
};
use crate::error::AdmissionError;
use elements::Container;
use grep_regex::RegexMatcher;
use serde::{Deserialize, Serialize};
use serde_json_path::JsonPath;
use skyhook_base::failure::{Operation, Subject};
use std::io::{BufRead, BufReader, Read};
use struson::reader::{JsonReader, JsonStreamReader, ValueType};
use tokio_util::sync::CancellationToken;

pub use query::too_large;

/// Why a query did not parse, with the filter syntax models most often mistake.
const QUERY_SYNTAX: &str = "query is not a JSONPath (RFC 9535) query. Filters are written \
    $[?search(@.title, '[Ee]ncoder')]: match() tests a whole string and search() any part of it, \
    and comparisons read @.count > 2 or @.state == 'open', joined with && and ||.";

/// The filter as supplied, not re-rendered from its parsed representation.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Expression {
    Pattern(String),
    Path(String),
}

/// A page position, with the filter source as supplied on the wire.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Request {
    pub field: FieldPointer,
    pub limit: usize,
    pub unit: Option<PageUnit>,
    pub start: usize,
    pub offset: usize,
    pub context: usize,
    pub filter: Option<Expression>,
    pub byte: Option<u64>,
}

enum Filter {
    Pattern(Box<RegexMatcher>),
    Path(JsonPath),
}

/// A request and its compiled filter. The request stays read-only so they agree.
pub struct Query {
    request: Request,
    compiled: Option<Filter>,
}

impl std::ops::Deref for Query {
    type Target = Request;

    fn deref(&self) -> &Request {
        &self.request
    }
}

impl Request {
    pub fn compile(self) -> Result<Query, AdmissionError> {
        let compiled = match &self.filter {
            Some(Expression::Pattern(source)) => {
                Some(Filter::Pattern(Box::new(pattern_matcher(source)?)))
            }
            Some(Expression::Path(source)) => {
                let path = JsonPath::parse(source).map_err(|_| {
                    AdmissionError::invalid_arguments(QUERY_SYNTAX)
                        .operation(Operation::Validate, Subject::argument(["query"]))
                })?;
                Some(Filter::Path(path))
            }
            None => None,
        };
        Ok(Query {
            request: self,
            compiled,
        })
    }
}

fn pattern_matcher(pattern: &str) -> Result<RegexMatcher, AdmissionError> {
    skyhook_worker::op::line_matcher()
        .build(pattern)
        .map_err(|_| {
            AdmissionError::invalid_arguments("regular expression could not be compiled")
                .operation(Operation::Validate, Subject::argument(["pattern"]))
        })
}

impl Query {
    /// Payload a root selection sends besides the snapshot name and page positions.
    pub fn selector_bytes(&self) -> usize {
        self.field.as_str().len()
            + match &self.filter {
                Some(Expression::Path(source) | Expression::Pattern(source)) => source.len(),
                None => 0,
            }
    }

    pub fn request(&self) -> Request {
        self.request.clone()
    }

    pub fn pattern(&self) -> Option<&str> {
        if let Some(Expression::Pattern(source)) = &self.filter {
            Some(source)
        } else {
            None
        }
    }

    pub fn path(&self) -> bool {
        matches!(self.filter, Some(Expression::Path(_)))
    }

    pub fn validate_lines(&self) -> Result<(), AdmissionError> {
        if self.path() {
            return Err(AdmissionError::invalid_arguments(
                "field is text: query applies to a JSON object or array",
            ));
        }
        self.starts_in(PageUnit::Lines)
    }

    /// Whether a page counting `unit` may start where the query asks. A position
    /// past the first continues a page, and holds only in that page's unit: a
    /// field read as lines while its job ran can be JSON once it finished, so a
    /// JSON page needs the unit named, and a named unit must match.
    fn starts_in(&self, unit: PageUnit) -> Result<(), AdmissionError> {
        let start = self.start;
        let restart = "a field read as lines while its job ran can be JSON once it finished, \
            and no line position applies to it: read it from start 1";
        match self.unit {
            _ if start == 1 => Ok(()),
            Some(given) if given == unit => Ok(()),
            None if unit == PageUnit::Lines => Ok(()),
            Some(given) => Err(AdmissionError::invalid_arguments(format!(
                "start continues {given}, but this field pages {unit}: {restart}"
            ))),
            None => Err(AdmissionError::invalid_arguments(format!(
                "start past 1 on a JSON field continues a page: pass the unit it named ({unit} here); {restart}"
            ))),
        }
    }

    pub fn lines(&self, terminal: bool) -> text::Selection {
        text::Selection {
            start: if self.path() { 1 } else { self.start },
            offset: self.offset,
            context: self.context,
            limit: self.limit,
            terminal,
        }
    }

    pub fn read_lines<R: BufRead>(
        &self,
        input: Text<R>,
        terminal: bool,
        cancellation: &CancellationToken,
    ) -> Result<(LinePage, Option<u64>), AdmissionError> {
        let matcher = match &self.compiled {
            Some(Filter::Pattern(matcher)) => Some(matcher.as_ref()),
            _ => None,
        };
        let page = input
            .select(&self.lines(terminal), matcher, cancellation)
            .map_err(failed(self))?;
        Ok(response(self, page))
    }
}

pub fn empty(query: &Query, total: Option<usize>, terminal: bool) -> LinePage {
    response(query, query.lines(terminal).empty(total)).0
}

pub fn response(query: &Query, page: text::Page) -> (LinePage, Option<u64>) {
    let lines = match page.lines {
        Lines::Text(lines) => PageLines::Text(lines),
        Lines::Numbered(lines) => PageLines::Numbered(lines),
    };
    let shown = LinePage {
        field: Some(query.field.clone()),
        start: None,
        offset: None,
        lines,
        total_lines: page.total,
        next_start: page.next.map(|(start, _)| start),
        next_offset: page
            .next
            .map(|(_, offset)| offset)
            .filter(|offset| *offset != 0),
    };
    (shown, page.byte)
}

pub fn invalid_offset() -> AdmissionError {
    AdmissionError::invalid_arguments(
        "offset must be within the starting line at a UTF-8 character boundary",
    )
}

pub fn refused(field: &FieldPointer, why: Refusal) -> AdmissionError {
    match why {
        Refusal::Unavailable => unavailable(field),
        Refusal::Cancelled => AdmissionError::cancelled(),
        Refusal::InvalidUtf8 => not_utf8(),
        Refusal::InvalidOffset => invalid_offset(),
        Refusal::LineTooLong => AdmissionError::failed(format!(
            "regex source line exceeds {} MiB; read this field without a pattern",
            skyhook_base::limits::WHOLE_VALUE_BYTES >> 20
        )),
    }
}

pub fn failed(query: &Query) -> impl Fn(text::Error) -> AdmissionError + '_ {
    |error| match error {
        text::Error::Read(error) => error.into(),
        text::Error::Refused(why) => refused(&query.field, why),
    }
}

pub fn not_utf8() -> AdmissionError {
    AdmissionError::failed("saved output is not UTF-8")
}

/// How reading `field` fails once the bytes saved for it cannot be read.
pub fn unavailable(field: &FieldPointer) -> AdmissionError {
    AdmissionError::failed(format!("saved output for {field} is no longer available"))
}

/// A reader positioned at a JSON value, and a meter that can bound what it reads
/// from there on.
pub struct JsonField<'a> {
    reader: JsonStreamReader<Metered<'a>>,
    meter: Meter,
    /// Stored strings the reading spliced as a prefix, with their whole extents.
    clipped: Clipped,
}

impl<'a> JsonField<'a> {
    pub fn new(input: Box<dyn Read + 'a>, clipped: Clipped) -> Box<Self> {
        let meter = Meter::default();
        let reader = crate::output::json::reader(Metered {
            input,
            meter: meter.clone(),
        });
        Box::new(Self {
            reader,
            meter,
            clipped,
        })
    }
}

/// The bytes a reader may still take from its source; unbounded until armed.
#[derive(Clone, Default)]
struct Meter(std::rc::Rc<std::cell::Cell<Allowance>>);

#[derive(Clone, Copy, Default)]
enum Allowance {
    #[default]
    Unmetered,
    Left(u64),
    /// A read past the allowance was refused.
    Refused,
}

impl Meter {
    fn arm(&self, bytes: u64) {
        self.0.set(Allowance::Left(bytes));
    }

    fn refused(&self) -> bool {
        matches!(self.0.get(), Allowance::Refused)
    }
}

struct Metered<'a> {
    input: Box<dyn Read + 'a>,
    meter: Meter,
}

impl Read for Metered<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let left = match self.meter.0.get() {
            Allowance::Unmetered => return self.input.read(buffer),
            Allowance::Left(left) if left > 0 || buffer.is_empty() => left,
            Allowance::Left(_) | Allowance::Refused => {
                self.meter.0.set(Allowance::Refused);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::FileTooLarge,
                    "input limit reached",
                ));
            }
        };
        let count = buffer
            .len()
            .min(usize::try_from(left).unwrap_or(usize::MAX));
        let read = self.input.read(&mut buffer[..count])?;
        self.meter.0.set(Allowance::Left(left - read as u64));
        Ok(read)
    }
}

pub fn missing() -> AdmissionError {
    AdmissionError::invalid_arguments("field does not exist in this result")
}

impl JsonField<'_> {
    /// Read a JSON container or descend to a value inside it. Only inner
    /// values can be scalar; an outer scalar is a damaged saved container.
    pub fn page(
        &mut self,
        at: &FieldPointer,
        query: &Query,
        terminal: bool,
        cancellation: &CancellationToken,
    ) -> Result<OutputPreview, AdmissionError> {
        let field = &query.field;
        let reader = &mut self.reader;
        if field != at {
            for segment in field.segments().skip(at.segments().count()) {
                check_cancelled(cancellation)?;
                if !descend(reader, &segment, cancellation)? {
                    return Err(missing());
                }
            }
        }
        let container = match reader.peek().map_err(saved_json)? {
            ValueType::Object => Container::Object,
            ValueType::Array => Container::Array,
            _ if at == field => return Err(saved_json("a stored field is not an object or array")),
            _ => {
                return self
                    .scalar(query, terminal, cancellation)
                    .map(OutputPreview::Lines);
            }
        };
        if query.offset > 0 || query.context > 0 {
            return Err(AdmissionError::invalid_arguments(format!(
                "field is a JSON {}: start pages its {} and pattern filters them; offset and context apply to text",
                container.name(),
                container.unit(),
            )));
        }
        query.starts_in(if query.compiled.is_some() {
            PageUnit::Matches
        } else {
            container.unit()
        })?;
        let (first, limit) = (query.start - 1, query.limit);
        match &query.compiled {
            Some(filter) => query::page(self, field, filter, first, limit, cancellation),
            None => elements::page(self, container, field, first, limit, cancellation),
        }
    }

    fn scalar(
        &mut self,
        query: &Query,
        terminal: bool,
        cancellation: &CancellationToken,
    ) -> Result<LinePage, AdmissionError> {
        let reader = &mut self.reader;
        let bytes: &[u8] = match reader.peek().map_err(saved_json)? {
            ValueType::String => {
                query.validate_lines()?;
                let string = reader.next_string_reader().map_err(saved_json)?;
                let input = BufReader::with_capacity(IO_BUFFER_BYTES, string);
                return Ok(query
                    .read_lines(Text::new(input, 1, None), terminal, cancellation)?
                    .0);
            }
            ValueType::Number => reader.next_number_as_str().map_err(saved_json)?.as_bytes(),
            ValueType::Boolean => {
                if reader.next_bool().map_err(saved_json)? {
                    b"true"
                } else {
                    b"false"
                }
            }
            ValueType::Null => {
                reader.next_null().map_err(saved_json)?;
                b"null"
            }
            _ => unreachable!("scalar value"),
        };
        query.validate_lines()?;
        Ok(query
            .read_lines(Text::new(bytes, 1, None), terminal, cancellation)?
            .0)
    }
}

/// Position `reader` at member or element `segment` of its next value; false
/// when that value has none.
fn descend<R: Read>(
    reader: &mut JsonStreamReader<R>,
    segment: &str,
    cancellation: &CancellationToken,
) -> Result<bool, AdmissionError> {
    match reader.peek().map_err(saved_json)? {
        ValueType::Object => {
            reader.begin_object().map_err(saved_json)?;
            while reader.has_next().map_err(saved_json)? {
                check_cancelled(cancellation)?;
                if reader.next_name().map_err(saved_json)? == segment {
                    return Ok(true);
                }
                reader.skip_value().map_err(saved_json)?;
            }
            Ok(false)
        }
        ValueType::Array if let Some(index) = FieldPointer::array_index(segment) => {
            reader.begin_array().map_err(saved_json)?;
            for _ in 0..index {
                check_cancelled(cancellation)?;
                if !reader.has_next().map_err(saved_json)? {
                    return Ok(false);
                }
                reader.skip_value().map_err(saved_json)?;
            }
            Ok(reader.has_next().map_err(saved_json)?)
        }
        _ => Ok(false),
    }
}
