use serde::{Deserialize, Serialize};
use skyhook_base::{
    failure::{Failure, Operation as Step, Subject},
    files::ReadFrom,
};
use skyhook_worker::{
    fs::spill::SpillName,
    op::{Events, FsError, Operation, ReadEvent},
};

use crate::Root;

/// The bytes of the spill `name` this machine keeps, from `from` on, streamed as a file's
/// read streams them: a stream a job's target wrote in its spill directory, opened there
/// by its name as a regular file reached through no link, so no other file of the machine
/// is read through it. One no longer a regular file there fails as not one.
#[derive(Debug, Deserialize, Serialize)]
pub struct Spilled {
    pub name: SpillName,
    pub from: ReadFrom,
}

impl Operation for Spilled {
    type On = Root;
    type Event = ReadEvent;
    type End = ();
    type Error = Failure;

    async fn perform(self, root: &Root, events: Events<ReadEvent>) -> Result<(), Failure> {
        let spills = root.0.local.spills().map(ToOwned::to_owned);
        skyhook_base::blocking(move || {
            let (session, file): (String, String) = self.name.clone().into();
            let failed = |error: FsError| {
                let subject = Subject::Label(format!("spill {session}/{file}"));
                Failure::at(Step::Read, subject, error)
            };
            let opened = spills.map(|spills| skyhook_worker::fs::spill::open(&spills, &self.name));
            let file = opened.transpose().map_err(failed)?.flatten();
            let file = file.ok_or_else(|| failed(FsError::NotRegular))?;
            let streamed = skyhook_worker::local::stream(file, self.from, &events);
            streamed.map_err(|error| failed(error.into()))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::bounded;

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
            let mut running = root.run(Spilled { name, from });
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
        let lines = read("session", "out-1", ReadFrom::Line(2)).await;
        assert_eq!(lines, Ok((4, "two\nthree\n".into())));
        let bytes = read("session", "out-1", ReadFrom::Byte(8)).await;
        assert_eq!(bytes, Ok((8, "three\n".into())));
        assert_eq!(read("session", "out-2", ReadFrom::Start).await, not_regular);
        assert_eq!(read("linked", "out-2", ReadFrom::Start).await, not_regular);
    }
}
