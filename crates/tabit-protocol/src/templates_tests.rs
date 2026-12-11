use super::*;

/// The templates' wire shapes are the contract: snake_case fields,
/// options carrying optional descriptions, absent-when-empty/None.
#[test]
fn select_one_round_trips_with_the_documented_shape() {
    let card = SelectOneCard {
        title: "Allow `bash` to run?".to_string(),
        body: "{\"command\":\"ls\"}".to_string(),
        options: vec![
            SelectOption::new("Allow"),
            SelectOption {
                label: "Always allow".to_string(),
                description: Some("skip prompts for this tool until the session ends".to_string()),
            },
            SelectOption::new("Deny"),
        ],
        free_text: true,
    };
    let json = serde_json::to_value(&card).expect("serialize");
    // Field names and shapes are the contract (object key order is
    // not); compare as values.
    assert_eq!(
        json,
        serde_json::json!({
            "title": "Allow `bash` to run?",
            "body": "{\"command\":\"ls\"}",
            "options": [
                {"label": "Allow"},
                {"label": "Always allow",
                 "description": "skip prompts for this tool until the session ends"},
                {"label": "Deny"}
            ],
            "free_text": true
        })
    );
    assert_eq!(
        serde_json::from_value::<SelectOneCard>(json).expect("parse"),
        card
    );

    let answer = SelectAnswer {
        selected: vec!["Deny".to_string()],
        text: Some("too risky".to_string()),
    };
    let json = serde_json::to_value(&answer).expect("serialize");
    assert_eq!(
        json,
        serde_json::json!({"selected": ["Deny"], "text": "too risky"})
    );
    assert_eq!(
        serde_json::from_value::<SelectAnswer>(json).expect("parse"),
        answer
    );
    // Absent fields stay absent.
    let bare = serde_json::to_value(SelectAnswer::default()).expect("serialize");
    assert_eq!(bare, serde_json::json!({}));
}

#[test]
fn select_any_round_trips_with_the_documented_shape() {
    let card = SelectAnyCard {
        title: "Which files should I touch?".to_string(),
        body: "the refactor reaches these modules".to_string(),
        options: vec![
            SelectOption::new("src/lib.rs"),
            SelectOption::new("src/main.rs"),
        ],
        free_text: true,
    };
    let json = serde_json::to_value(&card).expect("serialize");
    assert_eq!(
        serde_json::from_value::<SelectAnyCard>(json).expect("parse"),
        card
    );

    // Zero or more selections; the empty selection serializes as absent.
    let multi = SelectAnswer {
        selected: vec!["src/lib.rs".to_string(), "src/main.rs".to_string()],
        text: None,
    };
    let json = serde_json::to_value(&multi).expect("serialize");
    assert_eq!(
        json,
        serde_json::json!({"selected": ["src/lib.rs", "src/main.rs"]})
    );
    assert_eq!(
        serde_json::from_value::<SelectAnswer>(json).expect("parse"),
        multi
    );

    // Zero options selected plus free text — the old ask's degenerate
    // shape is a valid select_any answer.
    let free = SelectAnswer {
        selected: Vec::new(),
        text: Some("main.rs".to_string()),
    };
    let json = serde_json::to_value(&free).expect("serialize");
    assert_eq!(json, serde_json::json!({"text": "main.rs"}));
    assert_eq!(
        serde_json::from_value::<SelectAnswer>(json).expect("parse"),
        free
    );
}

#[test]
fn select_any_with_zero_options_is_the_old_ask() {
    // The ask unification: a select_any card with no options and
    // free_text renders as a pure free-text question in every
    // conforming frontend.
    let card = SelectAnyCard {
        title: "Question".to_string(),
        body: "which file should I edit?".to_string(),
        options: Vec::new(),
        free_text: true,
    };
    let json = serde_json::to_value(&card).expect("serialize");
    assert_eq!(
        json,
        serde_json::json!({
            "title": "Question",
            "body": "which file should I edit?",
            "options": [],
            "free_text": true
        })
    );
    assert_eq!(
        serde_json::from_value::<SelectAnyCard>(json).expect("parse"),
        card
    );
}

fn tree_card() -> TreeSelectCard {
    TreeSelectCard {
        title: "Approve modifications".to_string(),
        detail: Some("Additional information".to_string()),
        roots: vec![
            TreeNode::Group {
                id: "src".to_string(),
                label: "src/".to_string(),
                detail: Some("source tree".to_string()),
                children: vec![
                    TreeNode::Leaf {
                        id: "src-main".to_string(),
                        label: "main.rs".to_string(),
                        detail: Some("entry point".to_string()),
                    },
                    TreeNode::Leaf {
                        id: "src-lib".to_string(),
                        label: "lib.rs".to_string(),
                        detail: None,
                    },
                ],
            },
            TreeNode::Leaf {
                id: "readme".to_string(),
                label: "README.md".to_string(),
                detail: None,
            },
        ],
        selected: vec![
            "src".to_string(),
            "src-main".to_string(),
            "src-main".to_string(),
        ],
    }
}

#[test]
fn tree_select_round_trips_the_forest_and_range_selection() {
    let card = tree_card();
    card.validate().expect("the reference card is valid");
    let json = serde_json::to_value(&card).expect("serialize");
    assert_eq!(json["roots"][0]["kind"], "group");
    assert_eq!(json["roots"][0]["detail"], "source tree");
    assert_eq!(json["roots"][0]["children"][0]["kind"], "leaf");
    assert_eq!(json["roots"][0]["children"][0]["detail"], "entry point");
    assert_eq!(json["roots"][1]["kind"], "leaf");
    assert!(json["roots"][1].get("children").is_none());
    assert_eq!(
        json["selected"],
        serde_json::json!(["src", "src-main", "src-main"]),
        "duplicate and overlapping ranges are legal"
    );
    assert_eq!(
        serde_json::from_value::<TreeSelectCard>(json).expect("parse"),
        card
    );

    let answer = TreeSelectAnswer {
        selected: Vec::new(),
    };
    assert_eq!(
        serde_json::to_value(answer).expect("serialize"),
        serde_json::json!({"selected": []})
    );
}

#[test]
fn tree_select_expands_a_group_to_descendant_leaves() {
    let expanded = tree_card()
        .expand_selection(&["src".to_string()])
        .expect("expand group");
    assert_eq!(
        expanded,
        std::collections::HashSet::from(["src-main".to_string(), "src-lib".to_string()])
    );
}

#[test]
fn tree_select_expands_ranges_across_multiple_roots() {
    let expanded = tree_card()
        .expand_selection(&["src-lib".to_string(), "readme".to_string()])
        .expect("expand ranges in separate roots");
    assert_eq!(
        expanded,
        std::collections::HashSet::from(["src-lib".to_string(), "readme".to_string()])
    );
}

#[test]
fn tree_select_expansion_unions_nested_and_overlapping_ranges() {
    let card = TreeSelectCard {
        title: "Nested tree".to_string(),
        detail: None,
        roots: vec![TreeNode::Group {
            id: "root".to_string(),
            label: "root".to_string(),
            detail: None,
            children: vec![
                TreeNode::Leaf {
                    id: "a".to_string(),
                    label: "a".to_string(),
                    detail: None,
                },
                TreeNode::Group {
                    id: "nested".to_string(),
                    label: "nested".to_string(),
                    detail: None,
                    children: vec![
                        TreeNode::Leaf {
                            id: "b".to_string(),
                            label: "b".to_string(),
                            detail: None,
                        },
                        TreeNode::Leaf {
                            id: "c".to_string(),
                            label: "c".to_string(),
                            detail: None,
                        },
                    ],
                },
            ],
        }],
        selected: Vec::new(),
    };
    let selected = [
        "root".to_string(),
        "nested".to_string(),
        "b".to_string(),
        "b".to_string(),
    ];
    let expanded = card
        .expand_selection(&selected)
        .expect("expand overlapping ranges");
    assert_eq!(
        expanded,
        std::collections::HashSet::from(["a".to_string(), "b".to_string(), "c".to_string()])
    );
}

#[test]
fn tree_select_expands_empty_input_to_an_empty_set() {
    let expanded = tree_card()
        .expand_selection(&[])
        .expect("expand empty selection");
    assert!(expanded.is_empty());
}

#[test]
fn tree_select_expansion_rejects_unknown_ids() {
    let selected = ["src-main".to_string(), "missing".to_string()];
    let error = tree_card()
        .expand_selection(&selected)
        .expect_err("unknown ids must not be dropped");
    assert_eq!(error, "selected id `missing` does not name a tree node");
}

#[test]
fn tree_select_rejects_invalid_structure_and_references() {
    let mut empty_roots = tree_card();
    empty_roots.roots.clear();
    assert!(
        empty_roots
            .validate()
            .unwrap_err()
            .contains("at least one root")
    );

    let mut empty_group = tree_card();
    let TreeNode::Group { children, .. } = &mut empty_group.roots[0] else {
        panic!("group fixture")
    };
    children.clear();
    assert!(
        empty_group
            .validate()
            .unwrap_err()
            .contains("has no children")
    );

    let mut duplicate = tree_card();
    let TreeNode::Leaf { id, .. } = &mut duplicate.roots[1] else {
        panic!("leaf fixture")
    };
    *id = "src-main".to_string();
    assert!(
        duplicate
            .validate()
            .unwrap_err()
            .contains("duplicate tree node id")
    );

    let mut empty_id = tree_card();
    let TreeNode::Group { id, .. } = &mut empty_id.roots[0] else {
        panic!("group fixture")
    };
    id.clear();
    assert!(
        empty_id
            .validate()
            .unwrap_err()
            .contains("must not be empty")
    );

    let mut unknown = tree_card();
    unknown.selected.push("missing".to_string());
    assert!(
        unknown
            .validate()
            .unwrap_err()
            .contains("does not name a tree node")
    );

    let mut missing_selected = serde_json::to_value(tree_card()).expect("serialize");
    missing_selected.as_object_mut().unwrap().remove("selected");
    assert!(serde_json::from_value::<TreeSelectCard>(missing_selected).is_err());
}

#[test]
fn tree_select_rejects_children_on_leaves() {
    let payload = serde_json::json!({
        "title": "Tree",
        "roots": [{
            "kind": "leaf",
            "id": "a",
            "label": "A",
            "children": [{"kind": "leaf", "id": "b", "label": "B"}]
        }],
        "selected": []
    });
    assert!(serde_json::from_value::<TreeSelectCard>(payload).is_err());
}

#[test]
fn tree_select_rejects_null_details_on_the_card_and_both_node_kinds() {
    for detail in ["card", "group", "leaf"] {
        let mut payload = serde_json::to_value(tree_card()).expect("serialize");
        match detail {
            "card" => payload["detail"] = serde_json::Value::Null,
            "group" => payload["roots"][0]["detail"] = serde_json::Value::Null,
            "leaf" => payload["roots"][0]["children"][0]["detail"] = serde_json::Value::Null,
            _ => unreachable!(),
        }
        assert!(
            serde_json::from_value::<TreeSelectCard>(payload).is_err(),
            "{detail} detail must be absent or a string, never null"
        );
    }
}
