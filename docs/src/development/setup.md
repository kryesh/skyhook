# Development setup

## Prerequisites

- Rust 1.100 or newer via rustup, and [just](https://just.systems/) on `PATH`.
- [Zig](https://ziglang.org/download/) on `PATH` (or `CARGO_ZIGBUILD_ZIG_PATH`) for the debug
  shims and daemons; debug builds of the applications and tests do not need it.
- `python3` on `PATH` for the test suite, whose MCP tests run a scripted server.
- Docker or Podman for [release builds](#release-builds), which need nothing else on this list
  but just.

```sh
git clone https://github.com/kryesh/skyhook.git
cd skyhook
just setup
```

`just setup` adds the `rustfmt` and `clippy` components, every target the shims and the
daemons are built for and `wasm32-unknown-unknown`, which `just lint` checks the crates a
browser links against, and installs `cargo-zigbuild`, `cargo-nextest`, and mdBook with
`cargo install`. It then names whichever of Zig, `python3` and the container tool is missing. See
[remote transport and shims](remote-transport-and-shims.md) for their profiles and artifacts.

## Release builds

Release builds run in a container image build on a Linux host; only x86_64 hosts have been
tested. The `Dockerfile` installs a pinned toolchain, so the host needs only just and Docker or
Podman.

- `just build-release` leaves `bin/skyhook` and `bin/skyhook-security`, which embed release shims
  compiled in the same image build.
- `just build-shims-release` stages the release shims into `target/shims`, where debug builds
  read them.
- `just build-daemons-release` stages the release daemons into `target/daemons`, where a server
  run from the checkout can [hand them out](../guide/server.md#downloading-the-daemon) from.
- `just install` runs `just build-release` and installs both applications into `~/.local/bin`.
- `just image` builds the [server image](../guide/server.md#the-image) and the
  [daemon image](../guide/daemon.md#running-it-in-a-container) and tags them `skyhook-server`
  and `skyhook-daemon` in the machine's image store, each with the workspace's version from
  `Cargo.toml`, such as `skyhook-server:0.8.0`, and with `latest`. It passes `--load`, so the
  images reach the image store whichever Buildx builder makes them; Podman, which always
  stores what it builds, accepts the option from 3.4. No recipe pushes an image anywhere.

The applications are linked dynamically against the image's C library, Debian 13's glibc, so they
use the name resolution of the machine they run on. That machine needs glibc 2.38 or newer and no
other library: the unwinder is linked into the applications, and their build fails if they would
need more than the C library. The server is linked statically with that C library inside, and its
build fails unless it is. The shims and the daemons are static musl builds for Linux and
`windows-gnu` builds for Windows.

The applications and the server image are built for the build machine's platform alone, and
the build stops if it is asked for them on another. The daemon image is built for `linux/amd64`
or `linux/arm64` on a machine of either, since every daemon is cross-compiled on the build
machine: `just image` builds the build machine's, and the other is built by naming its platform
and a tag of its own.

```sh
docker buildx build --load --platform linux/arm64 --target daemon --tag skyhook-daemon:arm64 .
```

Podman keeps the layers it builds for each platform apart, so with it a build for another
platform installs the toolchain and compiles the daemons again.

The first build compiles V8 from source, taking several CPU-hours. The image build keeps the
result until the `v8` version in `Cargo.lock`, the `Dockerfile`'s V8 steps or the pinned
toolchain changes, so a source change rebuilds only what is compiled from this repository. To
upgrade V8, bump `v8` in `crates/skyhook/Cargo.toml` and run `cargo update -p v8`; the build
stops with the clang version that V8 needs if the pinned toolchain's is older.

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

The image build runs the `compile-*` recipes. `just compile-shims-release` and
`just compile-daemons-release` cross-compile the shims and the daemons with Zig, and also run on
any machine that has what the `Dockerfile` installs for them. `just compile-release` builds the
applications and `just compile-server-release` the statically linked server, each for the
machine's own target, and each links the V8 that `RUSTY_V8_ARCHIVE` and
`RUSTY_V8_SRC_BINDING_PATH` name, which the image sets to the one it compiled. Where nothing sets
them, the `v8` crate downloads its prebuilt V8 as it does for a debug build, which is not the
build the image makes.

## Common tasks

Run these commands from the repository root:

| Command | Purpose |
| --- | --- |
| `just setup` | Install the Rust-side tooling and the shims', the daemons' and the browser's targets for debug work, and name the other tools that are missing. |
| `just build` | Debug builds of both applications; they read `target/shims` live at runtime. |
| `just build-shims` | Cross-compile debug shims for every Linux and Windows target into `target/shims`; requires Zig. |
| `just build-daemons` | Cross-compile debug daemons for every Linux and Windows target into `target/daemons`; requires Zig. |
| `just run [args]`, `just run-security [args]` | Run a debug application. |
| `just build-release` | Release builds of both applications in `bin/`, embedding release shims; runs the image build. |
| `just build-shims-release` | Size-optimised shims staged into `target/shims`; runs the image build. |
| `just build-daemons-release` | Release daemons staged into `target/daemons`; runs the image build. |
| `just install` | `build-release`, then install both applications into `~/.local/bin`. |
| `just image` | The server image and the daemon image for this machine's platform, in its image store; runs the image build. |
| `just compile-release`, `just compile-server-release`, `just compile-shims-release`, `just compile-daemons-release` | The image build's own steps; see [release builds](#release-builds). |
| `just test` | Nextest suite over the workspace and all targets. |
| `just lint` | Clippy over the workspace and all targets, and over the crates a browser links for its target, with warnings denied. |
| `just fmt` | Format Rust code. |
| `just docs` | Build the mdBook into `docs/book`. |
| `just docs-serve` | Serve and watch the book locally. |
| `just pages-build` | Build the Pages artifact and add `.nojekyll`. |
| `just pages-publish [remote] [branch]` | Publish the built book via a temporary worktree, never force-pushing; defaults to `origin` and `pages`. |

A plain `cargo build` builds the two applications; pass `-p skyhook-shim` to build the shim.
Shims are only ever built by the shim recipes; an application built without them reports
an explicit missing-shim error when asked to connect to a remote target.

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
when changing Rust documentation examples. For book changes, run `just docs` and check the
rendered pages and links. `AGENTS.md` also covers test policy, including stress runs for tests
that coordinate gated provider steps.

These checks compile and test for the build machine only. Windows code is compiled by
`just build-shims` and `just build-daemons` alone, so run them after changing anything under
`cfg(windows)`.

See [architecture](architecture.md#crate-layout) for the crates and
[documentation and publishing](documentation.md) for local preview and manual GitHub Pages
publishing.
