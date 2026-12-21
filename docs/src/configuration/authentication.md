# Authentication

## Credentials

A configured value that may hold a secret—a provider's `api_key` and fixed `headers`, MCP
[`headers`](mcp.md), and an SSH or WinRM target's
[`password`](../guide/execution-targets.md#passwords)—is a credential. It takes one of these forms:

| Form | Value |
| --- | --- |
| `"text"` | The text itself. |
| `{env: NAME}` | The environment variable `NAME`, which must be set and nonempty. |
| `{command: "..."}` | The standard output of shell text run with the shell of the machine that uses the credential: `/bin/sh -c`, or Windows PowerShell 5.1 on Windows. |
| `{command: ["program", "arg"]}` | The standard output of a program run directly, without a shell. |
| `{file: path}` | A file's contents. |

A map names exactly one source; any other key, or a second source, is refused with the
sources a map can name. A command's output and a file's contents lose one trailing line
ending (`\n`, then `\r`). A command runs with standard input closed and standard error
discarded; its standard output is limited to 64 KiB, and it must exit successfully with UTF-8
output that is not blank. A file path is absolute on the machine that reads it (`/` on Linux; a
drive root such as `C:\`, or a `\\server\share` path, on Windows) or starts with `~/` (your home
directory); the file must be a regular file of at most 4 KiB, owned by you and accessible to
nobody else (`chmod 600`), and hold UTF-8 text that is not blank. On Windows, as OpenSSH for
Windows requires of private keys, the file's owner and everyone its access list allows must be
you, SYSTEM, Administrators or TrustedInstaller.

A credential that cannot be read, or whose value no header can carry, fails naming only the
entry it belongs to, such as ``provider `work` could not be initialized: its credential could not
be read``, whoever reads the failure: never its source (a variable's name, a file's path or a
command), what a command printed, or the value. To find out why, check that entry's credentials
where they are read: that each variable is set, each command succeeds and prints the value, and
each file meets the rules above.

```yaml
providers:
  anthropic:
    dialect: "anthropic"
    base_url: "https://api.anthropic.com/v1"
    api_key:
      env: "ANTHROPIC_API_KEY"
    # Alternatively:
    # api_key: "sk-ant-..."
    # api_key:
    #   command: "op read 'op://Private/Anthropic/api-key'"
    # api_key:
    #   command: ["pass", "show", "anthropic"]
    # api_key:
    #   file: "~/.config/skyhook/anthropic-key"
    headers:
      x-title: "skyhook"
      x-proxy-token:
        env: "PROXY_TOKEN"
```

A literal secret is stored in plain text in the configuration file, and `skyhook dump config`
prints it. Prefer another form for secrets. Commands are trusted host configuration, executed
on the machine that uses the credential with Skyhook's environment there; they do not run through
tool approval. Use a noninteractive secret-manager command that writes only the secret to stdout.
Do not put literal secrets in command strings or commit them to configuration files.

## API keys

`api_key` and `headers` are provider-only: all models in that provider instance share their
credential resources, even when their codecs or request settings differ. A LiteLLM virtual key is
sent as a bearer token for every codec, including `messages`.

Skyhook checks the configuration of every provider, even unused ones. It reads a provider's
environment variables when it first opens a conversation on that provider. A missing or blank
value fails that provider alone. Values are not trimmed: a trailing newline fails too.

A command runs, and a file is read, only on the first model request
that sends its value, not when configuration is loaded or a conversation is opened. The value is
trimmed of leading and trailing whitespace and newlines, then kept in memory for the provider's
models to share; a failure is not kept, so the next request tries again.
When the server refuses a kept value with HTTP 401, the value is discarded and the next request
runs the command, or reads the file, again. If the refused value had been accepted before, as
when a short-lived token expires, the model request is retried automatically; a value refused on
its first use fails the request. A value that is empty or not a valid header value fails the
request without including it in the error. A command has no timeout of its own and runs before
the HTTP startup timeout begins. Cancelling the request terminates the command's own process,
not necessarily its descendants. Provider commands run in Skyhook's process working directory,
not an agent's workspace or remote target.

## Environment files

At CLI startup, Skyhook loads **`.env` in the invocation directory** before constructing providers.
Existing process environment variables take precedence. A missing file is ignored; Skyhook does
not search parent directories, the `--workspace` directory, or the configuration file's directory.
Loaded variables are also inherited by credential commands and other **local** child processes.
Neither inherited host environment variables nor `.env` values are automatically forwarded into
remote target processes; remote commands use the remote machine's environment. Managed SSH routes
disable `SendEnv`, `SetEnv`, and X11 forwarding. Local SSH authentication/proxy helpers still use
the host environment; Skyhook's [SSH-agent forwarding](../guide/execution-targets.md#agents) is
configured separately.

For example, in the directory from which you run `skyhook`:

```dotenv
ANTHROPIC_API_KEY="your-key"
```

Keep `.env` out of version control and restrict its file permissions. The CLI supports normal dotenv
quoting, comments, `export` declarations, and variable interpolation. A malformed or unreadable file
fails startup without printing its contents.

## Codex subscription login

A `codex` provider uses **Skyhook-owned** OAuth credentials, one login per provider. Name the
provider as it is configured: for a provider named `codex`, run `skyhook auth login codex` for browser
authorization or `skyhook auth login codex --headless` for device authorization.
`skyhook auth status codex` reports that provider's login status without contacting the
service, so it cannot tell whether the service still accepts the login. `skyhook auth status codex
--check` also presents the credentials to the service with the provider's `headers`, refreshing
them first if a request would, and reports the plan and rate-limit use it returns. It fails when
the provider is not logged in or the service rejects the credentials. The check reads the account's
usage, which runs no model and spends no quota; that endpoint is not publicly documented by OpenAI, so what it
reports may change. Several `codex` providers can sign in to different accounts or issuers
independently. Login does not require the provider to have models.

When the provider sets `auth_url`, login and token refresh use that issuer instead of
`https://auth.openai.com`. `base_url` likewise replaces the ChatGPT backend root,
`https://chatgpt.com/backend-api`. Requests go to `codex/responses` beneath it, and `--check` to
`wham/usage`, so a mirror serves both beneath one root. `auth_url` must
use HTTPS (HTTP only on a loopback host) and carry no credentials, query, or fragment; a path prefix
is kept. Skyhook never imports, reads, or modifies the official Codex client's credential files.

When [tethered or attached](../guide/tethering.md#provider-logins), these commands use the
login the server keeps. Provider tokens stay on the server.

When running locally, Skyhook keeps credentials as `credentials/<provider>.json` next to the
file that defines the provider. For a provider in the user configuration that is
`~/.config/skyhook/credentials/` (or under `$XDG_CONFIG_HOME/skyhook`). For a provider the workspace
configuration defines, it is `<workspace>/.skyhook/credentials/`; keep that directory out of version
control. For `--config path.yaml`, it is beside that file. Skyhook creates the directory when you
first log in, readable only by you, and refuses to use one that grants any access to other users.

To sign a provider out, delete its `credentials/<provider>.json` while no session is using it.
Nothing is revoked on the server, so this is also how to clear credentials for a provider you have
removed from your configuration.

A provider name becomes a file name, so it must contain no NUL character and be at most 250 bytes.
On a case-insensitive file system, such as macOS by default, names that differ only in case (`Work`
and `work`) share one credentials file; give such providers distinct names.

Stored credentials are bound to the issuer that granted them. When a provider's issuer differs,
requests fail without sending them and name the command that signs it in again. That command
selects the provider's configuration file with `-c`, so it signs in the same entry the session used
wherever you run it.
