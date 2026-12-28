# Terminal interface

## Conversation and inspector

User messages appear on the right and assistant messages on the left. Tool previews show their
remote execution target after the tool name, such as `exec @lab-monitoring`; local calls omit
`@root`. Expand a tool call to inspect its arguments, output, or failure details. Scripts,
commands, file content, and diffs have syntax highlighting. Click an expanded body to collapse
it, or drag to select text. Copying code preserves its contents without visual padding or
newlines added by wrapping. Language-labelled code blocks in messages and reasoning receive
syntax highlighting once their closing fence arrives; open blocks keep a consistent plain
code style while streaming.

The agent tree appears above the composer while children are active or a child agent is being
viewed. Click an agent to inspect its conversation without mixing its output with other agents.
Each agent and tab retains its reading position and expanded rows. Agents using the `wait` tool
show **Waiting** rather than **Running tools**. Tree rows show `@target` for remote agents and their
own token totals, context usage and time: output · input (uncached) · context · time. The time is
how long a busy agent's current turn has run; once it isn't busy, how long a child ran its job, or
how long the root agent's last turn took. A failed agent's row, there and in the agents menu,
gives the kind of failure and the provider's message, cut to the row.
Agent call previews show the child's target even while queued or running; an omitted target
inherits the caller's target. Completed final replies identify the model that answered in a
footer below the reply, with how long that response took and, when tool rounds came first, how
long the whole turn took.

The composer always sends to the root agent. While the root is busy, Enter queues a message
for its next model request without interrupting the current request or tools. Sending during
a retry countdown ends the wait. If the agent replies while a message waits, the model is told
that the message was sent before that reply, and the conversation shows the same note above
the message. A message edited in the queue counts as sent when the edit is saved.

Use `/queue` to edit or remove a waiting message. Editing sets aside your draft, attachments,
model and mode. Enter saves the replacement in place. Enter with an empty composer removes
the message. `/resume` cancels the edit and keeps the original. In every case your draft
comes back unsent.

Local delivery pauses while you edit. Messages in transit show as sending. Once the session
has a message, all viewers see it and can edit or withdraw it until submission. During an
edit, the message's batch and all later messages wait across all viewers. Disconnecting
cancels the edit. Queued input keeps the session open without viewers, but closing the
session or stopping its host discards uncommitted messages.

An interruption, failed turn, failed submission or failed session start pauses delivery.
The conversation shows turn errors. `/resume` releases locally queued messages with their
original choices. It does not continue a stopped turn. Enter also releases the local queue,
adding a message only if the draft isn't empty. Other slash commands don't automatically
release the queue.

If the journal fails, the session stops and loses uncommitted input. The conversation shows
why and stays open to read. Locally unsent messages, including refused submissions, remain
in `/queue`. Reopening continues from what was saved. If another viewer or the host closes or
deletes the session, the terminal shows why and stops reading it.

`/retry` continues failed or interrupted turns without duplicating their original prompts.
It uses **the current model and mode in the bottom bar for every held message**, including
refused submissions. A message being edited stays out of the batch. After an interruption,
`/retry` resumes interrupted children regardless of which agent is selected. Parents keep
their pending waits. In a reopened session, it continues unfinished work or reports there
was none.

Automatic model retries display the attempt number, a countdown to the next attempt, and every
failed attempt's diagnostic, oldest first, in one error block; consecutive attempts that failed
the same way share one line, such as `attempts 3–17  RateLimited: …`. A final failure starts
expanded and a pending retry collapsed, while `/details` and exports expand them all. An
expanded block shows every error whole.
Partial output from the failed attempt clears when the next
attempt starts, and partial output a failed or interrupted turn left clears when the agent's next
turn begins, as reopening the session shows it; successful replies have no retry labels.
[Transient model failures](../configuration/providers-and-models.md#model-failure-recovery)
retry without an attempt limit.

The inspector provides Conversation, Requests, and Jobs tabs. Switching agents keeps the selected
tab, while reading positions and expanded rows remain separate for each agent and tab. However
long a conversation grows, its whole history scrolls and the scrollbar spans all of it: what is
far from view is read as the view nears it, with **Loading…** at its edge until it arrives, and
it arrives without moving what you are reading. Drag the scrollbar to move through the history
quickly. Requests shows both **Agent** and **Compaction** requests, numbered from 1 for each
agent, with when each was sent, token summaries, and how long each took. A request is
**Pending** until the first attempt starts, then **Receiving**. Retries keep the same
request number. During the wait, **Retrying** names the next attempt.
Full request bodies are available in the session log, not rendered in the UI. Status messages,
such as interruptions and errors, appear in the conversation and are saved with the session, but
are not sent to the model. Startup warnings (skills, configuration, connections and MCP servers)
describe this installation rather than the session, so the terminal shows them but does not save
them. Unsaved notices appear where they arrived in the conversation and scroll away as it grows.
Feedback on an action, such as an attached file, an export, or a setting that could not be saved,
shows briefly on the notice line instead. An export finishes even if you switch away from its
session meanwhile.

An expanded job card shows a summary of the job's output: the preview the model sees, with what
it left out, and where to find each field kept in a [file](../reference/job-output.md#spill-files).
Expand a call under a script to see its own result. For [snapshots kept on the
root](../reference/job-output.md#script-calls-on-a-connected-root), the card loads the preview
from there while connected. Reading it does not acknowledge the agent's pending
notifications. When a child agent failed on its provider, its expanded `agent` card starts with
the provider's whole message; the calling agent is told only the kind of failure. Select a job
and press `c` to confirm, then request cancellation (useful for
background jobs, since interrupting already cancels the foreground tool).

Expandable **Job event** cards keep child-agent messages, questions and results as the
agent received them, even after a job completes or resumes. **Input requested** marks a
question even after it has been answered. For changes made in the web client's **Files**
tab, the card lists affected paths, including both paths of a rename.

A compaction appears in the conversation as a card naming what triggered it. Expand it to
read what its checkpoint holds: each section of the summary that has entries, titled with how
many and rendered as Markdown, then the reconciled todos with their statuses, the jobs handed
over, the host work under way and the messages retained.

Child-agent messages and answers, and question prompts and option descriptions, render
as Markdown, both in cards and in the question prompt. Remote
output becomes available as it is transferred to the host. An expanded job card loads its output
while it is on screen and follows what a running job writes.

Provider-supplied reasoning streams in a separate expanded block and collapses when answer text
starts or the response finishes. Click a multi-line block or press Enter when selected to reopen
it, including after resuming a session. Single-line reasoning stays inline without an
expand/collapse control and is not selectable, even when it wraps in a narrow terminal. A
heading or wholly bold or italic line followed by a blank line starts a new reasoning section,
titled by that line and collapsible like any multi-line block; only the section still streaming
stays expanded. A title with nothing under it stays inline.
Spinners indicate that work is still active, and a counter at the end of the row shows for how
long. The working indicator counts the whole turn, across model requests and tool rounds;
streaming reasoning counts from its request. Running tool calls count up and keep their duration
once finished; expanding one shows when it started. A running tool waiting for input keeps its
status symbol while its counter runs, and a retry counts down to its next attempt. Copied and
exported text includes finished durations but not running counters.

## Model selection and UI state

The `/model` picker (`/models` or `Ctrl+X M`) lists your recent choices from newest to oldest,
then the remaining [delegations](../configuration/delegations.md) and models in configuration
order. Each choice appears once, and only if the catalog lists it. Delegations are marked
`delegation · provider/model`. Choosing a model alone leaves agents no choice of model for
their children.

A new draft starts with the model or delegation and [mode](permissions.md#modes) last
accepted for this product in this workspace. Skyhook checks them independently: if the
model or delegation isn't listed, it tries the configured choice, the default model,
then the first choice in catalog order, skipping unlisted choices. If none is listed,
there is no preselection. If the mode isn't available, it uses `default_mode`. Your explicit choices, including `--model` or `--delegation` and
`--mode` at startup, take priority. Batch jobs neither read nor update preferences.

If your selection becomes unavailable in a session, restore it or choose a replacement
with `/model` or `/mode`. Catalog changes don't rewrite queued messages.

Normally a choice applies when you send. During a root retry countdown, switching models or
delegations starts a new request without waiting for a message. A choice made while editing
applies only to that message. During an edit, `/retry` uses your draft’s model and mode.
Cancelling the picker leaves the session unchanged. The bottom
bar shows your next choice; reply footers identify the model that answered. Without new
input or a switch, tool follow-ups, retries and compaction keep the turn's model. Agents
already running keep the choices they were offered.

The session takes available queued messages and attachments in order, as one batch. The
last model and last mode named win independently. If the session cannot accept the batch,
it shows why and keeps the messages queued for `/retry`. Withdrawing every held message
leaves nothing to continue if the batch began the turn. A turn stopped mid-tool loop can
still continue without the batch. Interrupting `/retry` holds the batch again.

A message sent before you see the stop waits with the held messages. One sent afterwards
redirects the root: it follows them in one request and breaks interrupted waits only if the
session accepts the batch. An immediate refusal leaves the new message in the local queue.
Behind an edit, admission waits for the edit to end. A refusal then leaves the messages in
the shared queue.

Resuming uses the session's recorded choices, not your preferences. `--mode` switches the
mode with the next prompt. `--model` or `--delegation` switches the model or delegation
before any startup prompt or script. If you join a turn in progress, the switch applies
to the next work the root takes, not at the end of the turn.
A prompt naming its own model takes precedence; a startup script is refused during the turn.
Incompatible work, such as sending a history containing images to a text-only model, is
refused.

If the recorded model or delegation is gone, the session opens with a warning rather than
choosing a replacement. Select one with `/model` to release queued input. A child whose own
model is gone restarts on the root's model. If the recorded mode is missing or now grants
more capabilities, use `/mode` to choose an available mode, including the same name to
accept its new grants.

The footer shows the draft's starting [approval mode](permissions.md#approval-policy) or
the live session's mode. A draft starts with `default_approvals` (the server's when tethered
or attached) unless you choose another. Any viewer can switch a live interactive session for
all viewers. **Allow approves pending operations too.** The switch lasts until the session unloads and
does not change the default or other drafts.

The terminal reads your preferences at startup. Recent choices and the sidebar setting
apply across workspaces and products. A standalone terminal uses a private SQLite database at
`$XDG_STATE_HOME/skyhook/state.db` (by default `~/.local/state/skyhook/state.db`), or
`%LOCALAPPDATA%\skyhook\state.db` on Windows. [Tethered or attached](tethering.md), it
uses only your [server account's preferences](server.md#personal-preferences) and follows
recent choices and defaults as they change. Only untouched drafts take new defaults.
A refused message or a retry that doesn't continue the root doesn't change preferences.
Saving preferences doesn't change your configuration. Session titles stay with their history.

A sidebar beside the conversation shows the application's name, then the session's title; click
the title to rename the session. Below, it lists the MCP servers the viewed agent can use, with their startup status,
and the viewed agent's todos, with the viewed agent's capabilities pinned to its bottom. For the
root agent of a new session these are what the mode of the next message grants, so cycling modes
changes them. Once the root agent runs, choosing a mode for the next message that changes what it
runs, including its own mode after the configuration redefined it, previews the change: a green
`+` marks a server that mode would add, and a server it would remove is greyed out. A section with
nothing to list is left out, title included. The sidebar is shown by default; `Ctrl+X B` or
`/sidebar` toggles it.
Host-defined capabilities show the titles their product declares; one it no longer declares
falls back to its namespaced name. Long labels are shortened with `…`.
Terminals narrower than 100 columns hide it without changing the saved setting.

The bottom bar uses this format:

```text
default · openai/fast (gpt-5-mini) · 3f9c2a7d…       8.4k · 200k(31.2k) · 42% (54k/128k)
```

The left side is the mode, the configured `provider/model` name with its API model ID in
parentheses when the two differ, after the delegation's name when the next message goes out in
one (`default · alpha · alpha/large · …`), the working directory, and the session ID. The statistics are session output tokens,
session total input tokens (uncached input), and the selected agent's context occupancy as the
last response that reported its prompt counted it
(tokens/model capacity). Session totals include children and compaction; a count a provider did
not report adds nothing. Context includes instructions, tools, history, runtime state and that
response; it is not cumulative usage. It appears as `—` until a response reports its prompt,
including after compaction.

## Colours

The interface draws in one of two sets of colours, chosen once as it starts.

**Full colours** are the product's own look: 24-bit colour on its own dark background.

**Simple colours** use only what every colour terminal has: your terminal's default
foreground and background, its red, green, yellow, magenta and cyan, and bold, dim and
reverse video. They follow your terminal theme, light or dark, and are the same in every
product. Secondary text is dim, selections are in reverse video, and lines mark the
composer and menus off from the conversation. Italic, underline and strikethrough are not
drawn.

The first of these that applies decides:

1. `SKYHOOK_COLORS=full` or `SKYHOOK_COLORS=simple` in the environment.
2. `COLORTERM=truecolor` or `COLORTERM=24bit`, which most terminals that draw 24-bit colour
   set: full colours.
3. The terminal's own answer. Skyhook asks it whether it keeps a 24-bit colour and uses
   simple colours only if it answers that it does not. A terminal that does not say gets
   full colours, since most terminals draw them.

A terminal that cannot draw 24-bit colour and does not say so therefore gets full colours:
set `SKYHOOK_COLORS=simple` there. A terminal that answers nothing at all delays startup by
two seconds; setting `SKYHOOK_COLORS` or `COLORTERM` skips the question.

## Keyboard and mouse

The command palette and `/help` also list these shortcuts. `Ctrl+X` is a leader: release it, then press the next key when ready, or `Esc` to cancel.

| Shortcut | Action |
| --- | --- |
| `Ctrl+P`, `/` | Commands |
| `Ctrl+X N`, `Ctrl+X S`, `Ctrl+X W` | New session, switch session, close session |
| `Ctrl+X L`, `/rename` | Rename the session |
| `Ctrl+X M`, `/model` | Delegation or model for subsequent user messages |
| `Ctrl+X A` | Agent picker |
| `Ctrl+X I`, `/queue` | Edit or remove queued prompts |
| `/resume` | Send locally queued prompts with their original choices |
| `Ctrl+X C`, `/retry` | Continue failed or interrupted turns; use the current model and mode for all held prompts |
| `Ctrl+X T`, `/details` | Toggle tool details |
| `Ctrl+X F`, `@` | Attach a workspace file |
| `Ctrl+X B`, `/sidebar` | Toggle the sidebar |
| `Ctrl+X R`, `/attention` | Reopen pending questions and permissions |
| `Ctrl+X O`, `/scope` | Edit the draft's scope panel at the top of the root's conversation, when the application has one |
| `Ctrl+X ←`, `Ctrl+X →` | Previous/next of Conversation, Requests, Jobs (wrapping) |
| `Ctrl+X ↑`, `Ctrl+X ↓` | View the agent above/below in the tree (wrapping) and focus the tree |
| `↑`, `↓`, `PageUp`, `PageDown` in the tree | View the agent above/below, or a page above/below, at its latest activity |
| `Ctrl+X Y`, `Ctrl+X X` | Copy message/selection, export conversation |
| `Tab`, `Shift+Tab` | Next/previous [mode](permissions.md#modes) in the composer; next/previous row in the tree or conversation. With a fixed root mode, `Shift+Tab` moves between a draft's scope panel fields and the composer, scrolling the panel into view |
| `Ctrl+X P`, `/mode` | Choose the mode from a list |
| `Ctrl+X V`, `/approvals` | Choose the [approval mode](permissions.md#approval-policy) for this draft or live session only; Allow also approves all pending requests for approval |
| Click a pane | Focus composer, tree, or conversation |
| `Enter` | Send/queue, select, expand |
| `Alt+Enter`, `Ctrl+J`, supported `Shift+Enter` | Newline |
| `PageUp`, `PageDown` | Scroll history; page through a draft taller than its box |
| `Ctrl+Alt+U`, `Ctrl+Alt+D` | Half-page scrolling |
| `Home`, `End` in content | Beginning, latest |
| `[`, `]` in content | Previous/next inspector tab |
| `Esc` | Close local UI, dismiss/cancel prompts, otherwise interrupt work, cancelling the running foreground tool |
| `Ctrl+C` | Clear draft, otherwise interrupt (as `Esc`)/quit; in a prompt, clear its text, otherwise as `Esc` |
| `Ctrl+X H`, `/help` | Help and shortcuts |
| `Ctrl+X Q` | Quit |

The `Ctrl+X` preview stays open until the next key; `Esc` cancels it. It shows Model
and Inspect agent, plus Questions when requests are pending, Sessions when another open
session needs attention, Edit queue when queued messages are available, and Continue when
something can be continued. Other bound shortcuts still work even when hidden
from the preview.

Type `/` in an empty composer to open the command palette. Search by command name
(with or without `/`), label, or configured shortcut; exact command names take priority over label matches.
The command palette omits navigation-only actions; the `Ctrl+X` arrows step through
agents and inspector tabs. Click the conversation, or pick an agent with `Ctrl+X A`, to focus it.
Menus use arrows, mouse hover, the mouse wheel, or `Ctrl+P/N`, and `PageUp`/`PageDown` move the
selection a page of the rows shown, keeping its place on screen; Enter or Tab activates
the selected item. Quitting or closing a session while work is running, and cancelling a job,
first ask a Yes/No question that starts on No, so only choosing Yes goes ahead. Once it has
quit it gives the shell its screen back and stops its sessions' work in order, however long
that takes; `Ctrl+C`, `SIGTERM`, `SIGINT` or `SIGHUP` meanwhile ends it at once.
The Agents palette labels its Status column and its Output, Input (uncached),
Context, and Time statistics. The composer
wraps at word boundaries and grows with its draft up to half the space between the top and
bottom bars, then scrolls to follow the cursor; the mouse wheel over a taller draft scrolls it
without moving the cursor. It supports word movement, selection, `Ctrl+A/E`,
`Ctrl+W`, `Ctrl+U/K`, undo with `Ctrl+Z` or `Ctrl+-`, and redo with `Ctrl+Y`, `Ctrl+Shift+Z` or
`Ctrl+.`. `Home`/`End` move to the start/end of the line, and `Ctrl+Home`/`Ctrl+End` to the
start/end of the draft. Up/Down move through displayed input rows; in an empty composer they
recall earlier prompts, and keep stepping through them until the recalled prompt is edited.
Click agent and tool rows, scroll the relevant panel, or drag across text in user/agent messages
and tool output: releasing the mouse copies the selected characters, and `Ctrl+X Y` (or `y` while
content is focused) copies them again. A plain click copies nothing. Selecting text never scrolls the
conversation, and open palettes and text pages stay where they are under the pointer. Selection
supports parts of a line and multiple lines. It stays in place while a reply streams and finishes,
and when the terminal is resized, as long as the selected text is unchanged. Copying preserves
Unicode and the source's own indentation without adding newlines at visual wraps. The indentation
of tool output and arguments, the `+`/`−` markers of changes, and the expand/collapse glyphs and
spinners of blocks and tool cards are not selected. In a table, selection follows the cells in
reading order rather than the drawn grid: each table cell copies as one line, whole however it
wraps, without borders or padding, and an empty cell copies as an empty line. Each copy reports
how many characters it sent to the terminal; the terminal does not confirm that it accepted them.
The top line holds the tabs. The bottom bar shows the model, the workspace, the session ID
and token statistics. These are plain text; use the terminal emulator’s selection gesture
(usually Shift-drag) and copy shortcut. Copy uses the terminal's OSC 52 clipboard support. `@` or `Ctrl+X F` attaches a workspace file
(press `Esc` to keep a typed `@`): image files attach as images and other files as text.
If a file is still being read when you press Enter, the message stays in the composer.
Press Enter again after the read finishes to send the message or save the edit.
The picker lists up to 10,000 workspace files by path, leaving out what Git and ripgrep would:
hidden files and directories (including `.skyhook`), paths matched by `.gitignore` (in a Git
repository or not), `.ignore` files, and Git's global and repository excludes. It always skips
`target` and `node_modules` directories, and does not follow symbolic links.
For an image outside the workspace, name it on the command line instead, for example
`skyhook -p "Explain this error" --image ../screenshots/error.png`.
Attachments are listed below the composer, and attached text is sent after the message. Pastes longer than 12 lines appear as inline items at the cursor. Type
before, between, or after multiple paste items; move across, select, delete, and undo them as
single editing units; pasting the same text again right after its item expands it into editable
text. Sending or copying expands their original contents in place. Shorter pastes
remain ordinary editable text. Use `/attachments` to inspect or remove pasted items and attachments.
Questions and permissions open even while inspecting the agent tree or
conversation; open menus keep input focus until closed. `Esc` dismisses foreground
questions and permissions without answering them; reopen pending requests with `Ctrl+X R`
(or `/attention`, labelled **Reopen questions and permissions** in the palette).
Sending a message leaves pending questions and permissions open.
For background questions, `Esc` cancels the request; cancelled requests cannot be reopened.

Renaming opens a prompt of its own, ahead of pending questions and permissions, with the title you
set ready to edit, or empty while the title is automatic; the composer and its draft are left
alone. `Enter` saves the title, and saving it empty returns the session to its automatic title.
`Esc` cancels the rename. A draft has nothing to rename until its first message is sent.

Within questions and permissions, `↑`/`↓` moves focus, `PageUp`/`PageDown` scrolls
the prompt text, and `Ctrl+PageUp`/`Ctrl+PageDown` scrolls long answer descriptions.
A question batch heads its prompt with each question's header as a tab: the one in view
highlighted, `✓` answered, `○` still open, then Review, which `→` reaches from the last question
however many are answered and which lists each answer, unanswered ones marked. Options the agent
recommends are tagged; nothing starts chosen. When options carry previews, the focused option's preview stands beside
the options in a wide terminal and under the option in a narrow one. Every preview takes the
room of the tallest, so moving between options keeps the panel still; likewise every page of a
batch keeps the height of its tallest question.
In multi-question prompts, `←`/`→` switches questions while navigating choices, preserving
each question's selected option and unfinished text. Typing enters text-editing mode, where
`←`/`→` moves the cursor; `Tab` switches between editing and question navigation. `Enter`
confirms an answer and advances to an unanswered question; switching alone never submits.
The mouse wheel scrolls the text or choices beneath the pointer. Drafts remain intact while
answering questions or inspecting details.
For a single choice, `Enter` accepts the focused suggestion, with any text you typed as
a comment. Focus **Write an answer…** to send your own text instead. Moving focus alone
doesn't change an answer you already confirmed.
A question taking several answers shows a box beside each option.
Use `↑`/`↓` to move between options and `Space` to tick or untick one. Typing or pasting
starts editing, where `Space` inserts a space. Press `Tab` to return to the options without
losing your comment or selections, then `Tab` again to continue editing.
Text on the last choice is another answer. On a boxed option, the text is a comment
on the ticked ones, or the answer if none is ticked. For answering agent questions from a script, see
[jobs and agents](../scripting/jobs-and-agents.md#delegation-and-child-input).

See [sessions and context](sessions-and-context.md) for compaction and persistence,
and the [CLI reference](../reference/cli.md) for startup options.

### Product-provided views and actions

An embedding product can add read-only tabs after the built-in inspectors. Cycle them with the
same tab shortcuts or click their headers. Their data refreshes in the background, so loading a
view does not block typing, switching sessions or resizing the terminal. A view that takes the
whole screen may keep the agent tree: in a column beside it on a terminal at least 100 columns
wide, headed by how many agents run and in which modes, or below it on a narrower one. There,
`Tab` and `Shift+Tab` move between the view and the agents, `↑`/`↓` step through the agents
without leaving the view, and clicking an agent or pressing `Enter` on it opens its conversation,
as choosing it from the Agents palette does.
