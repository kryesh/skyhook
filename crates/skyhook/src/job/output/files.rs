//! Reading fields spilled on a job's target. The session holds only their first
//! bytes. A call reaches the target for the rest after releasing its session
//! reader, so a slow target never holds up other reads. A file that cannot be
//! reached or read fails its read as saved output that is no longer available.
use super::*;
use crate::mcp::RootUnreachable;
use crate::session::TargetFile;
use crate::tool::target_tools::{ExecutionTarget, FileChunks, read_file, streamed};
use futures_util::{TryStreamExt, future::BoxFuture};
use skyhook_root::SpillAddress;
use skyhook_tools::{
    diagnostic::{Cause, FailureSite},
    target::ExecutionLocation,
};
use skyhook_worker::{fs::spill::SpillName, op};
use std::{io, sync::Arc};

/// How a call reaches the files a job's target holds of its saved output.
pub(crate) trait Reach: Send + Sync {
    /// Which of what the target of a job that ran at `ran` holds of its output it reaches.
    fn reaching(&self, _ran: &ExecutionLocation) -> Reaching {
        Reaching::Everything
    }

    /// `file` of a job that ran at `ran`, to read where it is: on the machine the
    /// route it was kept along still reaches, and no other. Its spills are the
    /// session's own saved output, read back unasked.
    fn reach<'a>(
        &'a self,
        ran: &'a ExecutionLocation,
        file: TargetFile,
    ) -> BoxFuture<'a, Result<HeldFile, ToolError>>;
}

/// The target a call ran on and where there: what its own output keeps in files
/// there, it reads there.
#[derive(Clone)]
pub(crate) struct TargetFiles {
    target: ExecutionTarget,
    location: ExecutionLocation,
}

impl TargetFiles {
    pub(crate) fn new(target: ExecutionTarget, location: ExecutionLocation) -> Self {
        Self { target, location }
    }
}

impl Reach for TargetFiles {
    fn reach<'a>(
        &'a self,
        _: &'a ExecutionLocation,
        TargetFile { file, .. }: TargetFile,
    ) -> BoxFuture<'a, Result<HeldFile, ToolError>> {
        let held = HeldFile::on(self.target.clone(), self.location.clone(), file);
        Box::pin(std::future::ready(Ok(held)))
    }
}

/// Which files of what a job's target holds of its output a reader reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reaching {
    Nothing,
    /// Use the session's first bytes before reaching the target for the rest.
    PastHead,
    /// Read every page on the target.
    Everything,
}

/// A file on a job's target that holds a field of its output, reached to be read there.
pub(crate) struct HeldFile {
    at: HeldAt,
    location: ExecutionLocation,
    file: op::SpilledStream,
}

enum HeldAt {
    Target(ExecutionTarget),
    /// The spill `name` its session's root keeps.
    Spill {
        viewing: Arc<Viewing>,
        name: SpillName,
    },
}

impl HeldFile {
    /// `file` on `target`, where `location` is.
    pub(crate) fn on(
        target: ExecutionTarget,
        location: ExecutionLocation,
        file: op::SpilledStream,
    ) -> Self {
        let at = HeldAt::Target(target);
        Self { at, location, file }
    }
}

/// A viewer's reach, for one call, to what its session's root holds of the output of the
/// session's jobs that ran there: the streams the root wrote for their captures in its
/// spill directory, each opened there by its name, read as the root's user as a viewer's
/// call, which asks nobody.
pub(crate) struct ViewerReach(Arc<Viewing>);

struct Viewing {
    root: Arc<crate::target::RootMachine>,
    /// Why the root left a read unanswered, once it did.
    unanswered: std::sync::Mutex<Option<RootUnreachable>>,
}

impl ViewerReach {
    pub(crate) fn new(root: Arc<crate::target::RootMachine>) -> Self {
        let unanswered = Default::default();
        Self(Arc::new(Viewing { root, unanswered }))
    }

    /// Why the root left a read through this reach unanswered, where it did: what a call
    /// that failed for it is answered.
    pub(crate) fn unanswered(&self) -> Option<RootUnreachable> {
        self.0.unanswered.lock().unwrap().take()
    }
}

impl Reach for ViewerReach {
    fn reaching(&self, ran: &ExecutionLocation) -> Reaching {
        match ran.is_root() {
            true => Reaching::PastHead,
            false => Reaching::Nothing,
        }
    }

    /// `file`, a stream written by the root, as [`reaching`](Self::reaching) says.
    fn reach<'a>(
        &'a self,
        ran: &'a ExecutionLocation,
        TargetFile { file, .. }: TargetFile,
    ) -> BoxFuture<'a, Result<HeldFile, ToolError>> {
        Box::pin(async move {
            let name = SpillName::of(file.path.as_str())
                .ok_or_else(|| ToolError::failed("not a spill of the root"))?;
            let at = HeldAt::Spill {
                viewing: self.0.clone(),
                name,
            };
            let location = ran.clone();
            Ok(HeldFile { at, location, file })
        })
    }
}

impl Viewing {
    async fn run<O: skyhook_root::Wire>(
        &self,
        operation: O,
    ) -> Result<op::Running<O, crate::remote::RemoteError>, ToolError> {
        let running = self
            .root
            .run(operation, crate::remote::Caller::Viewer)
            .await;
        running.map_err(|error| {
            *self.unanswered.lock().unwrap() = Some(RootUnreachable(error.clone()));
            ToolError::from(error)
        })
    }
}

/// How reading `field` fails once the bytes saved for it cannot be read.
pub(super) fn unavailable(field: &FieldPointer) -> ToolError {
    skyhook_tools::output::page::unavailable(field).into()
}

/// A stopped or refused read fails even when a preview could use retained data.
pub(super) fn stopped_or_refused(error: &ToolError) -> bool {
    matches!(
        error.facts().cause,
        Cause::Cancelled | Cause::Interrupted | Cause::Denied(_) | Cause::Unavailable { .. }
    )
}

fn lost(field: &FieldPointer) -> impl Fn(ToolError) -> ToolError + '_ {
    |error| {
        if stopped_or_refused(&error) {
            error
        } else {
            unavailable(field)
        }
    }
}

impl TargetFile {
    /// Only a snapshot recorded on the root may receive a selector. Named
    /// targets get ordinary ranges, never the session's search expressions.
    pub(super) fn on_root(&self, ran: &ExecutionLocation) -> bool {
        ran.is_root() && self.route.is_empty()
    }
}

/// How much of a target file a selection needs, from its start.
pub(super) struct Request {
    pub field: FieldPointer,
    pub file: TargetFile,
    pub bytes: u64,
    pub selection: Option<skyhook_root::Selection>,
}

/// Either the requested bytes were placed in the saved snapshot or its
/// selection was already computed beside the data.
pub(super) enum Fetched {
    Bytes,
    Selected(Result<String, Cause>),
}

/// Read the requested fields without holding a session reader. A JSON field
/// stays in its compact encoding for the same readers as a local capture.
pub(super) async fn fetch(
    reach: Option<&dyn Reach>,
    ran: &ExecutionLocation,
    requests: Vec<Request>,
    saved: &mut Saved,
    cancellation: &crate::job::CancellationToken,
) -> Result<Fetched, ToolError> {
    let read = async {
        for Request {
            field,
            file,
            bytes,
            selection,
        } in requests
        {
            let reach = reach.ok_or_else(|| unavailable(&field))?;
            let file = reach.reach(ran, file).await.map_err(lost(&field))?;
            // A snapshot refusal is an answer, unlike a failed connection.
            let mut missing = || {
                if saved.json(&saved.captures[&field]) {
                    saved
                        .unreadable
                        .insert(field.clone(), saved::Unreadable::Lost);
                }
            };
            if let Some(selection) = selection {
                let sample = |address| skyhook_root::Sample {
                    address,
                    bytes,
                    selection,
                };
                if let Some(selected) = file.select(sample).await.map_err(lost(&field))? {
                    return Ok(Fetched::Selected(selected.map_err(|()| {
                        missing();
                        unavailable(&field)
                    })?));
                }
            }
            let range = op::ReadRange {
                end: Some(bytes),
                ..Default::default()
            };
            let (offset, mut chunks) = file.open(range).await.map_err(|error| {
                if matches!(error.diagnostic().context.site, FailureSite::Execution(_)) {
                    missing();
                }
                lost(&field)(error)
            })?;
            if file.file.extent.bytes.saturating_sub(offset) < bytes {
                return Err(unavailable(&field));
            }
            // A preview generally fits in one event. Keep that allocation even
            // when a larger field needs more chunks appended to it.
            let mut data = Vec::new();
            while (data.len() as u64) < bytes {
                let Some(chunk) = chunks.try_next().await.map_err(|_| unavailable(&field))? else {
                    return Err(unavailable(&field));
                };
                if data.is_empty() {
                    data = chunk;
                } else {
                    data.extend_from_slice(&chunk);
                }
            }
            data.truncate(bytes as usize);
            saved.fetched.insert(field, data.into());
        }
        Ok(Fetched::Bytes)
    };
    tokio::select! {
        result = read => result,
        () = cancellation.cancelled() => Err(ToolError::cancelled()),
    }
}

/// One page of `file`, which holds the field `selection` selects of the output of a
/// job that ran at `ran`, read where it is, with where in the field's bytes its next
/// page starts, for a page of lines.
pub(super) async fn page(
    reach: Option<&dyn Reach>,
    ran: &ExecutionLocation,
    file: TargetFile,
    query: args::Query,
    terminal: bool,
    cancellation: &crate::job::CancellationToken,
) -> Result<(LinePage, Option<u64>), ToolError> {
    let field = &query.field;
    let reach = reach.ok_or_else(|| unavailable(field))?;
    let on_root = file.on_root(ran);
    let reaching = tokio::select! {
        file = reach.reach(ran, file) => file,
        () = cancellation.cancelled() => return Err(ToolError::cancelled()),
    };
    let file = reaching.map_err(lost(field))?;
    if on_root {
        let read = file.select(|address| skyhook_root::SpillLines {
            address,
            request: skyhook_tools::output::text::FilePage {
                extent: file.file.extent,
                selection: query.lines(terminal),
                byte: query.byte,
                pattern: query.pattern().map(str::to_owned),
            },
        });
        let selected = tokio::select! {
            page = read => page.map_err(lost(field))?,
            () = cancellation.cancelled() => return Err(ToolError::cancelled()),
        };
        check_cancelled(cancellation)?;
        if let Some(selected) = selected {
            let page = selected.map_err(|why| reader::refused(field, why))?;
            return Ok(reader::response(&query, page));
        }
    }
    file.page(query, terminal, cancellation).await
}

impl HeldFile {
    async fn select<O: skyhook_root::Wire>(
        &self,
        operation: impl FnOnce(SpillAddress) -> O,
    ) -> Result<Option<Result<O::End, O::Error>>, ToolError> {
        let running = match &self.at {
            HeldAt::Spill { viewing, name } => {
                viewing
                    .run(operation(SpillAddress::Viewer(name.clone())))
                    .await?
            }
            HeldAt::Target(ExecutionTarget::Remote(connection)) => {
                connection.run_root(operation(SpillAddress::Recorded(self.file.path.clone())))?
            }
            HeldAt::Target(ExecutionTarget::Local(_)) => return Ok(None),
        };
        Ok(Some(running.end().await?))
    }

    /// Open the saved range, checking the whole file even for a prefix.
    async fn open(&self, range: op::ReadRange) -> Result<(u64, FileChunks), ToolError> {
        let location = &self.location;
        let (length, offset, chunks) = match &self.at {
            HeldAt::Target(target) => {
                let read = op::Read {
                    path: self.file.path.clone(),
                    workspace: location.workspace.clone(),
                    mode: op::ReadMode::File(range),
                };
                read_file(target, read, location).await?
            }
            HeldAt::Spill { viewing, name } => {
                let read = skyhook_root::Spilled {
                    name: name.clone(),
                    range,
                };
                streamed(viewing.run(read).await?, location).await?
            }
        };
        if length < self.file.extent.bytes {
            return Err(ToolError::failed("the file is shorter than was saved")
                .or(skyhook_tools::diagnostic::PartialContext::default()
                    .at(FailureSite::Execution(location.clone()))));
        }
        Ok((offset, chunks))
    }

    /// One page of the file, read where it is from the first line the page reads, or
    /// from the byte the page before said it starts at. The read stops once
    /// `cancellation` is cancelled or the page's caller is gone.
    async fn page(
        &self,
        query: args::Query,
        terminal: bool,
        cancellation: &crate::job::CancellationToken,
    ) -> Result<(LinePage, Option<u64>), ToolError> {
        let field = &query.field;
        let stopped = cancellation.child_token();
        let _abandoned = stopped.clone().drop_guard();
        let extent = self.file.extent;
        let range = reader::file_range(&query, extent.bytes);
        let (offset, chunks) = tokio::select! {
            bytes = self.open(range) => bytes.map_err(lost(field))?,
            () = stopped.cancelled() => return Err(ToolError::cancelled()),
        };
        let paged = tokio::task::spawn_blocking(move || {
            let source = PageBytes {
                chunks,
                current: io::Cursor::default(),
                stopped: &stopped,
            };
            let bytes = source.take(extent.bytes.saturating_sub(offset));
            reader::file_page(
                bytes,
                (extent.lines(), range.from),
                &query,
                terminal,
                &stopped,
            )
            // Only its target's stream fails a page with an I/O failure.
            .map_err(|error| match error.facts().cause {
                Cause::Io(_) => unavailable(&query.field),
                _ => error,
            })
        });
        let paged = paged.await.map_err(ToolError::failed)?;
        check_cancelled(cancellation)?;
        let (page, begun) = paged?;
        Ok((page, begun.map(|begun| offset + begun)))
    }
}

/// Read directly in the received buffers on the paging thread. Only crossing
/// a chunk boundary needs to enter the runtime and wait on the target.
struct PageBytes<'a> {
    chunks: FileChunks,
    current: io::Cursor<Vec<u8>>,
    stopped: &'a crate::job::CancellationToken,
}

impl BufRead for PageBytes<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while self.current.fill_buf()?.is_empty() {
            let next = tokio::runtime::Handle::current().block_on(async {
                tokio::select! {
                    biased;
                    () = self.stopped.cancelled() => Err(io::ErrorKind::ConnectionAborted.into()),
                    chunk = self.chunks.try_next() => chunk,
                }
            })?;
            let Some(chunk) = next else { break };
            self.current = io::Cursor::new(chunk);
        }
        self.current.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        self.current.consume(amount);
    }
}

impl Read for PageBytes<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.fill_buf()?.read(buffer)?;
        self.consume(count);
        Ok(count)
    }
}
