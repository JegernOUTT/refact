#!/usr/bin/env python3
"""Regenerate and verify vendor/cua, the Cua driver source that Refact's built-in Computer Use links.

vendor/cua mirrors libs/cua-driver/ of the trycua/cua repository at PIN (Cua Driver 0.76.3), reduced to
the eight crates cua-driver-sdk links on Linux, macOS and Windows plus the files they embed at compile
time. Upstream relative paths are kept, so include_str!/include_bytes! need no edits. On Linux, load
libX11, libXi, libXtst and libxkbcommon only when the desktop worker starts, and prefer AT-SPI labels
over text content for editable controls. The patched files go through the pinned rustfmt so that
`cargo fmt --all` leaves the tree alone. vendor/cua/UPSTREAM describes the result and
vendor/cua/UPSTREAM.files pins every file.

  prepare.py check           Offline. The tree matches UPSTREAM.files, every embedded file is present,
                             platform-linux links no desktop library, Cargo.lock resolves the vendored
                             crates without the eager `x11` crate, perception or telemetry, and Git
                             ignores none of the files.
  prepare.py vendor CLONE    Rewrite vendor/cua from the Git objects of a trycua/cua clone that has PIN.
                             The clone's work tree is neither read nor modified; lazy fetches are refused.
  prepare.py fetch CLONE     Network. Blobless clone of TAG with libs/cua-driver checked out, for vendor.
  prepare.py elf BINARY...   A built refact or refact-lsp must not list a desktop library in DT_NEEDED.
  prepare.py selftest        Unit tests of this script.

To move to a new upstream release: update TAG, PIN and VERSION, run fetch and vendor, adjust the call
counts in patch_platform_linux() if the source moved, review `git diff`, then refresh Cargo.lock.
"""
import difflib
import hashlib
import mmap
import os
import posixpath
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

ENGINE = Path(__file__).resolve().parents[2]
REPO = ENGINE.parents[1]
VENDOR = ENGINE / "vendor/cua"
LOCK = ENGINE / "Cargo.lock"
FILES = "UPSTREAM.files"

URL = "https://github.com/trycua/cua.git"
TAG = "cua-driver-rs-v0.76.3"
PIN = "c41cbc0c629bcf7eafea959a6ed4919b9717eecf"
VERSION = "0.76.3"
UPSTREAM_DIR = "libs/cua-driver"

CRATES = ("cua-driver-contract", "cua-driver-sdk", "cua-driver-core", "platform-macos",
          "platform-windows", "platform-linux", "cursor-overlay", "cua-cursor-motion")
CRATE_FILES = {"Cargo.toml", "build.rs", "uniffi.toml", "cbindgen.toml", "LICENSE", "README.md"}
CRATE_DIRS = {"src", "assets", "protocol", "protocols"}
# Files of the [[example]]/[[test]] targets the upstream manifests declare, with the modules they load,
# kept so those manifests load unmodified. No other tests, examples, fixtures or models are vendored.
DECLARED_TARGETS = {
    "cua-cursor-motion": {"examples/export_golden.rs", "tests/common/golden_cases.rs"},
    "platform-linux": {"examples/libei_input.rs", "examples/libei_probe.rs",
                       "examples/screenshot_cascade.rs"},
    "platform-macos": {"tests/embedded_menu_restore.rs"},
}
# Embedded by the crates (rust/include, rust/Skills) or credited by the notices (wayland-helper).
SHARED = ("rust/THIRD_PARTY_NOTICES.md", "rust/include/", "rust/Skills/cua-driver/",
          "wayland-helper/winrects@cua/")
# The repository's own license, vendored as LICENSE.md.
ROOT_FILES = {"LICENSE.md": "LICENSE.md"}

# Data that only the crates' own unit tests embed (inside #[cfg(test)]). Refact never compiles those
# tests and rustfmt does not read include_str!/include_bytes!, so the fixtures are not vendored.
TEST_ONLY_INCLUDES = {
    ("rust/crates/cua-driver-sdk/src/lib.rs",
     "../../cua-driver-contract/tests/fixtures/parse-visual-regions-output-full-v1.json"),
    ("rust/crates/cursor-overlay/src/render_state.rs", "../tests/fixtures/motion_equivalence.json"),
    ("rust/crates/platform-linux/src/wayland/libei.rs", "../../tests/fixtures/niri-us-de.xkb"),
    ("rust/crates/platform-linux/src/wayland/niri/keyboard.rs",
     "../../../tests/fixtures/niri-us-de.xkb"),
}
DESKTOP_LIBRARIES = ("X11", "Xi", "Xtst", "xkbcommon")
FORBIDDEN_PACKAGES = ("x11", "cua-driver", "cua-perception", "cua-telemetry", "ort", "ort-sys")
LF_ONLY = (".rs", ".js", ".py", ".ts", ".cpp", ".java")
PREVIEW = "refact-native-preview"
PREVIEW_PACKAGE = "refact-cua-native-preview"
PL = "rust/crates/platform-linux/"
LINUX_PATCH = "patches/platform-linux-dynamic-loading.diff"
LABEL_PATCH = "patches/platform-linux-field-labels.diff"


def once(text, before, after):
    if text.count(before) != 1:
        raise ValueError(f"unexpected source for {before!r}")
    return text.replace(before, after)


def blob_id(data):
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


# ---------------------------------------------------------------------------------------------------
# platform-linux: load the desktop libraries at run time

X11_LINKED = 'x11 = { version = "2.21", features = ["xlib", "xinput", "xtest"] }'
X11_DYNAMIC = 'x11 = { package = "x11-dl", version = "=2.21.0" }'
X11_CALL = re.compile(r'(?<!:)\bx11::(xlib|xinput2|xtest)::(?!XISetMask\b)(X\w+)\s*\(')
LINUX_CALLS = {"hover.rs": 8, "mod.rs": 169, "mpx_keyboard.rs": 24}
XKB_FUNCTIONS = 24
PREFLIGHT = r"""

struct X11 {
    xlib: ::x11::xlib::Xlib,
    xinput2: ::x11::xinput2::XInput2,
    xtest: ::x11::xtest::Xf86vmode,
}

static NATIVE: std::sync::OnceLock<X11> = std::sync::OnceLock::new();

fn native() -> &'static X11 {
    NATIVE.get().expect("desktop worker must complete Linux preflight first")
}

pub fn preflight() -> anyhow::Result<()> {
    let native = X11 {
        xlib: ::x11::xlib::Xlib::open()?,
        xinput2: ::x11::xinput2::XInput2::open()?,
        xtest: ::x11::xtest::Xf86vmode::open()?,
    };
    wayland::xkb::load()?;
    NATIVE.set(native).map_err(|_| anyhow::anyhow!("duplicate X11 setup"))
}
"""
XKB_TABLE = r"""
use ffi::{xkb_context, xkb_keymap, xkb_state};
use std::ffi::c_int;
use std::sync::OnceLock;

super::dynamic_library::entry_points! { BaseXkb, ffi, {
%s
}}

static BASE: OnceLock<BaseXkb> = OnceLock::new();

pub(crate) fn load() -> anyhow::Result<()> {
    let api = unsafe { BaseXkb::open("libxkbcommon.so.0") }?;
    BASE.set(api).map_err(|_| anyhow::anyhow!("duplicate XKB setup"))
}

fn api() -> &'static BaseXkb {
    BASE.get().expect("desktop worker must complete Linux preflight first")
}
"""


def patch_xkb(text, functions=XKB_FUNCTIONS):
    """Route libxkbcommon's base functions through Cua's typed loader; 1.0 lookups stay optional."""
    text = once(text, '    #[link(name = "xkbcommon")]\n', '')
    base = text.split('// libxkbcommon 1.0. Only')[0]
    symbols = re.findall(r'pub\(crate\) fn (xkb_\w+)\((.*?)\)\s*(.*?);', base, re.S)
    if len(symbols) != functions:
        raise ValueError(f"unexpected XKB API: {len(symbols)} functions")
    signatures = []
    for name, args, ret in symbols:
        types = [arg.split(':', 1)[1].strip() for arg in args.split(',') if arg.strip()]
        signatures.append(f"    {name}: fn({', '.join(types)}) {ret};")
    text, count = re.subn(r'\bffi::(xkb_\w+)\(', r'(api().\1)(', text)
    if count != functions:
        raise ValueError(f"unexpected XKB calls: {count}")
    table = XKB_TABLE % "\n".join(signatures)
    return once(text, '/// A libxkbcommon context.', table + '\n/// A libxkbcommon context.')


def patch_platform_linux(files, calls=LINUX_CALLS, xkb_functions=XKB_FUNCTIONS):
    """Return `files` with platform-linux loading libX11, libXi, libXtst and libxkbcommon itself.

    `x11` (whose build script links the libraries) becomes `x11-dl`; every Xlib, XInput2 and XTest call
    in src/input goes through tables that `preflight()` opens, and the base libxkbcommon functions use
    Cua's own loader. Native calls panic until `platform_linux::preflight()` has succeeded.
    """
    def text(path):
        return files[PL + path].decode()

    out = dict(files)
    out[PL + "Cargo.toml"] = once(text("Cargo.toml"), X11_LINKED, X11_DYNAMIC).encode()
    out[PL + "src/lib.rs"] = (text("src/lib.rs") + PREFLIGHT).encode()
    for name, expected in calls.items():
        patched, count = X11_CALL.subn(r'(crate::native().\1.\2)(', text("src/input/" + name))
        if count != expected:
            raise ValueError(f"src/input/{name}: expected {expected} calls, got {count}")
        out[PL + "src/input/" + name] = patched.encode()
    out[PL + "src/wayland/mod.rs"] = once(text("src/wayland/mod.rs"), "\nmod xkb;",
                                          "\npub(crate) mod xkb;").encode()
    out[PL + "src/wayland/xkb.rs"] = patch_xkb(text("src/wayland/xkb.rs"), xkb_functions).encode()
    return out


def patch_field_labels(source):
    """Ask for an editable control's label before its current contents can become its name."""
    anchor = "        // Text content becomes the value of an editable widget or terminal,"
    source = once(source, anchor, """\
        if has_editable && name.trim().is_empty() {
            if let Some(label) = labelled_by_name(conn, &acc).await {
                name = label;
            }
        }

""" + anchor)
    source = once(source, "// An unnamed value/editable control:", "// Another unnamed control:")
    return once(source, "if name.trim().is_empty() && (has_value || has_editable || is_control_role(&role_lower))",
                "if !has_editable && name.trim().is_empty() && (has_value || is_control_role(&role_lower))")


def unified_diff(before, after):
    """A `git apply -p1`-compatible diff of the changed files, run from vendor/cua."""
    chunks = []
    for path in sorted(after):
        if path in before and before[path] != after[path]:
            old = before[path].decode().splitlines(keepends=True)
            new = after[path].decode().splitlines(keepends=True)
            for side in (old, new):
                if side and not side[-1].endswith("\n"):
                    side[-1] += "\n\\ No newline at end of file\n"
            chunks.extend(difflib.unified_diff(old, new, f"a/{path}", f"b/{path}", n=3))
    return "".join("\n" if line == " \n" else line for line in chunks)


# ---------------------------------------------------------------------------------------------------
# The vendored tree

ROOT_HEADER = """\
# Generated by refact-agent/engine/tools/cua-spike/prepare.py from upstream
# libs/cua-driver/rust/Cargo.toml at {pin}.
# Members are cut to the vendored crates and release profiles are dropped. The Refact engine
# workspace excludes vendor/cua and resolves these crates as path dependencies through its own
# Cargo.lock; this root only supplies the `workspace = true` values they inherit.
"""
ROOT_TABLES = ("workspace", "workspace.package", "workspace.dependencies")


def workspace_manifest(upstream):
    """The upstream workspace root, cut to the vendored crates."""
    lines = upstream.splitlines(keepends=True)
    headers = [line.strip()[1:-1] for line in lines if re.match(r'^\[[^\[\]]+\]\s*$', line)]
    unexpected = [h for h in headers if h not in ROOT_TABLES and not h.startswith("profile.")]
    if unexpected or any(t not in headers for t in ROOT_TABLES):
        raise ValueError(f"unexpected upstream workspace tables: {headers}")

    def table(name):
        start = lines.index(f"[{name}]\n")
        end = start + 1
        while end < len(lines) and not lines[end].startswith("["):
            end += 1
        while end > start + 1 and (not lines[end - 1].strip() or lines[end - 1].startswith("#")):
            end -= 1
        return "".join(lines[start:end])

    workspace = table("workspace")
    listed = re.findall(r'^\s*"crates/([^"]+)",?\s*$', workspace, re.M)
    members = [name for name in listed if name in CRATES]
    if sorted(members) != sorted(CRATES):
        raise ValueError(f"upstream workspace lacks {sorted(set(CRATES) - set(members))}")
    resolver = re.search(r'^resolver = "(\d+)"\s*$', workspace, re.M)
    if not resolver:
        raise ValueError("upstream workspace has no resolver")
    body = "".join(f'    "crates/{name}",\n' for name in members)
    return (ROOT_HEADER.format(pin=PIN) + f'[workspace]\nresolver = "{resolver.group(1)}"\n'
            f'members = [\n{body}]\n\n' + table("workspace.package") + "\n"
            + table("workspace.dependencies"))


def selected(path):
    """Whether a path relative to libs/cua-driver/ is vendored."""
    if any(path == s or (s.endswith("/") and path.startswith(s)) for s in SHARED):
        return True
    parts = path.split("/")
    if len(parts) < 4 or parts[:2] != ["rust", "crates"] or parts[2] not in CRATES:
        return False
    inner = "/".join(parts[3:])
    return (inner in CRATE_FILES or parts[3] in CRATE_DIRS
            or inner in DECLARED_TARGETS.get(parts[2], ()))


RUSTFMT = """\
# Upstream Cua code keeps rustfmt's default style. This file stops Refact's engine rustfmt.toml from
# applying here: `cargo fmt --all` also formats local path dependencies such as these crates.
edition = "2021"
"""

PREVIEW_MANIFEST = f"""\
# Refact glue, not upstream Cua; written by refact-agent/engine/tools/cua-spike/prepare.py.
# refact-app's opt-in `desktop-native-preview` feature reaches the vendored crates through this package
# on macOS and 64-bit Windows, while its default `desktop` feature links them directly on glibc Linux
# only. Cargo activates an optional dependency through the same features on every target, and a crate
# may not depend on one package under two names, so the opt-in needs a package of its own.
[package]
name = "{PREVIEW_PACKAGE}"
version = "0.1.0"
edition = "2021"
publish = false

[dependencies]
cua-driver-contract = {{ path = "../rust/crates/cua-driver-contract" }}
cua-driver-sdk = {{ path = "../rust/crates/cua-driver-sdk" }}
cursor-overlay = {{ path = "../rust/crates/cursor-overlay" }}
"""

PREVIEW_LIB = """\
//! The vendored Cua crates for refact-app's `desktop-native-preview` builds on macOS and 64-bit
//! Windows. See Cargo.toml.

pub use cua_driver_contract;
pub use cua_driver_sdk;
pub use cursor_overlay;
"""

UPSTREAM = """\
Cua Driver {version} from {url}
Tag {tag}, commit {pin}.

This directory mirrors libs/cua-driver/ of that repository, cut down to the eight crates that
cua-driver-sdk links on Linux, macOS and Windows:
{crates}
plus the files they embed at compile time: rust/include/cua_driver_abi.h, rust/Skills/cua-driver/*.md
and wayland-helper/winrects@cua/. Upstream relative paths are unchanged. The repository license (MIT,
Copyright (c) 2025 Cua AI, Inc.) is LICENSE.md. rust/THIRD_PARTY_NOTICES.md carries upstream's notices
for derived code and for the embedded Inter font (SIL Open Font License 1.1, also
rust/crates/cursor-overlay/assets/Inter-OFL.txt).

Not vendored: tests, examples, fixtures and models (except the files of explicitly declared
[[example]]/[[test]] targets, so upstream manifests load unmodified), the Cua CLI and its telemetry, the
AGPL perception worker, bindings, test kits and every other part of the upstream repository.

{unchanged} of the {total} upstream files are byte-identical. Local changes:
- rust/Cargo.toml is generated from the upstream workspace root: members cut to the vendored crates,
  release profiles dropped. It only supplies the `workspace = true` values the crates inherit. Refact's
  engine workspace excludes vendor/cua and resolves the crates through refact-agent/engine/Cargo.lock.
- platform-linux loads libX11, libXi, libXtst and libxkbcommon at run time instead of linking them, so
  executables that contain it start without those libraries. The `x11` crate becomes `x11-dl`, Xlib,
  XInput2 and XTest calls in src/input go through tables that the new `platform_linux::preflight()`
  opens, and the base libxkbcommon functions in src/wayland/xkb.rs use Cua's own loader. The optional
  libxkbcommon 1.0 lookups are unchanged. Native calls panic until preflight() has succeeded; Refact's
  desktop worker calls it first. The patched files are rustfmt-formatted (default style). The exact
  change ({patched} files) is {linux_patch}.
- {label_patch} makes the AT-SPI walk check LABELLED_BY before using an
  editable control's text as its name. This keeps a field addressable by its label after typing.
- {preview}/ is Refact glue for refact-app's opt-in `desktop-native-preview` feature
  (macOS and 64-bit Windows); see its Cargo.toml.
- rustfmt.toml keeps upstream's default formatting here when `cargo fmt --all` reaches these crates.
- {files} lists every file: mode, Git blob id, and "=" when identical to upstream, else the
  upstream blob id or "local".

Regenerate (network only for the clone) and verify, from the repository root:
  python3 refact-agent/engine/tools/cua-spike/prepare.py fetch <new directory>
  python3 refact-agent/engine/tools/cua-spike/prepare.py vendor <that directory>
  python3 refact-agent/engine/tools/cua-spike/prepare.py check
After building, `prepare.py elf <refact> <refact-lsp>` confirms that Linux executables do not need the
desktop libraries.
"""


def format_rust(source):
    """`source` in rustfmt's default style, as `cargo fmt --all` would leave it under vendor/cua."""
    with tempfile.TemporaryDirectory() as tmp:
        config = Path(tmp) / "rustfmt.toml"
        config.write_text(RUSTFMT)
        result = subprocess.run(["rustfmt", "--edition", "2021", "--config-path", str(config)],
                                input=source, capture_output=True, cwd=ENGINE)
    if result.returncode:
        raise RuntimeError(f"rustfmt failed: {result.stderr.decode().strip()}")
    return result.stdout


def build_tree(upstream):
    """{path: (mode, content, upstream blob id or None)} for vendor/cua, from {path: (mode, oid, content)}."""
    pristine = {path: content for path, (_, _, content) in upstream.items()}
    patched = patch_platform_linux(pristine)
    for path in patched:
        if path.endswith(".rs") and patched[path] != pristine[path]:
            patched[path] = format_rust(patched[path])
    loading_files = sum(patched[path] != pristine[path] for path in pristine)
    loading_diff = unified_diff(pristine, patched)
    native = PL + "src/atspi/native.rs"
    labels = format_rust(patch_field_labels(patched[native].decode()).encode())
    label_diff = unified_diff(patched, {native: labels})
    patched[native] = labels
    tree = {}
    for path, (mode, oid, content) in upstream.items():
        tree[path] = (mode, patched[path], oid)
    mode, oid, root = upstream["rust/Cargo.toml"]
    tree["rust/Cargo.toml"] = (mode, workspace_manifest(root.decode()).encode(), oid)
    unchanged = sum(1 for path, (_, content, oid) in tree.items() if blob_id(content) == oid)
    local = {
        "rustfmt.toml": RUSTFMT,
        f"{PREVIEW}/Cargo.toml": PREVIEW_MANIFEST,
        f"{PREVIEW}/src/lib.rs": PREVIEW_LIB,
        LINUX_PATCH: loading_diff,
        LABEL_PATCH: label_diff,
        "UPSTREAM": UPSTREAM.format(
            version=VERSION, url=URL.removesuffix(".git"), tag=TAG, pin=PIN,
            crates="\n".join(textwrap.wrap(", ".join(sorted(CRATES)), 98, initial_indent="  ",
                                           subsequent_indent="  ")),
            unchanged=unchanged, total=len(upstream),
            patched=loading_files, linux_patch=LINUX_PATCH, label_patch=LABEL_PATCH,
            preview=PREVIEW, files=FILES),
    }
    for path, text in local.items():
        tree[path] = ("100644", text.encode(), None)
    return tree


def manifest_text(tree):
    lines = ["# Every file under vendor/cua except this one: mode, Git blob id, then \"=\" when identical",
             f"# to upstream {UPSTREAM_DIR}/ (or the repository LICENSE.md) at {PIN},",
             "# else the upstream blob id, or \"local\" for files written by tools/cua-spike/prepare.py."]
    for path in sorted(tree):
        mode, content, oid = tree[path]
        blob = blob_id(content)
        origin = "local" if oid is None else ("=" if oid == blob else oid)
        lines.append(f"{mode} {blob} {origin} {path}")
    return "\n".join(lines) + "\n"


def parse_manifest(text):
    entries = {}
    for line in text.splitlines():
        if line.startswith("#") or not line.strip():
            continue
        mode, blob, origin, path = line.split(" ", 3)
        entries[path] = (mode, blob, origin)
    return entries


def walk(root):
    root = Path(root)
    return {p.relative_to(root).as_posix() for p in root.rglob("*") if p.is_file() or p.is_symlink()}


def file_mode(path):
    return "100755" if os.access(path, os.X_OK) else "100644"


def tree_problems(root, entries):
    problems = []
    actual = walk(root) - {FILES}
    for path in sorted(set(entries) - actual):
        problems.append(f"missing: {path}")
    for path in sorted(actual - set(entries)):
        problems.append(f"not in {FILES}: {path}")
    for path in sorted(actual & set(entries)):
        full = Path(root) / path
        mode, blob, _ = entries[path]
        if full.is_symlink():
            problems.append(f"symlink: {path}")
        elif blob_id(full.read_bytes()) != blob:
            problems.append(f"modified: {path}")
        elif file_mode(full) != mode:
            problems.append(f"mode differs ({mode} expected): {path}")
    return problems


# ---------------------------------------------------------------------------------------------------
# Invariants of the vendored source

INCLUDE = re.compile(r'\binclude(?:_str|_bytes)?!\(\s*"([^"]+)"\s*\)')
PATH_ATTR = re.compile(r'#\[path\s*=\s*"([^"]+)"\s*\]')
SCANNER = re.compile(r'\bgenerate_(?:interfaces|client_code|server_code)!\(\s*"([^"]+)"\s*\)')
MANIFEST_DIR = re.compile(r'concat!\(\s*env!\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*,\s*"([^"]+)"\s*\)')
# An out-of-line module and the attribute lines right before it (a #[path] there overrides the file).
MODULE = re.compile(r'((?:^[ \t]*#\[[^\n]*\][ \t]*\n)*)'
                    r'^[ \t]*(?:pub(?:\([^)]*\))?[ \t]+)?mod[ \t]+(\w+)[ \t]*;', re.M)
TARGET = re.compile(r'^\[\[(bin|example|test|bench)\]\]\s*$')
DEFAULT_TARGET_DIR = {"bin": "src/bin", "example": "examples", "test": "tests", "bench": "benches"}


def crate_root(path):
    parts = path.split("/")
    if len(parts) > 3 and parts[:2] == ["rust", "crates"]:
        return "/".join(parts[:3])
    return path.split("/src/")[0] if "/src/" in path else posixpath.dirname(path)


def module_root(path):
    """Whether `mod x;` in this file resolves next to it (crate roots and mod.rs) or in a subdirectory."""
    name = posixpath.basename(path)
    parent = posixpath.basename(posixpath.dirname(path))
    return (name in ("lib.rs", "main.rs", "mod.rs", "build.rs")
            or parent in ("examples", "tests", "benches") or path.endswith(f"/src/bin/{name}"))


def inline_parents(lines, index):
    """Inline modules enclosing lines[index], judged by rustfmt's indentation, outermost first."""
    names = []
    indent = len(lines[index]) - len(lines[index].lstrip())
    for line in reversed(lines[:index]):
        level = len(line) - len(line.lstrip())
        if not line.strip() or level >= indent:
            continue
        opener = re.match(r'\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*\{', line)
        if not opener:
            break
        names.append(opener.group(1))
        indent = level
    return names[::-1]


def missing_includes(files):
    """Files the vendored Rust sources embed, load as modules or feed to wayland-scanner.

    Modules matter even under #[cfg(test)]: `cargo fmt --all` resolves every out-of-line module.
    """
    problems = []
    for path in sorted(p for p in files if p.endswith(".rs")):
        text = files[path].decode(errors="replace")
        here = posixpath.dirname(path)
        stem = posixpath.join(here, posixpath.splitext(posixpath.basename(path))[0])
        wanted = [(m, [posixpath.join(here, m)]) for m in INCLUDE.findall(text)
                  if (path, m) not in TEST_ONLY_INCLUDES]
        wanted += [(m, [posixpath.join(here, m), posixpath.join(stem, m)])
                   for m in PATH_ATTR.findall(text)]
        lines = text.splitlines()
        for match in MODULE.finditer(text):
            if not PATH_ATTR.search(match.group(1) or ""):
                name = match.group(2)
                base = posixpath.join(here if module_root(path) else stem,
                                      *inline_parents(lines, text.count("\n", 0, match.start(2))))
                wanted.append((f"mod {name}", [posixpath.join(base, f"{name}.rs"),
                                               posixpath.join(base, name, "mod.rs")]))
        root = crate_root(path)
        wanted += [(m, [posixpath.join(root, m.lstrip("/"))])
                   for m in SCANNER.findall(text) + MANIFEST_DIR.findall(text)]
        for literal, candidates in wanted:
            if not any(posixpath.normpath(c) in files for c in candidates):
                problems.append(f"{path} needs {literal!r}, which is not vendored")
    return problems


def declared_target_problems(files):
    problems = []
    for crate in CRATES:
        manifest = f"rust/crates/{crate}/Cargo.toml"
        if manifest not in files:
            problems.append(f"missing {manifest}")
            continue
        kind = name = target_path = None
        for line in files[manifest].decode().splitlines() + ["["]:
            match = TARGET.match(line)
            if line.startswith("[") and kind:
                options = ([target_path] if target_path else
                           [f"{DEFAULT_TARGET_DIR[kind]}/{name}.rs",
                            f"{DEFAULT_TARGET_DIR[kind]}/{name}/main.rs"])
                if not any(f"rust/crates/{crate}/{o}" in files for o in options):
                    problems.append(f"{manifest} declares {kind} {name!r} without its source")
                kind = name = target_path = None
            if match:
                kind = match.group(1)
            elif kind:
                field = re.match(r'^(name|path)\s*=\s*"([^"]+)"', line)
                if field and field.group(1) == "name":
                    name = field.group(2)
                elif field:
                    target_path = field.group(2)
    return problems


def desktop_link_problems(files):
    """platform-linux must not link a desktop library; preflight() loads them."""
    problems = []
    linked = re.compile(r'#\[link\(\s*name\s*=\s*"(%s)"' % "|".join(DESKTOP_LIBRARIES))
    for path in sorted(p for p in files if p.startswith(PL) and p.endswith(".rs")):
        for library in linked.findall(files[path].decode(errors="replace")):
            problems.append(f"{path} links lib{library}")
    manifest = files.get(PL + "Cargo.toml", b"").decode()
    if X11_DYNAMIC not in manifest or re.search(r'^x11\s*=\s*\{\s*version', manifest, re.M):
        problems.append(f"{PL}Cargo.toml must depend on x11 as {X11_DYNAMIC}")
    if "pub fn preflight() -> anyhow::Result<()>" not in files.get(PL + "src/lib.rs", b"").decode():
        problems.append(f"{PL}src/lib.rs lacks platform_linux::preflight()")
    return problems


def eol_problems(files):
    return [f"{path} has CRLF line endings, which .gitattributes would rewrite"
            for path in sorted(files) if path.endswith(LF_ONLY) and b"\r\n" in files[path]]


def lock_packages(text):
    packages = []
    for block in text.split("[[package]]")[1:]:
        name = re.search(r'^name = "([^"]+)"', block, re.M)
        version = re.search(r'^version = "([^"]+)"', block, re.M)
        source = re.search(r'^source = "([^"]+)"', block, re.M)
        deps = re.search(r'^dependencies = \[(.*?)^\]', block, re.M | re.S)
        packages.append({
            "name": name.group(1) if name else None,
            "version": version.group(1) if version else None,
            "source": source.group(1) if source else None,
            "dependencies": [d.split(" ")[0] for d in re.findall(r'"([^"]+)"', deps.group(1))]
            if deps else [],
        })
    return packages


def lock_problems(text):
    problems = []
    packages = lock_packages(text)
    for crate in CRATES:
        found = [p for p in packages if p["name"] == crate]
        if len(found) != 1 or found[0]["version"] != VERSION or found[0]["source"]:
            problems.append(f"Cargo.lock must have one path package {crate} {VERSION}, found {found}")
    if not any(p["name"] == PREVIEW_PACKAGE and not p["source"] for p in packages):
        problems.append(f"Cargo.lock lacks the path package {PREVIEW_PACKAGE}")
    for package in packages:
        if package["name"] in FORBIDDEN_PACKAGES:
            problems.append(f"Cargo.lock resolves {package['name']} {package['version']}")
    linux = [p for p in packages if p["name"] == "platform-linux"]
    if linux and "x11-dl" not in linux[0]["dependencies"]:
        problems.append("platform-linux does not resolve x11-dl")
    return problems


def ignored(paths, repo=REPO):
    """Paths (relative to the repository) that Git would ignore even though they are vendored."""
    result = subprocess.run(["git", "-C", str(repo), "check-ignore", "--no-index", "--stdin", "-z"],
                            input="\0".join(paths).encode() + b"\0", capture_output=True)
    if result.returncode not in (0, 1):
        raise RuntimeError(result.stderr.decode())
    return [p for p in result.stdout.decode().split("\0") if p]


def source_problems(files):
    return (missing_includes(files) + declared_target_problems(files)
            + desktop_link_problems(files) + eol_problems(files))


def check():
    manifest = VENDOR / FILES
    if not manifest.is_file():
        print(f"{manifest} is missing; run prepare.py vendor", file=sys.stderr)
        return 1
    entries = parse_manifest(manifest.read_text())
    problems = tree_problems(VENDOR, entries)
    present = {p: (VENDOR / p).read_bytes() for p in entries if (VENDOR / p).is_file()}
    problems += source_problems(present)
    problems += lock_problems(LOCK.read_text())
    prefix = VENDOR.relative_to(REPO).as_posix()
    problems += [f"ignored by Git: {p}"
                 for p in ignored([f"{prefix}/{p}" for p in sorted(entries) + [FILES]])]
    for problem in problems:
        print(problem, file=sys.stderr)
    if not problems:
        print(f"vendor/cua: {len(entries)} files match {FILES}; Cua {VERSION} at {PIN[:12]}")
    return 1 if problems else 0


# ---------------------------------------------------------------------------------------------------
# Regeneration

def git(clone, *args, data=None):
    env = dict(os.environ, GIT_NO_LAZY_FETCH="1")
    result = subprocess.run(["git", "-C", str(clone), *args], input=data, capture_output=True, env=env)
    if result.returncode:
        raise RuntimeError(f"git {' '.join(args)}: {result.stderr.decode().strip()}")
    return result.stdout


def read_upstream(clone):
    """{vendor path: (mode, blob id, content)} of the selected files at PIN, from Git objects only."""
    if git(clone, "rev-parse", "--verify", f"{PIN}^{{commit}}").decode().strip() != PIN:
        raise RuntimeError(f"{clone} does not contain {PIN}")
    listing = git(clone, "ls-tree", "-r", "-z", PIN, "--", UPSTREAM_DIR, *ROOT_FILES).decode()
    wanted = {}
    for entry in filter(None, listing.split("\0")):
        meta, path = entry.split("\t", 1)
        mode, kind, oid = meta.split()
        if path in ROOT_FILES:
            target = ROOT_FILES[path]
        elif path.startswith(UPSTREAM_DIR + "/") and selected(path[len(UPSTREAM_DIR) + 1:]):
            target = path[len(UPSTREAM_DIR) + 1:]
        else:
            continue
        if kind != "blob" or mode not in ("100644", "100755"):
            raise RuntimeError(f"unsupported upstream entry {mode} {kind} {path}")
        wanted[target] = (mode, oid)
    if "rust/Cargo.toml" in wanted:
        raise RuntimeError("selection unexpectedly matched the workspace root")
    root = git(clone, "ls-tree", PIN, "--", f"{UPSTREAM_DIR}/rust/Cargo.toml").decode().split()
    wanted["rust/Cargo.toml"] = (root[0], root[2])
    order = sorted(wanted)
    out = git(clone, "cat-file", "--batch", data="".join(wanted[p][1] + "\n" for p in order).encode())
    upstream, pos = {}, 0
    for path in order:
        header_end = out.index(b"\n", pos)
        header = out[pos:header_end].decode().split()
        if len(header) != 3:
            raise RuntimeError(f"{path}: {' '.join(header)}; run prepare.py fetch for a complete clone")
        oid, kind, size = header
        if oid != wanted[path][1] or kind != "blob":
            raise RuntimeError(f"cat-file returned {oid} {kind} for {path}")
        start = header_end + 1
        upstream[path] = (wanted[path][0], oid, out[start:start + int(size)])
        pos = start + int(size) + 1
    return upstream


def write_tree(root, tree):
    root = Path(root)
    if root.is_symlink():
        raise RuntimeError(f"{root} is a symlink")
    files = dict(tree)
    files[FILES] = ("100644", manifest_text(tree).encode(), None)
    removed = 0
    for path in sorted(walk(root) - set(files)) if root.exists() else []:
        (root / path).unlink()
        removed += 1
    for directory in sorted((p for p in root.rglob("*") if p.is_dir()), reverse=True) \
            if root.exists() else []:
        if not any(directory.iterdir()):
            directory.rmdir()
    written = 0
    for path, (mode, content, _) in sorted(files.items()):
        full = root / path
        if not full.is_file() or full.read_bytes() != content:
            full.parent.mkdir(parents=True, exist_ok=True)
            full.write_bytes(content)
            written += 1
        full.chmod(0o755 if mode == "100755" else 0o644)
    return written, removed


def vendor(clone):
    upstream = read_upstream(clone)
    tree = build_tree(upstream)
    problems = source_problems({path: content for path, (_, content, _) in tree.items()})
    if problems:
        for problem in problems:
            print(problem, file=sys.stderr)
        return 1
    written, removed = write_tree(VENDOR, tree)
    print(f"vendor/cua: {len(tree) + 1} files ({written} written, {removed} removed) "
          f"from {UPSTREAM_DIR} at {PIN[:12]}")
    return 0


def fetch(clone):
    clone = Path(clone)
    if clone.exists():
        raise SystemExit(f"{clone} exists")
    subprocess.run(["git", "clone", "--filter=blob:none", "--no-checkout", "--depth=1",
                    "--branch", TAG, URL, str(clone)], check=True)
    if git(clone, "rev-parse", "HEAD").decode().strip() != PIN:
        raise SystemExit(f"{TAG} no longer points to {PIN}")
    subprocess.run(["git", "-C", str(clone), "sparse-checkout", "set", UPSTREAM_DIR], check=True)
    subprocess.run(["git", "-C", str(clone), "checkout", "--detach", "HEAD"], check=True)
    return 0


# ---------------------------------------------------------------------------------------------------
# Built executables

def elf_needed(data):
    """DT_NEEDED entries of an ELF image (bytes or mmap)."""
    if data[:4] != b"\x7fELF":
        raise ValueError("not an ELF file")
    order = {1: "<", 2: ">"}[data[5]]
    if data[4] == 2:
        phoff = struct.unpack_from(order + "Q", data, 0x20)[0]
        phentsize, phnum = struct.unpack_from(order + "HH", data, 0x36)
        header, fields, dyn = order + "IIQQQQQQ", (0, 2, 3, 5), order + "qQ"
    elif data[4] == 1:
        phoff = struct.unpack_from(order + "I", data, 0x1C)[0]
        phentsize, phnum = struct.unpack_from(order + "HH", data, 0x2A)
        header, fields, dyn = order + "IIIIIIII", (0, 1, 2, 4), order + "iI"
    else:
        raise ValueError("unknown ELF class")
    segments = []
    for index in range(phnum):
        values = struct.unpack_from(header, data, phoff + index * phentsize)
        segments.append(tuple(values[i] for i in fields))  # type, offset, vaddr, filesz
    dynamic = [s for s in segments if s[0] == 2]
    if not dynamic:
        return []
    _, offset, _, size = dynamic[0]
    needed, strtab = [], None
    for pos in range(offset, offset + size, struct.calcsize(dyn)):
        tag, value = struct.unpack_from(dyn, data, pos)
        if tag == 0:
            break
        if tag == 1:
            needed.append(value)
        elif tag == 5:
            strtab = value
    if not needed:
        return []
    base = next((off + strtab - vaddr for kind, off, vaddr, filesz in segments
                 if kind == 1 and vaddr <= strtab < vaddr + filesz), None)
    if base is None:
        raise ValueError("DT_STRTAB outside the loaded segments")
    return [bytes(data[base + n:data.find(b"\0", base + n)]).decode() for n in needed]


def desktop_needed(names):
    pattern = re.compile(r'^lib(%s)\.so(\.|$)' % "|".join(DESKTOP_LIBRARIES))
    return [name for name in names if pattern.match(name)]


def elf(paths):
    status = 0
    for path in paths:
        with open(path, "rb") as handle, mmap.mmap(handle.fileno(), 0, access=mmap.ACCESS_READ) as data:
            names = elf_needed(data)
        bad = desktop_needed(names)
        print(f"{path}: NEEDED {' '.join(names) or '(none)'}")
        if bad:
            print(f"{path} needs desktop libraries at startup: {' '.join(bad)}", file=sys.stderr)
            status = 1
    return status


# ---------------------------------------------------------------------------------------------------
# Self-test

class SelfTest(unittest.TestCase):
    def test_once_requires_exactly_one_match(self):
        self.assertEqual(once("a b", "a", "c"), "c b")
        for text in ("b", "a a"):
            with self.assertRaises(ValueError):
                once(text, "a", "c")

    def test_platform_linux_patch(self):
        def file(text):
            return text.encode()
        files = {
            PL + "Cargo.toml": file(f"[dependencies]\n{X11_LINKED}\n"),
            PL + "src/lib.rs": file("pub mod wayland;\n"),
            PL + "src/input/hover.rs": file("unsafe { x11::xlib::XFlush(d); x11::xlib::Window }\n"),
            PL + "src/input/mod.rs": file(
                "x11::xinput2::XIQueryDevice (d);\nx11::xinput2::XISetMask(m, 1);\n"
                "x11::xtest::XTestFakeKeyEvent(d, k, 1, 0);\n::x11::xlib::XSync(d, 0);\n"),
            PL + "src/input/mpx_keyboard.rs": file("let s = 1;\n"),
            PL + "src/wayland/mod.rs": file("pub mod a;\nmod xkb;\n"),
            PL + "src/wayland/xkb.rs": file(
                'mod ffi {\n    #[link(name = "xkbcommon")]\n    extern "C" {\n'
                '        pub(crate) fn xkb_context_new(flags: c_int) -> *mut xkb_context;\n'
                '        pub(crate) fn xkb_state_unref(state: *mut xkb_state);\n    }\n}\n'
                '// libxkbcommon 1.0. Only looked up\n'
                '/// A libxkbcommon context.\n'
                'fn f() { unsafe { ffi::xkb_state_unref(ffi::xkb_context_new(0)) } }\n'),
        }
        out = patch_platform_linux(files, {"hover.rs": 1, "mod.rs": 2, "mpx_keyboard.rs": 0}, 2)
        text = {path: content.decode() for path, content in out.items()}
        self.assertIn(X11_DYNAMIC, text[PL + "Cargo.toml"])
        self.assertIn("(crate::native().xlib.XFlush)(d)", text[PL + "src/input/hover.rs"])
        self.assertIn("x11::xlib::Window", text[PL + "src/input/hover.rs"])
        mod = text[PL + "src/input/mod.rs"]
        self.assertIn("(crate::native().xinput2.XIQueryDevice)(d)", mod)
        self.assertIn("(crate::native().xtest.XTestFakeKeyEvent)(d", mod)
        self.assertIn("x11::xinput2::XISetMask(m, 1)", mod)  # a Rust helper, not a C call
        self.assertIn("::x11::xlib::XSync(d, 0)", mod)  # absolute paths are left alone
        self.assertIn("pub fn preflight() -> anyhow::Result<()>", text[PL + "src/lib.rs"])
        self.assertIn("pub(crate) mod xkb;", text[PL + "src/wayland/mod.rs"])
        xkb = text[PL + "src/wayland/xkb.rs"]
        self.assertNotIn('#[link(name = "xkbcommon")]', xkb)
        self.assertIn("xkb_context_new: fn(c_int) -> *mut xkb_context;", xkb)
        self.assertIn("(api().xkb_state_unref)((api().xkb_context_new)(0))", xkb)
        self.assertEqual(desktop_link_problems(out), [])
        self.assertEqual(desktop_link_problems(files)[0],
                         f"{PL}src/wayland/xkb.rs links libxkbcommon")
        with self.assertRaises(ValueError):
            patch_platform_linux(files, {"hover.rs": 2, "mod.rs": 2, "mpx_keyboard.rs": 0}, 2)
        diff = unified_diff(files, out)
        self.assertIn(f"--- a/{PL}Cargo.toml\n+++ b/{PL}Cargo.toml\n", diff)
        self.assertIn(f"+{X11_DYNAMIC}\n", diff)

    def test_workspace_manifest(self):
        members = "".join(f'    "crates/{c}",\n' for c in ("cua-driver", *CRATES, "cua-perception"))
        upstream = (f'[workspace]\nresolver = "2"\nmembers = [\n{members}]\n\n'
                    '[workspace.package]\nversion = "0.76.3"\n\n'
                    '[workspace.dependencies]\n# kept comment\nzune-core = "=0.5.1"\nhmac = "0.12"\n\n'
                    '# about profiles\n[profile.release]\nlto = "fat"\n')
        text = workspace_manifest(upstream)
        self.assertEqual(re.findall(r'"crates/([^"]+)"', text), list(CRATES))
        self.assertIn('# kept comment\nzune-core = "=0.5.1"\nhmac = "0.12"\n', text)
        self.assertNotIn("[profile", text)
        self.assertNotIn("about profiles", text)
        with self.assertRaises(ValueError):
            workspace_manifest(upstream.replace('    "crates/platform-linux",\n', ""))
        with self.assertRaises(ValueError):
            workspace_manifest(upstream + "[patch.crates-io]\nfoo = { path = \"x\" }\n")

    def test_selection(self):
        keep = ["rust/crates/cua-driver-sdk/src/lib.rs", "rust/crates/cua-driver-sdk/build.rs",
                "rust/crates/cursor-overlay/assets/Inter.ttf", "rust/Skills/cua-driver/SKILL.md",
                "rust/crates/platform-linux/protocol/keystate.xml", "rust/include/cua_driver_abi.h",
                "rust/crates/platform-macos/tests/embedded_menu_restore.rs",
                "wayland-helper/winrects@cua/extension.js", "rust/THIRD_PARTY_NOTICES.md"]
        drop = ["rust/Cargo.toml", "rust/crates/cua-driver/src/main.rs",
                "rust/crates/cua-perception/src/lib.rs", "rust/crates/cursor-overlay/tests/a.rs",
                "rust/crates/cua-cursor-motion/fixtures/golden.json",
                "rust/crates/platform-linux/examples/pointer_shape_at.rs",
                "rust/crates/platform-linux/models/virtual_keyboard.tla", "rust/Skills/other/X.md",
                "wayland-helper/other/extension.js", "rust/README.md"]
        self.assertEqual([p for p in keep if not selected(p)], [])
        self.assertEqual([p for p in drop if selected(p)], [])

    def test_missing_includes(self):
        files = {
            "rust/crates/a/src/lib.rs": b'include_str!("../../../Skills/x.md"); #[path = "t/m.rs"] mod m;',
            "rust/crates/a/src/w.rs": b'generate_client_code!("./protocols/p.xml");',
            "rust/Skills/x.md": b"",
            "rust/crates/a/src/t/m.rs": b"",
        }
        self.assertEqual(missing_includes(files),
                         ["rust/crates/a/src/w.rs needs './protocols/p.xml', which is not vendored"])
        files["rust/crates/a/protocols/p.xml"] = b""
        self.assertEqual(missing_includes(files), [])
        files["rust/crates/a/src/lib.rs"] += b'\n#[cfg(test)]\nmod tests;\npub(crate) mod w;\n'
        files["rust/crates/a/src/w.rs"] += b'\nmod inner;\n#[cfg(unix)]\n#[path = "t/m.rs"]\nmod other;\n'
        self.assertEqual(missing_includes(files),
                         ["rust/crates/a/src/lib.rs needs 'mod tests', which is not vendored",
                          "rust/crates/a/src/w.rs needs 'mod inner', which is not vendored"])
        files["rust/crates/a/src/tests/mod.rs"] = b""
        files["rust/crates/a/src/w/inner.rs"] = b""
        self.assertEqual(missing_includes(files), [])
        files["rust/crates/a/src/lib.rs"] += (b"#[cfg(test)]\nmod t {\n    fn f() {\n    }\n"
                                              b"    pub mod deep {\n        mod leaf;\n    }\n}\n")
        self.assertEqual(missing_includes(files),
                         ["rust/crates/a/src/lib.rs needs 'mod leaf', which is not vendored"])
        files["rust/crates/a/src/t/deep/leaf.rs"] = b""
        self.assertEqual(missing_includes(files), [])
        self.assertEqual(missing_includes({"rust/crates/a/src/lib.rs": b'include_bytes!("../x.bin")'}),
                         ["rust/crates/a/src/lib.rs needs '../x.bin', which is not vendored"])
        sdk = "rust/crates/cua-driver-sdk/src/lib.rs"
        fixture = next(m for p, m in TEST_ONLY_INCLUDES if p == sdk)
        self.assertEqual(missing_includes({sdk: f'include_str!("{fixture}")'.encode()}), [])

    def test_declared_targets(self):
        files = {f"rust/crates/{c}/Cargo.toml": b"[package]\nname = \"x\"\n" for c in CRATES}
        files["rust/crates/platform-macos/Cargo.toml"] += b'\n[[test]]\nname = "e"\nharness = false\n'
        files["rust/crates/cua-driver-contract/Cargo.toml"] += b'[[bin]]\nname = "g"\npath = "src/g.rs"\n'
        self.assertEqual(len(declared_target_problems(files)), 2)
        files["rust/crates/platform-macos/tests/e.rs"] = b""
        files["rust/crates/cua-driver-contract/src/g.rs"] = b""
        self.assertEqual(declared_target_problems(files), [])

    def test_tree_manifest_detects_drift(self):
        with tempfile.TemporaryDirectory() as tmp:
            tree = {"a/b.rs": ("100644", b"fn main() {}\n", None),
                    "c.md": ("100644", b"x\n", blob_id(b"x\n")),
                    "d.py": ("100755", b"print()\n", blob_id(b"old\n"))}
            write_tree(tmp, tree)
            entries = parse_manifest((Path(tmp) / FILES).read_text())
            self.assertEqual([entries[p][2] for p in sorted(entries)], ["local", "=", blob_id(b"old\n")])
            self.assertEqual(tree_problems(tmp, entries), [])
            (Path(tmp) / "a/b.rs").write_bytes(b"fn main() { }\n")
            (Path(tmp) / "c.md").unlink()
            (Path(tmp) / "e.txt").write_bytes(b"")
            (Path(tmp) / "d.py").chmod(0o644)
            self.assertEqual(sorted(tree_problems(tmp, entries)),
                             ["missing: c.md", "mode differs (100755 expected): d.py",
                              "modified: a/b.rs", f"not in {FILES}: e.txt"])
            self.assertEqual(write_tree(tmp, tree), (2, 1))
            self.assertEqual(tree_problems(tmp, entries), [])

    def test_lock_invariants(self):
        def package(name, version=VERSION, source=None, deps=()):
            text = f'\n[[package]]\nname = "{name}"\nversion = "{version}"\n'
            if source:
                text += f'source = "{source}"\n'
            if deps:
                text += "dependencies = [\n" + "".join(f' "{d}",\n' for d in deps) + "]\n"
            return text
        good = "version = 4\n" + "".join(
            package(c, deps=["x11-dl"] if c == "platform-linux" else ()) for c in CRATES)
        good += package(PREVIEW_PACKAGE, "0.1.0") + package("x11-dl", "2.21.0", "registry+x")
        self.assertEqual(lock_problems(good), [])
        self.assertEqual(lock_problems(good + package("x11", "2.21.0", "registry+x")),
                         ["Cargo.lock resolves x11 2.21.0"])
        self.assertEqual(len(lock_problems(good.replace('name = "cua-driver-sdk"', 'name = "z"'))), 1)

    @unittest.skipUnless(shutil.which("rustfmt"), "rustfmt not installed")
    def test_format_rust_uses_default_style(self):
        # Refact's engine rustfmt.toml would keep the struct literal expanded; the default style does not.
        source = b"fn  main( ) { let p = P {\n x: 1 }; }\n"
        self.assertEqual(format_rust(source), b"fn main() {\n    let p = P { x: 1 };\n}\n")

    def test_eol(self):
        self.assertEqual(eol_problems({"a.rs": b"x\r\n", "b.md": b"x\r\n", "c.rs": b"x\n"}),
                         ["a.rs has CRLF line endings, which .gitattributes would rewrite"])

    @staticmethod
    def synthetic_elf(names, bits=64):
        strtab = b"\0" + b"".join(n.encode() + b"\0" for n in names)
        offsets = [1 + sum(len(n) + 1 for n in names[:i]) for i in range(len(names))]
        vaddr = 0x400000
        if bits == 64:
            ehdr, phdr, dyn_fmt = 64, 56, "<qQ"
        else:
            ehdr, phdr, dyn_fmt = 52, 32, "<iI"
        dyn_off = ehdr + 2 * phdr
        dyn = b"".join(struct.pack(dyn_fmt, 1, o) for o in offsets)
        str_off = dyn_off + len(dyn) + 2 * struct.calcsize(dyn_fmt)
        dyn += struct.pack(dyn_fmt, 5, vaddr + str_off) + struct.pack(dyn_fmt, 0, 0)
        size = str_off + len(strtab)
        if bits == 64:
            head = b"\x7fELF\x02\x01\x01" + bytes(9) + struct.pack(
                "<HHIQQQIHHHHHH", 3, 62, 1, 0, ehdr, 0, 0, ehdr, phdr, 2, 0, 0, 0)
            load = struct.pack("<IIQQQQQQ", 1, 5, 0, vaddr, vaddr, size, size, 0x1000)
            dynamic = struct.pack("<IIQQQQQQ", 2, 6, dyn_off, vaddr + dyn_off, vaddr + dyn_off,
                                  len(dyn), len(dyn), 8)
        else:
            head = b"\x7fELF\x01\x01\x01" + bytes(9) + struct.pack(
                "<HHIIIIIHHHHHH", 3, 3, 1, 0, ehdr, 0, 0, ehdr, phdr, 2, 0, 0, 0)
            load = struct.pack("<IIIIIIII", 1, 0, vaddr, vaddr, size, size, 5, 0x1000)
            dynamic = struct.pack("<IIIIIIII", 2, dyn_off, vaddr + dyn_off, vaddr + dyn_off,
                                  len(dyn), len(dyn), 6, 4)
        return head + load + dynamic + dyn + strtab

    def test_elf_needed(self):
        names = ["libssl.so.3", "libc.so.6"]
        for bits in (64, 32):
            self.assertEqual(elf_needed(self.synthetic_elf(names, bits)), names)
        self.assertEqual(desktop_needed(names), [])
        bad = ["libX11.so.6", "libXi.so.6", "libXtst.so.6", "libxkbcommon.so.0", "libXinerama.so.1"]
        self.assertEqual(desktop_needed(elf_needed(self.synthetic_elf(bad))), bad[:4])
        with self.assertRaises(ValueError):
            elf_needed(b"MZ\0\0")

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux only")
    def test_elf_needed_on_this_interpreter(self):
        with open(sys.executable, "rb") as handle:
            names = elf_needed(handle.read())
        self.assertTrue(not names or any(n.startswith("libc.so") for n in names), names)


def main(argv):
    usage = next(p for p in __doc__.split("\n\n") if p.lstrip().startswith("prepare.py"))
    if len(argv) < 2:
        print(usage, file=sys.stderr)
        return 2
    command, args = argv[1], argv[2:]
    if command == "check" and not args:
        return check()
    if command == "vendor" and len(args) == 1:
        return vendor(args[0])
    if command == "fetch" and len(args) == 1:
        return fetch(args[0])
    if command == "elf" and args:
        return elf(args)
    if command == "selftest" and not args:
        result = unittest.TextTestRunner(verbosity=1).run(
            unittest.defaultTestLoader.loadTestsFromTestCase(SelfTest))
        return 0 if result.wasSuccessful() else 1
    print(usage, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
