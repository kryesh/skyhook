use serde::{Deserialize, Serialize};
use skyhook_base::failure::{Failure, Operation as Step, Subject};
use skyhook_worker::{
    fs::{self, spill::SpillName},
    op::{Events, FsError, Operation, ReadEvent, ReadRange},
};

use skyhook_tools::{
    diagnostic::Cause,
    output::{FieldPointer, page, preview},
};
use std::io::{self, BufReader, Read};
use tokio_util::sync::CancellationToken;

use crate::Root;

/// Viewers can only name a spill under the current root. A model reads
/// its own saved output at the canonical path returned by the writer.
#[derive(Debug, Deserialize, Serialize)]
pub enum SpillAddress {
    Viewer(SpillName),
    Recorded(skyhook_base::path::TargetPath),
}

impl SpillAddress {
    fn open(self, root: &Root) -> Result<fs::OpenFile, FsError> {
        let (spills, name) = match self {
            Self::Viewer(name) => (root.0.local.spills().ok_or(FsError::NotRegular)?, name),
            Self::Recorded(ref path) => {
                let spills = path
                    .native()
                    .ancestors()
                    .nth(2)
                    .ok_or(FsError::NotRegular)?;
                // Don't follow a replacement link above the guarded session and file.
                if fs::canonical(spills)? != spills {
                    return Err(FsError::NotRegular);
                }
                let name = SpillName::of(path.as_str()).ok_or(FsError::NotRegular)?;
                (spills, name)
            }
        };
        fs::spill::open(spills, &name)?.ok_or(FsError::NotRegular)
    }
}

/// The bytes of the spill `name` this machine keeps, in `range`, streamed as a file's
/// read streams them: a stream a job's target wrote in its spill directory, opened there
/// by its name as a regular file reached through no link, so no other file of the machine
/// is read through it. One no longer a regular file there fails as not one.
#[derive(Debug, Deserialize, Serialize)]
pub struct Spilled {
    pub name: SpillName,
    pub range: ReadRange,
}

impl Operation for Spilled {
    type On = Root;
    type Event = ReadEvent;
    type End = ();
    type Error = Failure;

    async fn perform(self, root: &Root, events: Events<ReadEvent>) -> Result<(), Failure> {
        let root = root.clone();
        skyhook_base::blocking(move || {
            let (session, file): (String, String) = self.name.clone().into();
            let failed = |error: FsError| {
                let subject = Subject::Label(format!("spill {session}/{file}"));
                Failure::at(Step::Read, subject, error)
            };
            let file = SpillAddress::Viewer(self.name)
                .open(&root)
                .map_err(failed)?;
            let streamed = skyhook_worker::local::stream(file, self.range, &events);
            streamed.map_err(|error| failed(error.into()))
        })
        .await
    }
}

/// Discard the cached script reads of a deleted session. No workspace, recorded
/// path or file name can be supplied by the caller.
#[derive(Debug, Deserialize, Serialize)]
pub struct ForgetSnapshots {
    pub session: [u8; 16],
}

impl Operation for ForgetSnapshots {
    type On = Root;
    type Event = skyhook_worker::op::Never;
    type End = ();
    type Error = skyhook_worker::op::Never;

    async fn perform(self, root: &Root, _: Events<Self::Event>) -> Result<(), Self::Error> {
        let session = skyhook_base::hex::Digest::from_bytes(self.session).to_string();
        root.script_writes_finished(&session).await;
        let root = root.clone();
        skyhook_base::blocking(move || {
            let Some(spills) = root.as_ref().spills() else {
                return;
            };
            if !fs::unlinked_directory(spills) {
                return;
            }
            let directory = spills.join(session);
            #[cfg(unix)]
            let private = fs::check_private_directory(&directory).is_ok();
            #[cfg(not(unix))]
            let private = fs::unlinked_directory(&directory);
            if !private {
                return;
            }
            // Other tools spill into the same directory. Never recurse, even if
            // a directory or a link now stands where a snapshot was written.
            let Ok(files) = std::fs::read_dir(&directory) else {
                return;
            };
            for file in files.flatten() {
                let name = file.file_name();
                if name.to_str().and_then(skyhook_tools::spec::Spills::part) == Some("script")
                    && file.file_type().is_ok_and(|kind| kind.is_file())
                {
                    let _ = fs::remove_file_unless_live(&file.path());
                }
            }
            let _ = std::fs::remove_dir(directory);
        })
        .await;
        Ok(())
    }
}

/// Page a root's snapshot through the same guarded opener as a whole read.
#[derive(Debug, Deserialize, Serialize)]
pub struct SpillLines {
    pub address: SpillAddress,
    pub request: skyhook_tools::output::text::FilePage,
}

impl Operation for SpillLines {
    type On = Root;
    type Event = ();
    type End = skyhook_tools::output::text::Page;
    type Error = skyhook_tools::output::text::Refusal;

    async fn perform(self, root: &Root, _: Events<()>) -> Result<Self::End, Self::Error> {
        let root = root.clone();
        self.request.read(move || self.address.open(&root)).await
    }
}

/// A preview or explicit page of one delegated read. Only the inline parts of
/// that read's own result surround its JSON snapshot (including skipped files).
#[derive(Debug, Deserialize, Serialize)]
pub struct Sample {
    pub address: SpillAddress,
    pub bytes: u64,
    pub selection: Selection,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Selection {
    /// Where the supplied JSON starts and what to page within it. Absent
    /// for an automatic preview, which always shows the complete result.
    pub page: Option<(FieldPointer, page::Request)>,
    #[serde(with = "serde_bytes")]
    pub before: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub after: Vec<u8>,
}

impl Operation for Sample {
    type On = Root;
    type Event = ();
    // Keep names in the untagged truncation records on the positional wire.
    // A malformed snapshot fails presentation; a missing one leaves a placeholder.
    type End = Result<String, Cause>;
    type Error = ();

    async fn perform(self, root: &Root, _: Events<()>) -> Result<Self::End, ()> {
        let root = root.clone();
        let stop = CancellationToken::new();
        let _cancel = stop.clone().drop_guard();
        skyhook_base::blocking(move || {
            let file = self.address.open(&root).map_err(|_| ())?;
            if file.opening_length() < self.bytes {
                return Err(());
            }
            let mut source = Snapshot {
                file: file.take(self.bytes),
                stop: &stop,
                failed: false,
            };
            let Selection {
                before,
                after,
                page,
            } = self.selection;
            let input = before
                .as_slice()
                .chain(BufReader::new(&mut source))
                .chain(after.as_slice());
            let shown = match page {
                Some((at, request)) => request.compile().and_then(|query| {
                    let mut json = page::JsonField::new(Box::new(input), Default::default());
                    let page = json.page(&at, &query, true, &stop)?;
                    Ok(serde_json::to_string(&page)?)
                }),
                None => preview::preview(
                    input,
                    &FieldPointer::result(),
                    &Default::default(),
                    &Default::default(),
                    &stop,
                )
                .map(|preview| serde_json::to_string(&preview).expect("preview serializes")),
            };
            if source.failed {
                return Err(());
            }
            Ok(shown.map_err(|error| error.into_facts().0.cause))
        })
        .await
    }
}

/// Distinguish an unreadable file from malformed JSON even when the JSON
/// reader wraps an I/O error. A skipped string can span many reads.
struct Snapshot<'a> {
    file: io::Take<fs::OpenFile>,
    stop: &'a CancellationToken,
    failed: bool,
}

impl Read for Snapshot<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.stop.is_cancelled() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        let read = self.file.read(buffer);
        self.failed |= match &read {
            Ok(0) => !buffer.is_empty() && self.file.limit() != 0,
            Err(error) => error.kind() != io::ErrorKind::Interrupted,
            _ => false,
        };
        read
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::bounded;
    use skyhook_base::files::ReadFrom;

    #[tokio::test]
    async fn forgetting_snapshots_removes_only_one_sessions_script_files() {
        use skyhook_base::{hex::Digest, job::JobId};
        use skyhook_tools::spec::Spills;
        use skyhook_worker::{fs::spill, local::Local};

        let directory = tempfile::tempdir().unwrap();
        let spills = directory.path().join("spill");
        let local = Local::new(directory.path().to_owned()).spilling_in(Some(spills.clone()));
        let root = Root::from(local);
        let make = |id, part| {
            let job = JobId::new(42).unwrap();
            let files = Spills::new(&Digest::from_bytes([id; 16]), job, Default::default());
            let (_, path) = spill::create(Some(&spills), &files.name(part)).unwrap();
            path.native().to_owned()
        };
        let snapshot = make(1, "script");
        let output = make(1, "stdout");
        let other = make(2, "script");
        let session = snapshot.parent().unwrap();
        let outside = other.parent().unwrap();
        let link = spills.join(Digest::from_bytes([3; 16]).to_string());
        std::os::unix::fs::symlink(outside, link).unwrap();
        let unrelated = session.join("job42-script-note");
        std::fs::write(&unrelated, "kept").unwrap();
        let nested = session.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let kept = nested.join(snapshot.file_name().unwrap());
        std::fs::write(&kept, "kept").unwrap();
        for id in [1, 1, 3] {
            let forget = ForgetSnapshots { session: [id; 16] };
            bounded(root.run(forget).end()).await.unwrap().unwrap();
        }
        assert!(!snapshot.exists());
        assert!(output.is_file() && unrelated.is_file() && kept.is_file() && other.is_file());
        let forget = ForgetSnapshots { session: [2; 16] };
        bounded(root.run(forget).end()).await.unwrap().unwrap();
        assert!(!outside.exists());
    }

    /// A spill is read by its name from where it is asked; one a link replaced, or that a
    /// link to elsewhere stands on the way to, is not a regular file there.
    #[tokio::test]
    async fn a_spill_is_read_by_its_name_and_never_through_a_link() {
        let directory = tempfile::tempdir().unwrap();
        let spills = directory.path().join("spill");
        let session = spills.join("session");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("out-1"), "one\ntwo\nthree\n").unwrap();
        let outside = directory.path().join("elsewhere");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("out-2"), "secret\n").unwrap();
        std::os::unix::fs::symlink(outside.join("out-2"), session.join("out-2")).unwrap();
        std::os::unix::fs::symlink(&outside, spills.join("linked")).unwrap();
        let local = skyhook_worker::local::Local::new(directory.path().to_owned());
        let root = Root::from(local.spilling_in(Some(spills.clone())));
        let read = async |session: &str, file: &str, from| {
            let name = SpillName::try_from((session.into(), file.into())).unwrap();
            let mut running = root.run(Spilled {
                name,
                range: ReadRange {
                    from,
                    ..Default::default()
                },
            });
            let mut read = (None, Vec::new());
            while let Some(event) = bounded(running.event()).await {
                match event {
                    ReadEvent::Opened { offset, .. } => read.0 = Some(offset),
                    ReadEvent::Bytes(bytes) => read.1.extend(bytes),
                    ReadEvent::Entries(_) => unreachable!("a spill is a file"),
                }
            }
            let end = bounded(running.end()).await.unwrap();
            let read = || (read.0.unwrap(), String::from_utf8(read.1).unwrap());
            end.map(|()| read()).map_err(|failure| failure.fault)
        };
        let not_regular = Err(skyhook_base::failure::Fault::NotRegular);
        for path in [session.join("out-2"), spills.join("linked/out-2")] {
            let address = SpillAddress::Recorded(path.to_str().unwrap().into());
            assert!(matches!(address.open(&root), Err(FsError::NotRegular)));
        }
        let lines = read("session", "out-1", ReadFrom::Line(2)).await;
        assert_eq!(lines, Ok((4, "two\nthree\n".into())));
        let bytes = read("session", "out-1", ReadFrom::Byte(8)).await;
        assert_eq!(bytes, Ok((8, "three\n".into())));
        assert_eq!(read("session", "out-2", ReadFrom::Start).await, not_regular);
        assert_eq!(read("linked", "out-2", ReadFrom::Start).await, not_regular);
    }
}
