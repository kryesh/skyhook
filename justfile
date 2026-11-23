# Debug work uses the installed Rust toolchain, Zig, and just; `just setup` installs the cargo
# tools. Release builds run in the builder image the Dockerfile defines.
set shell := ["bash", "-euo", "pipefail", "-c"]
# Evaluate native_target only for recipes that use it, so the rest run without rustc.
set lazy

# List common development and documentation commands.
default:
    @just --list

# Targets of the binaries that run on other machines; each shim is staged as
# target/shims/<os>-<arch> and each daemon as target/daemons/<os>-<arch>.
worker_targets := "x86_64-unknown-linux-musl aarch64-unknown-linux-musl x86_64-pc-windows-gnu"
# The target a browser builds for, which `lint` checks the crates a browser links against.
browser_target := "wasm32-unknown-unknown"

# Statically linked release builds route C and C++ allocations through mimalloc as well as
# Rust's. The applications do not: with the override, a binary dynamically linked against glibc
# crashes in `free` at startup.
release_features := "--features mimalloc/override"
# This machine's own target, which `compile-release` and `compile-server-release` build for.
native_target := `rustc -vV | sed -n 's/^host: //p'`
# The command that builds the Dockerfile's stages for the release and image recipes. With Podman
# alone: `just image_build='podman build' install`.
image_build := "docker buildx build"
# The workspace's version, as its manifest states it, which `image` tags the images with.
version := `sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml`

# Install the Rust-side tooling and the worker and browser targets debug work needs, then name what is installed separately and missing.
setup:
    rustup component add clippy rustfmt
    rustup target add {{ worker_targets }}
    rustup target add {{ browser_target }}
    cargo install --locked cargo-zigbuild cargo-nextest mdbook
    missing=(); image=({{ image_build }}); \
    command -v "${CARGO_ZIGBUILD_ZIG_PATH:-zig}" >/dev/null || missing+=("Zig, for the debug shims and daemons"); \
    command -v python3 >/dev/null || missing+=("python3, for the test suite"); \
    command -v "$image" >/dev/null || missing+=("$image, for release builds"); \
    [ ${#missing[@]} -eq 0 ] || { printf 'not on PATH: %s\n' "${missing[@]}" >&2; exit 1; }

# Debug CLI; reads whatever is in target/shims live from disk.
[positional-arguments]
run *args:
    cargo run --locked -p skyhook-apps --bin skyhook -- "$@"

# Debug security companion; reads whatever is in target/shims live from disk.
[positional-arguments]
run-security *args:
    cargo run --locked -p skyhook-apps --bin skyhook-security -- "$@"

# Debug applications; read whatever is in target/shims live from disk.
build:
    cargo build --locked -p skyhook-apps

# Debug builds of every shim, staged into target/shims.
build-shims: (_workers "skyhook-shim" "shim" "shims" "dev" "debug")

# Debug builds of every daemon, staged into target/daemons.
build-daemons: (_workers "skyhook-daemon" "skyhook-daemon" "daemons" "dev" "debug")

# Release applications embedding release shims, compiled in the builder image and left in bin/.
build-release:
    {{ image_build }} --target release --output type=local,dest=bin .

# Release shims, compiled in the builder image and staged into target/shims.
build-shims-release:
    {{ image_build }} --target staged-shims --output type=local,dest=target/shims .

# Release daemons, compiled in the builder image and staged into target/daemons.
build-daemons-release:
    {{ image_build }} --target staged-daemons --output type=local,dest=target/daemons .

# Build the release applications in the builder image and install both into ~/.local/bin.
install: build-release
    install -Dm 755 bin/skyhook ~/.local/bin/skyhook
    install -Dm 755 bin/skyhook-security ~/.local/bin/skyhook-security

# The server image and the daemon image for this machine's platform, loaded into its image store and each tagged with the workspace's version and latest; nothing is pushed.
image:
    {{ image_build }} --load --target server --tag skyhook-server:{{ version }} --tag skyhook-server:latest .
    {{ image_build }} --load --target daemon --tag skyhook-daemon:{{ version }} --tag skyhook-daemon:latest .

# Rust's standard library names the shared unwinder, `libgcc_s`, on a glibc target. A linker
# script of that name ahead in the search path gives the linker the static one in its place.

# Image build step: release applications for this machine's target by its own toolchain, embedding target/shims and linking the V8 its environment names, the unwinder inside; fails unless they need the C library alone.
compile-release:
    mkdir -p target/shims target/unwinder
    echo 'INPUT(-lgcc_eh -lgcc)' > target/unwinder/libgcc_s.so
    RUSTFLAGS='-L native={{ justfile_directory() }}/target/unwinder' \
        cargo build --locked --release -p skyhook-apps --target {{ native_target }}
    ! readelf -d target/{{ native_target }}/release/skyhook target/{{ native_target }}/release/skyhook-security \
        | grep NEEDED | grep -v -e 'libc\.so' -e 'libm\.so' -e 'ld-linux'

# Image build step: the release server for this machine's target by its own clang and lld, the C library inside, linking the V8 its environment names; fails unless it is statically linked.
compile-server-release:
    CC=clang CXX=clang++ AR=llvm-ar \
    RUSTFLAGS='-C target-feature=+crt-static -C linker=clang -C link-arg=-fuse-ld=lld' \
        cargo build --locked --release -p skyhook-server --target {{ native_target }} {{ release_features }}
    ldd target/{{ native_target }}/release/skyhook-server | grep 'statically linked'

# Image build step: size-optimised shims for every worker target by this machine's Zig, staged into target/shims.
compile-shims-release: (_workers "skyhook-shim" "shim" "shims" "shim-release" "shim-release" release_features)

# Image build step: release daemons for every worker target by this machine's Zig, staged into target/daemons.
compile-daemons-release: (_workers "skyhook-daemon" "skyhook-daemon" "daemons" "release" "release" release_features)

# Run the test suite with nextest.
test:
    cargo nextest run --locked --workspace --all-targets

# Lint all targets, and the crates a browser builds for its target.
lint:
    cargo clippy --locked --workspace --all-targets -- -D warnings
    cargo clippy --locked -p skyhook-base -p skyhook-media -p skyhook-worker -p skyhook-config -p skyhook-tools -p skyhook-display --target {{ browser_target }} -- -D warnings

# Format all Rust code.
fmt:
    cargo fmt --all

# Build docs/src into docs/book using the currently installed mdbook.
docs:
    mdbook build docs

# Serve the book locally; mdBook watches for source changes.
docs-serve:
    mdbook serve docs

# Prepare the static GitHub Pages artifact (no Jekyll processing).
pages-build: docs
    touch docs/book/.nojekyll

# Build, then publish committed sources via a temporary worktree; never force-push.
pages-publish remote='origin' branch='pages':
    bash scripts/pages-publish.sh {{ quote(remote) }} {{ quote(branch) }}

# Build `package`'s `binary` with `profile`, whose output directory is `dir`, for every target in worker_targets, staged into target/`staged`.
_workers package binary staged profile dir features="":
    for triple in {{ worker_targets }}; do \
        os="${triple#*-*-}"; os="${os%%-*}"; \
        exe=""; [ "$os" = windows ] && exe=.exe; \
        cargo zigbuild --locked --profile {{ profile }} -p {{ package }} --target "$triple" {{ features }}; \
        install -CDm 755 "target/$triple/{{ dir }}/{{ binary }}$exe" "target/{{ staged }}/$os-${triple%%-*}"; \
    done
