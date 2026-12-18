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
# The Trunk that builds the web client, which `setup` and the builder image install.
trunk_version := "0.22.2"

# Statically linked release builds route C and C++ allocations through mimalloc as well as
# Rust's. The applications do not: with the override, a binary dynamically linked against glibc
# crashes in `free` at startup.
release_features := "--features mimalloc/override"
# This machine's own target, which `compile-cli-release` and `compile-server-release` build for.
native_target := `rustc -vV | sed -n 's/^host: //p'`
# The command that builds the Dockerfile's stages for the release and image recipes. With Podman
# alone: `just image_build='podman build' install`.
image_build := "docker buildx build"
# The debug server run-daemon and run-tether connect to, as the shell expands it.
dev_host := if env("SKYHOOK_HTTP_IP", "") =~ ":" { '[$SKYHOOK_HTTP_IP]' } else { '${SKYHOOK_HTTP_IP:-127.0.0.1}' }
dev_http := 'http://' + dev_host + ':${SKYHOOK_HTTP_PORT:-8080}'
dev_server := '${SKYHOOK_SERVER:-${SKYHOOK_PUBLIC_URL:-' + dev_http + '}}'
just := quote(just_executable()) + " --justfile " + quote(justfile())
# The path the public documentation site is published at, which `docs` builds it for: GitHub
# Pages serves the repository's site under its name.
docs_path := "/skyhook/"
# The workspace's version, as its manifest states it, which `image` tags the images with.
version := `sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml`

# Install the Rust-side tooling and the worker and browser targets debug work needs, then name what is installed separately and missing.
setup:
    rustup component add clippy rustfmt
    rustup target add {{ worker_targets }}
    rustup target add {{ browser_target }}
    cargo install --locked cargo-zigbuild cargo-nextest "trunk@{{ trunk_version }}"
    missing=(); image=({{ image_build }}); \
    command -v "${CARGO_ZIGBUILD_ZIG_PATH:-zig}" >/dev/null || missing+=("Zig, for the debug shims and daemons"); \
    command -v curl >/dev/null || missing+=("curl, for debug enrolment"); \
    command -v npm >/dev/null || missing+=("npm, for the web client's editor"); \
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

# Debug server on http://127.0.0.1:8080 by default, admin/admin, building only missing web and worker artifacts.
[positional-arguments]
run-server *args:
    [ -f target/web/index.html ] || {{ just }} build-web
    [ -n "${SKYHOOK_SHIMS_DIR:-}" ] || {{ just }} _debug-shims missing
    [ -n "${SKYHOOK_DAEMONS_DIR:-}" ] || {{ just }} _debug-daemons missing
    source scripts/dev.sh; \
    staged="$PWD/target"; \
    admin='$argon2id$v=19$m=65536,t=3,p=1$xM3QJdKMjszjQPkZgg4DUQ$Wd5+g2xw8dbEmMgLGatD0C/6cs6FQZasKqGZtPJ7Gw8'; \
    export SKYHOOK_DATA_DIR="${SKYHOOK_DATA_DIR:-$dev/server}"; \
    dev_dir "$SKYHOOK_DATA_DIR" server; \
    export SKYHOOK_SHIMS_DIR="${SKYHOOK_SHIMS_DIR:-$staged/shims}"; \
    export SKYHOOK_DAEMONS_DIR="${SKYHOOK_DAEMONS_DIR:-$staged/daemons}"; \
    [ "${SKYHOOK_SIGN_IN:-}" = oidc ] || export SKYHOOK_ADMIN_NAME="${SKYHOOK_ADMIN_NAME:-admin}" SKYHOOK_ADMIN_PASSWORD="${SKYHOOK_ADMIN_PASSWORD:-$admin}"; \
    cargo run --locked -p skyhook-server -- "$@"

# Debug daemon, enrolled with the debug server as its first admin's own machine until it has a key.
run-daemon:
    source scripts/dev.sh; dev_daemon; \
    dev_dir "$SKYHOOK_STATE_DIR" daemon; \
    dev_dir "$XDG_RUNTIME_DIR" runtime; \
    export SKYHOOK_AUTO_UPDATE="${SKYHOOK_AUTO_UPDATE:-false}"; \
    export SKYHOOK_SERVER="{{ dev_server }}"; \
    export SKYHOOK_CONFIG="${SKYHOOK_CONFIG:-$dev/daemon/config.yaml}"; \
    dev_config "$SKYHOOK_CONFIG" daemon 'targets: {}'; \
    if [ -z "${SKYHOOK_ENROLMENT_TOKEN:-}" ] && [ ! -e "$SKYHOOK_STATE_DIR/daemon.key" ]; then \
        token="$({{ just }} _enrolment-token "$SKYHOOK_SERVER")"; \
        export SKYHOOK_ENROLMENT_TOKEN="$token"; \
    fi; \
    cargo run --locked -p skyhook-daemon

# Debug CLI tethered to the debug server, printing the first admin's enrolment token to paste at registration.
[positional-arguments]
run-tether *args:
    source scripts/dev.sh; \
    config="${SKYHOOK_CONFIG:-$dev/tether/config.yaml}"; server="{{ dev_server }}"; \
    dev_config "$config" tether "server: $server"; \
    if [ ! -e "$(dirname "$config")/credentials/client.key" ]; then \
        if [ -z "${SKYHOOK_ENROLMENT_TOKEN:-}" ]; then \
            token="$({{ just }} _enrolment-token "$server")"; \
            printf 'Paste this enrolment token at the prompt: %s\n' "$token"; \
        fi; \
        cargo run --locked -p skyhook-apps --bin skyhook -- register --config "$config"; \
    fi; \
    cargo run --locked -p skyhook-apps --bin skyhook -- "$@" --config "$config"

# Debug CLI attached through run-daemon's own file, never another daemon's or the user's configuration.
[positional-arguments]
run-attach *args:
    source scripts/dev.sh; dev_daemon; \
    key="$(realpath -ms -- "$SKYHOOK_STATE_DIR/daemon.key")"; \
    file="$(grep -l -F -- "\"$key\"" "$XDG_RUNTIME_DIR"/skyhook/daemons/* 2>/dev/null | head -n 1)" || true; \
    [ -n "$file" ] || { echo "run-attach: the daemon run-daemon runs is not running: no file in $XDG_RUNTIME_DIR/skyhook/daemons names $key" >&2; exit 1; }; \
    cargo run --locked -p skyhook-apps --bin skyhook -- "$@" --attach "$file"

# Debug builds of everything: the applications, the server, the shims, the daemons and the web client.
build: build-cli build-server build-shims build-daemons build-web

# Debug applications; read whatever is in target/shims live from disk.
build-cli:
    cargo build --locked -p skyhook-apps

# Debug server; reads whatever is in target/web as it starts.
build-server:
    cargo build --locked -p skyhook-server

# Debug builds of every shim, staged into target/shims.
build-shims: (_debug-shims "refresh")

_debug-shims mode: (_workers "skyhook-shim" "shim" "shims" "dev" "debug" "" mode)

# Debug builds of every daemon, staged into target/daemons.
build-daemons: (_debug-daemons "refresh")

_debug-daemons mode: (_workers "skyhook-daemon" "skyhook-daemon" "daemons" "dev" "debug" "" mode)

# Debug build of the web client by this machine's Trunk and npm, staged into target/web, which a debug server reads as it starts.
build-web:
    npm ci --prefix crates/web/editor --no-audit --no-fund
    cd crates/web && trunk build

# Release builds of everything, compiled in the builder image: the applications and the server left in bin/, and the shims, the daemons and the web client staged under target/.
build-release: build-cli-release build-server-release build-shims-release build-daemons-release build-web-release

# Release applications embedding release shims, compiled in the builder image and left in bin/.
build-cli-release:
    {{ image_build }} --target cli-release --output type=local,dest=bin .

# Release server embedding the release web client, compiled in the builder image and left in bin/.
build-server-release:
    {{ image_build }} --target server-release --output type=local,dest=bin .

# Release shims, compiled in the builder image and staged into target/shims.
build-shims-release:
    {{ image_build }} --target staged-shims --output type=local,dest=target/shims .

# Release daemons, compiled in the builder image and staged into target/daemons.
build-daemons-release:
    {{ image_build }} --target staged-daemons --output type=local,dest=target/daemons .

# Release web client, compiled in the builder image and staged into target/web, which a release server embeds.
build-web-release:
    {{ image_build }} --target staged-web --output type=local,dest=target/web .

# Build the release applications in the builder image and install both into ~/.local/bin.
install: build-cli-release
    install -Dm 755 bin/skyhook ~/.local/bin/skyhook
    install -Dm 755 bin/skyhook-security ~/.local/bin/skyhook-security

# The server image and the daemon image for this machine's platform, loaded into its image store and each tagged with the workspace's version and latest; nothing is pushed.
image:
    {{ image_build }} --load --target server --tag skyhook-server:{{ version }} --tag skyhook-server:latest .
    {{ image_build }} --load --target daemon --tag skyhook-daemon:{{ version }} --tag skyhook-daemon:latest .

# Rust's standard library names the shared unwinder, `libgcc_s`, on a glibc target. A linker
# script of that name ahead in the search path gives the linker the static one in its place.

# Image build step: release applications for this machine's target by its own toolchain, embedding target/shims and linking the V8 its environment names, the unwinder inside; fails unless they need the C library alone.
compile-cli-release:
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

# Image build step: the release web client by this machine's Trunk, wasm-bindgen, wasm-opt and npm, downloading nothing but the editor's packages its lockfile pins, staged into target/web with a brotli copy of each file a browser takes compressed.
compile-web-release:
    npm ci --prefix crates/web/editor --no-audit --no-fund
    cd crates/web && TRUNK_TOOLS_WASM_OPT="version_$(wasm-opt --version | sed -n 's/^wasm-opt version \([0-9]*\).*/\1/p')" \
        trunk build --release --offline
    find target/web -type f \( -name '*.js' -o -name '*.css' -o -name '*.wasm' -o -name '*.svg' -o -name '*.txt' \) \
        -exec brotli --best --force {} +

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
    cargo clippy --locked -p skyhook-base -p skyhook-media -p skyhook-config -p skyhook-tools -p skyhook-root -p skyhook-display -p skyhook-web --target {{ browser_target }} -- -D warnings

# Format all Rust code.
fmt:
    cargo fmt --all

# Build the public documentation site, the web crate's documentation binary and its highlighter, by this machine's Trunk, with the wasm-bindgen and wasm-opt it pins, and npm, into target/docs-site, for a host that publishes it at `path` and serves its 404.html for any other path under it.
docs path=docs_path:
    npm ci --prefix crates/web/editor --no-audit --no-fund
    cd crates/web && trunk build --release --config Trunk.docs.toml --public-url {{ quote(path) }}
    rm -f target/docs-site/.trunk-lock

# Build the documentation site for the root of http://127.0.0.1:8000 and serve it there by a plain static file server, which opens a page's path only by a link from the front page.
docs-serve: (docs "/")
    python3 -m http.server 8000 --bind 127.0.0.1 --directory target/docs-site

# Prepare the static GitHub Pages artifact (no Jekyll processing).
pages-build: docs
    touch target/docs-site/.nojekyll

# Build the site from the committed sources in a worktree of its own, then publish it; never force-push.
pages-publish remote='origin' branch='pages':
    bash scripts/pages-publish.sh {{ quote(remote) }} {{ quote(branch) }}

# Build `package`'s `binary` with `profile`, whose output directory is `dir`, for every target in worker_targets, staged into target/`staged`.
_workers package binary staged profile dir features="" mode="refresh":
    for triple in {{ worker_targets }}; do \
        os="${triple#*-*-}"; os="${os%%-*}"; \
        file="target/{{ staged }}/$os-${triple%%-*}"; \
        if [[ {{ quote(mode) }} == missing && -f $file ]]; then continue; fi; \
        exe=""; [ "$os" = windows ] && exe=.exe; \
        cargo zigbuild --locked --profile {{ profile }} -p {{ package }} --target "$triple" {{ features }}; \
        install -CDm 755 "target/$triple/{{ dir }}/{{ binary }}$exe" "$file"; \
    done

# The enrolment token of the first admin of the debug server at `server`, read by signing in as it; where the server does not answer, curl's error says so.
_enrolment-token server:
    token() { sed -n 's/^{"token":"\([^"]*\)".*/\1/p' | grep .; }; \
    signed_in="$(curl -fsS {{ quote(server) }}/api/v1/sign-in -H 'Content-Type: application/json' -d '{"name":"admin","password":"admin"}' | token)"; \
    curl -fsS {{ quote(server) }}/api/v1/account/enrolment-token -H "Authorization: Bearer $signed_in" | token
