extern crate gpui_refineable as refineable;

use refineable::Refineable;

mod spacing {
    use refineable::Refineable;

    #[derive(Clone, Refineable)]
    pub(crate) struct Padding {
        pub(crate) left: u32,
    }
}

#[derive(Clone, Refineable)]
struct Label {
    #[refineable]
    padding: spacing::Padding,
}

#[test]
fn a_nested_field_can_name_its_type_by_path() {
    let mut label = Label {
        padding: spacing::Padding { left: 4 },
    };
    label.refine(&LabelRefinement {
        padding: spacing::PaddingRefinement { left: Some(8) },
    });

    assert_eq!(label.padding.left, 8);
}
