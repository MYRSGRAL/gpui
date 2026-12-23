gpui_platform_linux: Tell the Wayland compositor about a new client inset at once. A window
that started to draw its own shadow was placed as if the shadow were a part of it, and grew by
the shadow's width when it was focused.
