gpui_scheduler: Poll the future at least once in `block_with_timeout` in tests.
For about one in a thousand seeds, a test shut down without running its
`on_app_quit` tasks at all.
