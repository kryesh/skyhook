# builder: the toolchain every later stage builds with, on the build machine's own platform
# ============================================
FROM --platform=$BUILDPLATFORM public.ecr.aws/docker/library/debian:trixie-slim AS builder

# The stable Rust the workspace requires; clang, lld and LLVM follow its LLVM major.
ARG RUST_TOOLCHAIN=1.100.1
# The gn revision V8's DEPS names; Debian's own is too old for V8's build files.
ARG GN_REVISION=938087829fcbcc8fd87835ee301dd522c7637685
# Debian's own just predates the justfile's settings.
ARG JUST_VERSION=1.60.0

ENV CARGO_HOME=/usr/local/cargo
ENV RUSTUP_HOME=/usr/local/rustup
ENV PATH=/usr/local/cargo/bin:/usr/local/llvm/bin:$PATH
WORKDIR /repo

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates curl git nasm ninja-build python3 rustup xz-utils \
    && rustup toolchain install "$RUST_TOOLCHAIN" --profile minimal --component rustfmt \
    && rustup default "$RUST_TOOLCHAIN" \
    && llvm=$(rustc -vV | sed -n 's/^LLVM version: \([0-9]*\).*/\1/p') \
    && curl -fsS https://apt.llvm.org/llvm-snapshot.gpg.key > /usr/share/keyrings/llvm.asc \
    && echo "deb [signed-by=/usr/share/keyrings/llvm.asc] https://apt.llvm.org/trixie/ llvm-toolchain-trixie-$llvm main" \
        > /etc/apt/sources.list.d/llvm.list \
    && apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        "clang-$llvm" "lld-$llvm" "llvm-$llvm" "libclang-$llvm-dev" "libclang-rt-$llvm-dev" \
    && rm -rf /var/lib/apt/lists/* \
    && ln -s "/usr/lib/llvm-$llvm" /usr/local/llvm \
    && ln -s /usr/local/llvm/bin/clang /usr/local/bin/cc \
    && ln -s /usr/local/llvm/bin/clang++ /usr/local/bin/c++

RUN git clone https://gn.googlesource.com/gn /tmp/gn \
    && git -C /tmp/gn checkout --quiet "$GN_REVISION" \
    && python3 /tmp/gn/build/gen.py \
    && ninja -C /tmp/gn/out gn \
    && install -m 755 /tmp/gn/out/gn /usr/local/bin/gn \
    && rm -rf /tmp/gn

RUN cargo install --locked "just@$JUST_VERSION"

# v8: V8 compiled from source with the builder's clang, gn, ninja and Rust, again only for
# another `v8` version in Cargo.lock, another of these steps or another builder
# ============================================
FROM builder AS v8-version
COPY Cargo.lock ./
RUN sed -n '/^name = "v8"$/{n;s/^version = "\(.*\)"$/\1/p}' Cargo.lock > v8-version

FROM builder AS v8
WORKDIR /v8
COPY --from=v8-version /repo/v8-version version

# The checkout pins an older Rust, and GN's own Rust needs the builder's: without the pin, cargo
# runs the builder's toolchain there.
RUN git clone --depth 1 --branch "v$(cat version)" --recurse-submodules --shallow-submodules \
        https://github.com/denoland/rusty_v8 src \
    && rm src/rust-toolchain.toml

# GN runs bindgen itself: it is built from crates.io source at the checkout's version, with the
# rustfmt and the libclang it looks for beside it.
RUN cargo install --locked --quiet bindgen-cli --root bindgen \
        --version "$(sed -n '/^name = "bindgen"$/{n;s/^version = "\(.*\)"$/\1/p}' src/Cargo.lock)" \
    && mkdir bindgen/lib \
    && ln -s "$(rustc --print sysroot)/bin/rustfmt" bindgen/bin/rustfmt \
    && ln -s /usr/local/llvm/lib/libclang.so bindgen/lib/libclang.so \
    && cargo fetch --locked --manifest-path src/Cargo.toml

# A Chromium-style clang_base_path over the system clang: GN expects compiler-rt's builtins
# under an unknown-vendor triple.
RUN resources=clang/lib/clang/$(clang -dumpversion | cut -d. -f1) \
    && runtime=$resources/lib/$(uname -m)-unknown-linux-gnu \
    && mkdir -p "$runtime" \
    && ln -s /usr/local/llvm/bin clang/bin \
    && ln -s "$(clang -print-resource-dir)/include" "$resources/include" \
    && ln -s "$(clang --rtlib=compiler-rt -print-libgcc-file-name)" "$runtime/libclang_rt.builtins.a"

# rusty_v8 checks for both toolchains before it reads GN's options. Mark their downloads
# as satisfied: GN uses the builder's Rust but lists the vendored rustc as an input, and
# Torque generates the layouts without metagen's libclang. On arm64 the script also looks
# for both cross-compilation sysroots, even for a native build.
RUN cd src \
    && mkdir -p third_party/rust-toolchain/bin third_party/llvm-libclang \
        build/linux/debian_sid_amd64-sysroot build/linux/debian_sid_arm64-sysroot \
    && ln -s "$(rustc --print sysroot)/bin/rustc" third_party/rust-toolchain/bin/rustc \
    && python3 -I -B - <<'PY'
import platform, sys
from pathlib import Path
sys.path.insert(0, "tools")
from v8_deps import deps

machine = platform.machine()
cpu = {"x86_64": "x64", "aarch64": "arm64"}.get(machine, machine)
for path in ("third_party/rust-toolchain", "third_party/llvm-libclang"):
    dep = deps[path]
    obj = next(o for o in dep["objects"] if eval(o["condition"], {"host_os": "linux", "host_cpu": cpu}))
    url = f"https://storage.googleapis.com/{dep['bucket']}/{obj['object_name']}"
    (Path(path) / ".rusty_v8_version").write_text(url)
PY

# V8's GN build passes unstable flags to rustc, which a stable toolchain takes only under
# RUSTC_BOOTSTRAP; it is set for this build alone. Nothing V8 builds uses glib; with use_glib, GN
# asks pkg-config for one all the same. Only the archive and its bindings stay in the layer.
# V8 158 omits four crates that Rust 1.100.1 still needs to link libstd into mksnapshot.
RUN --network=none cd src \
    && target=$(uname -m)-unknown-linux-gnu \
    && V8_FROM_SOURCE=1 CARGO_NET_OFFLINE=true CARGO_TARGET_DIR=/v8/build RUSTC_BOOTSTRAP=1 \
        CLANG_BASE_PATH=/v8/clang LIBCLANG_PATH=/usr/local/llvm/lib \
        EXTRA_GN_ARGS="v8_enable_webassembly=false v8_use_metagen=false use_sysroot=false \
            symbol_level=0 exclude_unwind_tables=true use_glib=false \
            clang_version=\"$(clang -dumpversion | cut -d. -f1)\" \
            rust_sysroot_absolute=\"$(rustc --print sysroot)\" \
            added_rust_stdlib_libs=[\"addr2line\",\"adler2\",\"gimli\",\"miniz_oxide\"] \
            rustc_version=\"$(rustc -V | tr -c '[:alnum:].\n-' -)\" \
            rust_bindgen_root=\"/v8/bindgen\"" \
        cargo build --locked --release --lib --target "$target" \
    && mv "/v8/build/$target/release/build/gn_out/obj/librusty_v8.a" \
        "/v8/build/$target/release/build/gn_out/src_binding.rs" /v8 \
    && rm -rf /v8/build

# native: the builder with that V8, for the stages that link it; they build for the build
# machine's platform alone
# ============================================
FROM builder AS native
ARG TARGETARCH
RUN machine=$(dpkg --print-architecture) \
    && [ "$TARGETARCH" = "$machine" ] \
    || { echo "the applications and the server are built for linux/$machine, this machine's platform, not linux/$TARGETARCH" >&2; exit 1; }
ENV RUSTY_V8_ARCHIVE=/v8/librusty_v8.a
ENV RUSTY_V8_SRC_BINDING_PATH=/v8/src_binding.rs
COPY --from=v8 /v8/librusty_v8.a /v8/src_binding.rs /v8/

# workers: the binaries that run on other machines, cross-compiled on the build platform
# ============================================
FROM builder AS workers
ARG ZIG_VERSION=0.17.1
ENV PATH=/usr/local/zig:$PATH
RUN mkdir /usr/local/zig \
    && curl -fsS "https://ziglang.org/download/$ZIG_VERSION/zig-$(uname -m)-linux-$ZIG_VERSION.tar.xz" \
        | tar -xJ --strip-components=1 -C /usr/local/zig
COPY justfile ./
RUN rustup target add $(just --evaluate linux_targets) \
    && cargo install --locked "cargo-zigbuild@$(just --evaluate zigbuild_version)"

# Each stage compiles one kind of worker, so that building what needs one kind does not compile
# the other. Only what was staged stays in its layer.
FROM workers AS shims
RUN rustup target add $(just --evaluate windows_shim)
COPY . .
RUN just compile-shims-release \
    && mv target/shims /staged \
    && rm -rf target "$CARGO_HOME/registry"

# These are cross builds: the v8 crate fetches its archive for each target, not the native
# one we build from source. Cache the Windows SDK and CRT before copying the workspace.
FROM workers AS daemons
RUN rustup target add $(just --evaluate windows_daemon) \
    && cargo install --locked "xwin@$(just --evaluate xwin_version)"
COPY .config/xwin.json .config/
RUN just windows-sdk
COPY . .
RUN just compile-daemons-release \
    && mv target/daemons /staged \
    && rm -rf target "$CARGO_HOME/registry"

# web: the browser client and its editor
# ============================================
FROM builder AS web
# Debian's binaryen takes the wasm-opt feature flags crates/web/index.html passes.
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        binaryen brotli nodejs npm \
    && rm -rf /var/lib/apt/lists/*
# Trunk runs the wasm-bindgen of the version Cargo.lock names, found on PATH.
COPY justfile Cargo.lock ./
RUN rustup target add $(just --evaluate browser_target) \
    && cargo install --locked "trunk@$(just --evaluate trunk_version)" \
    && cargo install --locked wasm-bindgen-cli \
        --version "$(sed -n '/^name = "wasm-bindgen"$/{n;s/^version = "\(.*\)"$/\1/p}' Cargo.lock)"
COPY . .
# Only what was staged stays in the layer.
RUN just compile-web-release \
    && mv target/web /staged \
    && rm -rf target "$CARGO_HOME/registry" crates/web/editor/node_modules

# staged-shims, staged-daemons, staged-web: what a checkout keeps under target/shims,
# target/daemons and target/web
# ============================================
FROM scratch AS staged-shims
COPY --from=shims /staged /

FROM scratch AS staged-daemons
COPY --from=daemons /staged /

FROM scratch AS staged-web
COPY --from=web /staged /

# cli: the applications, linked against this image's C library
# ============================================
FROM native AS cli
COPY --from=shims /staged target/shims
COPY . .
# Only the applications stay in the layer.
RUN just compile-cli-release \
    && release=target/$(just --evaluate native_target)/release \
    && mkdir /out \
    && mv "$release/skyhook" "$release/skyhook-security" /out \
    && rm -rf target "$CARGO_HOME/registry"

# cli-release: the two applications alone
# ============================================
FROM scratch AS cli-release
COPY --from=cli /out /

# daemon: the daemon image, which holds the daemon of its platform and an empty state directory
# ============================================
# The state directory is its user's alone, as the daemon requires of one: a volume mounted
# where the image has none would be made open to others.
FROM daemons AS daemon-binary
ARG TARGETARCH
RUN case "$TARGETARCH" in \
        amd64) arch=x86_64 ;; \
        arm64) arch=aarch64 ;; \
        *) echo "no daemon is built for linux/$TARGETARCH" >&2; exit 1 ;; \
    esac \
    && install -D "/staged/linux-$arch" /image/bin/skyhook-daemon \
    && install -d -m 700 /image/state

FROM scratch AS daemon
ENV SKYHOOK_STATE_DIR=/state
ENV SKYHOOK_AUTO_UPDATE=false
COPY --from=daemon-binary /image /
ENTRYPOINT ["/bin/skyhook-daemon"]

# server-build: the server, which embeds the web client
# ============================================
FROM native AS server-build
COPY . .
COPY --from=web /staged target/web
# Only the image's own files stay in the layer: the server, and an empty data directory that is
# its user's alone, as one the server makes is.
RUN just compile-server-release \
    && install -D "target/$(just --evaluate native_target)/release/skyhook-server" /image/bin/skyhook-server \
    && install -d -m 700 /image/data \
    && rm -rf target "$CARGO_HOME/registry"

# server-release: the server alone
# ============================================
FROM scratch AS server-release
COPY --from=server-build /image/bin /

# Only the server image takes compressed copies of the daemons.
FROM daemons AS downloads
RUN gzip -n /staged/*

# server: the server image
# ============================================
FROM scratch AS server
ENV SKYHOOK_DATA_DIR=/data
ENV SKYHOOK_DAEMONS_DIR=/daemons
ENV SKYHOOK_SHIMS_DIR=/shims
ENV SKYHOOK_HTTP_IP=0.0.0.0
ENV SKYHOOK_HTTP_PORT=8080
ENV SKYHOOK_ADMIN_NAME=admin
COPY --from=server-build /image /
COPY --from=downloads /staged /daemons
COPY --from=shims /staged /shims
EXPOSE 8080/tcp
ENTRYPOINT ["/bin/skyhook-server"]
CMD ["--json"]
