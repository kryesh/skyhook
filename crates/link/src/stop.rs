//! What asks a process to stop, and the rule every program here keeps for it: the first
//! request stops it in order, however long that takes, and a second ends it at once.

use std::io;

/// The status a process asked twice to stop exits with: an interrupted program's.
const ASKED_AGAIN: i32 = 130;

#[derive(Clone, Copy, Debug)]
pub enum Asked {
    Terminate,
    /// Ctrl-C, on Windows the one request there is.
    Interrupt,
    HangUp,
}

impl Asked {
    /// What a service stops on. A hang-up is left as the process found it: ignored when
    /// it was started under `nohup`, ending it at once otherwise.
    pub const SERVICE: &[Self] = &[Self::Terminate, Self::Interrupt];
    /// What a program run in a terminal stops on: those, and its terminal's hang-up.
    pub const TERMINAL: &[Self] = &[Self::Terminate, Self::Interrupt, Self::HangUp];

    #[cfg(unix)]
    fn signal(self) -> (tokio::signal::unix::SignalKind, &'static str) {
        use tokio::signal::unix::SignalKind;
        match self {
            Self::Terminate => (SignalKind::terminate(), "SIGTERM"),
            Self::Interrupt => (SignalKind::interrupt(), "SIGINT"),
            Self::HangUp => (SignalKind::hangup(), "SIGHUP"),
        }
    }
}

/// The requests to stop this process from now on. Watching one takes it from its
/// disposition, for as long as the process runs.
pub struct StopRequests(Watched);

#[cfg(unix)]
type Watched = Vec<(tokio::signal::unix::Signal, &'static str)>;

#[cfg(windows)]
type Watched = tokio::signal::windows::CtrlC;

impl StopRequests {
    /// Watch for `asked` from now on; on Windows, for Ctrl-C.
    pub fn watch(asked: &[Asked]) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let watched = asked.iter().map(|asked| {
                let (kind, name) = asked.signal();
                Ok((tokio::signal::unix::signal(kind)?, name))
            });
            Ok(Self(watched.collect::<io::Result<_>>()?))
        }
        #[cfg(windows)]
        {
            let _ = asked;
            Ok(Self(tokio::signal::windows::ctrl_c()?))
        }
    }

    /// The next request to arrive, by its signal's name.
    pub async fn next(&mut self) -> &'static str {
        #[cfg(unix)]
        {
            let waiting = self.0.iter_mut().map(|(signal, name)| {
                Box::pin(async move {
                    signal.recv().await;
                    *name
                })
            });
            futures_util::future::select_all(waiting).await.0
        }
        #[cfg(windows)]
        {
            self.0.recv().await;
            "Ctrl-C"
        }
    }

    /// What `starting` comes to, unless a request comes first, which it is left at, by
    /// the request's signal's name: a start-up can wait on anything.
    pub async fn unless<T>(
        &mut self,
        starting: impl Future<Output = T>,
    ) -> Result<T, &'static str> {
        tokio::select! {
            started = starting => Ok(started),
            signal = self.next() => Err(signal),
        }
    }

    /// From now on, the next request ends the process at once, as an exit does, once
    /// `said` is written to its standard error.
    pub fn then_exit(self, said: String) {
        self.then(move || {
            eprintln!("{said}");
            std::process::exit(ASKED_AGAIN);
        });
    }

    fn then(mut self, asked_again: impl FnOnce() + Send + 'static) {
        tokio::spawn(async move {
            self.next().await;
            asked_again();
        });
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    // The tests share their process's signal dispositions. Watching a signal only adds
    // to them, so any test may watch and raise the signals a service stops on, while
    // SIGHUP is the one test's that changes its disposition, and puts it back.

    /// A request after the one a program stops on is what ends it at once: the program
    /// is told its first, and the next does what it is to do then.
    #[tokio::test]
    async fn the_request_after_the_first_is_the_one_that_ends_a_process() {
        let mut requests = StopRequests::watch(Asked::SERVICE).unwrap();
        let raise = |signal| assert_eq!(unsafe { libc::raise(signal) }, 0);
        raise(libc::SIGTERM);
        assert_eq!(crate::tests::bounded(requests.next()).await, "SIGTERM");
        let (again, asked) = tokio::sync::oneshot::channel();
        requests.then(move || {
            let _ = again.send(());
        });
        raise(libc::SIGINT);
        crate::tests::bounded(asked).await.unwrap();
    }

    /// A request leaves what was starting, which may wait on what never comes, and
    /// says which request it was.
    #[tokio::test]
    async fn a_request_leaves_a_waiting_start_up() {
        let mut requests = StopRequests::watch(Asked::SERVICE).unwrap();
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        let started = requests.unless(std::future::pending::<()>());
        assert_eq!(crate::tests::bounded(started).await, Err("SIGTERM"));
    }

    /// Make SIGHUP's disposition `to`, and return what it was.
    fn hangup(to: &libc::sigaction) -> libc::sigaction {
        let mut was: libc::sigaction = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::sigaction(libc::SIGHUP, to, &mut was) }, 0);
        was
    }

    /// A service started with SIGHUP ignored, as `nohup` starts it, keeps ignoring it
    /// once it watches for stop requests.
    #[tokio::test]
    async fn a_hangup_ignored_at_a_services_start_stays_ignored() {
        let mut ignored: libc::sigaction = unsafe { std::mem::zeroed() };
        ignored.sa_sigaction = libc::SIG_IGN;
        let found = hangup(&ignored);
        let requests = StopRequests::watch(Asked::SERVICE);
        let watched = hangup(&found);
        requests.unwrap();
        assert_eq!(
            watched.sa_sigaction,
            libc::SIG_IGN,
            "SIGHUP is no longer ignored"
        );
    }
}
