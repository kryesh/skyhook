# Documentation and publishing

The documentation's sources live in `docs/src`, its contents in `docs/src/SUMMARY.md`. The web
client shows them: a server's page holds them under `/docs`, read signed in or not, and the
public site is a build of the client that holds the documentation alone. Nothing generated is
committed.

## Writing and reviewing

Follow [AGENTS.md](https://github.com/kryesh/skyhook/blob/main/AGENTS.md): document behavior,
usage, and non-obvious rationale, and keep each page focused on its audience.

- **Getting started, guides, and configuration** explain what users can do, how to configure it,
  and which limits or security boundaries matter. Keep internal types, storage schemas,
  transport machinery, and rendering algorithms out of these pages.
- **Scripting and reference** describe callable interfaces, result shapes, lifecycle behavior,
  and examples. Distinguish supported contracts from implementation details.
- **Development** covers library APIs and implementation responsibilities. Keep the
  [architecture](architecture.md) accurate when those responsibilities or boundaries change.

Describe the current behavior rather than accumulating historical implementation notes.
Give shared behavior one main explanation and link to it from other pages. Check behavioral
claims and examples against the implementation, including defaults, limits, and failure cases.

The contents are `SUMMARY.md`'s: its first heading is its title, each later heading a part, and
each linked page a page of the contents, a page in a nested list under the page of the item
holding it. A page is at its path without `.md`; `index.md` is the documentation's first page.

Link to another page by its relative path, such as `../guide/headless.md`, to one of its
headings by that path and the heading's name, such as `../guide/server.md#accounts`, to a
heading of the same page by its name alone, and to a repository file by its
`https://github.com/kryesh/skyhook/blob/main/...` address. A heading is named by its words in
lower case, each white-space character a `-`, and everything but letters, digits, `-` and `_`
left out; a name a heading above it on the page already took gains `-1`, `-2` and so on, and a
heading that this leaves with no name fails the build. An
`http://` or `https://` address opens in a new tab; a link to any other scheme fails the build.

A line holding only `{{#include <file>}}` is replaced by the whole of that file, named from the
page's directory: the configuration overview includes the root `config.example.yaml` this way
instead of keeping a second copy.

Write Markdown with tables, strikethrough and task lists; raw HTML shows as its text. Fenced code
names its language after the fence (`sh`, `yaml`, `json`, `js`, `rust`, …) and is highlighted
where the client's highlighter has a grammar for it; what follows a comma in the info string is
ignored.

## Build and preview

```sh
just build-web     # the web client, its documentation built in
just docs          # the public site, into target/docs-site, for /skyhook/
just docs /        # the public site for another path, here a host's root
just docs-serve    # the public site for /, then served on http://127.0.0.1:8000
just pages-build   # the public site, then .nojekyll for GitHub Pages
```

Every build of the web crate reads the documentation, and fails naming the page, the line and
the address of every link to a page the contents do not list or to a heading its page does not
have.
After editing, check the affected pages in a server's client or the public site: a build
establishes that every link leads somewhere, not that examples are correct.

The public site is a page that runs the client's documentation alone. It is built for the one
path it is published at, `/skyhook/` unless `just docs` is given another, and its `404.html` is
that page again: a host that serves `404.html` for a path it holds no file at, as GitHub Pages
does, opens a link to any page. A plain file server, such as `docs-serve`'s, answers such a link
with its own 404; from the front page every page opens. The site needs JavaScript to show any
text.

## Publishing

```sh
just pages-publish [remote] [branch]   # defaults: origin, pages
```

Publishing is explicit, not part of a normal build. Choose a remote that points to the intended
GitHub repository. The recipe requires a clean checkout, builds the committed sources in a
worktree of its own under `target/`, refuses to publish over a branch that contains sources, and
pushes without force. Your source checkout and local branches are untouched.

In the GitHub repository's **Settings → Pages**, choose **Deploy from a branch**, **`pages`**,
**`/ (root)`**. The documentation URL is <https://kryesh.github.io/skyhook/>.
