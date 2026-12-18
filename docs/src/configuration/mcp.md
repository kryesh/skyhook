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
values must be strings; quote numeric-looking values such as `WORKERS: "4"`. A server never
reads an `env` value back, to anyone: its configuration and a tethered `dump config` show each
as set, and a save that leaves it so keeps the value held. `dump config` with no server prints
the file's values as written.

MCP commands run on the session's root, never on an agent's selected
[execution target](../guide/execution-targets.md). The root also connects to HTTP endpoints,
using its own network, proxy settings and trusted certificates. The exception is a
[central MCP server](../guide/server.md#central-mcp-servers): the Skyhook server makes that
HTTP connection itself. In each case `localhost` means the machine making the connection.

HTTP `headers` maps header names to [credentials](authentication.md#credentials): a literal,
`{env: NAME}`, `{command: "..."}` or `{command: ["program", "arg"]}`, or `{file: path}`. The
complete value is sent as the header (for example, `MY_MCP_AUTHORIZATION` can contain
`Bearer ...`); a `User-Agent` replaces [Skyhook's](../reference/http.md#request-options).
Invalid or repeated header names, blank values and invalid literals are refused with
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

A standalone terminal or batch session gets every configured server. On a
[Skyhook server](../guide/server.md#mcp-servers-per-session), the front end selects servers
for a new session, starting with the account's defaults. Reopening a closed session discovers
tools from **all** servers currently available to that account, product and place, including
new servers and those left out at creation.

Top-level servers in the system and account layers are central. System servers are available
only to admins and accounts granted access. A machine can have its own
[per-machine entries](../guide/server.md#mcp-servers-per-machine). A tethered terminal also
supplies the servers in its own file. On either root the
[workspace file](overview.md#a-workspace-file-on-a-server) takes precedence. Each layer
replaces same-named entries in full. All servers remain subject to the capability checks above.

Only the Skyhook server's layers can set `default` and `mcp_defaults`. Standalone configuration
files reject both. A tethered terminal's file rejects `default` on an MCP entry and ignores
`mcp_defaults`; a daemon's file ignores both.

## Using imported tools

Skyhook imports **tools only**, not MCP prompts or resources. It discovers tools when preparing
the session for work, not just to view history. The catalog stays fixed until the session closes;
later catalog-change notifications do not add or replace tools. If startup or discovery fails,
Skyhook warns and skips that server. The terminal sidebar shows each server's startup status.

Imported tools are available to the model and through `tool` builders inside `script`. Use the
exact advertised name and schema rather than deriving them from the server's tool name. Names
usually look like `mcp_filesystem_write_file`, but may have a suffix to avoid conflicts; each
tool's description is the server's own. Arguments
may appear at the top level or under an `arguments` object so they do not conflict with common
Skyhook arguments such as `bg`.

Skyhook warns and skips a tool if its input schema is invalid or unsupported or its JSON
definition exceeds 256 KiB. Skipped tools count toward the limits of 1,024 tools and 8 MiB of
definitions per server. Discovery accepts at most 1,000 pages and 4 KiB per cursor. Exceeding
any of these catalog or pagination limits, repeating a tool name or repeating a cursor rejects
the whole catalog.

Call a tool with `tool[name](...)`. Calls return the
[common JobView envelope](../reference/javascript.md#jobview-response-contract); the MCP payload
(`content`, plus optional `structuredContent` and `isError`) is in `.result`. Images use the usual
[saved-output image handling](../reference/javascript.md#saved-output-and-serialization).
If an image cannot be imported, its block has an `imageError` instead of image data. The job
fails but keeps its output, including later images that fit the remaining attachment budget.
Server-reported errors also retain their output in failed jobs.

Like built-in tools, imported tools can run in the background and be cancelled. Skyhook
limits incoming messages to 64 MiB. It discards a larger stdio message, leaving the call to
time out without stopping other calls. Skyhook never replays a call with an uncertain outcome
after a connection failure. Cancellation cannot undo effects on the server.
