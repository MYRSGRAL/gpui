extern crate gpui_refineable as refineable;

use refineable::Refineable;

#[derive(Clone, Refineable)]
struct Size<T: Clone + Default + PartialEq> {
    width: T,
}

#[derive(Clone, Refineable)]
struct Frame<T>
where
    T: Clone + Default + PartialEq,
{
    #[refineable]
    size: Size<T>,
}

#[test]
fn a_refinement_keeps_the_where_clause_of_its_struct() {
    let mut frame = Frame {
        size: Size { width: 4 },
    };
    frame.refine(&FrameRefinement {
        size: SizeRefinement { width: Some(8) },
    });

    assert_eq!(frame.size.width, 8);
}
