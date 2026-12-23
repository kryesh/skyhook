//! Sandboxed JavaScript with an asynchronous host and a per-script console.

mod bridge;
mod engine;
mod isolate;
mod source;
mod urls;
mod web;

pub use bridge::{
    Absent, Failure, Finished, HostRequest, HostResponse, JsError, Presented, Returned,
};
pub use engine::MemoryLimits;
pub use isolate::{Console, Host, Requests, run, run_encoded};
pub use source::{FILENAME, MAX_SOURCE_BYTES, SubmittedSource};

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;

    use super::{Console, FILENAME, Finished, Host, MemoryLimits, SubmittedSource, isolate, run};

    const LIMITS: MemoryLimits = MemoryLimits {
        heap: 32 * 1024 * 1024,
        buffers: 32 * 1024 * 1024,
    };

    fn config() -> String {
        format!(
            r#"{{"builders":["echo"],"terminal":["completed","failed","cancelled","interrupted"],"filename":"{FILENAME}"}}"#
        )
    }

    #[tokio::test]
    async fn dropping_a_run_releases_a_busy_isolate_and_its_pending_call() {
        struct Lines(tokio::sync::mpsc::UnboundedSender<()>);

        impl Console for Lines {
            fn log(&mut self, _: &str, _: bool) -> Result<(), String> {
                self.0.send(()).unwrap();
                Ok(())
            }

            fn flush(&mut self) {}
        }

        let stop = CancellationToken::new();
        let (sender, mut started) = tokio::sync::mpsc::unbounded_channel();
        let console = Lines(sender.clone());
        let host = Host::new(
            move |_| -> futures_util::future::BoxFuture<'static, String> {
                let sender = sender.clone();
                Box::pin(async move {
                    sender.send(()).unwrap();
                    std::future::pending().await
                })
            },
            console,
            LIMITS,
            stop.clone(),
        );
        let source =
            SubmittedSource::new("receive(); await sleep(0); console.log('busy'); for (;;) {}");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                _ = run(source, config(), host) => panic!("the loop cannot finish"),
                () = async {
                    // Both the call and the synchronous loop must be running before drop.
                    started.recv().await.unwrap();
                    started.recv().await.unwrap();
                } => {}
            }
            assert_eq!(started.recv().await, None);
        })
        .await
        .unwrap();
        assert!(!stop.is_cancelled());
    }

    const MOCK_HOST: &str = r#"
const __testCalls = [];
function __skyhookHostCall(encoded) {
  const request = JSON.parse(encoded);
  __testCalls.push(request);
  if (request.type === "receive") {
    return JSON.stringify({outcome: "ok", value: {id: 99, state: "completed"}, presented: {}});
  }
  const presented = {"/result/value": "complete"};
  if (Array.isArray(request.arguments.value)) presented["/result/value/0"] = "ends";
  return JSON.stringify({outcome: "ok", value: {
    id: __testCalls.length, state: "completed", result: request.arguments,
  }, presented});
}
function __skyhookConsoleLog(message) {
  throw new Error(`unexpected console output: ${message}`);
}
function __skyhookHostSleep() {
  return [Promise.resolve(), 0];
}
function __skyhookHostWake() {}
"#;

    fn evaluate_wrapper_envelope(source: &str) -> Finished {
        fn eval<'s>(scope: &v8::PinScope<'s, '_>, text: &str) -> v8::Local<'s, v8::Value> {
            let text = v8::String::new(scope, text).unwrap();
            let script = v8::Script::compile(scope, text, None).expect("mock host compiles");
            script.run(scope).expect("mock host runs")
        }
        let mut engine = super::engine::Engine::new(LIMITS).expect("script isolate");
        // Termination ends a synchronous scheduling loop that never yields; a
        // mutable zero/NaN pool limit used to spin.
        let (finished, watched) = std::sync::mpsc::channel::<()>();
        let isolate = engine.isolate.thread_safe_handle();
        let watchdog = std::thread::spawn(move || {
            let deadline = std::time::Duration::from_secs(5);
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = watched.recv_timeout(deadline)
            {
                isolate.terminate_execution();
            }
        });
        let outcome = {
            v8::scope!(let scope, &mut engine.isolate);
            let context = v8::Context::new(scope, Default::default());
            let scope = &mut v8::ContextScope::new(scope, context);
            eval(scope, MOCK_HOST);
            let host = [
                "request => __skyhookHostCall(request)",
                "ms => __skyhookHostSleep(ms)",
                "sleep => __skyhookHostWake(sleep)",
                "text => __skyhookConsoleLog(text)",
                "() => 0",
            ]
            .map(|function| eval(scope, function));
            let source = SubmittedSource::new(source);
            isolate::script(scope, &config(), &source, host, |_| {
                panic!("the wrapper awaits what no pending host work settles")
            })
        };
        drop(finished);
        watchdog.join().unwrap();
        outcome
            .and_then(Finished::decode)
            .expect("finish wrapper before the watchdog deadline")
    }

    pub(super) fn evaluate_wrapper(source: &str) -> Value {
        let Finished { returned, failure } = evaluate_wrapper_envelope(source);
        assert!(failure.is_none(), "wrapper failed: {failure:?}");
        returned.value
    }

    #[test]
    fn pool_accepts_native_arrays_completion_order_and_early_close() {
        // A failure whatever is thrown still settles its task.
        let value = evaluate_wrapper(
            r#"
const values = [2, 3];
const stream = pool(2, values, async value => value * 2);
const tasks = values.map(value => async () => {
  if (value === 3) throw new Error("three");
  return value * 3;
});
const jobs = pool(2, tasks);
values.pop(); tasks.pop();
const pooled = await Array.fromAsync(stream), settled = await Array.fromAsync(jobs);
const thrown = [{tag: "structured"}, Object.create(null), {get message() { throw 0; }}];
for await (const {index, error} of pool(1, thrown.map(value => () => { throw value; }))) {
  settled.push({index, same: error === thrown[index]});
}
const rejected = [];
for (const call of [
  () => pool(1, values, null),
  () => pool(1, [...tasks, null]),
  () => pool(1, new Map()),
  () => pool(1, tasks, undefined, {wake: 0}),
  () => pool(0, values, x => x),
  () => pool(1.5, tasks),
  () => pool(NaN, () => [], x => x),
]) {
  try { call(); } catch (error) { rejected.push(error.name); }
}
return {pooled, settled, rejected};
"#,
        );
        assert_eq!(
            value,
            json!({
                "pooled": [{ "index":0, "value":4 }, { "index":1, "value":6 }],
                "settled": [
                    {"index":0,"value":6}, {"index":1,"error":{"name":"Error","message":"three"}},
                    {"index":0,"same":true}, {"index":1,"same":true}, {"index":2,"same":true},
                ],
                "rejected": ["TypeError", "TypeError", "TypeError", "TypeError",
                             "RangeError", "RangeError", "RangeError"],
            })
        );
        let value = evaluate_wrapper(
            r#"
const gates = Array.from({length: 4}, () => Promise.withResolvers()), started = [];
const iterator = pool(2, gates, async (gate, index) => {
  started.push(index);
  const value = await gate.promise;
  if (value === "fail") throw new Error("late failure");
  return value;
});
const pending = iterator.next(); gates[1].resolve("second");
const first = await pending;
const next = iterator.next(); gates[2].resolve("third");
const second = await next;
const closing = iterator.return(); gates[0].resolve("fail");
await closing;
return {first, second, started};
"#,
        );
        assert_eq!(value["first"]["value"]["index"], 1);
        assert_eq!(value["second"]["value"]["index"], 2);
        assert_eq!(value["started"], json!([0, 1, 2]));
    }

    #[test]
    fn pool_consumes_a_live_map_and_allows_retries_after_completion() {
        let value = evaluate_wrapper(
            r#"
const queue = new Map([[1, "first"]]), order = [];
const gate = Promise.withResolvers();
let woke = false;
const wake = () => {
  if (woke) return new Promise(() => {});
  woke = true;
  return "add";
};
for await (const r of pool(1, queue, async (item, key) => {
  if (item === "first") await gate.promise;
  if (key === "b") throw item;
  return item.length;
}, {wake})) {
  order.push([r, ...queue]);
  if (r.wake === "add") {
    queue.set(1, "duplicate").set("b", "bad");
    gate.resolve();
  }
  if (r.item === "first") queue.set(1, "retry");
  if (r.item === "retry") queue.set("c", "end");
}
return order;
"#,
        );
        assert_eq!(
            value,
            json!([
                [{"wake":"add"}],
                [{"key":1,"item":"first","value":5}, ["b","bad"]],
                [{"key":"b","item":"bad","error":"bad"}, [1,"retry"]],
                [{"key":1,"item":"retry","value":5}],
                [{"key":"c","item":"end","value":3}],
            ])
        );
    }

    #[test]
    fn pool_leaves_unstarted_map_entries_and_drains_active_work_on_break() {
        let value = evaluate_wrapper(
            r#"
const queue = new Map([["a", 1], ["b", 2], ["c", 3], ["d", 4]]);
const gate = Promise.withResolvers(), finished = [];
for await (const r of pool(2, queue, async item => {
  if (item === 2) await gate.promise;
  finished.push((await tool.echo({value: item}).unwrap()).value);
})) {
  if (r.key === "a") {
    queue.delete("c");
    queue.set("b", 0).set("c", 5);
  } else {
    gate.resolve();
    break;
  }
}
return {finished: [...finished], pending: [...queue]};
"#,
        );
        assert_eq!(value, json!({"finished": [1, 4, 2], "pending": [["c", 5]]}));
    }

    /// A feed refills from `next` as items complete, keeps the items beyond its free slots
    /// for later, never runs one key twice at once, returns failures and wake-ups as
    /// values, and releases a wake still pending when it ends.
    #[test]
    fn pool_feeds_ready_items_by_key() {
        let value = evaluate_wrapper(
            r#"
const queue = [["a", 1], ["a", 0], ["b", 2], ["a", 3], ["c", 4]];
const asked = [], order = [], live = new Set();
let overlap = false, released = 0, wakes = 0;
const gates = [];
const feed = pool(2, async (running, free) => {
  asked.push([free, ...running]);
  return queue.splice(0);
}, async (n, key) => {
  if (live.has(key)) overlap = true;
  live.add(key);
  await new Promise(resolve => gates.push(resolve));
  live.delete(key);
  if (n === 4) throw new Error("four");
  return n * 2;
}, {wake: () => {
  wakes++;
  if (wakes === 1) return "ping";
  return Object.defineProperty(new Promise(() => {}), "release", {value: () => released++});
}});
for await (const r of feed) {
  order.push(r);
  gates.shift()?.();
}
return {order, asked, overlap, released, wakes};
"#,
        );
        assert_eq!(
            value,
            json!({
                "order": [
                    {"wake":"ping"}, {"key":"a","item":1,"value":2}, {"key":"b","item":2,"value":4},
                    {"key":"a","item":3,"value":6}, {"key":"c","item":4,"error":{"name":"Error","message":"four"}},
                ],
                "asked": [[2], [1, ["c", 4]], [2]],
                "overlap": false,
                "released": 1,
                "wakes": 2,
            })
        );
    }

    #[test]
    fn pool_rejects_malformed_pairs_and_invalid_keys() {
        let value = evaluate_wrapper(
            r#"
const rejected = [];
for (const source of [
  () => [{key: "a"}], () => ["ab"], () => [[1]], () => [[null, "item"]], new Map([[null, "item"]]),
]) {
  const feed = pool(1, source, item => item);
  try { await feed.next(); rejected.push(false); } catch (error) { rejected.push(error instanceof TypeError); }
}
return rejected;
"#,
        );
        assert_eq!(value, json!([true, true, true, true, true]));
    }

    /// `JSON.parse` given a value a tool already decoded returns a copy of it, reviver applied.
    #[test]
    fn json_parse_takes_a_decoded_value_as_itself() {
        let source = "const decoded = {a: [1, {b: 2}]}; const copy = JSON.parse(decoded);
copy.a.push(3);
const revived = JSON.parse({n: 1}, (_, x) => typeof x === 'number' ? x + 1 : x);
return {copy, decoded, revived, text: JSON.parse('[1]')};";
        assert_eq!(
            evaluate_wrapper(source),
            json!({"copy": {"a": [1, {"b": 2}, 3]}, "decoded": {"a": [1, {"b": 2}]},
                   "revived": {"n": 2}, "text": [1]})
        );
    }

    #[test]
    fn response_methods_are_runtime_only_and_do_not_decorate_user_json() {
        let result = evaluate_wrapper(
            r#"
const payload = {id:7, state:"completed", result:null};
const call = tool.echo({value:payload});
const [response, result] = await Promise.all([call, call.unwrap()]);
const encoded = JSON.stringify(response);
const received = await receive();
let logged;
__skyhookConsoleLog = message => { logged = message; };
console.log(response);
return {
  response, encoded, logged,
  nonEnumerable:!Object.getOwnPropertyDescriptor(response, "unwrap").enumerable,
  samePayload:response.unwrap() === response.result && result === response.result,
  plainPayload:typeof response.result.unwrap === "undefined"
    && typeof response.result.value.unwrap === "undefined",
  plainReceive:typeof received.unwrap === "undefined", received,
};
"#,
        );
        for key in [
            "nonEnumerable",
            "samePayload",
            "plainPayload",
            "plainReceive",
        ] {
            assert_eq!(result[key], true, "{key}: {result}");
        }
        let response = &result["response"];
        for key in ["encoded", "logged"] {
            assert_eq!(
                serde_json::from_str::<Value>(result[key].as_str().unwrap()).unwrap(),
                *response
            );
        }
        assert_eq!(result["received"], json!({"id":99,"state":"completed"}));
    }

    /// `unwrap()` returns a completed view's result, its state absent or not, and
    /// throws with the view for any other state.
    #[test]
    fn unwrap_returns_completed_results_and_throws_otherwise() {
        let result = evaluate_wrapper(
            r#"
const results = [], unwrapped = [];
const settled = {"/state": "completed"};
for (const [value, absent] of [
  [{result:{value:42}}, settled], [{}, settled], [{id:8, state:"completed", result:null}],
  [{id:9, state:"failed", error:"boom", result:{partial:true}, meta:{code:"permission_denied"}}],
  [{state:"failed", error:"unadmitted"}],
  [{id:10, state:"running"}],
]) {
  let calls = 0;
  __skyhookHostCall = () => {
    calls++;
    return JSON.stringify({outcome:"ok", value, presented:{}, absent});
  };
  const call = tool.echo({value:null});
  const response = await call;
  const failure = error => ({message:error.message, sameResponse:error.response === response,
                             output:error.output ?? "absent", own:{...error}});
  try { results.push({value:response.unwrap()}); }
  catch (error) { results.push(failure(error)); }
  try { unwrapped.push({value:await call.unwrap()}); }
  catch (error) { unwrapped.push(failure(error)); }
  if (calls !== 1) throw new Error(`expected one host call, got ${calls}`);
}
return {results, unwrapped};
"#,
        );
        assert_eq!(result["results"], result["unwrapped"]);
        assert_eq!(
            result["results"],
            json!([
                {"value":{"value":42}},
                {"value":null},
                {"value":null},
                {"message":"boom", "sameResponse":true, "output":{"partial":true},
                 "own":{"job":9, "code":"permission_denied"}},
                {"message":"unadmitted", "sameResponse":true, "output":"absent", "own":{}},
                {"message":"job 10 is not completed (state: running)", "sameResponse":true,
                 "output":"absent", "own":{"job":10}}
            ])
        );
    }

    #[test]
    fn returns_await_thenables_convert_errors_and_report_each_unconvertible_member() {
        let value = evaluate_wrapper(
            r#"
const error = new TypeError("bad", {cause: "why"});
error.code = 7;
class Point { y = 2; [Symbol("hidden")] = 3; get inherited() { return 4; } }
class Again { kept = 1; toJSON() { return "again"; } }
class Itself { kept = 1; toJSON() { return this; } }
// A serializer naming the parent it meets again, which JSON.stringify accepts.
class TreeNode {
  constructor(id, parent) { this.id = id; this.parent = parent; this.children = []; parent?.children.push(this); }
  toJSON(key) { return key === "parent" ? this.id : {id: this.id, parent: this.parent ?? null, children: this.children}; }
}
const tree = new TreeNode(1);
new TreeNode(2, tree);
// A serializer that ends by remembering what it has given.
const seen = new WeakSet();
const node = {toJSON() { if (seen.has(this)) return "[seen]"; seen.add(this); return {node: this}; }};
return {
  awaited: [Promise.resolve(1), (async () => ({inner: tool.echo({value: "nested"})}))(),
            Object.assign(() => 0, {then: resolve => resolve(2)})],
  error, text: "\uD800", "a.b": [null], url: new URL("https://example.com/"),
  dates: [new Date(0), new Date(NaN)], big: 12345678901234567890n, numbers: [NaN, -Infinity],
  typed: [new Uint8Array([1, 2]), new Float64Array([0.5, NaN]), new BigInt64Array([-1n])],
  buffers: [new Uint16Array([0x0201]).buffer, new DataView(new Uint8Array([1, 2, 3]).buffer, 1)],
  set: new Set([1, "a", 1]), regexp: /x+/g, boxed: [Object(1), Object("s"), Object(false), Object(5n)],
  maps: [new Map([["a", 1], [2, new Set([3])]]), new Map([[{k: 1}, "object"]]), new Map([[1, "n"], ["1", "s"]])],
  point: Object.defineProperty(new Point(), "x", {enumerable: true, get: () => 1}),
  custom: {toJSON: key => ({key, at: new Date(0)})},
  absent: {toJSON: () => undefined}, absences: [{toJSON: () => undefined}, Promise.resolve()],
  replaced: [{toJSON: () => new Again()}, {toJSON: async () => new Again()}],
  shared: new SharedArrayBuffer(2),
  itself: new Itself(), proto: JSON.parse('{"__proto__": {"kept": 1}}'), tree, stateful: {node},
};
"#,
        );
        assert_eq!(
            value,
            json!({
                "awaited": [1, {"inner": {"id":1, "state":"completed", "result":{"value":"nested"}}}, 2],
                "error": {"code":7, "name":"TypeError", "message":"bad", "cause":"why"},
                "text": "\u{fffd}",
                "a.b": [null],
                "url": "https://example.com/",
                "dates": ["1970-01-01T00:00:00.000Z", null],
                "big": "12345678901234567890",
                "numbers": [null, null],
                "typed": [[1, 2], [0.5, null], ["-1"]],
                "buffers": [[1, 2], [2, 3]],
                "set": [1, "a"],
                "regexp": "/x+/g",
                "boxed": [1, "s", false, "5"],
                "maps": [{"a": 1, "2": [3]}, [[{"k": 1}, "object"]], [[1, "n"], ["1", "s"]]],
                "point": {"y": 2, "x": 1},
                "custom": {"key": "custom", "at": "1970-01-01T00:00:00.000Z"},
                "absences": [null, null],
                "replaced": [{"kept": 1}, {"kept": 1}],
                "shared": [0, 0],
                "itself": {"kept": 1},
                "proto": {"__proto__": {"kept": 1}},
                "tree": {"id": 1, "parent": null, "children": [{"id": 2, "parent": 1, "children": []}]},
                "stateful": {"node": {"node": "[seen]"}},
            })
        );
        // Each member that does not convert is reported and kept as null.
        let failed = evaluate_wrapper_envelope(
            r#"
const keys = new Error("keys");
keys["\uD800"] = 1;
let deep = [];
for (let i = 0; i < 100; i++) deep = [deep];
const loop = {toJSON: () => ({loop})};
return {kept: 1, list: [1, , undefined], a: {b: undefined}, "b.c": () => 0, keys, deep,
        get thrower() { throw new TypeError("boom"); },
        symbol: Symbol("s"), weak: new WeakMap(),
        odd: Object.defineProperty(new WeakSet(), "constructor", {value: {name: "\uD800"}}),
        json: {toJSON() { throw new Error("late"); }}, loop,
        rejected: Promise.reject(new Error("no"))};
"#,
        );
        let message = failed.failure.unwrap().message;
        assert!(
            message.starts_with(
                r#"the returned value has a function at $["b.c"]; an unpaired surrogate in a key at $.keys; nesting deeper than 100 at $.deep[0][0][0][0][0][0][0][0][0][0][0][0][0][0]…; a throwing property"#
            ),
            "{message}"
        );
        for problem in [
            "; a throwing property at $.thrower: TypeError: boom; a symbol at $.symbol; \
             a WeakMap at $.weak; a \u{fffd} at $.odd; a throwing toJSON at $.json: late; \
             nesting deeper than 100 at $.loop.loop.loop.loop",
            "; a rejected promise at $.rejected: no",
        ] {
            assert!(message.contains(problem), "{problem}: {message}");
        }
        let value = &failed.returned.value;
        for member in [
            "b.c", "thrower", "symbol", "weak", "odd", "json", "rejected",
        ] {
            assert_eq!(value.get(member), Some(&Value::Null), "{member}");
        }
        // Undefined converts as in JSON.stringify, as no problem.
        assert_eq!(value["list"], json!([1, null, null]));
        assert_eq!(value["a"], json!({}));
        assert_eq!(value["keys"], json!({"name":"Error", "message":"keys"}));
        assert_eq!(value["kept"], 1);
    }

    /// A feed offered only keys already running waits for a completion or a wake rather
    /// than asking again.
    #[test]
    fn a_feed_offered_only_running_keys_waits_for_completion() {
        let result = evaluate_wrapper(
            r#"
let open, done = false, wakes = 0;
const gate = new Promise(resolve => { open = resolve; });
const results = [];
const item = {key: "payload"}, batch = new Map([[1, item]]);
const feed = pool(2, async () => done ? [] : batch, async (value, key) => {
  await gate;
  done = true;
  return value === item && key === 1;
}, {wake: () => wakes++ ? new Promise(() => {}) : "ping"});
for await (const r of feed) {
  results.push("wake" in r ? r.wake : r.value);
  open();
}
return results;
"#,
        );
        assert_eq!(result, json!(["ping", true]));
    }

    /// A released receive returns its value to the oldest receive still waiting, and
    /// values released by feeds that end with their wakes taken but unread reach later
    /// receives in the order they arrived. A wake still waiting when its feed ends keeps
    /// nothing: the value its receive was pulling reaches the next `receive()`.
    #[test]
    fn released_receives_keep_their_arrival_order() {
        let result = evaluate_wrapper(
            r#"
const answers = [];
__skyhookHostCall = () => new Promise(resolve => answers.push(value => {
  resolve(JSON.stringify({outcome: "ok", value: {value}, presented: {}}));
}));
const first = receive();
answers.shift()("one");
await first;
const second = receive();
first.release();
const third = receive();
answers.shift()("two");
return [await second, await third].map(received => received.value);
"#,
        );
        assert_eq!(result, json!(["one", "two"]));
        let result = evaluate_wrapper(
            r#"
const answers = [], wakes = [];
__skyhookHostCall = () => new Promise(resolve => answers.push(value => {
  resolve(JSON.stringify({outcome: "ok", value: {value}, presented: {}}));
}));
const fed = () => {
  let offered = false;
  const next = async () => offered ? [] : (offered = true, [[1, null]]);
  const wake = () => { const received = receive(); wakes.push(received); return received; };
  return pool(1, next, async () => "done", {wake});
};
const feeds = [fed(), fed()];
for (const feed of feeds) await feed.next();
for (const [index, value] of ["one", "two"].entries()) {
  answers.shift()(value);
  await wakes[index];
}
for (const feed of feeds) await feed.return();
return [await receive(), await receive()].map(received => received.value);
"#,
        );
        assert_eq!(result, json!(["one", "two"]));
        let result = evaluate_wrapper(
            r#"
const answers = [];
__skyhookHostCall = () => new Promise(resolve => answers.push(value => {
  resolve(JSON.stringify({outcome: "ok", value: {value}, presented: {}}));
}));
for await (const _ of pool(1, async () => [], async () => 0, {wake: receive})) {}
const once = [[1, null]];
for await (const _ of pool(1, async () => once.splice(0), async () => sleep(0), {wake: receive})) {}
const first = receive(), second = receive();
answers.shift()("one");
await first;
answers.shift()("two");
return [await first, await second].map(received => received.value);
"#,
        );
        assert_eq!(result, json!(["one", "two"]));
    }

    #[test]
    fn arguments_convert_when_a_builder_is_made() {
        let result = evaluate_wrapper(
            r#"
const rejected = [];
for (const make of [
  () => tool.echo({value: [undefined]}),
  () => tool.echo({value: tool.echo({value: 1})}),
  () => tool.echo({value: "\uD800"}),
  () => tool.echo([]),
  () => tool.echo(Promise.resolve({value: 1})),
  () => tool.echo({value: [() => 0]}),
  () => tool.echo({value: {symbol: Symbol()}}),
  () => tool.echo({value: new WeakMap()}),
  () => tool.echo({value: {toJSON() { throw new Error("no"); }}}),
  () => tool.echo({value: [{toJSON() {}}]}),
  () => {
    // Its length is read once, so the elements a getter removes are still slots.
    const shrinking = [0, 1, 2];
    Object.defineProperty(shrinking, 0, {get() { shrinking.length = 1; return 0; }});
    return tool.echo({value: shrinking});
  },
]) {
  try { make(); rejected.push(null); } catch (error) { rejected.push(error.message); }
}
await tool.echo({value: {kept: 1, omitted: undefined}});
await tool.echo({value: [new URL("https://example.com/a b"), new Date(0), 1n, new Map([[1, new Set([2])]])]});
await tool.echo(new Map([["value", NaN]]));
await tool.echo({value: {absent: {toJSON() {}}}});
return {rejected, calls: __testCalls};
"#,
        );
        assert_eq!(
            result,
            json!({
                "rejected": [
                    "tool.echo argument has undefined at $.value[0]",
                    "tool.echo argument has an unawaited promise or tool call at $.value",
                    "tool.echo argument has an unpaired surrogate at $.value",
                    "tool.echo argument must be a plain object",
                    "tool.echo argument has an unawaited promise or tool call at $",
                    "tool.echo argument has a function at $.value[0]",
                    "tool.echo argument has a symbol at $.value.symbol",
                    "tool.echo argument has a WeakMap at $.value",
                    "tool.echo argument has a throwing toJSON at $.value: no",
                    "tool.echo argument has undefined at $.value[0]",
                    "tool.echo argument has undefined at $.value[1]",
                ],
                "calls": [
                    {"type":"call", "name":"echo", "arguments":{"value":{"kept":1}}},
                    {"type":"call", "name":"echo", "arguments":{"value":
                        ["https://example.com/a%20b", "1970-01-01T00:00:00.000Z", "1", {"1": [2]}]}},
                    {"type":"call", "name":"echo", "arguments":{"value":null}},
                    {"type":"call", "name":"echo", "arguments":{"value":{}}},
                ],
            })
        );
    }

    /// Each returned thenable continues as soon as it settles, so a branch may wait
    /// on a call nested in another's resolved value; members keep their order.
    #[test]
    fn returned_branches_continue_independently_in_source_order() {
        let envelope = evaluate_wrapper_envelope(
            r#"
const reply = __skyhookHostCall;
let release;
const gate = new Promise(resolve => { release = resolve; });
__skyhookHostCall = async encoded => {
  const {value} = JSON.parse(encoded).arguments;
  if (value === "waits") await gate;
  if (value === "releases") release();
  return reply(encoded);
};
return {waits: tool.echo({value: "waits"}), nested: (async () => ({releases: tool.echo({value: "releases"})}))()};
"#,
        );
        let value = &envelope.returned.value;
        assert_eq!(
            value.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["waits", "nested"]
        );
        assert_eq!(value["waits"]["result"]["value"], "waits");
        assert_eq!(value["nested"]["releases"]["result"]["value"], "releases");
    }
}
