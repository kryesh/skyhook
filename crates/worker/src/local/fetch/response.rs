//! Bounded response streaming and atomic downloads.
use futures_util::StreamExt;
use reqwest::{Method, StatusCode};

use super::{os, request::transport_error, step};
use crate::fs::spill::{SpillFile, SpillName};
use crate::fs::{CommitMode, PermissionPolicy, StagedWriter};
use crate::op::{
    CHUNK_BYTES, DownloadStep, Events, FetchEvent, FetchOutput, FetchStep, FetchedBody, SaveTo,
};
use skyhook_base::{
    failure::{Failure, Fault, Operation, OsError, Subject},
    files::Directories,
    path::TargetPath,
};

async fn download_step(events: &Events<FetchEvent>, download: DownloadStep, path: &TargetPath) {
    let path = path.clone();
    step(
        events,
        FetchStep::Download {
            step: download,
            path,
        },
    )
    .await;
}

/// A destination exists only as a regular file it may replace.
pub(super) async fn check_destination(
    save: &SaveTo,
    events: &Events<FetchEvent>,
) -> Result<(), Fault> {
    download_step(events, DownloadStep::Inspect, &save.path).await;
    let path = save.path.native().to_owned();
    match skyhook_base::blocking(move || std::fs::metadata(path)).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(os(error)),
        Ok(_) if !save.overwrite => Err(Fault::SaveExists),
        Ok(found) if !found.is_file() => Err(Fault::SaveNotFile),
        Ok(_) => Ok(()),
    }
}

/// Owns the entire uncommitted download. Dropping it removes the staging file.
struct PendingDownload {
    staged: StagedWriter,
    place: Place,
    commit: CommitMode,
}

/// Whose place a download's file is in.
enum Place {
    /// Where its caller named: its steps and failures tell where they are.
    Named {
        destination: TargetPath,
        staging: TargetPath,
    },
    /// This machine's spill directory, which neither a step nor a failure tells of:
    /// only the fetch's end names the file.
    Spill(SpillFile),
}

/// A spill's file failed with `error`: all its job is told of it.
fn unkept(error: impl Into<OsError>) -> Failure {
    let error = OsError {
        detail: None,
        ..error.into()
    };
    Failure::at(Operation::Save, Subject::None, Fault::Os(error))
}

impl PendingDownload {
    /// A download to `destination`, whose missing parents it creates.
    async fn save(
        SaveTo {
            path: destination,
            overwrite,
        }: SaveTo,
        events: &Events<FetchEvent>,
    ) -> Result<Self, Failure> {
        if let Some(parent) = destination.native().parent() {
            let created = crate::local::files::create_dirs(parent).await;
            let created = created.map_err(|error| {
                Failure::parents(TargetPath::new(parent.to_string_lossy()), error)
            })?;
            if created == Directories::Created {
                let _ = events.send(FetchEvent::CreatedParents).await;
            }
        }
        let commit = match overwrite {
            true => CommitMode::Replace,
            false => CommitMode::NoClobber,
        };
        download_step(events, DownloadStep::Stage, &destination).await;
        let staged = StagedWriter::create(destination.native(), PermissionPolicy::Inherit).await;
        let staged = staged.map_err(Fault::Os)?;
        let staging = TargetPath::new(staged.path().to_string_lossy());
        Ok(Self {
            staged,
            place: Place::Named {
                destination,
                staging,
            },
            commit,
        })
    }

    /// A body kept as `name` in this machine's spill directory, for its user alone.
    async fn spill(local: &crate::local::Local, name: SpillName) -> Result<Self, Failure> {
        let local = local.clone();
        let placed = skyhook_base::blocking(move || local.spill(&name)).await;
        let unplaced = |failed: crate::fs::spill::SpillError| {
            Failure::at(Operation::CreateDirectories, Subject::None, failed.fault())
        };
        let file = placed.map_err(unplaced)?;
        let staged = StagedWriter::create(file.path.native(), PermissionPolicy::Private).await;
        Ok(Self {
            staged: staged.map_err(unkept)?,
            place: Place::Spill(file),
            commit: CommitMode::NoClobber,
        })
    }

    /// Tell that the download reached `step`, when its caller named where it goes.
    async fn step(&self, events: &Events<FetchEvent>, step: DownloadStep) {
        if let Place::Named {
            destination,
            staging,
        } = &self.place
        {
            let path = match step {
                DownloadStep::Receive => destination,
                _ => staging,
            };
            download_step(events, step, path).await;
        }
    }

    fn failed(&self, operation: Operation, error: std::io::Error) -> Failure {
        match &self.place {
            Place::Named { staging, .. } => Failure::unchanged(operation, staging, os(error)),
            Place::Spill(_) => unkept(error),
        }
    }

    /// Writing what arrives is part of receiving it, not a step told on its own, so a
    /// fetch stopped while its body arrives was receiving at whichever instant.
    async fn write(&mut self, chunk: &[u8]) -> Result<(), Failure> {
        let written = self.staged.write(chunk).await;
        written.map_err(|error| self.failed(Operation::WriteCapture, error))
    }

    /// Sync before publishing and report the file actually committed. Once the
    /// commit starts it runs to the end, so cancellation cannot undo a rename.
    async fn finish(mut self, events: &Events<FetchEvent>) -> Result<FetchedBody, Failure> {
        self.step(events, DownloadStep::Sync).await;
        let synced = self.staged.sync().await;
        synced.map_err(|error| self.failed(Operation::SyncFile, error))?;
        let Self {
            staged,
            place,
            commit,
        } = self;
        if let Place::Named { destination, .. } = &place {
            step(events, FetchStep::Commit(destination.clone())).await;
        }
        match (place, staged.commit(commit).await) {
            (Place::Named { destination, .. }, Ok(())) => Ok(FetchedBody::Saved(destination)),
            (Place::Named { destination, .. }, Err(error)) => Err(error.failure(&destination)),
            (Place::Spill(file), Ok(())) => Ok(FetchedBody::Spilled(file)),
            (Place::Spill(_), Err(error)) => Err(unkept(error.error)),
        }
    }
}

/// Where a body's bytes go as they arrive.
enum Body {
    /// Held to send back, while they are within `inline`; past it they are kept
    /// in `spill`.
    Held {
        bytes: Vec<u8>,
        inline: u64,
        spill: SpillName,
    },
    File(PendingDownload),
}

/// Stream the body to its output, failing past `max_bytes` decoded bytes of it when
/// that is given. Return the number of bytes received and where they went.
pub(super) async fn read_body(
    response: reqwest::Response,
    save_to: Option<SaveTo>,
    output: FetchOutput,
    (max_bytes, method): (Option<u64>, &Method),
    local: &crate::local::Local,
    events: &Events<FetchEvent>,
) -> Result<(u64, FetchedBody), Failure> {
    step(events, FetchStep::Receive).await;
    let exceeds = |bytes: u64| max_bytes.is_some_and(|limit| bytes > limit);
    if *method != Method::HEAD && response.content_length().is_some_and(exceeds) {
        return Err(Fault::ResponseTooLarge.into());
    }
    // An empty representation is still a download. Decide from the final exchange,
    // not the length or whether a first chunk arrives.
    let status = response.status();
    let mut body = if let Some(save) = save_to
        && status.is_success()
        && !matches!(status, StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT)
        && *method != Method::HEAD
        && *method != Method::CONNECT
    {
        let download = PendingDownload::save(save, events).await?;
        download.step(events, DownloadStep::Receive).await;
        Body::File(download)
    } else {
        Body::Held {
            bytes: Vec::new(),
            inline: output.inline,
            spill: output.spill,
        }
    };
    let mut stream = response.bytes_stream();
    let mut received = 0;
    loop {
        let Some(chunk) = stream.next().await else {
            break;
        };
        let chunk = chunk.map_err(transport_error)?;
        received += chunk.len() as u64;
        if exceeds(received) {
            return Err(Fault::ResponseTooLarge.into());
        }
        if let Body::Held {
            bytes,
            inline,
            spill,
        } = &mut body
        {
            if received <= *inline {
                bytes.extend_from_slice(&chunk);
                continue;
            }
            let mut download = PendingDownload::spill(local, spill.clone()).await?;
            download.write(bytes).await?;
            body = Body::File(download);
        }
        if let Body::File(download) = &mut body {
            download.write(&chunk).await?;
        }
    }
    match body {
        Body::Held { bytes, .. } => {
            for chunk in bytes.chunks(CHUNK_BYTES) {
                let _ = events.send(FetchEvent::Body(chunk.to_vec())).await;
            }
            Ok((received, FetchedBody::Inline))
        }
        Body::File(download) => Ok((received, download.finish(events).await?)),
    }
}
