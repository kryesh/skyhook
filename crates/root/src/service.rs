use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use skyhook_base::{
    failure::{Effects, Failure, Fault, Operation as Step, Subject},
    path::TargetPath,
    process::Pipe,
};
use skyhook_worker::{
    local::{Local, forward},
    op::{Events, Input, Operation, Program, StreamOutput},
    process::{ProcessGroup, Shell},
};

use crate::Root;

/// Run `program` in `cwd`, a relative one being in the directory this machine
/// serves, with `env` set over this machine's environment, until the call ends. The
/// end of `input` stops it, and so does the end of what a piped one writes: its
/// process tree is killed and reaped before the call answers. Its standard error is
/// discarded.
#[derive(Debug, Deserialize, Serialize)]
pub struct Service {
    pub program: Program,
    pub cwd: TargetPath,
    pub env: BTreeMap<String, String>,
    pub stdio: Stdio,
    #[serde(with = "skyhook_worker::op::input")]
    pub input: Input,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Stdio {
    /// Its standard input is the call's input, and its standard output comes back as
    /// events.
    Piped,
    /// Neither is connected: the call's input carries only its end.
    Null,
}

impl Stdio {
    fn pipe(self) -> std::process::Stdio {
        match self {
            Self::Piped => std::process::Stdio::piped(),
            Self::Null => std::process::Stdio::null(),
        }
    }
}

impl Operation for Service {
    type On = Root;
    /// What a piped service writes.
    type Event = StreamOutput;
    type End = ();
    type Error = Failure;

    fn input(&mut self) -> Option<&mut Input> {
        Some(&mut self.input)
    }

    async fn perform(self, root: &Root, events: Events<StreamOutput>) -> Result<(), Failure> {
        let local: &Local = root.as_ref();
        let mut command = self.program.command(Shell::Login);
        command
            .current_dir(local.authorization_root().join(self.cwd.native()))
            .envs(&self.env)
            .stdin(self.stdio.pipe())
            .stdout(self.stdio.pipe())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let (mut child, mut group) = ProcessGroup::spawn(&mut command).map_err(|error| {
            Failure::at(Step::Spawn, Subject::Process, error).effects(Effects::NotStarted)
        })?;
        let pipes = child.stdin.take().zip(child.stdout.take());
        // The machine's work ends the process, so a call dropped before its end has
        // its process killed and reaped before its connection says the call is gone.
        let stopped = tokio_util::sync::CancellationToken::new();
        let stop = stopped.clone().drop_guard();
        let (gone, reaped) = tokio::sync::oneshot::channel();
        let end = async move {
            stopped.cancelled().await;
            group.kill();
            let _ = child.wait().await;
            let _ = gone.send(());
        };
        let work = local.work();
        work.spawn_on(end, &tokio::runtime::Handle::current());
        let mut input = self.input.into_reader();
        let written = match pipes {
            Some((mut stdin, stdout)) => tokio::select! {
                _ = tokio::io::copy(&mut input, &mut stdin) => Ok(()),
                written = forward(stdout, &events) => written,
            },
            None => {
                let _ = tokio::io::copy(&mut input, &mut tokio::io::sink()).await;
                Ok(())
            }
        };
        drop(stop);
        let _ = reaped.await;
        written.map_err(|error| {
            let (pipe, error) = (Pipe::Stdout, Some(error.into()));
            Failure::from(Fault::Pipe { pipe, error }).effects(Effects::Unknown)
        })
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt as _;

    use super::*;
    use crate::tests::{bounded, root};

    /// A piped service reads what its call's input carries and its output comes back,
    /// and the end of the input answers the call only once its process is gone.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_piped_service_answers_its_inputs_end_once_its_process_is_gone() {
        let (root, directory) = root();
        let (mut written, input) = tokio::io::duplex(64);
        let script = "echo $$; exec cat";
        let service = Service {
            program: Program::Argv {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
            },
            cwd: TargetPath::new(directory.path().to_str().unwrap()),
            env: BTreeMap::new(),
            stdio: Stdio::Piped,
            input: Input::new(input),
        };
        let mut running = root.run(service);
        written.write_all(b"echoed\n").await.unwrap();
        let mut output = Vec::new();
        while !output.ends_with(b"echoed\n") {
            let StreamOutput(bytes) = bounded(running.event()).await.expect("output");
            output.extend(bytes);
        }
        let output = String::from_utf8(output).unwrap();
        let process = std::path::Path::new("/proc").join(output.lines().next().unwrap());
        assert!(process.exists(), "{output:?}");
        drop(written);
        assert!(matches!(bounded(running.end()).await, Ok(Ok(()))));
        assert!(!process.exists(), "the process outlived its call");
    }
}
