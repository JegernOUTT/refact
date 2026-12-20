# Cua direct-link experiment (Linux x86-64, glibc)

This is a test fixture, not a shipping switch or a general-purpose desktop API.
Everything below is relative to `refact-agent/engine` in the experimental checkout.
Use only the private namespace harness. Do not point the binaries at a real display.

## Try the retained build

```sh
bash tools/cua-spike/run.sh headless
bash tools/cua-spike/run.sh x11
```

The headless root contains the binaries, the test suite, Python 3.10, non-GUI
runtime dependencies and CA roots. It rejects a root that can load any of the
four GUI libraries. `base` instead tests the pre-change copies in `target/cua-spike/base`.
The X11 cases run in a separate Bubblewrap mount, PID, IPC and network namespace
with Xvfb, Zenity, private D-Bus/AT-SPI and no host display, input devices or home.
The fixture assumes Ubuntu 22.04 paths, `bwrap` with user namespaces enabled,
Xvfb, xauth, xkbcomp, dbus-run-session, dbus-daemon, at-spi2-core, Zenity, mawk,
Python 3.10 and the X11, Xi, Xtst and xkbcommon client libraries.

## Cua source and features

The Cua driver source is vendored in `vendor/cua`: Cua Driver 0.76.3 (`c41cbc0c`),
reduced to the eight crates `cua-driver-sdk` links, with two Linux patches. The driver
loads libX11, libXi, libXtst and libxkbcommon in `platform_linux::preflight()` instead
of linking them, so both binaries start on hosts without those libraries. Its AT-SPI walk
prefers an editable field's `LABELLED_BY` relation over its current text as a name.
`vendor/cua/UPSTREAM` documents provenance, license, notices and local changes.
A fresh checkout builds with no preparation step and no network access beyond Cargo's
usual registry cache. The ignored `target/cua-spike/upstream` checkout is no longer used.

- `prepare.py check` verifies the tree offline: file list and blob ids, embedded files,
  no desktop `#[link]`, lock invariants, no Git-ignored paths. `prepare.py selftest`
  runs its unit tests.
- `prepare.py fetch DIR` followed by `prepare.py vendor DIR` regenerates `vendor/cua`
  from upstream Git objects. Only `fetch` uses the network.
- After a Linux build, `prepare.py elf target/release/refact target/release/refact-lsp`
  fails if either binary lists a desktop library in `DT_NEEDED`.

`refact-app` features:

- `desktop` is on by default. It links Cua on glibc Linux only.
- `desktop-native-preview` is an opt-in that also links it on macOS and 64-bit Windows,
  for qualification. Linking Cua there raises the startup floor: the ScreenCaptureKit
  Swift bridge targets macOS 13, and synthetic pointer input needs Windows 10 1809.
- i686 Windows and musl build engine-only.
- `desktop-spike` adds this fixture on top of `desktop`.
- `--no-default-features --features voice` builds refact-app without Cua.

## Rebuild in a fresh experimental checkout

No Cua installation is required to build or **run** the two resulting binaries.
The fixture's worker preflights all four libraries before creating any Cua runtime.

```sh
python3 tools/cua-spike/prepare.py check
export REFACT_SKIP_GUI_BUILD=1 CARGO_INCREMENTAL=0
export CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
cargo build --locked --release -p refact-app --features desktop-spike --bin refact --bin refact-lsp -j 14
cargo check --locked --workspace --profile ci-test --features refact-app/desktop-spike
RUST_MIN_STACK=67108864 cargo test --locked --profile ci-test -p refact-app --features desktop-spike --lib
RUST_MIN_STACK=67108864 cargo test --locked --profile ci-test -p refact-app --features desktop-spike --test it python_worker::
```

Baseline: unmodified `5d9768f0da2f26930c45521df4c29023dd29d889`, same build flags,
without `--features desktop-spike`. Compare `prepare.py elf` or `readelf -d`, `ldd`,
`stat -c %s` and `gzip -n -6 -c` byte counts. These are stripped API-only builds, not CI archives.

`--desktop-spike` runs the real foreground engine alongside a fixed controller.
The small `--desktop-spike-worker` role is the same executable re-launched through
`/proc/self/exe`. The runner checks the executable, PID, mappings and HTTP health.
It requires a successful app result and a real signal-9 exit for the interrupted
request. A duplicate ID must be rejected before another worker can start. A fresh
ID must then complete using a new worker under the same engine process.

This tests one in-memory controller lifetime, not durable deduplication, arbitrary
crash timing, real chat approvals, native input fallbacks, or other OSes. Normal
Refact tool registration is intentionally unchanged.
