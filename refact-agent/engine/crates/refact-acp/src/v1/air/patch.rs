//! Git patches as Air expects them: one file, under its absolute path.

use std::path::Path;

const MAX_BYTES: usize = 1024 * 1024;

/// `None` when Air has to make do with the texts.
pub(super) fn of_new_file(path: &Path, hunks: &str) -> Option<String> {
    let path = path.to_str()?;
    let name = if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    };
    let name = name.strip_prefix('/').unwrap_or(&name);
    // Git quotes these names.
    if name.contains(|c: char| c.is_control() || matches!(c, '"' | '\\')) {
        return None;
    }
    let end = if name.contains(' ') { "\t" } else { "" };
    let patch = format!(
        "diff --git a/{name} b/{name}\nnew file mode 100644\n--- /dev/null\n+++ b/{name}{end}\n{hunks}"
    );
    (patch.len() <= MAX_BYTES).then_some(patch)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HUNKS: &str = "@@ -0,0 +1,1 @@\n+x\n";

    #[test]
    fn a_patch_names_the_whole_path() {
        assert_eq!(
            of_new_file(Path::new("/work/src/new.rs"), HUNKS).as_deref(),
            Some(
                "diff --git a/work/src/new.rs b/work/src/new.rs\nnew file mode 100644\n\
                 --- /dev/null\n+++ b/work/src/new.rs\n@@ -0,0 +1,1 @@\n+x\n"
            )
        );
        let spaced = of_new_file(Path::new("/my work/ü.rs"), HUNKS).unwrap();
        assert!(spaced.contains("\n+++ b/my work/ü.rs\t\n"), "{spaced}");
    }

    #[test]
    fn what_a_patch_cannot_say_plainly_is_not_said() {
        assert_eq!(of_new_file(Path::new("/work/a\"b.rs"), HUNKS), None);
        assert_eq!(of_new_file(Path::new("/work/a\nb.rs"), HUNKS), None);
        let huge = "+x\n".repeat(MAX_BYTES / 3);
        assert_eq!(of_new_file(Path::new("/work/a.rs"), &huge), None);
    }
}
