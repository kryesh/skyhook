# Headless execution

Use `skyhook batch` with exactly one prompt or script:

```sh
session_id=$(skyhook batch -p "Review this repository" --block-capabilities write,exec)
skyhook batch -s workflow.js --block-capabilities exec,network
skyhook batch -p "What does this service do?" --mode readonly
skyhook batch --resume "$session_id" -p "Summarize the findings"
```

A new batch session starts on the configured defaults. Use `--delegation` or `--model` to
choose what it runs on and `--mode` to choose its [mode](permissions.md#modes).
Batch never reads or updates the terminal's saved choices, even if a job fails. A resumed
session keeps its recorded selection unless you override it. `--mode` switches a resumed
session with its next prompt, so you cannot combine it with both `--resume` and `--script`.

`--block-capabilities` removes capabilities from every mode in a new session. A resumed
session keeps its original blocks. Headless mode does not require a terminal or read answers from stdin.
A new session opens with its prompt, the images `--image` names read first, so a prompt or
image the session refuses leaves no session behind. The job then prints **only its session ID
followed by a newline to stdout**, and flushes that line before it waits for the prompt's turn or
runs the workflow; the prompt's turn has already begun as it prints. A resumed session, or a
workflow's, is opened first, and its prompt or workflow read after. It then exits
automatically. The ID lets external programs locate and follow the normal session logs under
`<workspace>/.skyhook/sessions`.
Headless mode uses only the selected workspace's history, just like the terminal UI.
Resumed runs print the existing session ID.

On a [tethered command line](tethering.md) a batch job runs the same way, as a session the
server hosts: rooted in the directory it is run in (or `--workspace`), served by the command
line until the job ends, and listed among that directory's sessions with the server, where
its logs are kept and where `stats` and your account's other front ends read them. It takes
the configuration the server composes for your account, and refuses a product's settings
file as the tethered terminal does. If the job loses its server, it stops nonzero with the
server's reason. [Attached to a daemon's server](tethering.md#attached-to-a-daemons-server), a
job's session is rooted on the daemon's machine and served by its daemon.

A job that resumes a session already open, as a tethered terminal of the same command line in
the same directory can hold one, joins it as it was opened ([approval
policy](permissions.md#approval-policy)), and the session runs on once the job ends. What
follows describes a session the job opens itself.

Assistant output, script output and results, session startup warnings and execution diagnostics
stay in the session logs. In a new session, startup warnings follow the first prompt.
Configuration warnings go to stderr before any startup error. The process exits successfully
when the submitted operation and shutdown succeed. On failure or interruption it exits nonzero and
prints the error to stderr; stdout still carries only the session ID. A failure before a session
can be opened produces no session-ID line. If Skyhook cannot write the session journal, the session
stops as if the process had crashed: the error says so, and no final status is recorded. Explicit `--help` and `--version`
retain their normal output.

The submitted root turn or workflow defines completion. A workflow must explicitly await background
work it needs completed; outstanding jobs are cancelled, and child agents interrupted, during
shutdown. Interrupt and termination signals also trigger cleanup and journaled status rather than
a terminal prompt.

A session a batch job opens never has human interaction. Root `ask` is unavailable (also inside scripts and with `bg:true`). Child agents
can still ask their owning parent agent. The root is instructed as a delegated agent: it completes the
prompt's task and returns the result, answering its children's questions itself rather than ending
its turn to ask. It always runs in the `allow` [approval mode](permissions.md#approval-policy),
whatever `default_approvals` says: nobody could answer an approval, so every tool call its
capabilities grant, commands and network requests included, runs without anyone being asked.
This is a deliberate risk: choose a batch job's mode, and what it blocks, as you would choose what
to approve unseen. The approval mode does not enable questions.

`exec` never has stdin connected or a controlling terminal, so ordinary `/dev/tty` prompts cannot
stop the job waiting for terminal input. An inherited `SSH_AUTH_SOCK` is preserved.
Remote commands apply the same capability restrictions. This is still not an OS sandbox against deliberately programmed
subprocesses that establish their own external interaction mechanisms.

See the [CLI reference](../reference/cli.md) for argument combinations and
[permissions](permissions.md) for the capability/approval distinction.
