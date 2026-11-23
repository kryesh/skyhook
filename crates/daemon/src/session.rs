//! One stream's process: the image the daemon is running, started to serve the directory
//! the server named, handed the targets the daemon decoded as it started, with its
//! standard input and output then carried to the stream and back, and ended with it.

use std::{
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use skyhook_base::Work;
use skyhook_config::target::FileTargets;
use skyhook_root::{Operations, Root};
use skyhook_worker::{
    origin::transport::Transport,
    process::ProcessGroup,
    protocol::{SERVE, serve::Ended},
    target::Settings,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    process::Command,
};
use tokio_util::sync::CancellationToken;

use crate::config::ENROLMENT_TOKEN;

/// How long a process has to end by itself once its stream has ended. It ends as a
/// shim does whose client departed, and it alone can end what it started: on unix its
/// calls' commands each lead a session of their own, which killing its own process
/// tree does not reach. One that takes longer is killed with its tree.
const STOP_GRACE: Duration = Duration::from_secs(10);

/// A path that starts the image this process is running. On Linux that is
/// `/proc/self/exe`, which names the running image itself even once the file it was
/// started from is replaced or removed, so a daemon whose binary is updated under it
/// serves every session with its own version until it is restarted. Windows refuses to
/// overwrite or delete the file of a running executable, so there the path it was
/// started from names its image unless that file is renamed while it runs.
pub(crate) fn image() -> io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    return Ok(PathBuf::from("/proc/self/exe"));
    #[cfg(not(target_os = "linux"))]
    return std::env::current_exe();
}

/// What a stream's process is handed before its stream, as [`handover`] encodes it.
pub(crate) type Handover = Arc<[u8]>;

/// `targets` as a stream's process is handed them: their length, then their bytes.
pub(crate) fn handover(targets: &FileTargets) -> io::Result<Handover> {
    let bytes = serde_json::to_vec(targets)?;
    let length = u32::try_from(bytes.len()).map_err(io::Error::other)?;
    Ok([&length.to_be_bytes()[..], &bytes].concat().into())
}

/// Serve `stream` on `root` with a process of its own, `image` started to serve and
/// handed `handover`, until the stream or the process ends. The process is supervised
/// on `work`, which has finished only once the process and what it started are gone.
pub(crate) async fn serve(
    image: Arc<Path>,
    handover: Handover,
    root: String,
    stream: Transport,
    work: Work,
) {
    let mut command = Command::new(&*image);
    #[cfg(unix)]
    command.arg0(env!("CARGO_BIN_NAME"));
    // What enrols a machine is not for the commands a session runs on it.
    command.arg(SERVE).arg(&root).env_remove(ENROLMENT_TOKEN);
    let mut process = match start(&mut command, &work) {
        Ok(process) => process,
        Err(error) => {
            return crate::say(format_args!("no process started to serve {root}: {error}"));
        }
    };
    match process.input.write_all(&handover).await {
        Ok(()) => carry(stream, process).await,
        Err(error) => crate::say(format_args!("the process serving {root} failed: {error}")),
    }
}

/// Serve the root `root` on this process's standard streams, as a stream's process: on
/// the targets it is handed first, then until its stream ends.
pub(crate) async fn served(root: String) -> io::Result<Ended> {
    let mut input = tokio::io::stdin();
    let targets = handed(&mut input).await?;
    let settings = Settings {
        authorization_root: root,
    };
    let machine = |local| Root::configured(local, targets);
    let served = skyhook_worker::protocol::serve::serve::<Operations>(
        input,
        tokio::io::stdout(),
        settings,
        machine,
    );
    served.await.map_err(io::Error::other)
}

async fn handed(input: &mut (impl AsyncRead + Unpin)) -> io::Result<FileTargets> {
    let length = input.read_u32().await?;
    let mut bytes = vec![0; length as usize];
    input.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

/// Start `command` as one stream's process: its standard input and output, a byte
/// stream. A task of `work` supervises it. Once the byte stream is dropped, which
/// ends the process's input, the task waits for the process to end by itself, for as
/// long as [`STOP_GRACE`]; it then kills whatever is left of the process's tree, as it
/// does when the process ends before its stream.
fn start(command: &mut Command, work: &Work) -> io::Result<Transport> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let (mut child, mut group) = ProcessGroup::spawn(command)?;
    let input = child.stdin.take().expect("stdin was requested as a pipe");
    let output = child.stdout.take().expect("stdout was requested as a pipe");
    let dropped = CancellationToken::new();
    let owner = dropped.clone().drop_guard();
    let supervise = async move {
        tokio::select! {
            _ = child.wait() => {}
            () = dropped.cancelled() => {
                let _ = tokio::time::timeout(STOP_GRACE, child.wait()).await;
            }
        }
        group.kill();
        let _ = child.wait().await;
    };
    work.spawn_on(supervise, &tokio::runtime::Handle::current());
    Ok(Transport {
        input: Box::new(input),
        output: Box::new(output),
        owner: Box::new(owner),
    })
}

/// Carry what `stream` sends to `process` and what the process sends to the stream,
/// until either ends. What the one that ended had sent reaches the other before that
/// one is ended too.
async fn carry(stream: Transport, process: Transport) {
    let (mut asked, mut answered) = (stream.output, process.output);
    let (mut asking, mut answering) = (process.input, stream.input);
    tokio::select! {
        () = copy(&mut asked, &mut asking) => {}
        () = copy(&mut answered, &mut answering) => {}
    }
}

/// Write what `from` reads to `to` until `from` ends or either fails, then end `to`.
async fn copy(from: &mut (impl AsyncRead + Unpin), to: &mut (impl AsyncWrite + Unpin)) {
    let _ = tokio::io::copy(from, to).await;
    let _ = to.shutdown().await;
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt as _, BufReader};

    use super::*;
    use crate::tests::bounded;

    /// The two ends of a byte stream in memory.
    fn stream() -> (Transport, Transport) {
        let (near_input, far_output) = tokio::io::duplex(64);
        let (far_input, near_output) = tokio::io::duplex(64);
        let end = |input, output| Transport {
            input: Box::new(input),
            output: Box::new(output),
            owner: Box::new(()),
        };
        (end(near_input, near_output), end(far_input, far_output))
    }

    /// A stream's process reads the targets it is handed, and nothing of its stream's
    /// bytes, which follow them.
    #[tokio::test]
    async fn a_process_is_handed_its_targets_before_its_stream() {
        let file = "targets:\n  db:\n    host: db.example\n    transport: {ssh: {}}\n";
        let document = skyhook_config::yaml::read(file, None).unwrap();
        let targets = FileTargets::of(&document).unwrap();
        let bytes = [&handover(&targets).unwrap()[..], b"frames"].concat();
        let mut input = &bytes[..];
        let handed = bounded(handed(&mut input)).await.unwrap();
        let names = Vec::from_iter(handed.into_iter().map(|target| target.name.to_string()));
        assert_eq!(names, ["db"]);
        assert_eq!(input, b"frames");
    }

    /// A stream's bytes reach its process and the process's reach the stream. When
    /// either ends, the other is ended once it has read what the first had sent.
    #[tokio::test]
    async fn bytes_are_carried_both_ways_until_either_side_ends() {
        for process_ends in [false, true] {
            let (carried, mut server) = stream();
            let (process, mut child) = stream();
            let carrying = tokio::spawn(carry(carried, process));
            let mut read = [0; 5];
            server.input.write_all(b"asked").await.unwrap();
            bounded(child.output.read_exact(&mut read)).await.unwrap();
            assert_eq!(&read, b"asked");
            child.input.write_all(b"heard").await.unwrap();
            bounded(server.output.read_exact(&mut read)).await.unwrap();
            assert_eq!(&read, b"heard");

            let (mut ending, mut ended) = match process_ends {
                true => (child, server),
                false => (server, child),
            };
            ending.input.write_all(b"last").await.unwrap();
            drop(ending);
            let mut rest = Vec::new();
            bounded(ended.output.read_to_end(&mut rest)).await.unwrap();
            assert_eq!(rest, b"last", "{process_ends}");
            bounded(carrying).await.unwrap();
        }
    }

    /// A process ends once its stream has, and the work it is supervised on has
    /// finished only once the process is gone.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_process_is_gone_once_its_stream_ended_and_its_work_finished() {
        let work = Work::default();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "echo $$; cat >/dev/null"]);
        let mut process = start(&mut command, &work).unwrap();
        let mut pid = String::new();
        let mut output = BufReader::new(&mut process.output);
        bounded(output.read_line(&mut pid)).await.unwrap();
        drop(process);
        bounded(work.finished()).await;
        let process = Path::new("/proc").join(pid.trim());
        assert!(
            !process.exists(),
            "the process outlived the work supervising it"
        );
    }
}
