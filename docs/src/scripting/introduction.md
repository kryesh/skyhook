# Scripting introduction

Every `script` call gets a fresh JavaScript environment. Run the example below from a Skyhook
source checkout (or adapt the paths to your project). Tool calls are lazy: reusing one builder
executes it once, while constructing an equivalent new builder creates a new call:

```js
const read = tool.read({ path: "README.md" });
const readme = await read.unwrap();  // The native payload.
const response = await read;         // The same call's JobView.

// Unwrap independent calls in parallel.
const [packageFile, matches] = await Promise.all([
  tool.read({ path: "Cargo.toml" }).unwrap(),
  tool.search({ pattern: "TODO", path: "crates/script/src" }).unwrap(),
]);
return { packageFile, matches, readme, state: response.state };
```

A workflow file runs in the same runtime:

```sh
skyhook --script workflow.js
# Run headlessly and exit when the workflow and shutdown finish:
skyhook batch --script workflow.js
```

There is no Node.js environment or recursive `script` call. Calls use the same tool schemas,
capabilities and approvals as direct tool calls. Read the
[JavaScript reference](../reference/javascript.md) for supported globals, serialization,
concurrency, result wrappers, and failure handling.

## Where scripts run

The session's `root` runs the JavaScript, even for a child agent working on another target.
Standalone, that is the Skyhook process; in a scratch session, the server. On a machine it is
that machine's daemon, and in a tethered session, the terminal serving the workspace. Selecting
a target changes where a tool works, not where the script runs. For example, if a script reads
a file on `build` and returns its line count, the root sees the entire file.

[Trust the machine or terminal](../guide/server.md#scripts-on-a-machine-or-terminal) with the
source, input and results. It can also request calls as the agent. The server owns
the session, applies its permissions and records the script's output. The root can keep
[intermediate results](../reference/job-output.md#script-calls-on-a-connected-root) without
sending them all to the server.

A daemon or tethered terminal can handle eligible `read`, `glob` and `search` calls locally.
Calls like `jobs` make a round trip to the server. For commands and file writes on that same
root, the server sends the work back to the root, adding another round trip. On a high-latency
link, those delays add up when a script awaits one call at a time. Independent calls can overlap.

For delegation and background work, continue with [jobs and agents](jobs-and-agents.md).
The [tool reference](../reference/tools.md), [HTTP reference](../reference/http.md), and
[saved-output reference](../reference/job-output.md) describe the individual contracts.
