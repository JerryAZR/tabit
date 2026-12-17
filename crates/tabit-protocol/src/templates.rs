//! The prebuilt interaction templates: well-known `ui_type`s whose
//! payload shapes are documented here, consumed by backend askers
//! (the permission gate, ask-the-user tools) and rendered by every
//! conforming frontend. They are **templates, not core types** (the
//! interaction-generalization ruling, 2026-08): the core's event and
//! command carry `ui_type` + an opaque payload, and an extension
//! asking with its own shape is every bit as first-class as these.
//!
//! Three widgets cover the native surface (the select pair from 2026-09;
//! tree selection joins in protocol v29 — there is no separate confirm
//! or ask card; those were special cases of the select pair):
//!
//! - `native:select_one` — given multiple choices, select exactly one,
//!   with optional free text. The permission gate's
//!   Allow/Block card is this template with its own option
//!   labels (what used to be `native:confirm`).
//! - `native:select_any` — given multiple choices, select zero or
//!   more, with optional free text. With zero options given this is
//!   the old free-text ask (what used to be `native:ask`).
//! - `native:tree_select` — an ordered forest of labeled groups and
//!   leaves. Selection entries name leaves or groups; a group entry is
//!   a compressed range selecting all its descendant leaves, never an
//!   independently selectable group object.
//!
//! The select pair also accepts an optional read-only [`DisplayBlock`]
//! (currently a [`DisplayBlock::Tree`] forest) shown with the question —
//! e.g. the tree of staged changes awaiting a yes/no decision. Its data is
//! presentation only and never contributes to the answer; folding and
//! navigation are frontend-local. A select card's answer shape is
//! unchanged whether or not a display block is present.
//!
//! The `native:` prefix names the renderer's obligation (every
//! conforming frontend renders it), not the ship vehicle — extension
//! widgets are equally prebuilt; they ship with the extension
//! (`ext:<id>:*`).

use serde::{Deserialize, Deserializer, Serialize};

/// Optional detail is absent or a string, never JSON null. Keeping this
/// strict prevents Rust's Option<T> null handling from disagreeing with
/// other frontends' optional-string validation.
fn deserialize_detail<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

/// An optional display block is absent or a block, never JSON null.
fn deserialize_optional_block<'de, D>(deserializer: D) -> Result<Option<DisplayBlock>, D::Error>
where
    D: Deserializer<'de>,
{
    DisplayBlock::deserialize(deserializer).map(Some)
}

/// The well-known widget type names.
pub mod ui {
    /// The select-one card ([`SelectOneCard`]/[`SelectAnswer`]).
    pub const SELECT_ONE: &str = "native:select_one";
    /// The select-any card ([`SelectAnyCard`]/[`SelectAnswer`]).
    pub const SELECT_ANY: &str = "native:select_any";
    /// The tree-select card ([`TreeSelectCard`]/[`TreeSelectAnswer`]).
    pub const TREE_SELECT: &str = "native:tree_select";
}

/// One choice on a select card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectOption {
    /// The option's label; the answer echoes it in `selected`.
    pub label: String,
    /// Display hint, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl SelectOption {
    /// A bare labeled option.
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            description: None,
        }
    }
}

/// The `native:select_one` request payload: select exactly one option,
/// with optional free text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectOneCard {
    /// Short card heading.
    pub title: String,
    /// The question or the content under review.
    pub body: String,
    /// The choices; empty only for a pure free-text card.
    pub options: Vec<SelectOption>,
    /// Whether an optional free-text answer/explanation is invited.
    pub free_text: bool,
    /// Optional read-only presentation shown with the question. It never
    /// contributes to the answer.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_block",
        skip_serializing_if = "Option::is_none"
    )]
    pub display: Option<DisplayBlock>,
}

/// The `native:select_any` request payload: select zero or more
/// options, with optional free text. Zero options plus `free_text`
/// is the old free-text ask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectAnyCard {
    /// Short card heading.
    pub title: String,
    /// The question or the content under review.
    pub body: String,
    /// The choices; empty for a pure free-text card.
    pub options: Vec<SelectOption>,
    /// Whether an optional free-text answer/explanation is invited.
    pub free_text: bool,
    /// Optional read-only presentation shown with the question. It never
    /// contributes to the answer.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_block",
        skip_serializing_if = "Option::is_none"
    )]
    pub display: Option<DisplayBlock>,
}

/// One node in a tree-select forest. Every node has an id so selection
/// can be compressed into ranges; leaves have no children, and groups
/// must have at least one child. `detail` is optional presentation text
/// on either variant and has no identity or selection semantics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TreeNode {
    Leaf {
        id: String,
        label: String,
        #[serde(
            default,
            deserialize_with = "deserialize_detail",
            skip_serializing_if = "Option::is_none"
        )]
        detail: Option<String>,
    },
    Group {
        id: String,
        label: String,
        #[serde(
            default,
            deserialize_with = "deserialize_detail",
            skip_serializing_if = "Option::is_none"
        )]
        detail: Option<String>,
        children: Vec<TreeNode>,
    },
}

impl TreeNode {
    /// The selection-range identifier, unique within its card.
    pub fn id(&self) -> &str {
        match self {
            Self::Leaf { id, .. } | Self::Group { id, .. } => id,
        }
    }

    fn find(&self, id: &str) -> Option<&TreeNode> {
        if self.id() == id {
            return Some(self);
        }
        match self {
            Self::Leaf { .. } => None,
            Self::Group { children, .. } => children.iter().find_map(|child| child.find(id)),
        }
    }

    fn collect_leaf_ids(&self, leaves: &mut std::collections::HashSet<String>) {
        match self {
            Self::Leaf { id, .. } => {
                leaves.insert(id.clone());
            }
            Self::Group { children, .. } => {
                for child in children {
                    child.collect_leaf_ids(leaves);
                }
            }
        }
    }

    fn validate(&self, ids: &mut std::collections::HashSet<String>) -> Result<(), String> {
        let id = self.id();
        if id.is_empty() {
            return Err("tree node ids must not be empty".to_string());
        }
        if !ids.insert(id.to_string()) {
            return Err(format!("duplicate tree node id `{id}`"));
        }
        if let Self::Group { children, .. } = self {
            if children.is_empty() {
                return Err(format!("tree group `{id}` has no children"));
            }
            for child in children {
                child.validate(ids)?;
            }
        }
        Ok(())
    }
}

/// A read-only presentation block attached to a select card. Its data is
/// informational only and never enters the answer; folding and navigation
/// are frontend-local.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DisplayBlock {
    /// An ordered read-only forest, reusing the [`TreeNode`] shape. Node ids
    /// are structural identifiers here, never selection ranges. `collapsed`
    /// names group ids that start folded (a producer can hide auto-allowed
    /// branches); all other groups start expanded.
    Tree {
        roots: Vec<TreeNode>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        collapsed: Vec<String>,
    },
}

impl DisplayBlock {
    /// Validate the block's structure: nonempty roots, nonempty unique node
    /// ids, nonempty groups, and every collapsed id naming a group. Malformed
    /// blocks are rejected rather than rendered empty.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Tree { roots, collapsed } => {
                if roots.is_empty() {
                    return Err("a display tree must have at least one root".to_string());
                }
                let mut ids = std::collections::HashSet::new();
                for root in roots {
                    root.validate(&mut ids)?;
                }
                let mut groups = std::collections::HashSet::new();
                for root in roots {
                    collect_group_ids(root, &mut groups);
                }
                for id in collapsed {
                    if !groups.contains(id) {
                        return Err(format!("collapsed id `{id}` does not name a tree group"));
                    }
                }
                Ok(())
            }
        }
    }
}

fn collect_group_ids(node: &TreeNode, groups: &mut std::collections::HashSet<String>) {
    if let TreeNode::Group { id, children, .. } = node {
        groups.insert(id.clone());
        for child in children {
            collect_group_ids(child, groups);
        }
    }
}

/// The `native:tree_select` request. `selected` is the initial set of
/// selection ranges, not a second representation of independently
/// selectable groups. Duplicate and ancestor/descendant ranges are
/// legal and idempotent; empty means initially select nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TreeSelectCard {
    /// Short card heading.
    pub title: String,
    /// Optional additional information, distinct from node details.
    #[serde(
        default,
        deserialize_with = "deserialize_detail",
        skip_serializing_if = "Option::is_none"
    )]
    pub detail: Option<String>,
    /// The ordered forest. Multiple top-level roots are legal.
    pub roots: Vec<TreeNode>,
    /// Initially selected leaf/group range ids.
    pub selected: Vec<String>,
}

impl TreeSelectCard {
    /// Expand leaf and group selection ranges into the union of their
    /// descendant leaf ids. Duplicate and overlapping ranges are
    /// idempotent; every range must name a node in this card.
    pub fn expand_selection(
        &self,
        selected: &[String],
    ) -> Result<std::collections::HashSet<String>, String> {
        let mut leaves = std::collections::HashSet::new();
        for id in selected {
            let node = self
                .roots
                .iter()
                .find_map(|root| root.find(id))
                .ok_or_else(|| format!("selected id `{id}` does not name a tree node"))?;
            node.collect_leaf_ids(&mut leaves);
        }
        Ok(leaves)
    }

    /// Validate structural invariants and selection references. This is
    /// explicit rather than a deserialization fallback: malformed cards
    /// must never have unknown ids silently discarded.
    pub fn validate(&self) -> Result<(), String> {
        if self.roots.is_empty() {
            return Err("a tree-select card must have at least one root".to_string());
        }
        let mut ids = std::collections::HashSet::new();
        for root in &self.roots {
            root.validate(&mut ids)?;
        }
        for selected in &self.selected {
            if !ids.contains(selected) {
                return Err(format!(
                    "selected id `{selected}` does not name a tree node"
                ));
            }
        }
        Ok(())
    }
}

/// The tree-select answer: selected leaf/group range ids. The frontend
/// may compress fully selected groups; producers must also accept
/// expanded, duplicate, or overlapping ranges and expand their union.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TreeSelectAnswer {
    pub selected: Vec<String>,
}

/// The answer payload for both select cards: `selected` echoes the
/// chosen option labels (exactly one for `select_one`; zero or more
/// for `select_any`), `text` carries the free-text answer when
/// invited.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SelectAnswer {
    /// The chosen option labels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected: Vec<String>,
    /// The free-text answer or explanation, when invited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[cfg(test)]
#[path = "templates_tests.rs"]
mod tests;
