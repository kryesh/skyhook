//! Running a process on this machine until it exits or its deadline elapses.
use std::{borrow::Cow, process::Stdio, time::Duration};

use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::time::{sleep, timeout};

use crate::fs::spill::SpillName;
use crate::fs::{CommitMode, PermissionPolicy, StagedWriter};
use crate::op::{
    Events, Exec, ExecEnd, ExecEvent, ExecStatus, Extent, LiveTail, SpilledStream, StreamRest,
};
use crate::process::{ProcessGroup, Shell};
use skyhook_base::{
    failure::{Effects, Failure, Fault, Operation, OsError, Subject},
    process::Pipe,
};

const PROCESS_CHUNK: usize = 8 * 1024;

impl crate::op::Operation for Exec {
    type On = crate::local::Local;
    type Event = ExecEvent;
    type End = ExecEnd;
    type Error = Failure;

    fn paths(&mut self) -> Vec<&mut skyhook_base::path::TargetPath> {
        vec![&mut self.cwd]
    }

    async fn perform(
        self,
        local: &super::Local,
        events: Events<ExecEvent>,
    ) -> Result<ExecEnd, Failure> {
        let exec = self;
        let not_started = |operation, subject, fault: Fault| {
            Failure::at(operation, subject, fault).effects(Effects::NotStarted)
        };
        let directory = || Subject::working_directory(&exec.cwd);
        let cwd = exec.cwd.native();
        let inspected = cwd.to_owned();
        let metadata = skyhook_base::blocking(move || std::fs::metadata(inspected)).await;
        let metadata =
            metadata.map_err(|error| not_started(Operation::Inspect, directory(), error.into()))?;
        if !metadata.is_dir() {
            let fault = Fault::NotDirectory;
            return Err(not_started(Operation::Validate, directory(), fault));
        }
        let mut command = exec.program.command(Shell::Login);
        command
            .current_dir(cwd)
            .envs(&exec.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Redirected stdio still permits /dev/tty access, which stops a child outside
        // the terminal's foreground group (SIGTTIN/SIGTTOU) even when interactive.
        // A new session detaches the controlling terminal and also makes the child
        // its process-group leader, preserving group-wide cleanup below.
        // SAFETY: setsid is async-signal-safe and the hook does not allocate or
        // access shared state between fork and exec.
        #[cfg(unix)]
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // Spawn can fail while setting up the child or loading its interpreter. In
        // particular, ENOENT does not establish that the executable itself is absent.
        let (mut child, mut group) = ProcessGroup::spawn(&mut command)
            .map_err(|error| not_started(Operation::Spawn, Subject::Process, error.into()))?;
        let stdout = child.stdout.take().expect("stdout was requested as a pipe");
        let stderr = child.stderr.take().expect("stderr was requested as a pipe");
        let _ = events.send(ExecEvent::Started).await;
        let (inline, tail, live) = (exec.spill.inline, exec.spill.tail, exec.spill.live);
        let stream = |pipe, name| Stream {
            pipe,
            inline,
            tail,
            name,
            local,
            events: &events,
            decoder: LossyText::default(),
            output: Output::Sending(Vec::new()),
        };
        let mut out = stream(Pipe::Stdout, exec.spill.stdout);
        let mut err = stream(Pipe::Stderr, exec.spill.stderr);
        // Keep the deadline active while descendants hold output pipes open.
        let execution = async {
            let (status, (), ()) = tokio::try_join!(
                async { child.wait().await.map_err(started(Operation::Wait)) },
                out.forward(stdout, live),
                err.forward(stderr, live),
            )?;
            Ok::<_, Failure>(status)
        };
        let exited = match exec.timeout {
            Some(after) => timeout(after, execution).await.map_err(|_| after),
            None => Ok(execution.await),
        };
        let status = match exited {
            Ok(status) => ExecStatus::Exited(status?.into()),
            Err(after) => {
                group.kill();
                child.kill().await.map_err(started(Operation::Terminate))?;
                let status = child.wait().await.map_err(started(Operation::Wait))?;
                let status = status.into();
                ExecStatus::TimedOut { status, after }
            }
        };
        Ok(ExecEnd {
            status,
            stdout: out.finish().await,
            stderr: err.finish().await,
        })
    }
}

/// After spawn the command may already have had effects.
fn started(operation: Operation) -> impl Fn(std::io::Error) -> Failure {
    move |error| Failure::at(operation, Subject::Process, error).effects(Effects::Unknown)
}

/// Reading `pipe` failed with `error`; only the tool names a pipe.
fn pipe(pipe: Pipe, error: std::io::Error) -> Failure {
    let error = Some(error.into());
    Failure::from(Fault::Pipe { pipe, error }).effects(Effects::Unknown)
}

/// One pipe's output as text: sent as events while it is within `inline` bytes, then
/// kept whole in the spill file `name`.
struct Stream<'a> {
    pipe: Pipe,
    inline: u64,
    tail: u64,
    name: SpillName,
    local: &'a super::Local,
    events: &'a Events<ExecEvent>,
    decoder: LossyText,
    output: Output,
}

/// Where a stream's text goes.
enum Output {
    /// To its events while within the limit, all of it kept until a longer stream's
    /// file holds it: a reader dropped meanwhile leaves it for the stream's end.
    Sending(Vec<u8>),
    Spilling(Spill),
    /// Nowhere: its file could not be kept.
    Lost(StreamRest),
}

impl Stream<'_> {
    /// Report a spilled stream at most once per `live`, then any outstanding tail at EOF.
    async fn forward(
        &mut self,
        mut stream: impl AsyncRead + Unpin,
        live: Duration,
    ) -> Result<(), Failure> {
        let mut due = std::pin::pin!(sleep(live));
        let mut reported = Extent::default();
        let mut buffer = vec![0_u8; PROCESS_CHUNK];
        loop {
            let unreported = match &self.output {
                Output::Spilling(spill) if spill.extent != reported => Some(spill),
                _ => None,
            };
            let read = stream.read(&mut buffer);
            let read = if let Some(spill) = unreported {
                tokio::select! {
                    read = read => read,
                    () = &mut due => {
                        // A stream still running never waits for its reader.
                        if self.events.offer(self.latest(spill)) {
                            reported = spill.extent;
                        }
                        due.set(sleep(live));
                        continue;
                    }
                }
            } else {
                read.await
            };
            let read = read.map_err(|error| pipe(self.pipe, error))?;
            if read == 0 {
                // Nothing follows an ended stream for its reader to hold up, so its
                // latest waits to be taken; the command may run on long after.
                if let Some(spill) = unreported {
                    let _ = self.events.send(self.latest(spill)).await;
                }
                return Ok(());
            }
            let text = self.decoder.push(&buffer[..read]);
            self.take(text).await;
        }
    }

    async fn take(&mut self, text: Cow<'_, str>) {
        let kept = match &mut self.output {
            Output::Sending(kept) => kept,
            Output::Spilling(spill) => {
                if let Err(lost) = spill.write(text.as_bytes(), self.tail).await {
                    self.output = Output::Lost(lost);
                }
                return;
            }
            Output::Lost(_) => return,
        };
        let room = usize::try_from(self.inline.saturating_sub(kept.len() as u64));
        let head = text.floor_char_boundary(room.unwrap_or(usize::MAX));
        kept.extend_from_slice(text.as_bytes());
        if head > 0 {
            let pipe = self.pipe;
            let text = match text {
                Cow::Borrowed(text) => text[..head].to_owned(),
                Cow::Owned(mut text) => {
                    text.truncate(head);
                    text
                }
            };
            // Nobody reads the output any more: the call is being dropped.
            if (self.events.send(ExecEvent::Output { pipe, text }).await).is_err() {
                return std::future::pending().await;
            }
        }
        self.spill().await;
    }

    /// Keep the stream in its file once it has passed the limit.
    async fn spill(&mut self) {
        let Output::Sending(kept) = &self.output else {
            return;
        };
        if kept.len() as u64 <= self.inline {
            return;
        }
        let spill = Spill::start(self.local, self.name.clone(), kept, self.tail).await;
        self.output = match spill {
            Ok(spill) => Output::Spilling(spill),
            Err(lost) => Output::Lost(lost),
        };
    }

    /// The latest of the stream `spill` keeps.
    fn latest(&self, spill: &Spill) -> ExecEvent {
        let end = spill.end(self.tail);
        let skipped = &spill.tail[..spill.tail.len() - end.len()];
        ExecEvent::Latest {
            pipe: self.pipe,
            tail: LiveTail {
                extent: spill.extent,
                offset: line_offset(spill.offset, skipped),
                text: String::from_utf8_lossy(end).into_owned(),
            },
        }
    }

    /// What became of the stream past its events, its file committed whole.
    async fn finish(mut self) -> StreamRest {
        let rest = std::mem::take(&mut self.decoder).finish();
        self.take(rest.into()).await;
        match self.output {
            Output::Sending(_) => StreamRest::None,
            Output::Spilling(spill) => spill.commit(self.tail).await,
            Output::Lost(lost) => lost,
        }
    }
}

/// A stream being kept in a staged file, which dropping it removes.
struct Spill {
    staged: StagedWriter,
    path: skyhook_base::path::TargetPath,
    extent: Extent,
    /// Bytes into its line where the retained buffer starts.
    offset: u64,
    /// Its last bytes, trimmed to those reported once twice as many are held.
    tail: Vec<u8>,
}

/// The offset in the current line after dropping another prefix of the stream.
fn line_offset(offset: u64, dropped: &[u8]) -> u64 {
    match memchr::memrchr(b'\n', dropped) {
        Some(at) => (dropped.len() - at - 1) as u64,
        None => offset + dropped.len() as u64,
    }
}

impl Spill {
    /// The file `name`, holding `text`.
    async fn start(
        local: &super::Local,
        name: SpillName,
        text: &[u8],
        tail: u64,
    ) -> Result<Self, StreamRest> {
        let local = local.clone();
        let placed = skyhook_base::blocking(move || local.spill(&name)).await;
        let path = (placed.map_err(|failed| StreamRest::Lost(failed.fault()))?).path;
        let staged = StagedWriter::create(path.native(), PermissionPolicy::Private).await;
        let mut spill = Self {
            staged: staged.map_err(lost)?,
            path,
            extent: Extent::default(),
            offset: 0,
            tail: Vec::new(),
        };
        spill.write(text, tail).await?;
        Ok(spill)
    }

    /// Count `text` as its file takes it, so the two agree whenever this is dropped.
    async fn write(&mut self, text: &[u8], tail: u64) -> Result<(), StreamRest> {
        self.extent = self.extent.after(text);
        let tail = usize::try_from(tail).unwrap_or(usize::MAX);
        // The first write includes the entire inline prefix. Never grow the tail
        // for bytes already outside the suffix, even on that write.
        let (dropped, suffix) = text.split_at(text.len().saturating_sub(tail));
        let held = self.tail.len() + suffix.len();
        if suffix.len() == tail || held > tail.saturating_mul(2) {
            self.offset = line_offset(self.offset, &self.tail[..held - tail]);
            self.offset = line_offset(self.offset, dropped);
            self.tail.drain(..held - tail);
        }
        self.tail.extend_from_slice(suffix);
        let written = self.staged.write(text).await;
        written.map_err(|error| lost(error.into()))
    }

    /// The stream's last bytes, at most `tail` of them, from where a character
    /// starts: text.
    fn end(&self, tail: u64) -> &[u8] {
        let end = &self.tail;
        let start = end
            .len()
            .saturating_sub(usize::try_from(tail).unwrap_or(usize::MAX));
        let start = (start..end.len())
            .find(|&index| end[index] & 0xc0 != 0x80)
            .unwrap_or(end.len());
        &end[start..]
    }

    /// Publish the file, never over another, and report the stream.
    async fn commit(self, tail: u64) -> StreamRest {
        let end = self.end(tail).to_vec();
        match self.staged.commit(CommitMode::NoClobber).await {
            Err(failed) => lost(failed.error),
            Ok(()) => StreamRest::Spilled(SpilledStream {
                path: self.path,
                extent: self.extent,
                tail: end,
            }),
        }
    }
}

/// A stream's file could not be kept, as `error` classifies it.
fn lost(error: OsError) -> StreamRest {
    StreamRest::Lost(Fault::Os(OsError {
        detail: None,
        ..error
    }))
}

/// A byte stream decoded to text as it arrives: an invalid sequence becomes U+FFFD,
/// and one a read cut short waits for its rest.
#[derive(Default)]
struct LossyText(Vec<u8>);

impl LossyText {
    fn push<'a>(&mut self, bytes: &'a [u8]) -> Cow<'a, str> {
        let pending = &mut self.0;
        if pending.is_empty()
            && let Ok(valid) = str::from_utf8(bytes)
        {
            return Cow::Borrowed(valid);
        }
        pending.extend_from_slice(bytes);
        let mut text = String::with_capacity(pending.len());
        let mut consumed = 0;
        while consumed < pending.len() {
            match std::str::from_utf8(&pending[consumed..]) {
                Ok(valid) => {
                    text.push_str(valid);
                    consumed = pending.len();
                }
                Err(error) => {
                    let end = consumed + error.valid_up_to();
                    text.push_str(&String::from_utf8_lossy(&pending[consumed..end]));
                    consumed = end;
                    match error.error_len() {
                        Some(length) => {
                            text.push('\u{fffd}');
                            consumed += length;
                        }
                        None => break,
                    }
                }
            }
        }
        pending.drain(..consumed);
        Cow::Owned(text)
    }

    /// The text of a sequence the stream's end cut short.
    fn finish(self) -> String {
        String::from_utf8_lossy(&self.0).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_matches_lossy_utf8_at_every_chunk_boundary() {
        let corpus: &[&[u8]] = &[
            b"",
            b"plain\ntext",
            b"0012\x00\xff\n3",
            "aé€🦀z".as_bytes(),
            b"\xff\xc0\xaf\xed\xa0\x80\xf4\x90\x80\x80",
            b"a\xe2x\x82b\xf0\x9f",
            b"\xc2",
            b"\xe2\x82",
            b"\xf0\x9f\xa6",
        ];
        let decoded = |chunks: &[&[u8]]| {
            let mut decoder = LossyText::default();
            let text: String = chunks.iter().map(|chunk| decoder.push(chunk)).collect();
            text + &decoder.finish()
        };
        for bytes in corpus {
            let expected = String::from_utf8_lossy(bytes);
            for split in 0..=bytes.len() {
                let (head, tail) = bytes.split_at(split);
                assert_eq!(
                    decoded(&[head, tail]),
                    expected,
                    "split {split} of {bytes:?}"
                );
            }
            let single: Vec<&[u8]> = bytes.chunks(1).collect();
            assert_eq!(decoded(&single), expected);
        }
    }

    /// The stdout of `local` past `inline` bytes, its events in `events`, its text so
    /// far in `output`.
    fn stream<'a>(
        local: &'a crate::local::Local,
        events: &'a Events<ExecEvent>,
        inline: u64,
        output: Output,
    ) -> Stream<'a> {
        Stream {
            pipe: Pipe::Stdout,
            inline,
            tail: 10,
            name: SpillName::unique(&"session", "stdout"),
            local,
            events,
            decoder: LossyText::default(),
            output,
        }
    }

    #[tokio::test]
    async fn spill_tails_keep_whole_characters_across_writes() {
        let root = tempfile::tempdir().unwrap();
        let local = crate::local::Local::new(root.path().to_owned())
            .spilling_in(Some(root.path().join("spills")));
        for tail in [0, 1, 4, 6, 11] {
            let (sender, mut reader) = tokio::sync::mpsc::channel(2);
            let events = Events::new(sender);
            let mut stream = stream(&local, &events, 5, Output::Sending(Vec::new()));
            stream.tail = tail;
            let mut whole = String::new();
            for chunk in ["001€\0\nfirst", "€", "🦀", "0123456789🦀", "\n", "z\n"] {
                stream.take(chunk.into()).await;
                whole.push_str(chunk);
                let Output::Spilling(spill) = &stream.output else {
                    panic!("expected a spill")
                };
                let start = whole.len().saturating_sub(tail as usize);
                let expected = &whole[whole.ceil_char_boundary(start)..];
                let ExecEvent::Latest { tail, .. } = stream.latest(spill) else {
                    unreachable!()
                };
                assert_eq!(tail.text, expected);
                let before = whole.strip_suffix(expected).unwrap();
                assert_eq!(
                    tail.offset,
                    before.rsplit('\n').next().unwrap().len() as u64
                );
            }
            assert!(
                matches!(reader.try_recv(), Ok(ExecEvent::Output { text, .. }) if text == "001")
            );
            let StreamRest::Spilled(saved) = stream.finish().await else {
                panic!("expected a spill")
            };
            assert_eq!(saved.extent, Extent::default().after(whole.as_bytes()));
            assert_eq!(
                std::fs::read(saved.path.native()).unwrap(),
                whole.as_bytes()
            );
        }
    }

    /// EOF reports the latest before the next interval, waiting even for a reader
    /// that has not taken the inline output yet.
    #[tokio::test]
    async fn eof_waits_to_report_a_spilled_stream_before_the_next_interval() {
        use crate::tests::bounded;
        let root = tempfile::tempdir().unwrap();
        let local = crate::local::Local::new(root.path().to_owned())
            .spilling_in(Some(root.path().join("spills")));
        let (sender, mut reader) = tokio::sync::mpsc::channel(1);
        let events = Events::new(sender);
        let mut stream = stream(&local, &events, 4, Output::Sending(Vec::new()));
        bounded(stream.take("123456789".into())).await;
        let mut ended = std::pin::pin!(stream.forward(tokio::io::empty(), Duration::MAX));
        assert!(futures_util::poll!(&mut ended).is_pending());
        assert!(matches!(reader.try_recv(), Ok(ExecEvent::Output { .. })));
        bounded(ended).await.unwrap();
        assert!(
            matches!(reader.try_recv(), Ok(ExecEvent::Latest { tail, .. })
            if tail.extent.bytes == 9 && tail.text == "123456789")
        );
    }

    /// A deadline drops a stream's reader while its file is starting or taking text.
    /// A file not yet started starts as the stream ends, with all of the stream; one
    /// taking text ends once that write has: kept with the text counted in it, or lost
    /// as the write failed.
    #[test]
    fn a_stream_dropped_while_its_file_takes_text_ends_as_that_write_does() {
        // A file starts on the one blocking thread, which the first case holds.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            use crate::tests::bounded;
            let root = tempfile::tempdir().unwrap();
            let spills = root.path().join("spills");
            let local = crate::local::Local::new(root.path().to_owned()).spilling_in(Some(spills));
            let (events, _events) = tokio::sync::mpsc::channel(1);
            let events = Events::new(events);
            let mut starting = stream(&local, &events, 4, Output::Sending(Vec::new()));
            let (release, held) = std::sync::mpsc::channel::<()>();
            let _held = tokio::task::spawn_blocking(move || held.recv());
            {
                let taking = starting.take("123456789".into());
                tokio::pin!(taking);
                assert!(futures_util::poll!(taking).is_pending());
            }
            drop(release);
            let StreamRest::Spilled(spilled) = bounded(starting.finish()).await else {
                panic!("the stream is kept")
            };
            assert_eq!(std::fs::read(spilled.path.native()).unwrap(), b"123456789");

            // More than a pipe holds: its write waits for the pipe's reader.
            let text = "line\n".repeat(1 << 18);
            for kept in [true, false] {
                let (reader, writer) = std::io::pipe().unwrap();
                let file = std::fs::File::from(std::os::fd::OwnedFd::from(writer));
                let path = root.path().join(format!("stdout-{kept}"));
                let spill = Spill {
                    staged: StagedWriter::writing_to(file, &path),
                    path: skyhook_base::path::TargetPath::new(path.to_str().unwrap()),
                    extent: Extent::default(),
                    offset: 0,
                    tail: Vec::new(),
                };
                let mut stream = stream(&local, &events, 0, Output::Spilling(spill));
                {
                    let taking = stream.take(text.as_str().into());
                    tokio::pin!(taking);
                    assert!(futures_util::poll!(taking).is_pending());
                }
                if kept {
                    let read = std::thread::spawn(move || std::io::read_to_string(reader));
                    let StreamRest::Spilled(spilled) = bounded(stream.finish()).await else {
                        panic!("the stream is kept")
                    };
                    assert_eq!(read.join().unwrap().unwrap(), text);
                    assert_eq!(spilled.extent, Extent::default().after(text.as_bytes()));
                    assert_eq!(spilled.tail, b"line\nline\n");
                } else {
                    drop(reader);
                    let StreamRest::Lost(Fault::Os(error)) = bounded(stream.finish()).await else {
                        panic!("the stream is lost")
                    };
                    assert_eq!(error.kind, skyhook_base::failure::IoKind::BrokenPipe);
                }
            }
        });
    }
}
