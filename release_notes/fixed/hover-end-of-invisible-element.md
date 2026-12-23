gpui: Call `on_hover` listeners with `false` when the pointer leaves an element that became
`.invisible()` while it was hovered. Such an element stayed hovered for as long as it was invisible.
