use super::super::bounded::run;
use super::*;
use crate::testing::{TempFolder, PROJECT};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn session(chat: &str) -> SessionId {
    SessionId::new(chat, PROJECT).unwrap()
}

fn up_to(message: &str) -> Seen {
    Seen {
        messages: vec![message.to_owned()],
        ..Seen::default()
    }
}

fn files(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        if entry.path().is_dir() {
            found.extend(files(&entry.path()));
        } else {
            found.push(entry.path());
        }
    }
    found
}

#[test]
fn each_client_and_session_has_a_note_of_its_own() {
    run(async {
        let folder = TempFolder::new();
        let air = SeenStore::new(&folder.0, "JetBrains Air");
        let zed = SeenStore::new(&folder.0, "Zed");
        assert_eq!(air.load(&session("a")).await, None);
        air.save(&session("a"), up_to("m1")).await.unwrap();
        air.save(&session("a"), up_to("m2")).await.unwrap();
        air.save(&session("b"), up_to("m3")).await.unwrap();
        zed.save(&session("a"), up_to("m4")).await.unwrap();
        // Another run of the same client.
        let air = SeenStore::new(&folder.0, "JetBrains Air");
        assert_eq!(air.load(&session("a")).await, Some(up_to("m2")));
        assert_eq!(air.load(&session("b")).await, Some(up_to("m3")));
        assert_eq!(zed.load(&session("a")).await, Some(up_to("m4")));
        assert_eq!(files(&folder.0).len(), 3, "nothing else is left");

        air.forget(&session("a")).await;
        air.forget(&session("never")).await;
        assert_eq!(air.load(&session("a")).await, None);
        assert_eq!(zed.load(&session("a")).await, Some(up_to("m4")));
        // Names that look the same without their other letters.
        let other = SeenStore::new(&folder.0, "JetBrains.Air");
        assert_eq!(other.load(&session("b")).await, None);
    });
}

#[test]
fn a_note_that_makes_no_sense_is_no_note() {
    run(async {
        let folder = TempFolder::new();
        let store = SeenStore::new(&folder.0, "Air");
        store.save(&session("a"), up_to("m1")).await.unwrap();
        let file = files(&folder.0).remove(0);
        let note = fs::read_to_string(&file).unwrap();
        for wrong in [
            "",
            "{",
            "[]",
            &note.replace("\"version\":1", "\"version\":2"),
            &note.replace("a.a5ef", "b.a5ef"),
        ] {
            fs::write(&file, wrong).unwrap();
            assert_eq!(store.load(&session("a")).await, None, "{wrong}");
        }
        // One from a version that notes more is good.
        let more = note.replace("\"version\":1", "\"version\":1,\"more\":true");
        fs::write(&file, more).unwrap();
        assert_eq!(store.load(&session("a")).await, Some(up_to("m1")));

        // The place cannot be used: the agent goes on without notes.
        let store = SeenStore::new(&file, "Air");
        store.save(&session("a"), up_to("m1")).await.unwrap();
        assert_eq!(store.load(&session("a")).await, None);
        store.clean_up().await;
    });
}

#[test]
fn notes_are_removed_after_ninety_days() {
    run(async {
        let folder = TempFolder::new();
        let old = SeenStore::new(&folder.0, "An old client");
        let air = SeenStore::new(&folder.0, "Air");
        old.save(&session("a"), up_to("m1")).await.unwrap();
        air.save(&session("a"), up_to("m1")).await.unwrap();
        air.save(&session("b"), up_to("m1")).await.unwrap();
        let foreign = folder.0.join("not-ours.json");
        let odd = air.client.join("readme");
        fs::write(&foreign, "x").unwrap();
        fs::write(&odd, "x").unwrap();
        let age = |file: &Path, days: u32| {
            let file = fs::File::options().write(true).open(file).unwrap();
            file.set_modified(SystemTime::now() - DAY * days).unwrap();
        };
        age(&old.file(&session("a")), 91);
        age(&air.file(&session("a")), 91);
        age(&air.file(&session("b")), 89);
        age(&foreign, 400);
        age(&odd, 400);
        air.clone().clean_up().await;
        let mut left = files(&folder.0);
        left.sort();
        let mut expected = vec![air.file(&session("b")), odd, foreign];
        expected.sort();
        assert_eq!(left, expected);
        assert!(!old.client.exists());
    });
}
