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
            continue;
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
            continue;
        };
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
            root.insert(
                insert_parts.get(1..).unwrap_or_default(),
                leaf_id(*index),
                label,
                path.clone(),
            );
        }
    }
    let mut next_group = 0;
    for root in &mut roots {
        root.number_groups(&mut next_group);
    }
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
}
