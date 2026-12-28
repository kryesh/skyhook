//! The operations a connection carries: the worker's own, which every target serves,
//! or a set that adds to them what only some machines serve.
use std::fmt;

use serde::{Serialize, de::DeserializeOwned};

use super::serve::Call;
use crate::{local::Local, op::Operation};
use skyhook_base::path::TargetPath;

/// What a set's requests, events and ends are in a frame.
pub trait Payload: fmt::Debug + Serialize + DeserializeOwned + Send + Sync + 'static {}

impl<T: fmt::Debug + Serialize + DeserializeOwned + Send + Sync + 'static> Payload for T {}

/// The operations one kind of connection carries: the worker's own, which every kind
/// does, and those its kind adds. A set that adds operations is
/// [declared](crate::extend_operations) from the worker's, each under the worker's
/// name for it ahead of the set's own, so a worker's operation, its events and its
/// end are the same bytes on a connection of either kind.
pub trait Set: fmt::Debug + Sized + Send + Sync + 'static {
    /// The version of this set's wire: a worker serving the set writes it after the
    /// [`PREAMBLE`](super::PREAMBLE) and its client answers with its own, each as four
    /// big-endian bytes, so ends of different versions never decode each other's
    /// frames.
    const VERSION: u32;
    /// What performs the set's operations for one connection: this machine, with
    /// whatever the operations the set adds keep there.
    type Machine: AsRef<Local> + Clone + Send + Sync + 'static;
    type Op: Payload + From<Op>;
    type Events: Payload + From<EventFrame>;
    type Outcome: Payload + From<Outcome>;

    /// `frame` as the worker's own, when one of its operations emitted it.
    fn worker_events(frame: Self::Events) -> Option<EventFrame>;

    /// `outcome` as the worker's own, when one of its operations ended with it.
    fn worker_outcome(outcome: Self::Outcome) -> Option<Outcome>;

    /// The paths `op` acts on, as [`Operation::paths`] names them.
    fn paths(op: &mut Self::Op) -> Vec<&mut TargetPath>;

    fn serve(
        op: Self::Op,
        machine: &Self::Machine,
        call: Call<Self>,
    ) -> impl Future<Output = ()> + Send;
}

/// An operation's wire form on a connection that carries `S`: its request, events
/// and end among the set's, so no call is paired with another operation's answer.
pub trait Carried<S: Set>: Operation {
    fn into_request(self) -> S::Op;
    fn from_events(frame: S::Events) -> Option<Vec<Self::Event>>;
    fn from_outcome(outcome: S::Outcome) -> Option<Result<Self::End, Self::Error>>;
    fn into_events(events: Vec<Self::Event>) -> S::Events;
    fn into_outcome(answer: Result<Self::End, Self::Error>) -> S::Outcome;
}

/// One of the worker's operations, which any target performs, and its wire form
/// among them.
pub trait Wire: Operation<On = Local> {
    fn into_op(self) -> Op;
    fn events(frame: EventFrame) -> Option<Vec<Self::Event>>;
    fn answer(outcome: Outcome) -> Option<Result<Self::End, Self::Error>>;
    fn event_frame(events: Vec<Self::Event>) -> EventFrame;
    fn outcome(answer: Result<Self::End, Self::Error>) -> Outcome;
}

/// Every set carries the worker's operations.
impl<S: Set, O: Wire> Carried<S> for O {
    fn into_request(self) -> S::Op {
        self.into_op().into()
    }

    fn from_events(frame: S::Events) -> Option<Vec<O::Event>> {
        O::events(S::worker_events(frame)?)
    }

    fn from_outcome(outcome: S::Outcome) -> Option<Result<O::End, O::Error>> {
        O::answer(S::worker_outcome(outcome)?)
    }

    fn into_events(events: Vec<O::Event>) -> S::Events {
        O::event_frame(events).into()
    }

    fn into_outcome(answer: Result<O::End, O::Error>) -> S::Outcome {
        O::outcome(answer).into()
    }
}

/// The worker's operations, each named once: `$declare`, one of this crate's
/// declarations of a set, is given them ahead of `$rest`.
#[doc(hidden)]
#[macro_export]
macro_rules! __operations {
    ($declare:ident! $($rest:tt)*) => {
        $crate::$declare! {
            [
                Resolve, Read, Write, Replace, Remove, CreateDirs, Search, Glob, Exec, Fetch, Open,
                Workspace, Subdirectories, CreateDir, Rename, Copy, Offer
            ]
            $($rest)*
        }
    };
}

/// A set's request, event and end enums, each naming the `$worker` operations ahead
/// of the set's `$own`, and how `$set`'s machine performs each request.
#[doc(hidden)]
#[macro_export]
macro_rules! __frames {
    ($set:ty; [$($worker:ident),+] [$($own:ident),*]) => {
        #[derive(Debug, serde::Deserialize, serde::Serialize)]
        pub enum Op {
            $($worker($crate::op::$worker),)+
            $($own($own),)*
        }

        #[derive(Debug, serde::Deserialize, serde::Serialize)]
        pub enum EventFrame {
            $($worker(Vec<<$crate::op::$worker as $crate::op::Operation>::Event>),)+
            $($own(Vec<<$own as $crate::op::Operation>::Event>),)*
        }

        #[derive(Debug, serde::Deserialize, serde::Serialize)]
        pub enum Outcome {
            $($worker(Result<
                <$crate::op::$worker as $crate::op::Operation>::End,
                <$crate::op::$worker as $crate::op::Operation>::Error,
            >),)+
            $($own(Result<
                <$own as $crate::op::Operation>::End,
                <$own as $crate::op::Operation>::Error,
            >),)*
        }

        impl Op {
            fn paths(&mut self) -> Vec<&mut ::skyhook_base::path::TargetPath> {
                use $crate::op::Operation as _;
                match self {
                    $(Self::$worker(operation) => operation.paths(),)+
                    $(Self::$own(operation) => operation.paths(),)*
                }
            }

            async fn serve(
                self,
                machine: &<$set as $crate::protocol::Set>::Machine,
                call: $crate::protocol::serve::Call<$set>,
            ) {
                match self {
                    $(Self::$worker(operation) => call.run(operation, machine.as_ref()).await,)+
                    $(Self::$own(operation) => call.run(operation, machine).await,)*
                }
            }
        }
    };
}

/// The worker's own set: its operations' enums, and each operation's place in them.
#[doc(hidden)]
#[macro_export]
macro_rules! __worker {
    ([$($name:ident),+]) => {
        $crate::__frames! { Operations; [$($name),+] [] }

        $(impl Wire for $crate::op::$name {
            fn into_op(self) -> Op {
                Op::$name(self)
            }

            fn events(frame: EventFrame) -> Option<Vec<Self::Event>> {
                match frame {
                    EventFrame::$name(events) => Some(events),
                    _ => None,
                }
            }

            fn answer(outcome: Outcome) -> Option<Result<Self::End, Self::Error>> {
                match outcome {
                    Outcome::$name(answer) => Some(answer),
                    _ => None,
                }
            }

            fn event_frame(events: Vec<Self::Event>) -> EventFrame {
                EventFrame::$name(events)
            }

            fn outcome(answer: Result<Self::End, Self::Error>) -> Outcome {
                Outcome::$name(answer)
            }
        })+
    };
}

/// A set that adds `$own` to the worker's operations, served on `$machine` at
/// `$version`, with each of its own operations' place in it.
#[doc(hidden)]
#[macro_export]
macro_rules! __extended {
    ([$($worker:ident),+] $set:ident on $machine:ty, version $version:expr; $($own:ident),+ $(,)?) => {
        $crate::__frames! { $set; [$($worker),+] [$($own),+] }

        impl From<$crate::protocol::Op> for Op {
            fn from(op: $crate::protocol::Op) -> Self {
                match op {
                    $($crate::protocol::Op::$worker(operation) => Self::$worker(operation),)+
                }
            }
        }

        impl From<$crate::protocol::EventFrame> for EventFrame {
            fn from(frame: $crate::protocol::EventFrame) -> Self {
                match frame {
                    $($crate::protocol::EventFrame::$worker(events) => Self::$worker(events),)+
                }
            }
        }

        impl From<$crate::protocol::Outcome> for Outcome {
            fn from(outcome: $crate::protocol::Outcome) -> Self {
                match outcome {
                    $($crate::protocol::Outcome::$worker(answer) => Self::$worker(answer),)+
                }
            }
        }

        impl $crate::protocol::Set for $set {
            const VERSION: u32 = $version;
            type Machine = $machine;
            type Op = Op;
            type Events = EventFrame;
            type Outcome = Outcome;

            fn worker_events(frame: EventFrame) -> Option<$crate::protocol::EventFrame> {
                match frame {
                    $(EventFrame::$worker(events) => {
                        Some($crate::protocol::EventFrame::$worker(events))
                    })+
                    _ => None,
                }
            }

            fn worker_outcome(outcome: Outcome) -> Option<$crate::protocol::Outcome> {
                match outcome {
                    $(Outcome::$worker(answer) => Some($crate::protocol::Outcome::$worker(answer)),)+
                    _ => None,
                }
            }

            fn paths(op: &mut Op) -> Vec<&mut ::skyhook_base::path::TargetPath> {
                op.paths()
            }

            fn serve(
                op: Op,
                machine: &$machine,
                call: $crate::protocol::serve::Call<Self>,
            ) -> impl Future<Output = ()> + Send {
                op.serve(machine, call)
            }
        }

        $(impl $crate::protocol::Carried<$set> for $own {
            fn into_request(self) -> Op {
                Op::$own(self)
            }

            fn from_events(frame: EventFrame) -> Option<Vec<Self::Event>> {
                match frame {
                    EventFrame::$own(events) => Some(events),
                    _ => None,
                }
            }

            fn from_outcome(outcome: Outcome) -> Option<Result<Self::End, Self::Error>> {
                match outcome {
                    Outcome::$own(answer) => Some(answer),
                    _ => None,
                }
            }

            fn into_events(events: Vec<Self::Event>) -> EventFrame {
                EventFrame::$own(events)
            }

            fn into_outcome(answer: Result<Self::End, Self::Error>) -> Outcome {
                Outcome::$own(answer)
            }
        })+
    };
}

/// Declare a set that adds operations to the worker's:
/// `Set on Machine, version VERSION; Operation, ...`, where `Set` is a type the
/// frames of its connections are named for, `Machine` what serves one connection of
/// it, and each `Operation` a type in scope that `Machine` performs. This declares
/// the set's `Op`, `EventFrame` and `Outcome`, in which the worker's operations keep
/// their names ahead of the set's own, and implements [`Set`] for the set and
/// [`Carried`] for each of its own operations.
#[macro_export]
macro_rules! extend_operations {
    ($($declaration:tt)+) => {
        $crate::__operations! { __extended! $($declaration)+ }
    };
}

/// The worker's own operations, as the set a shim serves.
#[derive(Debug)]
pub enum Operations {}

crate::__operations! { __worker! }

impl Set for Operations {
    const VERSION: u32 = super::VERSION;
    type Machine = Local;
    type Op = Op;
    type Events = EventFrame;
    type Outcome = Outcome;

    fn worker_events(frame: EventFrame) -> Option<EventFrame> {
        Some(frame)
    }

    fn worker_outcome(outcome: Outcome) -> Option<Outcome> {
        Some(outcome)
    }

    fn paths(op: &mut Op) -> Vec<&mut TargetPath> {
        op.paths()
    }

    fn serve(op: Op, machine: &Local, call: Call<Self>) -> impl Future<Output = ()> + Send {
        op.serve(machine, call)
    }
}
