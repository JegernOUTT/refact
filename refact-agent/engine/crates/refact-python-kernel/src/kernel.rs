use crate::{bindings::How, convert::*, protocol::*};
use monty::{Dump, MontyRepl, ReplProgress, Session, SessionRef};
use monty_types::{
    BuiltinsFunctions, CompileOptions, ExcType, ExtFunctionResult, MontyException, MontyObject,
    MontyType, NameLookupResult, NamedValues, ObjectRef, OsFunctionCall, PrintWriter,
    ResourceLimits, ResourceTracker,
};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, io, sync::OnceLock, time::Duration};
pub trait KernelIo {
    fn emit(&mut self, event: KernelEvent) -> io::Result<()>;
    fn recv(&mut self) -> io::Result<KernelCommand>;
}
pub trait OsBackend: Send {
    fn configure(
        &mut self,
        _project_root: std::path::PathBuf,
        _env: std::collections::BTreeMap<String, String>,
        _capture_dir: Option<std::path::PathBuf>,
        _deny_write: PathDenyRules,
        _deny_read: PathDenyRules,
        _filename_filter: Option<FilenameFilterSnapshot>,
    ) {
    }
    fn run_finished(&mut self) {}
    fn cwd(&self) -> Option<String> {
        None
    }
    fn handle_result(&mut self, call: OsFunctionCall) -> ExtFunctionResult {
        match self.handle(call) {
            Ok(v) => v.into(),
            Err((kind, message)) => exception(&kind, message).into(),
        }
    }
    fn handle(&mut self, call: OsFunctionCall) -> Result<MontyObject, (String, String)>;
    fn take_events(&mut self) -> Vec<KernelEvent> {
        vec![]
    }
    fn helper(&mut self, call: HelperCall<'_>) -> Result<HelperResult, HelperError> {
        Err(HelperError::Raise(
            "NameError".into(),
            format!("name '{}' is not available in this session", call.name),
        ))
    }
}
/// A call of a `GlobalKind::HostHelper` with its converted arguments.
pub struct HelperCall<'a> {
    pub name: &'a str,
    pub args: Vec<serde_json::Value>,
    pub kwargs: serde_json::Map<String, serde_json::Value>,
    /// Arguments whose JSON form hides their Python type: positions in `args` as "0", "1", …,
    /// keyword arguments by name.
    pub marks: Vec<(String, Mark)>,
    /// The largest result a script can receive; a helper refuses to build more.
    pub max_result_bytes: u64,
    /// Asks the engine for the files under a path (`GREP_FILES`).
    pub list_files: &'a mut dyn FnMut(&FileListRequest) -> Result<FileList, HelperError>,
    /// After a listed scan: the matched files the engine's current rules deny.
    pub revalidate:
        &'a mut dyn FnMut(&[std::path::PathBuf]) -> Result<Vec<std::path::PathBuf>, HelperError>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// A `pathlib.Path`, passed as its text.
    Path,
    /// An int outside the 64-bit range, passed as None.
    BigInt,
}
fn mark(value: ObjectRef<'_>) -> Option<Mark> {
    match value.type_name() {
        "PosixPath" => Some(Mark::Path),
        "int" if value.as_int().is_none() => Some(Mark::BigInt),
        _ => None,
    }
}
#[derive(Debug)]
pub enum HelperResult {
    Json(serde_json::Value),
    Bytes(Vec<u8>),
}
pub enum HelperError {
    Raise(String, String),
    Shutdown,
    Cancelled,
    Io(io::Error),
}
impl From<(String, String)> for HelperError {
    fn from((kind, message): (String, String)) -> Self {
        Self::Raise(kind, message)
    }
}
#[derive(Default)]
pub struct FakeOs {
    pub files: std::collections::HashMap<String, String>,
    events: Vec<KernelEvent>,
}
impl OsBackend for FakeOs {
    fn handle(&mut self, call: OsFunctionCall) -> Result<MontyObject, (String, String)> {
        match call {
            OsFunctionCall::ReadText(p) => {
                let path = p.into_string();
                let text = self
                    .files
                    .get(&path)
                    .ok_or_else(|| ("FileNotFoundError".into(), "not found".into()))?;
                self.events.push(KernelEvent::Fs {
                    run_id: String::new(),
                    op: "Path.read_text".into(),
                    path,
                    bytes: text.len() as u64,
                });
                Ok(MontyObject::string(text))
            }
            _ => Err(("OSError".into(), "unsupported OS call".into())),
        }
    }
    fn take_events(&mut self) -> Vec<KernelEvent> {
        std::mem::take(&mut self.events)
    }
}
pub struct DenyOs;
impl OsBackend for DenyOs {
    fn handle(&mut self, _: OsFunctionCall) -> Result<MontyObject, (String, String)> {
        Err(("OSError".into(), "OS access is disabled".into()))
    }
}
pub fn exception(kind: &str, message: String) -> MontyException {
    MontyException::new(
        kind.parse::<ExcType>().unwrap_or(ExcType::RuntimeError),
        Some(message),
    )
}
fn host_result(function: &str, r: HostResult, limits: &RunLimits) -> ExtFunctionResult {
    match r {
        HostResult::Ok(v) => {
            match from_json_limited(&v, limits.max_result_nodes, limits.max_result_bytes) {
                Ok(value) => value.into(),
                Err(size) => exception(
                    "RuntimeError",
                    too_large_message(
                        &format!("{function}() returned a result"),
                        &size,
                        limits.max_result_nodes,
                        limits.max_result_bytes,
                    ),
                )
                .into(),
            }
        }
        HostResult::Err {
            exc_type,
            message,
        } => exception(&exc_type, message).into(),
    }
}
/// Bound before every run, replacing a session value of the same name; hidden from the
/// variable list while they hold these values.
pub(crate) const DEFAULT_IMPORTS: &[(&str, &str)] = &[
    ("asyncio", "<module 'asyncio'>"),
    ("os", "<module 'os'>"),
    ("re", "<module 're'>"),
    ("json", "<module 'json'>"),
    ("Path", "<class 'PosixPath'>"),
];
const PRELUDE: &str = "import asyncio\nimport os\nimport re\nimport json\nfrom pathlib import Path";
/// The JSON global through which the host offers built-in namespaces in a run: a list holding
/// a subset of [`FACADE_ROOTS`]. It stays bound as a private constant that the namespaces read
/// (`_rf_active`).
pub const FACADES_GLOBAL: &str = "_rf_facades";
/// The built-in namespaces, in the order their files load into a session.
pub const FACADE_ROOTS: [&str; 3] = ["browser", "desktop", "feeds"];
/// Changes when the way namespaces load changes, so sessions saved earlier load them again.
const FACADE_PROTOCOL: &str = "facades-1";
/// A function `common.py` defines: a session that has it loaded the namespaces before.
const FACADE_COMMON_PROBE: &str = "_rf_active";
/// Python sources of the built-in namespaces: the shared helpers, then one file per root, which
/// defines `_rf_<root>_root()`.
pub(crate) struct FacadeSources {
    pub(crate) common: &'static str,
    pub(crate) facades: [&'static str; 3],
}
pub(crate) const EMBEDDED_FACADES: FacadeSources = FacadeSources {
    common: include_str!("facades/common.py"),
    facades: [
        include_str!("facades/browser.py"),
        include_str!("facades/desktop.py"),
        include_str!("facades/feeds.py"),
    ],
};
/// Session functions that mark the files a session loaded, named after their contents.
struct FacadeMarkers {
    common: String,
    facades: [String; 3],
}
impl FacadeMarkers {
    fn new(sources: &FacadeSources) -> Self {
        let digest = |parts: &[&str]| -> String {
            let mut hasher = Sha256::new();
            for part in parts {
                hasher.update(part.as_bytes());
                hasher.update([0u8]);
            }
            hasher
                .finalize()
                .iter()
                .take(8)
                .map(|byte| format!("{byte:02x}"))
                .collect()
        };
        Self {
            common: format!("_rf_common_{}", digest(&[FACADE_PROTOCOL, sources.common])),
            facades: std::array::from_fn(|i| {
                format!(
                    "_rf_{}_{}",
                    FACADE_ROOTS[i],
                    digest(&[FACADE_PROTOCOL, sources.common, sources.facades[i]])
                )
            }),
        }
    }
}
/// Indexes into [`FACADE_ROOTS`] of the namespaces the host offers in this run, in load order.
fn active_facades(globals: &[GlobalBinding]) -> Vec<usize> {
    let names = match globals
        .iter()
        .find(|g| g.name == FACADES_GLOBAL)
        .map(|g| &g.kind)
    {
        Some(GlobalKind::Json(serde_json::Value::Array(names))) => names,
        _ => return Vec::new(),
    };
    (0..FACADE_ROOTS.len())
        .filter(|&i| {
            names
                .iter()
                .any(|name| name.as_str() == Some(FACADE_ROOTS[i]))
        })
        .collect()
}
/// The index of `feeds` in [`FACADE_ROOTS`]: `browser` and `desktop` watch through it.
const FEEDS_FACADE: usize = 2;
/// Whether `code` names `name` as an identifier of its own (not part of a longer name or an
/// attribute); comments and strings count, which at worst loads a namespace early.
fn names_identifier(code: &str, name: &str) -> bool {
    let part = |c: char| c == '_' || c.is_alphanumeric();
    code.match_indices(name).any(|(at, _)| {
        !code[..at]
            .chars()
            .next_back()
            .is_some_and(|c| part(c) || c == '.')
            && !code[at + name.len()..].chars().next().is_some_and(part)
    })
}
/// Whether `code` names the namespace `root`: the root itself, or its private names
/// (`_rf_root_<root>`, `_rf_<root>_...`).
fn names_facade(code: &str, root: &str) -> bool {
    names_identifier(code, root)
        || code.contains(&format!("_rf_root_{root}"))
        || code.contains(&format!("_rf_{root}_"))
}
/// Whether `code` names a private helper of the namespaces (`_rf_...`, `_Rf...`).
fn names_facade_helper(code: &str) -> bool {
    code.contains("_rf_") || code.contains("_Rf")
}
/// The offered namespaces a script needs loaded, in load order: those its code names, and
/// `feeds` whenever `browser` or `desktop` is needed or loaded, since their watches use it.
/// A namespace no script named stays unloaded, so sessions that never use one pay nothing.
fn wanted_facades(repl: &MontyRepl, code: &str, active: &[usize]) -> Vec<usize> {
    let mut wanted: Vec<usize> = active
        .iter()
        .copied()
        .filter(|&i| names_facade(code, FACADE_ROOTS[i]))
        .collect();
    let watching = |i: usize| {
        i != FEEDS_FACADE
            && (wanted.contains(&i) || repl.has_function(&format!("_rf_{}_root", FACADE_ROOTS[i])))
    };
    if active.contains(&FEEDS_FACADE)
        && !wanted.contains(&FEEDS_FACADE)
        && (0..FACADE_ROOTS.len()).any(watching)
    {
        wanted.push(FEEDS_FACADE);
        wanted.sort_unstable();
    }
    wanted
}
/// Spare names a session value under a namespace root moves to, the first free one taken:
/// `feeds_`, `feeds_2` ... `feeds_5`.
const ROOT_SPARE_NAMES: usize = 5;
fn spare_names(root: &str) -> Vec<String> {
    std::iter::once(format!("{root}_"))
        .chain((2..=ROOT_SPARE_NAMES).map(|n| format!("{root}_{n}")))
        .collect()
}
/// The imports every run makes, then each loaded namespace bound to its session root. A root
/// name is bound only while it is free or holds what the session bound there before (the root,
/// or the one recorded in `_rf_bound`): a value a script saved under it while the namespace was
/// not offered is never replaced. It stays while the code does not name the root (`named`
/// holds those that do), and otherwise moves to the first free spare name first. The prelude's
/// value lists such values as `[root, spare name or None when all were taken]`.
fn run_prelude(bound: &[usize], named: &[usize]) -> std::borrow::Cow<'static, str> {
    if bound.is_empty() {
        return PRELUDE.into();
    }
    let mut code = String::from(PRELUDE);
    code.push_str(
        "\ntry:\n    _rf_probe = _rf_bound\nexcept NameError:\n    _rf_bound = {}\n_rf_moved = []",
    );
    for &i in bound {
        let root = FACADE_ROOTS[i];
        code.push_str(&format!(
            "\ntry:\n    _rf_was = {root}\nexcept NameError:\n    _rf_was = _rf_root_{root}\n\
             _rf_ours = _rf_was is _rf_root_{root} or \
             '{root}' in _rf_bound and _rf_was is _rf_bound['{root}']"
        ));
        if named.contains(&i) {
            code.push_str("\n_rf_spare = None");
            for spare in spare_names(root) {
                code.push_str(&format!(
                    "\nif not _rf_ours and _rf_spare is None:\n    try:\n        _rf_probe = {spare}\n    \
                     except NameError:\n        {spare} = _rf_was\n        _rf_spare = '{spare}'"
                ));
            }
            code.push_str(&format!(
                "\nif not _rf_ours:\n    _rf_moved.append(['{root}', _rf_spare])\n    \
                 _rf_ours = _rf_spare is not None"
            ));
        }
        code.push_str(&format!(
            "\nif _rf_ours:\n    {root} = _rf_root_{root}\n    _rf_bound['{root}'] = _rf_root_{root}"
        ));
    }
    code.push_str("\n_rf_was = None\n_rf_probe = None\n_rf_moved");
    code.into()
}
/// Stdout notes for the values the prelude found under the namespace roots a run's code names.
fn saved_value_notes(moved: &serde_json::Value) -> String {
    let last = ROOT_SPARE_NAMES;
    let mut text = String::new();
    for entry in moved.as_array().into_iter().flatten() {
        let Some(root) = entry.get(0).and_then(|root| root.as_str()) else {
            continue;
        };
        match entry.get(1).and_then(|spare| spare.as_str()) {
            Some(spare) => text.push_str(&format!(
                "note: '{root}' held a value saved while the built-in namespace was not offered; it was moved to '{spare}', and '{root}' is the namespace now.\n"
            )),
            None => text.push_str(&format!(
                "note: '{root}' holds a value saved while the built-in namespace was not offered, and its spare names '{root}_' to '{root}_{last}' are taken, so it was kept: in this run '{root}' is that value, not the namespace.\n"
            )),
        }
    }
    text
}
/// Whether an uncaught exception is Monty's exhausted execution budget. Monty raises it as an
/// uncatchable `TimeoutError` named after the budget ("feed time limit exceeded: ..."); any other
/// `TimeoutError` is the script's own (an awaited operation that timed out and was not caught)
/// and keeps its class, its traceback and the session.
fn is_time_limit(exc_type: ExcType, message: Option<&str>) -> bool {
    exc_type == ExcType::TimeoutError
        && message.is_some_and(|m| {
            m.starts_with("feed time limit exceeded") || m.starts_with("turn time limit exceeded")
        })
}
/// One `# @help <header>` entry of a namespace file: the comment lines that follow it, with
/// `#` and one space removed, until a line that is not a comment.
struct HelpEntry {
    /// The dotted name: the header without a leading `async `, up to `(` or a space.
    key: String,
    header: String,
    body: String,
}
fn help_entries(source: &str) -> Vec<HelpEntry> {
    let mut entries: Vec<HelpEntry> = Vec::new();
    let mut open = false;
    for line in source.lines() {
        let line = line.trim();
        if let Some(header) = line.strip_prefix("# @help ") {
            let header = header.trim().to_string();
            let named = header
                .strip_prefix("async ")
                .unwrap_or(header.as_str())
                .trim_start();
            let key = named
                .split(|c: char| c == '(' || c.is_whitespace())
                .next()
                .unwrap_or_default()
                .to_string();
            open = !key.is_empty();
            if open {
                entries.push(HelpEntry {
                    key,
                    header,
                    body: String::new(),
                });
            }
        } else if let (true, Some(text)) = (open, line.strip_prefix('#')) {
            let text = text.strip_prefix(' ').unwrap_or(text);
            if let Some(entry) = entries.last_mut() {
                if !entry.body.is_empty() || !text.is_empty() {
                    if !entry.body.is_empty() {
                        entry.body.push('\n');
                    }
                    entry.body.push_str(text);
                }
            }
        } else {
            open = false;
        }
    }
    for entry in &mut entries {
        entry.body.truncate(entry.body.trim_end().len());
    }
    entries
}
fn embedded_help() -> &'static [Vec<HelpEntry>; 3] {
    static HELP: OnceLock<[Vec<HelpEntry>; 3]> = OnceLock::new();
    HELP.get_or_init(|| std::array::from_fn(|i| help_entries(EMBEDDED_FACADES.facades[i])))
}
/// `help(name)` for a built-in namespace a run offers (`active` holds root names), from the
/// `# @help` comments of its file: `help("browser")` is the overview and the member list,
/// `help("browser.open")` one member, `help("browser.open?")` its signature line, and a name
/// without its own entry lists the members under it. `None` for anything else.
pub fn facade_help(active: &[&str], name: &str) -> Option<String> {
    facade_help_in(embedded_help(), active, name)
}
fn facade_help_in(help: &[Vec<HelpEntry>; 3], active: &[&str], query: &str) -> Option<String> {
    let (name, signature) = match query.strip_suffix('?') {
        Some(name) => (name, true),
        None => (query, false),
    };
    let root = name.split('.').next().unwrap_or_default();
    let index = FACADE_ROOTS.iter().position(|known| *known == root)?;
    if !active.contains(&root) {
        return None;
    }
    let entries = &help[index];
    let entry = entries.iter().find(|entry| entry.key == name);
    if signature {
        return entry
            .map(|entry| {
                if entry.key == root {
                    entry.body.lines().next().unwrap_or(root).to_string()
                } else {
                    entry.header.clone()
                }
            })
            .or_else(|| described_under(entries, root, name));
    }
    // Direct members by header; deeper ones are counted under their group.
    struct Member {
        key: String,
        header: Option<String>,
        nested: usize,
    }
    let prefix = format!("{name}.");
    let mut members: Vec<Member> = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.key.starts_with(&prefix))
    {
        let rest = &entry.key[prefix.len()..];
        let child = rest.split('.').next().unwrap_or_default();
        let key = format!("{prefix}{child}");
        let direct = rest.len() == child.len();
        match members.iter().position(|member| member.key == key) {
            Some(at) if direct => members[at].header = Some(entry.header.clone()),
            Some(at) => members[at].nested += 1,
            None => members.push(Member {
                key,
                header: direct.then(|| entry.header.clone()),
                nested: usize::from(!direct),
            }),
        }
    }
    let mut text = match entry {
        Some(entry) if entry.header == entry.key && entry.key == root => entry.body.clone(),
        Some(entry) if entry.body.is_empty() => entry.header.clone(),
        Some(entry) => format!("{}\n{}", entry.header, entry.body),
        None if name == root => format!("{root} is a built-in namespace of this session."),
        None if members.is_empty() => return described_under(entries, root, name),
        None => String::new(),
    };
    if !members.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&format!(
            "Members (help('{name}.member') for one, help('{name}.member?') for its signature):"
        ));
        for member in &members {
            let key = &member.key;
            text.push('\n');
            text.push_str(&match (&member.header, member.nested) {
                (Some(header), 0) => header.clone(),
                (Some(header), nested) => format!("{header}  (+{nested} under help('{key}'))"),
                (None, nested) => format!("{key}.*  ({nested} under help('{key}'))"),
            });
        }
    }
    Some(text)
}
fn help_texts(entry: &HelpEntry) -> [&str; 2] {
    [entry.header.as_str(), entry.body.as_str()]
}
fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}
/// Every call in `text` as (receiver, method): `desktop.mouse.move(` is ("desktop.mouse",
/// "move"); a bare `first(` or a chained `.first(` has the receiver "".
fn calls_in(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.match_indices('(').filter_map(move |(at, _)| {
        let before = &text[..at];
        let start = before
            .rfind(|c: char| !is_ident(c) && c != '.')
            .map_or(0, |i| i + 1);
        let path = &before[start..];
        let (receiver, method) = path.rsplit_once('.').unwrap_or(("", path));
        let named = method.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_');
        named.then_some((receiver, method))
    })
}
/// The names the docs give values of `group`: the group's own name and every variable assigned
/// from a call of it (`view = await w.snapshot()`).
fn receiver_names(entries: &[HelpEntry], group: &str) -> Vec<String> {
    let mut names = vec![group.to_string()];
    for entry in entries {
        for text in help_texts(entry) {
            for (at, _) in text.match_indices(" = ") {
                let name = text[..at]
                    .rsplit(|c: char| !is_ident(c))
                    .next()
                    .unwrap_or("");
                let first = calls_in(&text[at + 3..]).next();
                if !name.is_empty() && first.is_some_and(|(_, method)| method == group) {
                    names.push(name.to_string());
                }
            }
        }
    }
    names
}
/// Help for a member documented inside another entry instead of under its own header. A member
/// of a group is looked up in the group's own entry (`frame.ask(...)` in `desktop.frame`). A
/// member of the namespace is looked up in its direct entries, called bare or through the
/// namespace (`first()` in `nth`, `desktop.resume(...)` in `checkpoint`), except bare calls in
/// the entry of an object the docs call methods on (`up()` in `desktop.mouse` is
/// `desktop.mouse.up`), and in the overview last.
fn described_under(entries: &[HelpEntry], root: &str, name: &str) -> Option<String> {
    let (parent, leaf) = name.rsplit_once('.')?;
    let calls = |entry: &HelpEntry, receiver: &dyn Fn(&str) -> bool| {
        help_texts(entry)
            .into_iter()
            .any(|text| calls_in(text).any(|(r, method)| method == leaf && receiver(r)))
    };
    let entry = if parent != root {
        // The docs call a group's values by its name or by a variable they assign from it
        // (`view = await w.snapshot()`); a group nothing is called on has no members.
        let group = parent.rsplit('.').next().unwrap_or(parent);
        let names = receiver_names(entries, group);
        let named = |r: &str| {
            r.rsplit('.')
                .next()
                .is_some_and(|last| names.iter().any(|n| n.eq_ignore_ascii_case(last)))
        };
        // An object: something the docs call methods on, or what its own entry returns
        // (`desktop.point(x, y) -> Point` lists `click()` among its methods).
        let returns_object = entries.iter().any(|entry| {
            entry.key == parent
                && entry.header.rsplit_once("->").is_some_and(|(_, ret)| {
                    ret.trim().starts_with(|c: char| c.is_ascii_uppercase())
                })
        });
        let object = returns_object
            || entries.iter().any(|entry| {
                help_texts(entry)
                    .into_iter()
                    .any(|text| calls_in(text).any(|(r, _)| named(r)))
            });
        if !object {
            return None;
        }
        entries
            .iter()
            .find(|entry| entry.key == parent && calls(entry, &|r| r.is_empty() || named(r)))?
    } else {
        let child = |entry: &HelpEntry| {
            entry
                .key
                .strip_prefix(root)
                .and_then(|key| key.strip_prefix('.'))
                .filter(|key| !key.contains('.'))
                .map(str::to_string)
        };
        let object = |name: &str| {
            entries.iter().any(|entry| {
                help_texts(entry)
                    .into_iter()
                    .any(|text| calls_in(text).any(|(r, _)| r.rsplit('.').next() == Some(name)))
            })
        };
        let anywhere = |r: &str| r.is_empty() || r == root;
        let explicit = |r: &str| r == root;
        entries
            .iter()
            .filter_map(|entry| child(entry).map(|name| (entry, name)))
            .find(|(entry, name)| calls(entry, if object(name) { &explicit } else { &anywhere }))
            .map(|(entry, _)| entry)
            .or_else(|| {
                entries
                    .iter()
                    .find(|entry| entry.key == root && calls(entry, &anywhere))
            })?
    };
    let text = if entry.key == root {
        entry.body.clone()
    } else if entry.body.is_empty() {
        entry.header.clone()
    } else {
        format!("{}\n{}", entry.header, entry.body)
    };
    Some(format!(
        "{name} has no entry of its own; help('{}') describes it:\n{text}",
        entry.key
    ))
}
pub struct Kernel {
    strict_completion: bool,
    repl: Option<MontyRepl>,
    os: Box<dyn OsBackend>,
    globals: HashSet<String>,
    positional: std::collections::HashMap<String, Vec<String>>,
    calls: std::collections::HashMap<u32, String>,
    shutdown: bool,
    helpers: HashSet<String>,
    facade_sources: &'static FacadeSources,
    facade_markers: Option<FacadeMarkers>,
}
impl Kernel {
    pub fn new(os: Box<dyn OsBackend>) -> Self {
        Self::with_strict_completion(os, false)
    }

    pub(crate) fn with_strict_completion(os: Box<dyn OsBackend>, strict_completion: bool) -> Self {
        Self {
            strict_completion,
            repl: None,
            os,
            globals: HashSet::new(),
            positional: Default::default(),
            calls: Default::default(),
            shutdown: false,
            helpers: HashSet::new(),
            facade_sources: &EMBEDDED_FACADES,
            facade_markers: None,
        }
    }
    fn session(&mut self) -> MontyRepl {
        self.repl.take().unwrap_or_else(|| {
            let mut repl = MontyRepl::new(
                "kernel.py",
                ResourceTracker::default(),
                CompileOptions::default(),
            );
            if let Some(cwd) = self.os.cwd() {
                repl.set_cwd(&cwd);
            }
            repl
        })
    }
    pub fn handle(&mut self, cmd: KernelCommand, io: &mut dyn KernelIo) -> io::Result<bool> {
        match cmd {
            KernelCommand::Configure {
                project_root,
                env,
                capture_dir,
                deny_write,
                deny_read,
                filename_filter,
            } => {
                self.os.configure(
                    project_root,
                    env,
                    capture_dir,
                    deny_write,
                    deny_read,
                    filename_filter,
                );
                if let Some(cwd) = self.os.cwd() {
                    let mut repl = self.session();
                    repl.set_cwd(&cwd);
                    self.repl = Some(repl);
                }
            }
            KernelCommand::Shutdown => return Ok(false),
            KernelCommand::Feed {
                code,
                globals,
                limits,
                run_id,
            } => {
                let result = self.feed(&run_id, &code, globals, limits, io);
                self.os.run_finished();
                result?;
            }
            KernelCommand::Reset => {
                self.repl = None;
                self.globals.clear();
                io.emit(KernelEvent::ResetDone)?;
            }
            KernelCommand::Inspect => self.inspect(io)?,
            KernelCommand::Snapshot {
                path,
            } => {
                let repl = self.session();
                let result = (|| -> Result<_, Box<dyn std::error::Error>> {
                    use std::io::Write;
                    let bytes = monty::dump("kernel.py", None, &[], SessionRef::Idle(&repl))?;
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)?;
                    if let Err(e) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
                        drop(file);
                        let _ = std::fs::remove_file(&path);
                        return Err(e.into());
                    }
                    Ok(KernelEvent::SnapshotDone {
                        bytes: bytes.len() as u64,
                        sha256: Sha256::digest(&bytes)
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect(),
                    })
                })();
                self.repl = Some(repl);
                io.emit(result.unwrap_or_else(|e| KernelEvent::SnapshotFailed {
                    message: e.to_string(),
                }))?;
            }
            KernelCommand::CaptureSnapshot {
                generation,
                max_bytes,
            } => {
                use base64::{engine::general_purpose::STANDARD, Engine as _};
                let repl = self.session();
                let dump = monty::dump("kernel.py", None, &[], SessionRef::Idle(&repl));
                self.repl = Some(repl);
                let (bytes, sha256, error) = match dump {
                    Ok(dump) if dump.len() as u64 <= max_bytes.min(MAX_CAPTURE_BYTES) => {
                        for chunk in dump.chunks(SNAPSHOT_CHUNK_BYTES) {
                            io.emit(KernelEvent::SnapshotChunk {
                                generation,
                                data: STANDARD.encode(chunk),
                            })?;
                        }
                        (
                            dump.len() as u64,
                            Some(
                                Sha256::digest(&dump)
                                    .iter()
                                    .map(|byte| format!("{byte:02x}"))
                                    .collect(),
                            ),
                            None,
                        )
                    }
                    Ok(dump) => (dump.len() as u64, None, None),
                    Err(error) => (0, None, Some(error.to_string())),
                };
                io.emit(KernelEvent::CaptureDone {
                    generation,
                    bytes,
                    sha256,
                    error,
                })?;
            }
            KernelCommand::LoadSnapshot {
                max_state_bytes,
                path,
                expected_sha256,
            } => {
                let result = (|| -> Result<MontyRepl, Box<dyn std::error::Error>> {
                    use std::io::Read;
                    let file = std::fs::File::open(path)?;
                    let mut bytes = Vec::new();
                    file.take(max_state_bytes.saturating_add(1))
                        .read_to_end(&mut bytes)?;
                    if bytes.len() as u64 > max_state_bytes {
                        return Err(format!(
                            "snapshot exceeds configured state limit ({max_state_bytes} bytes)"
                        )
                        .into());
                    }
                    let hash = Sha256::digest(&bytes)
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>();
                    if hash != expected_sha256 {
                        return Err("snapshot hash mismatch".into());
                    }
                    match Dump::load(&bytes)?.state {
                        Session::Idle(r) => Ok(*r),
                        _ => Err("snapshot is not idle".into()),
                    }
                })();
                match result {
                    Ok(r) => {
                        self.repl = Some(r);
                        self.globals.clear();
                        io.emit(KernelEvent::Loaded)?
                    }
                    Err(e) => io.emit(KernelEvent::LoadFailed {
                        message: e.to_string(),
                    })?,
                }
            }
            KernelCommand::Abort {
                ..
            }
            | KernelCommand::Results {
                ..
            }
            | KernelCommand::SyncResult {
                ..
            }
            | KernelCommand::GrepRevalidated {
                ..
            } => {}
        }
        Ok(!self.shutdown)
    }
    fn feed(
        &mut self,
        run_id: &str,
        code: &str,
        mut globals: Vec<GlobalBinding>,
        limits: RunLimits,
        io: &mut dyn KernelIo,
    ) -> io::Result<()> {
        let mut repl = self.session();
        // HostFs supports write/append, not positional writes. Reapply after restore.
        repl.set_legacy_binary_writes(true);
        // Replace tracker per feed: execution budgets do not include host suspension.
        *repl.tracker_mut() = ResourceTracker::new(
            ResourceLimits {
                max_memory: Some(limits.max_memory_bytes.min(usize::MAX as u64) as usize),
                ..ResourceLimits::default()
            }
            .max_feed_duration(Duration::from_millis(limits.max_compute_ms)),
        );
        let active = active_facades(&globals);
        if active.is_empty()
            && !globals.iter().any(|g| g.name == FACADES_GLOBAL)
            && repl.has_function(FACADE_COMMON_PROBE)
        {
            // Helpers an earlier run loaded read this list: none of their namespaces is offered.
            globals.push(GlobalBinding {
                name: FACADES_GLOBAL.into(),
                kind: GlobalKind::Json(serde_json::Value::Array(Vec::new())),
            });
        }
        self.globals = globals.iter().map(|g| g.name.clone()).collect();
        self.positional = globals
            .iter()
            .filter_map(|g| match &g.kind {
                GlobalKind::AsyncFnPositional(names) => Some((g.name.clone(), names.clone())),
                _ => None,
            })
            .collect();
        self.helpers = host_helpers(&globals);
        let wanted = wanted_facades(&repl, code, &active);
        // The shared helpers load with any namespace, or for a script that names one of them.
        let helpers_named = !active.is_empty() && names_facade_helper(code);
        if !wanted.is_empty() || helpers_named {
            if let Err((what, error)) = self.load_facades(&mut repl, &wanted) {
                self.repl = Some(repl);
                self.os.run_finished();
                return io.emit(KernelEvent::Raised {
                    run_id: run_id.into(),
                    exc_type: error.exc_type().to_string(),
                    message: format!(
                        "built-in namespace setup failed ({what}): {}",
                        error.message().unwrap_or_default()
                    ),
                    traceback: error.to_string(),
                    line: None,
                });
            }
        }
        // Offered namespaces loaded at this version get their root back before every run.
        let bound: Vec<usize> = match active.is_empty() {
            true => Vec::new(),
            false => {
                let markers = self.facade_markers();
                active
                    .iter()
                    .copied()
                    .filter(|&i| repl.has_function(&markers.facades[i]))
                    .collect()
            }
        };
        let named: Vec<usize> = bound
            .iter()
            .copied()
            .filter(|&i| names_identifier(code, FACADE_ROOTS[i]))
            .collect();
        let moved = match repl.feed_run(
            &run_prelude(&bound, &named),
            NamedValues::new(),
            PrintWriter::Disabled,
        ) {
            Ok(value) => Budget::new(u32::MAX, MAX_VALUE_BYTES).convert(value.as_ref()),
            Err(error) => {
                self.repl = Some(repl);
                self.os.run_finished();
                return io.emit(KernelEvent::Raised {
                    run_id: run_id.into(),
                    exc_type: error.exc_type().to_string(),
                    message: format!(
                        "default import injection failed: {}",
                        error.message().unwrap_or_default()
                    ),
                    traceback: error.to_string(),
                    line: None,
                });
            }
        };
        // Reported before any refusal below: a value moved aside stays moved.
        let notes = saved_value_notes(&moved);
        if !notes.is_empty() && !self.strict_completion {
            io.emit(KernelEvent::Stdout {
                run_id: run_id.into(),
                text: notes,
            })?;
        }
        let roots: Vec<&str> = active.iter().map(|&i| FACADE_ROOTS[i]).collect();
        if let Some((line, message)) = refused_bindings(&mut repl, code, &globals, &roots) {
            let script = repl.next_script_name();
            let source = code
                .lines()
                .nth(line as usize - 1)
                .unwrap_or_default()
                .trim();
            self.repl = Some(repl);
            self.os.run_finished();
            return io.emit(KernelEvent::Raised {
                run_id: run_id.into(),
                exc_type: "SyntaxError".into(),
                traceback: format!(
                    "  File \"{script}\", line {line}\n    {source}\nSyntaxError: {message}"
                ),
                message,
                line: Some(line),
            });
        }
        let mut values = NamedValues::new();
        self.calls.clear();
        for g in globals {
            let value = match g.kind {
                GlobalKind::Json(v) => {
                    match from_json_limited(&v, limits.max_result_nodes, limits.max_result_bytes) {
                        Ok(value) => value,
                        Err(size) => {
                            self.repl = Some(repl);
                            let message = too_large_message(
                                &format!("global {} holds a value", g.name),
                                &size,
                                limits.max_result_nodes,
                                limits.max_result_bytes,
                            );
                            self.os.run_finished();
                            return io.emit(KernelEvent::Raised {
                                run_id: run_id.into(),
                                exc_type: "RuntimeError".into(),
                                traceback: message.clone(),
                                message,
                                line: None,
                            });
                        }
                    }
                }
                GlobalKind::AsyncFn => MontyObject::async_function(&g.name, None),
                GlobalKind::AsyncFnPositional(_) => MontyObject::async_function(&g.name, None),
                GlobalKind::SyncFn => MontyObject::function(&g.name, None),
                GlobalKind::HostHelper => MontyObject::function(&g.name, None),
            };
            values.push(g.name, value);
        }
        let script = repl.next_script_name();
        let mut output = Output::new(if self.strict_completion {
            0
        } else {
            usize::try_from(limits.max_memory_bytes).unwrap_or(usize::MAX)
        });
        let mut progress = repl.feed_start(code, values, PrintWriter::Callback(&mut output));
        loop {
            output.flush(run_id, io)?;
            let p = match progress {
                Ok(p) => p,
                Err(e) => {
                    let (message, traceback) = if self.strict_completion {
                        (String::new(), String::new())
                    } else {
                        (
                            e.error.message().unwrap_or_default().to_owned(),
                            e.error.to_string(),
                        )
                    };
                    let exc_type = e.error.exc_type().to_string();
                    let line = e
                        .error
                        .traceback()
                        .iter()
                        .rev()
                        .find(|f| f.filename == script)
                        .map(|f| f.start.line);
                    self.repl = Some(e.repl);
                    let ev = if output.exceeded {
                        KernelEvent::LimitExceeded {
                            run_id: run_id.into(),
                            kind: LimitKind::Output,
                            message,
                        }
                    } else if is_time_limit(e.error.exc_type(), e.error.message()) {
                        KernelEvent::LimitExceeded {
                            run_id: run_id.into(),
                            kind: LimitKind::Compute,
                            message,
                        }
                    } else if e.error.exc_type() == ExcType::MemoryError {
                        KernelEvent::LimitExceeded {
                            run_id: run_id.into(),
                            kind: LimitKind::Memory,
                            message,
                        }
                    } else {
                        KernelEvent::Raised {
                            run_id: run_id.into(),
                            exc_type,
                            message,
                            traceback,
                            line,
                        }
                    };
                    self.os.run_finished();
                    io.emit(ev)?;
                    return Ok(());
                }
            };
            let print = PrintWriter::Callback(&mut output);
            progress = match p {
                ReplProgress::Complete {
                    repl,
                    value,
                } => {
                    self.repl = Some(repl);
                    if output.exceeded {
                        self.os.run_finished();
                        return io.emit(KernelEvent::LimitExceeded {
                            run_id: run_id.into(),
                            kind: LimitKind::Output,
                            message: if self.strict_completion {
                                "stdout is disabled for skill tools".into()
                            } else {
                                "Python output exceeded the worker memory limit".into()
                            },
                        });
                    }
                    let (value_json, repr, truncated) = if self.strict_completion {
                        let mut budget = Budget::with_mode(
                            limits.max_value_nodes,
                            limits.max_value_bytes,
                            Mode::Strict,
                        );
                        match budget.argument("result", value.as_ref()) {
                            Ok(json) => (json, String::new(), budget.truncated),
                            Err(_) => {
                                self.os.run_finished();
                                return io.emit(KernelEvent::Raised {
                                    run_id: run_id.into(),
                                    exc_type: "InvalidJsonResult".into(),
                                    message: "skill tool result is not a JSON value".into(),
                                    traceback: String::new(),
                                    line: None,
                                });
                            }
                        }
                    } else {
                        match Budget::completion(value.as_ref(), limits.max_memory_bytes) {
                            Ok((value, _, true)) => {
                                self.os.run_finished();
                                return io.emit(KernelEvent::CompletedJson {
                                    run_id: run_id.into(),
                                    json: serde_json::to_string(&value)?,
                                });
                            }
                            Ok((json, repr, false)) => (json, repr, false),
                            Err(message) => {
                                self.os.run_finished();
                                return io.emit(KernelEvent::LimitExceeded {
                                    run_id: run_id.into(),
                                    kind: LimitKind::Output,
                                    message,
                                });
                            }
                        }
                    };
                    self.os.run_finished();
                    io.emit(KernelEvent::Completed {
                        run_id: run_id.into(),
                        value: value_json,
                        repr,
                        truncated,
                    })?;
                    return Ok(());
                }
                ReplProgress::FunctionCall(call) => {
                    if !call.is_async && self.helpers.contains(&call.function_name) {
                        let result = match self.host_helper(run_id, &call, &limits, io) {
                            Ok(HelperResult::Json(value)) => {
                                host_result(&call.function_name, HostResult::Ok(value), &limits)
                            }
                            Ok(HelperResult::Bytes(bytes)) => MontyObject::bytes(bytes).into(),
                            Err(HelperError::Raise(kind, message)) => {
                                exception(&kind, message).into()
                            }
                            Err(HelperError::Shutdown) => {
                                self.shutdown = true;
                                self.repl = Some(call.into_repl());
                                return Ok(());
                            }
                            Err(HelperError::Cancelled) => {
                                self.repl = Some(call.into_repl());
                                self.os.run_finished();
                                return io.emit(KernelEvent::Cancelled {
                                    run_id: run_id.into(),
                                });
                            }
                            Err(HelperError::Io(e)) => {
                                self.repl = Some(call.into_repl());
                                return Err(e);
                            }
                        };
                        call.resume(result, print)
                    } else if call.is_async {
                        let names = self
                            .positional
                            .get(&call.function_name)
                            .cloned()
                            .unwrap_or_default();
                        let given = call.args.args().len();
                        let mut budget = Budget::with_mode(
                            limits.max_value_nodes,
                            limits.max_arg_bytes,
                            Mode::Strict,
                        );
                        let long = long_keyword(&call);
                        budget.frame(
                            given.min(names.len()) + call.args.kwargs().count(),
                            names.iter().take(given).map(String::as_str).chain(
                                call.args
                                    .kwargs()
                                    .map(|(k, _)| k.as_str().unwrap_or_default()),
                            ),
                        );
                        let mut kwargs = serde_json::Map::new();
                        let mut unsupported = None;
                        for (name, value) in names.iter().zip(call.args.args()) {
                            match budget.argument(name, value) {
                                Ok(value) => {
                                    kwargs.insert(name.clone(), value);
                                }
                                Err(e) => {
                                    unsupported.get_or_insert(e);
                                }
                            }
                        }
                        let mut duplicate = None;
                        for (k, v) in call.args.kwargs() {
                            let key = k.as_str().unwrap_or_default();
                            if key.len() > MAX_KEYWORD_BYTES {
                                continue;
                            }
                            let key: String = key.into();
                            if kwargs.contains_key(&key) {
                                duplicate = Some(key.clone());
                            }
                            match budget.argument(&key, v) {
                                Ok(value) => {
                                    kwargs.insert(key, value);
                                }
                                Err(e) => {
                                    unsupported.get_or_insert(e);
                                }
                            }
                        }
                        let refusal = if given > names.len() {
                            Some(if names.is_empty() {
                                "async host functions accept keyword arguments only".to_string()
                            } else {
                                format!(
                                    "{}() takes {} positional argument{} but {given} were given",
                                    call.function_name,
                                    names.len(),
                                    if names.len() == 1 { "" } else { "s" }
                                )
                            })
                        } else {
                            long.or_else(|| {
                                duplicate.map(|name| {
                                    format!(
                                        "{}() got multiple values for argument '{name}'",
                                        call.function_name
                                    )
                                })
                            })
                            .or_else(|| unsupported.map(|u| u.message(&call.function_name)))
                        };
                        if let Some(message) = refusal {
                            call.resume(exception("TypeError", message), print)
                        } else {
                            let kwargs = serde_json::Value::Object(kwargs);
                            let (line, col) = (call.position.filename == script)
                                .then(|| call_site(code, call.position.start as usize))
                                .flatten()
                                .unzip();
                            io.emit(KernelEvent::CallStarted {
                                line,
                                col,
                                run_id: run_id.into(),
                                call_id: call.call_id,
                                function: call.function_name.clone(),
                                kwargs,
                                truncated: budget.truncated,
                                exceeded: budget.exceeded.clone(),
                            })?;
                            self.calls.insert(call.call_id, call.function_name.clone());
                            call.resume_pending(print)
                        }
                    } else {
                        let id = call.call_id;
                        let mut budget = if call.function_name == DISPLAY_FUNCTION {
                            Budget::new(limits.max_display_nodes, limits.max_display_bytes)
                        } else if self.globals.contains(&call.function_name) {
                            Budget::with_mode(
                                limits.max_value_nodes,
                                limits.max_arg_bytes,
                                Mode::Helper,
                            )
                        } else {
                            Budget::new(limits.max_value_nodes, limits.max_arg_bytes)
                        };
                        let long = long_keyword(&call);
                        budget.frame(call.args.args().len(), std::iter::empty());
                        budget.frame(
                            call.args.kwargs().count(),
                            call.args
                                .kwargs()
                                .map(|(k, _)| k.as_str().unwrap_or_default()),
                        );
                        let mut unsupported = None;
                        let mut args = vec![];
                        for (i, value) in call.args.args().enumerate() {
                            match budget.argument(&(i + 1).to_string(), value) {
                                Ok(value) => args.push(value),
                                Err(e) => {
                                    unsupported.get_or_insert(e);
                                }
                            }
                        }
                        let promote = call.args.args().len() == 0;
                        let mut kwargs = serde_json::Map::new();
                        for (key, value) in call.args.kwargs() {
                            let key = key.as_str().unwrap_or_default();
                            if key.len() > MAX_KEYWORD_BYTES {
                                continue;
                            }
                            match budget.argument(key, value) {
                                Ok(value) if promote && (key == "name" || key == "p") => {
                                    args.push(value)
                                }
                                Ok(value) => {
                                    kwargs.insert(key.into(), value);
                                }
                                Err(e) => {
                                    unsupported.get_or_insert(e);
                                }
                            }
                        }
                        if let Some(message) =
                            long.or_else(|| unsupported.map(|u| u.message(&call.function_name)))
                        {
                            call.resume(exception("TypeError", message), print)
                        } else {
                            io.emit(KernelEvent::SyncCall {
                                run_id: run_id.into(),
                                call_id: id,
                                function: call.function_name.clone(),
                                args: serde_json::json!(args),
                                kwargs: serde_json::Value::Object(kwargs),
                                truncated: budget.truncated,
                                exceeded: budget.exceeded.clone(),
                            })?;
                            match recv_active(io, run_id)? {
                                KernelCommand::Shutdown => {
                                    self.shutdown = true;
                                    self.repl = Some(call.into_repl());
                                    return Ok(());
                                }
                                KernelCommand::SyncResult {
                                    call_id,
                                    result,
                                } if call_id == id => {
                                    let result = host_result(&call.function_name, result, &limits);
                                    call.resume(result, print)
                                }
                                _ => {
                                    self.repl = Some(call.into_repl());
                                    self.os.run_finished();
                                    io.emit(KernelEvent::Cancelled {
                                        run_id: run_id.into(),
                                    })?;
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
                ReplProgress::ResolveFutures(pending) => {
                    io.emit(KernelEvent::NeedResults {
                        run_id: run_id.into(),
                        pending: pending.pending_call_ids().to_vec(),
                    })?;
                    match recv_active(io, run_id)? {
                        KernelCommand::Shutdown => {
                            self.shutdown = true;
                            self.repl = Some(pending.into_repl());
                            return Ok(());
                        }
                        KernelCommand::Results {
                            results, ..
                        } => pending.resume(
                            results
                                .into_iter()
                                .map(|(id, r)| {
                                    let function =
                                        self.calls.remove(&id).unwrap_or_else(|| "host".into());
                                    (id, host_result(&function, r, &limits))
                                })
                                .collect(),
                            print,
                        ),
                        _ => {
                            self.repl = Some(pending.into_repl());
                            self.os.run_finished();
                            io.emit(KernelEvent::Cancelled {
                                run_id: run_id.into(),
                            })?;
                            return Ok(());
                        }
                    }
                }
                ReplProgress::OsCall(call) => {
                    let result = call.resume_with(print, |op| match op {
                        OsFunctionCall::Import(args) => {
                            match crate::shims::module_file(&args.module) {
                                Some(file) => ExtFunctionResult::ModuleFile(file),
                                None => self.os.handle_result(OsFunctionCall::Import(args)),
                            }
                        }
                        op => self.os.handle_result(op),
                    });
                    for mut event in self.os.take_events() {
                        match &mut event {
                            KernelEvent::Fs {
                                run_id: id, ..
                            }
                            | KernelEvent::Renamed {
                                run_id: id, ..
                            }
                            | KernelEvent::WriteCapture {
                                run_id: id, ..
                            } => *id = run_id.into(),
                            _ => {}
                        }
                        io.emit(event)?;
                    }
                    result
                }
                ReplProgress::NameLookup(call) => call.resume(NameLookupResult::Undefined, print),
            };
        }
    }
    fn inspect(&mut self, io: &mut dyn KernelIo) -> io::Result<()> {
        let mut repl = self.session();
        *repl.tracker_mut() = ResourceTracker::new(
            ResourceLimits::default().max_feed_duration(Duration::from_millis(1000)),
        );
        let mut inputs = NamedValues::new();
        inputs.push(
            INSPECT_NAME,
            MontyObject::tuple([
                MontyObject::builtin_function(BuiltinsFunctions::Type),
                MontyObject::builtin_function(BuiltinsFunctions::Len),
                MontyObject::builtin_function(BuiltinsFunctions::Repr),
                MontyObject::builtin_function(BuiltinsFunctions::Zip),
                MontyObject::type_object(MontyType::Range),
                MontyObject::builtin_function(BuiltinsFunctions::Sum),
                MontyObject::builtin_function(BuiltinsFunctions::All),
                MontyObject::type_object(MontyType::Module),
            ]),
        );
        let summary = repl
            .feed_run(INSPECT, inputs, PrintWriter::Disabled)
            .ok()
            .map(|value| Budget::new(u32::MAX, MAX_VALUE_BYTES).convert(value.as_ref()));
        self.repl = Some(repl);
        let mut items = vec![];
        let mut truncated = false;
        let mut previews_truncated = false;
        let mut measured = vec![];
        let mut unmeasured: Vec<VariableSize> = vec![];
        let listed = summary.as_ref().and_then(|summary| {
            let [count, rows] = summary.as_array()?.as_slice() else {
                return None;
            };
            Some((count.as_u64()?, rows.as_array()?))
        });
        let total = listed.map(|(count, rows)| {
            let mut total = 0u64;
            for row in rows {
                let Some([name, type_name, len, approx, preview]) =
                    row.as_array().map(Vec::as_slice)
                else {
                    continue;
                };
                let (Some(name), Some(type_name)) = (name.as_str(), type_name.as_str()) else {
                    continue;
                };
                let injected = DEFAULT_IMPORTS.iter().any(|(default, _)| *default == name)
                    && matches!(type_name, "module" | "type");
                // A namespace root the session bound; a script's own value there stays listed.
                let facade = FACADE_ROOTS.contains(&name) && type_name.starts_with("_Rf");
                if injected || facade || self.globals.contains(name) {
                    continue;
                }
                total += 1;
                let len = len.as_u64();
                let size = VariableSize {
                    name: name.into(),
                    type_name: type_name.into(),
                    len,
                    approx_bytes: approx.as_u64(),
                };
                if items.len() < 200 {
                    let summarized = preview.is_null();
                    let preview = match (preview.as_str(), len) {
                        (Some(preview), _) => preview.to_string(),
                        (None, Some(len)) => format!("{type_name}[{len}]"),
                        (None, None) => format!("<{type_name}>"),
                    };
                    let cut = summarized
                        || preview.chars().count() > 120
                        || matches!(type_name, "str" | "bytes") && len.is_some_and(|n| n > 120);
                    previews_truncated |= cut;
                    items.push(VariableSummary {
                        name: name.into(),
                        type_name: type_name.into(),
                        preview: preview.chars().take(120).collect(),
                    });
                } else {
                    truncated = true;
                }
                match size.approx_bytes {
                    Some(0) => {}
                    Some(_) => measured.push(size),
                    None => unmeasured.push(size),
                }
            }
            if count > INSPECT_ROWS {
                truncated = true;
                None
            } else {
                Some(total)
            }
        });
        measured.sort_by_key(|size: &VariableSize| std::cmp::Reverse(size.approx_bytes));
        unmeasured.sort_by_key(|size| !instance_of_script_class(&size.type_name));
        let unmeasured_count = unmeasured.len();
        let mut largest: Vec<VariableSize> = measured.into_iter().take(5).collect();
        largest.extend(unmeasured.into_iter().take(5));
        io.emit(KernelEvent::Variables {
            items,
            truncated,
            total: total.flatten(),
            previews_truncated,
            unknown: total.is_none(),
            largest,
            unmeasured: unmeasured_count,
        })
    }
}

/// The name `INSPECT` reads its builtins from; a script may not bind it at module scope.
const INSPECT_NAME: &str = "__refact__";
/// Session variables listed by `INSPECT` at most.
const INSPECT_ROWS: u64 = 10_000;
/// `[count of globals, [(name, type name, len or -1, estimated bytes or -1, preview or None)]]`;
/// names and type names are cut at 200 characters.
/// It calls only builtins the host binds as `__refact__` and types of literals, so a name the
/// script rebound is never called, and no value of an unknown type is shown or measured;
/// `locals` itself is called only while the session has not bound that name. Sizes are estimated
/// from the first 32 items of a container; functions, classes and modules count as 0.
const INSPECT: &str = "(lambda g, T, N, R, Z, G, U, A, MO: (lambda S, B, L, TU, D, SE, I, F, BO, NT, FN, BF, TY: \
(lambda C, ok, es, tn: [N(g), [(k[:200], tn(T(v)), N(v) if T(v) in C else -1, \
N(v) if T(v) in (S, B) else 32 if T(v) in (I, F, BO, NT) else 0 if T(v) in (FN, BF, TY, MO) else \
64 + N(v) * U(es(a) + es(b) for _, (a, b) in Z(G(32), v.items())) // ((N(v) if N(v) < 32 else 32) or 1) if T(v) is D else \
64 + N(v) * U(es(e) for _, e in Z(G(32), v)) // ((N(v) if N(v) < 32 else 32) or 1) if T(v) in (L, TU, SE) else -1, \
R(v[:120]) if T(v) in (S, B) else R(v) if T(v) in (FN, BF, TY) or ok(ok, v, 0) else None) \
for _, (k, v) in Z(G(10000), g.items()) if not k.startswith('_')]])(\
(S, B, L, TU, D, SE), \
lambda f, e, d: T(e) in (F, BO, NT) or T(e) is I and -10**60 < e < 10**60 or T(e) in (S, B) and N(e) <= 100 \
or d < 2 and T(e) in (L, TU, SE) and N(e) <= 20 and A(f(f, x, d + 1) for x in e) \
or d < 2 and T(e) is D and N(e) <= 20 and A(f(f, a, d + 1) and f(f, b, d + 1) for a, b in e.items()), \
lambda e: N(e) + 50 if T(e) in (S, B) else 64 + 8 * N(e) if T(e) in (L, TU, D, SE) else 32 if T(e) in (I, F, BO, NT) else 64, \
lambda t: (lambda n: n[:200] if T(n) is S else '?')(t.__name__)))(\
T(''), T(b''), T([]), T(()), T({}), T({1}), T(0), T(0.0), T(True), T(None), T(lambda: 0), T(N), T(T(''))))\
(locals(), *__refact__) if [locals for locals in [None]] != [None] else None";

/// The line and text of a refusal: the script binds at module scope a name the session binds
/// again before every run, or reads a module-level comprehension variable that this
/// interpreter would read as the builtin of the same name. Nothing is refused when the
/// interpreter itself rejects the script; it reports its own error.
fn refused_bindings(
    repl: &mut MontyRepl,
    code: &str,
    globals: &[GlobalBinding],
    roots: &[&str],
) -> Option<(u32, String)> {
    let inputs: Vec<String> = globals.iter().map(|g| g.name.clone()).collect();
    if repl.check_source(code).is_err()
        || monty::MontyRun::new(code.into(), "check.py", inputs, CompileOptions::default()).is_err()
    {
        return None;
    }
    let scan = crate::bindings::scan(code)?;
    let line = |offset: usize| code[..offset].matches('\n').count() as u32 + 1;
    let mut clashes = Vec::new();
    let mut seen = HashSet::new();
    for binding in &scan.bindings {
        let role = match globals.iter().find(|g| g.name == binding.name) {
            Some(global) => Some(match &global.kind {
                GlobalKind::AsyncFn | GlobalKind::AsyncFnPositional(_) => (
                    "an async function bound by this session (a tool or helper)",
                    "async function",
                ),
                GlobalKind::SyncFn => ("a helper bound by this session", "helper"),
                GlobalKind::HostHelper => ("a helper bound by this session", "helper"),
                GlobalKind::Json(_) => ("a constant set before every run", "constant"),
            }),
            None if roots.contains(&binding.name.as_str()) => Some((
                "a built-in namespace this session binds before every run",
                "namespace",
            )),
            None if binding.canonical => None,
            None if binding.name == INSPECT_NAME => Some((
                "a name this session reserves for listing variables",
                "reserved name",
            )),
            None if binding.name == "Path" => {
                Some(("the class pathlib.Path, imported before every run", "class"))
            }
            None if DEFAULT_IMPORTS
                .iter()
                .any(|(name, _)| *name == binding.name) =>
            {
                Some(("a module imported before every run", "module"))
            }
            None => None,
        };
        if let Some(role) = role {
            if seen.insert(binding.name.clone()) {
                clashes.push((binding, role));
            }
        }
    }
    fn glob_module(b: &crate::bindings::Binding) -> bool {
        b.import.as_deref().is_some_and(|import| {
            import == "import glob"
                || import.starts_with("import glob.")
                || import.starts_with("from glob import ")
        })
    }
    let renamed = |name: &str| {
        if name == INSPECT_NAME {
            "refact_".to_string()
        } else {
            format!("{name}_")
        }
    };
    if let [(binding, (role, _))] = clashes.as_slice() {
        let at = line(binding.offset);
        let name = &binding.name;
        if name == INSPECT_NAME {
            return Some((at, format!("line {at} binds '{name}', {role}; a value kept there would be replaced. Rename it (for example '{}'). Nothing in this script ran.", renamed(name))));
        }
        if glob_module(binding) {
            return Some((at, format!("line {at} imports glob, but glob is the file-search tool (await glob(pattern=...)); for local patterns use Path(dir).glob(...) or .rglob(...). Remove the import. Nothing in this script ran.")));
        }
        let (verb, rename) = match (binding.how, &binding.import) {
            (How::Imports, Some(import)) => (
                format!("binds '{name}' with an import"),
                format!("'{import} as {name}_'"),
            ),
            (How::Defines, _) => (format!("defines '{name}'"), format!("'{name}_'")),
            _ => (format!("binds '{name}'"), format!("'{name}_'")),
        };
        return Some((at, format!("line {at} {verb}, {role}. Tool functions, helpers, constants and the pre-imported modules are bound again before every run, so a value you keep in '{name}' would be replaced by the next run. Rename it (for example {rename}). Nothing in this script ran.")));
    }
    if let Some((first, _)) = clashes.first() {
        let listed: Vec<String> = clashes
            .iter()
            .take(5)
            .map(|(b, (_, short))| match (glob_module(b), b.name.as_str()) {
                (true, "glob") => format!(
                    "line {} 'glob' (the glob tool; there is no glob module)",
                    line(b.offset)
                ),
                (true, name) => format!(
                    "line {} '{name}' (imported from glob; there is no glob module)",
                    line(b.offset)
                ),
                (false, name) => format!("line {} '{name}' ({short})", line(b.offset)),
            })
            .collect();
        let renames: Vec<String> = clashes
            .iter()
            .take(5)
            .filter(|(b, _)| !glob_module(b))
            .map(|(b, _)| format!("'{}'", renamed(&b.name)))
            .collect();
        let more = if clashes.len() > 5 {
            format!(", and {} more", clashes.len() - 5)
        } else {
            String::new()
        };
        let imports = match clashes
            .iter()
            .take(5)
            .filter(|(b, _)| glob_module(b))
            .count()
        {
            0 => None,
            1 => Some("Remove the glob import"),
            _ => Some("Remove the glob imports"),
        };
        let fix = match (imports, renames.is_empty()) {
            (Some(remove), true) => remove.to_string(),
            (Some(remove), false) => format!(
                "{remove} and rename the others (for example {})",
                renames.join(", ")
            ),
            (None, _) => format!("Rename them (for example {})", renames.join(", ")),
        };
        return Some((line(first.offset), format!("this script binds names the session binds again before every run: {}{more}. {fix}. Nothing in this script ran.", listed.join(", "))));
    }
    let candidates: Vec<&(String, usize)> = scan
        .builtin_reads
        .iter()
        .filter(|(name, offset)| {
            !globals.iter().any(|g| &g.name == name)
                && !scan
                    .bindings
                    .iter()
                    .any(|b| &b.name == name && b.effective < *offset)
        })
        .collect();
    let mut found: Vec<(&str, u32)> = Vec::new();
    for (name, offset) in candidates {
        let name = name.as_str();
        if found.iter().any(|(n, _)| *n == name) {
            continue;
        }
        let probe = format!("[{name} for {name} in [None]] == [None]");
        let substituted = matches!(
            repl.feed_run(&probe, NamedValues::new(), PrintWriter::Disabled),
            Ok(value) if value.as_ref().as_bool() == Some(false)
        );
        if substituted {
            found.push((name, line(*offset)));
        }
    }
    match found.as_slice() {
        [] => None,
        [(name, at)] => Some((*at, format!("line {at}: the comprehension variable '{name}' has the name of a builtin, and at module level this interpreter reads the builtin '{name}' instead of the variable. Rename the variable (for example '{name}_'). Nothing in this script ran."))),
        [(_, at), ..] => {
            let listed: Vec<String> = found
                .iter()
                .map(|(name, at)| format!("'{name}' (line {at})"))
                .collect();
            let renames: Vec<String> = found.iter().map(|(name, _)| format!("'{name}_'")).collect();
            Some((*at, format!("line {at}: the comprehension variables {} have names of builtins, and at module level this interpreter reads the builtins instead of the variables. Rename them (for example {}). Nothing in this script ran.", listed.join(", "), renames.join(", "))))
        }
    }
}
/// Keyword argument names longer than this are refused before they are copied.
const MAX_KEYWORD_BYTES: usize = 256;
fn long_keyword(call: &monty::ReplFunctionCall) -> Option<String> {
    call.args
        .kwargs()
        .map(|(k, _)| k.as_str().unwrap_or_default().len())
        .find(|n| *n > MAX_KEYWORD_BYTES)
        .map(|n| {
            format!(
                "{}() got a keyword argument name of {n} bytes; names are limited to {MAX_KEYWORD_BYTES} bytes",
                call.function_name
            )
        })
}
/// Whether a type name from the listing names a class a script defined, not a builtin type.
fn instance_of_script_class(type_name: &str) -> bool {
    MontyType::from_type_name(type_name).is_none()
        && [
            "datetime",
            "collections",
            "re",
            "_io",
            "typing",
            "itertools",
        ]
        .iter()
        .all(|module| MontyType::from_type_name(&format!("{module}.{type_name}")).is_none())
}
fn recv_active(io: &mut dyn KernelIo, active: &str) -> io::Result<KernelCommand> {
    loop {
        let cmd = io.recv()?;
        match &cmd {
            KernelCommand::Abort {
                run_id,
            }
            | KernelCommand::Results {
                run_id, ..
            } if run_id != active => continue,
            _ => return Ok(cmd),
        }
    }
}
struct Output {
    max_bytes: usize,
    text: String,
    bytes: usize,
    exceeded: bool,
}
impl Output {
    fn flush(&mut self, run_id: &str, io: &mut dyn KernelIo) -> io::Result<()> {
        let text = std::mem::take(&mut self.text);
        let mut rest = text.as_str();
        while !rest.is_empty() {
            let mut end = rest.len().min(STDOUT_CHUNK_BYTES);
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            io.emit(KernelEvent::Stdout {
                run_id: run_id.into(),
                text: rest[..end].to_owned(),
            })?;
            rest = &rest[end..];
        }
        Ok(())
    }
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            text: String::new(),
            bytes: 0,
            exceeded: false,
        }
    }
}
impl monty_types::PrintWriterCallback for Output {
    fn stdout_write(&mut self, text: std::borrow::Cow<'_, str>) -> Result<(), MontyException> {
        let remaining = self.max_bytes.saturating_sub(self.bytes);
        if text.len() > remaining {
            self.exceeded = true;
            return Err(exception(
                "MemoryError",
                "Python output exceeded the worker memory limit".into(),
            ));
        }
        self.bytes += text.len();
        self.text.push_str(&text);
        Ok(())
    }
    fn stdout_push(&mut self, c: char) -> Result<(), MontyException> {
        self.stdout_write(c.to_string().into())
    }
}

fn call_site(code: &str, offset: usize) -> Option<(u32, u32)> {
    let before = code.get(..offset)?;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    Some((
        before.matches('\n').count() as u32 + 1,
        before[line_start..].chars().count() as u32,
    ))
}

fn host_helpers(globals: &[GlobalBinding]) -> HashSet<String> {
    globals
        .iter()
        .filter(|g| matches!(g.kind, GlobalKind::HostHelper))
        .map(|g| g.name.clone())
        .collect()
}
impl Kernel {
    /// The marker names of this kernel's namespace sources, computed once.
    fn facade_markers(&mut self) -> &FacadeMarkers {
        let sources = self.facade_sources;
        self.facade_markers
            .get_or_insert_with(|| FacadeMarkers::new(sources))
    }

    /// Loads into the session the shared helpers and each wanted namespace it lacks at the
    /// embedded version, creating that namespace's root once (`_rf_root_<root>`). A loaded
    /// file defines a marker function named after its contents last, so a failed load runs
    /// again next time. The error names the file that failed.
    fn load_facades(
        &mut self,
        repl: &mut MontyRepl,
        wanted: &[usize],
    ) -> Result<(), (&'static str, MontyException)> {
        let sources = self.facade_sources;
        let markers = self.facade_markers();
        if !repl.has_function(&markers.common) {
            let code = format!(
                "{}\ndef {}():\n    return None\n",
                sources.common, markers.common
            );
            repl.feed_run(&code, NamedValues::new(), PrintWriter::Disabled)
                .map_err(|error| ("helpers", error))?;
        }
        for &i in wanted {
            let root = FACADE_ROOTS[i];
            let factory = format!("_rf_{root}_root");
            if repl.has_function(&markers.facades[i]) && repl.has_function(&factory) {
                continue;
            }
            // A root name that held the previous root stays the session's own, so the prelude
            // binds the new root there (also in sessions saved before `_rf_bound` existed).
            let code = format!(
                "{}\ntry:\n    _rf_probe = _rf_bound\nexcept NameError:\n    _rf_bound = {{}}\n\
                 try:\n    if {root} is _rf_root_{root}:\n        _rf_bound['{root}'] = {root}\n\
                 except NameError:\n    pass\n_rf_probe = None\n\
                 _rf_root_{root} = {factory}()\ndef {}():\n    return None\n",
                sources.facades[i], markers.facades[i]
            );
            repl.feed_run(&code, NamedValues::new(), PrintWriter::Disabled)
                .map_err(|error| (root, error))?;
        }
        Ok(())
    }

    fn host_helper(
        &mut self,
        run_id: &str,
        call: &monty::ReplFunctionCall,
        limits: &RunLimits,
        io: &mut dyn KernelIo,
    ) -> Result<HelperResult, HelperError> {
        let name = call.function_name.as_str();
        let mut budget =
            Budget::with_mode(limits.max_value_nodes, limits.max_arg_bytes, Mode::Helper);
        if let Some(message) = long_keyword(call) {
            return Err(HelperError::Raise("TypeError".into(), message));
        }
        budget.frame(call.args.args().len(), std::iter::empty());
        budget.frame(
            call.args.kwargs().count(),
            call.args
                .kwargs()
                .map(|(k, _)| k.as_str().unwrap_or_default()),
        );
        let mut unsupported = None;
        let mut marks = vec![];
        let mut args = vec![];
        for (i, value) in call.args.args().enumerate() {
            let marked = mark(value);
            if let Some(marked) = marked {
                marks.push((i.to_string(), marked));
            }
            if marked == Some(Mark::BigInt) {
                args.push(serde_json::Value::Null);
                continue;
            }
            match budget.argument(&(i + 1).to_string(), value) {
                Ok(value) => args.push(value),
                Err(e) => {
                    unsupported.get_or_insert(e);
                }
            }
        }
        let mut kwargs = serde_json::Map::new();
        for (key, value) in call.args.kwargs() {
            let key = key.as_str().unwrap_or_default();
            let marked = mark(value);
            if let Some(marked) = marked {
                marks.push((key.into(), marked));
            }
            if marked == Some(Mark::BigInt) {
                kwargs.insert(key.into(), serde_json::Value::Null);
                continue;
            }
            match budget.argument(key, value) {
                Ok(value) => {
                    kwargs.insert(key.into(), value);
                }
                Err(e) => {
                    unsupported.get_or_insert(e);
                }
            }
        }
        if let Some(unsupported) = unsupported {
            return Err(HelperError::Raise(
                "TypeError".into(),
                unsupported.message(name),
            ));
        }
        if budget.truncated {
            let size = budget
                .exceeded
                .as_ref()
                .map_or_else(|| "over the size limit".into(), Exceeded::describe);
            return Err(HelperError::Raise(
                "TypeError".into(),
                format!("{name}() arguments are too large: {size}; pass a smaller value"),
            ));
        }
        let id = call.call_id;
        let admitted = std::cell::Cell::new(false);
        let revalidated = std::cell::Cell::new(false);
        let shared_io = std::cell::RefCell::new(&mut *io);
        let mut list_files = |request: &FileListRequest| -> Result<FileList, HelperError> {
            let request = serde_json::to_value(request).map_err(|e| {
                HelperError::Raise(
                    "OSError".into(),
                    format!("{name}(): the engine cannot list files under a path that is not UTF-8 ({e})"),
                )
            })?;
            let mut io = shared_io.borrow_mut();
            io.emit(KernelEvent::SyncCall {
                truncated: false,
                run_id: run_id.into(),
                call_id: id,
                function: GREP_FILES.into(),
                args: serde_json::Value::Array(vec![request]),
                kwargs: serde_json::Value::Object(Default::default()),
                exceeded: None,
            })
            .map_err(HelperError::Io)?;
            match recv_active(&mut **io, run_id).map_err(HelperError::Io)? {
                KernelCommand::Shutdown => Err(HelperError::Shutdown),
                KernelCommand::SyncResult {
                    call_id,
                    result,
                } if call_id == id => match result {
                    HostResult::Ok(value) => {
                        let files = serde_json::from_value(value).map_err(|e| {
                            HelperError::Raise(
                                "RuntimeError".into(),
                                format!("{name}(): the engine sent a malformed file list: {e}"),
                            )
                        })?;
                        admitted.set(true);
                        Ok(files)
                    }
                    HostResult::Err {
                        exc_type,
                        message,
                    } => Err(HelperError::Raise(exc_type, message)),
                },
                _ => Err(HelperError::Cancelled),
            }
        };
        // After the scan and before any result or file event: the engine names the matched
        // files its current rules no longer allow.
        let unavailable =
            || HelperError::Raise("RuntimeError".into(), "grep(): results unavailable".into());
        let mut revalidate = |files: &[std::path::PathBuf]| {
            if !admitted.get() || revalidated.replace(true) {
                return Err(unavailable());
            }
            let mut io = shared_io.borrow_mut();
            io.emit(KernelEvent::GrepRevalidate {
                run_id: run_id.into(),
                call_id: id,
                files: files.to_vec(),
            })
            .map_err(HelperError::Io)?;
            match recv_active(&mut **io, run_id) {
                Ok(KernelCommand::GrepRevalidated {
                    run_id: echoed_run,
                    call_id,
                    allowed: true,
                    denied,
                }) if echoed_run == run_id && call_id == id => Ok(denied),
                Ok(KernelCommand::Shutdown) => Err(HelperError::Shutdown),
                Ok(KernelCommand::Abort {
                    ..
                }) => Err(HelperError::Cancelled),
                _ => Err(unavailable()),
            }
        };
        let result = self.os.helper(HelperCall {
            name,
            args,
            kwargs,
            marks,
            max_result_bytes: result_byte_limit(limits.max_result_bytes),
            list_files: &mut list_files,
            revalidate: &mut revalidate,
        });
        if admitted.get() && !revalidated.get() {
            revalidate(&[])?;
        }
        drop(shared_io);
        let events = self.os.take_events();
        if matches!(result, Ok(_) | Err(HelperError::Raise(..))) {
            for mut event in events {
                match &mut event {
                    KernelEvent::Fs {
                        run_id: id, ..
                    }
                    | KernelEvent::Renamed {
                        run_id: id, ..
                    }
                    | KernelEvent::WriteCapture {
                        run_id: id, ..
                    } => *id = run_id.into(),
                    _ => {}
                }
                io.emit(event).map_err(HelperError::Io)?;
            }
        }
        result
    }
}

#[cfg(test)]
mod facade_tests {
    use super::*;
    use serde_json::{json, Value};
    use std::collections::HashMap;

    type Host = Box<dyn FnMut(&str, &Value) -> HostResult>;

    /// Answers every host call of a run from `host` and keeps the events.
    struct TestIo {
        events: Vec<KernelEvent>,
        calls: HashMap<u32, (String, Value)>,
        started: Vec<(String, Value)>,
        host: Host,
    }
    impl TestIo {
        fn new(host: impl FnMut(&str, &Value) -> HostResult + 'static) -> Self {
            Self {
                events: Vec::new(),
                calls: HashMap::new(),
                started: Vec::new(),
                host: Box::new(host),
            }
        }
        fn quiet() -> Self {
            Self::new(|function, _| HostResult::Err {
                exc_type: "RuntimeError".into(),
                message: format!("unexpected host call {function}"),
            })
        }
    }
    impl KernelIo for TestIo {
        fn emit(&mut self, event: KernelEvent) -> io::Result<()> {
            if let KernelEvent::CallStarted {
                call_id,
                function,
                kwargs,
                ..
            } = &event
            {
                self.calls
                    .insert(*call_id, (function.clone(), kwargs.clone()));
                self.started.push((function.clone(), kwargs.clone()));
            }
            self.events.push(event);
            Ok(())
        }
        fn recv(&mut self) -> io::Result<KernelCommand> {
            match self.events.last().cloned() {
                Some(KernelEvent::NeedResults {
                    run_id,
                    pending,
                }) => {
                    let mut results = Vec::new();
                    for id in pending {
                        let (function, kwargs) = self.calls.remove(&id).expect("a started call");
                        results.push((id, (self.host)(&function, &kwargs)));
                    }
                    Ok(KernelCommand::Results {
                        run_id,
                        results,
                    })
                }
                Some(KernelEvent::SyncCall {
                    call_id,
                    function,
                    args,
                    ..
                }) => Ok(KernelCommand::SyncResult {
                    call_id,
                    result: (self.host)(&function, &args),
                }),
                other => Err(io::Error::other(format!("unexpected wait after {other:?}"))),
            }
        }
    }

    fn test_kernel(sources: &'static FacadeSources) -> Kernel {
        let mut kernel = Kernel::new(Box::new(FakeOs::default()));
        kernel.facade_sources = sources;
        kernel
    }
    fn offered(roots: &[&str]) -> GlobalBinding {
        GlobalBinding {
            name: FACADES_GLOBAL.into(),
            kind: GlobalKind::Json(json!(roots)),
        }
    }
    fn host(name: &str) -> GlobalBinding {
        GlobalBinding {
            name: name.into(),
            kind: GlobalKind::AsyncFn,
        }
    }
    fn with_hosts(roots: &[&str]) -> Vec<GlobalBinding> {
        vec![
            offered(roots),
            host("chrome"),
            host("_refact_desktop"),
            host("_refact_feeds"),
            host("_refact_show"),
        ]
    }
    /// Runs `code` and returns its terminal event.
    fn run(
        kernel: &mut Kernel,
        io: &mut TestIo,
        code: &str,
        globals: Vec<GlobalBinding>,
    ) -> KernelEvent {
        io.events.clear();
        io.started.clear();
        kernel
            .handle(
                KernelCommand::Feed {
                    run_id: "run".into(),
                    code: code.into(),
                    globals,
                    limits: RunLimits::default(),
                },
                io,
            )
            .unwrap();
        io.events
            .iter()
            .rev()
            .find(|event| {
                matches!(
                    event,
                    KernelEvent::Completed { .. }
                        | KernelEvent::CompletedJson { .. }
                        | KernelEvent::Raised { .. }
                        | KernelEvent::LimitExceeded { .. }
                        | KernelEvent::Cancelled { .. }
                )
            })
            .cloned()
            .expect("a terminal event")
    }
    fn value(event: KernelEvent) -> Value {
        match event {
            KernelEvent::Completed {
                value, ..
            } => value,
            KernelEvent::CompletedJson {
                json, ..
            } => serde_json::from_str(&json).unwrap(),
            other => panic!("expected a value, got {other:?}"),
        }
    }
    fn raised(event: KernelEvent) -> (String, String) {
        match event {
            KernelEvent::Raised {
                exc_type,
                message,
                ..
            } => (exc_type, message),
            other => panic!("expected an exception, got {other:?}"),
        }
    }
    fn variables(kernel: &mut Kernel, io: &mut TestIo) -> Vec<(String, String)> {
        io.events.clear();
        kernel.handle(KernelCommand::Inspect, io).unwrap();
        match io.events.last() {
            Some(KernelEvent::Variables {
                items, ..
            }) => items
                .iter()
                .map(|item| (item.name.clone(), item.type_name.clone()))
                .collect(),
            other => panic!("expected variables, got {other:?}"),
        }
    }
    fn stdout(io: &TestIo) -> String {
        io.events
            .iter()
            .filter_map(|event| match event {
                KernelEvent::Stdout {
                    text, ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }
    /// Snapshots `kernel` and loads the snapshot into a fresh kernel.
    fn snapshot_restore(
        kernel: &mut Kernel,
        io: &mut TestIo,
        sources: &'static FacadeSources,
    ) -> Kernel {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("session.bin")
            .to_string_lossy()
            .into_owned();
        io.events.clear();
        kernel
            .handle(
                KernelCommand::Snapshot {
                    path: path.clone(),
                },
                io,
            )
            .unwrap();
        let Some(KernelEvent::SnapshotDone {
            sha256, ..
        }) = io.events.last().cloned()
        else {
            panic!("snapshot failed: {:?}", io.events.last())
        };
        let mut restored = test_kernel(sources);
        io.events.clear();
        restored
            .handle(
                KernelCommand::LoadSnapshot {
                    max_state_bytes: u64::MAX,
                    expected_sha256: sha256,
                    path,
                },
                io,
            )
            .unwrap();
        assert!(matches!(io.events.last(), Some(KernelEvent::Loaded)));
        restored
    }
    /// A chrome reply passing every requested step, with the data the embedded browser reads:
    /// a tab, a two-row table, single matches, and an input value echoing the request's fill.
    fn chrome_ok(request: &Value) -> HostResult {
        let mut typed = json!("0");
        let mut steps = Vec::new();
        for (index, step) in request["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let data = match step["action"].as_str().unwrap_or_default() {
                "open_tab" => json!({"tab_id": "t"}),
                "extract_table" => {
                    json!({"rows": [["ID", "State"], ["1", "Failed"], ["2", "Failed"]], "total_rows": 3})
                }
                "count" => json!({"count": 1}),
                "fill" => {
                    typed = step["text"].clone();
                    json!({})
                }
                "input_value" => json!({"value": typed.clone()}),
                _ => json!({}),
            };
            steps.push(json!({"step_index": index, "ok": true, "summary": "ok", "data": data}));
        }
        HostResult::Ok(json!({"ok": true, "images": [], "text": "{}", "data": {
            "tool": "chrome", "ok": true, "steps": steps,
            "identity": {"runtime_id": "r", "tab_id": "t", "session": "shared_default"},
        }}))
    }
    fn lost_transport() -> HostResult {
        HostResult::Err {
            exc_type: "RuntimeError".into(),
            message: "connection to the browser was lost".into(),
        }
    }

    const TEST_BROWSER: &str = r#"# @help browser
# Test browser namespace.
# Second overview line.
# @help browser.open(url) -> record
# Opens url through chrome.
try:
    _rf_browser_loads = _rf_browser_loads + 1
except NameError:
    _rf_browser_loads = 1


class _RfTestBrowser:
    async def open(self, url):
        return _rf_record(await chrome(request={"url": url}))


def _rf_browser_root():
    return _RfTestBrowser()
"#;
    const TEST_DESKTOP: &str = r#"# @help desktop
# Test desktop namespace.
class _RfTestDesktop:
    pass


def _rf_desktop_root():
    return _RfTestDesktop()
"#;
    const TEST_FEEDS: &str = r#"# @help feeds
# Test feeds namespace.
class _RfTestFeeds:
    async def subscribe(self, *sources, **options):
        return _rf_record(await _refact_feeds(op="subscribe", args={"sources": list(sources), "options": options}))


def _rf_feeds_root():
    return _RfTestFeeds()
"#;
    static TEST_SOURCES: FacadeSources = FacadeSources {
        common: EMBEDDED_FACADES.common,
        facades: [TEST_BROWSER, TEST_DESKTOP, TEST_FEEDS],
    };
    static CHANGED_SOURCES: FacadeSources = FacadeSources {
        common: EMBEDDED_FACADES.common,
        facades: [
            r#"try:
    _rf_browser_loads = _rf_browser_loads + 1
except NameError:
    _rf_browser_loads = 1


class _RfTestBrowserTwo:
    pass


def _rf_browser_root():
    return _RfTestBrowserTwo()
"#,
            TEST_DESKTOP,
            TEST_FEEDS,
        ],
    };
    static BROKEN_SOURCES: FacadeSources = FacadeSources {
        common: EMBEDDED_FACADES.common,
        facades: [
            "raise RuntimeError('broken namespace file')\n",
            r#"def _rf_desktop_root():
    raise ValueError('no desktop root')
"#,
            TEST_FEEDS,
        ],
    };

    #[test]
    fn help_entries_follow_the_comment_convention() {
        let entries = help_entries(
            "# @help feeds\n# Subscriptions.\n#\n#   indented example\nx = 1\n# not help\n    # @help async feeds.subscribe(*sources, name=None) -> Subscription\n    # Registers.\n    def f(): pass\n# @help\n# @help feeds.topic\n",
        );
        let keys: Vec<&str> = entries.iter().map(|entry| entry.key.as_str()).collect();
        assert_eq!(keys, ["feeds", "feeds.subscribe", "feeds.topic"]);
        assert_eq!(entries[0].body, "Subscriptions.\n\n  indented example");
        assert_eq!(
            entries[1].header,
            "async feeds.subscribe(*sources, name=None) -> Subscription"
        );
        assert_eq!(entries[1].body, "Registers.");
        assert_eq!(entries[2].body, "");
    }

    #[test]
    fn a_timeout_the_script_did_not_catch_is_not_a_compute_limit() {
        let mut kernel = test_kernel(&TEST_SOURCES);
        let mut io = TestIo::new(|_, _| HostResult::Err {
            exc_type: "TimeoutError".into(),
            message: "until= did not hold within 3.0s".into(),
        });
        let (exc_type, message) = raised(run(
            &mut kernel,
            &mut io,
            "kept = 1\nawait chrome(request={})",
            vec![host("chrome")],
        ));
        assert_eq!(exc_type, "TimeoutError");
        assert!(message.contains("until= did not hold"), "{message}");
        let (exc_type, _) = raised(run(
            &mut kernel,
            &mut io,
            "raise TimeoutError('slow')",
            vec![],
        ));
        assert_eq!(exc_type, "TimeoutError");
        assert!(variables(&mut kernel, &mut io)
            .iter()
            .any(|(name, _)| name == "kept"));

        io.events.clear();
        kernel
            .handle(
                KernelCommand::Feed {
                    run_id: "run".into(),
                    code: "while True:\n    pass".into(),
                    globals: vec![],
                    limits: RunLimits {
                        max_compute_ms: 50,
                        ..RunLimits::default()
                    },
                },
                &mut io,
            )
            .unwrap();
        assert!(
            io.events.iter().any(|event| matches!(
                event,
                KernelEvent::LimitExceeded {
                    kind: LimitKind::Compute,
                    ..
                }
            )),
            "{:?}",
            io.events
        );
        assert!(is_time_limit(
            ExcType::TimeoutError,
            Some("turn time limit exceeded: 2s > 1s")
        ));
        assert!(!is_time_limit(ExcType::TimeoutError, None));
        assert!(!is_time_limit(
            ExcType::MemoryError,
            Some("feed time limit exceeded: 2s > 1s")
        ));
    }

    #[test]
    fn members_documented_inside_another_entry_point_there() {
        let help: [Vec<HelpEntry>; 3] = [
            help_entries(
                "# @help browser\n# Pages; see open().\n# @help browser.open(url) -> Page\n# Opens a tab; reopen(url) reuses one.\n# @help browser.frame\n# frame.ask(question) asks a model.\n",
            ),
            Vec::new(),
            Vec::new(),
        ];
        let all = ["browser", "desktop", "feeds"];
        let reopen = facade_help_in(&help, &all, "browser.reopen").unwrap();
        assert!(
            reopen.starts_with("browser.reopen has no entry of its own; help('browser.open')"),
            "{reopen}"
        );
        assert!(reopen.contains("reuses one"), "{reopen}");
        let ask = facade_help_in(&help, &all, "browser.frame.ask?").unwrap();
        assert!(ask.contains("help('browser.frame')"), "{ask}");
        // `open(` is not a call of `pen()`.
        assert_eq!(facade_help_in(&help, &all, "browser.pen"), None);
        assert_eq!(facade_help_in(&help, &all, "browser.missing"), None);

        let help = embedded_help();
        for name in [
            "desktop.resume",
            "desktop.receipt",
            "desktop.all_of",
            "desktop.not_",
            "desktop.display",
            "desktop.kill",
            "desktop.minimize",
            "desktop.resize",
            "desktop.first",
            "desktop.closed",
            "desktop.visible",
            "desktop.frame.ask",
            "desktop.mouse.down",
            "desktop.snapshot.find_all",
            "desktop.point.double_click",
        ] {
            assert!(facade_help_in(help, &all, name).is_some(), "{name}");
        }
        // Methods of other objects, a group's non-member and a missing group are not described.
        for name in [
            "desktop.llm",
            "desktop.up",
            "desktop.down",
            "desktop.next",
            "desktop.write",
            "desktop.show",
            "desktop.dict",
            "desktop.frame.button",
            "desktop.frame.capture",
            "desktop.frame.llm",
            "desktop.keyboard.status",
            "desktop.click.click",
            "desktop.bogus.click",
        ] {
            assert_eq!(facade_help_in(help, &all, name), None, "{name}");
        }
        let table = facade_help_in(help, &all, "desktop.table").unwrap();
        assert!(table.starts_with("desktop.table(name=None"), "{table}");
        assert!(table.contains("table.rows(columns="), "{table}");
    }

    #[test]
    fn facade_help_answers_only_offered_roots() {
        let help: [Vec<HelpEntry>; 3] = [
            help_entries("# @help browser\n# Pages as objects.\n# More.\n# @help browser.open(url) -> Page\n# Opens a tab.\n# @help browser.network.requests(pattern) -> list\n# Lists requests.\n"),
            Vec::new(),
            help_entries("# @help feeds.subscribe(*sources)\n# Registers.\n"),
        ];
        let all = ["browser", "desktop", "feeds"];
        let overview = facade_help_in(&help, &all, "browser").unwrap();
        assert!(
            overview.starts_with("Pages as objects.\nMore."),
            "{overview}"
        );
        assert!(
            overview.contains("\nbrowser.open(url) -> Page"),
            "{overview}"
        );
        // Deeper members are summarized under their group rather than listed at the root.
        assert!(
            overview.contains("\nbrowser.network.*  (1 under help('browser.network'))"),
            "{overview}"
        );
        assert!(!overview.contains("requests(pattern)"), "{overview}");
        assert_eq!(
            facade_help_in(&help, &all, "browser.open").as_deref(),
            Some("browser.open(url) -> Page\nOpens a tab.")
        );
        assert_eq!(
            facade_help_in(&help, &all, "browser.open?").as_deref(),
            Some("browser.open(url) -> Page")
        );
        assert_eq!(
            facade_help_in(&help, &all, "browser?").as_deref(),
            Some("Pages as objects.")
        );
        let group = facade_help_in(&help, &all, "browser.network").unwrap();
        assert!(
            group.contains("browser.network.requests(pattern) -> list"),
            "{group}"
        );
        assert_eq!(facade_help_in(&help, &all, "browser.missing"), None);
        assert_eq!(facade_help_in(&help, &all, "browser.missing?"), None);
        assert_eq!(facade_help_in(&help, &["feeds"], "browser"), None);
        assert_eq!(facade_help_in(&help, &all, "git"), None);
        let undocumented = facade_help_in(&help, &all, "desktop").unwrap();
        assert!(
            undocumented.contains("built-in namespace"),
            "{undocumented}"
        );
        let feeds = facade_help_in(&help, &all, "feeds").unwrap();
        assert!(feeds.contains("feeds.subscribe(*sources)"), "{feeds}");
    }

    #[test]
    fn offered_roots_follow_load_order_and_ignore_unknown_names() {
        let globals = vec![GlobalBinding {
            name: FACADES_GLOBAL.into(),
            kind: GlobalKind::Json(json!(["feeds", "nope", "browser"])),
        }];
        assert_eq!(active_facades(&globals), vec![0, 2]);
        assert!(active_facades(&[]).is_empty());
        assert_eq!(run_prelude(&[], &[]), PRELUDE);
        let prelude = run_prelude(&[0, 2], &[2]);
        assert!(prelude.starts_with(PRELUDE), "{prelude}");
        assert!(
            prelude.contains("\n    browser = _rf_root_browser\n")
                && prelude.contains("\n    feeds = _rf_root_feeds\n"),
            "{prelude}"
        );
        // Only a root the code names moves a saved value to a spare name.
        assert!(
            prelude.contains("\n        feeds_5 = _rf_was\n") && !prelude.contains("browser_ = "),
            "{prelude}"
        );
        assert_eq!(FACADE_ROOTS[FEEDS_FACADE], "feeds");
        for (code, named) in [
            ("page = await browser.open(url)", true),
            ("print(feeds)", true),
            ("# uses feeds", true),
            ("x = my_browser", false),
            ("page.browser", false),
            ("browsers = 1", false),
            ("_rf_browser_loads", false),
        ] {
            let root = if code.contains("feeds") {
                "feeds"
            } else {
                "browser"
            };
            assert_eq!(names_identifier(code, root), named, "{code}");
        }
    }

    #[test]
    fn unnamed_namespaces_stay_unloaded() {
        let loaded = |kernel: &Kernel, name: &str| {
            kernel
                .repl
                .as_ref()
                .is_some_and(|repl| repl.has_function(name))
        };
        let mut kernel = test_kernel(&TEST_SOURCES);
        let mut io = TestIo::quiet();
        let all = ["browser", "desktop", "feeds"];
        assert_eq!(
            value(run(&mut kernel, &mut io, "x = 1\nx", with_hosts(&all))),
            json!(1)
        );
        for name in ["_rf_active", "_rf_browser_root", "_rf_feeds_root"] {
            assert!(!loaded(&kernel, name), "{name}");
        }
        let (exc_type, _) = raised(run(&mut kernel, &mut io, "browser", vec![host("chrome")]));
        assert_eq!(exc_type, "NameError");
        // Naming one root loads it, with feeds for its watches, and leaves desktop unloaded.
        let named = run(
            &mut kernel,
            &mut io,
            "[type(browser).__name__, len(_rf_facades)]",
            with_hosts(&all),
        );
        assert_eq!(value(named), json!(["_RfTestBrowser", 3]));
        assert!(loaded(&kernel, "_rf_feeds_root"));
        assert!(!loaded(&kernel, "_rf_desktop_root"));
        let later = run(
            &mut kernel,
            &mut io,
            "[type(browser).__name__, type(feeds).__name__]",
            with_hosts(&all),
        );
        assert_eq!(value(later), json!(["_RfTestBrowser", "_RfTestFeeds"]));
        assert!(!loaded(&kernel, "_rf_desktop_root"));
        // A private name loads what it belongs to: the helpers alone, or its namespace.
        let mut fresh = test_kernel(&TEST_SOURCES);
        let helpers = run(
            &mut fresh,
            &mut io,
            "_rf_plain(_rf_record({'a': [1]}))",
            with_hosts(&all),
        );
        assert_eq!(value(helpers), json!({"a": [1]}));
        assert!(!loaded(&fresh, "_rf_browser_root"));
        let private = run(
            &mut fresh,
            &mut io,
            "type(_rf_root_desktop).__name__",
            with_hosts(&all),
        );
        assert_eq!(value(private), json!("_RfTestDesktop"));
        assert!(!loaded(&fresh, "_rf_browser_root"));
        assert!(names_facade("_rf_desktop_root()", "desktop"));
        assert!(!names_facade("_rf_facades", "feeds"));
    }

    #[test]
    fn offered_namespaces_load_once_and_rebind_every_run() {
        let mut kernel = test_kernel(&TEST_SOURCES);
        let mut io = TestIo::quiet();
        let first = run(
            &mut kernel,
            &mut io,
            "[type(browser).__name__, type(feeds).__name__, _rf_browser_loads]",
            with_hosts(&["browser", "feeds"]),
        );
        assert_eq!(value(first), json!(["_RfTestBrowser", "_RfTestFeeds", 1]));
        let second = run(
            &mut kernel,
            &mut io,
            "[_rf_browser_loads, browser is _rf_root_browser, _rf_active('feeds'), _rf_active('desktop')]",
            with_hosts(&["browser", "feeds"]),
        );
        assert_eq!(value(second), json!([1, true, true, false]));
        let (exc_type, _) = raised(run(
            &mut kernel,
            &mut io,
            "desktop",
            with_hosts(&["browser", "feeds"]),
        ));
        assert_eq!(exc_type, "NameError");
    }

    #[test]
    fn namespace_methods_reach_the_current_host_bindings() {
        let mut kernel = test_kernel(&TEST_SOURCES);
        let mut io = TestIo::new(|function, kwargs| match function {
            "chrome" => HostResult::Ok(json!({"case": "done", "value": {"id": 7}, "echo": kwargs})),
            "_refact_feeds" => HostResult::Ok(json!({"id": "sub-1", "status": "armed"})),
            other => HostResult::Err {
                exc_type: "RuntimeError".into(),
                message: format!("unexpected {other}"),
            },
        });
        let code = "r = await browser.open('https://example.test')\ns = await feeds.subscribe({'domain': 'timer', 'target': {}, 'kind': 'tick', 'options': {}}, name='t')\n[r.case, r.value.id, r['echo']['request']['url'], s.id, s.status, r.error]";
        let result = run(
            &mut kernel,
            &mut io,
            code,
            with_hosts(&["browser", "feeds"]),
        );
        assert_eq!(
            value(result),
            json!(["done", 7, "https://example.test", "sub-1", "armed", null])
        );
        assert_eq!(io.started[0].0, "chrome");
        assert_eq!(io.started[1].0, "_refact_feeds");
        assert_eq!(io.started[1].1["op"], "subscribe");
        assert_eq!(io.started[1].1["args"]["options"], json!({"name": "t"}));
    }

    #[test]
    fn sessions_without_offered_namespaces_are_unchanged() {
        let mut kernel = test_kernel(&TEST_SOURCES);
        let mut io = TestIo::quiet();
        for name in ["browser", "_rf_record", "_rf_facades"] {
            let (exc_type, _) = raised(run(&mut kernel, &mut io, name, vec![host("chrome")]));
            assert_eq!(exc_type, "NameError", "{name}");
        }
        let bound = run(
            &mut kernel,
            &mut io,
            "browser = 1\nfeeds = [2]\n[browser, feeds]",
            vec![host("chrome")],
        );
        assert_eq!(value(bound), json!([1, [2]]));
        let mut names: Vec<String> = variables(&mut kernel, &mut io)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        names.sort();
        assert_eq!(names, ["browser", "feeds"]);
    }

    #[test]
    fn offered_roots_are_hidden_and_reserved() {
        let mut kernel = test_kernel(&TEST_SOURCES);
        let mut io = TestIo::quiet();
        value(run(
            &mut kernel,
            &mut io,
            "page = browser\n1",
            with_hosts(&["browser", "desktop", "feeds"]),
        ));
        assert_eq!(
            variables(&mut kernel, &mut io),
            vec![("page".to_string(), "_RfTestBrowser".to_string())]
        );
        let (exc_type, message) = raised(run(
            &mut kernel,
            &mut io,
            "feeds = []",
            with_hosts(&["browser", "desktop", "feeds"]),
        ));
        assert_eq!(exc_type, "SyntaxError");
        assert!(message.contains("built-in namespace"), "{message}");
        assert!(message.contains("'feeds_'"), "{message}");
        let kept = run(
            &mut kernel,
            &mut io,
            "type(feeds).__name__",
            with_hosts(&["browser", "desktop", "feeds"]),
        );
        assert_eq!(value(kept), json!("_RfTestFeeds"));
    }

    #[test]
    fn withdrawn_namespaces_read_as_not_offered() {
        let mut kernel = test_kernel(&TEST_SOURCES);
        let mut io = TestIo::quiet();
        value(run(
            &mut kernel,
            &mut io,
            "type(browser).__name__",
            with_hosts(&["browser", "feeds"]),
        ));
        let withdrawn = run(
            &mut kernel,
            &mut io,
            "[_rf_active('feeds'), _rf_active('browser'), _rf_facades]",
            vec![host("chrome")],
        );
        assert_eq!(value(withdrawn), json!([false, false, []]));
        let rebound = run(
            &mut kernel,
            &mut io,
            "feeds = 3\nfeeds",
            vec![host("chrome")],
        );
        assert_eq!(value(rebound), json!(3));
        // Still hidden: a root a script did not bind is not its variable.
        let names: Vec<String> = variables(&mut kernel, &mut io)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["feeds"]);
        // Offered again: the value saved meanwhile survives a load that does not name feeds
        // and a restore, then moves to a spare name once a script names feeds.
        let kept = run(
            &mut kernel,
            &mut io,
            "type(browser).__name__",
            with_hosts(&["browser", "feeds"]),
        );
        assert_eq!(value(kept), json!("_RfTestBrowser"));
        assert_eq!(stdout(&io), "");
        let mut restored = snapshot_restore(&mut kernel, &mut io, &TEST_SOURCES);
        let after = run(
            &mut restored,
            &mut io,
            "type(browser).__name__",
            with_hosts(&["browser", "feeds"]),
        );
        assert_eq!(value(after), json!("_RfTestBrowser"));
        assert_eq!(stdout(&io), "");
        assert_eq!(
            variables(&mut restored, &mut io),
            vec![("feeds".to_string(), "int".to_string())]
        );
        let moved = run(
            &mut restored,
            &mut io,
            "[type(feeds).__name__, feeds_, browser is _rf_root_browser]",
            with_hosts(&["browser", "feeds"]),
        );
        assert_eq!(value(moved), json!(["_RfTestFeeds", 3, true]));
        assert!(stdout(&io).contains("moved to 'feeds_'"), "{}", stdout(&io));
    }

    #[test]
    fn changed_sources_reload_and_failed_loads_retry() {
        let mut kernel = test_kernel(&TEST_SOURCES);
        let mut io = TestIo::quiet();
        value(run(
            &mut kernel,
            &mut io,
            "type(browser).__name__",
            with_hosts(&["browser"]),
        ));
        kernel.facade_sources = &CHANGED_SOURCES;
        kernel.facade_markers = None;
        let changed = run(
            &mut kernel,
            &mut io,
            "[type(browser).__name__, _rf_browser_loads]",
            with_hosts(&["browser"]),
        );
        assert_eq!(value(changed), json!(["_RfTestBrowserTwo", 2]));
        kernel.facade_sources = &BROKEN_SOURCES;
        kernel.facade_markers = None;
        for _ in 0..2 {
            let (exc_type, message) = raised(run(
                &mut kernel,
                &mut io,
                "print(browser)",
                with_hosts(&["browser"]),
            ));
            assert_eq!(exc_type, "RuntimeError");
            assert!(
                message.contains("built-in namespace setup failed (browser)"),
                "{message}"
            );
            assert!(message.contains("broken namespace file"), "{message}");
            assert!(!io
                .events
                .iter()
                .any(|event| matches!(event, KernelEvent::Stdout { .. })));
        }
        for _ in 0..2 {
            let (exc_type, message) = raised(run(
                &mut kernel,
                &mut io,
                "desktop",
                with_hosts(&["desktop"]),
            ));
            assert_eq!(exc_type, "ValueError");
            assert!(
                message.contains("(desktop)") && message.contains("no desktop root"),
                "{message}"
            );
        }
    }

    #[test]
    fn restored_sessions_keep_their_namespaces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("session.bin")
            .to_string_lossy()
            .into_owned();
        let mut kernel = test_kernel(&TEST_SOURCES);
        let mut io = TestIo::quiet();
        value(run(
            &mut kernel,
            &mut io,
            "type(browser).__name__",
            with_hosts(&["browser"]),
        ));
        io.events.clear();
        kernel
            .handle(
                KernelCommand::Snapshot {
                    path: path.clone(),
                },
                &mut io,
            )
            .unwrap();
        let Some(KernelEvent::SnapshotDone {
            sha256, ..
        }) = io.events.last().cloned()
        else {
            panic!("snapshot failed: {:?}", io.events.last())
        };
        let mut restored = test_kernel(&TEST_SOURCES);
        io.events.clear();
        restored
            .handle(
                KernelCommand::LoadSnapshot {
                    max_state_bytes: u64::MAX,
                    expected_sha256: sha256,
                    path,
                },
                &mut io,
            )
            .unwrap();
        assert!(matches!(io.events.last(), Some(KernelEvent::Loaded)));
        let listed = variables(&mut restored, &mut io);
        assert!(
            !listed
                .iter()
                .any(|(name, _)| FACADE_ROOTS.contains(&name.as_str()) || name.starts_with('_')),
            "{listed:?}"
        );
        let after = run(
            &mut restored,
            &mut io,
            "[type(browser).__name__, _rf_browser_loads, browser is _rf_root_browser]",
            with_hosts(&["browser"]),
        );
        assert_eq!(value(after), json!(["_RfTestBrowser", 1, true]));
        // The restored root is still the session's own: rebound, nothing moved aside.
        assert_eq!(stdout(&io), "");
        assert!(variables(&mut restored, &mut io).is_empty());
    }

    #[test]
    fn common_records_wrap_and_unwrap_json() {
        let mut kernel = test_kernel(&TEST_SOURCES);
        let mut io = TestIo::new(|function, kwargs| match function {
            "_refact_show" => {
                HostResult::Ok(json!({"images": [{"index": 0, "image": kwargs["mime"]}]}))
            }
            other => HostResult::Err {
                exc_type: "RuntimeError".into(),
                message: format!("unexpected {other}"),
            },
        });
        let code = r#"assert type(feeds).__name__ == "_RfTestFeeds"
r = _rf_record({"case": "done", "value": {"filename": "a.csv"}, "items": [{"id": 1}, 2], "get": 5})
shown = await _rf_show("image/png", b"\x89PNG")
missing = None
try:
    r["status"]
except KeyError:
    missing = "KeyError"
[r.case, r.value.filename, r.items[0].id, r.items[1], r["get"], r.get("status", "-"), r.status, missing, "case" in r, list(r), r.to_dict() == _rf_plain(r), shown, _rf_source("browser", {"tab_id": "t"}, "response", {"status": "5xx", "method": None}), _rf_is_source({"domain": "x"})]"#;
        let result = run(&mut kernel, &mut io, code, with_hosts(&["feeds"]));
        assert_eq!(
            value(result),
            json!([
                "done", "a.csv", 1, 2, 5, "-", null, "KeyError", true,
                ["case", "value", "items", "get"], true, null,
                {"domain": "browser", "target": {"tab_id": "t"}, "kind": "response", "options": {"status": "5xx"}},
                false
            ])
        );
        assert_eq!(
            io.started[0].1,
            json!({"mime": "image/png", "data": "iVBORw=="})
        );
    }

    #[test]
    fn records_read_like_dicts() {
        let mut kernel = test_kernel(&TEST_SOURCES);
        let mut io = TestIo::quiet();
        let code = r#"r = _rf_record({"case": "done", "keys": 3, "value": {"n": 1}})
page = _rf_record({"items": [1, 2], "next": None})
bare = _rf_record({"a": 1})
values = r.values()
[r.keys(), values[0], values[1], values[2].n, [k for k, _ in r.items()], dict(bare.items()), r["keys"], page.items]"#;
        let result = run(&mut kernel, &mut io, code, with_hosts(&["feeds"]));
        assert_eq!(
            value(result),
            json!([
                ["case", "keys", "value"], "done", 3, 1, ["case", "keys", "value"], {"a": 1}, 3,
                [1, 2]
            ])
        );
    }

    #[test]
    fn embedded_desktop_root_watch_subscribes_to_desktop_wide_sources() {
        let mut kernel = test_kernel(&EMBEDDED_FACADES);
        let mut io = TestIo::new(|function, kwargs| {
            assert_eq!(function, "_refact_feeds", "{kwargs}");
            assert_eq!(kwargs["op"], "subscribe");
            HostResult::Ok(json!({"id": "feed-1", "state": "live"}))
        });
        let code = r#"for events in [[], ["window_opened"], ["focus"], ["dialog"], ["image"]]:
    await desktop.watch(*events)
await desktop.active().watch("value", "focus")
refused = []
for event in ["value", "appears", "disappears"]:
    try:
        await desktop.watch(event)
    except ValueError:
        refused.append(event)
refused"#;
        assert_eq!(
            value(run(
                &mut kernel,
                &mut io,
                code,
                with_hosts(&["desktop", "feeds"])
            )),
            json!(["value", "appears", "disappears"])
        );
        let shapes: Vec<Vec<Value>> = io
            .started
            .iter()
            .map(|(_, kwargs)| {
                let args = &kwargs["args"];
                assert_eq!(
                    (&args["scope"], &args["chat"], &args["model"]),
                    (&json!("run"), &json!("off"), &json!("off"))
                );
                args["sources"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|source| {
                        let target = &source["target"];
                        json!([
                            source["kind"],
                            target["scope"]["kind"],
                            target["path"].as_array().map_or(0, Vec::len),
                            source["options"]["focus"],
                        ])
                    })
                    .collect()
            })
            .collect();
        assert_eq!(
            shapes,
            [
                vec![json!(["changes", "windows", 0, null])],
                vec![json!(["changes", "windows", 0, null])],
                vec![json!(["changes", "active", 0, true])],
                vec![json!(["appears", "active", 1, null])],
                vec![json!(["image", "screen", 0, null])],
                // A window's own "value" watch is its content, apart from the focus.
                vec![
                    json!(["changes", "active", 0, null]),
                    json!(["changes", "active", 0, true])
                ],
            ]
        );
    }

    #[test]
    fn embedded_browser_does_not_replay_a_fill_after_an_unknown_effect() {
        let mut kernel = test_kernel(&EMBEDDED_FACADES);
        let mut io = TestIo::new(|function, kwargs| {
            assert_eq!(function, "chrome");
            let step = match kwargs["request"]["steps"][0]["action"].as_str().unwrap() {
                "open_tab" => json!({"step_index":0,"ok":true,"data":{"tab_id":"t"}}),
                "input_value" => json!({"step_index":0,"ok":true,"data":{"value":"previous"}}),
                "fill" => {
                    json!({"step_index":0,"ok":false,"summary":"select_option reply was lost","field_kind":"select","outcome":"effect_unknown"})
                }
                other => panic!("unexpected second action: {other}"),
            };
            HostResult::Ok(json!({"ok":step["ok"],"images":[],"text":"{}","data": {
                "tool":"chrome", "ok":step["ok"],"steps":[step], "identity":{"runtime_id":"r","tab_id":"t","session":"shared_default"}
            }}))
        });
        let code = r#"
page = await browser.new_tab()
try:
    await page.field("Country").set("AU")
    assert False, "unexpected success"
except RuntimeError:
    failed = await browser.last()
[failed.effect, failed.op]
"#;
        assert_eq!(
            value(run(&mut kernel, &mut io, code, with_hosts(&["browser"]))),
            json!(["effect_unknown", "set"])
        );
        assert_eq!(io.started.len(), 3);
    }

    #[test]
    fn embedded_browser_drives_tabs_waits_and_named_sessions_through_chrome() {
        let mut kernel = test_kernel(&EMBEDDED_FACADES);
        let mut io = TestIo::new(|function, kwargs| {
            assert_eq!(function, "chrome", "{kwargs}");
            let request = &kwargs["request"];
            let session = request["session"]
                .as_str()
                .unwrap_or("shared_default")
                .to_owned();
            let named = session == "qa";
            let identity = json!({
                "session": session,
                "session_id": request["expected_session_id"].clone(),
                "runtime_id": if named { "rt-q" } else { "rt-1" },
                "tab_id": request["target"]["id"].as_str().unwrap_or(if named { "q-tab" } else { "tab-9" }),
                "tab_name": null,
            });
            let step = |index: usize, data: Value| json!({"step_index": index, "ok": true, "summary": "ok", "data": data});
            let steps = match request["steps"][0]["action"].as_str().unwrap_or_default() {
                "open_tab" => vec![step(
                    0,
                    json!({"tab_id": if named { "q-tab" } else { "tab-9" }}),
                )],
                "click" => vec![
                    step(0, json!({})),
                    step(
                        1,
                        json!({"method": "POST", "url": "http://fixture/api/pay", "status": 503}),
                    ),
                ],
                "get_text" => vec![step(0, json!({"text": ""}))],
                "create_session" => vec![step(
                    0,
                    json!({"name": "qa", "session_id": "uuid-1", "runtime_id": "rt-q", "state": "ready"}),
                )],
                other => panic!("unexpected chrome action {other}: {request}"),
            };
            HostResult::Ok(json!({
                "ok": true, "text": "{}", "images": [],
                "data": {"tool": "chrome", "ok": true, "summary": "success", "completion": {},
                         "steps": steps, "identity": identity},
            }))
        });
        let code = r#"
page = await browser.open("http://fixture/", name="Fixture")
r = await page.button("Pay").click(until=page.response("**/api/pay", method="POST"), timeout=5)
status = await page.test_id("status").text_content()
qa = await browser.session("qa")
named = await qa.open("http://fixture/")
[page.tab_id, r.case, r.effect, r.value.status, status, qa.session_id, named.tab_id, named.runtime_id]
"#;
        let result = value(run(&mut kernel, &mut io, code, with_hosts(&["browser"])));
        assert_eq!(
            result,
            json!([
                "tab-9",
                "matched",
                "confirmed",
                503,
                "",
                "uuid-1",
                "q-tab",
                "rt-q"
            ])
        );
        let requests: Vec<Value> = io
            .started
            .iter()
            .map(|(_, kwargs)| kwargs["request"].clone())
            .collect();
        assert_eq!(
            requests[0]["steps"],
            json!([{"action": "open_tab", "url": "http://fixture/", "name": "Fixture"}])
        );
        assert_eq!(requests[0]["page_context"], "none");
        assert!(requests[0].get("target").is_none());
        assert_eq!(requests[1]["target"], json!({"type": "id", "id": "tab-9"}));
        assert_eq!(requests[1]["steps"][0]["action"], "click");
        assert_eq!(requests[1]["steps"][1]["action"], "wait_for_response");
        assert_eq!(requests[1]["steps"][1]["pattern"], "**/api/pay");
        assert_eq!(
            requests[3],
            json!({"steps": [{"action": "create_session", "name": "qa"}]})
        );
        assert_eq!(requests[4]["session"], "qa");
        assert_eq!(requests[4]["expected_session_id"], "uuid-1");
    }

    #[test]
    fn embedded_namespaces_load_alone_and_together_without_public_names() {
        for roots in [
            &["browser"][..],
            &["desktop"][..],
            &["feeds"][..],
            &["browser", "desktop", "feeds"][..],
        ] {
            let mut kernel = test_kernel(&EMBEDDED_FACADES);
            let mut io = TestIo::quiet();
            let code = format!(
                "[{}]",
                roots
                    .iter()
                    .map(|root| format!("type({root}).__name__"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let types = value(run(&mut kernel, &mut io, &code, with_hosts(roots)));
            for name in types.as_array().unwrap() {
                assert!(
                    name.as_str().is_some_and(|name| name.starts_with("_Rf")),
                    "{roots:?}: root class {name} must start with _Rf"
                );
            }
            let listed = variables(&mut kernel, &mut io);
            assert!(
                listed.is_empty(),
                "{roots:?}: a namespace file bound public names {listed:?}"
            );
            let again = run(&mut kernel, &mut io, "1", with_hosts(roots));
            assert_eq!(value(again), json!(1), "{roots:?}");
        }
    }

    #[test]
    fn embedded_namespaces_document_their_roots() {
        for (i, root) in FACADE_ROOTS.iter().enumerate() {
            assert!(
                embedded_help()[i].iter().any(|entry| entry.key == *root),
                "facades/{root}.py has no `# @help {root}` entry"
            );
            assert!(facade_help(&FACADE_ROOTS, root).is_some());
            assert_eq!(facade_help(&[], root), None);
        }
    }

    #[test]
    fn values_saved_under_namespace_names_are_kept_or_moved_never_replaced() {
        let mut kernel = test_kernel(&TEST_SOURCES);
        let mut io = TestIo::quiet();
        let all = ["browser", "desktop", "feeds"];
        let saved = run(
            &mut kernel,
            &mut io,
            "feeds = [1]\nfeeds",
            vec![host("chrome")],
        );
        assert_eq!(value(saved), json!([1]));
        // browser loads feeds for its watches; a script that does not name feeds keeps the value.
        let implicit = run(
            &mut kernel,
            &mut io,
            "type(browser).__name__",
            with_hosts(&all),
        );
        assert_eq!(value(implicit), json!("_RfTestBrowser"));
        assert_eq!(stdout(&io), "");
        assert!(kernel
            .repl
            .as_ref()
            .is_some_and(|repl| repl.has_function("_rf_feeds_root")));
        let listed = variables(&mut kernel, &mut io);
        assert!(
            listed.contains(&("feeds".to_string(), "list".to_string())),
            "{listed:?}"
        );
        let private = run(
            &mut kernel,
            &mut io,
            "type(_rf_root_feeds).__name__",
            with_hosts(&all),
        );
        assert_eq!(value(private), json!("_RfTestFeeds"));
        assert_eq!(stdout(&io), "");
        // A script that names feeds gets the namespace; the value moves aside, with a note.
        let named = run(
            &mut kernel,
            &mut io,
            "[type(feeds).__name__, feeds_]",
            with_hosts(&all),
        );
        assert_eq!(value(named), json!(["_RfTestFeeds", [1]]));
        let note = stdout(&io);
        assert!(
            note.contains("'feeds' held a value") && note.contains("moved to 'feeds_'"),
            "{note}"
        );
        let again = run(
            &mut kernel,
            &mut io,
            "[type(feeds).__name__, feeds_]",
            with_hosts(&all),
        );
        assert_eq!(value(again), json!(["_RfTestFeeds", [1]]));
        assert_eq!(stdout(&io), "");
        // A taken spare name is skipped; with every spare taken the value stays where it is.
        let mut other = test_kernel(&TEST_SOURCES);
        value(run(
            &mut other,
            &mut io,
            "browser = 'mine'\nbrowser_ = 0\n1",
            vec![host("chrome")],
        ));
        let skipped = run(
            &mut other,
            &mut io,
            "[type(browser).__name__, browser_, browser_2]",
            with_hosts(&all),
        );
        assert_eq!(value(skipped), json!(["_RfTestBrowser", 0, "mine"]));
        assert!(
            stdout(&io).contains("moved to 'browser_2'"),
            "{}",
            stdout(&io)
        );
        let mut full = test_kernel(&TEST_SOURCES);
        value(run(
            &mut full,
            &mut io,
            "feeds = 'mine'\nfeeds_ = 1\nfeeds_2 = 2\nfeeds_3 = 3\nfeeds_4 = 4\nfeeds_5 = 5\n1",
            vec![host("chrome")],
        ));
        let kept = run(&mut full, &mut io, "feeds", with_hosts(&all));
        assert_eq!(value(kept), json!("mine"));
        assert!(stdout(&io).contains("so it was kept"), "{}", stdout(&io));
    }

    #[test]
    fn reloaded_namespaces_rebind_in_sessions_without_bound_records() {
        let mut kernel = test_kernel(&TEST_SOURCES);
        let mut io = TestIo::quiet();
        // As saved before the prelude recorded its bindings: the root name holds the root.
        value(run(
            &mut kernel,
            &mut io,
            "_rf_bound = {}\ntype(browser).__name__",
            with_hosts(&["browser"]),
        ));
        kernel.facade_sources = &CHANGED_SOURCES;
        kernel.facade_markers = None;
        let changed = run(
            &mut kernel,
            &mut io,
            "[type(browser).__name__, _rf_browser_loads]",
            with_hosts(&["browser"]),
        );
        assert_eq!(value(changed), json!(["_RfTestBrowserTwo", 2]));
        assert_eq!(stdout(&io), "");
        assert!(variables(&mut kernel, &mut io).is_empty());
    }

    #[test]
    fn embedded_browser_pages_until_exhaustion_but_rejects_partial_or_stalled_clicks() {
        for kind in ["rows", "click_each", "truncated", "stalled"] {
            let mut kernel = test_kernel(&EMBEDDED_FACADES);
            let mut page = 1;
            let mut io = TestIo::new(move |function, kwargs| {
                assert_eq!(function, "chrome");
                let request = &kwargs["request"];
                let HostResult::Ok(mut result) = chrome_ok(request) else {
                    unreachable!()
                };
                let data = &mut result["data"]["steps"][0]["data"];
                match request["steps"][0]["action"].as_str().unwrap() {
                    "extract_table" => {
                        let id = if kind == "stalled" { 1 } else { page };
                        *data = json!({"rows":[["ID","State"],[id.to_string(),"Ready"]],
                            "total_rows":if kind == "truncated" {3} else {2}});
                    }
                    "count" => data["count"] = json!(if page < 51 { 1 } else { 0 }),
                    "click" => {
                        assert_eq!(request["steps"][1]["state"], "detached");
                        page += 1;
                    }
                    "open_tab" => (),
                    other => panic!("unexpected action: {other}"),
                }
                HostResult::Ok(result)
            });
            let code = format!(
                r#"
page = await browser.new_tab()
table = page.table("Orders")
kind = "{kind}"
try:
    if kind == "rows":
        result = await table.rows(key="ID", all_pages=True, next="Next")
    else:
        result = await table.where(State="Failed").button("Retry").click_each(key="ID", all_pages=True, next="Next")
    answer = len(result)
except RuntimeError as error:
    answer = str(error).split(" [receipt")[0]
answer
"#
            );
            let expected = match kind {
                "rows" => json!(51),
                "click_each" => json!(0),
                "truncated" => json!("click_each: the table read was truncated"),
                _ => json!("click_each: the pager did not advance"),
            };
            assert_eq!(
                value(run(&mut kernel, &mut io, &code, with_hosts(&["browser"]))),
                expected,
                "{kind}"
            );
            let advances = io
                .started
                .iter()
                .filter(|(_, args)| args["request"]["steps"][0]["action"] == "click")
                .count();
            assert_eq!(
                advances,
                match kind {
                    "truncated" => 0,
                    "stalled" => 1,
                    _ => 50,
                }
            );
        }
    }

    #[test]
    fn embedded_race_preserves_the_click_when_wait_or_cleanup_fails() {
        for fail_at in ["next", "read", "stop", "subscribe"] {
            let mut kernel = test_kernel(&EMBEDDED_FACADES);
            let mut io = TestIo::new(move |function, kwargs| {
                if function == "chrome" {
                    return chrome_ok(&kwargs["request"]);
                }
                assert_eq!(function, "_refact_feeds");
                let op = kwargs["op"].as_str().unwrap();
                if op == fail_at || op == "stop" {
                    return HostResult::Err {
                        exc_type: "RuntimeError".into(),
                        message: format!("{op} budget exhausted"),
                    };
                }
                HostResult::Ok(match op {
                    "subscribe" => json!({"id":"s"}),
                    "next" => {
                        json!({"item":{"seq":1,"source_index":0,"observed_at_ms":10,"data":{"status":503}}})
                    }
                    "read" => json!({"items":[]}),
                    _ => panic!("unexpected feed call: {op}"),
                })
            });
            let code = r#"
page = await browser.new_tab()
previous = await page.button("First").click()
error = ""
try:
    result = await page.button("Pay").click(until={"declined": page.response("**/pay")})
    assert result.case == "declined"
except RuntimeError as exc:
    error = str(exc).split(" budget")[0]
last = await browser.last()
[last.id != previous.id, last.op, last.effect, last.delivery, error]
"#;
            let expected = match fail_at {
                "subscribe" => "not_dispatched",
                "stop" => "confirmed",
                _ => "delivered",
            };
            let error = if fail_at == "stop" { "" } else { fail_at };
            let result = run(
                &mut kernel,
                &mut io,
                code,
                with_hosts(&["browser", "feeds"]),
            );
            assert_eq!(
                value(result),
                json!([true, "click", expected, "feeds", error]),
                "{fail_at}"
            );
            let clicks = io
                .started
                .iter()
                .filter(|(_, args)| args["request"]["steps"][0]["action"] == "click")
                .count();
            assert_eq!(clicks, if fail_at == "subscribe" { 1 } else { 2 });
            if fail_at != "subscribe" {
                assert!(stdout(&io).contains("stop budget exhausted"));
            }
        }
    }

    #[test]
    fn embedded_browser_records_a_fresh_receipt_when_the_host_raises() {
        let mut kernel = test_kernel(&EMBEDDED_FACADES);
        let mut clicks = 0;
        let mut io = TestIo::new(move |function, kwargs| {
            assert_eq!(function, "chrome", "{kwargs}");
            let request = &kwargs["request"];
            if request["steps"][0]["action"] == "click" {
                clicks += 1;
                match clicks {
                    2 => return lost_transport(),
                    3 => {
                        return HostResult::Err {
                            exc_type: "PermissionError".into(),
                            message: "rejected by the user".into(),
                        }
                    }
                    _ => {}
                }
            }
            chrome_ok(request)
        });
        let code = r#"
page = await browser.new_tab()
first = await page.button("Pay").click()
out = [first.effect]
try:
    await page.button("Pay").click()
except RuntimeError as error:
    lost = await browser.last()
    out = out + [lost.id != first.id, lost.op, lost.effect, lost.evidence.host_error, "effect=effect_unknown" in str(error)]
try:
    await page.button("Pay").click()
except PermissionError as error:
    denied = await browser.last()
    out = out + [denied.id != lost.id, denied.effect, denied.evidence.host_error, "rejected by the user" in str(error)]
out
"#;
        assert_eq!(
            value(run(&mut kernel, &mut io, code, with_hosts(&["browser"]))),
            json!([
                "delivered",
                true,
                "click",
                "effect_unknown",
                "RuntimeError",
                true,
                true,
                "not_dispatched",
                "PermissionError",
                true
            ])
        );
        let sent = io
            .started
            .iter()
            .filter(|(_, kwargs)| kwargs["request"]["steps"][0]["action"] == "click")
            .count();
        assert_eq!(sent, 3, "every click is sent once, none replayed");
    }

    #[test]
    fn embedded_click_each_reports_only_receipts_of_its_own_rows() {
        let mut kernel = test_kernel(&EMBEDDED_FACADES);
        let mut clicks = 0;
        let mut io = TestIo::new(move |function, kwargs| {
            assert_eq!(function, "chrome", "{kwargs}");
            let request = &kwargs["request"];
            if request["steps"][0]["action"] == "click" {
                clicks += 1;
                if clicks == 3 {
                    return lost_transport();
                }
            }
            chrome_ok(request)
        });
        // until=navigation() without feeds raises before dispatch, so those rows record nothing.
        let code = r#"
page = await browser.new_tab()
failed = page.table("Orders").where(State="Failed")
before = await page.button("Pay").click()
unsupported = await failed.button("Retry").click_each(key="ID", until=page.navigation())
bulk = await failed.button("Retry").click_each(key="ID")
last = await browser.last()
[before.effect,
 [[r["ID"], r["case"], r["effect"], r["id"]] for r in unsupported],
 [[r["ID"], r["case"], r["effect"]] for r in bulk],
 bulk[0]["id"] != before.id, bulk[1]["id"] == last.id, bulk[1]["id"] != bulk[0]["id"],
 last.op, last.evidence.host_error]
"#;
        assert_eq!(
            value(run(&mut kernel, &mut io, code, with_hosts(&["browser"]))),
            json!([
                "delivered",
                [
                    ["1", "unknown", "effect_unknown", null],
                    ["2", "unknown", "effect_unknown", null]
                ],
                [
                    ["1", "delivered", "delivered"],
                    ["2", "unknown", "effect_unknown"]
                ],
                true,
                true,
                true,
                "click",
                "RuntimeError"
            ])
        );
        let sent = io
            .started
            .iter()
            .filter(|(_, kwargs)| kwargs["request"]["steps"][0]["action"] == "click")
            .count();
        assert_eq!(sent, 3, "no row is clicked twice");
    }

    #[test]
    fn embedded_upsert_keeps_an_unknown_write_effect_after_a_written_prefix() {
        let mut kernel = test_kernel(&EMBEDDED_FACADES);
        let mut fills = 0;
        let mut io = TestIo::new(move |function, kwargs| {
            assert_eq!(function, "chrome", "{kwargs}");
            let request = &kwargs["request"];
            if request["steps"][0]["action"] == "fill" {
                fills += 1;
                if fills == 2 {
                    return lost_transport();
                }
            }
            chrome_ok(request)
        });
        let code = r#"
page = await browser.new_tab()
try:
    await page.table("Orders").upsert([{"Order": "1", "Qty": "5"}, {"Order": "2", "Qty": "7"}], key="Order")
    out = ["unexpected success"]
except RuntimeError as error:
    r = await browser.last()
    out = [r.op, r.effect, r.value.changed, r.value.items[0].written, r.value.failed.Order,
           r.value.failed.column, r.evidence.failed_receipt is not None,
           "effect=effect_unknown" in str(error)]
out
"#;
        assert_eq!(
            value(run(&mut kernel, &mut io, code, with_hosts(&["browser"]))),
            json!([
                "upsert",
                "effect_unknown",
                ["1"],
                ["Qty"],
                "2",
                "Qty",
                true,
                true
            ])
        );
        let sent = io
            .started
            .iter()
            .filter(|(_, kwargs)| kwargs["request"]["steps"][0]["action"] == "fill")
            .count();
        assert_eq!(sent, 2, "the lost write is not replayed");
    }
}
