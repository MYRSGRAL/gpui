gpui_platform_linux: Keep rendering on the GPU that the desktop uses when the first window
can't be opened, for example because the compositor has no layer shell, and when a later window
recovers from a lost GPU device.
