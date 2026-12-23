gpui_platform_linux: Keep a Wayland trackpad scroll going when a diagonal
gesture continues along one axis. Report the end of the gesture once, even
when the compositor sends the scroll source after the stop.
