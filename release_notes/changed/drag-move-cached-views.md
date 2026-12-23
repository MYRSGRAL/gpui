gpui: Moving the pointer during a drag keeps cached views instead of redrawing
the whole window. A cached view redraws when the pointer is over one of its
`drag_over` or `group_drag_over` styles, or when it is notified. Call
`cx.notify()` in `on_drag_move` listeners that change what a cached view shows.
