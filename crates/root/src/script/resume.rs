//! Each attachment carries two ordered streams. Their cursors count complete
//! chunks, never partial physical frames. Both senders keep one unacknowledged
//! window. Reattaching exchanges receive cursors before sending further data.

use std::{
    collections::{HashMap, VecDeque},
    io,
    sync::{Arc, Mutex, Weak},
};

use bytes::Bytes;
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use skyhook_base::{
    Work,
    job::{ScriptId, ScriptLeases},
};
use skyhook_worker::{
    local::Local,
    op::{CHUNK_BYTES, Events, Input, Operation},
    protocol::flow::WINDOW,
};
use tokio::{
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot, watch},
};
use tokio_util::{io::StreamReader, sync::CancellationToken};

use super::{Chunk, Root, Script};

#[derive(Debug, Deserialize, Serialize)]
pub struct Attach {
    pub id: ScriptId,
    pub reconcile: Option<ScriptLeases>,
    pub session: String,
    pub generation: u64,
    pub received: u64,
    /// Kept until the first acknowledgement of starting, which itself can be lost.
    pub start: Option<Arc<Script>>,
    #[serde(with = "skyhook_worker::op::input")]
    pub input: Input,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum Frame {
    Ack(u64),
    Data(Arc<Chunk>),
}

/// Sliding window of chunks sent but not yet known to have arrived.
pub struct Window<T> {
    first: u64,
    pending: VecDeque<T>,
}

impl<T> Default for Window<T> {
    fn default() -> Self {
        Self {
            first: 0,
            pending: VecDeque::new(),
        }
    }
}

impl<T> Window<T> {
    pub fn full(&self) -> bool {
        self.pending.len() == WINDOW
    }

    pub fn push(&mut self, chunk: T) {
        self.pending.push_back(chunk);
    }

    pub fn pending(&self) -> impl Iterator<Item = &T> {
        self.pending.iter()
    }

    pub fn acknowledged(&self) -> u64 {
        self.first
    }

    pub fn acknowledge(&mut self, received: u64) -> io::Result<()> {
        if !(self.first..=self.first + self.pending.len() as u64).contains(&received) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.pending.drain(..(received - self.first) as usize);
        self.first = received;
        Ok(())
    }
}

const HEADER: usize = 12;
pub const PAYLOAD: usize = CHUNK_BYTES - HEADER;

/// Each packet acknowledges events. A nonempty payload carries one chunk
/// of callback replies. Cancellation is explicit, not a physical EOF.
pub async fn packet(
    writer: &mut (impl AsyncWrite + Unpin),
    received: u64,
    data: Option<&[u8]>,
) -> io::Result<()> {
    let mut header = [0u8; HEADER];
    header[..8].copy_from_slice(&received.to_be_bytes());
    let length = data.map_or(u32::MAX, |bytes| bytes.len() as u32);
    header[8..].copy_from_slice(&length.to_be_bytes());
    writer.write_all(&header).await?;
    if let Some(data) = data {
        writer.write_all(data).await?;
    }
    Ok(())
}

/// A daemon's table, shared by all its streams. The ordered control connection
/// supplies a whole live set, never deltas relative to a previous connection.
#[derive(Clone, Default)]
pub struct Scripts(Arc<Registry>);

#[derive(Default)]
struct Registry {
    table: Mutex<Table>,
    changed: watch::Sender<()>,
}

#[derive(Default)]
struct Table {
    through: Option<ScriptId>,
    runs: HashMap<ScriptId, Lease>,
}

struct Lease {
    session: String,
    state: State,
}

enum State {
    Starting,
    Running(Run),
    Draining,
}

type SharedStream = Arc<tokio::sync::Mutex<Stream>>;

struct Run {
    generation: u64,
    attached: CancellationToken,
    stream: SharedStream,
    cancel: CancellationToken,
    work: Work,
}

impl Root {
    /// Give a new root stream access to its daemon's retained scripts.
    pub fn with_scripts(mut self, scripts: Scripts) -> Self {
        Arc::get_mut(&mut self.0).expect("new root").scripts = Some(scripts);
        self
    }

    /// Wait for leases (even ones still starting) and local work that may
    /// still write the session's snapshots after the last lease was released.
    pub async fn script_writes_finished(&self, session: &str) {
        let Some(Scripts(registry)) = &self.0.scripts else {
            return;
        };
        let mut changed = registry.changed.subscribe();
        while registry
            .table
            .lock()
            .unwrap()
            .runs
            .values()
            .any(|lease| lease.session == session)
        {
            let _ = changed.changed().await;
        }
    }
}

impl Scripts {
    pub fn reconcile(&self, leases: ScriptLeases) {
        let mut table = self.0.table.lock().unwrap();
        self.update(&mut table, leases);
    }

    fn update(&self, table: &mut Table, leases: ScriptLeases) {
        let through = leases.through;
        if table
            .through
            .is_some_and(|last| last.server == through.server && last.number >= through.number)
        {
            return;
        }
        table.through = Some(through);
        table.runs.retain(|&id, lease| {
            if id.server == through.server
                && (id.number > through.number || leases.sessions.contains_key(&id.number))
            {
                return true;
            }
            match std::mem::replace(&mut lease.state, State::Draining) {
                State::Starting => return false,
                State::Running(run) => {
                    // Drop the event receiver before draining: the isolate can
                    // be blocked writing a full console queue while detached.
                    run.cancel.cancel();
                    drop(run.stream);
                    tokio::spawn(drain(Arc::downgrade(&self.0), id, run.work));
                }
                State::Draining => {}
            }
            true
        });
        for (number, session) in leases.sessions {
            table
                .runs
                .entry(ScriptId { number, ..through })
                .or_insert(Lease {
                    session,
                    state: State::Starting,
                });
        }
        self.0.changed.send_replace(());
    }

    fn attach(
        &self,
        root: &Root,
        request: &mut Attach,
    ) -> Result<(SharedStream, CancellationToken), String> {
        let id = request.id;
        let mut table = self.0.table.lock().unwrap();
        // A new script can arrive on a warm stream while control is down.
        // Through the last control watermark, absence means retired. A new
        // server retires the old server's entire namespace, even late starts.
        let mut through = table.through.ok_or("daemon not yet admitted")?;
        if through.server != id.server {
            return Err("previous server's script".into());
        }
        if let Some(newer) = request.reconcile.take()
            && newer.through.server == id.server
            && newer.through.number > through.number
        {
            through = newer.through;
            self.update(&mut table, newer);
        }
        let lease = match table.runs.entry(id) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) if id.number > through.number => entry
                .insert(Lease {
                    session: std::mem::take(&mut request.session),
                    state: State::Starting,
                }),
            _ => return Err("script lease expired".into()),
        };
        let start = request.start.take();
        if matches!(lease.state, State::Starting) {
            let start = start.ok_or("script lost on daemon")?;
            let script = Arc::into_inner(start).ok_or("shared script start")?;
            lease.state = State::Running(Run::start(root.as_ref(), script));
        }
        let State::Running(run) = &mut lease.state else {
            return Err("script lease expired".into());
        };
        if request.generation <= run.generation {
            return Err("obsolete script attachment".into());
        }
        run.generation = request.generation;
        run.attached.cancel();
        run.attached = run.cancel.child_token();
        Ok((run.stream.clone(), run.attached.clone()))
    }
}

async fn drain(registry: Weak<Registry>, id: ScriptId, work: Work) {
    work.finished().await;
    if let Some(registry) = registry.upgrade() {
        registry.table.lock().unwrap().runs.remove(&id);
        registry.changed.send_replace(());
    }
}

type End = Result<<Script as Operation>::End, String>;

struct Stream {
    events: mpsc::Receiver<Chunk>,
    replies: Option<mpsc::Sender<Bytes>>,
    accepted: u64,
    sent: Window<Arc<Chunk>>,
    finished: oneshot::Receiver<End>,
    terminal: Option<End>,
}

impl Run {
    fn start(local: &Local, mut script: Script) -> Self {
        // Reuse the resolved authority and spill placement, never the dying
        // connection's Work: its drain cannot depend on this isolate.
        let local = Local::new(local.authorization_root().to_owned())
            .spilling_in(local.spills().map(ToOwned::to_owned));
        let work = local.work().clone();
        let (replies, mut chunks) = mpsc::channel::<Bytes>(1);
        let replies_in = stream::poll_fn(move |cx| {
            chunks
                .poll_recv(cx)
                .map(|chunk| chunk.map(Ok::<_, io::Error>))
        });
        script.input = Input::new(StreamReader::new(replies_in));
        let (output, events) = mpsc::channel(1);
        let (end, finished) = oneshot::channel();
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        work.spawn_on(
            async move {
                let root = Root::from(local);
                let run = script.perform(&root, Events::new(output));
                if let Some(result) = stop.run_until_cancelled(run).await {
                    let _ = end.send(result);
                }
            },
            &tokio::runtime::Handle::current(),
        );
        let stream = Stream {
            events,
            replies: Some(replies),
            accepted: 0,
            sent: Window::default(),
            finished,
            terminal: None,
        };
        Self {
            generation: 0,
            attached: CancellationToken::new(),
            stream: Arc::new(tokio::sync::Mutex::new(stream)),
            cancel,
            work,
        }
    }
}

impl Operation for Attach {
    type On = Root;
    type Event = Frame;
    type End = <Script as Operation>::End;
    type Error = String;

    fn input(&mut self) -> Option<&mut Input> {
        Some(&mut self.input)
    }

    async fn perform(mut self, root: &Root, events: Events<Frame>) -> End {
        let scripts = root.0.scripts.as_ref().ok_or("not a daemon")?;
        let (stream, detached) = scripts.attach(root, &mut self)?;
        let transfer = async {
            let mut stream = stream.lock().await;
            let result = stream.transfer(self.received, self.input, events).await;
            result.map_err(|e| e.to_string())?
        };
        tokio::select! {
            biased;
            () = detached.cancelled() => Err("script attachment ended".into()),
            end = transfer => end,
        }
    }
}

impl Stream {
    async fn transfer(
        &mut self,
        received: u64,
        input: Input,
        events: Events<Frame>,
    ) -> io::Result<End> {
        self.sent.acknowledge(received)?;
        events.send(Frame::Ack(self.accepted)).await?;
        for chunk in self.sent.pending() {
            events.send(Frame::Data(chunk.clone())).await?;
        }
        if let Some(end) = &self.terminal {
            return Ok(end.clone());
        }
        // Preserve partial packets across polls, but discard them on detach.
        let mut packets = Box::pin(stream::try_unfold(
            input.into_reader(),
            |mut input| async move {
                let ack = input.read_u64().await?;
                let data = match input.read_u32().await? {
                    u32::MAX => None,
                    n if n as usize <= PAYLOAD => {
                        let mut bytes = vec![0; n as usize];
                        input.read_exact(&mut bytes).await?;
                        Some(Bytes::from(bytes))
                    }
                    _ => return Err(io::Error::from(io::ErrorKind::InvalidData)),
                };
                Ok(Some(((ack, data), input)))
            },
        ));
        // Keep reading acknowledgements when dispatch is itself waiting to
        // emit an event. Staged replies are unacknowledged (at most a window)
        // and can simply be forgotten on detach.
        let mut staged = VecDeque::new();
        loop {
            tokio::select! {
                packet = packets.next() => {
                    let (ack, data) = packet.unwrap()?;
                    self.sent.acknowledge(ack)?;
                    match data {
                        None => { self.replies.take(); }
                        Some(bytes) if !bytes.is_empty() => {
                            if staged.len() == WINDOW { return Err(io::ErrorKind::InvalidData.into()) }
                            staged.push_back(bytes);
                        }
                        _ => {}
                    }
                }
                slot = async { self.replies.clone().unwrap().reserve_owned().await },
                    if !staged.is_empty() && self.replies.is_some() => {
                    match slot {
                        Ok(slot) => {
                            slot.send(staged.pop_front().unwrap());
                            self.accepted += 1;
                            events.send(Frame::Ack(self.accepted)).await?;
                        }
                        Err(_) => { self.replies.take(); }
                    }
                }
                chunk = self.events.recv(), if !self.sent.full() => {
                    let Some(chunk) = chunk else {
                        let end = (&mut self.finished).await.map_err(io::Error::other)?;
                        self.terminal = Some(end.clone());
                        return Ok(end);
                    };
                    let chunk = Arc::new(chunk);
                    self.sent.push(chunk.clone());
                    events.send(Frame::Data(chunk)).await?;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        script::{Event, reply},
        tests::{bounded, root},
    };
    use futures_util::FutureExt;
    use skyhook_script::Finished;
    use tokio_util::io::simplex;

    const ID: ScriptId = ScriptId {
        server: [1; 16],
        number: 1,
    };

    fn leases(through: ScriptId) -> ScriptLeases {
        ScriptLeases {
            through,
            sessions: HashMap::new(),
        }
    }

    fn start(source: &str) -> Option<Arc<Script>> {
        let config =
            serde_json::json!({"builders":[],"terminal":[],"filename":skyhook_script::FILENAME});
        Some(Arc::new(Script {
            source: source.into(),
            config: config.to_string(),
            scope: None,
            input: Input::default(),
        }))
    }

    fn attach(
        root: &Root,
        generation: u64,
        received: u64,
        start: Option<Arc<Script>>,
    ) -> (skyhook_worker::op::Running<Attach, !>, simplex::Sender) {
        let (writer, reader) = simplex::new(CHUNK_BYTES);
        let call = Attach {
            id: ID,
            session: "s".into(),
            generation,
            received,
            start,
            reconcile: None,
            input: Input::new(reader),
        };
        (root.run(call), writer)
    }

    #[tokio::test]
    async fn reattachment_uses_both_cursors_and_keeps_the_terminal_answer() {
        let (root, _dir) = root();
        let scripts = Scripts::default();
        scripts.reconcile(leases(ScriptId { number: 0, ..ID }));
        let root = root.with_scripts(scripts.clone());
        let (mut first, _writer) = attach(&root, 1, 0, start("return (await receive()).length;"));
        assert!(matches!(bounded(first.event()).await, Some(Frame::Ack(0))));
        assert!(matches!(bounded(first.event()).await, Some(Frame::Data(_))));
        // Lost start acknowledgement and request. Starting again would use
        // the new body. An old delayed attachment cannot take over either.
        let (mut second, mut writer) = attach(&root, 3, 0, start("throw Error('replayed');"));
        assert!(matches!(bounded(second.event()).await, Some(Frame::Ack(0))));
        assert!(bounded(first.end()).await.unwrap().is_err());
        assert!(
            bounded(attach(&root, 2, 0, None).0.end())
                .await
                .unwrap()
                .is_err()
        );
        assert!(matches!(
            bounded(second.event()).await,
            Some(Frame::Data(_))
        ));
        let mut response = Vec::new();
        let body =
            serde_json::json!({"outcome":"ok","presented":{},"value":"x".repeat(CHUNK_BYTES)});
        reply(&mut response, 1, &body.to_string()).await.unwrap();
        let (prefix, suffix) = response.split_at(100);
        packet(&mut writer, 0, Some(prefix)).await.unwrap();
        assert!(matches!(bounded(second.event()).await, Some(Frame::Ack(1))));
        writer.write_all(&[0; 8]).await.unwrap();
        drop(second);
        let (mut third, mut writer) = attach(&root, 4, 1, None);
        assert!(matches!(bounded(third.event()).await, Some(Frame::Ack(1))));
        packet(&mut writer, 1, Some(suffix)).await.unwrap();
        let end = bounded(third.end()).await.unwrap().unwrap().unwrap();
        let finished: Finished = serde_json::from_slice(&end).unwrap();
        assert_eq!(finished.returned.value, CHUNK_BYTES);
        let (mut last, _writer) = attach(&root, 5, 1, None);
        assert!(matches!(bounded(last.event()).await, Some(Frame::Ack(2))));
        assert!(bounded(last.event()).await.is_none());
        assert_eq!(bounded(last.end()).await.unwrap().unwrap().unwrap(), end);
        scripts.reconcile(leases(ID));
        bounded(root.script_writes_finished("s")).await;
        assert!(
            bounded(attach(&root, 6, 0, start("return 1;")).0.end())
                .await
                .unwrap()
                .is_err()
        );
    }

    #[tokio::test]
    async fn full_reply_and_event_windows_make_progress_independently() {
        let (output, events) = mpsc::channel(1);
        let (replies, mut receiver) = mpsc::channel(1);
        let (end, finished) = oneshot::channel();
        let mut stream = Stream {
            events,
            replies: Some(replies),
            accepted: 0,
            sent: Window::default(),
            finished,
            terminal: None,
        };
        let (mut input, reader) = simplex::new(CHUNK_BYTES);
        let (frames, mut read) = mpsc::channel(1);
        let transfer = stream.transfer(0, Input::new(reader), Events::new(frames));
        let dispatch = async {
            for _ in 0..=WINDOW {
                output.send(Chunk::More(Bytes::new())).await.unwrap();
            }
            for _ in 0..WINDOW {
                assert_eq!(&receiver.recv().await.unwrap()[..], b"x");
            }
            drop(output);
            end.send(Ok(Ok(Bytes::new()))).unwrap();
        };
        let session = async {
            assert!(matches!(read.recv().await, Some(Frame::Ack(0))));
            for _ in 0..WINDOW {
                packet(&mut input, 0, Some(b"x")).await.unwrap();
            }
            let mut received = 0;
            while let Some(frame) = read.recv().await {
                if let Frame::Data(_) = frame {
                    received += 1;
                    if received == WINDOW {
                        packet(&mut input, received as u64, Some(&[]))
                            .await
                            .unwrap()
                    }
                }
            }
            assert_eq!(received, WINDOW + 1);
        };
        let (result, (), ()) = bounded(async { tokio::join!(transfer, dispatch, session) }).await;
        result.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn retirement_unblocks_a_detached_isolate_and_drains_its_own_work() {
        let (root, _dir) = root();
        let scripts = Scripts::default();
        let mut live = leases(ID);
        live.sessions.insert(1, "s".into());
        scripts.reconcile(live);
        let root = root.with_scripts(scripts.clone());
        assert!(root.script_writes_finished("s").now_or_never().is_none());
        let (mut first, _writer) = attach(
            &root,
            1,
            0,
            start("const x = 'x'.repeat(32768); for (;;) console.log(x);"),
        );
        assert!(matches!(bounded(first.event()).await, Some(Frame::Ack(0))));
        for _ in 0..WINDOW {
            let Some(Frame::Data(chunk)) = bounded(first.event()).await else {
                panic!("missing output")
            };
            assert!(matches!(&*chunk, Chunk::Direct(Event::Console { .. })));
        }
        drop(first);
        bounded(root.as_ref().work().finished()).await;
        bounded(root.script_writes_finished("other")).await;
        let work = {
            let table = scripts.0.table.lock().unwrap();
            let State::Running(run) = &table.runs[&ID].state else {
                panic!("not running")
            };
            run.work.clone()
        };
        let (release, held) = oneshot::channel();
        work.scope(async { drop(skyhook_base::spawn_blocking(move || held.blocking_recv())) })
            .await;
        scripts.reconcile(leases(ScriptId {
            server: [2; 16],
            number: 0,
        }));
        assert!(root.script_writes_finished("s").now_or_never().is_none());
        release.send(()).unwrap();
        bounded(root.script_writes_finished("s")).await;
        assert!(
            bounded(attach(&root, 2, 0, start("return 1;")).0.end())
                .await
                .unwrap()
                .is_err()
        );
    }
}
