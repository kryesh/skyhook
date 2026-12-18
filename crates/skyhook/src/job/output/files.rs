//! Reading fields spilled on a job's target. The session holds only their first
//! bytes. A call reaches the target for the rest after releasing its session
//! reader, so a slow target never holds up other reads. A file that cannot be
//! reached or read fails its read as saved output that is no longer available.
use super::*;
use crate::mcp::RootUnreachable;
use crate::session::TargetFile;
use crate::tool::target_tools::{ExecutionTarget, read_file, streamed};
use futures_util::future::BoxFuture;
use skyhook_base::files::ReadFrom;
use skyhook_tools::{diagnostic::Cause, target::ExecutionLocation};
use skyhook_worker::{fs::spill::SpillName, op};
use std::{pin::Pin, sync::Arc, task::Poll};
use tokio::io::{AsyncRead, AsyncReadExt as _};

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
    /// The spill `name`'s bytes from `from` on, as [`read_file`] answers a file's.
    async fn read(
        &self,
        name: SpillName,
        from: ReadFrom,
        location: &ExecutionLocation,
    ) -> Result<(u64, u64, impl AsyncRead + Send + Unpin + 'static), ToolError> {
        let spilled = skyhook_root::Spilled { name, from };
        let running = self.root.run(spilled, crate::remote::Caller::Viewer).await;
        let running = running.map_err(|error| {
            *self.unanswered.lock().unwrap() = Some(RootUnreachable(error.clone()));
            ToolError::from(error)
        })?;
        streamed(running, location).await
    }
}

/// How reading `field` fails once the bytes saved for it cannot be read.
pub(super) fn unavailable(field: &FieldPointer) -> ToolError {
    ToolError::failed(format!("saved output for {field} is no longer available"))
}

/// How reading `field` fails with what kept its file from being reached or opened:
/// as its reader was stopped or refused, and else as unavailable.
fn lost(field: &FieldPointer) -> impl Fn(ToolError) -> ToolError + '_ {
    |error| match error.facts().cause {
        Cause::Cancelled | Cause::Interrupted | Cause::Denied(_) | Cause::Unavailable { .. } => {
            error
        }
        _ => unavailable(field),
    }
}

/// The whole text of each of `held`, fields of the output of a job that ran at
/// `ran`, read where its target keeps them: what a read that needs them whole
/// installs before it reads on. A read of at most `limit` bytes of JSON fails as
/// one over it does once a field alone is longer.
pub(super) async fn texts(
    reach: Option<&dyn Reach>,
    ran: &ExecutionLocation,
    held: Held,
    limit: Option<usize>,
    cancellation: &crate::job::CancellationToken,
) -> Result<Vec<(FieldPointer, String)>, ToolError> {
    let read = async {
        let mut texts = Vec::with_capacity(held.len());
        for (field, file) in held {
            let reach = reach.ok_or_else(|| unavailable(&field))?;
            let file = reach.reach(ran, file).await.map_err(lost(&field))?;
            let text = file.text(&field, limit.map_or(u64::MAX, |limit| limit as u64));
            texts.push((field.clone(), text.await?));
        }
        Ok(texts)
    };
    tokio::select! {
        texts = read => texts,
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
    let field = query.field.clone();
    let reach = reach.ok_or_else(|| unavailable(&field))?;
    let reaching = tokio::select! {
        file = reach.reach(ran, file) => file,
        () = cancellation.cancelled() => return Err(ToolError::cancelled()),
    };
    let file = reaching.map_err(lost(&field))?;
    file.page(query, terminal, cancellation).await
}

impl HeldFile {
    /// The file's bytes from `from` on, after the byte they start at. What a target
    /// wrote is read no further than it recorded, and fails once the file holds less.
    async fn open(
        &self,
        from: ReadFrom,
    ) -> Result<(u64, impl AsyncRead + Send + Unpin + 'static), ToolError> {
        let location = &self.location;
        let (length, offset, bytes): (_, _, Pin<Box<dyn AsyncRead + Send>>) = match &self.at {
            HeldAt::Target(target) => {
                let read = op::Read {
                    path: self.file.path.clone(),
                    workspace: location.workspace.clone(),
                    mode: op::ReadMode::File,
                    from,
                };
                let (length, offset, bytes) = read_file(target, read, location).await?;
                (length, offset, Box::pin(bytes))
            }
            HeldAt::Spill { viewing, name, .. } => {
                let (length, offset, bytes) = viewing.read(name.clone(), from, location).await?;
                (length, offset, Box::pin(bytes))
            }
        };
        let recorded = self.file.extent.bytes;
        if length < recorded {
            return Err(ToolError::failed("the file is shorter than was saved"));
        }
        Ok((offset, bytes.take(recorded.saturating_sub(offset))))
    }

    /// All the text of the file, which holds `field`, within `limit` bytes.
    async fn text(&self, field: &FieldPointer, limit: u64) -> Result<String, ToolError> {
        let recorded = self.file.extent.bytes;
        if recorded > limit {
            return Err(query::too_large(
                usize::try_from(limit).unwrap_or(usize::MAX),
            ));
        }
        let (_, mut bytes) = self.open(ReadFrom::Start).await.map_err(lost(field))?;
        let mut text = Vec::new();
        bytes
            .read_to_end(&mut text)
            .await
            .map_err(|_| unavailable(field))?;
        if text.len() as u64 != recorded {
            return Err(unavailable(field));
        }
        String::from_utf8(text).map_err(|_| reader::not_utf8())
    }

    /// One page of the file, read where it is from the first line the page reads, or
    /// from the byte the page before said it starts at: nothing before it is sent. The read stops once `cancellation` is cancelled or the page's caller is
    /// gone.
    async fn page(
        &self,
        query: args::Query,
        terminal: bool,
        cancellation: &crate::job::CancellationToken,
    ) -> Result<(LinePage, Option<u64>), ToolError> {
        let field = query.field.clone();
        let stopped = cancellation.child_token();
        let _abandoned = stopped.clone().drop_guard();
        let from = match (query.byte, &query.page().matcher) {
            (Some(byte), None) => ReadFrom::Byte(byte),
            _ => ReadFrom::Line(reader::first_line(query.page()) as u64),
        };
        let (offset, bytes) = tokio::select! {
            bytes = self.open(from) => bytes.map_err(lost(&field))?,
            () = stopped.cancelled() => return Err(ToolError::cancelled()),
        };
        let bytes = Stoppable {
            bytes,
            waiting: Box::pin(stopped.clone().cancelled_owned()),
            stopped: stopped.clone(),
        };
        let lines = self.file.extent.lines();
        let runtime = tokio::runtime::Handle::current();
        // Paging reads as it goes, which a target's stream is bridged to on a thread
        // that may block.
        let paged = tokio::task::spawn_blocking(move || {
            let bytes = tokio_util::io::SyncIoBridge::new_with_handle(bytes, runtime);
            reader::file_page(bytes, (lines, from), &query, terminal, &stopped)
        });
        let paged = paged.await.map_err(ToolError::failed)?;
        check_cancelled(cancellation)?;
        // Only its target's stream fails a page with an I/O failure.
        let (page, begun) = paged.map_err(|error| match error.facts().cause {
            Cause::Io(_) => unavailable(&field),
            _ => error,
        })?;
        Ok((page, begun.map(|begun| offset + begun)))
    }
}

/// A target's bytes, which fail to read once their reader is stopped.
struct Stoppable<R> {
    bytes: R,
    stopped: crate::job::CancellationToken,
    waiting: Pin<Box<tokio_util::sync::WaitForCancellationFutureOwned>>,
}

impl<R: AsyncRead + Unpin> AsyncRead for Stoppable<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.stopped.is_cancelled() || self.waiting.as_mut().poll(context).is_ready() {
            return Poll::Ready(Err(std::io::ErrorKind::ConnectionAborted.into()));
        }
        Pin::new(&mut self.bytes).poll_read(context, buffer)
    }
}
