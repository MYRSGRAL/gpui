extern crate gpui_refineable as refineable;

use refineable::Refineable;

#[derive(Clone, Refineable)]
struct Palette<T = u32, const N: usize = 2>
where
    T: Clone + PartialEq,
    [T; N]: Default,
{
    colors: [T; N],
}

#[derive(Clone, Refineable)]
struct Theme {
    #[refineable]
    palette: Palette,
}

#[test]
fn nested_refinement_uses_the_fields_default_generic_arguments() {
    let mut theme = Theme {
        palette: Palette { colors: [1, 2] },
    };
    theme.refine(&ThemeRefinement {
        palette: PaletteRefinement {
            colors: Some([3, 4]),
        },
    });
    assert_eq!(theme.palette.colors, [3, 4]);
}

#[test]
fn refinement_accepts_partial_and_explicit_generic_arguments() {
    let pair: PaletteRefinement<u8> = PaletteRefinement {
        colors: Some([1, 2]),
    };
    let triple: PaletteRefinement<u8, 3> = PaletteRefinement {
        colors: Some([3, 4, 5]),
    };
    assert_eq!(Palette::from(pair).colors, [1, 2]);
    assert_eq!(Palette::from(triple).colors, [3, 4, 5]);
}
