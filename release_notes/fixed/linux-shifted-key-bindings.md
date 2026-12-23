gpui_platform_linux: On X11 and Wayland, `KeyBinding::load` now matches shifted
digits and symbols. On a US layout, it stores and shows `alt-shift-1` as `alt-!`.
Reload bindings in `App::on_keyboard_layout_change`. On Wayland the first
keymap can arrive after startup.
