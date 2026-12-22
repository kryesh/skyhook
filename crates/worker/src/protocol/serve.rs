//! Serving one connection's operations on this machine: the handshake, every call
//! with its flow-controlled events and input, and the connection's end.
use std::collections::HashMap;

use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    sync::{mpsc, oneshot},
    task::JoinSet,
};

use super::{
    CallId, Calls, Carried, ClientFrame, FrameReader, Outbox, PREAMBLE, Set, Violation,
    WorkerFrame, encoded_bytes,
    flow::{Credits, QUEUE},
    write_frame,
};
use crate::{
    local::Local,
    op::{CHUNK_BYTES, Events, Input},
    target::Settings,
};
use skyhook_base::path::Resolution;

/// Why a served connection failed.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Violation(#[from] Violation),
    /// A call's task panicked.
    #[error(transparent)]
    Task(#[from] tokio::task::JoinError),
}

/// How a served connection ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// The client ended it.
    Requested,
    /// The client never did: it went away, or the worker refused it at the handshake.
    Unrequested,
}

/// Serve one connection that carries `S` over `input` and `output` under `settings`, on
/// the machine `machine` makes of this one as `settings` open it. Its calls end with it
/// however it ends; nothing outlives it.
pub async fn serve<S: Set>(
    mut input: impl AsyncRead + Unpin + Send + 'static,
    mut output: impl AsyncWrite + Unpin + Send + 'static,
    settings: Settings,
    machine: impl FnOnce(Local) -> S::Machine + Send + 'static,
) -> Result<Ended, ServeError> {
    let own = S::VERSION;
    output.write_all(PREAMBLE).await?;
    output.write_u32(own).await?;
    output.flush().await?;
    match input.read_u32().await {
        Ok(peer) if peer == own => {}
        Ok(peer) => return Err(Violation::Version { peer, own }.into()),
        Err(departed) if departed.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Ok(Ended::Unrequested);
        }
        Err(error) => return Err(error.into()),
    }
    let mut input = FrameReader::new(input, Calls::Peer);
    // Opening the workspace and reading the machine's facts can both wait on files.
    let open = move || {
        let machine = machine(Local::open(&settings)?);
        let facts = machine.as_ref().facts();
        Ok((machine, facts))
    };
    let (machine, facts) = match skyhook_base::blocking(open).await {
        Ok(opened) => opened,
        Err(error) => {
            write_frame(&mut output, &WorkerFrame::<S>::Refused(error)).await?;
            return Ok(Ended::Unrequested);
        }
    };
    write_frame(&mut output, &WorkerFrame::<S>::Ready(facts)).await?;
    let (outbox, writer) = Outbox::new();
    let mut connection = Connection::<S> {
        machine,
        outbox,
        calls: HashMap::new(),
        tasks: JoinSet::new(),
    };
    let writing = writer.spawn(output);
    tokio::pin!(writing);
    // The writer outlasts the connection's outbox unless it fails, and a connection
    // that can answer nothing more stops as one whose client departed does.
    let served = tokio::select! {
        ended = connection.run(&mut input) => Ok(ended),
        Err(failed) = &mut writing => Err(failed),
    };
    connection.stop().await;
    let ended = served?;
    if let Ok(Ended::Requested) = ended {
        connection.outbox.send(WorkerFrame::Ended);
    }
    drop(connection);
    writing.await?;
    ended
}

/// How long a process that served its standard streams waits for its runtime's threads
/// as it exits: its connection has already waited for its calls' blocking work, but a
/// read of its standard input cannot be cancelled.
pub const EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

pub async fn serve_standard_streams<S: Set>(
    root: String,
    machine: impl FnOnce(Local) -> S::Machine + Send + 'static,
) -> Result<Ended, ServeError> {
    let settings = Settings {
        authorization_root: root,
    };
    serve::<S>(tokio::io::stdin(), tokio::io::stdout(), settings, machine).await
}

struct Connection<S: Set> {
    machine: S::Machine,
    outbox: Outbox<WorkerFrame<S>>,
    calls: HashMap<CallId, Slot>,
    tasks: JoinSet<CallId>,
}

/// A call in progress. Dropping it stops the call.
struct Slot {
    task: tokio::task::AbortHandle,
    input: mpsc::Sender<Option<Vec<u8>>>,
    credits: Credits,
    /// Resumes a held contained call.
    resume: Option<oneshot::Sender<()>>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl<S: Set> Connection<S> {
    /// End every call, once its task, and with it its operation, has been dropped,
    /// the blocking work its operation started has stopped or finished, the processes
    /// its operations started are killed and the shells they opened deleted.
    async fn stop(&mut self) {
        // A task still in its last poll could send an input error as the call's
        // answer over a half-open stream. Stop it before closing its input, but
        // close the input before waiting for blocking readers to finish.
        self.tasks.shutdown().await;
        self.calls.clear();
        self.machine.as_ref().work().finished().await;
    }

    async fn run<R: AsyncRead + Unpin>(
        &mut self,
        input: &mut FrameReader<R>,
    ) -> Result<Ended, ServeError> {
        loop {
            let frame = tokio::select! {
                biased;
                frame = input.next::<ClientFrame<S>>() => frame?,
                finished = self.tasks.join_next(), if !self.tasks.is_empty() => {
                    match finished.expect("nonempty call set") {
                        Ok(id) => {
                            self.calls.remove(&id);
                        }
                        // A Cancel dropped the call's slot, which aborted it.
                        Err(error) if error.is_cancelled() => {}
                        Err(panicked) => return Err(panicked.into()),
                    }
                    continue;
                }
            };
            match frame {
                None => return Ok(Ended::Unrequested),
                Some(ClientFrame::End) => return Ok(Ended::Requested),
                Some(frame) => self.handle(frame)?,
            }
        }
    }

    fn handle(&mut self, frame: ClientFrame<S>) -> Result<(), ServeError> {
        match frame {
            ClientFrame::Call { id, op, contained } => self.start(id, contained, op)?,
            ClientFrame::Resume { id } => {
                if let Some(slot) = self.calls.get_mut(&id)
                    && let Some(resume) = slot.resume.take()
                {
                    let _ = resume.send(());
                }
            }
            ClientFrame::Input { id, data } => {
                if data.len() > CHUNK_BYTES {
                    return Err(Violation::OversizedInput.into());
                }
                // A call that stopped taking input, or ended, discards it.
                if let Some(slot) = self.calls.get(&id)
                    && let Err(mpsc::error::TrySendError::Full(_)) = slot.input.try_send(Some(data))
                {
                    return Err(Violation::InputOverflow.into());
                }
            }
            ClientFrame::InputEnd { id } => {
                if let Some(slot) = self.calls.get(&id) {
                    let _ = slot.input.try_send(None);
                }
            }
            ClientFrame::EventAck { id } => {
                if let Some(slot) = self.calls.get(&id)
                    && !slot.credits.acknowledge()
                {
                    return Err(Violation::EventCredit.into());
                }
            }
            ClientFrame::Cancel { id } => {
                self.calls.remove(&id);
            }
            ClientFrame::End => unreachable!("handled by the connection loop"),
        }
        Ok(())
    }

    /// Start call `id` performing `op`, contained in the root when its `paths` are
    /// given: performed at once if they all resolve inside it, else once resumed.
    fn start(
        &mut self,
        id: CallId,
        paths: Option<crate::op::Resolve>,
        mut op: Box<S::Op>,
    ) -> Result<(), ServeError> {
        if self.calls.contains_key(&id) {
            return Err(Violation::DuplicateCall(id).into());
        }
        // Each resolution takes the place of the path it resolved, which its op names
        // in the same place.
        let requested = paths
            .iter()
            .flat_map(|paths| paths.paths.iter().map(|(path, _)| path));
        if paths.is_some()
            && !S::paths(&mut op)
                .into_iter()
                .map(|path| &*path)
                .eq(requested)
        {
            return Err(Violation::ContainedPaths(id).into());
        }
        let (input, received) = mpsc::channel(QUEUE);
        let credits = Credits::default();
        let (resume, resumed) = oneshot::channel();
        let call = Call {
            id,
            outbox: self.outbox.clone(),
            credits: credits.clone(),
            input: received,
        };
        let machine = self.machine.clone();
        let work = self.machine.as_ref().work();
        let task = self.tasks.spawn(work.scope(async move {
            if let Some(paths) = paths {
                let resolved = paths.resolve(machine.as_ref()).await;
                let inside = (resolved.iter()).all(|resolved| {
                    matches!(&resolved.resolution, Ok(Resolution::Resolved(path)) if !path.outside)
                });
                skyhook_base::path::Resolved::place(&resolved, S::paths(&mut op));
                let landed = match inside {
                    true => WorkerFrame::Performing { id, resolved },
                    false => WorkerFrame::Held { id, resolved },
                };
                call.outbox.send(landed);
                if !inside && resumed.await.is_err() {
                    return id;
                }
            }
            S::serve(*op, &machine, call).await;
            id
        }));
        let slot = Slot {
            task,
            input,
            credits,
            resume: Some(resume),
        };
        self.calls.insert(id, slot);
        Ok(())
    }
}

/// One call's side of a connection that carries `S`: its frames out and its input in.
pub struct Call<S: Set> {
    id: CallId,
    outbox: Outbox<WorkerFrame<S>>,
    credits: Credits,
    input: mpsc::Receiver<Option<Vec<u8>>>,
}

impl<S: Set> Call<S> {
    /// Perform `operation` on `on` within this call's task, so that the call's end is
    /// the operation's, its events sent in frames taking one credit each, then send
    /// its end.
    pub async fn run<O: Carried<S>>(self, mut operation: O, on: &O::On) {
        let Self {
            id,
            outbox,
            credits,
            input,
        } = self;
        if let Some(slot) = operation.input() {
            *slot = Input::new(input_reader(id, input, outbox.clone()));
        }
        let (sender, mut events) = mpsc::channel(crate::local::EVENTS);
        let perform = operation.perform(on, Events::new(sender));
        let forward = async {
            let mut next = None;
            while let Some(first) = match next.take() {
                None => events.recv().await.map(measured),
                event => event,
            } {
                credits.take().await;
                // Events queued while the credit was awaited share its frame.
                let batch = gather(first, &mut events, &mut next);
                outbox.send_events::<O>(id, batch).await;
            }
        };
        let (answer, ()) = tokio::join!(perform, forward);
        let outcome = O::into_outcome(answer);
        outbox.send(WorkerFrame::Done { id, outcome });
    }
}

fn measured<E: serde::Serialize>(event: E) -> (E, usize) {
    let bytes = encoded_bytes(&event);
    (event, bytes)
}

/// `first` and the events already queued behind it, up to a chunk's bytes. Keep the
/// next frame's first event with its size so no event is measured twice.
fn gather<E: serde::Serialize>(
    (first, mut bytes): (E, usize),
    events: &mut mpsc::Receiver<E>,
    next: &mut Option<(E, usize)>,
) -> (Vec<E>, usize) {
    let mut batch = vec![first];
    while let Ok((event, length)) = events.try_recv().map(measured) {
        if bytes + length > CHUNK_BYTES {
            *next = Some((event, length));
            break;
        }
        batch.push(event);
        bytes += length;
    }
    (batch, bytes)
}

/// The call's input as it arrives, each chunk acknowledged as it is taken so the
/// client may send another. It ends only where the client says so: a call dropped first,
/// as a cancelled or cut one is, fails its read, so nothing that takes the input, a
/// write's commit among them, mistakes what arrived for the whole of it.
fn input_reader<S: Set>(
    id: CallId,
    input: mpsc::Receiver<Option<Vec<u8>>>,
    outbox: Outbox<WorkerFrame<S>>,
) -> impl AsyncRead + Send + 'static {
    let chunks = futures_util::stream::unfold(Some(input), move |input| {
        let outbox = outbox.clone();
        async move {
            let mut input = input?;
            match input.recv().await {
                Some(Some(data)) => {
                    outbox.acknowledge(WorkerFrame::InputAck { id });
                    Some((
                        Ok::<_, std::io::Error>(bytes::Bytes::from(data)),
                        Some(input),
                    ))
                }
                Some(None) => None,
                None => Some((Err(std::io::ErrorKind::UnexpectedEof.into()), None)),
            }
        }
    });
    tokio_util::io::StreamReader::new(Box::pin(chunks))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        op::{Exec, ExecEvent, PathKind, Program, Resolve},
        protocol::{EventFrame, Operations, VERSION, Wire, tests::call_id},
        target::SettingsError,
        tests::bounded,
    };
    use skyhook_base::path::Resolution;
    use skyhook_base::path::TargetPath;
    use std::assert_matches;

    pub(crate) type Served = tokio::task::JoinHandle<Result<Ended, ServeError>>;

    /// A client's end of a connection: the frames it receives, and where it sends,
    /// each closed by its own drop.
    pub(crate) struct Peer {
        pub(crate) frames: FrameReader<tokio::io::DuplexStream>,
        pub(crate) sent: tokio::io::DuplexStream,
    }

    /// A client's end of a connection served under `settings`, the worker's preamble
    /// and version read and not yet answered.
    async fn opened(settings: Settings) -> (Peer, Served) {
        let (sent, input) = tokio::io::duplex(64 * 1024);
        let (output, mut frames) = tokio::io::duplex(64 * 1024);
        let served = tokio::spawn(serve::<Operations>(input, output, settings, Local::from));
        let preamble = &mut [0; PREAMBLE.len()];
        bounded(frames.read_exact(preamble)).await.unwrap();
        assert_eq!(preamble, PREAMBLE);
        assert_eq!(bounded(frames.read_u32()).await.unwrap(), VERSION);
        let frames = FrameReader::new(frames, Calls::Peer);
        (Peer { frames, sent }, served)
    }

    /// A client's end of a connection served under `settings`, answered with this
    /// version: the worker's next frame is its handshake's answer.
    pub(crate) async fn connect(settings: Settings) -> (Peer, Served) {
        let (mut client, served) = opened(settings).await;
        client.sent.write_u32(VERSION).await.unwrap();
        (client, served)
    }

    fn settings(root: &std::path::Path) -> Settings {
        Settings {
            authorization_root: root.to_str().unwrap().to_owned(),
        }
    }

    pub(crate) async fn send(client: &mut Peer, frame: ClientFrame) {
        write_frame(&mut client.sent, &frame).await.unwrap();
    }

    /// Start call `id` performing `operation`.
    pub(crate) async fn call(client: &mut Peer, id: CallId, operation: impl Wire) {
        let (op, contained) = (Box::new(operation.into_op()), None);
        send(client, ClientFrame::Call { id, op, contained }).await;
    }

    pub(crate) async fn receive(client: &mut Peer) -> Option<WorkerFrame> {
        bounded(client.frames.next()).await.unwrap()
    }

    async fn ended(served: Served) -> Ended {
        bounded(served).await.unwrap().unwrap()
    }

    /// A client of another version fails the connection with the version it stated,
    /// and is sent no frame. One of this version is refused settings the worker cannot
    /// use, and one that departs before it answers never ended the connection.
    #[tokio::test]
    async fn handshakes_refuse_another_version_and_unusable_settings() {
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let usable = settings(&root);
        let (mut client, served) = opened(usable.clone()).await;
        let other = VERSION + 1;
        client.sent.write_u32(other).await.unwrap();
        assert_matches!(
            bounded(served).await.unwrap(),
            Err(ServeError::Violation(Violation::Version { peer, own }))
                if (peer, own) == (other, VERSION)
        );
        assert_matches!(receive(&mut client).await, None);

        let missing = root.join("missing");
        let (mut client, served) = connect(settings(&missing)).await;
        assert_matches!(
            receive(&mut client).await,
            Some(WorkerFrame::Refused(SettingsError::AuthorizationRoot { path, .. }))
                if path == missing.to_str().unwrap()
        );
        assert_eq!(ended(served).await, Ended::Unrequested);

        let (client, served) = opened(usable).await;
        drop(client);
        assert_eq!(ended(served).await, Ended::Unrequested);
    }

    /// A second connection can finish its handshake while the first is still waiting
    /// on this machine, even on a single async worker.
    #[tokio::test]
    async fn a_slow_machine_open_does_not_hold_up_another_handshake() {
        let root = tempfile::tempdir().unwrap();
        let (opening, started) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let slow = move |local| {
            opening.send(()).unwrap();
            held.recv_timeout(std::time::Duration::from_secs(20))
                .unwrap();
            local
        };
        let input = std::io::Cursor::new(VERSION.to_be_bytes());
        let first = serve::<Operations>(input, tokio::io::sink(), settings(root.path()), slow);
        let first = tokio::spawn(first);
        bounded(started).await.unwrap();
        let (mut client, second) = connect(settings(root.path())).await;
        assert_matches!(receive(&mut client).await, Some(WorkerFrame::Ready(_)));
        release.send(()).unwrap();
        drop(client);
        assert_eq!(ended(first).await, Ended::Unrequested);
        assert_eq!(ended(second).await, Ended::Unrequested);
    }

    /// A call answers with its own operation's end, and the connection ends when
    /// the client ends it, or when the client departs.
    #[tokio::test]
    async fn calls_answer_their_operation_until_the_connection_ends() {
        let root = tempfile::tempdir().unwrap();
        let root = crate::fs::canonical(root.path()).unwrap();
        std::fs::write(root.join("file"), b"").unwrap();
        let text = root.to_str().unwrap();
        let file = TargetPath::new(root.join("file").to_str().unwrap());
        for requested in [true, false] {
            let (mut client, served) = connect(settings(&root)).await;
            let Some(WorkerFrame::Ready(facts)) = receive(&mut client).await else {
                panic!("expected the worker to be ready");
            };
            assert_eq!(facts.authorization_root, TargetPath::new(text));
            let resolve = Resolve {
                workspace: TargetPath::new(text),
                paths: vec![("file".into(), PathKind::Existing)],
            };
            let id = call_id(1);
            call(&mut client, id, resolve).await;
            let Some(WorkerFrame::Done { id: done, outcome }) = receive(&mut client).await else {
                panic!("expected the call's end");
            };
            assert_eq!(done, id);
            let Some(Ok(resolved)) = Resolve::answer(outcome) else {
                panic!("expected the resolve's answer");
            };
            assert_matches!(
                &resolved[..],
                [resolved] if matches!(&resolved.resolution,
                    Ok(Resolution::Resolved(path)) if path.path == file)
            );
            let expected = match requested {
                true => {
                    send(&mut client, ClientFrame::End).await;
                    assert_matches!(receive(&mut client).await, Some(WorkerFrame::Ended));
                    Ended::Requested
                }
                false => {
                    drop(client);
                    Ended::Unrequested
                }
            };
            assert_eq!(ended(served).await, expected);
        }
    }

    /// A connection ends its calls' processes before it has ended: a process still
    /// running has been killed by the time the client reads `Ended`, and by the time a
    /// connection whose output failed, its input still open, has stopped serving.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_connection_ends_once_its_calls_processes_are_killed() {
        let field = |status: &str, name: &str| {
            let line = status.lines().find_map(|line| line.strip_prefix(name));
            line.unwrap_or_default().trim().to_owned()
        };
        // Asleep in `sleep` with no kill pending, as no killed process ever is again.
        let running = move |pid: &str| {
            let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
                return false;
            };
            let kill = 1_u64 << (libc::SIGKILL - 1);
            let pending = ["SigPnd:", "ShdPnd:"].into_iter().any(|name| {
                u64::from_str_radix(&field(&status, name), 16).is_ok_and(|mask| mask & kill != 0)
            });
            field(&status, "Name:") == "sleep"
                && field(&status, "State:").starts_with('S')
                && !pending
        };
        let root = tempfile::tempdir().unwrap();
        let root = crate::fs::canonical(root.path()).unwrap();
        let text = root.to_str().unwrap();
        for requested in [true, false] {
            let (mut client, served) = connect(settings(&root)).await;
            assert_matches!(receive(&mut client).await, Some(WorkerFrame::Ready(_)));
            let exec = Exec {
                program: Program::Shell("echo $$; exec sleep 60".into()),
                cwd: TargetPath::new(text),
                env: Default::default(),
                timeout: None,
                spill: crate::op::tests::never_spilled(),
            };
            call(&mut client, call_id(1), exec).await;
            let mut output = String::new();
            let pid = loop {
                let Some(WorkerFrame::Events {
                    events: EventFrame::Exec(events),
                    ..
                }) = receive(&mut client).await
                else {
                    panic!("expected the process's events");
                };
                for event in events {
                    if let ExecEvent::Output { text, .. } = event {
                        output += &text;
                    }
                }
                if let Some(pid) = output
                    .lines()
                    .last()
                    .filter(|pid| pid.parse::<u32>().is_ok())
                {
                    break pid.to_owned();
                }
            };
            bounded(async {
                while !running(&pid) {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            if !requested {
                let Peer { frames, mut sent } = client;
                drop(frames);
                // Answering another call is what finds the output closed.
                let segments = vec![TargetPath::new(text)];
                let op = Box::new(crate::op::Workspace { segments }.into_op());
                let (id, contained) = (call_id(2), None);
                let answered: ClientFrame = ClientFrame::Call { id, op, contained };
                write_frame(&mut sent, &answered).await.unwrap();
                assert_matches!(bounded(served).await.unwrap(), Err(ServeError::Io(_)));
                assert!(!running(&pid), "a process outlived its connection");
                continue;
            }
            // A task of its own reads the end, as a client on this runtime would, so
            // the tasks queued before it are not all run first.
            let ending = tokio::spawn(async move {
                send(&mut client, ClientFrame::End).await;
                assert_matches!(receive(&mut client).await, Some(WorkerFrame::Ended));
                running(&pid)
            });
            assert!(
                !bounded(ending).await.unwrap(),
                "a process outlived its connection's end"
            );
            assert_eq!(ended(served).await, Ended::Requested);
        }
    }

    /// A connection acknowledges its end once the blocking work its calls started has
    /// returned, even a call's whose task the end dropped: a tree it was removing is
    /// gone by the time the client reads `Ended`, never left part removed.
    #[tokio::test]
    async fn an_end_is_acknowledged_once_its_calls_blocking_work_has_returned() {
        let root = tempfile::tempdir().unwrap();
        let root = crate::fs::canonical(root.path()).unwrap();
        let tree = root.join("tree");
        for directory in 0..40 {
            let directory = tree.join(directory.to_string());
            std::fs::create_dir_all(&directory).unwrap();
            for file in 0..100 {
                std::fs::write(directory.join(file.to_string()), b"").unwrap();
            }
        }
        let (mut client, served) = connect(settings(&root)).await;
        assert_matches!(receive(&mut client).await, Some(WorkerFrame::Ready(_)));
        let remove = crate::op::Remove {
            path: TargetPath::new(tree.to_str().unwrap()),
            recursive: true,
        };
        call(&mut client, call_id(1), remove).await;
        // The removal has begun once one of the tree's directories is gone.
        let listed = || std::fs::read_dir(&tree).map_or(0, Iterator::count);
        bounded(async {
            while listed() == 40 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        send(&mut client, ClientFrame::End).await;
        while !matches!(
            receive(&mut client).await.expect("the end is acknowledged"),
            WorkerFrame::Ended
        ) {}
        assert!(!tree.exists(), "the removal outlived its connection's end");
        assert_eq!(ended(served).await, Ended::Requested);
    }

    /// A contained call performs on its paths' resolutions at once only when every one
    /// resolved inside the root. One leaving it, as spelled, by `..` or through a link,
    /// is held with the resolution, performing nothing until it is resumed, then on
    /// that resolution, or never once cancelled. One whose operation names another path
    /// than it resolves fails the connection, performing nothing.
    #[tokio::test]
    async fn contained_calls_perform_inside_the_root_or_once_resumed() {
        use crate::op::{Content, Write, Written};
        use skyhook_base::path::Resolved;
        let base = tempfile::tempdir().unwrap();
        let base = crate::fs::canonical(base.path()).unwrap();
        let (root, outside) = (base.join("root"), base.join("outside"));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let (mut client, served) = connect(settings(&root)).await;
        assert_matches!(receive(&mut client).await, Some(WorkerFrame::Ready(_)));
        // Call `id` writing `named`, resolving `requested`.
        let contained = |id, named: &str, requested: &str| {
            let write = Write {
                path: named.into(),
                content: Content::Inline(b"written".to_vec()),
                mode: None,
                expected: None,
            };
            let paths = Resolve {
                workspace: TargetPath::new(root.to_str().unwrap()),
                paths: vec![(requested.into(), PathKind::Writable)],
            };
            let (op, contained) = (Box::new(write.into_op()), Some(paths));
            ClientFrame::Call { id, op, contained }
        };
        let escaping = outside.join("spelled");
        for (number, requested, resumed) in [
            (1, "missing/new", None),
            (2, escaping.to_str().unwrap(), Some(true)),
            (3, "../outside/parent", Some(false)),
            (4, "link/linked", Some(true)),
        ] {
            let id = call_id(number);
            send(&mut client, contained(id, requested, requested)).await;
            let resolved = match (receive(&mut client).await, resumed) {
                (Some(WorkerFrame::Performing { resolved, .. }), None) => resolved,
                (Some(WorkerFrame::Held { resolved, .. }), Some(_)) => resolved,
                (other, _) => panic!("{requested}: {other:?}"),
            };
            let [
                Resolved {
                    resolution: Ok(Resolution::Resolved(path)),
                    ..
                },
            ] = &resolved[..]
            else {
                panic!("{requested} resolved as {resolved:?}");
            };
            let written = std::path::Path::new(path.path.as_str());
            assert_eq!(path.outside, resumed.is_some(), "{requested}");
            match resumed {
                Some(true) => {
                    assert!(
                        !written.exists(),
                        "{requested} was written before it resumed"
                    );
                    send(&mut client, ClientFrame::Resume { id }).await;
                }
                Some(false) => send(&mut client, ClientFrame::Cancel { id }).await,
                None => {}
            }
            if resumed == Some(false) {
                continue;
            }
            let Some(WorkerFrame::Done { outcome, .. }) = receive(&mut client).await else {
                panic!("expected {requested}'s end");
            };
            assert_matches!(Write::answer(outcome), Some(Ok(Written { bytes: 7 })));
            assert_eq!(std::fs::read(written).unwrap(), b"written");
        }
        let id = call_id(5);
        send(&mut client, contained(id, "named", "resolved")).await;
        assert_matches!(
            bounded(served).await.unwrap(),
            Err(ServeError::Violation(Violation::ContainedPaths(failed))) if failed == id
        );
        for unwritten in [
            outside.join("parent"),
            root.join("named"),
            root.join("resolved"),
        ] {
            assert!(!unwritten.exists(), "{unwritten:?} was written");
        }
    }

    /// A frame takes the events already queued while they fit in a chunk's bytes,
    /// in order; an event that alone passes the bound still has a frame of its own.
    #[test]
    fn frames_gather_queued_events_up_to_a_chunk() {
        let (sender, mut queued) = mpsc::channel(8);
        let large = "x".repeat(CHUNK_BYTES);
        for event in ["a", "b", &large, "c"] {
            sender.try_send(event.to_owned()).unwrap();
        }
        drop(sender);
        let mut frames = Vec::new();
        let mut next = None;
        while let Some(first) = next.take().or_else(|| queued.try_recv().ok().map(measured)) {
            let (batch, bytes) = gather(first, &mut queued, &mut next);
            assert_eq!(bytes, batch.iter().map(encoded_bytes).sum::<usize>());
            frames.push(batch);
        }
        assert_eq!(frames, [vec!["a", "b"], vec![&large[..]], vec!["c"]]);
    }

    /// A call's input ends where its client ends it; one whose call is dropped first, as
    /// a cancelled or cut call's is, fails its read after what arrived, so what arrived is
    /// never taken for the whole of it.
    #[tokio::test]
    async fn an_input_ends_only_where_its_client_ends_it() {
        use tokio::io::AsyncReadExt as _;
        let (outbox, _writer) = Outbox::<WorkerFrame<Operations>>::new();
        for ended in [true, false] {
            let (sent, received) = mpsc::channel(QUEUE);
            sent.try_send(Some(b"partial".to_vec())).unwrap();
            if ended {
                sent.try_send(None).unwrap();
            }
            drop(sent);
            let mut input = input_reader(call_id(1), received, outbox.clone());
            let mut read = Vec::new();
            let result = bounded(input.read_to_end(&mut read)).await;
            assert_eq!(read, b"partial");
            match ended {
                true => assert_eq!(result.unwrap(), 7),
                false => {
                    assert_matches!(result, Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof)
                }
            }
        }
    }

    /// Cancelling a running call stops only that call: the next call on the
    /// connection is answered, and the connection ends when the client ends it.
    #[tokio::test]
    async fn a_cancelled_call_leaves_the_connection_serving() {
        let root = tempfile::tempdir().unwrap();
        let root = crate::fs::canonical(root.path()).unwrap();
        let text = root.to_str().unwrap();
        let (mut client, served) = connect(settings(&root)).await;
        assert_matches!(receive(&mut client).await, Some(WorkerFrame::Ready(_)));
        let exec = Exec {
            program: Program::Shell("sleep 60".into()),
            cwd: TargetPath::new(text),
            env: Default::default(),
            timeout: None,
            spill: crate::op::tests::never_spilled(),
        };
        let running = call_id(1);
        call(&mut client, running, exec).await;
        assert_matches!(
            receive(&mut client).await,
            Some(WorkerFrame::Events { id, events: EventFrame::Exec(events) })
                if id == running && matches!(events[..], [ExecEvent::Started])
        );
        send(&mut client, ClientFrame::Cancel { id: running }).await;
        let resolve = Resolve {
            workspace: TargetPath::new(text),
            paths: vec![(".".into(), PathKind::Existing)],
        };
        let next = call_id(2);
        call(&mut client, next, resolve).await;
        let Some(WorkerFrame::Done { id, outcome }) = receive(&mut client).await else {
            panic!("expected the next call's end");
        };
        assert_eq!(id, next);
        assert_matches!(Resolve::answer(outcome), Some(Ok(_)));
        send(&mut client, ClientFrame::End).await;
        assert_matches!(receive(&mut client).await, Some(WorkerFrame::Ended));
        assert_eq!(ended(served).await, Ended::Requested);
    }
}
