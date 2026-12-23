gpui_platform_linux: On X11, ignore invalid `Xft.dpi` values (zero, negative,
non-finite, or subnormal) and fall back to RandR or `1.0`.
