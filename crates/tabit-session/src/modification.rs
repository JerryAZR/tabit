//! Filesystem presentation for extension modification authorization.
//!
//! The protocol owns generic tree nodes and range expansion; this module
//! owns the one filesystem-specific projection from resolved paths into
//! that tree. Group ids are generated ranges (`g…`), while leaf ids map
//! directly to request indices (`m…`) so approvals never depend on labels.

use tabit_protocol::templates::{TreeNode, TreeSelectCard};

pub(crate) fn leaf_id(index: usize) -> String {
    format!("m{index}")
}

enum BuilderNode {
    Leaf {
        id: String,
        label: String,
        detail: String,
    },
    Group {
        id: String,
        label: String,
        children: Vec<BuilderNode>,
    },
}

impl BuilderNode {
    fn id(&self) -> &str {
        match self {
            Self::Leaf { id, .. } | Self::Group { id, .. } => id,
        }
    }

    fn into_node(self) -> TreeNode {
        match self {
            Self::Leaf { id, label, detail } => TreeNode::Leaf {
                id,
                label,
                detail: Some(detail),
            },
            Self::Group {
                id,
                label,
                children,
            } => TreeNode::Group {
                id,
                label,
                detail: None,
                children: children.into_iter().map(Self::into_node).collect(),
            },
        }
    }

    fn insert(&mut self, parts: &[&str], id: String, label: String, detail: String) {
        let Self::Group { children, .. } = self else {
            return;
        };
        if parts.len() <= 1 {
            children.push(BuilderNode::Leaf { id, label, detail });
            return;
        }
        let Some(first) = parts.first() else {
            return;
        };
        let group_label = format!("{first}/");
        let position = children
            .iter()
            .position(|child| matches!(child, Self::Group { label, .. } if *label == group_label));
        let index = match position {
            Some(index) => index,
            None => {
                children.push(BuilderNode::Group {
                    id: String::new(),
                    label: group_label,
                    children: Vec::new(),
                });
                children.len() - 1
            }
        };
        if let Some(child) = children.get_mut(index) {
            child.insert(parts.get(1..).unwrap_or_default(), id, label, detail);
        }
    }

    fn number_groups(&mut self, next: &mut usize) {
        let Self::Group { id, children, .. } = self else {
            return;
        };
        if id.is_empty() {
            *id = format!("g{next}");
            *next += 1;
        }
        for child in children {
            child.number_groups(next);
        }
    }

    /// Collapse a chain of single-child directory groups into one row: a
    /// directory whose only entry is another directory contributes one path
    /// segment (`src/` + `core/` → `src/core/`). Filesystem projection is a
    /// producer concern; the renderer stays faithful to whatever forest it is
    /// given. Run this before `number_groups` so ranges are assigned to the
    /// compacted groups.
    fn compact(&mut self) {
        let Self::Group {
            label, children, ..
        } = self
        else {
            return;
        };
        for child in children.iter_mut() {
            child.compact();
        }
        while children.len() == 1 && matches!(children.first(), Some(BuilderNode::Group { .. })) {
            let Some(BuilderNode::Group {
                label: child_label,
                children: grand_children,
                ..
            }) = children.pop()
            else {
                break;
            };
            label.push_str(&child_label);
            *children = grand_children;
        }
    }
}

/// Insert one filesystem location into the path-tree forest: rooted paths
/// share the `/` root, Windows drives and relative paths root at their first
/// segment (the existing path-projection semantics). The leaf carries its id,
/// the final segment as label, and the caller's detail.
fn insert_path(roots: &mut Vec<BuilderNode>, path: &str, id: String, detail: String) {
    let normalized = path.replace('\\', "/");
    let rooted = normalized.starts_with('/');
    let mut parts: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        parts.push(normalized.as_str());
    }
    let Some(last) = parts.last().copied() else {
        return;
    };
    let label = last.to_string();
    let insert_parts = if rooted {
        let mut rooted_parts = vec!["/"];
        rooted_parts.extend(parts.iter().copied());
        rooted_parts
    } else {
        parts.clone()
    };
    let Some(first) = insert_parts.first().copied() else {
        return;
    };
    // A relative single-segment path is a workspace-root file, not a
    // directory containing itself: it sits directly in the forest.
    if !rooted && parts.len() == 1 {
        roots.push(BuilderNode::Leaf { id, label, detail });
        return;
    }
    let root_id = if rooted {
        "/".to_string()
    } else {
        format!("{first}/")
    };
    let position = roots
        .iter()
        .position(|root: &BuilderNode| root.id() == root_id);
    let root_index = match position {
        Some(index) => index,
        None => {
            roots.push(BuilderNode::Group {
                id: root_id.clone(),
                label: root_id,
                children: Vec::new(),
            });
            roots.len() - 1
        }
    };
    if let Some(root) = roots.get_mut(root_index) {
        root.insert(insert_parts.get(1..).unwrap_or_default(), id, label, detail);
    }
}

/// Collapse single-child directory chains, then assign group ids.
fn compact_and_number(roots: &mut [BuilderNode]) {
    let mut next_group = 0;
    for root in roots.iter_mut() {
        root.compact();
    }
    for root in roots.iter_mut() {
        root.number_groups(&mut next_group);
    }
}

/// Build the read-only display tree for an all-or-none change set. Each entry
/// is `(path, detail, auto_allowed)`. Auto-allowed leaves are labelled and any
/// group whose whole subtree is auto-allowed is returned as initially
/// collapsed, so the approval card foregrounds what still needs a decision.
pub(crate) fn change_set_display(
    entries: &[(String, String, bool)],
) -> (Vec<TreeNode>, Vec<String>) {
    let mut roots = Vec::new();
    let mut auto_allowed = std::collections::HashSet::new();
    for (index, (path, detail, is_allowed)) in entries.iter().enumerate() {
        let id = format!("c{index}");
        if *is_allowed {
            auto_allowed.insert(id.clone());
            insert_path(&mut roots, path, id, format!("{detail} · auto-allowed"));
        } else {
            insert_path(&mut roots, path, id, detail.clone());
        }
    }
    compact_and_number(&mut roots);
    let nodes: Vec<TreeNode> = roots.into_iter().map(BuilderNode::into_node).collect();
    let mut collapsed = Vec::new();
    for root in &nodes {
        collect_top_collapsed(root, &auto_allowed, &mut collapsed);
    }
    (nodes, collapsed)
}

fn subtree_all_auto_allowed(
    node: &TreeNode,
    auto_allowed: &std::collections::HashSet<String>,
) -> bool {
    match node {
        TreeNode::Leaf { id, .. } => auto_allowed.contains(id),
        TreeNode::Group { children, .. } => children
            .iter()
            .all(|child| subtree_all_auto_allowed(child, auto_allowed)),
    }
}

fn collect_top_collapsed(
    node: &TreeNode,
    auto_allowed: &std::collections::HashSet<String>,
    collapsed: &mut Vec<String>,
) {
    let TreeNode::Group { id, children, .. } = node else {
        return;
    };
    if children
        .iter()
        .all(|child| subtree_all_auto_allowed(child, auto_allowed))
    {
        collapsed.push(id.clone());
        return;
    }
    for child in children {
        collect_top_collapsed(child, auto_allowed, collapsed);
    }
}

/// Build the approval card for only the ask subset. All ask paths start
/// selected through the top-level range ids; static allow/deny counts are
/// informational and never become selectable entries.
pub(crate) fn approval_card(
    caller: &str,
    allowed: usize,
    denied: usize,
    ask_paths: &[(usize, String)],
) -> TreeSelectCard {
    let mut roots = Vec::new();
    for (index, path) in ask_paths {
        insert_path(&mut roots, path, leaf_id(*index), path.clone());
    }
    compact_and_number(&mut roots);
    let selected = roots.iter().map(|root| root.id().to_string()).collect();
    TreeSelectCard {
        title: "Approve modifications".to_string(),
        detail: Some(format!(
            "{caller} requests approval for {} location(s); {allowed} allowed and {denied} denied by policy",
            ask_paths.len()
        )),
        roots: roots.into_iter().map(BuilderNode::into_node).collect(),
        selected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_form_a_valid_select_all_tree() {
        let card = approval_card(
            "python-ext",
            1,
            2,
            &[
                (0, "/work/src/main.rs".to_string()),
                (1, "/work/src/lib.rs".to_string()),
                (2, "/work/docs/guide.md".to_string()),
            ],
        );
        card.validate().expect("valid tree");
        assert_eq!(card.roots.len(), 1);
        assert_eq!(card.roots[0].id(), "/");
        assert_eq!(card.selected, vec!["/".to_string()]);
        let selected = card
            .expand_selection(&card.selected)
            .expect("initial ranges");
        assert_eq!(selected.len(), 3);
        for index in 0..3 {
            assert!(selected.contains(&leaf_id(index)));
        }
        let text = serde_json::to_string(&card).expect("serialize");
        assert!(text.contains("src/"));
        assert!(text.contains("docs/"));
        assert!(
            text.contains("python-ext requests approval for 3 location(s); 1 allowed and 2 denied")
        );
    }

    #[test]
    fn windows_paths_and_directory_self_entries_keep_distinct_shapes() {
        let card = approval_card(
            "python-ext",
            0,
            0,
            &[
                (4, "C:\\work\\src".to_string()),
                (5, "C:\\work\\src\\main.rs".to_string()),
            ],
        );
        card.validate().expect("valid tree");
        assert_eq!(card.roots[0].id(), "C:/");
        let text = serde_json::to_string(&card).expect("serialize");
        assert!(
            text.contains("\"label\":\"src\""),
            "directory itself is a leaf: {text}"
        );
        assert!(
            text.contains("\"label\":\"src/\""),
            "contents form a group: {text}"
        );
        let selected = card
            .expand_selection(&card.selected)
            .expect("initial ranges");
        assert!(selected.contains("m4"));
        assert!(selected.contains("m5"));
    }

    #[test]
    fn single_child_directory_chains_compact_into_one_group_row() {
        let card = approval_card(
            "python-ext",
            0,
            0,
            &[
                (0, "/work/src/core/engine.py".to_string()),
                (1, "/work/src/core/state.py".to_string()),
            ],
        );
        card.validate().expect("valid tree");
        assert_eq!(card.roots.len(), 1);
        assert_eq!(card.roots[0].id(), "/");
        let json = serde_json::to_string(&card).expect("serialize");
        // The single-child chain / → work/ → src/ → core/ is one visible row.
        assert!(
            json.contains("\"label\":\"/work/src/core/\""),
            "chain must compact into one label: {json}"
        );
        for intermediate in ["work/", "src/", "core/"] {
            assert!(
                !json.contains(&format!("\"label\":\"{intermediate}\"")),
                "{intermediate} must not remain as its own group: {json}"
            );
        }
        // The compacted root range still selects both leaves.
        let selected = card
            .expand_selection(&card.selected)
            .expect("initial ranges");
        assert_eq!(selected.len(), 2);
        assert!(selected.contains(&leaf_id(0)) && selected.contains(&leaf_id(1)));
    }

    #[test]
    fn sibling_groups_stop_compaction_and_leaves_never_merge() {
        let card = approval_card(
            "python-ext",
            0,
            0,
            &[
                (0, "/work/a/one.py".to_string()),
                (1, "/work/b/two.py".to_string()),
            ],
        );
        let json = serde_json::to_string(&card).expect("serialize");
        // / and work/ compact to /work/; the two children keep their own rows.
        assert!(json.contains("\"label\":\"/work/\""), "{json}");
        assert!(json.contains("\"label\":\"a/\""), "{json}");
        assert!(json.contains("\"label\":\"b/\""), "{json}");
    }
}
