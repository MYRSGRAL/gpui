gpui: `App::observe_keystrokes` reports the key contexts of a keystroke that runs
its own action after waiting for a longer key binding. They used to be empty.
