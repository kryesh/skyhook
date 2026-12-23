//! Saved output presentation, independent of model providers and execution transports.
mod args;
mod captures;
mod files;
mod finalization;
mod json;
mod products;
mod projection;
mod reader;
mod saved;
mod stream;
pub(crate) use args::{DEFAULT_LIMIT, MAX_CONTEXT, Selectors, count};
pub use args::{OutputArgs, PageLimit};
pub(crate) use captures::{CompletedCapture, HostOutput};
use files::Reaching;
pub(crate) use files::{HeldFile, Reach, TargetFiles, ViewerReach};
pub(crate) use finalization::prepare_completed;
use preview::check_cancelled;
pub(super) use preview::serialized_bytes;
pub use products::{OutputSelection, PresentedOutput};
use reader::Ending;
pub(crate) use saved::{Output, Saved};
use saved::{Stored, prepare_document};

use super::{JobEnvelope, JobError, JobManager, JobState, JobView, QuestionOutput};
use skyhook_display::job::ViewKind;

use crate::{
    session::{CaptureRow, OutputRows, SharedDb, StagedCapture},
    tool::ToolError,
};
use serde_json::{Value, json};
use skyhook_base::job::JobId;
use skyhook_display::job::output::{
    CaptureDescriptor, FieldFile, FilePlace, LinePage, OutputPreview, PageUnit,
};
use skyhook_display::tool::policy::CapabilitySet;
use skyhook_tools::{
    diagnostic::DiagnosticViewer,
    output::{CaptureKind, FieldPointer, Presented, page::JsonField, preview},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader, Read, Write},
};

// Leave room for a typical 100-line page, plus its JobView envelope.
pub(crate) use preview::CONTENT_BYTES;
pub(crate) const PAGE_BYTES: usize = CONTENT_BYTES + 2048;
use skyhook_tools::output::text::IO_BUFFER_BYTES;
/// Capture pages host inspection reads at once while hydrating a presentation.
const HYDRATED_PAGES: usize = 4;
/// The most lines an inspection shows of a running job's capture: its latest.
const LIVE_LINES: PageLimit = PageLimit::new::<20>();
/// The bytes of a stream's end a target reports with a stream it kept in a file: what
/// a preview of both ends shows of them.
pub(crate) const STREAM_TAIL_BYTES: u64 = preview::TEXT_BYTES as u64;
/// How often at most a target tells of the latest of a stream it is keeping.
pub(crate) const STREAM_LATEST_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

/// Where the session host keeps saved output that is too large for its database: its
/// spill directory, when its user has a cache directory, and the bytes of one field
/// past which a file holds it.
#[derive(Clone, Debug)]
pub(crate) struct Spill {
    pub root: Option<std::path::PathBuf>,
    pub bytes: u64,
}

impl Default for Spill {
    fn default() -> Self {
        Self::kept_in(skyhook_worker::fs::spill::root())
    }
}

impl Spill {
    /// Large output kept in files under `root`, or with none not kept.
    pub(crate) fn kept_in(root: Option<std::path::PathBuf>) -> Self {
        Self {
            root,
            bytes: skyhook_base::limits::SAVED_FIELD_BYTES,
        }
    }
}

/// Only a model-facing read by the job's owner can acknowledge its pending
/// notification.
#[derive(Clone, Copy)]
pub(crate) enum OutputOptions<'a> {
    /// Viewer inspection shows file details and errors instead of placeholders.
    Viewer(Option<&'a dyn Reach>),
    /// When `reader` and the job share an owner, the read holds the delivery.
    /// What the job's target holds of its output is read there through `reach`, by
    /// a call that has one.
    Model {
        reader: Option<super::JobId>,
        fit: Fit,
        reach: Option<&'a dyn Reach>,
    },
}

/// How much of a finished result a whole read presents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fit {
    /// Within the presentation budget, as a model reads it.
    Preview,
    /// A viewer's preview omits unavailable fields rather than presenting placeholders.
    Inspect,
    /// All of it, as a script holds it: what a script returns is presented again.
    Whole,
}

impl JobManager {
    /// The output rows of job `id`'s current run.
    pub(crate) async fn output(&self, id: JobId) -> Output {
        let invocation = self.entry(id, |entry| entry.invocation).await;
        let invocation = invocation.unwrap_or_default();
        self.run_output(id, invocation)
    }

    /// Host inspection with automatic pages for captures absent from the whole
    /// presentation: a running job's from their last page, so that repeated
    /// inspection follows them. Any explicit selection (including `context: 0`)
    /// suppresses hydration, and a present JSON null is not an absent capture. A
    /// page failure is embedded as `{error}` in that capture's `output`.
    ///
    /// Host inspection never acknowledges an agent's pending notification.
    /// Stored captures are listed as `captures: [{field, complete}]`; an
    /// incomplete capture is exposed only as raw pages, never as a result.
    pub(crate) async fn inspect_output_with_captures(
        &self,
        args: OutputArgs,
        cancellation: crate::job::CancellationToken,
        capabilities: &CapabilitySet,
        reach: Option<&dyn Reach>,
    ) -> Result<PresentedOutput, ToolError> {
        use futures_util::{StreamExt, stream};

        let job = args.job;
        let mut output = self
            .present_output_with(
                args,
                cancellation.clone(),
                capabilities,
                OutputOptions::Viewer(reach),
            )
            .await?;
        let live = !output.state.is_terminal();
        let mut pages = stream::iter(std::mem::take(&mut output.capture_targets))
            .map(|target| {
                let mut query = OutputArgs::new(job);
                query.field = Some(target.field);
                let cancellation = cancellation.clone();
                let reads = self.store().reads();
                async move {
                    let page = async {
                        if live {
                            let held = reads.clone();
                            let latest = self.store().output_changes().following();
                            let start = move || {
                                let reader = reader::CaptureReader::new(reads, target.capture)
                                    .following(latest.get(&target.capture).cloned());
                                reader::last_page_start(reader, args::count(LIVE_LINES))
                            };
                            query.start = Some(held.hold(start).await?);
                            query.unit = Some(PageUnit::Lines);
                            query.limit = Some(LIVE_LINES);
                        }
                        self.present_output_with(
                            query,
                            cancellation,
                            capabilities,
                            OutputOptions::Viewer(reach),
                        )
                        .await
                    };
                    (target.index, page.await)
                }
            })
            .buffer_unordered(HYDRATED_PAGES);
        while let Some((index, page)) = pages.next().await {
            output.attach_capture(index, page);
        }
        Ok(output)
    }

    /// Return the state and presentation from the same job snapshot. Explicit
    /// field/page queries always retain full output.
    pub(crate) async fn present_output_with<'a>(
        &self,
        args: OutputArgs,
        cancellation: crate::job::CancellationToken,
        viewer: impl Into<DiagnosticViewer<'a>>,
        options: OutputOptions<'_>,
    ) -> Result<PresentedOutput, ToolError> {
        let viewer = viewer.into();
        let (reader, fit, reach) = match options {
            OutputOptions::Viewer(reach) => (None, Fit::Inspect, reach),
            OutputOptions::Model { reader, fit, reach } => (reader, fit, reach),
        };
        let model = fit != Fit::Inspect;
        let selection = args.selection();
        let job = args.job;
        let named = args.field.is_some();
        let query = args.admit()?;
        let field = (selection == OutputSelection::Explicit).then(|| query.field.clone());
        let ((envelope, asked), delivery) = self
            .presenting(job, reader, move |entry| entry.for_output(job))
            .await?;
        let terminal = envelope.state.is_terminal();
        let ran = &envelope.spec.location;
        let attach = selection == OutputSelection::WholeWithImages;
        let wanted = if field.is_some() {
            let reaching = reach.map_or(Reaching::Nothing, |reach| reach.reaching(ran));
            Wanted::Page {
                query,
                terminal,
                reaching,
            }
        } else if model && attach && envelope.state == JobState::Running {
            Wanted::Live(job)
        } else {
            Wanted::Automatic(envelope.id, envelope.state, fit)
        };
        let (saved, shown) = wanted.read(self, &envelope, reach, &cancellation).await?;
        let (mut unheld, mut next_byte) = (None, None);
        let mut shown = match shown {
            Shown::File(file, query) => {
                let (page, byte) =
                    files::page(reach, ran, file, query, terminal, &cancellation).await?;
                next_byte = byte;
                Shown::Page(OutputPreview::Lines(page))
            }
            Shown::Part(page, byte) => {
                next_byte = byte;
                Shown::Page(OutputPreview::Lines(page))
            }
            Shown::Unheld { field, bytes } => {
                unheld = Some(skyhook_display::job::output::Unheld {
                    field,
                    target: ran.target.clone(),
                    bytes,
                });
                Shown::Projected(None)
            }
            shown => shown,
        };
        if model
            && let Shown::Page(page) = &mut shown
            && named
            && field.as_ref() == page.field()
        {
            page.clear_field();
        }
        let whole = matches!(shown, Shown::Whole(_));
        let acknowledges =
            delivery.filter(|_| model && (terminal || matches!(shown, Shown::Question)));
        let (result, mut annotations) =
            saved.presentation(shown, asked, envelope.state, field.as_ref());
        if !model && let Some(captures) = &mut annotations.captures {
            // An unavailable snapshot has no raw page to hydrate or offer to read.
            for capture in captures {
                if let Some(reason @ (saved::Unreadable::Unreached | saved::Unreadable::Lost)) =
                    saved.unreadable.get(&capture.field)
                {
                    capture.output =
                        Some(Box::new(JobView::failure(reason.to_string(), None, false)));
                    annotations.notice = None;
                }
            }
        }
        let capture_targets = annotations
            .captures
            .iter()
            .flatten()
            .enumerate()
            .filter(|(_, capture)| {
                attach
                    && !model
                    && capture.output.is_none()
                    && !shows(result.as_ref(), &capture.field)
            })
            .map(|(index, capture)| products::HydrationTarget {
                index,
                field: capture.field.clone(),
                capture: saved.captures[&capture.field].id,
            })
            .collect();
        Ok(PresentedOutput {
            files: if model {
                Vec::new()
            } else {
                captures::field_files(&saved, ran)
            },
            unheld,
            next_byte,
            state: envelope.state,
            view: envelope.view(viewer, ViewKind::Inspection, result, annotations),
            images: if attach { envelope.images } else { Vec::new() },
            // A whole result holds raw data; anything else was fitted already.
            presented: if whole {
                saved.presented
            } else {
                Presented::presentation(FieldPointer::root())
            },
            capture_targets,
            acknowledges,
        })
    }

    /// The model's view of this invocation, live or on recovery. An inspection
    /// saved the target's fitted view; neither fit it again nor reread the target.
    pub(crate) async fn response(
        &self,
        envelope: &JobEnvelope,
        viewer: DiagnosticViewer<'_>,
    ) -> Result<Value, ToolError> {
        let (saved, shown) = Wanted::Response
            .read(self, envelope, None, &Default::default())
            .await?;
        if let Shown::Whole(view) = shown {
            return view
                .ok_or_else(|| ToolError::failed("job-output query completed without a response"));
        }
        let (result, annotations) = saved.presentation(shown, None, envelope.state, None);
        Ok(envelope
            .view(viewer, ViewKind::Response, result, annotations)
            .into_value())
    }

    /// The result `envelope`'s run saved, with its fields' presentations.
    pub(crate) async fn saved_result(
        &self,
        envelope: &JobEnvelope,
        reach: Option<&dyn Reach>,
    ) -> Result<Option<crate::tool::ToolOutput>, JobError> {
        if !envelope.state.is_terminal() {
            return Ok(None);
        }
        let (saved, shown) = Wanted::Result
            .read(self, envelope, reach, &Default::default())
            .await
            .map_err(|error| JobError::Output(Box::new(error)))?;
        Ok(match shown {
            Shown::Whole(Some(value)) => {
                Some(crate::tool::ToolOutput::new(value).with_presented(saved.presented))
            }
            _ => None,
        })
    }
}

impl super::JobFacts {
    /// The question and envelope must describe the very same delivery.
    pub(super) fn for_output(&self, job: JobId) -> (JobEnvelope, Option<QuestionOutput>) {
        let asked = self
            .waiting()
            .then(|| self.asking().map(super::Asking::output).unwrap_or_default());
        (self.envelope(job), asked)
    }
}

impl Output {
    /// Present a pending delivery off the core, without rereading the job or reaching
    /// its target. Even a failure to read is a view of this run for this viewer.
    pub(super) fn notification(
        &self,
        envelope: JobEnvelope,
        asked: Option<QuestionOutput>,
        viewer: DiagnosticViewer<'_>,
    ) -> JobView {
        let wanted = Wanted::Automatic(envelope.id, envelope.state, Fit::Preview);
        let show = |saved| wanted.show(saved, &Default::default());
        match Saved::load(self).and_then(show) {
            Ok((saved, shown)) => {
                let (result, annotations) = saved.presentation(shown, asked, envelope.state, None);
                envelope.view(viewer, ViewKind::Inspection, result, annotations)
            }
            Err(error) => super::unpresentable_view(&envelope, viewer, &error),
        }
    }
}

impl Saved {
    fn presentation(
        &self,
        shown: Shown,
        asked: Option<QuestionOutput>,
        state: JobState,
        field: Option<&FieldPointer>,
    ) -> (Option<Value>, skyhook_display::job::Presentation) {
        let mut annotations = skyhook_display::job::Presentation::default();
        let mut result = None;
        match shown {
            Shown::Whole(whole) => result = whole,
            Shown::Projected(None) => {}
            Shown::Projected(Some(preview)) => {
                result = Some(preview.value);
                annotations.shape = preview.shape;
                annotations.truncated =
                    (!preview.truncated.is_empty()).then_some(preview.truncated);
            }
            Shown::Live(captures) => {
                annotations.captures = (!captures.is_empty()).then_some(captures);
                return (None, annotations);
            }
            Shown::Question => annotations.question = asked,
            Shown::Page(page) => annotations.preview = Some(page),
            Shown::File(..) | Shown::Held(..) | Shown::Part(..) | Shown::Unheld { .. } => {
                unreachable!("resolved on the job's target or presented as a page")
            }
        }
        // A complete capture is simply a field of the result, read by pointer.
        let mut captures = captures::available_captures(self, state.is_terminal());
        captures.retain(|capture| !capture.complete);
        let incomplete = state.is_terminal()
            && captures.iter().any(|capture| {
                field.is_none_or(|field| *field == capture.field || field.contains(&capture.field))
            });
        let cut = self
            .product
            .as_ref()
            .is_some_and(|product| !product.captures_complete);
        if incomplete || cut && state == JobState::Completed {
            annotations.notice = Some(skyhook_display::job::Notice::OutputIncomplete);
        }
        annotations.captures = (!captures.is_empty()).then_some(captures);
        (result, annotations)
    }
}

/// What a read wants shown of a run's saved output.
enum Wanted {
    Response,
    Result,
    Live(JobId),
    Automatic(JobId, JobState, Fit),
    Page {
        query: args::Query,
        terminal: bool,
        reaching: Reaching,
    },
}

impl Wanted {
    /// Hold a session reader only while reading the session's own output. If the
    /// target holds fields we need, resume with the very same snapshot.
    async fn read(
        self,
        jobs: &JobManager,
        envelope: &JobEnvelope,
        reach: Option<&dyn Reach>,
        cancellation: &super::CancellationToken,
    ) -> Result<(Saved, Shown), ToolError> {
        let output = jobs.run_output(envelope.id, envelope.invocation);
        let reads = output.reads.clone();
        let token = cancellation.clone();
        let ran = &envelope.spec.location;
        let spec = envelope.spec.clone();
        let read = move || {
            let mut saved = Saved::load(&output)?;
            let requests = self.requests(&mut saved, &spec)?;
            if requests.is_empty() {
                self.show(saved, &token)
            } else {
                Ok((saved, Shown::Held(self, requests)))
            }
        };
        let shown = reads.hold(read).await?;
        let (mut saved, Shown::Held(wanted, requests)) = shown else {
            return Ok(shown);
        };
        let reach = reach.filter(|reach| reach.reaching(ran) != Reaching::Nothing);
        match files::fetch(reach, ran, requests, &mut saved, cancellation).await {
            Ok(files::Fetched::Bytes) => {}
            Ok(files::Fetched::Selected(shown)) => {
                check_cancelled(cancellation)?;
                let json = shown.map_err(ToolError::cause)?;
                let shown = if matches!(wanted, Self::Page { .. }) {
                    Shown::Page(serde_json::from_str(&json)?)
                } else {
                    Shown::Projected(Some(serde_json::from_str(&json)?))
                };
                return Ok((saved, shown));
            }
            // Only previews can use retained data when a file is unavailable.
            Err(error) => {
                check_cancelled(cancellation)?;
                if !matches!(wanted, Self::Automatic(_, _, Fit::Preview | Fit::Inspect))
                    || files::stopped_or_refused(&error)
                {
                    return Err(error);
                }
            }
        }
        let token = cancellation.clone();
        reads.hold(move || wanted.show(saved, &token)).await
    }

    /// A large delegated result can be paged where it was saved, under
    /// the same budget as a session-held result.
    /// Text pages open their file at the requested line instead; only a
    /// preview or an enclosing value needs the start of the text here.
    fn requests(
        &self,
        saved: &mut Saved,
        spec: &super::JobSpec,
    ) -> Result<Vec<files::Request>, ToolError> {
        use stream::Reading;
        let mut requests = Vec::new();
        let (query, reading, delegate) = match self {
            Self::Response | Self::Live(_) => return Ok(requests),
            Self::Automatic(_, state, _) if !state.is_terminal() => return Ok(requests),
            Self::Result | Self::Automatic(_, _, Fit::Whole) => (None, Reading::Whole, false),
            Self::Automatic(_, _, Fit::Preview | Fit::Inspect) => (
                None,
                Reading::Sampled {
                    presented: &saved.presented,
                },
                true,
            ),
            Self::Page {
                query, terminal, ..
            } => (Some(query), reading(query), *terminal),
        };
        for capture in saved.captures.values().filter(|capture| capture.referenced) {
            let crate::session::CaptureBytes::Target(file) = &capture.bytes else {
                continue;
            };
            let field = &capture.pointer;
            let json = saved.json(capture);
            let mut bytes = file.file.extent.bytes;
            if let Some(query) = query {
                let selected = &query.field;
                let inside = field.contains(selected);
                if !(selected.contains(field) || json && (inside || selected == field)) {
                    continue;
                }
                // A nested query's limit applies to its value, not the container.
                let limit = skyhook_base::limits::WHOLE_VALUE_BYTES;
                if !inside && matches!(reading, Reading::Whole) && bytes > limit as u64 {
                    return Err(skyhook_tools::output::page::too_large(limit).into());
                }
            }
            if !json && reading.clips(field).is_some() {
                // Streams that keep both ends are sampled from those bytes alone.
                if saved.presented.ends().contains(field) {
                    continue;
                }
                let prefix = saved.retained(capture.id, stream::PREFIX_BYTES)?;
                // An enclosing page uses the page budget, not the preview's line limit.
                let limit = if query.is_some() {
                    stream::PREFIX_BYTES
                } else {
                    preview::TEXT_BYTES as u64 + 1
                };
                bytes = bytes.min(limit);
                let enough = prefix.len() as u64 >= bytes
                    || (query.is_none()
                        && memchr::memchr_iter(b'\n', &prefix).count() >= preview::TEXT_LINES);
                saved.fetched.insert(field.clone(), prefix);
                if enough {
                    continue;
                }
            }
            let selection = if delegate && json && file.on_root(&spec.location) {
                stream::selection(saved, field, &spec.tool, bytes, query)
            } else {
                None
            };
            requests.push(files::Request {
                field: field.clone(),
                file: file.clone(),
                bytes,
                selection,
            });
        }
        Ok(requests)
    }

    fn show(
        self,
        mut saved: Saved,
        cancellation: &super::CancellationToken,
    ) -> Result<(Saved, Shown), ToolError> {
        let shown = self
            .select(&mut saved, cancellation)
            .map_err(|error| saved.failed(error))?;
        Ok((saved, shown))
    }

    fn select(
        self,
        saved: &mut Saved,
        cancellation: &super::CancellationToken,
    ) -> Result<Shown, ToolError> {
        let (query, terminal, reaching) = match self {
            Self::Live(job) => return captures::live(saved, job, cancellation).map(Shown::Live),
            Self::Automatic(_, JobState::WaitingInput, _) => return Ok(Shown::Question),
            Self::Automatic(job, state, _) if !state.is_terminal() || saved.product.is_none() => {
                let mut default = OutputArgs::new(job);
                default.field = saved.product.as_ref().map(|_| FieldPointer::root());
                (default.admit()?, state.is_terminal(), Reaching::Nothing)
            }
            Self::Response
                if saved
                    .product
                    .as_ref()
                    .is_some_and(|product| product.inspection) =>
            {
                return Ok(Shown::Whole(saved.result()?));
            }
            Self::Response | Self::Automatic(_, _, Fit::Preview | Fit::Inspect) => {
                // Unlike text, a JSON capture has no usable partial representation.
                for (field, capture) in &saved.captures {
                    if matches!(capture.bytes, crate::session::CaptureBytes::Target(_))
                        && saved.json(capture)
                        && !saved.fetched.contains_key(field)
                    {
                        saved
                            .unreadable
                            .entry(field.clone())
                            .or_insert(saved::Unreadable::Unreached);
                        if matches!(self, Self::Automatic(_, _, Fit::Inspect))
                            && let Some(product) = &mut saved.product
                        {
                            product.omit_snapshot(field);
                        }
                    }
                }
                return projection::project(saved, cancellation).map(Shown::Projected);
            }
            Self::Result | Self::Automatic(_, _, Fit::Whole) => {
                return Ok(Shown::Whole(saved.result()?));
            }
            Self::Page {
                query,
                terminal,
                reaching,
            } => (query, terminal, reaching),
        };
        if !terminal && (query.field == FieldPointer::result() || query.field.is_root()) {
            if query.path() {
                return Err(ToolError::invalid_arguments(
                    "the result is saved when the job finishes: query it then",
                ));
            }
            let empty = reader::empty(&query, None, false);
            return Ok(Shown::Page(OutputPreview::Lines(empty)));
        }
        page(saved, query, (terminal, reaching), cancellation)
    }
}

/// What a presentation shows of its saved output besides the envelope.
enum Shown {
    Whole(Option<Value>),
    Projected(Option<preview::Preview>),
    Question,
    Live(Vec<CaptureDescriptor>),
    Page(OutputPreview),
    /// A page of the file that holds the selected field on the job's target.
    File(crate::session::TargetFile, args::Query),
    /// A page of what the session holds of a field its target keeps whole, with where in
    /// the field's bytes its next page starts.
    Part(LinePage, Option<u64>),
    /// The selected page starts past what the session holds of a field its target
    /// keeps whole, in this many bytes, which the reader does not reach there.
    Unheld {
        field: FieldPointer,
        bytes: u64,
    },
    /// Fields to retrieve before finishing this selection.
    Held(Wanted, Vec<files::Request>),
}

/// Filters read their field whole; pages need only prefixes of stored text.
fn reading(query: &args::Query) -> stream::Reading<'static> {
    if query.filter.is_some() {
        stream::Reading::Whole
    } else {
        stream::Reading::SAMPLED
    }
}

/// One page of the selected field, in its own unit: lines of text, or the
/// elements or members of JSON, which a pattern filters like lines. What the job's
/// target keeps in files is left to its reader to read there, as `reaching` reaches
/// it: the text a page selects, or a page of it past what the session holds, and the
/// fields a filter reads whole.
fn page(
    saved: &mut Saved,
    query: args::Query,
    (terminal, reaching): (bool, Reaching),
    cancellation: &super::CancellationToken,
) -> Result<Shown, ToolError> {
    let reading = reading(&query);
    let Some(capture) = saved.captures.get(&query.field) else {
        return stream::page(saved, &query, terminal, reading, cancellation).map(Shown::Page);
    };
    if saved.json(capture) {
        let mut json = JsonField::new(saved.whole(capture)?, preview::Clipped::new());
        let page = json.page(&query.field, &query, terminal, cancellation)?;
        return Ok(Shown::Page(page));
    }
    let target = match &capture.bytes {
        crate::session::CaptureBytes::Target(file) if reaching == Reaching::Everything => {
            query.validate_lines()?;
            return Ok(Shown::File(file.clone(), query));
        }
        crate::session::CaptureBytes::Target(file) => Some(file),
        _ => None,
    };
    let source = saved.bytes(capture)?;
    query.validate_lines()?;
    let held = source.page_extent()?;
    let reaches = reaching != Reaching::Nothing;
    if let Some(file) = target
        && held.bytes < file.file.extent.bytes
        && (terminal || reaches)
    {
        // Search the whole file when reachable. A viewer can continue from the
        // session's prefix into it by byte without reading that prefix again.
        let whole = file.file.extent;
        let past = query.byte.is_some_and(|byte| byte >= held.bytes);
        if !(reaches && (past || matches!(reading, stream::Reading::Whole))) {
            let (mut page, byte) = reader::page(source, held, &query, Ending::Held, cancellation)?;
            if !page.lines().is_empty() {
                page.total_lines = Some(whole.lines());
                return Ok(Shown::Part(page, byte));
            }
            if !reaches {
                let (field, bytes) = (query.field.clone(), whole.bytes);
                return Ok(Shown::Unheld { field, bytes });
            }
        }
        return Ok(Shown::File(file.clone(), query));
    }
    let ending = if terminal {
        Ending::Finished
    } else {
        Ending::Live
    };
    let (page, _) = reader::page(source, held, &query, ending, cancellation)?;
    Ok(Shown::Page(OutputPreview::Lines(page)))
}

/// Whether a presented `result` holds a value, `null` included, at `field`.
fn shows(result: Option<&Value>, field: &FieldPointer) -> bool {
    let Some(at) = saved::within_result(field) else {
        return false;
    };
    result.is_some_and(|value| value.pointer(at).is_some())
}

#[cfg(test)]
pub(in crate::job) mod tests {
    use super::*;
    use crate::job::{AgentId, CancellationToken, JobOutcome, tests::runtime};
    use crate::{
        remote::tests::ServingConnector, target::TargetRouter, tests::TestRuntime,
        tool::policy::AllowAll,
    };
    use skyhook_tools::target::ExecutionLocation;
    use skyhook_worker::op::{Extent, SpilledStream};
    use std::{assert_matches, sync::Arc};

    pub(crate) use super::captures::tests::StoredCapture;

    impl JobManager {
        async fn show(
            &self,
            args: OutputArgs,
            fit: Fit,
            reach: &dyn Reach,
        ) -> Result<Value, ToolError> {
            self.present_output_with(
                args,
                Default::default(),
                &CapabilitySet::default(),
                OutputOptions::Model {
                    reader: None,
                    fit,
                    reach: Some(reach),
                },
            )
            .await
            .map(|output| output.view.into_value())
        }

        /// Both connected readers should give the same page (or refusal) as a
        /// session reading the snapshot itself.
        async fn compare(
            &self,
            args: OutputArgs,
            local: &TargetFiles,
            remote: [&dyn Reach; 2],
        ) -> Result<Value, ToolError> {
            let expected = self.show(args.clone(), Fit::Preview, local).await;
            for reach in remote {
                let actual = self.show(args.clone(), Fit::Preview, reach).await;
                assert_eq!(
                    actual.as_ref().map_err(ToolError::facts),
                    expected.as_ref().map_err(ToolError::facts),
                );
            }
            expected
        }

        pub(crate) async fn present_output(
            &self,
            args: OutputArgs,
            capabilities: &CapabilitySet,
        ) -> Result<Value, ToolError> {
            let presented = self.present_output_with(
                args,
                crate::job::CancellationToken::new(),
                capabilities,
                OutputOptions::Model {
                    reader: None,
                    fit: Fit::Preview,
                    reach: None,
                },
            );
            let presented = presented.await?;
            self.acknowledge(presented.acknowledges).await?;
            Ok(presented.into_job_view().into_value())
        }

        pub(crate) async fn inspect_output(
            &self,
            args: OutputArgs,
            cancellation: crate::job::CancellationToken,
            capabilities: &CapabilitySet,
        ) -> Result<Value, ToolError> {
            self.present_output_with(
                args,
                cancellation,
                capabilities,
                OutputOptions::Viewer(None),
            )
            .await
            .map(|presented| presented.into_job_view().into_value())
        }
    }

    /// A running job of `manager` that saves its output under `schema`, finished
    /// with `outcome` when one is given.
    pub(super) async fn fixture_with(
        manager: &JobManager,
        agent: &AgentId,
        schema: Option<Value>,
        outcome: Option<JobOutcome>,
    ) -> JobId {
        let mut spec = crate::tests::job_spec("fixture");
        spec.output_schema = schema.map(std::sync::Arc::new);
        let id = manager.test_running(agent, spec).await.into_test_id();
        if let Some(outcome) = outcome {
            manager.finish(id, outcome).await.unwrap();
        }
        id
    }

    /// A runtime's running fixture job, finished with `value` when one is given.
    pub(super) async fn fixture(value: Option<Value>) -> (tempfile::TempDir, JobManager, JobId) {
        let (root, manager, agent) = runtime().await;
        let completed = |value| JobOutcome::Completed(crate::tool::ToolOutput::new(value).into());
        let id = fixture_with(&manager, &agent, None, value.map(completed)).await;
        (root, manager, id)
    }

    /// A read presents the run its envelope shows, however the job has run since.
    #[tokio::test]
    async fn a_read_presents_the_run_its_envelope_shows() {
        let (_root, manager, agent) = runtime().await;
        let id = manager
            .test_resumable(agent, "rerun", json!("second"))
            .await;
        manager.test_finish(id, json!("first")).await;
        let first = manager.snapshot(id).await.unwrap();
        manager.send(id, json!("again")).await.unwrap();
        let second = crate::tests::bounded(manager.wait(id, true)).await;
        assert_eq!(second.unwrap().output, Some(json!("second")));
        let viewer = DiagnosticViewer::Host(skyhook_tools::diagnostic::TargetView::Named);
        let reply = manager.response(&first, viewer).await.unwrap();
        assert_eq!(reply["result"], "first");
        let shown = manager.saved_result(&first, None).await.unwrap();
        assert_eq!(shown.map(|output| output.value), Some(json!("first")));
    }

    fn field_args(id: JobId, field: &str) -> OutputArgs {
        let mut args = OutputArgs::new(id);
        args.field = Some(field.parse().unwrap());
        args
    }

    fn local(runtime: &TestRuntime) -> TargetRouter {
        TargetRouter::over(&runtime.jobs, runtime.root.path(), Arc::new(AllowAll))
    }

    fn connected(runtime: &TestRuntime) -> (TargetRouter, Arc<ServingConnector>) {
        let jobs = &runtime.jobs;
        let connector =
            ServingConnector::spilling(runtime.root.path(), jobs.spill().root.as_deref().unwrap());
        (
            TargetRouter::connected(jobs, connector.clone(), Arc::new(AllowAll)),
            connector,
        )
    }

    async fn reached(router: &TargetRouter) -> TargetFiles {
        let root = router
            .root()
            .reached(&Default::default(), crate::remote::Caller::Session)
            .await
            .unwrap();
        TargetFiles::new(root, ExecutionLocation::root(".".into()))
    }

    fn spill(output: &Output, key: impl std::fmt::Display, bytes: &[u8]) -> SpilledStream {
        let (mut file, path) = output.spill_file(key).unwrap();
        file.write_all(bytes).unwrap();
        SpilledStream {
            path,
            extent: Extent::default().after(bytes),
            tail: Vec::new(),
        }
    }

    fn append(path: &std::path::Path, bytes: &[u8]) {
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(bytes).unwrap();
    }

    async fn snapshot(runtime: &TestRuntime, key: &str, head: &str, text: &str) -> JobId {
        let jobs = &runtime.jobs;
        let job = fixture_with(jobs, &runtime.agent, None, None).await;
        let output = jobs.test_output(job).await;
        let field = FieldPointer::result().property(key);
        let (kind, result) = match key {
            "content" => (CaptureKind::Text, json!({"kind":"file"})),
            _ => (CaptureKind::Json, json!({})),
        };
        let mut capture = StoredCapture::reserve(&output, &field, kind).unwrap();
        capture.append(head.as_bytes()).unwrap();
        let mut receipt = capture.finish().unwrap();
        receipt.file = Some(spill(&output, receipt.capture, text.as_bytes()));
        let result = crate::tool::ToolOutput::new(result).with_captures(vec![receipt]);
        jobs.test_complete(job, result).await;
        job
    }

    /// Target snapshots save only a placeholder and at most the first bytes of
    /// the text. A selection can still show the normal preview, read a whole
    /// result or page into the field without the original workspace files.
    #[tokio::test]
    async fn root_snapshots_are_read_when_selected() {
        use skyhook_tools::diagnostic::Cause;

        struct Refused(Cause);

        impl Reach for Refused {
            fn reach<'a>(
                &'a self,
                _: &'a ExecutionLocation,
                _: crate::session::TargetFile,
            ) -> futures_util::future::BoxFuture<'a, Result<HeldFile, ToolError>> {
                Box::pin(std::future::ready(Err(ToolError::cause(self.0.clone()))))
            }
        }

        let runtime = TestRuntime::new().await;
        let jobs = &runtime.jobs;
        let router = local(&runtime);
        let connector =
            ServingConnector::spilling(runtime.root.path(), &runtime.root.path().join("new"));
        connector.fail(true);
        let reconnecting = TargetRouter::connected(jobs, connector.clone(), Arc::new(AllowAll));
        let content = async |text: &str, held: usize| {
            snapshot(&runtime, "content", &text[..held], text).await
        };
        let inspect = async |router: &TargetRouter, args| {
            jobs.inspect_output_with_captures(
                args,
                Default::default(),
                &Default::default(),
                Some(&router.viewer_reach()),
            )
            .await
        };
        let view = async |args| inspect(&router, args).await.unwrap().view.into_value();
        let target = reached(&router).await;
        let show = async |args| jobs.show(args, Fit::Preview, &target).await;
        for (text, held, shown) in [
            ("x\n".repeat(1000), 512, 2 * preview::TEXT_LINES),
            (
                "x".repeat(20 * 1024),
                preview::TEXT_BYTES + 1,
                preview::TEXT_BYTES,
            ),
        ] {
            let job = content(&text, held).await;
            let local = inspect(&reconnecting, OutputArgs::new(job)).await.unwrap();
            assert_eq!(local.view.into_value()["result"]["content"], text[..shown]);
            let page = show(field_args(job, "/result")).await.unwrap();
            let preview = &page["presentation"]["preview"];
            assert_eq!(preview["members"]["content"], text);
            assert!(preview["truncated"].is_null());
        }
        assert_eq!(connector.connects(), 0);

        let text = "0123456789abcdef".repeat(300);
        let read = content(&text, 512).await;
        let shown = view(OutputArgs::new(read)).await;
        assert_eq!(shown["result"]["content"], text);
        let head = inspect(&reconnecting, field_args(read, "/result/content"))
            .await
            .unwrap();
        let page = head.view.into_value();
        assert_eq!(
            page["presentation"]["preview"]["lines"],
            json!([&text[..512]])
        );
        let mut rest = field_args(read, "/result/content");
        rest.offset = Some(512);
        rest.byte = head.next_byte;
        assert!(inspect(&reconnecting, rest.clone()).await.is_err());
        assert_eq!(
            view(rest).await["presentation"]["preview"]["lines"],
            json!([&text[512..]])
        );
        let local = inspect(&reconnecting, OutputArgs::new(read)).await.unwrap();
        assert_eq!(local.files[0].bytes, text.len() as u64);
        assert_eq!(local.view.into_value()["result"]["content"], text[..512]);
        std::fs::remove_file(local.files[0].path.as_str()).unwrap();
        let shown = show(OutputArgs::new(read)).await.unwrap();
        assert_eq!(shown["result"]["content"], text[..512]);
        assert!(show(field_args(read, "/result")).await.is_err());

        let large = "x".repeat(100_000);
        let read = content(&large, 512).await;
        let shown = view(OutputArgs::new(read)).await;
        let cut = &shown["presentation"]["truncated"][0];
        assert_eq!(cut["next_offset"], preview::TEXT_BYTES);
        let mut middle = field_args(read, "/result/content");
        middle.offset = Some(10_000);
        let page = inspect(&router, middle).await.unwrap();
        let shown = page.view.into_value();
        let preview = &shown["presentation"]["preview"];
        let next = 10_000 + CONTENT_BYTES - 3; // JSON quotes and separator
        assert_eq!(preview["lines"], json!([&large[10_000..next]]));
        assert_eq!(preview["next_offset"], next);
        assert_eq!(page.next_byte, Some(next as u64));
        let path = page.files[0].path.native();
        append(path, b"appended");
        let mut last = field_args(read, "/result/content");
        last.offset = Some(large.len() - 3);
        last.byte = Some((large.len() - 3) as u64);
        let page = view(last).await;
        assert_eq!(page["presentation"]["preview"]["lines"], json!(["xxx"]));

        // Even a prefix needs the whole recorded extent to still exist.
        std::fs::write(path, &large[..large.len() - 1]).unwrap();
        let shown = view(OutputArgs::new(read)).await;
        assert_eq!(shown["result"]["content"], large[..512]);
        assert!(show(field_args(read, "/result/content")).await.is_err());

        let (remote, connected) = connected(&runtime);
        let session = reached(&remote).await;
        let viewer = remote.viewer_reach();
        let text = format!(
            "{}before\r\né{}needle\r\nafter\n",
            "miss\n".repeat(200),
            "\"".repeat(CONTENT_BYTES)
        );
        let log = content(&text, 512).await;
        let path = inspect(&router, OutputArgs::new(log)).await.unwrap().files[0]
            .path
            .clone();
        append(path.native(), b"appended\n");
        let mut args = field_args(log, "/result/content");
        args.pattern = Some("needle".into());
        args.context = Some(1);
        args.start = Some(202);
        args.offset = Some(2);
        args.byte = Some(1); // Searches resume by line, never by a viewer's byte.
        let page = async |args| jobs.compare(args, &target, [&viewer, &session]).await;
        let first = page(args.clone()).await.unwrap();
        let first = &first["presentation"]["preview"];
        let shown = first["lines"][0]["text"].as_str().unwrap();
        assert!(shown.starts_with('"'));
        assert_eq!(first["lines"][0]["line"], 202);
        assert_eq!(first["next_start"], 202);
        assert_eq!(first["next_offset"], 2 + shown.len());
        let mut rest = args.clone();
        rest.offset = Some(2 + shown.len());
        page(rest).await.unwrap();
        let mut trailing = args.clone();
        trailing.start = Some(203);
        trailing.offset = None;
        let last = page(trailing.clone()).await.unwrap();
        let last = &last["presentation"]["preview"];
        assert_eq!(last["lines"], json!([{"line":203,"text":"after"}]));
        assert!(last["next_start"].is_null());
        trailing.pattern = Some("appended".into());
        let none = page(trailing).await.unwrap();
        assert_eq!(none["presentation"]["preview"]["lines"], json!([]));
        assert_eq!(none["presentation"]["preview"]["total_lines"], 203);
        args.offset = Some(1);
        assert_matches!(
            page(args).await.unwrap_err().facts().cause,
            Cause::InvalidArguments(_)
        );
        assert_eq!(connected.served(), ["SpillLines"; 10]);
        remote.shutdown().await;

        let paths = json!(["first", "last"]);
        let glob = snapshot(&runtime, "paths", "[]", &paths.to_string()).await;
        assert_eq!(view(OutputArgs::new(glob)).await["result"]["paths"], paths);
        let page = view(field_args(glob, "/result/paths")).await;
        assert_eq!(page["presentation"]["preview"]["elements"], paths);
        let matches = json!({"one": ["a", "b"], "two": ["c"]});
        let search = snapshot(&runtime, "matches", "{}", &matches.to_string()).await;
        let page = view(field_args(search, "/result/matches")).await;
        assert_eq!(page["presentation"]["preview"]["members"], matches);
        let page = view(field_args(search, "/result/matches/one")).await;
        assert_eq!(page["presentation"]["preview"]["elements"], matches["one"]);
        let mut query = OutputArgs::new(search);
        query.query = Some("$.matches.one[1]".into());
        let found = view(query).await;
        assert_eq!(found["presentation"]["preview"]["matches"][0]["value"], "b");
        let envelope = jobs.snapshot(search).await.unwrap();
        let whole = jobs
            .saved_result(&envelope, Some(&router.viewer_reach()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(whole.value["matches"], matches);
        let local = inspect(&reconnecting, OutputArgs::new(glob)).await.unwrap();
        assert!(local.files[0].unreadable.is_some());
        let offline = local.view.into_value();
        assert!(offline.get("result").is_none(), "{offline}");
        let capture = &offline["presentation"]["captures"][0];
        assert_eq!(capture["complete"], false);
        assert_eq!(capture["output"]["error"], "Snapshot unavailable");
        for cause in [Cause::Denied("policy".into()), Cause::Cancelled] {
            let error = jobs
                .show(OutputArgs::new(glob), Fit::Preview, &Refused(cause.clone()))
                .await
                .unwrap_err();
            assert_eq!(error.facts().cause, cause);
        }
        let file = &local.files[0];
        std::fs::remove_file(file.path.as_str()).unwrap();
        let missing = view(OutputArgs::new(glob)).await;
        assert!(missing.get("result").is_none());
        assert!(missing["presentation"].get("notice").is_none());
        assert_eq!(
            missing["presentation"]["captures"][0]["output"]["error"],
            "Snapshot missing or unreadable"
        );
        let shown = show(OutputArgs::new(glob)).await.unwrap();
        assert_eq!(shown["result"]["paths"], json!([]));
        assert_eq!(
            shown["presentation"]["captures"],
            incomplete("/result/paths")
        );
        assert!(
            jobs.show(OutputArgs::new(glob), Fit::Whole, &target)
                .await
                .is_err()
        );
        let error = inspect(&router, field_args(glob, "/result/paths"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no longer available"));
        // Reconnect with a different spill directory. The viewer only has the
        // offline head, but the model can resume at the recorded path.
        let text = format!("{}\r\nend", "x".repeat(511));
        let job = content(&text, 511).await;
        let args = OutputArgs::new(job);
        let head = inspect(&reconnecting, args.clone())
            .await
            .unwrap()
            .view
            .into_value();
        let cut = &head["presentation"]["truncated"][0];
        let mut next = field_args(job, "/result/content");
        next.start = Some(cut["next_start"].as_u64().unwrap() as usize);
        next.offset = Some(cut["next_offset"].as_u64().unwrap() as usize);
        connector.fail(false);
        let model = reached(&reconnecting).await;
        let whole = jobs.show(args, Fit::Whole, &model).await.unwrap();
        assert_eq!(whole["result"]["content"], text);
        assert!(inspect(&reconnecting, next.clone()).await.is_err());
        let page = jobs.show(next, Fit::Preview, &model).await.unwrap();
        assert_eq!(page["presentation"]["preview"]["lines"], json!(["", "end"]));
        for router in [router, reconnecting] {
            router.shutdown().await;
        }
    }

    /// A recorded glob or search can be previewed where it ran. Both a viewer
    /// and a model see the same result, shape and cuts as a host reading it all.
    #[tokio::test]
    async fn delegated_json_previews_and_pages_match_the_session_on_the_root() {
        use crate::job::recording::tests::{listings, script};
        use skyhook_display::session::Page;

        let runtime = TestRuntime::new().await;
        let (jobs, agent) = (&runtime.jobs, &runtime.agent);
        let location = ExecutionLocation::root(".".into());
        let parent = script(jobs, agent, &location).await.into_test_id();
        let output = jobs.test_output(parent).await;
        let file = |key: &str, value: Value| {
            let saved = spill(&output, key, &serde_json::to_vec(&value).unwrap());
            // A later append is not part of the saved value.
            append(saved.path.native(), b"!");
            saved
        };
        // Both collections exceed the sample and page limits. Member 42 is
        // beyond the first page, with more than a full page still to read.
        let paths = file("paths", json!(vec!["a/long/path/".repeat(12); 256]));
        let matches = (0..104)
            .map(|i| (format!("src/{i}~"), json!(vec!["é".repeat(160); i % 5 + 1])))
            .collect();
        let matches = file("matches", Value::Object(matches));
        let path = matches.path.clone();
        let size = matches.extent.bytes as usize;
        jobs.record_script_calls(
            agent.clone(),
            parent,
            location,
            listings(paths, matches).into(),
        )
        .await
        .unwrap();
        let children = jobs.children(parent, Page::First, 2).await.unwrap();
        let [glob, search] = children.as_slice() else {
            panic!()
        };
        let here = local(&runtime);
        let (remote, connector) = connected(&runtime);
        let host = reached(&here).await;
        let connected = reached(&remote).await;
        let viewer = remote.viewer_reach();
        let check = async |args| {
            let result = jobs.compare(args, &host, [&viewer, &connected]).await;
            assert_eq!(connector.served(), ["Sample", "Sample"]);
            result
        };
        let paths = field_args(glob.id, "/result/paths");
        let matches = field_args(search.id, "/result/matches");
        let inside = field_args(search.id, "/result/matches/src~10~0");
        let mut scalar = field_args(search.id, "/result/matches/src~10~0/0");
        scalar.pattern = Some("é".into());
        scalar.offset = Some(2);
        let mut pattern = paths.clone();
        pattern.pattern = Some("absent".into());
        let mut query = field_args(glob.id, "/result");
        query.query = Some("$.paths[0,0,1]".into());
        query.limit = Some(PageLimit::new::<1>());
        let mut continued = matches.clone();
        continued.start = Some(42);
        continued.unit = Some(PageUnit::Members);
        for args in [
            OutputArgs::new(glob.id),
            OutputArgs::new(search.id),
            paths,
            matches.clone(),
            inside,
            scalar.clone(),
            pattern,
            query,
            continued,
            field_args(search.id, "/result"),
            field_args(search.id, ""),
        ] {
            let automatic = args.field.is_none();
            let shown = check(args).await.unwrap();
            if automatic {
                assert!(shown["presentation"]["shape"].is_object());
                assert!(shown["presentation"]["truncated"].is_array());
            }
        }
        scalar.offset = Some(1);
        let mut invalid = matches.clone();
        invalid.start = Some(2);
        for args in [
            invalid,
            scalar,
            field_args(search.id, "/result/matches/missing"),
        ] {
            check(args).await.unwrap_err();
        }
        let args = OutputArgs::new(search.id);
        std::fs::write(path.native(), vec![b'!'; size]).unwrap();
        check(args.clone()).await.unwrap_err();
        std::fs::write(path.native(), b"{}").unwrap();
        let error = jobs.show(matches, Fit::Preview, &viewer).await.unwrap_err();
        assert!(error.to_string().contains("no longer available"));
        for (reach, message) in [
            (None, "Snapshot unavailable"),
            (
                Some(&viewer as &dyn Reach),
                "Snapshot missing or unreadable",
            ),
        ] {
            let output = jobs
                .inspect_output_with_captures(
                    args.clone(),
                    Default::default(),
                    &Default::default(),
                    reach,
                )
                .await
                .unwrap();
            let shown = output.view.into_value();
            assert_eq!(
                shown["result"],
                json!({"skipped":[{"path":"binary","reason":"binary"}]})
            );
            let capture = &shown["presentation"]["captures"][0];
            assert_eq!(capture["field"], "/result/matches");
            assert_eq!(capture["output"]["error"], message);
        }
        // The viewer never retries an unavailable field for hydration.
        assert_eq!(connector.served(), ["Sample", "Sample"]);
        let shown = jobs.show(args, Fit::Preview, &viewer).await.unwrap();
        assert_eq!(shown["result"]["matches"], json!({}));
        assert_eq!(shown["result"]["skipped"][0]["path"], "binary");
        assert_eq!(
            shown["presentation"]["captures"],
            incomplete("/result/matches")
        );
        here.shutdown().await;
        remote.shutdown().await;
    }

    async fn host(manager: &JobManager, args: OutputArgs) -> Value {
        manager
            .inspect_output(args, CancellationToken::new(), &Default::default())
            .await
            .unwrap()
    }

    async fn model(manager: &JobManager, args: OutputArgs) -> Value {
        manager
            .present_output(args, &Default::default())
            .await
            .unwrap()
    }

    fn incomplete(field: &str) -> Value {
        json!([{ "field":field, "complete":false }])
    }

    /// Any explicit selector, including an explicitly supplied default, also
    /// suppresses automatic capture hydration.
    #[tokio::test]
    async fn output_product_owns_image_eligibility_and_typed_page() {
        use crate::tool::ToolOutput;
        use skyhook_media::{BlobRef, ImageFormat, ImageRef};
        let (_root, manager, id) = fixture(None).await;
        let blob: BlobRef = manager.store().store_blob(b"image").await.unwrap();
        let images = ["first", "second"]
            .map(|name| ImageRef {
                file: Some(name.into()),
                format: ImageFormat::Png,
                blob,
            })
            .to_vec();
        let output = ToolOutput::new(json!({"text": "first\nsecond"})).with_images(images.clone());
        manager.test_complete(id, output).await;
        manager
            .test_output(id)
            .await
            .test_capture("/result/raw", CaptureKind::Text, b"line");
        let whole = manager
            .present_output_with(
                OutputArgs::new(id),
                Default::default(),
                &Default::default(),
                OutputOptions::Viewer(None),
            )
            .await
            .unwrap();
        let (state, view, attached) = whole.into_parts();
        assert_eq!((state, &attached), (JobState::Completed, &images));
        assert_eq!(
            OutputArgs::new(id).selection(),
            OutputSelection::WholeWithImages
        );
        assert!(view["presentation"]["preview"].is_null());
        for field in ["field", "start", "limit", "pattern", "context", "offset"] {
            let mut args = OutputArgs::new(id);
            // Text selectors page the text field.
            let text = Some("/result/text".parse().unwrap());
            match field {
                "field" => args.field = text,
                "start" => (args.field, args.start) = (text, Some(1)),
                "limit" => args.limit = Some(DEFAULT_LIMIT),
                "pattern" => (args.field, args.pattern) = (text, Some(String::new())),
                "context" => args.context = Some(0),
                "offset" => (args.field, args.offset) = (text, Some(0)),
                _ => unreachable!(),
            }
            let selection = args.selection();
            let (_, view, attached) = manager
                .inspect_output_with_captures(
                    args,
                    CancellationToken::new(),
                    &Default::default(),
                    None,
                )
                .await
                .unwrap()
                .into_parts();
            assert!(attached.is_empty(), "explicit {field} attached images");
            // `context` without a pattern selects nothing: the whole result, without images.
            let whole = field == "context";
            let expected = if whole {
                OutputSelection::Whole
            } else {
                OutputSelection::Explicit
            };
            assert_eq!(selection, expected);
            assert_eq!(
                view["presentation"]["preview"].is_object(),
                !whole,
                "{field}"
            );
            let captures = view["presentation"]["captures"].as_array().unwrap();
            assert_eq!(captures.len(), 1);
            assert!(captures[0]["output"].is_null());
        }
        assert_eq!(manager.snapshot(id).await.unwrap().images, images);
    }

    #[tokio::test]
    async fn presentation_preserves_nulls_defaults_and_saved_result_presence() {
        let (_root, manager, agent) = runtime().await;
        let completed = |value| JobOutcome::Completed(crate::tool::ToolOutput::new(value).into());
        for raw in [
            Value::Null,
            json!({
                "error": null,
                "nested": {"absent": null, "ok": false},
                "array": [null, {"absent": null, "count": 0}]
            }),
        ] {
            let id = fixture_with(&manager, &agent, None, Some(completed(raw.clone()))).await;
            for view in [
                model(&manager, OutputArgs::new(id)).await,
                host(&manager, OutputArgs::new(id)).await,
            ] {
                assert_eq!(view.get("result"), Some(&raw));
                assert_eq!(view.get("presentation"), None);
            }
            assert!(host(&manager, OutputArgs::new(id)).await["meta"].is_object());
            assert_eq!(
                manager.test_output(id).await.test_document().unwrap()["result"],
                raw
            );
        }
        // A null result stays present after a failure too; hydration recovers its
        // availability from the saved presence bit.
        let failed = |output| JobOutcome::Failed {
            diagnostic: ToolError::failed("failure").into_facts().0,
            output,
        };
        for (outcome, available) in [
            (completed(Value::Null), true),
            (
                failed(Some(crate::tool::ToolOutput::new(Value::Null))),
                true,
            ),
            (failed(None), false),
            (ToolError::cancelled().into(), false),
        ] {
            let id = fixture_with(&manager, &agent, None, Some(outcome)).await;
            let view = model(&manager, OutputArgs::new(id)).await;
            assert_eq!(view.get("result"), available.then_some(&Value::Null));
            let envelope = manager.snapshot(id).await.unwrap();
            let result = manager.saved_result(&envelope, None).await.unwrap();
            assert_eq!(result.is_some(), available);
        }
    }

    /// Unfinished captures, whether abandoned by a successful result, a failure,
    /// or cancellation, remain discoverable, readable, and marked incomplete.
    #[tokio::test]
    async fn incomplete_captures_remain_discoverable_and_readable() {
        let (_root, manager, agent) = runtime().await;
        for outcome in ["failed", "cancelled", "unreferenced"] {
            let id = fixture_with(&manager, &agent, None, None).await;
            let field = if outcome == "unreferenced" {
                "/result/abandoned"
            } else {
                "/result/events~1custom/nested~0key"
            };
            let bytes = "{\"partial\":"; // Deliberately unfinished JSON.
            let output = manager.test_output(id).await;
            output.test_capture(field, CaptureKind::Json, bytes.as_bytes());
            for terminal in [false, true] {
                if terminal {
                    let outcome = match outcome {
                        "cancelled" => ToolError::cancelled().into(),
                        "failed" => ToolError::failed("injected failure").into(),
                        _ => JobOutcome::Completed(
                            crate::tool::ToolOutput::new(json!({"abandoned":null})).into(),
                        ),
                    };
                    manager.finish(id, outcome).await.unwrap();
                }
                let view = host(&manager, OutputArgs::new(id)).await;
                let page = host(&manager, field_args(id, field)).await;
                assert_eq!(view["presentation"]["captures"], incomplete(field));
                assert_eq!(
                    page["presentation"]["preview"]["lines"],
                    json!([bytes]),
                    "{outcome}"
                );
                if outcome != "failed" && terminal {
                    assert_eq!(
                        view["presentation"]["notice"],
                        skyhook_display::job::Notice::OutputIncomplete.as_str()
                    );
                    assert_eq!(
                        page["presentation"]["notice"],
                        skyhook_display::job::Notice::OutputIncomplete.as_str()
                    );
                }
                if outcome != "unreferenced" || !terminal {
                    assert!(view["result"].is_null(), "{outcome}");
                }
            }
            assert_eq!(output.test_bytes(field).unwrap(), bytes.as_bytes());
        }
    }

    #[tokio::test]
    async fn capture_completeness_is_internal_and_only_partial_finished_jobs_have_a_notice() {
        let (_root, manager, agent) = runtime().await;
        for complete in [true, false] {
            let job = fixture_with(&manager, &agent, None, None).await;
            let mut output = crate::tool::ToolOutput::new(json!({"stdout":"line\n".repeat(120)}));
            if !complete {
                output.streams = skyhook_tools::output::StreamEnd::Cut;
            }
            manager.test_complete(job, output).await;
            for field in [None, Some("/result/stdout"), Some("")] {
                let mut query = OutputArgs::new(job);
                query.field = field.map(|field| field.parse().unwrap());
                let view = model(&manager, query.clone()).await;
                // A script's whole read says so as the model's preview does.
                let whole = host(&manager, query).await;
                for view in [view, whole] {
                    if complete {
                        assert!(view["presentation"]["notice"].is_null());
                    } else {
                        assert_eq!(
                            view["presentation"]["notice"],
                            skyhook_display::job::Notice::OutputIncomplete.as_str()
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn unicode_continuations_fit_the_complete_job_envelope() {
        // Exhaustive reconstruction and replay live in reader tests. Here retain
        // the integration boundary: correct offsets and the entire view budget.
        let expected = format!("{}\nlast", "🦀\"\\".repeat(CONTENT_BYTES));
        let (_root, manager, id) = fixture(Some(json!({"content":expected}))).await;
        let mut args = field_args(id, "/result/content");
        for _ in 0..2 {
            let offset = args.offset.unwrap_or(0);
            let view = model(&manager, args.clone()).await;
            assert!(serde_json::to_vec(&view).unwrap().len() <= PAGE_BYTES);
            let page = &view["presentation"]["preview"];
            assert_eq!(page["next_start"], 1);
            let next = page["next_offset"].as_u64().unwrap() as usize;
            assert!(next > offset);
            assert_eq!(page["lines"], json!([&expected[offset..next]]));
            args.start = Some(1);
            args.offset = Some(next);
        }
    }

    /// Selectors follow the selected field's unit, queries apply to JSON, and a
    /// field inside a stored container is streamed to rather than loaded with it.
    #[tokio::test]
    async fn selectors_follow_the_field_unit_and_reach_into_stored_json() {
        let items: Vec<_> = (0..400)
            .map(|id| json!({"id": id, "name": format!("pod-{id}")}))
            .collect();
        let (_root, manager, id) = fixture(Some(json!({"items": items, "log": "a\nb"}))).await;
        // The whole result is one stored JSON container.
        assert_eq!(
            manager.test_output(id).await.test_fields(),
            [FieldPointer::result()]
        );
        let page = |field: &str, view: Value| {
            assert!(view["presentation"]["preview"]["field"] == field, "{view}");
            view["presentation"]["preview"].clone()
        };
        let name = "/result/items/250/name";
        let preview = page(name, host(&manager, field_args(id, name)).await);
        assert_eq!(preview["lines"], json!(["pod-250"]));
        let item = "/result/items/250";
        let preview = page(item, host(&manager, field_args(id, item)).await);
        assert_eq!(preview["members"], items[250]);
        let mut args = field_args(id, "/result/items");
        args.query = Some("$[?@.id > 397].name".into());
        let preview = page("/result/items", host(&manager, args).await);
        let at: Vec<_> = (preview["matches"].as_array().unwrap().iter())
            .map(|found| found["at"].as_str().unwrap())
            .collect();
        assert_eq!(at, ["/result/items/398/name", "/result/items/399/name"]);
        for (field, query, expected) in [
            ("/result/log", "$", "query applies to a JSON"),
            (
                "/result/items",
                "$[?(@.t =~ /a/)]",
                "$[?search(@.title, '[Ee]ncoder')]",
            ),
        ] {
            let mut args = field_args(id, field);
            args.query = Some(query.into());
            let error = manager
                .inspect_output(args, CancellationToken::new(), &Default::default())
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
        // JSON pages by start in their unit, and restated text defaults select nothing.
        let mut args = field_args(id, "/result/items");
        (args.start, args.unit) = (Some(400), Some(PageUnit::Elements));
        (args.offset, args.context) = (Some(0), Some(0));
        let preview = page("/result/items", host(&manager, args).await);
        assert_eq!(preview["elements"], json!([items[399]]));
        // A pattern keeps the elements whose JSON text matches.
        let mut args = field_args(id, "/result/items");
        args.pattern = Some("pod-39[89]".into());
        let preview = page("/result/items", host(&manager, args).await);
        let at: Vec<_> = (preview["matches"].as_array().unwrap().iter())
            .map(|found| found["at"].as_str().unwrap())
            .collect();
        assert_eq!(at, ["/result/items/398", "/result/items/399"]);
        for (field, offset, expected) in [
            ("/result/items", true, "field is a JSON array"),
            ("/result/items", false, "query selects JSON matches"),
        ] {
            let mut args = field_args(id, field);
            if offset {
                args.offset = Some(2);
            } else {
                (args.query, args.pattern) = (Some("$".into()), Some("pod".into()));
            }
            let error = manager
                .inspect_output(args, CancellationToken::new(), &Default::default())
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    /// A position holds only in the unit of the page it continues: a capture
    /// paged as lines while its job ran is restarted, not skipped into, once
    /// it is JSON.
    #[tokio::test]
    async fn a_line_position_does_not_continue_a_field_that_became_json() {
        let (_root, manager, agent) = runtime().await;
        let schema = json!({"type":"object","properties":{
            "stdout":{"type":"string","contentMediaType":"application/json"}
        }});
        let id = fixture_with(&manager, &agent, Some(schema), None).await;
        let stdout: FieldPointer = "/result/stdout".parse().unwrap();
        let output = manager.test_output(id).await;
        let mut capture = StoredCapture::reserve(&output, &stdout, CaptureKind::Text).unwrap();
        capture.append(b"[\n").unwrap();
        let view = host(&manager, field_args(id, "/result/stdout")).await;
        let preview = &view["presentation"]["preview"];
        assert_eq!(
            (&preview["lines"], &preview["next_start"]),
            (&json!(["["]), &json!(2))
        );
        capture.append(b"1, 2]").unwrap();
        let receipt = capture.finish().unwrap();
        let completed = crate::tool::ToolOutput::new(json!({})).with_captures(vec![receipt]);
        manager.test_complete(id, completed).await;
        for unit in [Some(PageUnit::Lines), None] {
            let mut args = field_args(id, "/result/stdout");
            (args.start, args.unit) = (Some(2), unit);
            let error = manager
                .inspect_output(args, CancellationToken::new(), &Default::default())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("from start 1"), "{error}");
        }
        let view = host(&manager, field_args(id, "/result/stdout")).await;
        assert_eq!(view["presentation"]["preview"]["elements"], json!([1, 2]));
    }

    #[tokio::test]
    async fn json_selectors_wait_for_the_saved_result() {
        let (_root, manager, id) = fixture(None).await;
        let mut args = field_args(id, "/result");
        args.query = Some("$".into());
        let error = manager
            .inspect_output(args, CancellationToken::new(), &Default::default())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("when the job finishes"),
            "{error}"
        );
    }

    /// A stored string is read only as far as a page can show it, which is more
    /// than a preview's text field keeps.
    #[tokio::test]
    async fn pages_show_stored_strings_within_the_page_budget() {
        let result = json!({"log": "x".repeat(20_000), "code": 1});
        let (_root, manager, id) = fixture(Some(json!(result))).await;
        let view = host(&manager, field_args(id, "/result")).await;
        let preview = &view["presentation"]["preview"];
        assert_eq!(preview["members"], result);
        assert!(preview["truncated"].is_null());
    }

    #[tokio::test]
    async fn search_reaches_beyond_preview_and_merges_context_across_pages() {
        let text: String = (1..=500)
            .map(|n| {
                format!(
                    "{} {n}\n",
                    if n == 450 || n == 452 { "ERROR" } else { "ok" }
                )
            })
            .collect();
        let (_root, manager, id) = fixture(Some(json!({"stdout":text}))).await;
        let (mut start, mut offset, mut found) = (None, None, Vec::new());
        loop {
            let mut args = field_args(id, "/result/stdout");
            (args.start, args.offset) = (start, offset);
            (args.pattern, args.context, args.limit) = (
                Some("(?i)error".into()),
                Some(2),
                Some(PageLimit::new::<2>()),
            );
            let view = model(&manager, args).await;
            let preview = &view["presentation"]["preview"];
            // The page is of the requested field, so it does not repeat it.
            assert_eq!(preview.get("field"), None);
            found.extend(preview["lines"].as_array().unwrap().iter().cloned());
            let Some(next) = preview["next_start"].as_u64() else {
                break;
            };
            start = Some(next as usize);
            offset = preview["next_offset"]
                .as_u64()
                .map(|offset| offset as usize);
        }
        let expected: Vec<_> = (448..=454)
            .zip(text.lines().skip(447))
            .map(|(line, text)| json!({"line": line, "text": text}))
            .collect();
        assert_eq!(found, expected);
    }

    // Automatic capture assembly contracts; capture ownership lives in captures/.

    async fn capture(
        manager: &JobManager,
        id: JobId,
        field: &str,
        kind: CaptureKind,
        bytes: &[u8],
    ) {
        manager
            .test_output(id)
            .await
            .test_capture(field, kind, bytes);
    }

    async fn hydrated(manager: &JobManager, job: JobId) -> (JobState, Value) {
        let args = OutputArgs::new(job);
        let (state, view, _) = manager
            .inspect_output_with_captures(args, CancellationToken::new(), &Default::default(), None)
            .await
            .unwrap()
            .into_parts();
        let schema = &skyhook_display::job::JOB_VIEW_SCHEMAS.view;
        assert!(jsonschema::is_valid(schema, &view), "{view}");
        (state, view)
    }

    #[tokio::test]
    async fn automatic_hydration_reads_live_and_terminal_captures_in_descriptor_order() {
        let (_root, manager, job) = fixture(None).await;
        // More than the concurrency bound, with raw/incomplete JSON and escaped pointers.
        let fields: Vec<_> = (0..7)
            .map(|i| format!("/result/events~1custom/{i}~0key"))
            .collect();
        for terminal in [false, true] {
            let bytes: &[u8] = if terminal {
                b"{\"partial\":\n42"
            } else {
                b"{\"partial\":"
            };
            for field in &fields {
                capture(&manager, job, field, CaptureKind::Json, bytes).await;
            }
            if terminal {
                manager.test_finish(job, json!({"status":"done"})).await;
            }
            let (state, view) = hydrated(&manager, job).await;
            assert_eq!(state.is_terminal(), terminal);
            let captures = view["presentation"]["captures"].as_array().unwrap();
            assert_eq!(captures.len(), fields.len());
            for (capture, field) in captures.iter().zip(&fields) {
                assert_eq!(
                    (&capture["field"], &capture["complete"]),
                    (&json!(field), &json!(false))
                );
                let preview = &capture["output"]["presentation"]["preview"];
                assert_eq!(
                    (&preview["field"], &preview["lines"][0]),
                    (&json!(field), &json!("{\"partial\":"))
                );
                assert_eq!(
                    preview["lines"].as_array().unwrap().len(),
                    if terminal { 2 } else { 1 }
                );
            }
        }
    }

    #[tokio::test]
    async fn automatic_hydration_distinguishes_absent_from_present_and_null() {
        let (_root, manager, job) = fixture(None).await;
        for field in ["/result/absent", "/result/null", "/result/present"] {
            capture(&manager, job, field, CaptureKind::Text, b"raw capture").await;
        }
        manager
            .test_finish(job, json!({"null":null,"present":"structured value"}))
            .await;
        let (_, view) = hydrated(&manager, job).await;
        assert_eq!(view["result"]["present"], "structured value");
        // An explicit null remains present without turning into permission to
        // hydrate an abandoned capture at the same pointer.
        assert!(view.pointer("/result/null").unwrap().is_null());
        for capture in view["presentation"]["captures"].as_array().unwrap() {
            assert_eq!(
                !capture["output"].is_null(),
                capture["field"] == "/result/absent"
            );
        }
    }

    #[tokio::test]
    async fn running_inspection_shows_recent_streams_without_fabricating_a_result() {
        let (_root, manager, job) = fixture(None).await;
        let read = || model(&manager, OutputArgs::new(job));
        let waiting = read().await;
        assert_eq!(waiting["state"], "running");
        assert!(waiting.get("presentation").is_none());

        let output = manager.test_output(job).await;
        let stream = |field: &str| {
            StoredCapture::reserve(&output, &field.parse().unwrap(), CaptureKind::Text).unwrap()
        };
        let mut stdout = stream("/result/stdout");
        let mut stderr = stream("/result/stderr");
        let text: String = (1..=25).map(|i| format!("line {i}\n")).collect();
        stdout.append(text.as_bytes()).unwrap();
        let view = read().await;
        assert!(view.get("result").is_none());
        assert!(view["presentation"].get("preview").is_none());
        let captures = &view["presentation"]["captures"];
        assert_eq!(
            captures[0],
            json!({"field":"/result/stderr", "complete":false})
        );
        let page = &captures[1]["output"]["presentation"]["preview"];
        let last: Vec<_> = (6..=25).map(|line| format!("line {line}")).collect();
        assert_eq!(page["field"], "/result/stdout");
        assert_eq!(page["lines"], json!(last));
        assert_eq!(page["next_start"], 26);

        stderr.append(b"warning").unwrap();
        stdout.append(b"line 26\n").unwrap();
        let view = read().await;
        let captures = &view["presentation"]["captures"];
        let page = &captures[0]["output"]["presentation"]["preview"];
        assert_eq!(page["field"], "/result/stderr");
        assert_eq!(page["lines"], json!(["warning"]));
        assert_eq!(page["next_start"], 1);
        assert_eq!(page["next_offset"], 7);
        let page = &captures[1]["output"]["presentation"]["preview"];
        assert_eq!(page["lines"][19], "line 26");
        assert!(jsonschema::is_valid(
            &skyhook_display::job::JOB_VIEW_SCHEMAS.view,
            &view
        ));

        let explicit = model(&manager, field_args(job, page["field"].as_str().unwrap())).await;
        assert_eq!(explicit["presentation"]["preview"]["lines"][0], "line 1");
        assert!(
            explicit["presentation"]["captures"][0]
                .get("output")
                .is_none()
        );
    }

    #[tokio::test]
    async fn automatic_hydration_follows_a_live_captures_last_page() {
        let (_root, manager, job) = fixture(None).await;
        capture(
            &manager,
            job,
            "/result/log",
            CaptureKind::Text,
            (1..=150)
                .map(|line| format!("line {line}\n"))
                .collect::<String>()
                .as_bytes(),
        )
        .await;
        let (_, view) = hydrated(&manager, job).await;
        // The live whole-result page is empty but retains its polling position;
        // the capture has an independent source-page continuation.
        assert_eq!(
            view["presentation"]["preview"],
            json!({"field": "/result", "lines": [], "next_start": 1})
        );
        let preview = &view["presentation"]["captures"][0]["output"]["presentation"]["preview"];
        assert_eq!(preview["field"], "/result/log");
        let last: Vec<_> = (131..=150).map(|line| format!("line {line}")).collect();
        assert_eq!(preview["lines"], json!(last));
        assert_eq!(preview["next_start"], 151);
        assert_eq!(preview.get("next_offset"), None);
        // Lines over a page's bytes leave fewer of them on the last page.
        let wide = format!("{}\n", "w".repeat(CONTENT_BYTES / 4));
        capture(
            &manager,
            job,
            "/result/wide",
            CaptureKind::Text,
            wide.repeat(10).as_bytes(),
        )
        .await;
        let (_, view) = hydrated(&manager, job).await;
        let preview = &view["presentation"]["captures"][1]["output"]["presentation"]["preview"];
        assert_eq!(preview["lines"].as_array().unwrap().len(), 3);
        assert_eq!(preview["next_start"], 11);
        // The last page is measured as pages are, in JSON-encoded line content.
        let quoted = format!("{}\n", "\"".repeat(CONTENT_BYTES / 8));
        capture(
            &manager,
            job,
            "/result/quoted",
            CaptureKind::Text,
            quoted.repeat(10).as_bytes(),
        )
        .await;
        let (_, view) = hydrated(&manager, job).await;
        let preview = &view["presentation"]["captures"][1]["output"]["presentation"]["preview"];
        assert_eq!(preview["field"], "/result/quoted");
        assert_eq!(preview["lines"].as_array().unwrap().len(), 3);
        assert_eq!(preview["next_start"], 11);

        // A model's streams share one page, even when escaping doubles their size.
        let view = model(&manager, OutputArgs::new(job)).await;
        assert!(serde_json::to_vec(&view).unwrap().len() <= PAGE_BYTES);
        for capture in view["presentation"]["captures"].as_array().unwrap() {
            let page = &capture["output"]["presentation"]["preview"];
            assert!(!page["lines"].as_array().unwrap().is_empty());
            assert_eq!(page["field"], capture["field"]);
        }
    }

    #[tokio::test]
    async fn automatic_hydration_embeds_page_errors_but_propagates_initial_errors() {
        let (_root, manager, job) = fixture(None).await;
        // Discovery succeeds, but this page cannot decode its capture.
        capture(&manager, job, "/result/bad", CaptureKind::Text, b"\xffbad").await;
        capture(&manager, job, "/result/good", CaptureKind::Text, b"good").await;
        let (_, view) = hydrated(&manager, job).await;
        let captures = &view["presentation"]["captures"];
        assert!(!captures[0]["output"]["error"].as_str().unwrap().is_empty());
        assert_eq!(
            captures[1]["output"]["presentation"]["preview"]["lines"],
            json!(["good"])
        );
        let mut invalid = OutputArgs::new(job);
        invalid.start = Some(0);
        let result = manager
            .inspect_output_with_captures(
                invalid,
                CancellationToken::new(),
                &Default::default(),
                None,
            )
            .await;
        assert_matches!(
            result,
            Err(error) if matches!(error.diagnostic().cause, skyhook_tools::diagnostic::Cause::InvalidArguments(_)));
        let unknown = OutputArgs::new(JobId::new(job.get() + 100).unwrap());
        assert!(
            manager
                .inspect_output_with_captures(
                    unknown,
                    CancellationToken::new(),
                    &Default::default(),
                    None,
                )
                .await
                .is_err()
        );
    }
}
