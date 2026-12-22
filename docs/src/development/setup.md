# Development setup

## Prerequisites

- Rust 1.100 or newer via rustup, and [just](https://just.systems/) on `PATH`.
- [Zig](https://ziglang.org/download/) on `PATH` (or `CARGO_ZIGBUILD_ZIG_PATH`) for the debug
  shims and daemons. The release image uses Zig 0.17.1.
- `curl` on `PATH` to fetch the debug server's enrolment token on first use.
- `python3` on `PATH` for the test suite, whose MCP tests run a scripted server.
- npm on `PATH` for a debug build of the web client, whose editor it installs the packages of.
- Docker or Podman for [release builds](#release-builds), which need nothing else on this list
  but just.

```sh
git clone https://github.com/kryesh/skyhook.git
cd skyhook
just setup
```

`just setup` adds `rustfmt`, `clippy`, the worker targets and `wasm32-unknown-unknown` for
browser checks. It installs the versions of `cargo-zigbuild`, [xwin](https://github.com/Jake-Shadle/xwin),
`cargo-nextest` and Trunk pinned in the `justfile`, then reports any missing tools above.

**Windows SDK license:** `just windows-sdk` runs `xwin --accept-license`, automatically
accepting [Microsoft's license](https://go.microsoft.com/fwlink/?LinkId=2086102) when it
downloads the Windows SDK and MSVC runtime. Building all daemons runs this recipe, including
`just build`, `just run-server` when the Windows daemon is missing, `just build-release` and
`just image`. The SDK and runtime are cached under `target/` or in the image build by xwin
version and pinned Visual Studio manifest.

For the Windows daemon, Zig compiles the C code and Rust's bundled `rust-lld` links the
executable. The recipe appends its static runtime and linker flags to Cargo's effective
`CARGO_ENCODED_RUSTFLAGS`, `RUSTFLAGS` or target flags, in that order of precedence.
See [remote transport and shims](remote-transport-and-shims.md) for worker profiles and artifacts.

## Release builds

Release builds run in a container image build on a Linux host; only x86_64 hosts have been
tested. The `Dockerfile` installs the toolchain, so the host needs only just and Docker or
Podman. Builds that include daemons [accept Microsoft's license](#prerequisites).

- `just build-release` builds everything: it runs the five `build-*-release` recipes below.
- `just build-cli-release` leaves `bin/skyhook` and `bin/skyhook-security`, which embed release
  shims compiled in the same image build.
- `just build-server-release` leaves `bin/skyhook-server`, which embeds the release web client
  compiled in the same image build. The [server image](../guide/server.md#the-image) holds the
  same server, the shims and gzip-compressed copies of all the daemons for
  [authenticated downloads](../guide/server.md#downloading-the-daemon).
- `just build-shims-release` stages the release shims into `target/shims`, where debug builds
  read them.
- `just build-daemons-release` stages the release daemons into `target/daemons`, where a server
  run from the checkout can [hand them out](../guide/server.md#downloading-the-daemon) from.
- `just build-web-release` stages the release web client into `target/web`, which a release
  server embeds.
- `just install` runs `just build-cli-release` and installs both applications into
  `~/.local/bin`.
- `just image` builds the [server image](../guide/server.md#the-image) and the
  [daemon image](../guide/daemon.md#running-it-in-a-container) and tags them `skyhook-server`
  and `skyhook-daemon` in the machine's image store, each with the workspace's version from
  `Cargo.toml`, such as `skyhook-server:0.8.4`, and with `latest`. It passes `--load`, so the
  images reach the image store whichever Buildx builder makes them; Podman, which always
  stores what it builds, accepts the option from 3.4. No recipe pushes an image anywhere.
  The daemon image sets `SKYHOOK_AUTO_UPDATE=false`: replace the image to update the daemon.

The applications are linked dynamically against the image's C library, Debian 13's glibc, so they
use the name resolution of the machine they run on. That machine needs glibc 2.38 or newer and no
other library: the unwinder is linked into the applications, and their build fails if they would
need more than the C library. The server is linked statically with that C library inside, and its
build fails unless it is. The shims and daemons are static musl builds for Linux. On Windows the
shim targets `windows-gnu` and the daemon `windows-msvc` with the runtime linked statically.

The applications, the server and the server image are built for the build machine's platform
alone, and the build stops if it is asked for them on another. The daemon image is built for `linux/amd64`
or `linux/arm64` on a machine of either, since every daemon is cross-compiled on the build
machine: `just image` builds the build machine's, and the other is built by naming its platform
and a tag of its own.

```sh
docker buildx build --load --platform linux/arm64 --target daemon --tag skyhook-daemon:arm64 .
```

Podman keeps the layers it builds for each platform apart, so with it a build for another
platform installs the toolchain and compiles the daemons again.

Daemon builds, debug and release, use the `v8` crate's prebuilt archive for each target. The
first release build of the applications or server compiles V8 from source, taking several
CPU-hours. The image build keeps the result until the `v8` version in `Cargo.lock`, the
`Dockerfile`'s V8 steps or the pinned toolchain changes.

To upgrade V8, bump `v8` in `crates/script/Cargo.toml`, run `cargo update -p v8` and set
`GN_REVISION` in the `Dockerfile` to the `gn_version` revision in the new crate's `v8/DEPS`.
Update `RUSTY_V8_ARCHIVE_SHA256` in the `justfile` with the digests of the three compressed
release archives for the daemon targets from the [rusty_v8 release](https://github.com/denoland/rusty_v8/releases).
The `v8` crate verifies these archives for release daemons. Check the source build with the
builder's Clang, which follows Rust's LLVM major.

To update the Windows SDK, MSVC runtime and Universal CRT together, replace the `Manifest`
item in `.config/xwin.json` with the `VisualStudio.vsman` entry from Microsoft's
[VS 17 release channel](https://aka.ms/vs/17/release/channel). Set `vs_manifest_sha256` in the
`justfile` to the SHA-256 of the file downloaded from that entry's URL, **not** the digest
in the channel. Run `just windows-sdk` to verify it, then `just build-daemons` to check the build.

What the image build keeps is its intermediate layers, about 25 GB, which stay in the image
store after the images are made; removing them makes the next build compile everything again, V8
among it. Docker keeps them in its build cache, which `docker builder prune` empties. Podman keeps
them as unnamed images: `podman image prune` removes them, along with every other unnamed image
on the machine.

The recipes run `docker buildx build`. Set `image_build` to use another command or to pass it
options:

```sh
just image_build='podman build' install
just image_build='docker buildx build --memory 24g' build-release
```

The image build runs the `compile-*` recipes. `just compile-web-release` builds the web client
with Trunk, `wasm-bindgen`, `wasm-opt` and npm as the `Dockerfile` installs them, and stages a
Brotli copy beside each file a browser takes compressed. Neither the documentation build nor
the browser code needs V8.

`just compile-shims-release` and `just compile-daemons-release` cross-compile all workers with
`cargo zigbuild`. Both recipes also run on any machine with the tools the `Dockerfile` installs
for them.

`just compile-cli-release` builds the applications and `just compile-server-release` the
statically linked server, each for the machine's own target. The image build sets
`RUSTY_V8_ARCHIVE` and `RUSTY_V8_SRC_BINDING_PATH` for these recipes to use the V8 it compiled.
Without them, the `v8` crate downloads its prebuilt V8 as it does for a debug build.

## Common tasks

Run `just` from the repository root to list the available commands by group.

| Command | Purpose |
| --- | --- |
| `just setup` | Install the Rust-side tooling and the shims', the daemons' and the browser's targets for debug work, and name the other tools that are missing. |
| `just windows-sdk` | Cache the Windows SDK and MSVC runtime for the Windows daemon. |
| `just build` | Debug builds of everything: `build-cli`, `build-server`, `build-shims`, `build-daemons` and `build-web`; requires Zig, Trunk and npm. |
| `just build-cli` | Debug builds of both applications; they read `target/shims` live at runtime. |
| `just build-server` | A debug build of the server; it reads `target/web` on each page load. |
| `just build-shims` | Cross-compile debug shims for every Linux and Windows target into `target/shims`; requires Zig. |
| `just build-daemons` | Cross-compile debug daemons for every Linux and Windows target into `target/daemons`; requires Zig. |
| `just build-web` | Build only the debug web client into `target/web`; requires Trunk and npm. Refresh the page to use it. |
| `just run [args]`, `just run-security [args]` | Run a debug application with your own configuration. |
| `just run-server [args]` | Run a debug server on `http://127.0.0.1:8080` by default, with a first admin `admin` whose password is `admin`. Build missing web, shim and daemon artifacts first. |
| `just run-daemon` | Connect a debug daemon to that server as a machine of its first admin's own. Enrol it on first use. |
| `just run-tether [args]`, `just run-security-tether [args]` | Connect either application to the debug server. They share a development configuration and registration. On first use, paste the printed enrolment token at the prompt. |
| `just run-attach [args]`, `just run-security-attach [args]` | Attach either application through the debug daemon's own file with `--attach`. Neither reads user configuration or falls back to another daemon. |
| `just build-release` | Release builds of everything: `build-cli-release`, `build-server-release`, `build-shims-release`, `build-daemons-release` and `build-web-release`. |
| `just build-cli-release` | Release builds of both applications in `bin/`, embedding release shims; runs the image build. |
| `just build-server-release` | A release build of the server in `bin/`, embedding the release web client; runs the image build. |
| `just build-shims-release` | Size-optimised shims staged into `target/shims`; runs the image build. |
| `just build-daemons-release` | Release daemons staged into `target/daemons`; runs the image build. |
| `just build-web-release` | The release web client staged into `target/web`; runs the image build. |
| `just install` | `build-cli-release`, then install both applications into `~/.local/bin`. |
| `just image` | The server image and the daemon image for this machine's platform, in its image store; runs the image build. |
| `just compile-cli-release`, `just compile-server-release`, `just compile-shims-release`, `just compile-daemons-release`, `just compile-web-release` | The image build's own steps; see [release builds](#release-builds). |
| `just test` | Nextest suite over the workspace and all targets. |
| `just lint` | Clippy over the workspace and all targets, and over the crates a browser links for its target, with warnings denied. |
| `just fmt` | Format Rust code. |
| `just docs` | Build the public documentation site, the web crate's documentation binary, into `target/docs-site`. |
| `just docs-serve` | Build the documentation site and serve it on `http://127.0.0.1:8000`. |
| `just pages-build` | Build the Pages artifact and add `.nojekyll`. |
| `just pages-publish [remote] [branch]` | Publish the built site from a worktree of its own, never force-pushing; defaults to `origin` and `pages`. |

### Running locally

`just run` and `just run-security` need [your own configuration](../getting-started/first-session.md)
to run locally. They use the usual user and workspace files or `--config`. None of the recipes
configure providers for you.

The server, daemon and tethered applications keep their development state under
`$XDG_STATE_HOME/skyhook-dev` (by default `~/.local/state/skyhook-dev`). Directories are
private (`0700`), new configuration files are `0600`, and existing configurations are never
replaced. State outlives `cargo clean`.

- `just run-server` keeps accounts, configuration and provider sign-ins in `server/`. It reuses the
  staged web client and every staged worker, including release builds. A missing web build needs
  npm and Trunk; missing workers need Zig.
  `SKYHOOK_SHIMS_DIR` and `SKYHOOK_DAEMONS_DIR` select your own artifacts instead. After web
  UI changes, run `just build-web` in another terminal and refresh the browser. After worker
  changes, run `just build-shims` or `just build-daemons`, then restart the server.
- Start the server first, then run `just run-daemon`, `just run-tether` or `just run-security-tether`
  in another terminal. They use `SKYHOOK_SERVER` if set, otherwise the same
  [public URL](../guide/server.md#running-it) as `just run-server` given the same environment.
  The daemon's `daemon/config.yaml` starts with no targets. `just run-daemon` defaults
  `SKYHOOK_AUTO_UPDATE` to `false` to keep Cargo's debug binary in place. Both tether recipes use
  `tether/config.yaml`, which keeps the server URL until edited. All three respect `SKYHOOK_CONFIG`
  and never fall back to your user configuration.
- The daemon keeps its key in `daemon/`. Both tethered applications share the client key in
  `tether/credentials/`. Until they have keys, they fetch the debug admin's enrolment token unless
  `SKYHOOK_ENROLMENT_TOKEN` is set; the application still prompts for the token. Delete the
  corresponding state directory to start afresh.
- With `just run-daemon` running, use `just run-attach` or `just run-security-attach` in another
  terminal. All three use `$XDG_RUNTIME_DIR` or, where unset, `runtime/` under the development
  directory. To use a different daemon key directory, set `SKYHOOK_STATE_DIR` in both terminals.

A plain `cargo build` builds the two applications; pass `-p skyhook-shim` to build the shim.
Shims are only ever built by the shim recipes; an application built without them reports
an explicit missing-shim error when asked to connect to a remote target. The web client is
built only by the web recipes. A debug server started without a client says so in its log and
serves no page until you build one. A release server cannot be built without it.

## Verification

Follow the repository policy in [AGENTS.md](https://github.com/kryesh/skyhook/blob/main/AGENTS.md).
The standard checks are:

```sh
just fmt
just lint
just test
```

When running Cargo directly, cover the whole workspace:

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo nextest run --locked --workspace --all-targets
```

Nextest does not run doctests; run `cargo test --locked --workspace --doc` separately
when changing Rust documentation examples. For documentation changes, run `just build-web` or
`just docs` and check the pages; see [documentation and publishing](documentation.md).
`AGENTS.md` also covers test policy, including stress runs for tests that coordinate gated
provider steps.

`just lint` also checks the browser crates on `wasm32-unknown-unknown`. The tests run on the
build machine. Run `just build-shims` and `just build-daemons` after changing worker
dependencies or anything under `cfg(windows)`.

See [architecture](architecture.md#crate-layout) for the crates and
[documentation and publishing](documentation.md) for local preview and manual GitHub Pages
publishing.
