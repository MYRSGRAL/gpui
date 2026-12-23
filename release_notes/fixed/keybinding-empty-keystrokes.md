gpui: Return an `InvalidKeystrokeError` when loading a `KeyBinding` from an
empty or whitespace-only string. Previously, `KeyBinding::load` accepted `""`
and whitespace-only input as a zero-keystroke binding (and `KeyBinding::new`
did not panic).
