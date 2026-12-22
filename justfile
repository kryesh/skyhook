# Debug work uses the installed Rust toolchain, Zig and just; `just setup` installs the cargo
# tools. Release builds run in the builder image the Dockerfile defines.
set shell := ["bash", "-euo", "pipefail", "-c"]
# Evaluate native_target only for recipes that use it, so the rest run without rustc.
set lazy

[private]
default:
    @{{ just }} --list --unsorted

# Targets of the binaries that run on other machines; each shim is staged as
# target/shims/<os>-<arch> and each daemon as target/daemons/<os>-<arch>.
linux_targets := "x86_64-unknown-linux-musl aarch64-unknown-linux-musl"
windows_shim := "x86_64-pc-windows-gnu"
# V8 publishes Windows archives for MSVC, not MinGW. Only the daemon links V8.
windows_daemon := "x86_64-pc-windows-msvc"
zigbuild_version := "0.25.1"
xwin_version := "0.10.0"
# xwin uses the channel digest as a cache key, not to check the downloaded .vsman bytes.
vs_manifest_sha256 := "bd78f6c7cb9edc1e9247ef071a42c47fb0a5fe5c5636a118744c8388d801dae1"
windows_sdk := "target/windows-sdk-" + xwin_version + "-" + sha256(read(".config/xwin.json") + vs_manifest_sha256)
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
# The debug server the daemon and tethered clients connect to, as the shell expands it.
dev_host := if env("SKYHOOK_HTTP_IP", "") =~ ":" { '[$SKYHOOK_HTTP_IP]' } else { '${SKYHOOK_HTTP_IP:-127.0.0.1}' }
dev_http := 'http://' + dev_host + ':${SKYHOOK_HTTP_PORT:-8080}'
dev_server := '${SKYHOOK_SERVER:-${SKYHOOK_PUBLIC_URL:-' + dev_http + '}}'
just := quote(just_executable()) + " --justfile " + quote(justfile())
# The path the public documentation site is published at, which `docs` builds it for: GitHub
# Pages serves the repository's site under its name.
docs_path := "/skyhook/"
# The workspace's version, as its manifest states it, which `image` tags the images with.
version := `sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml`

# Install Rust tools and targets; report missing prerequisites.
[group('Setup')]
setup:
    rustup component add clippy rustfmt
    rustup target add {{ linux_targets }} {{ windows_shim }} {{ windows_daemon }} {{ browser_target }}
    cargo install --locked "cargo-zigbuild@{{ zigbuild_version }}" "xwin@{{ xwin_version }}" \
        cargo-nextest@0.9.154 "trunk@{{ trunk_version }}"
    missing=(); image=({{ image_build }}); \
    command -v "${CARGO_ZIGBUILD_ZIG_PATH:-zig}" >/dev/null || missing+=("Zig, for debug shims and daemons"); \
    command -v curl >/dev/null || missing+=("curl, for debug enrolment"); \
    command -v npm >/dev/null || missing+=("npm, for the web client's editor"); \
    command -v python3 >/dev/null || missing+=("python3, for the test suite"); \
    command -v "$image" >/dev/null || missing+=("$image, for release builds"); \
    [ ${#missing[@]} -eq 0 ] || { printf 'not on PATH: %s\n' "${missing[@]}" >&2; exit 1; }

# Accept Microsoft's license and cache the Windows SDK and MSVC runtime for the daemon.
[group('Setup')]
windows-sdk:
    if [[ ! -d {{ windows_sdk }} ]]; then \
        mkdir -p target; \
        tmp=$(mktemp -d "$PWD/target/xwin.XXXXXXXX"); \
        trap 'rm -rf "$tmp"' EXIT; \
        xwin=(xwin --accept-license --manifest .config/xwin.json --cache-dir "$tmp"); \
        "${xwin[@]}" list >/dev/null; \
        printf '%s  %s\n' {{ vs_manifest_sha256 }} "$tmp"/dl/*.vsman | sha256sum --check; \
        "${xwin[@]}" splat --output "$tmp/sdk"; \
        mv -T "$tmp/sdk" {{ windows_sdk }}; \
    fi

# Run the CLI with your configuration.
[group('Run')]
[positional-arguments]
run *args:
    cargo run --locked -p skyhook-apps --bin skyhook -- "$@"

# Run the security companion with your configuration.
[group('Run')]
[positional-arguments]
run-security *args:
    cargo run --locked -p skyhook-apps --bin skyhook-security -- "$@"

# Start the debug server (127.0.0.1:8080, admin/admin).
[group('Run')]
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

# Connect a debug daemon to the server, enrolling on first use.
[group('Run')]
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

# Tether the CLI to the debug server.
[group('Run')]
[positional-arguments]
run-tether *args:
    @{{ just }} _run-tether skyhook "$@"

# Tether the security companion to the debug server.
[group('Run')]
[positional-arguments]
run-security-tether *args:
    @{{ just }} _run-tether skyhook-security "$@"

# Attach the CLI through the debug daemon.
[group('Run')]
[positional-arguments]
run-attach *args:
    @{{ just }} _run-attach skyhook "$@"

# Attach the security companion through the debug daemon.
[group('Run')]
[positional-arguments]
run-security-attach *args:
    @{{ just }} _run-attach skyhook-security "$@"

[positional-arguments]
_run-tether binary *args:
    source scripts/dev.sh; \
    app=(cargo run --locked -p skyhook-apps --bin "$1" --); shift; \
    config="${SKYHOOK_CONFIG:-$dev/tether/config.yaml}"; server="{{ dev_server }}"; \
    dev_config "$config" tether "server: $server"; \
    if [ ! -e "$(dirname "$config")/credentials/client.key" ]; then \
        if [ -z "${SKYHOOK_ENROLMENT_TOKEN:-}" ]; then \
            token="$({{ just }} _enrolment-token "$server")"; \
            printf 'Paste this enrolment token at the prompt: %s\n' "$token"; \
        fi; \
        "${app[@]}" register --config "$config"; \
    fi; \
    "${app[@]}" "$@" --config "$config"

[positional-arguments]
_run-attach binary *args:
    source scripts/dev.sh; dev_daemon; \
    key="$(realpath -ms -- "$SKYHOOK_STATE_DIR/daemon.key")"; \
    file="$(grep -l -F -- "\"$key\"" "$XDG_RUNTIME_DIR"/skyhook/daemons/* 2>/dev/null | head -n 1)" || true; \
    [ -n "$file" ] || { echo "run-daemon is not running: no file in $XDG_RUNTIME_DIR/skyhook/daemons names $key" >&2; exit 1; }; \
    cargo run --locked -p skyhook-apps --bin "$1" -- "${@:2}" --attach "$file"

# Format the Rust workspace.
[group('Checks')]
fmt:
    cargo fmt --all

# Run Clippy on the workspace and browser targets.
[group('Checks')]
lint:
    cargo clippy --locked --workspace --all-targets -- -D warnings
    cargo clippy --locked -p skyhook-base -p skyhook-markdown -p skyhook-media -p skyhook-config -p skyhook-tools -p skyhook-display -p skyhook-web --target {{ browser_target }} -- -D warnings

# Run the workspace test suite with nextest.
[group('Checks')]
test:
    cargo nextest run --locked --workspace --all-targets

# Build all debug binaries and the web client.
[group('Debug builds')]
build: build-cli build-server build-shims build-daemons build-web

# Build both applications with live shims from target/shims.
[group('Debug builds')]
build-cli:
    cargo build --locked -p skyhook-apps

# Build the server with live assets from target/web.
[group('Debug builds')]
build-server:
    cargo build --locked -p skyhook-server

# Cross-compile debug shims into target/shims.
[group('Debug builds')]
build-shims: (_debug-shims "refresh")

_debug-shims mode: (_workers "skyhook-shim" "shim" "shims" "dev" "debug" "" mode)

# Cross-compile debug daemons into target/daemons.
[group('Debug builds')]
build-daemons: (_debug-daemons "refresh")

_debug-daemons mode: (_workers "skyhook-daemon" "skyhook-daemon" "daemons" "dev" "debug" "" mode)

# Build the web client in target/web (refresh to see changes).
[group('Debug builds')]
build-web:
    npm ci --prefix crates/web/editor --no-audit --no-fund
    cd crates/web && trunk build

# Build all release binaries and the web client in containers.
[group('Release builds')]
build-release: build-cli-release build-server-release build-shims-release build-daemons-release build-web-release

# Build both applications with embedded shims in bin/.
[group('Release builds')]
build-cli-release:
    {{ image_build }} --target cli-release --output type=local,dest=bin .

# Build the server with an embedded web client in bin/.
[group('Release builds')]
build-server-release:
    {{ image_build }} --target server-release --output type=local,dest=bin .

# Stage release shims in target/shims.
[group('Release builds')]
build-shims-release:
    {{ image_build }} --target staged-shims --output type=local,dest=target/shims .

# Stage release daemons in target/daemons.
[group('Release builds')]
build-daemons-release:
    {{ image_build }} --target staged-daemons --output type=local,dest=target/daemons .

# Stage the release web client in target/web.
[group('Release builds')]
build-web-release:
    {{ image_build }} --target staged-web --output type=local,dest=target/web .

# Install both release applications in ~/.local/bin.
[group('Release builds')]
install: build-cli-release
    install -Dm 755 bin/skyhook ~/.local/bin/skyhook
    install -Dm 755 bin/skyhook-security ~/.local/bin/skyhook-security

# Build and load local server and daemon images.
[group('Release builds')]
image:
    {{ image_build }} --load --target server --tag skyhook-server:{{ version }} --tag skyhook-server:latest .
    {{ image_build }} --load --target daemon --tag skyhook-daemon:{{ version }} --tag skyhook-daemon:latest .

# Rust's standard library names the shared unwinder, `libgcc_s`, on a glibc target. A linker
# script of that name ahead in the search path gives the linker the static one in its place.

# Compile both applications and check their shared libraries.
[group('Image build steps')]
compile-cli-release:
    mkdir -p target/shims target/unwinder
    echo 'INPUT(-lgcc_eh -lgcc)' > target/unwinder/libgcc_s.so
    RUSTFLAGS='-L native={{ justfile_directory() }}/target/unwinder' \
        cargo build --locked --release -p skyhook-apps --target {{ native_target }}
    ! readelf -d target/{{ native_target }}/release/skyhook target/{{ native_target }}/release/skyhook-security \
        | grep NEEDED | grep -v -e 'libc\.so' -e 'libm\.so' -e 'ld-linux'

# Compile the server and verify static linking.
[group('Image build steps')]
compile-server-release:
    CC=clang CXX=clang++ AR=llvm-ar \
    RUSTFLAGS='-C target-feature=+crt-static -C linker=clang -C link-arg=-fuse-ld=lld' \
        cargo build --locked --release -p skyhook-server --target {{ native_target }} {{ release_features }}
    ldd target/{{ native_target }}/release/skyhook-server | grep 'statically linked'

# Cross-compile size-optimised shims with Zig.
[group('Image build steps')]
compile-shims-release: (_workers "skyhook-shim" "shim" "shims" "shim-release" "shim-release" release_features)

# Cross-compile release daemons with Zig.
[group('Image build steps')]
compile-daemons-release: (_workers "skyhook-daemon" "skyhook-daemon" "daemons" "release" "release" release_features)

# Build the release web client and Brotli-compress its assets.
[group('Image build steps')]
compile-web-release:
    npm ci --prefix crates/web/editor --no-audit --no-fund
    cd crates/web && TRUNK_TOOLS_WASM_OPT="version_$(wasm-opt --version | sed -n 's/^wasm-opt version \([0-9]*\).*/\1/p')" \
        trunk build --release --offline
    find target/web -type f \( -name '*.js' -o -name '*.css' -o -name '*.wasm' -o -name '*.svg' -o -name '*.txt' \) \
        -exec brotli --best --force {} +

# Build the docs in target/docs-site for the given URL path.
[group('Documentation')]
docs path=docs_path:
    npm ci --prefix crates/web/editor --no-audit --no-fund
    cd crates/web && trunk build --release --config Trunk.docs.toml --public-url {{ quote(path) }}
    rm -f target/docs-site/.trunk-lock

# Build and serve the docs at http://127.0.0.1:8000.
[group('Documentation')]
docs-serve: (docs "/")
    python3 -m http.server 8000 --bind 127.0.0.1 --directory target/docs-site

# Prepare the static GitHub Pages site.
[group('Documentation')]
pages-build: docs
    touch target/docs-site/.nojekyll

# Build and publish the docs from committed sources.
[group('Documentation')]
pages-publish remote='origin' branch='pages':
    bash scripts/pages-publish.sh {{ quote(remote) }} {{ quote(branch) }}

# Stage each platform's binary as target/<staged>/<os>-<arch>. For MSVC, Zig compiles and
# archives the C dependencies, but rustc passes link.exe arguments that zig cc can't take.
# Rust's LLD understands them; LIB preserves spaces in SDK paths. Append to the Rust flags
# Cargo actually uses, in precedence order. LNK4099 reports debug symbols xwin omits for the CRT.
_workers package binary staged profile dir features="" mode="refresh":
    for triple in {{ linux_targets }} {{ if package == "skyhook-daemon" { windows_daemon } else { windows_shim } }}; do \
        os="${triple#*-*-}"; os="${os%%-*}"; \
        arch="${triple%%-*}"; file="target/{{ staged }}/$os-$arch"; \
        if [[ {{ quote(mode) }} == missing && -f $file ]]; then continue; fi; \
        exe=""; [ "$os" = windows ] && exe=.exe; \
        if [[ {{ package }} == skyhook-daemon && {{ profile }} == release ]]; then \
            case "$triple" in \
                x86_64-unknown-linux-musl) export RUSTY_V8_ARCHIVE_SHA256=80d8a1159d7e95d917fc43207cf15e1887f1d383e53310092d95bd7c7b3d04c2 ;; \
                aarch64-unknown-linux-musl) export RUSTY_V8_ARCHIVE_SHA256=7ce87b62fb255d922c232852517847ee990b8f7d232299f54b45c854306e4edf ;; \
                {{ windows_daemon }}) export RUSTY_V8_ARCHIVE_SHA256=6eda664328789d105601de0388a136ab603c291a1ae2b77e6be99faae0b71745 ;; \
            esac; \
        fi; \
        if [[ $triple == *-msvc ]]; then \
            {{ just }} windows-sdk; \
            root="$PWD/{{ windows_sdk }}"; \
            export CC_SHELL_ESCAPED_FLAGS=1; \
            export CFLAGS_x86_64_pc_windows_msvc="-fms-runtime-lib=static -isystem ${root@Q}/crt/include \
                -isystem ${root@Q}/sdk/include/ucrt -isystem ${root@Q}/sdk/include/um -isystem ${root@Q}/sdk/include/shared"; \
            export LIB="$root/crt/lib/$arch;$root/sdk/lib/ucrt/$arch;$root/sdk/lib/um/$arch"; \
            export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=rust-lld; \
            flags="-Ctarget-feature=+crt-static -Clink-arg=/ignore:4099"; \
            if [[ -v CARGO_ENCODED_RUSTFLAGS ]]; then \
                CARGO_ENCODED_RUSTFLAGS+="${CARGO_ENCODED_RUSTFLAGS:+$'\x1f'}${flags// /$'\x1f'}"; \
            elif [[ -v RUSTFLAGS ]]; then \
                RUSTFLAGS+=" $flags"; \
            else \
                export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS+=" $flags"; \
            fi; \
        fi; \
        cargo zigbuild --locked --profile {{ profile }} -p {{ package }} --target "$triple" {{ features }}; \
        install -CDm 755 "target/$triple/{{ dir }}/{{ binary }}$exe" "$file"; \
    done

# The enrolment token of the first admin of the debug server at `server`, read by signing in as it; where the server does not answer, curl's error says so.
_enrolment-token server:
    token() { sed -n 's/^{"token":"\([^"]*\)".*/\1/p' | grep .; }; \
    signed_in="$(curl -fsS {{ quote(server) }}/api/v1/sign-in -H 'Content-Type: application/json' -d '{"name":"admin","password":"admin"}' | token)"; \
    curl -fsS {{ quote(server) }}/api/v1/account/enrolment-token -H "Authorization: Bearer $signed_in" | token
