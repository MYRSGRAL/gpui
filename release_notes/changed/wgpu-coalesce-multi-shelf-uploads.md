gpui_renderer_wgpu: Coalesce varying-height glyph and icon uploads across
multiple atlas shelves on both BGRA and RGBA textures, and shrink idle upload
staging buffers after 64 low-usage frames.
