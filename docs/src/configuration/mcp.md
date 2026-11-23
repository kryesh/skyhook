# MCP servers

Configure Model Context Protocol servers in the top-level **`mcp`** mapping, with one named
mapping per server. It defaults to empty: no MCP connections, tools, or MCP prompt
guidance are added unless servers are configured. Skyhook supports **stdio** and **Streamable HTTP**;
legacy HTTP+SSE transport is not supported.

```yaml
mcp:
  files:
    transport: "stdio"
    start_command: ["my-mcp-server", "--root", "/srv/project"]
    capabilities: ["read"]
    cwd: "mcp-work"                  # Relative to its config file's directory; default: workspace.
    env: { LOG_LEVEL: "warn" }        # Environment overrides for the launched process.
    startup_timeout_secs: 30         # Default; whole seconds from 1 through 86400.
    call_timeout_secs: 120           # Default; whole seconds from 1 through 86400.

  service:
    transport: "streamable_http"
    url: "http://127.0.0.1:8080/mcp"    # Full MCP endpoint, not an API root.
    capabilities: ["read", "write"]
    headers:
      Authorization: { env: "MY_MCP_AUTHORIZATION" }
    # Optional local startup fallback, only when the endpoint is unreachable:
    # start_command: ["my-http-mcp-server", "--port", "8080"]
```

## Connections and credentials

`start_command` is an argument vector, not shell text; its first element must name a nonempty
executable. Stdio requires it and rejects `url` and `headers`. Streamable HTTP requires an
absolute HTTP(S) `url`. It connects first, and only starts the optional command if the endpoint is
unreachable—not on authentication, protocol, or other server errors. `cwd` and `env` apply only to
`start_command`; HTTP connections without a startup command must omit them. Relative `cwd` is
resolved against the directory of the source configuration file that defines the value, not the
agent workspace. Each server entry comes whole from one file, so a user server's `cwd` is relative to
the user file's directory and a workspace server's to `<workspace>/.skyhook`. Without `cwd`, the
command runs in the session workspace, whichever file defines the server. Timeouts must be positive
whole seconds. Unknown settings and invalid transport combinations are rejected. Environment
values must be strings; quote numeric-looking values such as `WORKERS: "4"`.

A server runs where the session's root agent works, never on another
[execution target](../guide/execution-targets.md): its command starts on that machine, and its
endpoint is reached from it, on its network, with its proxy settings and the certificates it
trusts, so a `url` naming `localhost` means that machine. For a session the terminal
applications run themselves, that is the machine they run on.

HTTP `headers` maps header names to [credentials](authentication.md#credentials): a literal,
`{env: NAME}`, `{command: "..."}` or `{command: ["program", "arg"]}`, or `{file: path}`. The
complete value is sent as the header (for example, `MY_MCP_AUTHORIZATION` can contain
`Bearer ...`). Invalid or repeated header names, blank values and invalid literals are refused with
the configuration. An environment value is read, a command run and a file read where the server
runs, once, when the connection starts; a missing, blank or invalid value, or a failed command or
unreadable file, prevents that server's connection from starting. Prefer `env`, `command` or `file` for secrets, and do not put
them in `start_command` arguments or literal `env` values.

## Trust and permissions

**Trust boundary:** configured startup commands are trusted configuration, including commands
from a workspace `.skyhook/config.yaml` overlay. Review workspace config before use. They run during
session startup without a model tool-approval prompt, only where the session's root agent
works—not on selected remote targets. Only configure commands and endpoints you trust. Child agents share the
session's MCP connections rather than starting their own servers.

The session must hold the global **`mcp` capability** before any MCP server is launched or contacted,
and before any MCP tool can be exposed or invoked. Each server's `capabilities` sequence defaults to
`[]` and adds requirements to that global gate. Valid names are `read`, `write`, `exec`, `network`,
`targets`, `agents`, `interactive`, and `mcp`, and any capability the application itself declares,
such as `skyhook-security`'s. An agent must hold **all** listed capabilities to see
or call a server's tools; otherwise those tools are hidden from both the model catalog and
JavaScript access. Servers whose requirements exceed the session's capabilities are not contacted
or launched at all.
Nonempty lists also request those permissions through the normal approval policy, scoped to the
MCP server/tool rather than a filesystem workspace. The implicit global `mcp` requirement is
availability-only and introduces no approval prompt. The `allow` approval mode never bypasses missing
capabilities. **An omitted or empty per-server list requires only global `mcp` and produces no
permission prompt.** MCP transports do not implicitly require `exec` or `network`; startup
commands and endpoints remain trusted host configuration.

## Servers a session gets

A session the terminal applications run themselves gets every configured server. On a
[server](../guide/server.md#mcp-servers-per-session), each new session gets the servers its
front end names, starting from those on for the account, and keeps them when it is resumed.
A server a session does not get is no part of it: its tools, and its name, are never shown to
the model. The keys that turn a server off for an account, `default` on a server entry and
`mcp_defaults`, belong to the server's layers alone; a configuration file that sets either is
refused where it does.

## Using imported tools

Skyhook imports **tools only**, not MCP prompts or resources. At startup it initializes each server
and discovers its tools, then freezes that catalog for the session lifetime; later catalog-change
notifications do not add or replace tools. A server that fails startup/discovery is warned about and
skipped rather than preventing the session from starting. The terminal
interface's sidebar shows each server's startup status.

Imported tools are available to the model and through `tool` builders inside `script`. Use the
exact advertised name and schema rather than deriving them from the server's tool name. Names
usually look like `mcp_filesystem_write_file`, but may have a suffix to avoid conflicts; each
tool's description is the server's own. Arguments
may appear at the top level or under an `arguments` object so they do not conflict with common
Skyhook arguments such as `bg`. Tools with invalid or unsupported input schemas are warned about
and skipped individually.

Call a tool with `tool[name](...)`. Calls return the
[common JobView envelope](../reference/javascript.md#jobview-response-contract); the MCP payload
(`content`, plus optional `structuredContent` and `isError`) is in `.result`. Images use the usual
[saved-output image handling](../reference/javascript.md#saved-output-and-serialization), and server-reported errors retain their
output in failed jobs.

Calls can be cancelled and run in the background as built-in tools can. Skyhook bounds the size
of what discovery returns, and each message a server sends at 64 MiB; a larger stdio message is
discarded, the call it answered ends at its call timeout, and the server keeps serving other
calls. Skyhook does not replay a call with an uncertain outcome after a connection failure. Cancellation cannot undo effects that already occurred on the server.
