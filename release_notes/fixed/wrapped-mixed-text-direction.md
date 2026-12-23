gpui: Keep the caret on the correct side of a letter when text in both directions wraps.
At the end of a wrapped Hebrew or Arabic paragraph with a number or a Latin word in it,
the caret could be drawn before the last letter instead of after it.
