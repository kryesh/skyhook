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

const SCRIPT_DESCRIPTION: &str = r#"Async JavaScript body. No imports or global fetch; host via `tool.*`. Use `return` explicitly. Filter inside the script: return requested lines, counts or failures with locations, not whole files or logs. Preserve errors and exit status.

`const call = tool.read({path}); const r = await call;` gives a JobView, even on failure. Check `r.state`, not `call.state`. File text is `r.result.content`, not `r.content`.
`await call.unwrap()` or synchronous `r.unwrap()` gives completed `.result` (default null), else throws with `.response`, `.output`, optional `.job`, `.code`. Reusing a call never reruns it. Missing fields read as null or defaults (state: completed; "", [], 0, false).

JSON return (`value`, default null) resolves nested promises/calls outside try/catch. Undefined properties disappear (also in arguments); undefined array entries become null. Functions, symbols, cycles and throwing/rejecting members become null and fail conversion with paths. `console.log/error` → `console/stderr`; extra error properties → `failure`. Unawaited work won't keep scripts alive. `await sleep(ms)` delays; `await receive()` takes input (bg:true).

Promise.all runs in parallel. `pool(n,source,worker)` limits concurrency to n. Async iterator, completion order; break drains active work without scheduling more.
```js
const first = async path => (await tool.read({path}).unwrap()).content.split('\n',1)[0];
const out = [];
for await (const r of pool(3,paths,first)) out[r.index] = 'error' in r ? r.error : r.value;
return out;
```
Arrays: worker(item,index), or fn() without worker. Yields {index,value} or {index,error}. Collect with `await Array.fromAsync(pool(3,[fn1,fn2]))`.

Dynamic queues: pass a Map directly. The pool consumes its entries.
```js
const pending = new Map([['a','README.md']]);
for await (const r of pool(3,pending,worker)) { /* add work with pending.set(key,path) */ }
```
Alternatively, the pool awaits source(running,free) for fresh [key,item] pairs (running: key→item Map; free: slots). Both skip active keys (string/number), call worker(item,key) and yield {key,item,value} or {key,item,error}. Ends when idle.

For background input only, pass `{wake:receive}` as a fourth argument to also yield {wake:message} while busy. Pending input passes to next receive()."#;
