gpui: Redraw a hand-written `View` when its entity is notified, even if its `render`
doesn't read the entity. An animation in such a view stopped after the first frame.
