use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

use serde::de::{self, value::MapAccessDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::http::resource_guard::workspace_catalog::References;

const MAX_SURFACES: usize = 4096;
const MAX_LEAVES: usize = 6;
const MAX_PATH_BYTES: usize = 4096;

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(id_byte)
}

fn id_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

fn resource_id(id: &str) -> bool {
    valid_id(id)
        && !matches!(
            id,
            "__proto__"
                | "constructor"
                | "toString"
                | "toLocaleString"
                | "valueOf"
                | "hasOwnProperty"
                | "isPrototypeOf"
                | "propertyIsEnumerable"
                | "__defineGetter__"
                | "__defineSetter__"
                | "__lookupGetter__"
                | "__lookupSetter__"
        )
}

fn node_id(id: &str) -> bool {
    id.strip_prefix('n').is_some_and(|digits| {
        !digits.is_empty() && digits.len() <= 16 && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

fn browser_id(id: &str) -> bool {
    id != "main"
        && !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| id_byte(b) || matches!(b, b'.' | b':' | b'~'))
}

#[derive(Clone, Debug, Serialize)]
#[serde(transparent)]
pub(super) struct Object<T>(pub T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }
        d.deserialize_map(ObjectVisitor(PhantomData))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Layout {
    tabs: Vec<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    active_tab_id: Option<String>,
    #[serde(deserialize_with = "groups")]
    groups: BTreeMap<String, Object<PaneGroup>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PaneGroup {
    root: Object<PaneNode>,
    focused_leaf_id: String,
}

fn groups<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, Object<PaneGroup>>, D::Error> {
    struct Groups;
    impl<'de> Visitor<'de> for Groups {
        type Value = BTreeMap<String, Object<PaneGroup>>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("pane groups keyed by a unique tab ID")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut groups = BTreeMap::new();
            while let Some((id, group)) = map.next_entry()? {
                if groups.insert(id, group).is_some() || groups.len() > MAX_SURFACES {
                    return Err(de::Error::custom("invalid groups"));
                }
            }
            Ok(groups)
        }
    }
    d.deserialize_map(Groups)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum PaneNode {
    Leaf {
        id: String,
        tab_ids: Vec<String>,
        #[serde(deserialize_with = "Option::deserialize")]
        active_tab_id: Option<String>,
    },
    Split {
        id: String,
        dir: Direction,
        children: Vec<Object<PaneNode>>,
        sizes: Vec<f64>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Direction {
    Row,
    Col,
}

fn active_is_valid(active: &Option<String>, tabs: &[String]) -> bool {
    active
        .as_ref()
        .map_or_else(|| tabs.is_empty(), |id| tabs.contains(id))
}

#[derive(Default)]
struct GroupValidation<'a> {
    nodes: BTreeSet<&'a str>,
    leaves: BTreeSet<&'a str>,
    tabs: BTreeSet<&'a str>,
}

impl PaneNode {
    fn validate<'a>(&'a self, group: &mut GroupValidation<'a>, depth: usize) -> Option<()> {
        let id = match self {
            Self::Leaf {
                id, ..
            }
            | Self::Split {
                id, ..
            } => id,
        };
        if depth > MAX_LEAVES || !node_id(id) || !group.nodes.insert(id) {
            return None;
        }
        match self {
            Self::Leaf {
                id,
                tab_ids,
                active_tab_id,
            } => {
                group.leaves.insert(id);
                if group.leaves.len() > MAX_LEAVES || !active_is_valid(active_tab_id, tab_ids) {
                    return None;
                }
                for id in tab_ids {
                    if !group.tabs.insert(id) || group.tabs.len() > MAX_SURFACES {
                        return None;
                    }
                }
            }
            Self::Split {
                children,
                sizes,
                ..
            } => {
                let total: f64 = sizes.iter().sum();
                if !(2..=MAX_LEAVES).contains(&children.len())
                    || sizes.len() != children.len()
                    || sizes.iter().any(|size| !size.is_finite() || *size <= 0.0)
                    || !total.is_finite()
                    || total <= 0.0
                {
                    return None;
                }
                for child in children {
                    child.0.validate(group, depth + 1)?;
                }
            }
        }
        Some(())
    }

    fn project(&self, keep: &impl Fn(&str) -> bool) -> Option<Self> {
        Some(match self {
            Self::Leaf {
                id,
                tab_ids,
                active_tab_id,
            } => {
                let retained: Vec<_> = tab_ids.iter().filter(|tab| keep(tab)).cloned().collect();
                if retained.is_empty() && !tab_ids.is_empty() {
                    return None;
                }
                Self::Leaf {
                    id: id.clone(),
                    active_tab_id: active_tab_id
                        .as_ref()
                        .filter(|id| keep(id))
                        .cloned()
                        .or_else(|| retained.first().cloned()),
                    tab_ids: retained,
                }
            }
            Self::Split {
                id,
                dir,
                children,
                sizes,
            } => {
                let (mut children, sizes): (Vec<_>, Vec<_>) = children
                    .iter()
                    .zip(sizes)
                    .filter_map(|(child, size)| Some((Object(child.0.project(keep)?), *size)))
                    .unzip();
                match children.len() {
                    0 => return None,
                    1 => children.pop()?.0,
                    _ => Self::Split {
                        id: id.clone(),
                        dir: dir.clone(),
                        children,
                        sizes,
                    },
                }
            }
        })
    }

    fn visit_leaves<'a>(&'a self, visit: &mut impl FnMut(&'a str, &'a [String])) {
        match self {
            Self::Leaf {
                id,
                tab_ids,
                ..
            } => visit(id, tab_ids),
            Self::Split {
                children, ..
            } => {
                for child in children {
                    child.0.visit_leaves(visit);
                }
            }
        }
    }
}

impl Layout {
    pub(super) fn project_files(&self, denied: impl Fn(&Path) -> bool) -> Self {
        let keep = |tab: &str| {
            tab.strip_prefix("file:")
                .is_none_or(|p| !denied(Path::new(p)))
        };
        let mut output = Self {
            tabs: Vec::new(),
            active_tab_id: None,
            groups: BTreeMap::new(),
        };
        for tab in &self.tabs {
            let new_tab = if let Some(Object(group)) = self.groups.get(tab) {
                let Some(root) = group.root.0.project(&keep) else {
                    continue;
                };
                let mut first = None;
                let mut first_chat = None;
                let mut focus = None;
                root.visit_leaves(&mut |id, tabs| {
                    if focus.is_none() || id == group.focused_leaf_id {
                        focus = Some(id);
                    }
                    first = first.or_else(|| tabs.first());
                    first_chat =
                        first_chat.or_else(|| tabs.iter().find(|t| t.starts_with("chat:")));
                });
                let Some(new_tab) = (if keep(tab) {
                    Some(tab)
                } else {
                    first_chat.or(first)
                })
                .cloned() else {
                    continue;
                };
                let focused_leaf_id = focus.expect("validated group retains a leaf").to_owned();
                output.groups.insert(
                    new_tab.clone(),
                    Object(PaneGroup {
                        root: Object(root),
                        focused_leaf_id,
                    }),
                );
                new_tab
            } else if keep(tab) {
                tab.clone()
            } else {
                continue;
            };
            if self.active_tab_id.as_deref() == Some(tab) {
                output.active_tab_id = Some(new_tab.clone());
            }
            output.tabs.push(new_tab);
        }
        output.active_tab_id = output
            .active_tab_id
            .or_else(|| output.tabs.first().cloned());
        output
    }

    pub(super) fn references(&self) -> Option<References> {
        if self.tabs.len() > MAX_SURFACES || !active_is_valid(&self.active_tab_id, &self.tabs) {
            return None;
        }
        let top: BTreeSet<_> = self.tabs.iter().map(String::as_str).collect();
        if top.len() != self.tabs.len() {
            return None;
        }
        let mut surfaces = top.clone();
        for (anchor, group) in &self.groups {
            if !top.contains(anchor.as_str()) {
                return None;
            }
            let mut state = GroupValidation::default();
            group.0.root.0.validate(&mut state, 1)?;
            if !state.leaves.contains(group.0.focused_leaf_id.as_str())
                || !state.tabs.remove(anchor.as_str())
            {
                return None;
            }
            for tab in state.tabs {
                if !surfaces.insert(tab) || surfaces.len() > MAX_SURFACES {
                    return None;
                }
            }
        }
        let mut references = References::default();
        for key in surfaces {
            let (kind, id) = key.split_once(':')?;
            match kind {
                "chat" if resource_id(id) => {
                    references.chats.insert(id.to_owned());
                }
                "task" if resource_id(id) => {
                    references.tasks.insert(id.to_owned());
                }
                "app" if resource_id(id.strip_prefix("standalone:").unwrap_or(id)) => {
                    references.apps = true;
                }
                "browser" if browser_id(id) => references.browser = true,
                "file" if id.len() <= MAX_PATH_BYTES && !id.chars().any(char::is_control) => {
                    let path = PathBuf::from(id);
                    if !path.is_absolute() {
                        return None;
                    }
                    references.files.insert(path);
                }
                "git" if id == "main" => {}
                "buddy" if id == "home" => references.buddy = true,
                _ => return None,
            }
        }
        Some(references)
    }
}
