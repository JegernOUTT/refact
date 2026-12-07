pub use refact_chat_history::prompt_snippets::*;

pub const PYTHON_TOOL_INSTRUCTIONS: &str = r#"## Python tool (Code Mode)
`python` runs Python 3 in this chat's persistent session, with the available tools bound as async functions. The runtime is Monty, a restricted Python: no third-party packages, no subprocess, no network, and only part of the standard library (the python tool description lists what is available). `os`, `re`, `json`, `Path` and `asyncio` are already imported.
Use it when the work is mechanical: counting, filtering, parsing or aggregating data, loops over many files, bulk edits, and independent tool calls that can run together. For such work prefer one python call over many separate tool calls or a subagent. For one quick action, call the tool directly.
- Call tools with keyword arguments and await them: %PYTHON_SINGLE_EXAMPLE%. Leave out optional arguments you do not need. %PYTHON_PARALLEL_EXAMPLE%.
- Files: `read(path, start, end)` returns numbered lines (`read(p, -40)` is the tail), `grep(pattern, path, context=2)` searches a file or a folder, `replace(path, old, new)` swaps text that occurs exactly once and returns the diff. These three are plain calls, no `await`.
- Git: `await git("status")`, `git("diff")`, `git("log", n=10)` and `git("show", rev, path)` return data. Use them instead of shell git when you only read.
%PYTHON_RUN_BULLET%- Pass `description` with every python call: one short sentence saying what the script does. The user sees it as the title of the run.
- Each call returns a dict: `ok`, `data` (the structured result; its keys are listed in the python tool description), `text` (what the tool would print), `files`, `diffs`, `images`, `error`, `truncated`. Check `r["ok"]` and read `r["data"]`.
- A call blocked by policy or rejected by the user raises PermissionError; bad arguments raise TypeError. A tool that fails returns `ok: false`.
%PYTHON_LLM_BULLET%%PYTHON_ENGINE_BULLET%- A list, a comparison or numbers for the user with more than about eight rows? `show(rows, title="...")` displays the table in the chat (charts with `kind=`, `x=`, `y=`) and you get back one line. Do this instead of writing a long table yourself.
- You get back the value of the last expression and the print() output, both truncated. Return compact summaries; keep large data in variables or files.
- Variables persist between python calls; `restart=true` clears them and keeps files.
- open() and pathlib work on real files; relative paths resolve against PROJECT_ROOT. Save outputs under ARTIFACTS_DIR; link user-facing outputs there as described in the Artifacts section. Full outputs of earlier runs are under RUNS_DIR. On Windows, convert paths with host_path()/virtual_path().
%PYTHON_WRITE_GUIDANCE%- The python tool description lists every function with its required arguments and the keys of `data`; `help("name")` gives the full signature and types; `tools()` lists the functions.
- A run longer than about 60 s continues in the background. Its result arrives in this chat by itself and starts your next turn, so do not poll for it; in chats whose tools always run in the foreground (bound task planners, task agents, supervised subagents) the call waits for the run to finish instead. Use run_in_background=true to start in the background on purpose. Only one run per chat at a time.
"#;

pub const PYTHON_LLM_BULLET: &str = "- More than about ten items to read and judge (files, log chunks, search hits)? Ask a model per item: `r = await llm(\"question\", schema={...})`, fanned out with `asyncio.gather`, and keep only the compact answers. No tools, no chat history, the cheap model by default; calls and tokens are budgeted per run.\n";

const LEGACY_PYTHON_ENGINE_BULLET: &str = "- `await engine(\"settings.get\")` reads and changes the engine itself: settings, this chat, models, tools, indexes, agents, usage and more. `help(\"engine\")` lists the areas and functions. Reads run freely; every change asks the user first.\n";

pub const PYTHON_ENGINE_BULLET: &str = "- `await engine(\"settings.get\")` inspects settings when bound. `help(\"engine\")` lists the available areas and functions. Reads and mutations still follow their operation-specific scope and approval rules.\n";

pub const PYTHON_RUN_BULLET: &str = "- Builds and tests: `r = await run(\"cargo test -p x\")` waits for the command and returns `exit_code`, `tail`, `problems` and the path of the full `log`. Use it instead of starting a process and polling it.\n";

const PYTHON_WRITE_GUIDANCE: &str = "- Direct file writes outside ARTIFACTS_DIR require auto-approval under this chat's write policy. If blocked, use an editing tool if available, or ask the user. Tools called from a script follow their own approval rules.\n";
const LEGACY_PYTHON_WRITE_GUIDANCE: &str = "- Direct file writes outside ARTIFACTS_DIR require auto-approval under this chat's write policy. If a direct write is blocked, call an editing tool for project changes. Tools called from a script follow their own approval rules.\n";
const LEGACY_PYTHON_READ_ONLY_BULLET: &str = "- In this chat scripts cannot change files outside ARTIFACTS_DIR. Call an editing tool for project changes so its normal approval rules apply.\n";
const PREVIOUS_PYTHON_READ_ONLY_BULLET: &str = "- In this chat scripts cannot change files outside ARTIFACTS_DIR; tools called from a script follow their own rules.\n";

pub(crate) const CODE_MODE_CALLS: &str =
    "Call tools from `python`. Discover tool functions with `tools()` and `help(name)`.";
pub(crate) const CODE_MODE_MCP: &str =
    "Use the MCP search and call helpers listed in the python tool description.";

pub(crate) fn code_mode_tool_instructions(
    names: &std::collections::HashSet<String>,
    llm: bool,
    engine: bool,
    controls: &[String],
    mcp_lazy: bool,
) -> String {
    let direct = std::iter::once("`python`".to_owned())
        .chain(controls.iter().map(|name| format!("`{name}`")))
        .collect::<Vec<_>>()
        .join(", ");
    let mcp = if mcp_lazy {
        format!(" {CODE_MODE_MCP}")
    } else {
        String::new()
    };
    python_tool_instructions(names, llm, engine)
        .replace("For such work prefer one python call over many separate tool calls or a subagent. For one quick action, call the tool directly.", &format!("{CODE_MODE_CALLS}{mcp} The only direct tools are {direct}."))
}

pub(crate) fn python_instructions_range(text: &str) -> Option<std::ops::Range<usize>> {
    let heading = PYTHON_TOOL_INSTRUCTIONS.lines().next()?;
    let last_line = PYTHON_TOOL_INSTRUCTIONS.lines().last()?;
    let previous_last_line = last_line.replace(
        "(bound task planners, task agents, supervised subagents)",
        "(task agents, supervised subagents)",
    );
    text.match_indices(heading)
        .filter(|(start, _)| *start == 0 || text.as_bytes()[start - 1] == b'\n')
        .find_map(|(start, _)| {
            let tail = &text[start..];
            let (end, section) = if let Some(start) = tail.find(last_line) {
                let end = start + last_line.len();
                (end, std::borrow::Cow::Borrowed(&tail[..end]))
            } else {
                let start = tail.find(&previous_last_line)?;
                let end = start + previous_last_line.len();
                (
                    end,
                    std::borrow::Cow::Owned(format!("{}{last_line}", &tail[..start])),
                )
            };
            let older_guidance = [
                LEGACY_PYTHON_WRITE_GUIDANCE,
                LEGACY_PYTHON_READ_ONLY_BULLET,
                PREVIOUS_PYTHON_READ_ONLY_BULLET,
            ]
            .into_iter()
            .find(|bullet| section.contains(*bullet));
            let section = if let Some(bullet) = older_guidance {
                std::borrow::Cow::Owned(section.replace(bullet, PYTHON_WRITE_GUIDANCE))
            } else if !section.contains(PYTHON_WRITE_GUIDANCE) {
                let (before, after) = section.split_once("- The python tool description lists")?;
                std::borrow::Cow::Owned(format!(
                    "{before}{PYTHON_WRITE_GUIDANCE}- The python tool description lists{after}"
                ))
            } else {
                section
            };
            let section =
                if section.contains("with every other tool available as an async function") {
                    std::borrow::Cow::Owned(section.replace(
                        "with every other tool available as an async function",
                        "with the available tools bound as async functions",
                    ))
                } else {
                    section
                };
            let section = if section.contains(LEGACY_PYTHON_ENGINE_BULLET) {
                std::borrow::Cow::Owned(
                    section.replace(LEGACY_PYTHON_ENGINE_BULLET, PYTHON_ENGINE_BULLET),
                )
            } else {
                section
            };
            let mut names = PYTHON_EXAMPLE_CALLS
                .iter()
                .filter(|(_, call)| section.contains(call))
                .map(|(name, _)| (*name).into())
                .collect::<std::collections::HashSet<String>>();
            if section.contains(PYTHON_RUN_BULLET) {
                names.insert(refact_python_catalog::RUN_TOOL.into());
            }
            let llm = section.contains(PYTHON_LLM_BULLET);
            let engine = section.contains(PYTHON_ENGINE_BULLET);
            let verified = section == python_tool_instructions(&names, llm, engine).trim_end()
                || section
                    .lines()
                    .find_map(|line| {
                        let (_, suffix) = line.split_once("The only direct tools are `python`")?;
                        let suffix = suffix.strip_suffix('.')?;
                        if suffix.is_empty() {
                            Some(Vec::new())
                        } else {
                            suffix
                                .strip_prefix(", ")?
                                .split(", ")
                                .map(|name| {
                                    Some(name.strip_prefix('`')?.strip_suffix('`')?.to_owned())
                                })
                                .collect::<Option<Vec<_>>>()
                        }
                    })
                    .is_some_and(|controls| {
                        section
                            == code_mode_tool_instructions(
                                &names,
                                llm,
                                engine,
                                &controls,
                                section.contains(CODE_MODE_MCP),
                            )
                            .trim_end()
                    });
            if !verified {
                return None;
            }
            (tail[end..].is_empty() || tail[end..].starts_with('\n')).then_some(start..start + end)
        })
}

pub const PYTHON_EXAMPLE_CALLS: &[(&str, &str)] = &[
    ("cat", "cat(paths=\"README.md\")"),
    ("glob", "glob(pattern=\"**/*.md\")"),
    (
        "search_pattern",
        "search_pattern(pattern=\"TODO\", scope=\"workspace\")",
    ),
    ("tree", "tree()"),
    ("knowledge", "knowledge(search_key=\"release process\")"),
    ("web", "web(url=\"https://example.com\")"),
];

/// `llm` adds the `llm()` helper bullet (`python_max_llm_calls` above 0); `engine` adds the
/// `engine()` bullet (`python_engine_read_enabled`); `run()` is described when `names` has the
/// tool it calls.
pub fn python_tool_instructions(
    names: &std::collections::HashSet<String>,
    llm: bool,
    engine: bool,
) -> String {
    let calls: Vec<_> = PYTHON_EXAMPLE_CALLS
        .iter()
        .filter(|(name, _)| names.contains(*name))
        .collect();
    let single = format!(
        "`r = await {}`",
        calls
            .first()
            .map_or("tool_name(arg=value)", |(_, call)| *call)
    );
    let parallel = if calls.len() >= 2 {
        format!(
            "Run independent calls together: `a, b = await asyncio.gather({}, {})`",
            calls[0].1, calls[1].1
        )
    } else {
        "Run independent calls together with `await asyncio.gather(...)`".into()
    };
    PYTHON_TOOL_INSTRUCTIONS
        .replace("%PYTHON_SINGLE_EXAMPLE%", &single)
        .replace("%PYTHON_PARALLEL_EXAMPLE%", &parallel)
        .replace(
            "%PYTHON_LLM_BULLET%",
            if llm { PYTHON_LLM_BULLET } else { "" },
        )
        .replace(
            "%PYTHON_ENGINE_BULLET%",
            if engine { PYTHON_ENGINE_BULLET } else { "" },
        )
        .replace(
            "%PYTHON_RUN_BULLET%",
            if names.contains(refact_python_catalog::RUN_TOOL) {
                PYTHON_RUN_BULLET
            } else {
                ""
            },
        )
        .replace("%PYTHON_WRITE_GUIDANCE%", PYTHON_WRITE_GUIDANCE)
}

#[cfg(test)]
mod python_examples_tests {
    use super::*;
    use std::collections::HashSet;

    /// The section as it was before C24, with the examples, `llm()` and `engine()` bullets.
    const PREVIOUS_FULL_SECTION_CHARS: usize = 3377;

    #[test]
    fn code_mode_prompt_lists_only_projected_controls() {
        let names = HashSet::from(["cat".into()]);
        let off = python_tool_instructions(&names, false, false);
        let on = code_mode_tool_instructions(&names, false, false, &["ask_questions".into()], true);
        assert!(off.contains("For one quick action, call the tool directly."));
        assert!(!on.contains("call the tool directly"));
        assert!(on.contains("The only direct tools are `python`, `ask_questions`."));
        assert!(on.contains("`tools()` and `help(name)`"));
        assert!(on.contains(CODE_MODE_MCP));
        assert!(!on.contains("mcp_"));
        let non_lazy = code_mode_tool_instructions(&names, false, false, &[], false);
        assert!(!non_lazy.contains(CODE_MODE_MCP));
        assert!(on.contains("`r = await cat(paths=\"README.md\")`"));
    }

    #[test]
    fn current_and_historical_python_instructions_are_recognized_exactly() {
        let names = HashSet::from(["cat".into()]);
        let off = python_tool_instructions(&names, false, false);
        let on = code_mode_tool_instructions(&names, false, false, &["ask_questions".into()], true);
        let non_lazy = code_mode_tool_instructions(&names, false, false, &[], false);
        let historical_off = off.replace(
            "with the available tools bound as async functions",
            "with every other tool available as an async function",
        );
        let historical_engine = python_tool_instructions(&names, false, true)
            .replace(PYTHON_ENGINE_BULLET, LEGACY_PYTHON_ENGINE_BULLET);
        for rendered in [&off, &historical_off, &historical_engine, &on, &non_lazy] {
            for write_guidance in [
                PYTHON_WRITE_GUIDANCE,
                "- Direct file writes outside ARTIFACTS_DIR require auto-approval under this chat's write policy. If a direct write is blocked, call an editing tool for project changes. Tools called from a script follow their own approval rules.\n",
                LEGACY_PYTHON_READ_ONLY_BULLET,
                PREVIOUS_PYTHON_READ_ONLY_BULLET,
                "",
            ] {
                let section = rendered.replace(PYTHON_WRITE_GUIDANCE, write_guidance);
                let previous = section.replace(
                    "(bound task planners, task agents, supervised subagents)",
                    "(task agents, supervised subagents)",
                );
                for section in [&section, &previous] {
                    let prompt = format!("Before\n{section}\nAfter");
                    assert_eq!(
                        python_instructions_range(&prompt),
                        Some("Before\n".len().."Before\n".len() + section.trim_end().len())
                    );
                    let custom = prompt.replace(
                        "Use it when the work is mechanical",
                        "This is my own custom text",
                    );
                    assert_eq!(python_instructions_range(&custom), None);
                    if !write_guidance.is_empty() {
                        let custom = prompt.replace(
                            write_guidance,
                            &format!("{} Custom write guidance.\n", write_guidance.trim_end()),
                        );
                        assert_eq!(python_instructions_range(&custom), None);
                    }
                }
            }
        }
    }

    #[test]
    fn examples_are_deterministic_and_have_generic_fallbacks() {
        let names = HashSet::from(["cat".into(), "glob".into(), "search_pattern".into()]);
        let instructions = python_tool_instructions(&names, false, false);
        assert!(instructions.contains("`r = await cat(paths=\"README.md\")`"));
        assert!(instructions.contains(
            "a, b = await asyncio.gather(cat(paths=\"README.md\"), glob(pattern=\"**/*.md\"))"
        ));
        assert!(!instructions.contains("%PYTHON_"));
        assert!(instructions.contains("lists every function with its required arguments and the keys of `data`; `help(\"name\")` gives the full signature and types"));
        let one = python_tool_instructions(&HashSet::from(["web".into()]), false, false);
        assert!(one.contains("`r = await web(url=\"https://example.com\")`"));
        assert!(one.contains("Run independent calls together with `await asyncio.gather(...)`"));
        let none = python_tool_instructions(&Default::default(), false, false);
        assert!(none.contains("`r = await tool_name(arg=value)`"));
        assert!(none.contains("in chats whose tools always run in the foreground (bound task planners, task agents, supervised subagents) the call waits for the run to finish instead"));
        assert!(!none.contains("task-agent chats"));
        assert!(none.contains("(the python tool description lists what is available). `os`, `re`, `json`, `Path` and `asyncio` are already imported.\n"));
        assert!(none.contains("Run independent calls together with `await asyncio.gather(...)`.\n- Files: `read(path, start, end)` returns numbered lines (`read(p, -40)` is the tail), `grep(pattern, path, context=2)` searches a file or a folder, `replace(path, old, new)` swaps text that occurs exactly once and returns the diff. These three are plain calls, no `await`.\n- Git: `await git(\"status\")`, `git(\"diff\")`, `git(\"log\", n=10)` and `git(\"show\", rev, path)` return data. Use them instead of shell git when you only read.\n- Pass `description` with every python call: one short sentence saying what the script does. The user sees it as the title of the run.\n- Each call returns a dict"));
        assert!(!none.contains("llm("));
        assert!(!none.contains("%PYTHON_LLM_BULLET%"));
        assert!(!none.contains("%PYTHON_ENGINE_BULLET%"));
        assert!(!none.contains("engine("));
        assert!(!none.contains("blame"));
    }
    #[test]
    fn llm_bullet_is_present_only_when_enabled() {
        let on = python_tool_instructions(&Default::default(), true, false);
        assert!(on.contains("rejected by the user raises PermissionError; bad arguments raise TypeError. A tool that fails returns `ok: false`.\n- More than about ten items to read and judge (files, log chunks, search hits)? Ask a model per item: `r = await llm(\"question\", schema={...})`, fanned out with `asyncio.gather`, and keep only the compact answers. No tools, no chat history, the cheap model by default; calls and tokens are budgeted per run.\n- A list, a comparison"));
        let off = python_tool_instructions(&Default::default(), false, false);
        assert_eq!(on.replace(PYTHON_LLM_BULLET, ""), off);
    }
    #[test]
    fn show_bullet_is_always_present() {
        for llm in [false, true] {
            let text = python_tool_instructions(&Default::default(), llm, false);
            assert!(text.contains("- A list, a comparison or numbers for the user with more than about eight rows? `show(rows, title=\"...\")` displays the table in the chat (charts with `kind=`, `x=`, `y=`) and you get back one line. Do this instead of writing a long table yourself.\n- You get back the value"), "{text}");
        }
    }
    #[test]
    fn engine_bullet_is_present_only_when_reads_are_enabled() {
        for llm in [false, true] {
            let on = python_tool_instructions(&Default::default(), llm, true);
            assert!(on.contains(PYTHON_ENGINE_BULLET), "{on}");
            let off = python_tool_instructions(&Default::default(), llm, false);
            assert_eq!(on.replace(PYTHON_ENGINE_BULLET, ""), off);
            assert!(!off.contains("engine("));
        }
    }
    #[test]
    fn run_is_described_only_with_shell() {
        let with = python_tool_instructions(&HashSet::from(["shell".into()]), false, false);
        assert!(with.contains("return data. Use them instead of shell git when you only read.\n- Builds and tests: `r = await run(\"cargo test -p x\")` waits for the command and returns `exit_code`, `tail`, `problems` and the path of the full `log`. Use it instead of starting a process and polling it.\n- Pass `description`"), "{with}");
        let without = python_tool_instructions(&HashSet::from(["cat".into()]), false, false);
        assert_eq!(
            with.replace(PYTHON_RUN_BULLET, ""),
            without.replace("cat(paths=\"README.md\")", "tool_name(arg=value)")
        );
        assert!(!without.contains("run("));
        assert!(!without.contains("cargo"));
    }
    #[test]
    fn stable_write_guidance_covers_chats_with_and_without_editing_tools() {
        for names in [
            HashSet::from(["python".into(), "cat".into()]),
            HashSet::from(["python".into(), "cat".into(), "apply_patch".into()]),
        ] {
            let ordinary = python_tool_instructions(&names, false, false);
            let code_mode = code_mode_tool_instructions(&names, false, false, &[], false);
            for text in [ordinary, code_mode] {
                assert!(text.contains("Full outputs of earlier runs are under RUNS_DIR. On Windows, convert paths with host_path()/virtual_path().\n- Direct file writes outside ARTIFACTS_DIR require auto-approval under this chat's write policy. If blocked, use an editing tool if available, or ask the user. Tools called from a script follow their own approval rules.\n- The python tool description lists"), "{text}");
                assert!(!text.contains("cannot change files"));
            }
        }
    }
    #[test]
    fn background_runs_are_not_polled() {
        let text = python_tool_instructions(&Default::default(), false, false);
        assert!(text.contains("- A run longer than about 60 s continues in the background. Its result arrives in this chat by itself and starts your next turn, so do not poll for it; in chats whose tools always run in the foreground (bound task planners, task agents, supervised subagents) the call waits for the run to finish instead. Use run_in_background=true to start in the background on purpose. Only one run per chat at a time.\n"));
        assert!(!text.contains("arrives later"));
    }
    #[test]
    fn the_section_grows_by_at_most_900_characters() {
        let names = HashSet::from(["cat".into(), "glob".into(), "shell".into()]);
        let text = python_tool_instructions(&names, true, true);
        assert!(
            text.chars().count() <= PREVIOUS_FULL_SECTION_CHARS + 900,
            "{} characters",
            text.chars().count()
        );
    }
}
