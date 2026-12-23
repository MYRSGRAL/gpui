gpui: Tapping a modifier that starts a longer key binding, such as `shift shift`, no
longer calls `on_key_down` listeners when the binding isn't completed.
