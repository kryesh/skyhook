//! A script's own thread: its isolate, the host functions it installs, and the
//! loop that settles their promises as host work on Tokio completes. Isolates
//! cannot move between threads, so a script never runs on a Tokio worker.

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    pin::Pin,
    time::{Duration, Instant},
};

use futures_util::future::BoxFuture;
use tokio::{runtime::Handle, task::JoinSet};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use crate::{
    Failure, Finished, JsError, MemoryLimits, SubmittedSource,
    engine::{self, Engine},
};

/// The script thread's own stack, well above the stack V8 limits JavaScript to,
/// so deep recursion throws a RangeError whatever `RUST_MIN_STACK` says.
const STACK: usize = 8 * 1024 * 1024;

/// Requests are issued synchronously on the script thread. The host can publish
/// them as a batch when JavaScript yields, before any response task runs.
pub trait Requests: Send + 'static {
    fn issue(&mut self, request: String) -> BoxFuture<'static, String>;
    fn start_turn(&mut self) {}
}

impl<F> Requests for F
where
    F: FnMut(String) -> BoxFuture<'static, String> + Send + 'static,
{
    fn issue(&mut self, request: String) -> BoxFuture<'static, String> {
        self(request)
    }
}

/// Receives console lines on the script thread, flushing before the script waits.
pub trait Console: Send + 'static {
    fn log(&mut self, line: &str, stderr: bool) -> Result<(), String>;
    fn flush(&mut self);
}

/// The script's host state, kept in its isolate for the host functions.
pub struct Host {
    requests: Box<dyn Requests>,
    console: Box<dyn Console>,
    limits: MemoryLimits,
    started: Instant,
    /// Cancellation, or the caller letting go of the script.
    stop: CancellationToken,
    /// Work issued since the loop last waited: it starts only once JavaScript
    /// yields, so calls issued together are all published before any runs.
    issued: Vec<(v8::Global<v8::PromiseResolver>, BoxFuture<'static, String>)>,
    calls: JoinSet<String>,
    pending: HashMap<tokio::task::Id, v8::Global<v8::PromiseResolver>>,
    /// Sleeps by the deadline taken at their call, then the order they were made,
    /// so sleeps that come due together settle as they were issued.
    sleeps: BTreeMap<(Instant, u64), v8::Global<v8::PromiseResolver>>,
    /// Each queued sleep's deadline by its number, which is how JavaScript wakes it.
    deadlines: HashMap<u64, Instant>,
    slept: u64,
    /// Whether a due sleep goes before a completed call when both are ready; it
    /// alternates, so neither can starve the other.
    sleeps_first: bool,
}

impl Host {
    pub fn new(
        requests: impl Requests,
        console: impl Console,
        limits: MemoryLimits,
        stop: CancellationToken,
    ) -> Self {
        Self {
            requests: Box::new(requests),
            console: Box::new(console),
            limits,
            stop: stop.child_token(),
            started: Instant::now(),
            issued: Vec::new(),
            calls: JoinSet::new(),
            pending: HashMap::new(),
            sleeps: BTreeMap::new(),
            deadlines: HashMap::new(),
            slept: 0,
            sleeps_first: true,
        }
    }
}

/// Runs the script on its own thread, returning its outcome and the host work
/// still in flight when it ended.
pub async fn run(
    source: SubmittedSource,
    config: String,
    host: Host,
) -> (Result<Finished, JsError>, JoinSet<String>) {
    on_thread(source, config, host, Finished::decode).await
}

/// Keep the runtime's envelope encoded for a host on another machine.
pub async fn run_encoded(
    source: SubmittedSource,
    config: String,
    host: Host,
) -> (Result<String, JsError>, JoinSet<String>) {
    on_thread(source, config, host, Ok).await
}

// Finish a local decode on the script thread, after releasing the isolate,
// rather than parsing an arbitrarily large result on a Tokio worker.
async fn on_thread<T: Send + 'static>(
    source: SubmittedSource,
    config: String,
    host: Host,
    finish: fn(String) -> Result<T, JsError>,
) -> (Result<T, JsError>, JoinSet<String>) {
    let runtime = Handle::current();
    let _abandoned = host.stop.clone().drop_guard();
    let (sender, outcome) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("skyhook-script".into())
        .stack_size(STACK)
        .spawn(move || {
            let (outcome, calls) = execute(&runtime, &source, &config, host);
            let _ = sender.send((outcome.and_then(finish), calls));
        });
    if let Err(error) = spawned {
        return (
            Err(JsError::Initialization(error.to_string())),
            JoinSet::new(),
        );
    }
    outcome.await.expect("a script thread reports its outcome")
}

fn execute(
    runtime: &Handle,
    source: &SubmittedSource,
    config: &str,
    host: Host,
) -> (Result<String, JsError>, JoinSet<String>) {
    let _entered = runtime.enter();
    let limits = host.limits;
    let mut engine = match Engine::new(limits) {
        Ok(engine) => engine,
        Err(error) => return (Err(JsError::Initialization(error)), host.calls),
    };
    let (stop, isolate) = (host.stop.clone(), engine.isolate.thread_safe_handle());
    let _terminate = AbortOnDropHandle::new(runtime.spawn(async move {
        stop.cancelled().await;
        isolate.terminate_execution();
    }));
    engine.isolate.set_slot(host);
    let outcome = {
        v8::scope!(let scope, &mut engine.isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        match functions(scope) {
            Some(host) => script(scope, config, source, host, |scope| {
                settle_next(runtime, scope)
            }),
            None => Err(JsError::Initialization(
                "could not create the host functions".into(),
            )),
        }
    };
    let outcome = if engine.exhausted() {
        Err(JsError::HeapLimit(limits.heap))
    } else {
        outcome
    };
    let host = engine
        .isolate
        .remove_slot::<Host>()
        .expect("the isolate keeps its host");
    (outcome, host.calls)
}

/// Waits for the next sleep to come due or host work to settle its promise, or
/// for the script to stop.
fn settle_next(runtime: &Handle, scope: &mut v8::PinScope<'_, '_>) -> Result<(), JsError> {
    enum Next {
        Woken(v8::Global<v8::PromiseResolver>),
        Settled(v8::Global<v8::PromiseResolver>, String),
    }
    let Host {
        requests,
        console,
        stop,
        issued,
        calls,
        pending,
        sleeps,
        deadlines,
        sleeps_first,
        ..
    } = scope
        .get_slot_mut::<Host>()
        .expect("the isolate keeps its host");
    console.flush();
    requests.start_turn();
    for (resolver, task) in issued.drain(..) {
        pending.insert(calls.spawn(task).id(), resolver);
    }
    let due = sleeps.first_key_value().map(|(&(deadline, _), _)| deadline);
    let next = runtime.block_on(async {
        let woken = async {
            let Some(due) = due else {
                return std::future::pending().await;
            };
            // An overdue sleep is ready now, without a turn of the runtime's timer.
            if due > Instant::now() {
                tokio::time::sleep_until(due.into()).await;
            }
            let ((_, slept), resolver) = sleeps.pop_first().expect("the due sleep is queued");
            deadlines.remove(&slept);
            Next::Woken(resolver)
        };
        let settled = async {
            let Some(settled) = calls.join_next_with_id().await else {
                return std::future::pending().await;
            };
            let (task, response) =
                settled.unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
            let resolver = pending
                .remove(&task)
                .expect("a host task's promise awaits it");
            Next::Settled(resolver, response)
        };
        tokio::pin!(woken, settled);
        let (first, second): (
            Pin<&mut dyn Future<Output = Next>>,
            Pin<&mut dyn Future<Output = Next>>,
        ) = if *sleeps_first {
            (woken, settled)
        } else {
            (settled, woken)
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => None,
            next = first => Some(next),
            next = second => Some(next),
        }
    });
    *sleeps_first = !matches!(next, Some(Next::Woken(_)));
    let Some(next) = next else {
        return Err(JsError::Cancelled);
    };
    v8::scope!(let scope, scope);
    match next {
        Next::Woken(resolver) => {
            let undefined = v8::undefined(scope).into();
            v8::Local::new(scope, resolver).resolve(scope, undefined)
        }
        Next::Settled(resolver, response) => {
            let resolver = v8::Local::new(scope, resolver);
            match v8::String::new(scope, &response) {
                Some(response) => resolver.resolve(scope, response.into()),
                None => resolver.reject(
                    scope,
                    error(scope, "the host response is too large to be a string"),
                ),
            }
        }
    };
    Ok(())
}

fn error<'s>(scope: &v8::PinScope<'s, '_>, message: &str) -> v8::Local<'s, v8::Value> {
    let message = v8::String::new(scope, message).unwrap_or_else(|| v8::String::empty(scope));
    v8::Exception::error(scope, message)
}

/// Returns a promise for the host, with its resolver.
fn promise(
    scope: &mut v8::PinScope<'_, '_>,
    mut returned: v8::ReturnValue<v8::Value>,
) -> Option<v8::Global<v8::PromiseResolver>> {
    let resolver = v8::PromiseResolver::new(scope)?;
    returned.set(resolver.get_promise(scope).into());
    Some(v8::Global::new(scope, resolver))
}

/// The script's tool call, sleep, wake, console and clock functions, in the order
/// the runtime's `install` takes them.
fn functions<'s>(scope: &mut v8::PinScope<'s, '_>) -> Option<[v8::Local<'s, v8::Value>; 5]> {
    Some([
        v8::Function::new(scope, call)?.into(),
        v8::Function::new(scope, sleep)?.into(),
        v8::Function::new(scope, wake)?.into(),
        v8::Function::new(scope, log)?.into(),
        v8::Function::new(scope, now)?.into(),
    ])
}

fn call(
    scope: &mut v8::PinScope<'_, '_>,
    arguments: v8::FunctionCallbackArguments,
    returned: v8::ReturnValue<v8::Value>,
) {
    let request = arguments.get(0).to_rust_string_lossy(scope);
    let host = scope
        .get_slot_mut::<Host>()
        .expect("the isolate keeps its host");
    let task = host.requests.issue(request);
    if let Some(resolver) = promise(scope, returned) {
        let host = scope
            .get_slot_mut::<Host>()
            .expect("the isolate keeps its host");
        host.issued.push((resolver, task));
    }
}

/// `[promise, number]`: the sleep, and the number that wakes it. Take the deadline
/// at the call, rejecting delays the clock cannot represent.
fn sleep(
    scope: &mut v8::PinScope<'_, '_>,
    arguments: v8::FunctionCallbackArguments,
    mut returned: v8::ReturnValue<v8::Value>,
) {
    let deadline = arguments
        .get(0)
        .try_cast::<v8::Number>()
        .ok()
        .map(|ms| ms.value())
        .filter(|ms| *ms >= 0.0)
        .and_then(|ms| Duration::try_from_secs_f64(ms / 1000.0).ok())
        .and_then(|delay| Instant::now().checked_add(delay));
    let Some(deadline) = deadline else {
        super::web::throw(
            scope,
            v8::Exception::type_error,
            "sleep(ms) requires a nonnegative number of milliseconds within the clock's range",
        );
        return;
    };
    let Some(resolver) = v8::PromiseResolver::new(scope) else {
        return;
    };
    let promise = resolver.get_promise(scope).into();
    let resolver = v8::Global::new(scope, resolver);
    let host = scope
        .get_slot_mut::<Host>()
        .expect("the isolate keeps its host");
    host.slept += 1;
    let slept = host.slept;
    host.deadlines.insert(slept, deadline);
    host.sleeps.insert((deadline, slept), resolver);
    let number = v8::Number::new(scope, slept as f64).into();
    returned.set(v8::Array::new_with_elements(scope, &[promise, number]).into());
}

/// Settles a sleep before its deadline, as clearing its timer does, so nothing
/// waits for it.
fn wake(
    scope: &mut v8::PinScope<'_, '_>,
    arguments: v8::FunctionCallbackArguments,
    _: v8::ReturnValue<v8::Value>,
) {
    let Some(slept) = arguments.get(0).integer_value(scope) else {
        return;
    };
    let host = scope
        .get_slot_mut::<Host>()
        .expect("the isolate keeps its host");
    let slept = u64::try_from(slept).unwrap_or_default();
    let woken =
        (host.deadlines.remove(&slept)).and_then(|deadline| host.sleeps.remove(&(deadline, slept)));
    if let Some(resolver) = woken {
        let undefined = v8::undefined(scope).into();
        v8::Local::new(scope, resolver).resolve(scope, undefined);
    }
}

fn log(
    scope: &mut v8::PinScope<'_, '_>,
    arguments: v8::FunctionCallbackArguments,
    _: v8::ReturnValue<v8::Value>,
) {
    let text = arguments.get(0).to_rust_string_lossy(scope);
    let stderr = arguments.get(1).is_true();
    let host = scope
        .get_slot_mut::<Host>()
        .expect("the isolate keeps its host");
    if let Err(failure) = host.console.log(&text, stderr) {
        let exception = error(scope, &failure);
        scope.throw_exception(exception);
    }
}

fn now(
    scope: &mut v8::PinScope<'_, '_>,
    _: v8::FunctionCallbackArguments,
    mut returned: v8::ReturnValue<v8::Value>,
) {
    let started = scope
        .get_slot::<Host>()
        .expect("the isolate keeps its host")
        .started;
    returned.set_double(started.elapsed().as_secs_f64() * 1000.0);
}

/// Installs the runtime with `host` (its tool call, sleep, wake, console and clock
/// functions), then runs the submitted body to its outcome. `settle_next`
/// waits while every promise the script awaits is pending.
pub(super) fn script<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    config: &str,
    source: &SubmittedSource,
    host: [v8::Local<'s, v8::Value>; 5],
    mut settle_next: impl FnMut(&mut v8::PinScope<'_, '_>) -> Result<(), JsError>,
) -> Result<String, JsError> {
    v8::tc_scope!(let scope, scope);
    let runtime = engine::runtime(scope);
    let export = |scope: &v8::PinScope<'s, '_>, name| -> Option<v8::Local<'s, v8::Function>> {
        let key = v8::String::new(scope, name)?;
        runtime?.get(scope, key.into())?.try_into().ok()
    };
    let (Some(install), Some(run), Some(fail)) = (
        export(scope, "install"),
        export(scope, "run"),
        export(scope, "fail"),
    ) else {
        return Err(JsError::Initialization(
            "the runtime snapshot lacks its entry points".into(),
        ));
    };
    let config = v8::String::new(scope, config).and_then(|config| v8::json::parse(scope, config));
    let config = config.ok_or_else(|| raised(scope, JsError::Initialization))?;
    let undefined = v8::undefined(scope).into();
    let [call, sleep, wake, log, now] = host;
    install
        .call(scope, undefined, &[config, call, sleep, wake, log, now])
        .ok_or_else(|| raised(scope, JsError::Initialization))?;
    let Some(module) = source.compile(scope) else {
        let error = scope
            .exception()
            .ok_or_else(|| raised(scope, JsError::Syntax))?;
        return Err(JsError::Syntax(thrown(scope, fail, error)?.message));
    };
    // Only input that closes the wrapper early runs anything before the body.
    let evaluated = (module.instantiate_module(scope, engine::resolve))
        .and_then(|_| module.evaluate(scope))
        .and_then(|promise| promise.try_cast::<v8::Promise>().ok());
    let evaluated = match evaluated {
        Some(promise) => settle(scope, promise, &mut settle_next)?,
        None => Err(scope
            .exception()
            .ok_or_else(|| raised(scope, JsError::Execution))?),
    };
    if let Err(error) = evaluated {
        return Err(JsError::Failure {
            failure: thrown(scope, fail, error)?,
            returned: Box::default(),
        });
    }
    let body = (module.get_module_namespace().to_object(scope))
        .zip(v8::String::new(scope, "default"))
        .and_then(|(namespace, key)| namespace.get(scope, key.into()));
    let promise = (body.and_then(|body| run.call(scope, undefined, &[body])))
        .and_then(|promise| promise.try_cast::<v8::Promise>().ok())
        .ok_or_else(|| raised(scope, JsError::Execution))?;
    match settle(scope, promise, &mut settle_next)? {
        Ok(encoded) => Ok(encoded.to_rust_string_lossy(scope)),
        Err(error) => Err(JsError::Execution(error.to_rust_string_lossy(scope))),
    }
}

/// Runs microtasks and V8's own foreground tasks, and waits for host work between
/// them, until `promise` settles: its value, or the reason it was rejected.
fn settle<'s>(
    scope: &mut v8::PinnedRef<'s, v8::TryCatch<v8::HandleScope>>,
    promise: v8::Local<'s, v8::Promise>,
    settle_next: &mut impl FnMut(&mut v8::PinScope<'_, '_>) -> Result<(), JsError>,
) -> Result<Result<v8::Local<'s, v8::Value>, v8::Local<'s, v8::Value>>, JsError> {
    loop {
        scope.perform_microtask_checkpoint();
        while engine::pump(scope) {
            scope.perform_microtask_checkpoint();
        }
        if terminated(scope) {
            return Err(JsError::Cancelled);
        }
        match promise.state() {
            v8::PromiseState::Pending => settle_next(scope)?,
            v8::PromiseState::Fulfilled => return Ok(Ok(promise.result(scope))),
            v8::PromiseState::Rejected => return Ok(Err(promise.result(scope))),
        }
    }
}

/// The failure a thrown value reports.
fn thrown(
    scope: &mut v8::PinnedRef<'_, v8::TryCatch<v8::HandleScope>>,
    fail: v8::Local<'_, v8::Function>,
    error: v8::Local<'_, v8::Value>,
) -> Result<Failure, JsError> {
    let undefined = v8::undefined(scope).into();
    let encoded =
        (fail.call(scope, undefined, &[error])).ok_or_else(|| raised(scope, JsError::Execution))?;
    serde_json::from_str(&encoded.to_rust_string_lossy(scope))
        .map_err(|error| JsError::InvalidOutput(error.to_string()))
}

fn terminated(scope: &v8::PinnedRef<'_, v8::TryCatch<v8::HandleScope>>) -> bool {
    scope.has_terminated() || scope.is_execution_terminating()
}

/// What a call that returned nothing raised: termination, or its exception.
fn raised(
    scope: &v8::PinnedRef<'_, v8::TryCatch<v8::HandleScope>>,
    failure: impl FnOnce(String) -> JsError,
) -> JsError {
    if terminated(scope) {
        JsError::Cancelled
    } else {
        failure(engine::exception(scope))
    }
}
