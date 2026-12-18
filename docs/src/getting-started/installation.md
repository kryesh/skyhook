# Installation

Skyhook runs on Unix and is built on Linux from a source checkout. Installing needs
[just](https://github.com/casey/just) and Docker or Podman: the release build runs in a container
image build that installs its own toolchain.

```sh
git clone https://github.com/kryesh/skyhook.git
cd skyhook
just install   # both applications with release shims, installed into ~/.local/bin
```

The first build compiles the V8 JavaScript engine from source, which takes several CPU-hours;
later builds reuse it. With Podman alone, run `just image_build='podman build' install`.

This installs `skyhook`, the general-purpose coding agent, and `skyhook-security`, the
[security research companion](../guide/security.md). Both support the terminal interface and
headless execution and embed the same shims. Make sure `~/.local/bin` is on `PATH`.

The applications are linked against glibc and resolve names as the machine they run on is
configured to; that machine needs glibc 2.38 or newer and no other library. See
[release builds](../development/setup.md#release-builds) for what the build produces.

For a local-only build without a container tool, run
`cargo build --locked --release -p skyhook-apps` with Rust 1.100 or newer
instead and use `target/release/skyhook` or `target/release/skyhook-security`.
`just build-cli` builds both applications in `target/debug`. Connecting to a remote target without an
included shim returns an explicit missing-shim error.

Both applications use the ordinary Skyhook provider configuration and credentials. The companion
also reads `security.yaml`; use `security.example.yaml` as a starting point and adjust its model
assignments to match your `config.yaml`. See [security configuration](../guide/security.md#configuration)
for discovery rules and research settings.

See [development setup](../development/setup.md) for contributor commands and
[shim builds](../development/remote-transport-and-shims.md#building-and-packaging-artifacts)
for the build matrix, artifact layout, and native shim-only builds.

Continue with [your first session](first-session.md).
