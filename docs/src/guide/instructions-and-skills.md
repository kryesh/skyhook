# Instructions and skills

## Instructions

Skyhook loads at most **one user instruction file** and **one file in the exact resolved
workspace directory**. It does not walk workspace ancestors for instructions. `--workspace PATH`
selects that workspace; `--config` selects only YAML configuration and does **not** suppress
instruction discovery.

Within each directory, filenames are checked in this order:

1. `AGENTS.md`
2. `agents.md`
3. `Agents.md`
4. `AGENTS.MD`

The first existing filename is selected. If reading it fails, Skyhook does not try a lower-priority
spelling in the same directory. A readable empty file counts as selected, so it does not trigger
fallback either. An instruction file must be a regular UTF-8 file of at most 1 MiB; a larger file or one that is not a regular file is skipped with a startup warning, and other read failures stop startup.
A symbolic link whose target is missing counts as absent.

For user instructions, Skyhook first checks `$XDG_CONFIG_HOME/skyhook`, then falls back to
`$HOME/.config/skyhook` if the first location is absent or fails. It never loads both user files.
If no fallback succeeds, all non-missing user-file errors are reported. Missing optional files
are fine; an unreadable selected workspace file is an error.

For example, on a case-sensitive filesystem:

```text
$XDG_CONFIG_HOME/skyhook/agents.md  # Selected user file if AGENTS.md is absent.
$HOME/.config/skyhook/AGENTS.md     # Not loaded when the XDG selection is readable.
/project/AGENTS.md                 # Not loaded for workspace /project/app.
/project/app/AGENTS.md             # Selected workspace file, even if empty.
/project/app/agents.md             # Ignored when AGENTS.md exists, even if unreadable.
```

User instructions are supplied before workspace instructions, with their source identified.
A workspace file with the same text as the user's is supplied only once. Root and child agents
share these instructions.

## Host-owned skills

Skills are exposed through the `skill` tool, which is offered only when at least one skill was
discovered. A session's skills come from two places, layered as user and workspace layers are:

- the **host's** skills, held by whatever hosts the session: `~/.agents/skills` in the user's
  own directory for the command line, and the system's and the account's skill directories for
  a [server](server.md#skills-and-instruction-text) session;
- the **workspace's** skills, `.agents/skills` in the workspace and each directory above it,
  read on the session's root, wherever the root is.

Of skills of one name, the one nearest the workspace wins, and any workspace skill wins over the
host's. Discovery happens as a session opens; a session already open is not offered skills added
later. An agent whose location is a remote target is offered the same skills, and
`.agents/skills` directories on that target are not read. A skill directory contains `SKILL.md`
and optional supporting files, conventionally grouped in `scripts/`, `references/`, and
`assets/`:

```text
.agents/skills/release/
├── SKILL.md
├── assets/
│   └── logo.png
├── references/
│   └── template.md
└── scripts/
    └── release.py
```

Skill YAML frontmatter may contain arbitrary metadata, but its values must be JSON-compatible:
mappings with string keys, sequences, strings, booleans, finite numbers, and null. Duplicate or
non-string keys, custom tags, non-finite numbers, and YAML `<<` merge keys are rejected. Anchors
and aliases are supported with bounded expansion. A `description` must be a string; a skill with
any other non-null description is skipped with a warning.

## Loading and copying assets

The examples below assume the `release` skill layout shown above.

All `skill` arguments are optional and nullable; native calls supplying `null` behave like calls
omitting those fields. Without `name`, the call lists available skills; `path` requires `name`.

```js
await tool.skill(); // {kind: "list", skills: [{name, description}]}
await tool.skill({ name: "release" }); // Complete SKILL.md, assets tree, and location
await tool.skill({ name: "release", path: "references" }); // Directory subtree
await tool.skill({ name: "release", path: "references/template.md" }); // Original text
await tool.skill({ name: "release", path: "assets/logo.png" }); // Attached image
```

Results have a `kind` discriminator: `list`, `skill`, `directory`, `text`, `image`, or `binary`.
Base skill results contain `location`, complete `content`, and, when the skill has other files, an
`assets` text tree that includes nested files but excludes the already-loaded root `SKILL.md`.
Directory results use the same tree format, rooted at the selected path. Trees mark symlinks without
descending through them. Long trees and asset text are saved in full and can be paged using `jobs`.

Text assets (including JSON, YAML, source code, and SVG) are returned unchanged, never executed.
Supported raster images are attached with metadata, and one that does not decode is an error.
Other binary files return metadata rather than raw binary or base64 content. Paths inside a skill
must be relative and cannot escape its root. Use `path: "."` to browse the root.

Each skill is read on the machine that keeps it: a workspace skill on the root, a host's skill
where the host keeps it. `location` is `{path, target: "root"}`, the skill directory's absolute
path on the root, so ordinary tools can reach its files. `target` is included only for agents
with the `targets` capability; an agent on a remote target without it cannot reach the root, so
its results have no `location`.

Where the host's machine is the root's, as for the command line and a session in a server's scratch place,
a host's skill's location is its own directory. Where the root is another machine, such as a
server's [session on a machine](server.md#sessions-on-machines), the session keeps a copy of
the skill there: the `skill` call that loads a skill's instructions first brings the copy in
step with the host's directory, sending only the files that changed and removing those the host
no longer has, and its `location` is the copy's. Nothing is copied that no call asked for. A
session's copies are in a directory of its own in `skills` in the root user's cache directory,
beside its [spill files](../reference/job-output.md#spill-files): `~/.cache/skyhook/skills`, or
under `$XDG_CACHE_HOME` when that is set; on Windows, `%LOCALAPPDATA%\skyhook\skills`. A copy
holds the host's regular files byte for byte, with the host's files' permissions, and none of
its links; a change to only a file's permissions reaches the copy when its content next
changes. As a session's spill directory is, its directory of copies is its user's alone: one
that already exists as a link is replaced, and one
other users can enter is refused on every call, before anything in it is read or written. The
machine's user may clear the directory. A copy that cannot be brought in step fails the call
with why, and gives no location. So does a skill the root's machine cannot keep file for file:
on Windows, one with an entry named for a device, such as `CON` or `lpt1.txt`, an entry ending
in a dot or a space, one holding any of `<>:"|?*\`, two entries of one directory whose names
differ only by case, or a name that differs only by case from another skill the host offers;
the call names the entry, and nothing is copied. Copy an asset with
[`write`'s `source`](../reference/tools.md#creating-files-with-write), which also delivers it
to an agent working on a remote target:

```js
const { location } = (await tool.skill({ name: "release" })).unwrap();
await tool.write({
  path: "tmp/release.py",
  source: { path: `${location.path}/scripts/release.py`, target: "root" },
});
```

An agent on the root can omit `target`.

A [mixed-file test workspace](https://github.com/kryesh/skyhook/tree/main/crates/skyhook/src/tool/builtins/testdata/skill-workspace) includes its hidden
`.agents/skills/mixed-assets/` directory. Its tests exercise native calls, explicit nulls,
asset discovery, UTF-8 and binary files, image attachments, and path containment.
