gpui_scheduler: Time out `block_with_timeout` in tests when the future waits for
a timer that ends after the timeout. The test clock used to jump to that timer,
so for example an `on_app_quit` task that sleeps for ten seconds seemed to finish
within `SHUTDOWN_TIMEOUT`.
