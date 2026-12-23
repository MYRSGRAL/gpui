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
