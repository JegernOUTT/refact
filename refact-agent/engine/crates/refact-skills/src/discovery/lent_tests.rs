use super::*;
use crate::{read_linked_file, test_support::Silence, SkillRoots};

struct Folder(tempfile::TempDir);

impl Folder {
    fn new() -> Self {
        let temp = dunce::canonicalize(std::env::temp_dir()).unwrap();
        Self(tempfile::tempdir_in(temp).unwrap())
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn skill(&self, layout: &str, name: &str, body: &str) {
        self.write(
            &format!("{layout}/{name}/SKILL.md"),
            &format!("---\nname: {name}\ndescription: About {name}\n---\n{body}"),
        );
    }

    fn root(&self, layout: &str, source: CommandSource) -> SkillRoot {
        SkillRoot::within(self.path().join(layout), self.path(), source)
    }

    fn lent(&self, layout: &str) -> SkillRoot {
        self.root(layout, CommandSource::LentByEditor(self.path().into()))
    }
}

const AGENTS: &str = ".agents/skills";

/// For tests that move their clock. They share the list of paused folders, in which each would find the
/// entries of the others outdated.
static CLOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The winners' ids with their bodies.
fn winners(resolution: &SkillResolution) -> Vec<(&str, &str)> {
    resolution
        .winners
        .iter()
        .map(|(id, skill)| (id.as_str(), skill.full.body.as_str()))
        .collect()
}

fn reasons(resolution: &SkillResolution) -> Vec<SkillErrorCode> {
    let roots = resolution.root_diagnostics.iter().map(|root| &root.reason);
    let skills = resolution
        .candidates
        .iter()
        .filter_map(|candidate| match &candidate.status {
            SkillCandidateStatus::Invalid {
                reason,
            } => Some(reason),
            _ => None,
        });
    roots.chain(skills).map(|reason| reason.code).collect()
}

#[tokio::test]
async fn a_lent_skill_never_takes_the_place_of_another() {
    let (user, plugin, first, second) =
        (Folder::new(), Folder::new(), Folder::new(), Folder::new());
    user.skill("skills", "jupyter", "user");
    plugin.skill("skills", "jupyter", "plugin");
    first.skill(AGENTS, "jupyter", "first");
    first.skill(AGENTS, "lint", "first");
    second.skill(AGENTS, "lint", "second");
    let user = user.root("skills", CommandSource::GlobalRefact);
    let plugin = |name: &str| plugin.root("skills", CommandSource::InstalledPlugin(name.into()));
    let lent = [first.lent(AGENTS), second.lent(AGENTS)];

    // The order of the roots does not matter for this, unlike among other roots.
    for lent_last in [false, true] {
        let mut roots = vec![user.clone(), plugin("ide")];
        roots.splice(if lent_last { 2..2 } else { 0..0 }, lent.clone());
        let resolution = resolve_skills(&SkillRoots(roots)).await;
        assert_eq!(
            winners(&resolution),
            [
                ("ide:jupyter", "plugin"),
                ("ide:lint", "second"),
                ("jupyter", "user")
            ]
        );
        // Neither clash is silent.
        let shadowed: Vec<_> = resolution
            .candidates
            .iter()
            .filter(|candidate| matches!(candidate.status, SkillCandidateStatus::Shadowed { .. }))
            .map(|candidate| {
                (
                    candidate.id.as_str(),
                    candidate.path.starts_with(first.path()),
                )
            })
            .collect();
        assert_eq!(shadowed, [("ide:jupyter", true), ("ide:lint", true)]);
    }

    let roots = |plugin_name| {
        let mut roots = lent.to_vec();
        roots.extend([user.clone(), plugin(plugin_name)]);
        SkillRoots(roots)
    };
    let named = resolve_skill_name(&roots("notes"), "jupyter").await;
    assert_eq!(
        winners(&named),
        [
            ("ide:jupyter", "first"),
            ("jupyter", "user"),
            ("notes:jupyter", "plugin")
        ]
    );
    let exact = resolve_skill(&roots("notes"), "ide:jupyter").await.unwrap();
    assert_eq!(exact.full.body, "first");
    assert!(resolve_skill(&roots("notes"), "lint").await.is_none());
}

#[tokio::test]
async fn the_same_skill_in_two_layouts_is_one_skill() {
    let folder = Folder::new();
    for layout in [AGENTS, ".claude/skills"] {
        folder.skill(layout, "jupyter", "same");
        folder.skill(layout, "lint", layout);
    }
    let roots = SkillRoots(vec![folder.lent(".claude/skills"), folder.lent(AGENTS)]);
    let resolution = resolve_skills(&roots).await;
    assert_eq!(
        winners(&resolution),
        [("ide:jupyter", "same"), ("ide:lint", AGENTS)]
    );
    let ids: Vec<_> = resolution
        .candidates
        .iter()
        .map(|candidate| &candidate.id)
        .collect();
    assert_eq!(ids, ["ide:jupyter", "ide:lint", "ide:lint"]);
}

#[tokio::test]
async fn too_many_skills_leave_out_their_folder_only() {
    let (user, first, second, third) = (Folder::new(), Folder::new(), Folder::new(), Folder::new());
    user.skill("skills", "own", "user");
    for i in 0..MAX_LENT_SKILLS - 1 {
        first.skill(AGENTS, &format!("first-{i}"), "");
        second.skill(AGENTS, &format!("second-{i}"), "");
    }
    third.skill(AGENTS, "third", "");
    let roots = SkillRoots(vec![
        first.lent(AGENTS),
        second.lent(AGENTS),
        third.lent(AGENTS),
        user.root("skills", CommandSource::GlobalRefact),
    ]);
    let resolution = resolve_skills(&roots).await;
    assert_eq!(reasons(&resolution), [SkillErrorCode::TooLarge]);
    assert_eq!(
        resolution.root_diagnostics[0].path,
        second.path().join(AGENTS)
    );
    assert_eq!(resolution.winners.len(), MAX_LENT_SKILLS + 1);
    assert!(resolution.winners.contains_key("ide:third"));
    assert!(resolution.winners.contains_key("own"));
    // Each skill of the folder still loads by its id.
    assert!(resolve_skill(&roots, "ide:second-1").await.is_some());
}

/// The clock stands still while files are read, and then moves on to the time limit.
#[tokio::test(start_paused = true)]
async fn a_folder_that_does_not_answer_is_left_alone_and_holds_up_no_other() {
    let _turn = CLOCK.lock().await;
    let (user, silent, other) = (Folder::new(), Folder::new(), Folder::new());
    user.skill("skills", "own", "user");
    silent.skill(AGENTS, "silent", "");
    other.skill(AGENTS, "other", "");
    let roots = SkillRoots(vec![
        silent.lent(AGENTS),
        other.lent(AGENTS),
        user.root("skills", CommandSource::GlobalRefact),
    ]);
    let others = [("ide:other", ""), ("own", "user")];

    let silence = Silence::of(silent.path());
    let start = Instant::now();
    let late = resolve_skills(&roots).await;
    assert_eq!(start.elapsed().as_secs(), LENT_READ_TIME.as_secs());
    assert_eq!(reasons(&late), [SkillErrorCode::TooSlow]);
    assert_eq!(winners(&late), others);

    let start = Instant::now();
    let paused = resolve_skills(&roots).await;
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_eq!(reasons(&paused), [SkillErrorCode::TooSlow]);
    assert_eq!(winners(&paused), others);
    assert!(resolve_skill(&roots, "ide:other").await.is_some());

    drop(silence);
    assert!(resolve_skill(&roots, "ide:silent").await.is_none());
    tokio::time::advance(FIRST_LENT_PAUSE).await;
    assert!(resolve_skill(&roots, "ide:silent").await.is_some());
}

#[tokio::test(start_paused = true)]
async fn the_pause_grows_only_while_a_folder_stays_slow() {
    let _turn = CLOCK.lock().await;
    const MOMENT: Duration = Duration::from_millis(1);
    let folder = Folder::new();
    folder.skill(AGENTS, "lint", "");
    let roots = SkillRoots(vec![folder.lent(AGENTS)]);
    let is_asked = || async {
        let start = Instant::now();
        // Two chats that wait for the folder at once are one failure.
        tokio::join!(resolve_skills(&roots), resolve_skills(&roots));
        !start.elapsed().is_zero()
    };
    let is_paused_for = |seconds: u64| async move {
        assert!(is_asked().await, "before {seconds}");
        tokio::time::advance(Duration::from_secs(seconds) - MOMENT).await;
        assert!(!is_asked().await, "{seconds}");
        tokio::time::advance(MOMENT).await;
    };

    let silence = Silence::of(folder.path());
    for seconds in [5, 20, 80, 300, 300] {
        is_paused_for(seconds).await;
    }
    drop(silence);
    assert_eq!(winners(&resolve_skills(&roots).await), [("ide:lint", "")]);

    // The whole folder was read, so this is a first failure again.
    let silence = Silence::of(folder.path());
    is_paused_for(5).await;
    drop(silence);
    assert!(resolve_skill(&roots, "ide:lint").await.is_some());
    // Only one skill was.
    let _silence = Silence::of(folder.path());
    is_paused_for(20).await;
    tokio::time::advance(LONGEST_LENT_PAUSE).await;
    is_paused_for(5).await;
}

#[tokio::test]
async fn a_broken_skill_is_reported_and_the_others_work() {
    let folder = Folder::new();
    folder.skill(AGENTS, "good", "works");
    folder.write(&format!("{AGENTS}/bad/SKILL.md"), "---\nname: [\n---\n");
    folder.write(&format!("{AGENTS}/empty/metadata.json"), "{}");
    folder.write(
        &format!("{AGENTS}/huge/SKILL.md"),
        &"x".repeat(MAX_SKILL_BYTES as usize + 1),
    );
    folder.write(
        &format!("{AGENTS}/two words/SKILL.md"),
        "---\ndescription: x\n---\n",
    );
    let missing = Folder::new();
    let roots = SkillRoots(vec![missing.lent(AGENTS), folder.lent(AGENTS)]);
    let resolution = resolve_skills(&roots).await;
    assert_eq!(winners(&resolution), [("ide:good", "works")]);
    use SkillErrorCode::*;
    assert_eq!(
        reasons(&resolution),
        [Frontmatter, MissingSkillFile, TooLarge, InvalidId]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn links_do_not_lead_out_of_a_lent_folder() {
    use std::os::unix::fs::symlink;
    let (outside, inside, linked) = (Folder::new(), Folder::new(), Folder::new());
    outside.skill(AGENTS, "secret", "secret");
    outside.write("secret.md", "secret");
    inside.skill(AGENTS, "good", "works");
    let skills = inside.path().join(AGENTS);
    symlink(
        outside.path().join(AGENTS).join("secret"),
        skills.join("secret"),
    )
    .unwrap();
    std::fs::create_dir(skills.join("file")).unwrap();
    symlink(
        outside.path().join("secret.md"),
        skills.join("file/SKILL.md"),
    )
    .unwrap();
    symlink(
        outside.path().join(".agents"),
        linked.path().join(".agents"),
    )
    .unwrap();

    let roots = SkillRoots(vec![linked.lent(AGENTS), inside.lent(AGENTS)]);
    let resolution = resolve_skills(&roots).await;
    assert_eq!(winners(&resolution), [("ide:good", "works")]);
    assert_eq!(reasons(&resolution), [SkillErrorCode::UnsafePath; 3]);

    symlink(outside.path(), skills.join("good/reference")).unwrap();
    symlink(
        outside.path().join("secret.md"),
        skills.join("good/secret.md"),
    )
    .unwrap();
    for link in [
        "good/reference/secret.md",
        "good/secret.md",
        "secret/SKILL.md",
    ] {
        let read = read_linked_file(&skills, Path::new(link)).await;
        assert!(
            read.unwrap_err().starts_with("it cannot be opened"),
            "{link}"
        );
    }
}

#[tokio::test]
async fn a_companion_file_is_read_or_refused_with_a_reason() {
    let folder = Folder::new();
    folder.write("lint/reference/tools.md", "Tools");
    folder.write("lint/huge.md", &"x".repeat(51 * 1024));
    std::fs::write(folder.path().join("lint/image.png"), [0xff, 0xd8]).unwrap();
    for (file, expected) in [
        ("lint/reference/tools.md", Ok("Tools")),
        ("lint/missing.md", Err("it does not exist")),
        ("lint/reference", Err("it is not a regular file")),
        ("lint/huge.md", Err("it is larger than 50 KiB")),
        ("lint/image.png", Err("it is not UTF-8 text")),
    ] {
        let read = read_linked_file(folder.path(), Path::new(file)).await;
        assert_eq!(read.as_deref().map_err(String::as_str), expected, "{file}");
    }
    let above = read_linked_file(&folder.path().join("lint"), Path::new("../lint/huge.md")).await;
    assert!(above.is_err());
}
