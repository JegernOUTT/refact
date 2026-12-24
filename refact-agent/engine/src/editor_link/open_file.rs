use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use refact_file_edit_core::text_edit::{normalize_line_endings, restore_line_endings};
use similar::{ChangeTag, TextDiff};
use tokio::io::AsyncReadExt;
use tokio::time::Instant;

use super::{
    too_large, EditorLink, LinkError, LinkedPath, Standing, MAX_TEXT_BYTES, METHOD_NOT_FOUND,
    RESOURCE_NOT_FOUND,
};
use crate::file_activity::{
    difference_read, knows_difference, push_write_notice, write_file_durably, EditorView,
    ReadObservation, ReplaceMode, WriteGuard, WriteKind,
};

pub(super) const BOM: char = '\u{feff}';

/// How long an editor may take to load a file that has changed on disk. Zed collects file events
/// for 100 ms before it looks at them.
const RELOAD_GRACE: Duration = Duration::from_secs(1);
const RELOAD_POLL: Duration = Duration::from_millis(100);

/// How much of a file tells whether it is text, when it is too large to be read for that.
const BEGINNING_BYTES: u64 = 8 * 1024;

/// An edit loses the lines that only the disk has, so they are listed in full, or the chat cannot
/// edit the file. This is much for a difference, and still leaves room for the file next to it.
const MAX_LOST_BYTES: usize = 32 * 1024;
/// What is listed of the lines that are not lost, and of those that are too many.
const MAX_LISTED_LINES: usize = 40;
const MAX_LISTED_CHARS: usize = 200;
const DIFF_TIMEOUT: Duration = Duration::from_millis(200);

pub(super) fn plain(text: &str) -> String {
    normalize_line_endings(text.strip_prefix(BOM).unwrap_or(text))
}

/// Editors keep the byte order mark and the line endings of a file to themselves.
pub(super) fn same_text(one: &str, other: &str) -> bool {
    one == other || plain(one) == plain(other)
}

/// Whether an editor that was given `written` shows it, perhaps with the final newline it adds.
pub(super) fn holds(shown: &str, written: &str) -> bool {
    same_text(shown, written) || plain(shown).strip_suffix('\n') == Some(&plain(written))
}

/// `shown` the way the editor would save it over `disk`.
fn in_style_of(shown: &str, disk: &str) -> String {
    let text = restore_line_endings(shown, disk.contains("\r\n"));
    if disk.starts_with(BOM) && !text.starts_with(BOM) {
        format!("{BOM}{text}")
    } else {
        text
    }
}

fn changed_lately(metadata: &std::fs::Metadata) -> bool {
    // A file that is moved here keeps its old modification time.
    #[cfg(unix)]
    let changed = {
        use std::os::unix::fs::MetadataExt;
        let (seconds, nanos) = (metadata.ctime(), metadata.ctime_nsec());
        SystemTime::UNIX_EPOCH + Duration::new(seconds.max(0) as u64, nanos as u32)
    };
    #[cfg(not(unix))]
    let changed = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let age = SystemTime::now().duration_since(changed);
    age.map_or(true, |age| age < RELOAD_GRACE)
}

/// The lines that only the disk has, whether that is all of them, and the lines that only the
/// editor has, for a reader who gets to see `shown` in full.
fn differences(shown: &str, disk: &str, client: &str) -> (String, bool, String) {
    let (shown, disk) = (plain(shown), plain(disk));
    let diff = TextDiff::configure()
        .timeout(DIFF_TIMEOUT)
        .diff_lines(&disk, &shown);
    let (mut on_disk, mut in_editor) = (Vec::new(), Vec::new());
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Delete => on_disk.push((change.old_index(), change.value())),
            ChangeTag::Insert => in_editor.push((change.new_index(), change.value())),
            ChangeTag::Equal => {}
        }
    }
    let list = |title: String, lines: Vec<(Option<usize>, &str)>, in_full: bool| {
        if lines.is_empty() {
            return format!("{title}: nothing");
        }
        let (max_lines, max_chars) = if in_full {
            (usize::MAX, usize::MAX)
        } else {
            (MAX_LISTED_LINES, MAX_LISTED_CHARS)
        };
        let mut text = format!("{title}:");
        for (index, line) in lines.iter().take(max_lines) {
            let (line, end) = match line.strip_suffix('\n') {
                Some(line) => (line, ""),
                None => (*line, " (no newline at the end)"),
            };
            let cut: String = line.chars().take(max_chars).collect();
            let more = if cut.len() < line.len() { "…" } else { "" };
            let number = index.map_or(0, |index| index + 1);
            text.push_str(&format!("\n  {number} | {cut}{more}{end}"));
        }
        if lines.len() > max_lines {
            let hidden = lines.len() - max_lines;
            text.push_str(&format!("\n  … and {hidden} more lines"));
        }
        text
    };
    // The number in front of a line may be longer than the line.
    let lost: usize = on_disk.iter().map(|(_, line)| line.len() + 10).sum();
    let in_full = lost <= MAX_LOST_BYTES;
    let title = "Lines only on disk, which are lost unless the edit brings them in";
    let on_disk = list(title.into(), on_disk, in_full);
    let in_editor = list(format!("Lines only in {client}"), in_editor, false);
    (on_disk, in_full, in_editor)
}

/// `None` when the file is not text.
async fn read_disk(path: &Path) -> Result<Option<String>, String> {
    let bytes = tokio::fs::read(path).await;
    let bytes = bytes.map_err(|error| format!("Failed to read {path:?}: {error}"))?;
    Ok(String::from_utf8(bytes).ok())
}

async fn begins_like_text(path: &Path) -> std::io::Result<bool> {
    let file = tokio::fs::File::open(path).await?;
    let mut beginning = Vec::new();
    file.take(BEGINNING_BYTES)
        .read_to_end(&mut beginning)
        .await?;
    let is_utf8 = match std::str::from_utf8(&beginning) {
        Ok(_) => true,
        // Only the last character is cut.
        Err(error) => error.error_len().is_none(),
    };
    Ok(is_utf8 && !beginning.contains(&0))
}

/// The text on disk, if there is one that an editor could show.
pub(super) async fn showable(path: &Path) -> Option<String> {
    let size = tokio::fs::metadata(path).await.ok()?.len();
    if size > MAX_TEXT_BYTES as u64 {
        return None;
    }
    read_disk(path).await.ok().flatten()
}

/// A new file that is still empty. It goes away again unless a text arrives, on disk or in the
/// editor.
struct Reservation {
    path: PathBuf,
    keep: bool,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let is_empty = || std::fs::metadata(&self.path).is_ok_and(|file| file.len() == 0);
        if !self.keep && is_empty() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// What a reader has to know about the text of a file.
pub struct EditorNote {
    pub text: String,
    /// What a chat has read once it got the note. Goes into the `pending_reads` of the message.
    pub read: Option<ReadObservation>,
}

/// A file the way the chat's user sees it in the linked editor.
pub struct OpenFile {
    link: Arc<EditorLink>,
    path: LinkedPath,
    disk: String,
    /// What the editor returned.
    shown: String,
    /// What the chat reads and edits.
    text: String,
    standing: Standing,
    unknown: bool,
    created: Option<Reservation>,
}

impl OpenFile {
    /// `None` when the file is not one the editor shows, so that the disk is all there is.
    pub async fn read(link: Arc<EditorLink>, path: &Path) -> Result<Option<OpenFile>, String> {
        let Some(path) = link.locate(path) else {
            return Ok(None);
        };
        let unreadable = |reason: &dyn std::fmt::Display| {
            format!(
                "⚠️ The current text of {:?} could not be read from {}: {reason}",
                path.real, link.client
            )
        };
        let inspect = || async {
            tokio::fs::metadata(&path.real)
                .await
                .map_err(|error| format!("Failed to inspect {:?}: {error}", path.real))
        };
        if inspect().await?.len() > MAX_TEXT_BYTES as u64 {
            let is_text = begins_like_text(&path.real)
                .await
                .map_err(|error| format!("Failed to read {:?}: {error}", path.real))?;
            // As with smaller files, what is not text is left to the disk.
            return if is_text {
                Err(unreadable(&too_large()))
            } else {
                Ok(None)
            };
        }
        if read_disk(&path.real).await?.is_none() {
            return Ok(None);
        }
        let until = Instant::now() + RELOAD_GRACE;
        let (shown, disk) = loop {
            let shown = match link.read_text(&path).await {
                Ok(shown) => shown,
                Err(LinkError::Refused {
                    code: METHOD_NOT_FOUND,
                    ..
                }) => {
                    link.state.lock().can_read = false;
                    return Ok(None);
                }
                Err(LinkError::Refused {
                    code: RESOURCE_NOT_FOUND,
                    ..
                }) => return Ok(None),
                Err(_) if !link.is_open() => return Ok(None),
                Err(error) => return Err(unreadable(&error)),
            };
            let Some(disk) = read_disk(&path.real).await? else {
                return Ok(None);
            };
            // Even unsaved changes may be about to go: the user has saved them, and then a command
            // brought the earlier file back.
            let settled = link.compare(&path, &shown, &disk) == Standing::Same
                || !changed_lately(&inspect().await?);
            if settled || Instant::now() >= until {
                break (shown, disk);
            }
            tokio::time::sleep(RELOAD_POLL).await;
        };
        let mut file = OpenFile {
            link,
            path,
            disk: String::new(),
            shown: String::new(),
            text: String::new(),
            standing: Standing::Same,
            unknown: false,
            created: None,
        };
        file.observe(shown, disk);
        Ok(Some(file))
    }

    /// Creates a file to be filled through the editor. An editor cannot promise that a file is
    /// new, so an empty file on disk decides who wins, and it is removed if no text follows.
    /// `None` when the editor is no help with this file, which is not there then.
    pub async fn create(
        link: Arc<EditorLink>,
        path: &Path,
        text: &str,
    ) -> Result<Option<OpenFile>, String> {
        if !link.takes_new_file(path, text) {
            return Ok(None);
        }
        write_file_durably(path, b"", ReplaceMode::CreateNew).await?;
        let reservation = Reservation {
            path: path.to_owned(),
            keep: false,
        };
        // An editor that cannot show the new file is no help with it, and the disk will do.
        let Ok(Some(mut file)) = Self::read(link, path).await else {
            return Ok(None);
        };
        if file.is_unsaved() {
            return Ok(None);
        }
        file.created = Some(reservation);
        Ok(Some(file))
    }

    fn observe(&mut self, shown: String, disk: String) {
        self.standing = self.link.compare(&self.path, &shown, &disk);
        self.text = if self.is_unsaved() {
            in_style_of(&shown, &disk)
        } else {
            disk.clone()
        };
        self.shown = shown;
        self.disk = disk;
    }

    /// The text to read and edit, with the line endings of the file on disk.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether the editor has a text of its own that is not on disk.
    pub fn is_unsaved(&self) -> bool {
        !matches!(self.standing, Standing::Same | Standing::Outdated)
    }

    /// Whether the last write may or may not have changed the file.
    pub fn is_unknown(&self) -> bool {
        self.unknown
    }

    /// What a reader of the text has to know about it.
    pub fn note(&self) -> Option<EditorNote> {
        let (path, client) = (self.path.real.display(), &self.link.client);
        let mut read = None;
        let text = match self.standing {
            Standing::Same => return None,
            Standing::Outdated => format!(
                "{path} has changed on disk, and {client} still shows an earlier version. The file \
                 on disk is shown here, and an edit starts from it. If the user went back to the \
                 earlier version on purpose, ask them to save it."
            ),
            Standing::Unsaved => format!(
                "{path} has unsaved changes in {client}, which are shown here. Commands and \
                 scripts see the older file on disk."
            ),
            Standing::Unclear => {
                let (on_disk, in_full, in_editor) = differences(&self.shown, &self.disk, client);
                let consequence = if in_full {
                    "and an edit starts from it".to_string()
                } else {
                    format!(
                        "but the disk has too much of its own to list it all, so this chat cannot \
                         edit the file. 💡 Ask the user to save the file in {client} or to load it \
                         from disk again"
                    )
                };
                let told = format!(
                    "{path} differs between {client} and the disk, and it is not known which is \
                     newer. The text in {client} is shown here, {consequence}. Commands and \
                     scripts see the file on disk.\n{on_disk}\n"
                );
                if in_full {
                    read = difference_read(&self.path.real, &self.disk, &told);
                }
                told + &in_editor
            }
        };
        Some(EditorNote {
            text,
            read,
        })
    }

    /// Whether the chat has seen what an edit of the editor's text loses on disk.
    fn chat_knows_disk(&self) -> bool {
        self.standing != Standing::Unclear || knows_difference(&self.path.real, &self.disk)
    }

    /// What an edit is based on, or why an edit would lose something.
    pub fn view(&self) -> Result<EditorView<'_>, String> {
        let (path, client) = (&self.path.real, &self.link.client);
        if !self.chat_knows_disk() {
            return Err(format!(
                "⚠️ {path:?} differs between {client} and the disk, and this chat has not read \
                 both texts as they are now, so nothing was changed. 💡 cat() it, or some of its \
                 lines if it is long, to see what each of them has, and then redo the change. In \
                 a script, print the `text` of the result, and make the change in the next script. \
                 If a part of it is cut or masked, ask the user to save the file"
            ));
        }
        Ok(EditorView {
            link: &self.link,
            text: &self.text,
            unsaved: self.is_unsaved(),
        })
    }

    /// Whether `buffer`, another editor's text of this file, has nothing of its own to lose.
    pub fn accounts_for(&self, buffer: &str) -> bool {
        same_text(buffer, &self.shown) || same_text(buffer, &self.disk)
    }

    /// Replaces the text through the editor and records in `guard` what became of it. Afterwards
    /// [`OpenFile::text`] is what the file holds, which the editor may have formatted.
    ///
    /// The editor gets the text once. The file on disk is written only when the editor certainly
    /// did nothing and has nothing unsaved. After a refusal the text is what was found instead.
    pub async fn write(&mut self, guard: &mut WriteGuard, text: &str) -> Result<(), String> {
        self.link.refuse_write_in_doubt(&self.path)?;
        if text == self.text {
            guard.record_bytes(self.kind(), Some(text.as_bytes()));
            self.notice_unsaved();
            return Ok(());
        }
        self.look_again().await?;
        if self.standing == Standing::Outdated {
            self.write_on_disk(guard, text, "it has not loaded the file yet")
                .await?;
            self.notice(format_args!(
                "still shows an earlier version of the file, so the change was made on disk"
            ));
            return Ok(());
        }
        if self.disk.starts_with(BOM) {
            return self
                .write_on_disk(guard, text, "its byte order mark cannot be written there")
                .await;
        }
        if !self.link.state.lock().can_write {
            return self
                .write_on_disk(guard, text, "it does not let agents write")
                .await;
        }
        if text.len() > MAX_TEXT_BYTES {
            return Err(format!(
                "⚠️ The new text of {:?} cannot be given to {}, so nothing was changed: {}",
                self.path.real,
                self.link.client,
                too_large()
            ));
        }
        let sent = if self.shown.contains("\r\n") {
            text.to_owned()
        } else {
            text.replace("\r\n", "\n")
        };

        guard.leave_unconfirmed();
        self.link.note_unsaved(&self.path);
        let answer = self.link.write_text(&self.path, &sent).await;
        if let Err(LinkError::NotSent(reason)) = &answer {
            guard.withdraw();
            return self.write_on_disk(guard, text, reason).await;
        }
        let shown = self.link.read_text(&self.path).await;
        let disk = tokio::fs::read(&self.path.real).await;
        let disk = disk.ok().and_then(|bytes| String::from_utf8(bytes).ok());

        let unchanged = shown.as_ref().is_ok_and(|now| same_text(now, &self.shown));
        match shown {
            Ok(shown)
                if same_text(&shown, &sent)
                    || (holds(&shown, &sent) && (answer.is_ok() || !unchanged)) =>
            {
                let newline_added = !same_text(&shown, &sent);
                self.observe(shown, disk.unwrap_or_else(|| self.disk.clone()));
                if newline_added {
                    self.notice(format_args!("ended it with a newline"));
                }
                if let Err(LinkError::Refused {
                    message, ..
                }) = &answer
                {
                    self.notice(format_args!("took the text, but reported: {message}"));
                }
                self.written(guard, true);
                Ok(())
            }
            Ok(_) if unchanged => match answer {
                Err(LinkError::Refused {
                    code,
                    message,
                }) => self.refused(guard, text, code, &message).await,
                Err(error) => Err(self.lost(&error)),
                Ok(()) => Err(self.lost(&"the editor confirmed it, but still shows the old text")),
            },
            Ok(shown) => match answer {
                Ok(()) => {
                    self.observe(shown, disk.unwrap_or_else(|| self.disk.clone()));
                    self.notice(format_args!(
                        "changed the text while it applied the edit, for example by formatting \
                         it. This result shows what the file holds now. 💡 cat() it before the \
                         next edit"
                    ));
                    self.written(guard, false);
                    Ok(())
                }
                Err(error) => Err(self.lost(&error)),
            },
            Err(unread) => match answer {
                _ if disk
                    .as_deref()
                    .is_some_and(|disk| disk != self.disk && holds(disk, &sent)) =>
                {
                    let disk = disk.unwrap_or_default();
                    self.observe(disk.clone(), disk);
                    self.written(guard, true);
                    Ok(())
                }
                Err(LinkError::Refused {
                    code: code @ (METHOD_NOT_FOUND | RESOURCE_NOT_FOUND),
                    message,
                }) => self.refused(guard, text, code, &message).await,
                Err(error) => Err(self.lost(&error)),
                Ok(()) => Err(self.lost(&unread)),
            },
        }
    }

    /// The last look before a write. The user may have typed since the text was read, and many
    /// editors replace their whole text with the one that they get. They also save over whatever is
    /// on disk, which comes second because it answers at once.
    async fn look_again(&mut self) -> Result<(), String> {
        let (path, client) = (&self.path.real, &self.link.client);
        let shown = match self.link.read_text(&self.path).await {
            Ok(shown) => shown,
            // Without the editor the chat works on disk.
            Err(_) if !self.link.is_open() => return self.refuse_changed_disk().await,
            Err(error) => {
                return Err(format!(
                    "⚠️ The current text of {path:?} could not be read from {client} right before \
                     the write, so nothing was changed: {error}"
                ))
            }
        };
        let was_loaded = !self.is_unsaved() && same_text(&shown, &self.disk);
        if was_loaded || same_text(&shown, &self.shown) {
            return self.refuse_changed_disk().await;
        }
        let refusal = format!(
            "⚠️ {path:?} was changed in {client} while this edit was on its way, so the edit was \
             not made. 💡 cat() it again and redo the change"
        );
        let disk = read_disk(path).await.ok().flatten();
        self.observe(shown, disk.unwrap_or_else(|| self.disk.clone()));
        Err(refusal)
    }

    /// The editor did not take the text.
    async fn refused(
        &mut self,
        guard: &mut WriteGuard,
        text: &str,
        code: i64,
        message: &str,
    ) -> Result<(), String> {
        guard.withdraw();
        if !self.is_unsaved() {
            self.link.forget_unsaved(&self.path);
        }
        if code == METHOD_NOT_FOUND {
            self.link.state.lock().can_write = false;
        }
        if matches!(code, METHOD_NOT_FOUND | RESOURCE_NOT_FOUND) {
            return self.write_on_disk(guard, text, message).await;
        }
        // Some editors let nobody write over unsaved text.
        let advice = if self.is_unsaved() {
            ". 💡 Ask the user to save the file, then cat() it again"
        } else {
            ""
        };
        Err(format!(
            "⚠️ {} refused to change {:?}, and nothing was changed: {message}{advice}",
            self.link.client, self.path.real
        ))
    }

    async fn write_on_disk(
        &mut self,
        guard: &mut WriteGuard,
        text: &str,
        why_not_in_editor: &str,
    ) -> Result<(), String> {
        if self.is_unsaved() {
            return Err(format!(
                "⚠️ {:?} has unsaved changes in {}, and {why_not_in_editor}, so nothing was \
                 changed. 💡 Ask the user to save the file, then cat() it again",
                self.path.real, self.link.client
            ));
        }
        self.refuse_changed_disk().await?;
        let path = &self.path.real;
        write_file_durably(path, text.as_bytes(), ReplaceMode::Replace)
            .await
            .map_err(|error| format!("Failed to write file: {path:?}\nERROR: {error}"))?;
        // The editor still shows the text before this one.
        self.link.compare(&self.path, &self.shown, text);
        self.standing = Standing::Outdated;
        self.disk = text.to_owned();
        self.text = text.to_owned();
        guard.record_bytes(self.kind(), Some(text.as_bytes()));
        Ok(())
    }

    async fn refuse_changed_disk(&mut self) -> Result<(), String> {
        let path = &self.path.real;
        let current = tokio::fs::read(path)
            .await
            .map_err(|error| format!("Failed to inspect file: {path:?}\nERROR: {error}"))?;
        if current == self.disk.as_bytes() {
            return Ok(());
        }
        let refusal = format!(
            "⚠️ {path:?} was modified since last read. 💡 Use cat() to re-read the file and retry"
        );
        if let Ok(disk) = String::from_utf8(current) {
            self.observe(self.shown.clone(), disk);
        }
        Err(refusal)
    }

    fn kind(&self) -> WriteKind {
        match self.created {
            Some(_) => WriteKind::Created,
            None => WriteKind::Modified,
        }
    }

    /// Records the text that the editor holds after a write. `seen` when it is the chat's own.
    fn written(&mut self, guard: &mut WriteGuard, seen: bool) {
        if let Some(reservation) = &mut self.created {
            reservation.keep = true;
        }
        let interfered = self.standing == Standing::Outdated || !self.chat_knows_disk();
        if seen && !interfered {
            guard.record_bytes(self.kind(), Some(self.text.as_bytes()));
        } else {
            guard.record_unseen(self.kind(), self.text.as_bytes());
        }
        if interfered {
            self.notice(format_args!(
                "has the change, but the file on disk was changed at the same time and differs. \
                 💡 cat() it before the next edit"
            ));
        } else {
            self.notice_unsaved();
        }
    }

    fn lost(&mut self, reason: &dyn std::fmt::Display) -> String {
        self.unknown = true;
        format!(
            "⚠️ Nobody knows whether {} changed {:?}: {reason}. The write was not repeated, and \
             Refact did not touch the file on disk. 💡 cat() the file before the next edit",
            self.link.client, self.path.real
        )
    }

    fn notice(&self, what: std::fmt::Arguments<'_>) {
        push_write_notice(&format!(
            "⚠️ {:?}: {} {what}.",
            self.path.real, self.link.client
        ));
    }

    fn notice_unsaved(&self) {
        if self.is_unsaved() {
            self.notice(format_args!(
                "has the change, but has not saved it to disk yet. Commands and scripts still \
                 see the old file"
            ));
        }
    }
}
