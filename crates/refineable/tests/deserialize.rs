extern crate gpui_refineable as refineable;

use refineable::{IsEmpty, Refineable};
use serde::Deserialize;

#[derive(Clone, Refineable)]
#[refineable(Deserialize)]
struct Padding {
    left: u32,
}

#[derive(Clone, Refineable)]
#[refineable(Deserialize)]
struct Label {
    size: u32,
    #[refineable]
    padding: Padding,
}

#[test]
fn a_deserialized_refinement_may_omit_nested_fields() {
    let refinement: LabelRefinement = serde_json::from_str(r#"{ "size": 16 }"#).unwrap();

    assert_eq!(refinement.size, Some(16));
    assert!(refinement.padding.is_empty());
    let mut label = Label {
        size: 12,
        padding: Padding { left: 4 },
    };
    label.refine(&refinement);
    assert_eq!(label.size, 16);
    assert_eq!(label.padding.left, 4);
}

#[derive(Clone, Refineable)]
#[refineable(serde::Deserialize)]
struct QualifiedLabel {
    #[refineable]
    padding: Padding,
}

#[test]
fn qualified_deserialize_can_omit_a_nested_refinement() {
    let patch: QualifiedLabelRefinement = serde_json::from_str("{}").unwrap();
    let mut label = QualifiedLabel {
        padding: Padding { left: 4 },
    };
    label.refine(&patch);
    assert_eq!(label.padding.left, 4);
}

#[derive(Clone, Refineable)]
#[refineable(::serde::Serialize)]
struct Position {
    x: u32,
    y: u32,
}

#[test]
fn qualified_serialize_omits_unspecified_fields() {
    let position = Position { x: 0, y: 8 };
    let refinement = position.subtract(&PositionRefinement {
        x: Some(4),
        y: Some(8),
    });
    assert_eq!(
        serde_json::to_value(refinement).unwrap(),
        serde_json::json!({ "x": 0 })
    );
}
