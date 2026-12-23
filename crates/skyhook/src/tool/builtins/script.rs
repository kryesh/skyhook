use std::sync::{OnceLock, Weak};

use schemars::JsonSchema;
use serde::Deserialize;

use crate::tool::catalog::{Admitted, RegistryError, ToolOptions};
use crate::tool::{ToolError, ToolRegistryBuilder, catalog::Invocation, executor::ToolExecutor};
use skyhook_base::failure::{Effects, Operation, Subject};

pub(crate) fn install_script_tool(
    builder: &mut ToolRegistryBuilder,
    executor: Weak<OnceLock<ToolExecutor>>,
) -> Result<(), RegistryError> {
    builder.register(
        skyhook_display::tool::names::SCRIPT,
        SCRIPT_DESCRIPTION,
        ToolOptions::default()
            .job_role(skyhook_display::job::JobRole::Script)
            .background()
            .input()
            .script_unavailable()
            .result::<crate::tool::javascript::ScriptResult>(),
        move |args: ScriptArgs| {
            let executor = executor.clone();
            Ok(Admitted::host(Invocation::new(move |context| async move {
                let executor = executor
                    .upgrade()
                    .and_then(|slot| slot.get().cloned())
                    .ok_or_else(|| {
                        ToolError::failed("script executor is not initialized")
                            .operation(Operation::Prepare, Subject::Label("script executor".into()))
                            .effects(Effects::NotStarted)
                    })?
                    .with_location(context.caller_location().clone())
                    .with_capabilities(context.capabilities().clone());
                let limits = crate::tool::javascript::MemoryLimits::SCRIPT;
                crate::tool::javascript::evaluate_captured(args.source, executor, context, limits)
                    .await
            })))
        },
    )?;
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ScriptArgs {
    source: String,
}

const SCRIPT_DESCRIPTION: &str = r#"Async JavaScript body (top-level await/return). Host access only via `tool.*`; no imports or global fetch.

`await tool.read({path}).unwrap()` returns the completed `.result` (null if absent), else throws with `.response`, `.output` and optional `.job`, `.code`. For the JobView: `const call = tool.read({path}); const r = await call;` Check `r.state`, not `call.state`. Failures return `failed` rather than throwing. `r.unwrap()` is synchronous. Awaiting, returning or unwrapping the same call reuses one execution. Absent fields read as null or implicit values (state: completed; empty text/lists/counts/flags: "", [], 0, false).

JSON return (`value`, default null) resolves nested promises/calls outside try/catch. Undefined properties disappear (also in arguments), undefined array entries become null. Functions, symbols, cycles and throwing/rejecting members become null and fail conversion with paths. `console.log`/`console.error` capture `console`/`stderr`; `failure` holds extra error properties. Unawaited work doesn't keep scripts alive. `await sleep(ms)` delays. `await receive()` gets this script's next input (requires bg:true).

Promise.all runs calls in parallel. `pool(n, source, worker, {wake?})` limits concurrency to n. It returns an async iterator, not an array. Completion order; break stops scheduling and drains active work.
```js
const out = [];
const read = async path => (await tool.read({path}).unwrap()).content;
for await (const r of pool(3, paths, read)) out[r.index] = 'error' in r ? null : r.value;
for await (const r of pool(3, [fn1, fn2])) console.log(r);
```
Arrays call worker(item,index), or fn() when worker is omitted. Both yield {index,value} or {index,error} on throw. `await Array.fromAsync(pool(3, paths, read))` collects in completion order.
```js
const pending = new Map([['a','README.md']]);
for await (const r of pool(3, pending, read)) { /* add more with pending.set(key,path) */ }
```
For dynamic work pool consumes a pending Map in insertion order, or awaits source(running,free) for [key,item] pairs (running: key→item Map; free: available slots). Calls worker(item,key), skips running keys (string/number). Yields {key,item,value} or {key,item,error}. Ends when idle without new work. `pool(3,pending,worker,{wake:receive})` also yields {wake:message} while busy; pending input passes to next receive()."#;
