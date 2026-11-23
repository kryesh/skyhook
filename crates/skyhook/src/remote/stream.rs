//! A running relay operation as a byte stream: what is written to it is the
//! operation's input, and what the operation emits is read from it.
use tokio::{io::AsyncWriteExt as _, sync::oneshot};

use skyhook_worker::{
    op::{Answer, Input, Operation, Running, StreamOutput},
    origin::transport::{ReportingReader, Transport},
};

/// The in-process pipe between a relayed stream's caller and its relay.
const PIPE_BYTES: usize = 64 * 1024;

/// A stream whose operation is not started yet: the ends its caller and its relay
/// will hold.
pub(crate) struct Relay {
    caller: tokio::io::DuplexStream,
    emitted: tokio::io::WriteHalf<tokio::io::DuplexStream>,
}

/// A stream to relay, and what is written to it as the input of the operation that
/// will run it.
pub(crate) fn pipe() -> (Relay, Input) {
    let (caller, relayed) = tokio::io::duplex(PIPE_BYTES);
    let (input, emitted) = tokio::io::split(relayed);
    (Relay { caller, emitted }, Input::new(input))
}

impl Relay {
    /// The stream of `running`: what it emits is read, and the read ends as `ended`
    /// makes of the operation's end. Dropping the stream's owner stops the operation.
    pub(crate) fn stream<O, U, E>(
        self,
        mut running: Running<O, U>,
        ended: impl FnOnce(Answer<(), O::Error, U>) -> Result<(), E> + Send + 'static,
    ) -> Transport
    where
        O: Operation<Event = StreamOutput, End = ()>,
        U: Send + 'static,
        E: std::error::Error + Send + Sync + 'static,
    {
        let Self {
            caller,
            mut emitted,
        } = self;
        let (sender, result) = oneshot::channel();
        let relay = tokio::spawn(async move {
            // Output no reader takes is dropped: the end is still told.
            let mut read = true;
            while let Some(StreamOutput(data)) = running.event().await {
                read = read && emitted.write_all(&data).await.is_ok();
            }
            let _ = emitted.shutdown().await;
            let _ = sender.send(ended(running.end().await));
        });
        let (output, input) = tokio::io::split(caller);
        Transport {
            input: Box::new(input),
            output: Box::new(ReportingReader::new(output, result)),
            owner: Box::new(tokio_util::task::AbortOnDropHandle::new(relay)),
        }
    }
}
