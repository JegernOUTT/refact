use std::collections::HashMap;

use super::open_file::plain;
use crate::file_activity::digest_of;

/// How the editor's text of a file relates to the file on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Standing {
    Same,
    /// The editor shows what the file held earlier, so it has nothing of its own to lose.
    Outdated,
    /// The editor's text has changes, and the file on disk has none that it lacks.
    Unsaved,
    /// Each text may have something that the other lacks.
    Unclear,
}

/// The version on disk that the editor's text of a file goes back to.
#[derive(Debug)]
struct Basis {
    disk: String,
    /// Whether the editor has ever shown a text that was on disk. Up to then this is only what was
    /// there when the link first looked, and the editor's text may go back to an earlier version.
    certain: bool,
    /// What has been on disk since. The editor loads these with a delay, and may skip some.
    later: Vec<String>,
}

const MAX_LATER: usize = 16;

fn version(text: &str) -> String {
    digest_of(&plain(text))
}

#[derive(Debug, Default)]
pub(super) struct Bases(HashMap<String, Basis>);

impl Bases {
    pub fn compare(&mut self, key: &str, shown: &str, disk: &str) -> Standing {
        let (shown, disk) = (version(shown), version(disk));
        if shown == disk {
            self.insert(key, disk, true);
            return Standing::Same;
        }
        let Some(basis) = self.0.get_mut(key) else {
            self.insert(key, disk, false);
            return Standing::Unclear;
        };
        if let Some(loaded) = basis.later.iter().rposition(|later| *later == shown) {
            basis.later.drain(..=loaded);
            basis.disk = shown.clone();
            basis.certain = true;
        }
        if disk == basis.disk {
            basis.later.clear();
            return if basis.certain {
                Standing::Unsaved
            } else {
                Standing::Unclear
            };
        }
        if basis.later.last() != Some(&disk) {
            basis.later.push(disk);
        }
        if basis.later.len() > MAX_LATER {
            basis.later.remove(0);
        }
        if shown == basis.disk {
            Standing::Outdated
        } else {
            Standing::Unclear
        }
    }

    pub fn knows(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    /// Whether `disk` is the version that the editor's text goes back to.
    pub fn is_based_on(&self, key: &str, disk: &str) -> bool {
        self.0
            .get(key)
            .is_some_and(|basis| basis.disk == version(disk))
    }

    /// Whether `shown` is a text that the file is known to have held on disk.
    pub fn was_on_disk(&self, key: &str, shown: &str) -> bool {
        let shown = version(shown);
        self.0
            .get(key)
            .is_some_and(|basis| basis.disk == shown || basis.later.contains(&shown))
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    fn insert(&mut self, key: &str, disk: String, certain: bool) {
        let basis = Basis {
            disk,
            certain,
            later: Vec::new(),
        };
        self.0.insert(key.to_owned(), basis);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_outdated_only_while_the_editor_has_nothing_of_its_own() {
        let mut bases = Bases::default();
        for (shown, disk, expected) in [
            ("a", "b", Standing::Unclear),
            ("a", "a", Standing::Same),
            ("a", "b", Standing::Outdated),
            ("a", "c", Standing::Outdated),
            // The editor loads one version after the other.
            ("b", "c", Standing::Outdated),
            ("c", "c", Standing::Same),
            // An older text is a change once a newer one had been loaded.
            ("a", "c", Standing::Unsaved),
            ("a", "d", Standing::Unclear),
            ("a", "c", Standing::Unsaved),
            ("typed", "d", Standing::Unclear),
            // The user discards the changes, and the file changes once more.
            ("d", "e", Standing::Outdated),
            ("typed", "e", Standing::Unclear),
            ("e\r\n", "\u{feff}e\n", Standing::Same),
        ] {
            let standing = bases.compare("file", shown, disk);
            assert_eq!(standing, expected, "{shown:?} over {disk:?}");
        }
        assert_eq!(bases.compare("other", "a", "e"), Standing::Unclear);
    }

    /// The user saves "b", and then types on, undoes, or runs a command that brings "a" back.
    #[test]
    fn a_look_right_after_a_save_tells_the_user_from_a_command() {
        for (shown, disk, seen, missed) in [
            ("typed", "b", Standing::Unsaved, Standing::Unclear),
            ("a", "b", Standing::Unsaved, Standing::Outdated),
            ("b", "a", Standing::Outdated, Standing::Unsaved),
        ] {
            for (looks, expected) in [(&["a", "b"][..], seen), (&["a"][..], missed)] {
                let mut bases = Bases::default();
                for look in looks {
                    assert_eq!(bases.compare("file", look, look), Standing::Same);
                }
                let standing = bases.compare("file", shown, disk);
                assert_eq!(
                    standing, expected,
                    "{shown:?} over {disk:?} after {looks:?}"
                );
            }
        }
    }

    /// The editor may have opened the file long before the link, and never loaded it again.
    #[test]
    fn text_that_was_different_from_the_start_is_not_called_unsaved() {
        let mut bases = Bases::default();
        for (shown, disk, expected) in [
            ("x", "a", Standing::Unclear),
            ("typed", "a", Standing::Unclear),
            ("typed", "b", Standing::Unclear),
            ("a", "b", Standing::Outdated),
            ("b", "b", Standing::Same),
            ("typed", "b", Standing::Unsaved),
        ] {
            let standing = bases.compare("file", shown, disk);
            assert_eq!(standing, expected, "{shown:?} over {disk:?}");
        }
    }
}
