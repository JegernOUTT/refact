"""Check shipped workflow coverage offline; this is not a runtime loader."""

import json
import re
import sys
from pathlib import Path


HERE = Path(__file__).resolve().parent
DEFAULTS = HERE.parents[2] / "refact-yaml-configs" / "src" / "defaults"
CAPABILITIES = HERE.parent / "capabilities"
MODE_ID = r"[a-z0-9]+(?:[-_][a-z0-9]+)*"
CAPABILITY_ID = r"refact-[a-z0-9]+(?:-[a-z0-9]+)*"
REQUIRED_STARTUP = {"review", "task_planner"}
ROW_KEYS = {
    "mode_id", "mode_source", "skill_path", "startup_candidate",
    "has_plan_template", "capabilities", "workflow_coverage",
}
GUIDE_SECTION = "\n## Capability guides\n\n"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def unique_object(pairs):
    obj = {}
    for key, value in pairs:
        require(key not in obj, f"duplicate JSON key: {key}")
        obj[key] = value
    return obj


def strings(items, label):
    require(isinstance(items, list) and items and all(
        isinstance(item, str) and item.strip() and item == item.strip()
        for item in items
    ), f"{label}: expected a nonempty list of nonempty strings")
    require(len(set(items)) == len(items), f"{label}: duplicate entries")


def shipped_modes(defaults):
    """Match the shipped flat-default inventory, not user-installed modes."""
    modes = {}
    for path in sorted((defaults / "modes").iterdir()):
        if not path.is_file() or path.suffix not in {".yaml", ".yml"} or ".yaml.example" in path.name:
            continue
        text = path.read_text(encoding="utf-8")
        # The shipped files use a single top-level plain-scalar id. Fail
        # closed on other forms instead of guessing or parsing arbitrary YAML.
        id_fields = re.findall(r"^id:[^\n]*", text, re.MULTILINE)
        mode = (re.fullmatch(rf"id: +({MODE_ID}) *(?: #.*)?", id_fields[0])
                if len(id_fields) == 1 else None)
        require(mode, f"{path}: expected one top-level plain-scalar id")
        mode_id = mode[1]
        require(mode_id not in modes, f"{path}: duplicate shipped mode ID {mode_id}")
        require(text.count("\nprompt: |\n  @refact-workflow-prompt\n") == 1,
                f"{path}: expected a single shipped prompt slot")
        has_template = re.search(r"^plan_template:", text, re.MULTILINE) is not None
        if has_template:
            require(text.count("\nplan_template: |\n  @refact-workflow-plan-template\n") == 1,
                    f"{path}: expected a single shipped plan template slot")
        modes[mode_id] = (path.relative_to(defaults).as_posix(), has_template)
    require(modes, f"{defaults / 'modes'}: no shipped modes found")
    return modes


def check_skill(skill, slug, guides, capabilities, has_template):
    require(skill.is_file() and not skill.is_symlink() and not skill.parent.is_symlink(),
            f"{skill}: missing plain SKILL.md")
    refs = skill.parent / "references"
    require({p.name for p in skill.parent.iterdir()} == {"SKILL.md", "references"}
            and refs.is_dir() and not refs.is_symlink(),
            f"{skill.parent}: expected SKILL.md and a plain references directory")
    expected_refs = {"prompt.md", "plan-template.md"} if has_template else {"prompt.md"}
    require({p.name for p in refs.iterdir()} == expected_refs,
            f"{refs}: unexpected Markdown references")
    for path in refs.iterdir():
        require(path.is_file() and not path.is_symlink(), f"{path}: expected a plain file")
        text = path.read_bytes()
        require(text.strip() and text.endswith(b"\n") and not text.endswith(b"\n\n")
                and b"\r" not in text, f"{path}: expected nonempty Markdown with a final LF")
    opening, _, rest = skill.read_text(encoding="utf-8").partition("\n---\n")
    header = opening.splitlines()
    require(len(header) == 4 and header[0] == "---" and header[1] == f"name: {slug}"
            and re.fullmatch(r"description: [A-Z][^:#\n]+", header[2])
            and header[3] == "user-invocable: false",
            f"{skill}: expected only matching name, plain description and user-invocable: false")
    body, sep, guide_list = rest.strip().partition(GUIDE_SECTION)
    title, _, workflow = body.partition("\n")
    require(title.startswith("# ") and bool(title[2:].strip()) and bool(workflow.strip()) and sep,
            f"{skill}: expected a heading, workflow body and Capability guides section")
    links = "[Mode prompt](references/prompt.md)"
    if has_template:
        links += " · [Plan template](references/plan-template.md)"
    require(body.rstrip().endswith("\n## Shipped mode instructions\n\n" + links),
            f"{skill}: missing shipped instruction links")
    expected_links = []
    for guide in guides:
        require(re.fullmatch(CAPABILITY_ID, guide), f"{skill}: invalid capability ID {guide!r}")
        require((capabilities / guide / "SKILL.md").is_file(), f"{skill}: missing guide {guide}")
        expected_links.append(f"- [{guide}](../../capabilities/{guide}/SKILL.md)")
    require(guide_list.splitlines() == expected_links,
            f"{skill}: capability links must match index.json in order")


def verify(here=HERE, defaults=DEFAULTS, capabilities=CAPABILITIES):
    modes = shipped_modes(defaults)
    index = json.loads((here / "index.json").read_text(encoding="utf-8"),
                       object_pairs_hook=unique_object)
    require(isinstance(index, dict) and set(index) == {"schema_version", "mappings"}
            and type(index["schema_version"]) is int and index["schema_version"] == 1
            and isinstance(index["mappings"], list), "index.json: invalid schema version or shape")
    seen = set()
    mapped_dirs = set()
    startup = set()
    for row in index["mappings"]:
        require(isinstance(row, dict) and set(row) == ROW_KEYS, "index.json: invalid mapping fields")
        mode = row["mode_id"]
        require(isinstance(mode, str) and mode in modes, f"unknown shipped mode ID: {mode!r}")
        require(mode not in seen, f"duplicate mode mapping: {mode}")
        seen.add(mode)
        source, has_template = modes[mode]
        require(row["mode_source"] == source, f"{mode}: expected source {source}")
        require(row["has_plan_template"] is has_template, f"{mode}: has_plan_template differs from YAML")
        require(type(row["startup_candidate"]) is bool, f"{mode}: startup_candidate must be boolean")
        if row["startup_candidate"]:
            startup.add(mode)
        slug = "refact-workflow-" + mode.replace("_", "-")
        require(slug not in mapped_dirs, f"{mode}: duplicate skill directory {slug}")
        mapped_dirs.add(slug)
        require(row["skill_path"] == f"{slug}/SKILL.md", f"{mode}: incorrect skill path")
        strings(row["capabilities"], f"{mode} capabilities")
        strings(row["workflow_coverage"], f"{mode} workflow_coverage")
        check_skill(here / row["skill_path"], slug, row["capabilities"], capabilities, has_template)
    require(seen == set(modes), f"missing mode mappings: {', '.join(sorted(modes.keys() - seen))}")
    require(startup == REQUIRED_STARTUP, f"startup candidates must be {', '.join(sorted(REQUIRED_STARTUP))}")
    dirs = {p.name for p in here.iterdir() if p.is_dir() and p.name != "__pycache__"}
    require(not dirs - mapped_dirs, f"unmapped workflow directories: {', '.join(sorted(dirs - mapped_dirs))}")
    return len(seen), len(startup)


if __name__ == "__main__":
    try:
        count, startup_count = verify()
    except (OSError, ValueError) as error:
        sys.exit(f"Workflow check failed: {error}")
    print(f"Validated {count} shipped workflow mappings and {startup_count} startup candidates.")
