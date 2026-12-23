gpui: Keep a `list` in place after `ListState::scroll_to_reveal_item` when the row right
above the viewport is replaced or changes its height. The list was anchored to that
hidden row and moved with it.
