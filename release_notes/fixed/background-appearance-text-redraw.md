gpui: Redraw text when `Window::set_background_appearance` switches it between subpixel
and grayscale rendering, instead of keeping the old text until something else redraws
the window.
