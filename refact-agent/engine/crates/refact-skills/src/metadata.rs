//! Format-aware parsing of a bounded UTF-8 `SKILL.md`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_yaml::{Mapping, Value};

use crate::discovery::{SkillError, SkillErrorCode};
use crate::identity::{candidate_id, validate_portable_name, validate_skill_id};
use crate::CommandSource;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillIndex {
    /// Invocation ID, qualified with `plugin:` for installed packs and `ide:` for an editor's.
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_to_use: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    pub user_invocable: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub disable_model_invocation: bool,
    pub source: CommandSource,
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillFull {
    pub index: SkillIndex,
    pub argument_hint: String,
    pub allowed_tools: Vec<String>,
    pub model: Option<String>,
    pub context: Option<String>,
    pub agent: Option<String>,
    pub body: String,
    pub skill_dir: PathBuf,
    /// Parsed YAML including original representations of recognized and unfamiliar fields.
    /// Metadata is descriptive; it cannot grant trust or run hooks, commands, or tools.
    #[serde(default, skip_serializing_if = "Mapping::is_empty")]
    pub frontmatter: Mapping,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_tools: Vec<String>,
}

impl SkillFull {
    /// Claude's `inherit` marker leaves the session model unchanged.
    pub fn model_override(&self) -> Option<&str> {
        self.model.as_deref().filter(|model| *model != "inherit")
    }
}

/// Parse a draft with the installed loader's format and name rules, without a host path.
pub fn parse_skill_snapshot(
    content: &str,
    dir_name: &str,
    source: &CommandSource,
) -> Result<SkillFull, SkillError> {
    if content.len() as u64 > crate::MAX_SKILL_BYTES {
        return Err(SkillError::new(
            SkillErrorCode::TooLarge,
            "Draft exceeds 100 KiB",
        ));
    }
    parse_skill(content, dir_name, Path::new(""), source)
}

pub(crate) fn parse_skill(
    content: &str,
    dir_name: &str,
    skill_dir: &Path,
    source: &CommandSource,
) -> Result<SkillFull, SkillError> {
    let portable = matches!(
        source,
        CommandSource::GlobalAgents | CommandSource::ProjectAgents(_)
    );
    // A lent folder can have any layout. These rules accept the headers of all of them.
    let claude = matches!(
        source,
        CommandSource::GlobalClaude
            | CommandSource::ProjectClaude(_)
            | CommandSource::LentByEditor(_)
    );
    (if portable {
        validate_portable_name(dir_name)
    } else {
        validate_skill_id(dir_name)
    })
    .map_err(|err| {
        SkillError::new(
            SkillErrorCode::InvalidId,
            format!("Invalid skill directory name {dir_name:?}: {err}"),
        )
    })?;
    let (fm, body) = split_frontmatter(content, claude)?;
    let declared_name = text(&fm, "name")?
        .or(claude.then_some(dir_name))
        .ok_or_else(|| field("name", "is required"))?;
    if declared_name != dir_name {
        return Err(SkillError::new(
            SkillErrorCode::NameMismatch,
            format!("Change `name` to match the directory {dir_name:?} (found {declared_name:?})"),
        ));
    }
    let description = text(&fm, "description")?
        .or_else(|| {
            claude
                .then(|| body.lines().map(str::trim).find(|line| !line.is_empty()))
                .flatten()
        })
        .ok_or_else(|| {
            field(
                "description",
                "is required (with no Claude header, add a non-empty body line)",
            )
        })?;
    if description.trim().is_empty() || (portable && description.chars().count() > 1024) {
        return Err(field(
            "description",
            if portable {
                "must contain 1–1024 characters"
            } else {
                "must not be blank"
            },
        ));
    }
    if text(&fm, "compatibility")?.is_some_and(|s| s.trim().is_empty() || s.chars().count() > 500) {
        return Err(field("compatibility", "must contain 1–500 characters"));
    }
    text(&fm, "license")?;
    let when_to_use = text(&fm, "when_to_use")?.map(str::to_owned);
    if let Some(meta) = mapping(&fm, "metadata")? {
        if portable && meta.iter().any(|(k, v)| !k.is_string() || !v.is_string()) {
            return Err(field(
                "metadata",
                "must map string keys to string values in Agent Skills packs",
            ));
        }
    }
    if let Some(hooks) = mapping(&fm, "hooks")? {
        if hooks
            .iter()
            .any(|(key, actions)| !key.is_string() || !actions.is_sequence())
        {
            return Err(field("hooks", "must map event names to YAML lists"));
        }
    }
    boolean(&fm, "background", true)?;
    for (key, accepted) in [
        ("effort", &["low", "medium", "high", "xhigh", "max"][..]),
        ("context", &["fork", "inline"][..]),
        ("shell", &["bash", "powershell"][..]),
    ] {
        if text(&fm, key)?.is_some_and(|value| !accepted.contains(&value)) {
            return Err(field(
                key,
                &format!("must be one of {}", accepted.join(", ")),
            ));
        }
    }
    list(&fm, "paths", ListKind::Comma)?;
    list(&fm, "arguments", ListKind::Whitespace)?;
    if let CommandSource::InstalledPlugin(plugin) = source {
        validate_skill_id(plugin).map_err(|err| {
            SkillError::new(
                SkillErrorCode::InvalidId,
                format!("Invalid plugin namespace {plugin:?}: {err}"),
            )
        })?;
    }
    let argument_hint = text(&fm, "argument-hint")?.unwrap_or_default().to_owned();
    Ok(SkillFull {
        index: SkillIndex {
            name: candidate_id(source, dir_name),
            description: description.to_owned(),
            when_to_use,
            argument_hint: (!argument_hint.is_empty())
                .then(|| argument_hint.chars().take(256).collect()),
            user_invocable: boolean(&fm, "user-invocable", true)?,
            disable_model_invocation: boolean(&fm, "disable-model-invocation", false)?,
            source: source.clone(),
        },
        argument_hint,
        allowed_tools: list(&fm, "allowed-tools", ListKind::Tools)?,
        disallowed_tools: list(&fm, "disallowed-tools", ListKind::Tools)?,
        model: text(&fm, "model")?.map(str::to_owned),
        context: text(&fm, "context")?.map(str::to_owned),
        agent: text(&fm, "agent")?.map(str::to_owned),
        body: body.to_owned(),
        skill_dir: skill_dir.to_path_buf(),
        frontmatter: fm,
    })
}

pub(crate) fn split_frontmatter(
    content: &str,
    optional: bool,
) -> Result<(Mapping, &str), SkillError> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut lines = content.split_inclusive('\n');
    let opening = lines.next().unwrap_or("");
    if opening.trim_end_matches(['\r', '\n']) != "---" {
        return if optional && !opening.starts_with("---") {
            Ok((Mapping::new(), content))
        } else {
            Err(SkillError::new(
                SkillErrorCode::Frontmatter,
                "Start SKILL.md with `---` on a line of its own",
            ))
        };
    }
    let mut end = opening.len();
    for line in lines {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            let header = &content[opening.len()..end];
            let fm = if header.trim().is_empty() {
                Mapping::new()
            } else {
                serde_yaml::from_str(header).map_err(|err| {
                    SkillError::new(
                        SkillErrorCode::Frontmatter,
                        format!("Fix the YAML frontmatter mapping: {err}"),
                    )
                })?
            };
            return Ok((fm, &content[end + line.len()..]));
        }
        end += line.len();
    }
    Err(SkillError::new(
        SkillErrorCode::Frontmatter,
        "Close the YAML frontmatter with `---` on a line of its own",
    ))
}

fn field(key: &str, problem: &str) -> SkillError {
    SkillError::new(
        SkillErrorCode::InvalidField,
        format!("Frontmatter `{key}` {problem}"),
    )
}

fn text<'a>(fm: &'a Mapping, key: &str) -> Result<Option<&'a str>, SkillError> {
    fm.get(key)
        .map(|v| v.as_str().ok_or_else(|| field(key, "must be a string")))
        .transpose()
}

fn mapping<'a>(fm: &'a Mapping, key: &str) -> Result<Option<&'a Mapping>, SkillError> {
    fm.get(key)
        .map(|v| {
            v.as_mapping()
                .ok_or_else(|| field(key, "must be a YAML map"))
        })
        .transpose()
}

fn boolean(fm: &Mapping, key: &str, default: bool) -> Result<bool, SkillError> {
    fm.get(key).map_or(Ok(default), |v| {
        v.as_bool()
            .ok_or_else(|| field(key, "must be `true` or `false` (unquoted)"))
    })
}

#[derive(Clone, Copy)]
enum ListKind {
    Tools,
    Comma,
    Whitespace,
}

fn list(fm: &Mapping, key: &str, kind: ListKind) -> Result<Vec<String>, SkillError> {
    let invalid = || {
        field(key, match kind {
        ListKind::Tools => "must be a space- or comma-separated string or YAML list of tool names with balanced permission patterns",
        ListKind::Comma => "must be a comma-separated string or YAML list of non-empty strings",
        ListKind::Whitespace => "must be a space-separated string or YAML list of non-empty names",
    })
    };
    let entries: Vec<&str> = match fm.get(key) {
        None => return Ok(Vec::new()),
        Some(Value::String(s)) => match kind {
            ListKind::Tools => tool_tokens(s).ok_or_else(invalid)?,
            ListKind::Comma => s.split(',').collect(),
            ListKind::Whitespace => s.split_whitespace().collect(),
        },
        Some(Value::Sequence(seq)) => seq
            .iter()
            .map(|v| v.as_str().ok_or_else(invalid))
            .collect::<Result<_, _>>()?,
        _ => return Err(invalid()),
    };
    let mut normalized = Vec::new();
    for entry in entries {
        let entry = entry.trim();
        if entry.is_empty()
            || match kind {
                ListKind::Tools => {
                    tool_tokens(entry).is_none_or(|tokens| tokens.as_slice() != [entry])
                }
                ListKind::Whitespace => entry.chars().any(char::is_whitespace),
                ListKind::Comma => false,
            }
        {
            return Err(invalid());
        }
        normalized.push(entry.to_owned());
    }
    Ok(normalized)
}

/// Split only outside parenthesized tool permission patterns. `Bash(git log:*)`
/// and `Grep(foo, bar)` each remain one string; no pattern is interpreted here.
fn tool_tokens(input: &str) -> Option<Vec<&str>> {
    let mut tokens = Vec::new();
    let mut start = None;
    let mut depth = 0usize;
    let mut pattern_closed = false;
    let mut escaped = false;
    let mut after_comma = false;
    for (i, ch) in input.char_indices() {
        if escaped {
            escaped = false;
        } else if depth != 0 {
            match ch {
                '\\' => escaped = true,
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    pattern_closed = depth == 0;
                }
                _ => (),
            }
        } else if ch.is_whitespace() || ch == ',' {
            if let Some(s) = start.take() {
                tokens.push(&input[s..i]);
                after_comma = false;
            }
            if ch == ',' {
                if after_comma || tokens.is_empty() {
                    return None;
                }
                after_comma = true;
            }
            pattern_closed = false;
        } else {
            if pattern_closed || ch == ')' {
                return None;
            }
            if ch == '(' {
                start?;
                depth = 1;
            } else {
                start.get_or_insert(i);
            }
        }
    }
    if depth != 0 {
        return None;
    }
    if let Some(s) = start {
        tokens.push(&input[s..]);
    } else if after_comma {
        return None;
    }
    (!tokens.is_empty()).then_some(tokens)
}
