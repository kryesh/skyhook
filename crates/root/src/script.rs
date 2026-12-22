//! JavaScript on a connected root. Only the reads delegated with this script can
//! run here; everything else goes to the session as a request from the script.

mod local;
mod resume;

pub use resume::{Attach, Frame, PAYLOAD, Scripts, Window, packet};

pub use local::{Record, Scope};

use std::{collections::HashMap, io, time::Duration};

use bytes::Bytes;
use futures_util::{FutureExt, StreamExt, future::BoxFuture, stream};
use serde::{Deserialize, Serialize};
use skyhook_base::msgpack;
use skyhook_script::{Console, Host, JsError, MemoryLimits, Requests, SubmittedSource};
use skyhook_worker::op::{Answer, CHUNK_BYTES, Events, Input, Operation, Running};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    runtime::Handle,
    sync::{mpsc, oneshot},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::Root;

#[derive(Debug, Deserialize, Serialize)]
pub struct Script {
    pub source: String,
    pub config: String,
    pub scope: Option<Scope>,
    #[serde(with = "skyhook_worker::op::input")]
    pub input: Input,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum Event {
    /// Issued together: the session registers every sibling before starting any.
    Requests(Vec<(u64, String)>),
    Console {
        text: String,
        stderr: bool,
    },
    Records(Vec<Record>),
    /// Local reads overlap callbacks that could park the script in a wait.
    Reading(bool),
}

/// Only the dispatcher sends batches. Console chunks come from the isolate and
/// may arrive between parts of a batch. The end follows both producers.
#[derive(Debug, Deserialize, Serialize)]
pub enum Chunk {
    Direct(Event),
    More(Bytes),
    Last(Bytes),
}

impl Event {
    async fn send(self, events: &Events<Chunk>) -> io::Result<()> {
        if matches!(self, Event::Reading(_) | Event::Console { .. }) {
            return events.send(Chunk::Direct(self)).await;
        }
        let bytes = rmp_serde::to_vec(&self).map_err(io::Error::other)?;
        drop(self);
        let last = send_prefix(events, bytes.into()).await?;
        events.send(Chunk::Last(last)).await
    }
}

async fn send_prefix(events: &Events<Chunk>, bytes: Bytes) -> io::Result<Bytes> {
    if bytes.len() <= CHUNK_BYTES {
        return Ok(bytes);
    }
    // A retained suffix must not pin the entire allocation after earlier
    // chunks have been acknowledged.
    let mut chunks = bytes.chunks(CHUNK_BYTES);
    let last = chunks.next_back().unwrap();
    for chunk in chunks {
        events
            .send(Chunk::More(Bytes::copy_from_slice(chunk)))
            .await?;
    }
    Ok(Bytes::copy_from_slice(last))
}

/// Keep the partial message across polls: a callback can settle while a batch
/// is still arriving, cancelling the wait for the next event.
pub struct Incoming<U> {
    running: Running<Script, U>,
    bytes: Vec<u8>,
}

impl<U> Incoming<U> {
    pub fn new(running: Running<Script, U>) -> Self {
        Self {
            running,
            bytes: Vec::new(),
        }
    }

    pub async fn event(&mut self) -> Result<Option<Event>, String> {
        while let Some(chunk) = self.running.event().await {
            match chunk {
                Chunk::Direct(event) => return Ok(Some(event)),
                Chunk::More(bytes) => self.bytes.extend_from_slice(&bytes),
                Chunk::Last(last) => {
                    let bytes = join(std::mem::take(&mut self.bytes), last);
                    return msgpack::decode(&bytes).map(Some).map_err(|e| e.to_string());
                }
            }
        }
        Ok(None)
    }

    pub async fn end(mut self) -> Answer<Result<String, JsError>, String, U> {
        // Running::end would discard the outcome prefix with any unread events.
        while let Some(event) = self.event().await.transpose() {
            if let Err(error) = event {
                return Ok(Err(error));
            }
        }
        Ok(self.running.end().await?.and_then(|end| match end {
            Ok(last) => String::from_utf8(join(self.bytes, last))
                .map(Ok)
                .map_err(|e| e.to_string()),
            Err(last) => msgpack::decode(&join(self.bytes, last))
                .map(Err)
                .map_err(|e| e.to_string()),
        }))
    }
}

fn join(mut bytes: Vec<u8>, last: Bytes) -> Vec<u8> {
    if bytes.is_empty() {
        return last.into();
    }
    bytes.extend_from_slice(&last);
    bytes
}

/// Write one complete response on the script's input. Responses can arrive in
/// any order and span any number of input chunks.
pub async fn reply(
    writer: &mut (impl AsyncWrite + Unpin),
    id: u64,
    response: &str,
) -> io::Result<()> {
    writer.write_u64(id).await?;
    writer.write_u64(response.len() as u64).await?;
    writer.write_all(response.as_bytes()).await?;
    writer.flush().await
}

async fn response(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<(u64, String)> {
    let id = reader.read_u64().await?;
    let length = reader.read_u64().await?;
    // Input can close for cancellation even in the middle of a UTF-8 sequence.
    let mut bytes = Vec::new();
    let read = reader.take(length).read_to_end(&mut bytes).await?;
    if read as u64 != length {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let response = String::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData)?;
    Ok((id, response))
}

impl Operation for Script {
    type On = Root;
    type Event = Chunk;
    /// The runtime's JSON envelope, or a failure before it produced one.
    type End = Result<Bytes, Bytes>;
    type Error = String;

    fn input(&mut self) -> Option<&mut Input> {
        Some(&mut self.input)
    }

    async fn perform(self, root: &Root, events: Events<Chunk>) -> Result<Self::End, String> {
        let local = root.as_ref();
        let reads = self
            .scope
            .map(|scope| local::Reads::new(scope, local.clone()));
        let stop = CancellationToken::new();
        let _cancel = stop.clone().drop_guard();
        let (send, turns) = mpsc::channel(1);
        let requests = Turns {
            issued: Vec::new(),
            send,
        };
        let console = Output {
            events: events.clone(),
            text: String::new(),
            stderr: false,
        };
        let host = Host::new(requests, console, MemoryLimits::SCRIPT, stop.clone());
        let source = SubmittedSource(self.source);
        let (finish, finished) = oneshot::channel();
        // A cancelled operation is dropped immediately. Keep the isolate counted
        // as local work until cancellation has actually stopped its thread.
        local.work().spawn_on(
            async move {
                let (result, mut calls) =
                    skyhook_script::run_encoded(source, self.config, host).await;
                calls.shutdown().await;
                let _ = finish.send(result);
            },
            &Handle::current(),
        );
        local
            .work()
            .scope(dispatch(turns, self.input, &events, reads, stop))
            .await
            .map_err(|error| error.to_string())?;
        let end = finished.await.map_err(|error| error.to_string())?;
        match end {
            Ok(json) => send_prefix(&events, json.into()).await.map(Ok),
            Err(error) => {
                let bytes = rmp_serde::to_vec(&error).map_err(|e| e.to_string())?;
                send_prefix(&events, bytes.into()).await.map(Err)
            }
        }
        .map_err(|error| error.to_string())
    }
}

type Turn = Vec<(String, oneshot::Sender<String>)>;

struct Turns {
    issued: Turn,
    send: mpsc::Sender<Turn>,
}

impl Requests for Turns {
    fn issue(&mut self, request: String) -> BoxFuture<'static, String> {
        let (answer, response) = oneshot::channel();
        self.issued.push((request, answer));
        async move { response.await.unwrap_or_default() }.boxed()
    }

    fn start_turn(&mut self) {
        if !self.issued.is_empty() {
            let _ = self.send.blocking_send(std::mem::take(&mut self.issued));
        }
    }
}

struct Output {
    events: Events<Chunk>,
    text: String,
    stderr: bool,
}

impl Output {
    fn write(&mut self) -> io::Result<()> {
        if self.text.is_empty() {
            return Ok(());
        }
        let event = Event::Console {
            text: std::mem::take(&mut self.text),
            stderr: self.stderr,
        };
        Handle::current().block_on(event.send(&self.events))
    }
}

impl Console for Output {
    fn log(&mut self, mut line: &str, stderr: bool) -> Result<(), String> {
        if self.stderr != stderr {
            self.write().map_err(|error| error.to_string())?;
            self.stderr = stderr;
        }
        while self.text.len() + line.len() >= CHUNK_BYTES {
            let (chunk, rest) =
                line.split_at(line.floor_char_boundary(CHUNK_BYTES - self.text.len()));
            self.text.push_str(chunk);
            self.write().map_err(|error| error.to_string())?;
            line = rest;
        }
        self.text.push_str(line);
        self.text.push('\n');
        Ok(())
    }

    fn flush(&mut self) {
        let _ = self.write();
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.flush();
    }
}

async fn dispatch(
    mut turns: mpsc::Receiver<Turn>,
    input: Input,
    events: &Events<Chunk>,
    reads: Option<local::Reads>,
    stop: CancellationToken,
) -> io::Result<()> {
    let mut running = stream::FuturesUnordered::new();
    // A partial reply must survive turns, record flushes and other callbacks.
    let replies = stream::try_unfold(input.into_reader(), |mut reader| async move {
        let reply = response(&mut reader).await?;
        Ok::<_, io::Error>(Some((reply, reader)))
    });
    let flush = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(replies, flush);
    let mut next = 0;
    let mut pending = HashMap::<u64, oneshot::Sender<String>>::new();
    let mut records = Vec::new();
    let mut reading = false;
    loop {
        // Release only after the batch is published, including any fallback
        // handed back to the host. Sequential reads share one signal per batch.
        if reading && running.is_empty() && records.is_empty() {
            Event::Reading(false).send(events).await?;
            reading = false;
        }
        let callbacks = tokio::select! {
            // A half-close cancels the script, even when it has no callbacks.
            Some(reply) = replies.next() => {
                let (id, response) = match reply {
                    Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                        stop.cancel();
                        break;
                    }
                    other => other?,
                };
                let answer = pending.remove(&id).ok_or(io::ErrorKind::InvalidData)?;
                let _ = answer.send(response);
                continue;
            }
            _ = &mut flush, if !records.is_empty() => {
                report(events, &mut records).await?;
                continue;
            }
            turn = turns.recv() => {
                let Some(turn) = turn else { break };
                // Decide before starting any sibling. A wait or other host call
                // needs the entire turn published together, in issue order.
                let local = reads.as_ref().and_then(|reads| reads.prepare_turn(&turn));
                // Without a callback the script itself holds the agent. Otherwise
                // the host must know about reads before it can park the script.
                let overlap = if local.is_some() { !pending.is_empty() } else { !running.is_empty() };
                if overlap && !reading {
                    Event::Reading(true).send(events).await?;
                    reading = true;
                }
                if let Some(local) = local {
                    for (call, read) in turn.into_iter().zip(local) {
                        let stop = stop.clone();
                        next += 1;
                        running.push(async move { (next, call, read.execute(stop).await) });
                    }
                    continue;
                }
                turn
            }
            Some((id, (request, answer), result)) = running.next() => {
                if let Some((value, record)) = result {
                    if records.is_empty() {
                        flush.as_mut().reset(Instant::now() + Duration::from_millis(25));
                    }
                    records.push((id, record));
                    let _ = answer.send(value);
                    if records.len() == 64 {
                        report(events, &mut records).await?;
                    }
                    continue;
                }
                // Only this read needs to fall back, not its siblings.
                vec![(request, answer)]
            }
        };
        // A session query must see completed reads, but never wait on a slow one.
        report(events, &mut records).await?;
        let requests = callbacks
            .into_iter()
            .map(|(request, answer)| {
                next += 1;
                pending.insert(next, answer);
                (next, request)
            })
            .collect();
        Event::Requests(requests).send(events).await?;
    }
    report(events, &mut records).await
}

async fn report(events: &Events<Chunk>, records: &mut Vec<(u64, Record)>) -> io::Result<()> {
    // Preserve issue order within a batch without holding it for a slower sibling.
    if !records.is_empty() {
        records.sort_unstable_by_key(|&(id, _)| id);
        let batch = std::mem::take(records)
            .into_iter()
            .map(|(_, record)| record)
            .collect();
        Event::Records(batch).send(events).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{bounded, root};
    use serde_json::{Value, json};
    use skyhook_base::{job::JobId, path::TargetPath};
    use skyhook_script::{FILENAME, Finished};
    use skyhook_tools::{output::SettledView, reads::Receipt, schema::ABSENT, spec::ReadTool};

    fn script(root: &Root, source: &str) -> (Incoming<!>, tokio::io::DuplexStream) {
        let (script, writer) = prepared(root, source);
        (Incoming::new(root.run(script)), writer)
    }

    fn prepared(root: &Root, source: &str) -> (Script, tokio::io::DuplexStream) {
        let (input, writer) = tokio::io::duplex(128);
        let config = json!({
            "builders": ["wait", "exec", "read", "search"],
            "terminal": ["completed"],
            "filename": FILENAME,
        });
        let view = json!({"properties": {"state": {ABSENT: "completed"}}});
        let workspace = root.as_ref().authorization_root();
        let script = Script {
            source: source.into(),
            config: config.to_string(),
            scope: Some(Scope {
                session: "session".into(),
                parent: JobId::new(1).unwrap(),
                workspace: TargetPath::new(workspace.to_str().unwrap()),
                tools: vec![ReadTool::Read, ReadTool::Search],
                view: SettledView::new(&view).into(),
            }),
            input: Input::new(input),
        };
        (script, writer)
    }

    #[tokio::test]
    async fn even_one_record_crosses_in_bounded_messages() {
        let (send, mut chunks) = mpsc::channel(8);
        let data = "🐦".repeat(CHUNK_BYTES);
        let record = Record {
            arguments: Default::default(),
            started: 1,
            ended: 2,
            receipt: Receipt::Inline(data.clone()),
        };
        bounded(Event::Records(vec![record]).send(&Events::new(send)))
            .await
            .unwrap();
        let mut bytes = Vec::new();
        while let Ok(chunk) = chunks.try_recv() {
            assert!(rmp_serde::to_vec(&chunk).unwrap().len() <= 2 * CHUNK_BYTES);
            match chunk {
                Chunk::More(part) | Chunk::Last(part) => bytes.extend_from_slice(&part),
                Chunk::Direct(_) => panic!("unbounded record"),
            }
        }
        let Event::Records(records) = msgpack::decode(&bytes).unwrap() else {
            panic!()
        };
        assert!(matches!(&records[0].receipt, Receipt::Inline(text) if text == &data));
    }

    #[tokio::test]
    async fn siblings_are_issued_together_and_settle_independently() {
        let (root, _dir) = root();
        let (mut running, mut writer) = script(
            &root,
            r#"
            const path = '🐦'.repeat(32768);
            const calls = [tool.read({path}), tool.exec({command: 'one\n"🐦"'}), tool.wait()];
            const results = await Promise.all(calls);
            console.log('done');
            console.log(path);
            console.error('saved');
            return results.map(r => r.unwrap());
        "#,
        );
        let Event::Requests(batch) = event(&mut running).await else {
            panic!("expected callbacks")
        };
        let [(first, read), (second, exec), (third, wait)] = batch.as_slice() else {
            panic!("expected all siblings, got {batch:?}")
        };
        let large = "🐦".repeat(32768);
        let read = serde_json::from_str::<Value>(read).unwrap();
        assert_eq!(read["name"], "read");
        assert_eq!(read["arguments"]["path"], large);
        assert_eq!(serde_json::from_str::<Value>(wait).unwrap()["name"], "wait");
        assert_eq!(
            exec,
            r#"{"type":"call","name":"exec","arguments":{"command":"one\n\"🐦\""}}"#
        );
        for (id, value) in [(*third, "wake"), (*second, "one"), (*first, large.as_str())] {
            let body = json!({
                "outcome":"ok", "value":{"state":"completed","result":value}, "presented":{}
            });
            bounded(reply(&mut writer, id, &body.to_string()))
                .await
                .unwrap();
        }
        let mut log = String::new();
        loop {
            let Event::Console { text, stderr } = event(&mut running).await else {
                panic!("expected only the final console lines")
            };
            assert!(text.len() <= CHUNK_BYTES);
            if stderr {
                assert_eq!(text, "saved\n");
                break;
            }
            log.push_str(&text);
        }
        assert_eq!(log, format!("done\n{large}\n"));
        let end = bounded(running.end()).await.unwrap().unwrap();
        let result = end.and_then(Finished::decode).unwrap();
        assert_eq!(result.returned.value, json!([large, "one", "wake"]));
    }

    async fn event(running: &mut Incoming<!>) -> Event {
        bounded(running.event())
            .await
            .unwrap()
            .expect("script ended")
    }

    async fn callback(running: &mut Incoming<!>) -> Value {
        let Event::Requests(batch) = event(running).await else {
            panic!("expected a callback")
        };
        assert_eq!(batch.len(), 1);
        serde_json::from_str(&batch[0].1).unwrap()
    }

    // The fixtures issue listings in path order. A slower read may arrive in
    // a later batch, but each batch must preserve issue order.
    async fn listings(running: &mut Incoming<!>, expected: &[&str]) {
        let mut paths = Vec::new();
        while paths.len() < expected.len() {
            let Event::Records(records) = event(running).await else {
                panic!("expected completed listings")
            };
            assert!((1..=64).contains(&records.len()));
            let start = paths.len();
            for record in records {
                assert!(matches!(record.receipt, Receipt::Directory { .. }));
                paths.push(record.arguments["path"].as_str().unwrap().to_owned());
            }
            assert!(paths[start..].is_sorted());
        }
        paths.sort_unstable();
        assert_eq!(paths, expected);
    }

    #[test]
    fn a_later_turn_can_receive_while_a_local_read_is_blocked() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (root, _dir) = root();
            // Hold the sole filesystem thread until the session gets the receive.
            let (release, held) = oneshot::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || held.blocking_recv());
            let (mut running, _writer) = script(
                &root,
                r#"
                const read = Promise.resolve(tool.read({path: '.'}));
                await Promise.race([read, sleep(0)]);
                const input = receive();
                await read;
                await tool.exec({command: 'after'});
                await input;
            "#,
            );
            assert!(matches!(event(&mut running).await, Event::Reading(true)));
            assert_eq!(callback(&mut running).await["type"], "receive");
            release.send(()).unwrap();
            bounded(blocker).await.unwrap().unwrap();
            listings(&mut running, &["."]).await;
            let batch = match (event(&mut running).await, event(&mut running).await) {
                (Event::Reading(false), Event::Requests(batch))
                | (Event::Requests(batch), Event::Reading(false)) => batch,
                _ => panic!("expected the following command and the end of the read"),
            };
            assert_eq!(
                serde_json::from_str::<Value>(&batch[0].1).unwrap()["name"],
                "exec"
            );
            drop(running);
            bounded(root.as_ref().work().finished()).await;
        });
    }

    #[tokio::test]
    async fn a_stalled_receipt_stops_sequential_reads() {
        let (root, dir) = root();
        let marker = dir.path().join("marker");
        std::fs::write(&marker, "before").unwrap();
        let (script, _writer) = prepared(
            &root,
            r#"
            for (let i = 0; i < 64; i++) (await tool.read({path:'.'})).unwrap();
            return (await tool.read({path:'marker'})).unwrap().content;
        "#,
        );
        let (sender, mut receiver) = mpsc::channel(1);
        let serving = script.perform(&root, Events::new(sender.clone()));
        let session = async {
            // Hold the only slot until a waiting send takes it as we release it.
            while let Ok(slot) = sender.try_reserve() {
                tokio::task::yield_now().await;
                drop(slot);
            }
            std::fs::write(marker, "after").unwrap();
            drop(sender);
            while receiver.recv().await.is_some() {}
        };
        let ((), end) = bounded(async { tokio::join!(session, serving) }).await;
        let result: Finished = serde_json::from_slice(&end.unwrap().unwrap()).unwrap();
        assert_eq!(result.returned.value, "after", "{result:?}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn completed_reads_overtake_a_blocked_search() {
        use std::os::{fd::AsRawFd, unix::fs::symlink};

        let (root, dir) = root();
        // Hold the search in its ignore file until all the listings have arrived.
        let (reader, release) = io::pipe().unwrap();
        symlink(
            format!("/proc/self/fd/{}", reader.as_raw_fd()),
            dir.path().join(".ignore"),
        )
        .unwrap();
        let (mut running, writer) = script(
            &root,
            r#"
            const search = Promise.resolve(tool.search({pattern:'needle'}));
            for (let i = 0; i < 65; i++) (await tool.read({path:'.'})).unwrap();
            await search;
        "#,
        );
        listings(&mut running, &["."; 65]).await;
        drop(writer);
        let end = bounded(running.end()).await.unwrap().unwrap();
        assert!(matches!(end, Err(JsError::Cancelled)));
        drop(release);
        bounded(root.as_ref().work().finished()).await;
    }

    #[tokio::test]
    async fn each_batch_preserves_issue_order_while_a_callback_is_pending() {
        let (root, dir) = root();
        for path in ["first", "second"] {
            std::fs::create_dir(dir.path().join(path)).unwrap();
        }
        let (mut running, _writer) = script(
            &root,
            r#"
            const input = receive();
            await sleep(0);
            const reads = new WorkPool(2).map(['first', 'second'], path => tool.read({path}));
            for await (const {value} of reads) value.unwrap();
            await input;
        "#,
        );
        assert_eq!(callback(&mut running).await["type"], "receive");
        assert!(matches!(event(&mut running).await, Event::Reading(true)));
        listings(&mut running, &["first", "second"]).await;
        drop(running);
        bounded(root.as_ref().work().finished()).await;
    }
}
