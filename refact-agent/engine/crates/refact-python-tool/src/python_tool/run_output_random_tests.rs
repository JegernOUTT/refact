//! Random scripts that write, move and delete, and the rows that tell what they did. `SEED`, `GAMES`
//! and `STEPS` in the environment play others.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use monty_types::{MkdirCallArgs, OsFunctionCall, PathStringDataArgs, RenameCallArgs};
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use refact_python_kernel::hostfs::{HostFs, HostFsConfig};
use refact_python_kernel::kernel::OsBackend;
use refact_python_kernel::protocol::KernelEvent;
use serde_json::Value;

use super::FileRecord;
use crate::tools::tool_python::is_write;

/// The text of every file by its name.
type Files = BTreeMap<String, String>;

struct Script {
    root: PathBuf,
    fs: HostFs,
    record: FileRecord,
    steps: Vec<String>,
}

impl Script {
    fn at(&self, name: &str) -> String {
        let path = self.root.join(name.split('/').collect::<PathBuf>());
        path.to_str().unwrap().to_owned()
    }

    fn tree(&self) -> (Files, Vec<String>) {
        let (mut files, mut folders) = (Files::new(), Vec::new());
        let mut pending = vec![self.root.clone()];
        while let Some(folder) = pending.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                let name = named(&self.root, path.to_str().unwrap());
                if path.is_dir() {
                    folders.push(name);
                    pending.push(path);
                } else {
                    files.insert(name, std::fs::read_to_string(&path).unwrap());
                }
            }
        }
        folders.sort();
        (files, folders)
    }

    fn run(&mut self, step: String, call: OsFunctionCall) {
        let failed = self.fs.handle(call).is_err();
        self.steps
            .push(if failed { step + " (fails)" } else { step });
        for event in self.fs.take_events() {
            match event {
                KernelEvent::Renamed {
                    src,
                    dst,
                    ..
                } => self.record.renamed(src, dst),
                KernelEvent::WriteCapture {
                    path,
                    original,
                    ..
                } => self.record.captured(path, original),
                KernelEvent::Fs {
                    op,
                    path,
                    bytes,
                    ..
                } if is_write(&op) => self.record.wrote(&op, path, bytes),
                _ => {}
            }
        }
    }

    fn write(&mut self, name: &str) {
        let text = format!("new {}\n", self.steps.len());
        let call = OsFunctionCall::WriteText(PathStringDataArgs {
            path: self.at(name).as_str().into(),
            data: text.as_str().into(),
        });
        self.run(format!("write {name}"), call);
    }

    fn rename(&mut self, from: &str, to: &str) {
        let call = OsFunctionCall::Rename(RenameCallArgs {
            src: self.at(from).as_str().into(),
            dst: self.at(to).as_str().into(),
        });
        self.run(format!("mv {from} {to}"), call);
    }

    fn step(&mut self, random: &mut StdRng) {
        let (files, folders) = self.tree();
        let files: Vec<_> = files.into_keys().collect();
        let some = |names: &[String], random: &mut StdRng| names.choose(random).cloned();
        let name = *["a", "b", "d", "x", "t"].choose(random).unwrap();
        let place = random.gen_range(0..=folders.len());
        let place = folders.get(place).map(|folder| format!("{folder}/{name}"));
        let name = place.unwrap_or_else(|| name.to_owned());
        let is_folder = folders.contains(&name);
        let is_free = !is_folder && !files.contains(&name);
        match random.gen_range(0..12) {
            0 | 1 => {
                if let Some(file) = some(&files, random) {
                    self.write(&file);
                }
            }
            2 | 3 if !is_folder => self.write(&name),
            4 => {
                if let Some(file) = some(&files, random) {
                    let call = OsFunctionCall::Unlink(self.at(&file).as_str().into());
                    self.run(format!("rm {file}"), call);
                }
            }
            5 if is_free => {
                let call = OsFunctionCall::Mkdir(MkdirCallArgs {
                    path: self.at(&name).as_str().into(),
                    parents: false,
                    exist_ok: false,
                });
                self.run(format!("mkdir {name}"), call);
            }
            6 => {
                if let Some(folder) = some(&folders, random) {
                    let call = OsFunctionCall::Rmdir(self.at(&folder).as_str().into());
                    self.run(format!("rmdir {folder}"), call);
                }
            }
            7 | 8 => {
                let to = match random.gen_range(0..3) {
                    0 => some(&files, random).unwrap_or(name),
                    _ => name,
                };
                if let Some(from) = some(&files, random).filter(|from| *from != to) {
                    self.rename(&from, &to);
                }
            }
            _ => {
                let from = some(&folders, random);
                if let Some(from) = from.filter(|from| *from != name) {
                    self.rename(&from, &name);
                }
            }
        }
    }
}

fn named(root: &Path, path: &str) -> String {
    let name = Path::new(path).strip_prefix(root).unwrap();
    name.to_str().unwrap().replace('\\', "/")
}

/// What was there before the run, changed as the rows say, and where they leave open what is there.
fn told(before: &Files, rows: &[Value], root: &Path) -> Result<(Files, Vec<String>), String> {
    let name = |value: &Value| named(root, value.as_str().unwrap());
    let (mut folders, mut moved) = (BTreeMap::new(), BTreeMap::new());
    let (mut deleted, mut written) = (BTreeSet::new(), Files::new());
    for row in rows {
        let path = name(&row["path"]);
        let text = |key: &str| row["diffs"][0][key].as_str().unwrap_or_default().to_owned();
        let (removed, added) = (text("lines_remove"), text("lines_add"));
        let action = row["action"].as_str();
        if row["folder"] == true {
            folders.insert(path, name(&row["renamed_to"]));
            continue;
        }
        let was = before.get(&path);
        let is_same = action == Some("renamed") && removed.is_empty() && added.is_empty();
        if !matches!(action, None | Some("created")) && !is_same && was != Some(&removed) {
            return Err(format!(
                "{action:?} {path}: before it was {was:?}, not {removed:?}"
            ));
        }
        match action {
            Some("renamed") => {
                let text = if is_same { was.cloned() } else { Some(added) };
                let text = text.ok_or_else(|| format!("{path} was not there to be renamed"))?;
                moved.insert(path, (name(&row["renamed_to"]), text));
            }
            Some("deleted") => _ = deleted.insert(path),
            Some("created" | "modified") => _ = written.insert(path, added),
            Some(other) => return Err(format!("unknown action {other}")),
            // It is listed without a change, so it is there, wherever its folder went.
            None => _ = was.map(|text| moved.insert(path.clone(), (path, text.clone()))),
        }
    }
    let (mut after, mut open) = (Files::new(), Vec::new());
    for (path, text) in before {
        if deleted.contains(path) || moved.contains_key(path) {
            continue;
        }
        let with_folder = path.rmatch_indices('/').find_map(|(end, _)| {
            let folder = folders.get(&path[..end])?;
            Some(format!("{folder}{}", &path[end..]))
        });
        // Its folder has moved, and another file has its name: is it still in that folder?
        if written.contains_key(path) {
            open.extend(with_folder.clone());
        }
        after.insert(with_folder.unwrap_or_else(|| path.clone()), text.clone());
    }
    for (now, text) in moved.into_values() {
        let is_told = written.contains_key(&now) || open.contains(&now);
        if after.insert(now.clone(), text).is_some() && !is_told {
            return Err(format!("no row says that {now} was replaced"));
        }
        open.retain(|path| *path != now);
    }
    open.retain(|path| !written.contains_key(path));
    after.extend(written);
    Ok((after, open))
}

async fn play(seed: u64, longest: u64) -> Result<(), String> {
    let mut random = StdRng::seed_from_u64(seed);
    let temp = tempfile::tempdir().unwrap();
    let folder = dunce::canonicalize(temp.path()).unwrap();
    let [root, captures] = ["project", "captures"].map(|name| folder.join(name));
    std::fs::create_dir_all(&root).unwrap();
    for name in ["a/x", "a/s/y", "b/x", "c", "e/x"] {
        if random.gen_ratio(3, 4) {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("old {name}\n")).unwrap();
        }
    }
    let config = HostFsConfig {
        project_root: root.clone(),
        capture_dir: Some(captures),
        ..Default::default()
    };
    let mut script = Script {
        fs: HostFs::new(config),
        root,
        record: FileRecord::default(),
        steps: Vec::new(),
    };
    let (before, _) = script.tree();
    for _ in 0..random.gen_range(1..=longest) {
        script.step(&mut random);
    }
    let (after, _) = script.tree();
    let files = script.record.files(temp.path(), usize::MAX, |_| true);
    let (rows, _) = files.await.unwrap();
    let told = told(&before, &rows, &script.root).map(|(mut told, open)| {
        for path in open {
            match after.get(&path) {
                Some(text) => told.insert(path, text.clone()),
                None => told.remove(&path),
            };
        }
        told
    });
    if told.as_ref() == Ok(&after) {
        return Ok(());
    }
    let rows = rows.iter().map(|row| {
        let to = row["renamed_to"].as_str();
        let to = to.map_or(String::new(), |to| {
            format!(" to {}", named(&script.root, to))
        });
        let path = named(&script.root, row["path"].as_str().unwrap());
        format!("{} {path}{to}", row["action"])
    });
    Err(format!(
        "SEED={seed}: {}\n  before: {:?}\n  rows: {}\n  told: {told:?}\n  true: {after:?}",
        script.steps.join(", "),
        before.keys().collect::<Vec<_>>(),
        rows.collect::<Vec<_>>().join(", "),
    ))
}

#[tokio::test]
async fn whatever_a_script_does_to_files_is_told() {
    let number = |name: &str, default: u64| match std::env::var(name) {
        Ok(number) => number.parse().unwrap(),
        Err(_) => default,
    };
    let (from, games, longest) = (number("SEED", 0), number("GAMES", 400), number("STEPS", 6));
    let mut wrong = Vec::new();
    for seed in from..from + games {
        wrong.extend(play(seed, longest).await.err());
    }
    let first = wrong.iter().take(5).cloned().collect::<Vec<_>>().join("\n");
    assert!(
        wrong.is_empty(),
        "{} of {games} are told wrong:\n{first}",
        wrong.len()
    );
}
