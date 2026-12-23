mod binding;
mod context;

pub use binding::*;
pub use context::*;

use crate::{Action, AsKeystroke, KeybindingKeystroke, Keystroke, Unbind, is_no_action, is_unbind};
use gpui_util::collections::{FxHashMap, TypeIdHashMap};
use itertools::{Either, Itertools as _};
use smallvec::SmallVec;

/// An opaque identifier of which version of the keymap is currently active.
/// The keymap's version is changed whenever bindings are added or removed.
#[derive(Copy, Clone, Eq, PartialEq, Default)]
pub struct KeymapVersion(usize);

// Для коротких карт полный проход дешевле двух поисков и слияния результатов.
const LINEAR_KEYMAP_LIMIT: usize = 16;

/// A collection of key bindings for the user's application.
#[derive(Default)]
pub struct Keymap {
    bindings: Vec<KeyBinding>,
    binding_indices_by_action_id: TypeIdHashMap<SmallVec<[usize; 3]>>,
    binding_indices_by_first_key: FxHashMap<String, Vec<usize>>,
    disabled_binding_indices: Vec<usize>,
    version: KeymapVersion,
}

/// Index of a binding within a keymap.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct BindingIndex(usize);

fn binding_source_precedence(binding: &KeyBinding) -> u32 {
    binding.meta.map_or(0, |meta| meta.0)
}

fn disabled_binding_matches_context(disabled_binding: &KeyBinding, binding: &KeyBinding) -> bool {
    match (
        &disabled_binding.context_predicate,
        &binding.context_predicate,
    ) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(disabled_predicate), Some(predicate)) => disabled_predicate.is_superset(predicate),
    }
}

/// The keystrokes that are matched against input. On Windows, how they're displayed
/// depends on how the binding was loaded.
fn typed_keystrokes(binding: &KeyBinding) -> impl Iterator<Item = &Keystroke> {
    binding.keystrokes.iter().map(KeybindingKeystroke::inner)
}

fn binding_is_unbound(disabled_binding: &KeyBinding, binding: &KeyBinding) -> bool {
    typed_keystrokes(disabled_binding).eq(typed_keystrokes(binding))
        && disabled_binding
            .action()
            .as_any()
            .downcast_ref::<Unbind>()
            .is_some_and(|unbind| unbind.0.as_ref() == binding.action.name())
}

impl Keymap {
    /// Create a new keymap with the given bindings.
    pub fn new(bindings: Vec<KeyBinding>) -> Self {
        let mut this = Self::default();
        this.add_bindings(bindings);
        this
    }

    /// Get the current version of the keymap.
    pub fn version(&self) -> KeymapVersion {
        self.version
    }

    /// Add more bindings to the keymap.
    pub fn add_bindings<T: IntoIterator<Item = KeyBinding>>(&mut self, bindings: T) {
        for binding in bindings {
            let ix = self.bindings.len();
            let action_id = binding.action().as_any().type_id();
            if is_no_action(&*binding.action) || is_unbind(&*binding.action) {
                self.disabled_binding_indices.push(ix);
            } else {
                self.binding_indices_by_action_id
                    .entry(action_id)
                    .or_default()
                    .push(ix);
            }
            self.bindings.push(binding);

            if ix == LINEAR_KEYMAP_LIMIT {
                for existing in 0..=ix {
                    self.index_first_key(existing);
                }
            } else if ix > LINEAR_KEYMAP_LIMIT {
                self.index_first_key(ix);
            }
        }

        self.version.0 += 1;
    }

    fn index_first_key(&mut self, ix: usize) {
        let Some(first) = self.bindings[ix].keystrokes().first() else {
            return;
        };
        // На Windows отображаемая клавиша может отличаться от используемой в should_match.
        let key = &first.inner().key;
        if let Some(indices) = self.binding_indices_by_first_key.get_mut(key) {
            indices.push(ix);
        } else {
            self.binding_indices_by_first_key
                .insert(key.clone(), vec![ix]);
        }
    }

    /// Reset this keymap to its initial state.
    pub fn clear(&mut self) {
        self.bindings.clear();
        self.binding_indices_by_action_id.clear();
        self.binding_indices_by_first_key.clear();
        self.disabled_binding_indices.clear();
        self.version.0 += 1;
    }

    /// Iterate over all bindings, in the order they were added.
    pub fn bindings(&self) -> impl DoubleEndedIterator<Item = &KeyBinding> + ExactSizeIterator {
        self.bindings.iter()
    }

    fn action_candidates<'a>(
        &'a self,
        action: &'a dyn Action,
    ) -> impl DoubleEndedIterator<Item = (usize, &'a KeyBinding)> + 'a {
        self.binding_indices_by_action_id
            .get(&action.type_id())
            .map_or(&[] as _, SmallVec::as_slice)
            .iter()
            .filter_map(move |&ix| {
                let binding = &self.bindings[ix];
                binding.action().partial_eq(action).then_some((ix, binding))
            })
    }

    /// Iterate over all bindings for the given action, in the order they were added. For display,
    /// the last binding should take precedence.
    pub fn bindings_for_action<'a>(
        &'a self,
        action: &'a dyn Action,
    ) -> impl 'a + DoubleEndedIterator<Item = &'a KeyBinding> {
        self.action_candidates(action).filter_map(|(ix, binding)| {
            let source_precedence = binding_source_precedence(binding);

            for &disabled_ix in &self.disabled_binding_indices {
                if disabled_ix > ix {
                    let disabled_binding = &self.bindings[disabled_ix];
                    if !typed_keystrokes(disabled_binding).eq(typed_keystrokes(binding)) {
                        continue;
                    }

                    if is_no_action(&*disabled_binding.action) {
                        if binding_source_precedence(disabled_binding) <= source_precedence
                            && disabled_binding_matches_context(disabled_binding, binding)
                        {
                            return None;
                        }
                    } else if is_unbind(&*disabled_binding.action)
                        && disabled_binding_matches_context(disabled_binding, binding)
                        && binding_is_unbound(disabled_binding, binding)
                    {
                        return None;
                    }
                }
            }

            Some(binding)
        })
    }

    /// Returns bindings that dispatch this action in the given context, in registration order.
    /// Leaves out a multi-keystroke binding if its first keystrokes run another binding.
    pub fn bindings_for_action_in_context<'a>(
        &'a self,
        action: &'a dyn Action,
        context: &'a [KeyContext],
    ) -> impl DoubleEndedIterator<Item = &'a KeyBinding> {
        // Только в активном контексте известно, не подавляет ли NoAction сам Unbind.
        // Соседние привязки одного сочетания в разных контекстах имеют одного победителя.
        let mut previous = None;
        self.action_candidates(action)
            .filter_map(move |(ix, binding)| {
                let keystrokes = binding.keystrokes();
                let winner = match previous {
                    Some((keys, winner)) if keys == keystrokes => winner,
                    _ => {
                        let winner = self.shortcut_winner(keystrokes, context);
                        previous = Some((keystrokes, winner));
                        winner
                    }
                };
                (winner == Some(BindingIndex(ix))
                    && (1..keystrokes.len())
                        .all(|len| self.input_matches(&keystrokes[..len], context).1))
                .then_some(binding)
            })
    }

    fn shortcut_winner(
        &self,
        keystrokes: &[KeybindingKeystroke],
        context: &[KeyContext],
    ) -> Option<BindingIndex> {
        let mut candidates = self.input_candidates(keystrokes).peekable();
        // Безусловный пользовательский null в начале списка подавляет все более
        // старые привязки этого сочетания на любой глубине контекста.
        if let Some((_, first)) = candidates.peek()
            && first.context_predicate.is_none()
            && binding_source_precedence(first) == 0
            && is_no_action(first.action())
            && first.match_keystrokes(keystrokes) == Some(false)
        {
            return None;
        }
        self.resolve_bindings_for_input(keystrokes, context, candidates)
            .0
            .first()
            .map(|(ix, _)| *ix)
    }

    fn input_candidates(
        &self,
        input: &[impl AsKeystroke],
    ) -> impl Iterator<Item = (usize, &KeyBinding)> {
        if self.bindings.len() <= LINEAR_KEYMAP_LIMIT || input.is_empty() {
            return Either::Left(self.bindings().enumerate().rev());
        }
        let first = input[0].as_keystroke();
        let indices = |key: &str| {
            self.binding_indices_by_first_key
                .get(key)
                .map_or(&[] as &[_], Vec::as_slice)
        };
        let physical = indices(&first.key);
        let character = first
            .key_char
            .as_deref()
            .filter(|&key| key != first.key)
            .map_or(&[] as &[_], indices);

        // Обе клавиши могут совпасть. Сохраняем общий приоритет, включая null и Unbind.
        Either::Right(
            physical
                .iter()
                .rev()
                .merge_by(character.iter().rev(), |a, b| a > b)
                .map(|&ix| (ix, &self.bindings[ix])),
        )
    }

    /// Returns all bindings that might match the input without checking context. The bindings
    /// returned in precedence order (reverse of the order they were added to the keymap).
    pub fn all_bindings_for_input(&self, input: &[Keystroke]) -> Vec<KeyBinding> {
        self.input_candidates(input)
            .map(|(_, binding)| binding)
            .filter(|binding| {
                binding
                    .match_keystrokes(input)
                    .is_some_and(|pending| !pending)
            })
            .cloned()
            .collect()
    }

    /// Returns a list of bindings that match the given input, and a boolean indicating whether or
    /// not more bindings might match if the input was longer. Bindings are returned in precedence
    /// order (higher precedence first, reverse of the order they were added to the keymap).
    ///
    /// Precedence is defined by the depth in the tree (matches on the Editor take precedence over
    /// matches on the Pane, then the Workspace, etc.). Bindings with no context are treated as the
    /// same as the deepest context.
    ///
    /// In the case of multiple bindings at the same depth, the ones added to the keymap later take
    /// precedence. User bindings are added after built-in bindings so that they take precedence.
    ///
    /// If a binding has been disabled with `"x": null` it will not be returned. Disabled bindings
    /// are evaluated with the same precedence rules so you can disable a rule in a given context
    /// only. A disabled binding only suppresses bindings from sources with equal or weaker
    /// precedence: a base keymap null hides default bindings, but user bindings still apply.
    pub fn bindings_for_input(
        &self,
        input: &[impl AsKeystroke],
        context_stack: &[KeyContext],
    ) -> (SmallVec<[KeyBinding; 1]>, bool) {
        let (bindings, pending) = self.input_matches(input, context_stack);
        (
            bindings
                .into_iter()
                .map(|(_, binding)| binding.clone())
                .collect(),
            pending,
        )
    }

    fn input_matches(
        &self,
        input: &[impl AsKeystroke],
        context_stack: &[KeyContext],
    ) -> (SmallVec<[(BindingIndex, &KeyBinding); 1]>, bool) {
        // На коротких картах не проверяем вариант Either для каждой привязки.
        if self.bindings.len() <= LINEAR_KEYMAP_LIMIT {
            self.resolve_bindings_for_input(input, context_stack, self.bindings().enumerate().rev())
        } else {
            self.resolve_bindings_for_input(input, context_stack, self.input_candidates(input))
        }
    }

    /// Same as `bindings_for_input`, but only looks at `keymap_bindings` instead of the whole
    /// keymap, and returns each binding with its keymap index.
    ///
    /// `keymap_bindings` must be in reverse keymap order and include every binding that could
    /// match `input`. For example, leaving out a `null` binding would make the binding it disables
    /// look like it wins.
    fn resolve_bindings_for_input<'a>(
        &self,
        input: &[impl AsKeystroke],
        context_stack: &[KeyContext],
        keymap_bindings: impl IntoIterator<Item = (usize, &'a KeyBinding)>,
    ) -> (SmallVec<[(BindingIndex, &'a KeyBinding); 1]>, bool) {
        let mut matched_bindings = SmallVec::<[(usize, BindingIndex, &KeyBinding); 1]>::new();
        let mut newest_pending = None;
        let mut pending_bindings = FxHashMap::<
            SmallVec<[&Keystroke; 2]>,
            SmallVec<[(usize, BindingIndex, &KeyBinding); 1]>,
        >::default();

        for (ix, binding) in keymap_bindings {
            let Some(pending) = binding.match_keystrokes(input) else {
                continue;
            };
            if pending && newest_pending.is_some() {
                continue;
            }
            let Some(depth) = self.binding_enabled(binding, context_stack) else {
                continue;
            };

            if !pending {
                matched_bindings.push((depth, BindingIndex(ix), binding));
            } else if self.disabled_binding_indices.is_empty() {
                // In reverse keymap order the first enabled chord is the newest. Without
                // NoAction or Unbind, no other binding can remove it from its group.
                newest_pending = Some(BindingIndex(ix));
            } else {
                pending_bindings
                    .entry(typed_keystrokes(binding).collect())
                    .or_default()
                    .push((depth, BindingIndex(ix), binding));
            }
        }

        let bindings = Self::remove_disabled_bindings(matched_bindings);
        let first_binding_index = bindings.first().map(|(ix, _)| *ix);

        // Wait for more input only if it can complete a binding that dispatch would run. A binding
        // for the current input takes precedence over longer bindings that were added before it.
        let takes_precedence = |ix| first_binding_index.is_none_or(|first_ix| ix > first_ix);
        let pending = newest_pending.is_some_and(takes_precedence)
            || pending_bindings.into_values().any(|same_keystrokes| {
                Self::remove_disabled_bindings(same_keystrokes)
                    .iter()
                    .any(|(ix, _)| takes_precedence(*ix))
            });

        (bindings, pending)
    }

    /// Sorts bindings that match the same input by precedence and removes those disabled by a
    /// `null` or `Unbind` binding, along with the disabling bindings themselves.
    fn remove_disabled_bindings(
        mut matched_bindings: SmallVec<[(usize, BindingIndex, &KeyBinding); 1]>,
    ) -> SmallVec<[(BindingIndex, &KeyBinding); 1]> {
        matched_bindings.sort_by(|(depth_a, ix_a, _), (depth_b, ix_b, _)| {
            depth_b.cmp(depth_a).then(ix_b.cmp(ix_a))
        });

        let mut bindings: SmallVec<[_; 1]> = SmallVec::new();
        let mut unbound_bindings: Vec<&KeyBinding> = Vec::new();
        // A `NoAction` binding suppresses out-ranked bindings from sources with
        // equal or weaker precedence, while bindings from stronger sources (a
        // smaller meta, e.g. a user binding vs a base keymap null) still apply.
        // Bindings without a meta are treated as user bindings.
        let mut no_action_meta: Option<u32> = None;

        for (_, ix, binding) in matched_bindings {
            let meta = binding_source_precedence(binding);
            if is_no_action(&*binding.action) {
                no_action_meta = Some(no_action_meta.map_or(meta, |existing| existing.min(meta)));
                continue;
            }

            if no_action_meta.is_some_and(|no_action_meta| meta >= no_action_meta) {
                continue;
            }

            if is_unbind(&*binding.action) {
                unbound_bindings.push(binding);
                continue;
            }

            if unbound_bindings
                .iter()
                .any(|disabled_binding| binding_is_unbound(disabled_binding, binding))
            {
                continue;
            }

            bindings.push((ix, binding));
        }

        bindings
    }

    /// Check if the given binding is enabled, given a certain key context.
    /// Returns the deepest depth at which the binding matches, or None if it doesn't match.
    fn binding_enabled(&self, binding: &KeyBinding, contexts: &[KeyContext]) -> Option<usize> {
        if let Some(predicate) = &binding.context_predicate {
            predicate.depth_of(contexts)
        } else {
            Some(contexts.len())
        }
    }

    /// Find the bindings that can follow the current input sequence, in precedence order. Only
    /// includes bindings that dispatch would run for their full keystrokes, so bindings disabled
    /// with `null` or `Unbind` are left out.
    pub fn possible_next_bindings_for_input(
        &self,
        input: &[Keystroke],
        context_stack: &[KeyContext],
    ) -> Vec<KeyBinding> {
        let mut bindings_extending_input = SmallVec::<[(usize, &KeyBinding); 2]>::new();
        let mut candidates = SmallVec::<[(usize, usize, &KeyBinding); 2]>::new();
        let mut disablers = SmallVec::<[(usize, BindingIndex, &KeyBinding); 1]>::new();
        for (ix, binding) in self.input_candidates(input) {
            if binding.match_keystrokes(input) != Some(true) {
                continue;
            }
            let Some(depth) = self.binding_enabled(binding, context_stack) else {
                continue;
            };
            // Keep disabling bindings in the resolver, but never offer them as hints.
            bindings_extending_input.push((ix, binding));
            if is_no_action(&*binding.action) || is_unbind(&*binding.action) {
                disablers.push((depth, BindingIndex(ix), binding));
            } else {
                candidates.push((depth, ix, binding));
            }
        }

        let mut full_input = SmallVec::<[&Keystroke; 4]>::new();
        candidates.retain(|&mut (depth, ix, binding)| {
            // The prefix already matched. With one key left, only a disabling binding
            // matching that final key can suppress this hint.
            if let [next] = &binding.keystrokes()[input.len()..] {
                let mut matches = SmallVec::new();
                for &disabler @ (_, _, other) in &disablers {
                    if other.keystrokes.len() == binding.keystrokes.len()
                        && next.inner().should_match(&other.keystrokes[input.len()])
                    {
                        matches.push(disabler);
                    }
                }
                if matches.is_empty() {
                    return true;
                }
                matches.push((depth, BindingIndex(ix), binding));
                return !Self::remove_disabled_bindings(matches).is_empty();
            }
            // Use the typed input rather than the binding's own keystrokes. A typed keystroke
            // can match through its physical key, like `alt-s`, or the character it produced,
            // like `ß`.
            full_input.clear();
            full_input.extend(input.iter());
            full_input.extend(
                binding.keystrokes[input.len()..]
                    .iter()
                    .map(AsKeystroke::as_keystroke),
            );
            let resolve = |typed: &[&Keystroke]| {
                self.resolve_bindings_for_input(
                    typed,
                    context_stack,
                    bindings_extending_input.iter().copied(),
                )
            };
            // Another binding that runs on fewer keystrokes ends the input before this one.
            if !(input.len() + 1..full_input.len()).all(|len| resolve(&full_input[..len]).1) {
                return false;
            }
            let (dispatched, _) = resolve(&full_input);
            dispatched
                .iter()
                .any(|(dispatched_ix, _)| *dispatched_ix == BindingIndex(ix))
        });
        candidates.sort_unstable_by(|(depth_a, ix_a, _), (depth_b, ix_b, _)| {
            depth_b.cmp(depth_a).then(ix_b.cmp(ix_a))
        });

        candidates
            .iter()
            .map(|&(_, _, binding)| binding.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate as gpui;
    use gpui::{NoAction, Unbind};

    actions!(
        test_only,
        [ActionAlpha, ActionBeta, ActionGamma, ActionDelta,]
    );

    #[test]
    fn test_keymap() {
        let bindings = [
            KeyBinding::new("ctrl-a", ActionAlpha {}, None),
            KeyBinding::new("ctrl-a", ActionBeta {}, Some("pane")),
            KeyBinding::new("ctrl-a", ActionGamma {}, Some("editor && mode==full")),
        ];

        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings.clone());

        // global bindings are enabled in all contexts
        assert_eq!(keymap.binding_enabled(&bindings[0], &[]), Some(0));
        assert_eq!(
            keymap.binding_enabled(&bindings[0], &[KeyContext::parse("terminal").unwrap()]),
            Some(1)
        );

        // contextual bindings are enabled in contexts that match their predicate
        assert_eq!(
            keymap.binding_enabled(&bindings[1], &[KeyContext::parse("barf x=y").unwrap()]),
            None
        );
        assert_eq!(
            keymap.binding_enabled(&bindings[1], &[KeyContext::parse("pane x=y").unwrap()]),
            Some(1)
        );

        assert_eq!(
            keymap.binding_enabled(&bindings[2], &[KeyContext::parse("editor").unwrap()]),
            None
        );
        assert_eq!(
            keymap.binding_enabled(
                &bindings[2],
                &[KeyContext::parse("editor mode=full").unwrap()]
            ),
            Some(1)
        );
    }

    #[test]
    fn test_depth_precedence() {
        let bindings = [
            KeyBinding::new("ctrl-a", ActionBeta {}, Some("pane")),
            KeyBinding::new("ctrl-a", ActionGamma {}, Some("editor")),
        ];

        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        let (result, pending) = keymap.bindings_for_input(
            &[Keystroke::parse("ctrl-a").unwrap()],
            &[
                KeyContext::parse("pane").unwrap(),
                KeyContext::parse("editor").unwrap(),
            ],
        );

        assert!(!pending);
        assert_eq!(result.len(), 2);
        assert!(result[0].action.partial_eq(&ActionGamma {}));
        assert!(result[1].action.partial_eq(&ActionBeta {}));
    }

    #[test]
    fn test_repeated_ancestor_with_negated_child() {
        let mut keymap = Keymap::default();
        keymap.add_bindings([KeyBinding::new(
            "ctrl-a",
            ActionAlpha,
            Some("Pane > (Toolbar && !Editor)"),
        )]);
        let input = [Keystroke::parse("ctrl-a").unwrap()];

        let contexts = ["Workspace", "Pane", "Editor", "Pane", "Toolbar"]
            .map(|context| KeyContext::parse(context).unwrap());
        let (bindings, pending) = keymap.bindings_for_input(&input, &contexts);
        assert!(!pending);
        assert_eq!(bindings.len(), 1);
        assert!(bindings[0].action.partial_eq(&ActionAlpha));

        let contexts = ["Workspace", "Pane", "Pane", "Toolbar", "Editor"]
            .map(|context| KeyContext::parse(context).unwrap());
        let (bindings, pending) = keymap.bindings_for_input(&input, &contexts);
        assert!(!pending);
        assert!(bindings.is_empty());
    }

    #[test]
    fn test_repeated_ancestor_in_positive_chain() {
        let mut keymap = Keymap::default();
        keymap.add_bindings([KeyBinding::new(
            "ctrl-a",
            ActionAlpha,
            Some("Pane > (Pane > Toolbar)"),
        )]);
        let input = [Keystroke::parse("ctrl-a").unwrap()];
        let contexts = ["Workspace", "Pane", "Editor", "Pane", "Toolbar"]
            .map(|context| KeyContext::parse(context).unwrap());

        let (bindings, pending) = keymap.bindings_for_input(&input, &contexts);
        assert!(!pending);
        assert_eq!(bindings.len(), 1);
        assert!(bindings[0].action.partial_eq(&ActionAlpha));
    }

    #[test]
    fn test_repeated_ancestor_matches_middle_candidate() {
        let mut keymap = Keymap::default();
        keymap.add_bindings([KeyBinding::new(
            "ctrl-a",
            ActionAlpha,
            Some("Pane > ((Pane > Toolbar) && !Editor)"),
        )]);
        let input = [Keystroke::parse("ctrl-a").unwrap()];
        let contexts = ["Pane", "Editor", "Pane", "Pane", "Toolbar"]
            .map(|context| KeyContext::parse(context).unwrap());

        let (bindings, pending) = keymap.bindings_for_input(&input, &contexts);
        assert!(!pending);
        assert_eq!(bindings.len(), 1);
        assert!(bindings[0].action.partial_eq(&ActionAlpha));
    }

    #[test]
    fn test_keymap_disabled() {
        let bindings = [
            KeyBinding::new("ctrl-a", ActionAlpha {}, Some("editor")),
            KeyBinding::new("ctrl-b", ActionAlpha {}, Some("editor")),
            KeyBinding::new("ctrl-a", NoAction {}, Some("editor && mode==full")),
            KeyBinding::new("ctrl-b", NoAction {}, None),
        ];

        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        // binding is only enabled in a specific context
        assert!(
            keymap
                .bindings_for_input(
                    &[Keystroke::parse("ctrl-a").unwrap()],
                    &[KeyContext::parse("barf").unwrap()],
                )
                .0
                .is_empty()
        );
        assert!(
            !keymap
                .bindings_for_input(
                    &[Keystroke::parse("ctrl-a").unwrap()],
                    &[KeyContext::parse("editor").unwrap()],
                )
                .0
                .is_empty()
        );

        // binding is disabled in a more specific context
        assert!(
            keymap
                .bindings_for_input(
                    &[Keystroke::parse("ctrl-a").unwrap()],
                    &[KeyContext::parse("editor mode=full").unwrap()],
                )
                .0
                .is_empty()
        );

        // binding is globally disabled
        assert!(
            keymap
                .bindings_for_input(
                    &[Keystroke::parse("ctrl-b").unwrap()],
                    &[KeyContext::parse("barf").unwrap()],
                )
                .0
                .is_empty()
        );
    }

    #[test]
    /// Tests for https://github.com/zed-industries/zed/issues/30259
    fn test_multiple_keystroke_binding_disabled() {
        let bindings = [
            KeyBinding::new("space w w", ActionAlpha {}, Some("workspace")),
            KeyBinding::new("space w w", NoAction {}, Some("editor")),
        ];

        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        let space = || Keystroke::parse("space").unwrap();
        let w = || Keystroke::parse("w").unwrap();

        let space_w = [space(), w()];
        let space_w_w = [space(), w(), w()];

        let workspace_context = || [KeyContext::parse("workspace").unwrap()];

        let editor_workspace_context = || {
            [
                KeyContext::parse("workspace").unwrap(),
                KeyContext::parse("editor").unwrap(),
            ]
        };

        // Ensure `space` results in pending input on the workspace, but not editor
        let space_workspace = keymap.bindings_for_input(&[space()], &workspace_context());
        assert!(space_workspace.0.is_empty());
        assert!(space_workspace.1);

        let space_editor = keymap.bindings_for_input(&[space()], &editor_workspace_context());
        assert!(space_editor.0.is_empty());
        assert!(!space_editor.1);

        // Ensure `space w` results in pending input on the workspace, but not editor
        let space_w_workspace = keymap.bindings_for_input(&space_w, &workspace_context());
        assert!(space_w_workspace.0.is_empty());
        assert!(space_w_workspace.1);

        let space_w_editor = keymap.bindings_for_input(&space_w, &editor_workspace_context());
        assert!(space_w_editor.0.is_empty());
        assert!(!space_w_editor.1);

        // Ensure `space w w` results in the binding in the workspace, but not in the editor
        let space_w_w_workspace = keymap.bindings_for_input(&space_w_w, &workspace_context());
        assert!(!space_w_w_workspace.0.is_empty());
        assert!(!space_w_w_workspace.1);

        let space_w_w_editor = keymap.bindings_for_input(&space_w_w, &editor_workspace_context());
        assert!(space_w_w_editor.0.is_empty());
        assert!(!space_w_w_editor.1);

        // Now test what happens if we have another binding defined AFTER the NoAction
        // that should result in pending
        let bindings = [
            KeyBinding::new("space w w", ActionAlpha {}, Some("workspace")),
            KeyBinding::new("space w w", NoAction {}, Some("editor")),
            KeyBinding::new("space w x", ActionAlpha {}, Some("editor")),
        ];
        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        let space_editor = keymap.bindings_for_input(&[space()], &editor_workspace_context());
        assert!(space_editor.0.is_empty());
        assert!(space_editor.1);

        // Now test what happens if we have another binding defined BEFORE the NoAction
        // that should result in pending
        let bindings = [
            KeyBinding::new("space w w", ActionAlpha {}, Some("workspace")),
            KeyBinding::new("space w x", ActionAlpha {}, Some("editor")),
            KeyBinding::new("space w w", NoAction {}, Some("editor")),
        ];
        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        let space_editor = keymap.bindings_for_input(&[space()], &editor_workspace_context());
        assert!(space_editor.0.is_empty());
        assert!(space_editor.1);

        // Now test what happens if we have another binding defined at a higher context
        // that should result in pending
        let bindings = [
            KeyBinding::new("space w w", ActionAlpha {}, Some("workspace")),
            KeyBinding::new("space w x", ActionAlpha {}, Some("workspace")),
            KeyBinding::new("space w w", NoAction {}, Some("editor")),
        ];
        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        let space_editor = keymap.bindings_for_input(&[space()], &editor_workspace_context());
        assert!(space_editor.0.is_empty());
        assert!(space_editor.1);
    }

    #[test]
    fn test_override_multikey() {
        let bindings = [
            KeyBinding::new("ctrl-w left", ActionAlpha {}, Some("editor")),
            KeyBinding::new("ctrl-w", NoAction {}, Some("editor")),
        ];

        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        // Ensure `space` results in pending input on the workspace, but not editor
        let (result, pending) = keymap.bindings_for_input(
            &[Keystroke::parse("ctrl-w").unwrap()],
            &[KeyContext::parse("editor").unwrap()],
        );
        assert!(result.is_empty());
        assert!(pending);

        let bindings = [
            KeyBinding::new("ctrl-w left", ActionAlpha {}, Some("editor")),
            KeyBinding::new("ctrl-w", ActionBeta {}, Some("editor")),
        ];

        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        // Ensure `space` results in pending input on the workspace, but not editor
        let (result, pending) = keymap.bindings_for_input(
            &[Keystroke::parse("ctrl-w").unwrap()],
            &[KeyContext::parse("editor").unwrap()],
        );
        assert_eq!(result.len(), 1);
        assert!(!pending);
    }

    #[test]
    fn test_simple_disable() {
        let bindings = [
            KeyBinding::new("ctrl-x", ActionAlpha {}, Some("editor")),
            KeyBinding::new("ctrl-x", NoAction {}, Some("editor")),
        ];

        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        // Ensure `space` results in pending input on the workspace, but not editor
        let (result, pending) = keymap.bindings_for_input(
            &[Keystroke::parse("ctrl-x").unwrap()],
            &[KeyContext::parse("editor").unwrap()],
        );
        assert!(result.is_empty());
        assert!(!pending);
    }

    #[test]
    fn test_disable_weaker_sources_only() {
        const USER: KeyBindingMetaIndex = KeyBindingMetaIndex(0);
        const VIM: KeyBindingMetaIndex = KeyBindingMetaIndex(1);
        const BASE: KeyBindingMetaIndex = KeyBindingMetaIndex(2);
        const DEFAULT: KeyBindingMetaIndex = KeyBindingMetaIndex(3);

        let editor_context = || [KeyContext::parse("editor").unwrap()];
        let ctrl_x = || [Keystroke::parse("ctrl-x").unwrap()];

        // A base keymap null disables a default binding in the same context.
        let mut keymap = Keymap::default();
        keymap.add_bindings([
            KeyBinding::new("ctrl-x", ActionAlpha {}, Some("editor")).with_meta(DEFAULT),
            KeyBinding::new("ctrl-x", NoAction {}, Some("editor")).with_meta(BASE),
        ]);
        let (result, _) = keymap.bindings_for_input(&ctrl_x(), &editor_context());
        assert!(result.is_empty());

        // A user binding is not affected by base keymap or default nulls.
        let mut keymap = Keymap::default();
        keymap.add_bindings([
            KeyBinding::new("ctrl-x", NoAction {}, Some("editor")).with_meta(DEFAULT),
            KeyBinding::new("ctrl-x", NoAction {}, Some("editor")).with_meta(BASE),
            KeyBinding::new("ctrl-x", ActionBeta {}, None).with_meta(USER),
        ]);
        let (result, _) = keymap.bindings_for_input(&ctrl_x(), &editor_context());
        assert_eq!(result.len(), 1);
        assert!(result[0].action.partial_eq(&ActionBeta {}));

        // A user binding at a shallower context is not disabled by a deeper
        // base keymap null.
        let mut keymap = Keymap::default();
        keymap.add_bindings([
            KeyBinding::new("ctrl-x", NoAction {}, Some("editor")).with_meta(BASE),
            KeyBinding::new("ctrl-x", ActionBeta {}, Some("workspace")).with_meta(USER),
        ]);
        let (result, _) = keymap.bindings_for_input(
            &ctrl_x(),
            &[
                KeyContext::parse("workspace").unwrap(),
                KeyContext::parse("editor").unwrap(),
            ],
        );
        assert_eq!(result.len(), 1);
        assert!(result[0].action.partial_eq(&ActionBeta {}));

        // A vim binding survives a base keymap null, and a user null disables
        // everything.
        let mut keymap = Keymap::default();
        keymap.add_bindings([
            KeyBinding::new("ctrl-x", ActionAlpha {}, Some("editor")).with_meta(DEFAULT),
            KeyBinding::new("ctrl-x", NoAction {}, Some("editor")).with_meta(BASE),
            KeyBinding::new("ctrl-x", ActionGamma {}, Some("editor")).with_meta(VIM),
        ]);
        let (result, _) = keymap.bindings_for_input(&ctrl_x(), &editor_context());
        assert_eq!(result.len(), 1);
        assert!(result[0].action.partial_eq(&ActionGamma {}));

        let mut keymap = Keymap::default();
        keymap.add_bindings([
            KeyBinding::new("ctrl-x", ActionAlpha {}, Some("editor")).with_meta(DEFAULT),
            KeyBinding::new("ctrl-x", ActionGamma {}, Some("editor")).with_meta(VIM),
            KeyBinding::new("ctrl-x", NoAction {}, Some("editor")).with_meta(USER),
        ]);
        let (result, _) = keymap.bindings_for_input(&ctrl_x(), &editor_context());
        assert!(result.is_empty());
    }

    #[test]
    fn test_fail_to_disable() {
        // disabled at the wrong level
        let bindings = [
            KeyBinding::new("ctrl-x", ActionAlpha {}, Some("editor")),
            KeyBinding::new("ctrl-x", NoAction {}, Some("workspace")),
        ];

        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        // Ensure `space` results in pending input on the workspace, but not editor
        let (result, pending) = keymap.bindings_for_input(
            &[Keystroke::parse("ctrl-x").unwrap()],
            &[
                KeyContext::parse("workspace").unwrap(),
                KeyContext::parse("editor").unwrap(),
            ],
        );
        assert_eq!(result.len(), 1);
        assert!(!pending);
    }

    #[test]
    fn test_disable_deeper() {
        let bindings = [
            KeyBinding::new("ctrl-x", ActionAlpha {}, Some("workspace")),
            KeyBinding::new("ctrl-x", NoAction {}, Some("editor")),
        ];

        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        // Ensure `space` results in pending input on the workspace, but not editor
        let (result, pending) = keymap.bindings_for_input(
            &[Keystroke::parse("ctrl-x").unwrap()],
            &[
                KeyContext::parse("workspace").unwrap(),
                KeyContext::parse("editor").unwrap(),
            ],
        );
        assert_eq!(result.len(), 0);
        assert!(!pending);
    }

    #[test]
    fn test_pending_match_enabled() {
        let bindings = [
            KeyBinding::new("ctrl-x", ActionBeta, Some("vim_mode == normal")),
            KeyBinding::new("ctrl-x 0", ActionAlpha, Some("Workspace")),
        ];
        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        let matched = keymap.bindings_for_input(
            &[Keystroke::parse("ctrl-x")].map(Result::unwrap),
            &[
                KeyContext::parse("Workspace"),
                KeyContext::parse("Pane"),
                KeyContext::parse("Editor vim_mode=normal"),
            ]
            .map(Result::unwrap),
        );
        assert_eq!(matched.0.len(), 1);
        assert!(matched.0[0].action.partial_eq(&ActionBeta));
        assert!(matched.1);
    }

    #[test]
    fn test_pending_match_enabled_extended() {
        let bindings = [
            KeyBinding::new("ctrl-x", ActionBeta, Some("vim_mode == normal")),
            KeyBinding::new("ctrl-x 0", NoAction, Some("Workspace")),
        ];
        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        let matched = keymap.bindings_for_input(
            &[Keystroke::parse("ctrl-x")].map(Result::unwrap),
            &[
                KeyContext::parse("Workspace"),
                KeyContext::parse("Pane"),
                KeyContext::parse("Editor vim_mode=normal"),
            ]
            .map(Result::unwrap),
        );
        assert_eq!(matched.0.len(), 1);
        assert!(matched.0[0].action.partial_eq(&ActionBeta));
        assert!(!matched.1);
        let bindings = [
            KeyBinding::new("ctrl-x", ActionBeta, Some("Workspace")),
            KeyBinding::new("ctrl-x 0", NoAction, Some("vim_mode == normal")),
        ];
        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        let matched = keymap.bindings_for_input(
            &[Keystroke::parse("ctrl-x")].map(Result::unwrap),
            &[
                KeyContext::parse("Workspace"),
                KeyContext::parse("Pane"),
                KeyContext::parse("Editor vim_mode=normal"),
            ]
            .map(Result::unwrap),
        );
        assert_eq!(matched.0.len(), 1);
        assert!(matched.0[0].action.partial_eq(&ActionBeta));
        assert!(!matched.1);
    }

    #[test]
    fn test_pending_match_survives_null_in_shallower_context() {
        let keymap = Keymap::new(vec![
            KeyBinding::new("ctrl-k a", ActionAlpha, Some("Editor")),
            KeyBinding::new("ctrl-k a", NoAction, Some("Workspace")),
        ]);
        let context_stack =
            [KeyContext::parse("Workspace"), KeyContext::parse("Editor")].map(Result::unwrap);
        let ctrl_k = Keystroke::parse("ctrl-k").unwrap();
        let a = Keystroke::parse("a").unwrap();

        // Like a single keystroke, the chord still runs in the deeper context.
        let (result, _) = keymap.bindings_for_input(&[ctrl_k.clone(), a], &context_stack);
        assert_eq!(result.len(), 1);
        assert!(result[0].action.partial_eq(&ActionAlpha));

        // So its first keystroke has to wait for the second one.
        let (_, pending) = keymap.bindings_for_input(std::slice::from_ref(&ctrl_k), &context_stack);
        assert!(pending);

        let (_, pending) = keymap.bindings_for_input(&[ctrl_k], &context_stack[..1]);
        assert!(!pending);
    }

    #[test]
    fn test_no_pending_match_for_null_in_deeper_context_added_first() {
        let keymap = Keymap::new(vec![
            KeyBinding::new("space a", NoAction, Some("Editor")),
            KeyBinding::new("space a", ActionAlpha, Some("Workspace")),
        ]);
        let context_stack =
            [KeyContext::parse("Workspace"), KeyContext::parse("Editor")].map(Result::unwrap);
        let space = Keystroke::parse("space").unwrap();
        let a = Keystroke::parse("a").unwrap();

        let (result, _) = keymap.bindings_for_input(&[space.clone(), a], &context_stack);
        assert!(result.is_empty());

        let (_, pending) = keymap.bindings_for_input(&[space], &context_stack);
        assert!(!pending);
    }

    #[test]
    fn test_overriding_prefix() {
        let bindings = [
            KeyBinding::new("ctrl-x 0", ActionAlpha, Some("Workspace")),
            KeyBinding::new("ctrl-x", ActionBeta, Some("vim_mode == normal")),
        ];
        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        let matched = keymap.bindings_for_input(
            &[Keystroke::parse("ctrl-x")].map(Result::unwrap),
            &[
                KeyContext::parse("Workspace"),
                KeyContext::parse("Pane"),
                KeyContext::parse("Editor vim_mode=normal"),
            ]
            .map(Result::unwrap),
        );
        assert_eq!(matched.0.len(), 1);
        assert!(matched.0[0].action.partial_eq(&ActionBeta));
        assert!(!matched.1);
    }

    #[test]
    fn test_context_precedence_with_same_source() {
        // Test case: User has both Workspace and Editor bindings for the same key
        // Editor binding should take precedence over Workspace binding
        let bindings = [
            KeyBinding::new("cmd-r", ActionAlpha {}, Some("Workspace")),
            KeyBinding::new("cmd-r", ActionBeta {}, Some("Editor")),
        ];

        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        // Test with context stack: [Workspace, Editor] (Editor is deeper)
        let (result, _) = keymap.bindings_for_input(
            &[Keystroke::parse("cmd-r").unwrap()],
            &[
                KeyContext::parse("Workspace").unwrap(),
                KeyContext::parse("Editor").unwrap(),
            ],
        );

        // Both bindings should be returned, but Editor binding should be first (highest precedence)
        assert_eq!(result.len(), 2);
        assert!(result[0].action.partial_eq(&ActionBeta {})); // Editor binding first
        assert!(result[1].action.partial_eq(&ActionAlpha {})); // Workspace binding second
    }

    #[test]
    fn test_bindings_for_action() {
        let bindings = [
            KeyBinding::new("ctrl-a", ActionAlpha {}, Some("pane")),
            KeyBinding::new("ctrl-b", ActionBeta {}, Some("editor && mode == full")),
            KeyBinding::new("ctrl-c", ActionGamma {}, Some("workspace")),
            KeyBinding::new("ctrl-a", NoAction {}, Some("pane && active")),
            KeyBinding::new("ctrl-b", NoAction {}, Some("editor")),
        ];

        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        assert_bindings(&keymap, &ActionAlpha {}, &["ctrl-a"]);
        assert_bindings(&keymap, &ActionBeta {}, &[]);
        assert_bindings(&keymap, &ActionGamma {}, &["ctrl-c"]);

        #[track_caller]
        fn assert_bindings(keymap: &Keymap, action: &dyn Action, expected: &[&str]) {
            let actual = keymap
                .bindings_for_action(action)
                .map(|binding| {
                    binding.keystrokes[0]
                        .inner()
                        .unparse(crate::OperatingSystem::Mac)
                })
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "{:?}", action);
        }
    }

    #[test]
    fn test_bindings_for_action_in_context_keeps_only_the_winning_binding() {
        let keymap = Keymap::new(vec![
            KeyBinding::new("ctrl-a", ActionAlpha, Some("Editor"))
                .with_meta(KeyBindingMetaIndex(1)),
            KeyBinding::new("ctrl-a", ActionAlpha, Some("Workspace")),
            KeyBinding::new("ctrl-a", ActionAlpha, Some("Terminal")),
        ]);
        let context = [
            KeyContext::parse("Workspace").unwrap(),
            KeyContext::parse("Editor").unwrap(),
        ];

        let mut bindings = keymap.bindings_for_action_in_context(&ActionAlpha, &context);
        assert_eq!(
            bindings.next_back().unwrap().meta(),
            Some(KeyBindingMetaIndex(1))
        );
        assert!(bindings.next().is_none());
    }

    #[test]
    fn contextual_shortcut_survives_a_suppressed_unbind() {
        let keymap = Keymap::new(vec![
            KeyBinding::new("ctrl-p", ActionAlpha, Some("Editor")),
            KeyBinding::new("ctrl-p", Unbind(ActionAlpha.name().into()), Some("Editor"))
                .with_meta(KeyBindingMetaIndex(2)),
            KeyBinding::new("ctrl-p", NoAction, Some("Editor && active"))
                .with_meta(KeyBindingMetaIndex(1)),
        ]);
        let input = [Keystroke::parse("ctrl-p").unwrap()];
        for (context, expected) in [("Editor", 0), ("Editor active", 1)] {
            let stack = [KeyContext::parse(context).unwrap()];
            let (dispatched, pending) = keymap.bindings_for_input(&input, &stack);
            assert!(!pending);
            assert_eq!(dispatched.len(), expected);
            assert!(
                keymap
                    .bindings_for_action_in_context(&ActionAlpha, &stack)
                    .map(KeyBinding::keystrokes)
                    .eq(dispatched.iter().map(KeyBinding::keystrokes)),
                "{context}"
            );
        }
    }

    #[test]
    fn contextual_shortcut_checks_the_scope_of_a_leading_no_action() {
        let stack = ["Workspace", "Editor"].map(|name| KeyContext::parse(name).unwrap());
        let input = [Keystroke::parse("ctrl-p").unwrap()];
        for (rule, visible) in [
            (KeyBinding::new("ctrl-p", NoAction, None), false),
            (
                KeyBinding::new("ctrl-p", NoAction, None).with_meta(KeyBindingMetaIndex(1)),
                true,
            ),
            (KeyBinding::new("ctrl-p", NoAction, Some("Workspace")), true),
            (KeyBinding::new("ctrl-p x", NoAction, None), true),
            (KeyBinding::new("alt-p", NoAction, None), true),
            (
                KeyBinding::new("ctrl-p", Unbind(ActionBeta.name().into()), None),
                true,
            ),
        ] {
            let keymap = Keymap::new(vec![
                KeyBinding::new("ctrl-p", ActionAlpha, Some("Editor")),
                rule,
            ]);
            let (dispatched, _) = keymap.bindings_for_input(&input, &stack);
            assert_eq!(dispatched.len(), usize::from(visible));
            assert_eq!(
                keymap
                    .bindings_for_action_in_context(&ActionAlpha, &stack)
                    .count(),
                dispatched.len()
            );
        }
    }

    #[test]
    fn test_bindings_for_action_respects_no_action_source_precedence() {
        let action = ActionAlpha {};
        let input = [Keystroke::parse("x").unwrap()];
        let context = [KeyContext::parse("editor").unwrap()];

        for (binding_meta, disabled_meta, expected_count) in [
            (None, None, 0),
            (Some(1), None, 0),
            (Some(1), Some(1), 0),
            (None, Some(1), 1),
            (Some(1), Some(2), 1),
        ] {
            let mut binding = KeyBinding::new("x", ActionAlpha {}, None);
            if let Some(meta) = binding_meta {
                binding.set_meta(KeyBindingMetaIndex(meta));
            }
            let mut disabled = KeyBinding::new("x", NoAction {}, None);
            if let Some(meta) = disabled_meta {
                disabled.set_meta(KeyBindingMetaIndex(meta));
            }
            let keymap = Keymap::new(vec![binding, disabled]);

            let (dispatched, pending) = keymap.bindings_for_input(&input, &context);
            assert!(!pending);
            assert_eq!(dispatched.len(), expected_count);
            assert!(
                dispatched
                    .iter()
                    .all(|binding| binding.action().partial_eq(&action))
            );
            assert_eq!(
                keymap
                    .bindings_for_action_in_context(&action, &context)
                    .count(),
                dispatched.len(),
                "binding source {binding_meta:?}, NoAction source {disabled_meta:?}"
            );
            assert_eq!(
                keymap.bindings_for_action(&action).count(),
                dispatched.len()
            );
        }
    }

    #[test]
    fn test_targeted_unbind_ignores_target_context() {
        let bindings = [
            KeyBinding::new("tab", ActionAlpha {}, Some("Editor")),
            KeyBinding::new("tab", ActionBeta {}, Some("Editor && showing_completions")),
            KeyBinding::new(
                "tab",
                Unbind("test_only::ActionAlpha".into()),
                Some("Editor && edit_prediction"),
            ),
        ];

        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        let (result, pending) = keymap.bindings_for_input(
            &[Keystroke::parse("tab").unwrap()],
            &[KeyContext::parse("Editor showing_completions edit_prediction").unwrap()],
        );

        assert!(!pending);
        assert_eq!(result.len(), 1);
        assert!(result[0].action.partial_eq(&ActionBeta {}));
    }

    #[test]
    fn test_bindings_for_action_keeps_binding_for_narrower_targeted_unbind() {
        let bindings = [
            KeyBinding::new("tab", ActionAlpha {}, Some("Editor")),
            KeyBinding::new(
                "tab",
                Unbind("test_only::ActionAlpha".into()),
                Some("Editor && edit_prediction"),
            ),
            KeyBinding::new("tab", ActionBeta {}, Some("Editor && showing_completions")),
        ];

        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        assert_bindings(&keymap, &ActionAlpha {}, &["tab"]);
        assert_bindings(&keymap, &ActionBeta {}, &["tab"]);

        #[track_caller]
        fn assert_bindings(keymap: &Keymap, action: &dyn Action, expected: &[&str]) {
            let actual = keymap
                .bindings_for_action(action)
                .map(|binding| {
                    binding.keystrokes[0]
                        .inner()
                        .unparse(crate::OperatingSystem::Mac)
                })
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "{:?}", action);
        }
    }

    #[test]
    fn test_bindings_for_action_removes_binding_for_broader_targeted_unbind() {
        let bindings = [
            KeyBinding::new("tab", ActionAlpha {}, Some("Editor && edit_prediction")),
            KeyBinding::new(
                "tab",
                Unbind("test_only::ActionAlpha".into()),
                Some("Editor"),
            ),
        ];

        let mut keymap = Keymap::default();
        keymap.add_bindings(bindings);

        assert!(keymap.bindings_for_action(&ActionAlpha {}).next().is_none());
    }

    #[test]
    fn test_unbind_accepts_a_deprecated_action_name() {
        #[derive(Clone, Debug, Default, PartialEq, Action)]
        #[action(namespace = test_only, deprecated_aliases = ["test_only::OldName"])]
        struct NewName;

        let unbind = crate::action::ActionRegistry::default()
            .build_action("gpui::Unbind", Some("test_only::OldName".into()))
            .unwrap();
        let mut unbind_tab = KeyBinding::new("tab", NoAction, None);
        unbind_tab.action = unbind;
        let keymap = Keymap::new(vec![KeyBinding::new("tab", NewName, None), unbind_tab]);

        let (bindings, _) = keymap.bindings_for_input(&[Keystroke::parse("tab").unwrap()], &[]);
        assert!(bindings.is_empty());
    }

    /// On Windows, a binding loaded for the keyboard layout shows `ctrl-}` as `ctrl-shift-]`,
    /// while one from [`KeyBinding::new`] shows it as written. Both are typed the same way.
    #[cfg(target_os = "windows")]
    #[test]
    fn test_disabling_bindings_ignore_how_keystrokes_are_displayed() {
        let displayed_with_shift = |mut binding: KeyBinding| {
            let keystroke = binding.keystrokes.last_mut().unwrap();
            *keystroke = KeybindingKeystroke::new(
                keystroke.inner().clone(),
                gpui::Modifiers::control_shift(),
                "]".into(),
            );
            binding
        };
        let chord = ["ctrl-k", "ctrl-}"].map(|key| Keystroke::parse(key).unwrap());

        for disabling in [
            KeyBinding::new("ctrl-k ctrl-}", NoAction, None),
            KeyBinding::new(
                "ctrl-k ctrl-}",
                Unbind("test_only::ActionAlpha".into()),
                None,
            ),
        ] {
            let keymap = Keymap::new(vec![
                KeyBinding::new("ctrl-k ctrl-}", ActionAlpha {}, None),
                displayed_with_shift(disabling),
            ]);

            let (bindings, _) = keymap.bindings_for_input(&chord, &[]);
            let (_, pending) = keymap.bindings_for_input(&chord[..1], &[]);
            let shortcuts = keymap.bindings_for_action(&ActionAlpha {}).count();
            assert!(bindings.is_empty());
            assert!(!pending);
            assert_eq!(shortcuts, 0);
        }
    }

    #[test]
    fn test_source_precedence_sorting() {
        // KeybindSource precedence: User (0) > Vim (1) > Base (2) > Default (3)
        // Test that user keymaps take precedence over default keymaps at the same context depth
        let mut keymap = Keymap::default();

        // Add a default keymap binding first
        let mut default_binding = KeyBinding::new("cmd-r", ActionAlpha {}, Some("Editor"));
        default_binding.set_meta(KeyBindingMetaIndex(3)); // Default source
        keymap.add_bindings([default_binding]);

        // Add a user keymap binding
        let mut user_binding = KeyBinding::new("cmd-r", ActionBeta {}, Some("Editor"));
        user_binding.set_meta(KeyBindingMetaIndex(0)); // User source
        keymap.add_bindings([user_binding]);

        // Test with Editor context stack
        let (result, _) = keymap.bindings_for_input(
            &[Keystroke::parse("cmd-r").unwrap()],
            &[KeyContext::parse("Editor").unwrap()],
        );

        // User binding should take precedence over default binding
        assert_eq!(result.len(), 2);
        assert!(result[0].action.partial_eq(&ActionBeta {}));
        assert!(result[1].action.partial_eq(&ActionAlpha {}));
    }

    #[test]
    fn chord_hints_match_dispatch_when_switching_contexts() {
        let keymap = Keymap::new(vec![
            KeyBinding::new("ctrl-k alt-s->ß", ActionAlpha, Some("Editor")),
            KeyBinding::new("ctrl-k ß", ActionBeta, Some("Workspace")),
            KeyBinding::new("ctrl-k alt-s->ß", ActionGamma, Some("Editor")),
            KeyBinding::new("ctrl-k ß", NoAction, Some("blocked")),
            KeyBinding::new(
                "ctrl-k alt-s->ß",
                Unbind("test_only::ActionAlpha".into()),
                Some("unbound"),
            ),
        ]);
        let input = [
            Keystroke::parse("ctrl-k").unwrap(),
            Keystroke::parse("alt-s->ß").unwrap(),
        ];
        for (editor, count) in [("Editor", 3), ("Editor blocked", 0), ("Editor unbound", 2)] {
            let context = [
                KeyContext::parse("Workspace").unwrap(),
                KeyContext::parse(editor).unwrap(),
            ];
            let hints = keymap.possible_next_bindings_for_input(&input[..1], &context);
            let (dispatched, _) = keymap.bindings_for_input(&input, &context);
            assert_eq!(hints.len(), count, "{editor}");
            assert_eq!(
                describe_bindings(&hints),
                describe_bindings(&dispatched),
                "{editor}"
            );
        }
    }

    #[test]
    fn test_possible_next_bindings_exclude_null_bindings() {
        let keymap = Keymap::new(vec![
            KeyBinding::new("ctrl-k a", ActionAlpha {}, Some("Editor")),
            KeyBinding::new("ctrl-k b", ActionBeta {}, Some("Editor")),
            KeyBinding::new("ctrl-k a", NoAction {}, Some("Editor")),
        ]);

        let bindings = keymap.possible_next_bindings_for_input(
            &[Keystroke::parse("ctrl-k").unwrap()],
            &[KeyContext::parse("Editor").unwrap()],
        );
        assert_eq!(
            describe_bindings(&bindings),
            vec![("ctrl-k b".to_string(), "test_only::ActionBeta")]
        );
    }

    #[test]
    fn test_possible_next_bindings_exclude_unbound_bindings() {
        let keymap = Keymap::new(vec![
            KeyBinding::new("ctrl-k a", ActionAlpha {}, Some("Editor")),
            KeyBinding::new("ctrl-k b", ActionBeta {}, Some("Editor")),
            KeyBinding::new(
                "ctrl-k a",
                Unbind("test_only::ActionAlpha".into()),
                Some("Editor"),
            ),
        ]);

        let bindings = keymap.possible_next_bindings_for_input(
            &[Keystroke::parse("ctrl-k").unwrap()],
            &[KeyContext::parse("Editor").unwrap()],
        );
        assert_eq!(
            describe_bindings(&bindings),
            vec![("ctrl-k b".to_string(), "test_only::ActionBeta")]
        );
    }

    #[test]
    fn test_possible_next_bindings_exclude_chords_shadowed_by_a_shorter_one() {
        let keymap = Keymap::new(vec![
            KeyBinding::new("ctrl-k a b", ActionAlpha {}, None),
            KeyBinding::new("ctrl-k a", ActionBeta {}, None),
            KeyBinding::new("ctrl-k a c", ActionGamma {}, None),
            KeyBinding::new("ctrl-k d e", ActionAlpha {}, None),
            KeyBinding::new("ctrl-k d", ActionBeta {}, None),
        ]);

        let bindings =
            keymap.possible_next_bindings_for_input(&[Keystroke::parse("ctrl-k").unwrap()], &[]);
        assert_eq!(
            describe_bindings(&bindings),
            vec![
                ("ctrl-k d".to_string(), "test_only::ActionBeta"),
                ("ctrl-k a c".to_string(), "test_only::ActionGamma"),
                ("ctrl-k a".to_string(), "test_only::ActionBeta"),
                ("ctrl-k a b".to_string(), "test_only::ActionAlpha"),
            ]
        );
    }

    #[test]
    fn test_possible_next_bindings_keep_user_binding_over_base_keymap_null() {
        const USER: KeyBindingMetaIndex = KeyBindingMetaIndex(0);
        const BASE: KeyBindingMetaIndex = KeyBindingMetaIndex(2);
        const DEFAULT: KeyBindingMetaIndex = KeyBindingMetaIndex(3);

        let mut keymap = Keymap::default();
        keymap.add_bindings([
            KeyBinding::new("ctrl-k a", ActionAlpha {}, Some("Editor")).with_meta(DEFAULT),
            KeyBinding::new("ctrl-k a", NoAction {}, Some("Editor")).with_meta(BASE),
            KeyBinding::new("ctrl-k a", ActionBeta {}, Some("Editor")).with_meta(USER),
        ]);

        let bindings = keymap.possible_next_bindings_for_input(
            &[Keystroke::parse("ctrl-k").unwrap()],
            &[KeyContext::parse("Editor").unwrap()],
        );
        assert_eq!(
            describe_bindings(&bindings),
            vec![("ctrl-k a".to_string(), "test_only::ActionBeta")]
        );
    }

    #[test]
    fn test_pending_chord_respects_no_action_source_precedence() {
        let action = ActionAlpha {};
        let input = [
            Keystroke::parse("ctrl-k").unwrap(),
            Keystroke::parse("a").unwrap(),
        ];
        let prefix = &input[..1];
        let context = [KeyContext::parse("Editor").unwrap()];

        for (disabled_meta, enabled) in [(0, false), (1, false), (2, true)] {
            let keymap = Keymap::new(vec![
                KeyBinding::new("ctrl-k a", ActionAlpha {}, Some("Editor"))
                    .with_meta(KeyBindingMetaIndex(1)),
                KeyBinding::new("ctrl-k a", NoAction {}, Some("Editor"))
                    .with_meta(KeyBindingMetaIndex(disabled_meta)),
            ]);
            let expected = usize::from(enabled);
            let (dispatched, _) = keymap.bindings_for_input(&input, &context);
            assert_eq!(dispatched.len(), expected);
            assert_eq!(
                keymap
                    .bindings_for_action_in_context(&action, &context)
                    .count(),
                expected
            );
            assert_eq!(
                keymap
                    .possible_next_bindings_for_input(prefix, &context)
                    .len(),
                expected
            );
            let (prefix_bindings, pending) = keymap.bindings_for_input(prefix, &context);
            assert!(prefix_bindings.is_empty());
            assert_eq!(pending, enabled, "NoAction source {disabled_meta}");
        }
    }

    #[test]
    fn test_possible_next_bindings_apply_disabling_by_context() {
        let keymap = Keymap::new(vec![
            KeyBinding::new("ctrl-k a", ActionAlpha {}, Some("Workspace")),
            KeyBinding::new("ctrl-k a", ActionBeta {}, Some("Editor")),
            KeyBinding::new("ctrl-k b", ActionGamma {}, Some("Editor")),
            // Only removes the editor binding, so the workspace binding still dispatches.
            KeyBinding::new(
                "ctrl-k a",
                Unbind("test_only::ActionBeta".into()),
                Some("Editor"),
            ),
            // Doesn't apply because `Terminal` isn't in the context stack.
            KeyBinding::new("ctrl-k b", NoAction {}, Some("Terminal")),
        ]);

        let bindings = keymap.possible_next_bindings_for_input(
            &[Keystroke::parse("ctrl-k").unwrap()],
            &[
                KeyContext::parse("Workspace").unwrap(),
                KeyContext::parse("Editor").unwrap(),
            ],
        );
        assert_eq!(
            describe_bindings(&bindings),
            vec![
                ("ctrl-k b".to_string(), "test_only::ActionGamma"),
                ("ctrl-k a".to_string(), "test_only::ActionAlpha"),
            ]
        );
    }

    #[test]
    fn test_possible_next_bindings_exclude_longer_chord_disabled_in_deeper_context() {
        let keymap = Keymap::new(vec![
            KeyBinding::new("space w w", ActionAlpha {}, Some("Workspace")),
            KeyBinding::new("space w x", ActionBeta {}, Some("Workspace")),
            KeyBinding::new("space w w", NoAction {}, Some("AgentPanel")),
        ]);
        let context_stack = [
            KeyContext::parse("Workspace").unwrap(),
            KeyContext::parse("AgentPanel").unwrap(),
        ];

        for input in ["space", "space w"] {
            let input = input
                .split(' ')
                .map(|keystroke| Keystroke::parse(keystroke).unwrap())
                .collect::<Vec<_>>();
            let bindings = keymap.possible_next_bindings_for_input(&input, &context_stack);
            assert_eq!(
                describe_bindings(&bindings),
                vec![("space w x".to_string(), "test_only::ActionBeta")]
            );
        }
    }

    #[test]
    fn test_possible_next_bindings_exclude_disabled_bindings_with_typed_input() {
        // Option-S reports both its physical key and the character it produced, so typed input
        // matches bindings written with either.
        let typed_input = [Keystroke::parse("alt-s->ß").unwrap()];
        let keymap = Keymap::new(vec![
            KeyBinding::new("ß a", ActionAlpha {}, None),
            KeyBinding::new("alt-s a", NoAction {}, None),
        ]);
        assert!(
            keymap
                .possible_next_bindings_for_input(&typed_input, &[])
                .is_empty()
        );

        // Cross-check against dispatch of the same typed input.
        let typed_then_a = [
            Keystroke::parse("alt-s->ß").unwrap(),
            Keystroke::parse("a").unwrap(),
        ];
        let (dispatched, _) = keymap.bindings_for_input(&typed_then_a, &[]);
        assert!(dispatched.is_empty());
    }

    #[test]
    fn test_bindings_for_input_match_full_scan_for_physical_and_typed_keys() {
        let mut keymap = Keymap::new(vec![
            KeyBinding::new("alt-s", ActionAlpha {}, None),
            KeyBinding::new("ß", ActionBeta {}, None),
            KeyBinding::new("alt-s", ActionGamma {}, None),
            KeyBinding::new("ß a", ActionDelta {}, None),
            KeyBinding::new("alt-s", NoAction {}, Some("Null")),
            KeyBinding::new("alt-s a", NoAction {}, Some("Null")),
            KeyBinding::new("ß", Unbind("test_only::ActionBeta".into()), Some("Unbound")),
        ]);
        keymap.add_bindings(
            (0..super::LINEAR_KEYMAP_LIMIT).map(|_| KeyBinding::new("f1", ActionAlpha {}, None)),
        );
        keymap.add_bindings([KeyBinding::new("ß", ActionDelta {}, None)]);
        let null = [KeyContext::parse("Null").unwrap()];
        let unbound = [KeyContext::parse("Unbound").unwrap()];

        for context in [&[][..], &null, &unbound] {
            for input in ["", "alt-s", "ß", "alt-s->ß", "alt-s->ß a", "alt-s->ß b"] {
                let keystrokes = input
                    .split_whitespace()
                    .map(|keystroke| Keystroke::parse(keystroke).unwrap())
                    .collect::<Vec<_>>();
                assert_bindings_for_input_match_full_scan(&keymap, &keystrokes, context);
            }
        }
    }

    #[test]
    fn test_interrupted_registration_keeps_existing_bindings_searchable() {
        let mut keymap = Keymap::default();
        keymap.add_bindings(
            (0..super::LINEAR_KEYMAP_LIMIT).map(|_| KeyBinding::new("f1", ActionAlpha {}, None)),
        );
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let first = std::iter::once(KeyBinding::new("f2", ActionBeta {}, None));
            keymap.add_bindings(first.chain(std::iter::from_fn(|| panic!("обрыв итератора"))));
        }));
        assert!(result.is_err());
        for key in ["f1", "f2"] {
            let input = [Keystroke::parse(key).unwrap()];
            assert_bindings_for_input_match_full_scan(&keymap, &input, &[]);
        }
    }

    #[test]
    fn test_bindings_for_input_after_clear_and_readd() {
        let mut keymap = Keymap::new(vec![
            KeyBinding::new("alt-s", ActionAlpha {}, None),
            KeyBinding::new("ß a", ActionBeta {}, None),
        ]);
        let old_input = [Keystroke::parse("alt-s->ß").unwrap()];
        keymap.add_bindings(
            (0..super::LINEAR_KEYMAP_LIMIT).map(|_| KeyBinding::new("f1", ActionAlpha {}, None)),
        );
        assert_bindings_for_input_match_full_scan(&keymap, &old_input, &[]);

        keymap.clear();
        assert_bindings_for_input_match_full_scan(&keymap, &old_input, &[]);
        assert_bindings_for_input_match_full_scan(&keymap, &[], &[]);

        keymap.add_bindings([KeyBinding::new("x", ActionGamma {}, None)]);
        let new_input = [Keystroke::parse("x->x").unwrap()];
        assert_bindings_for_input_match_full_scan(&keymap, &new_input, &[]);
        keymap.add_bindings(
            (0..super::LINEAR_KEYMAP_LIMIT).map(|_| KeyBinding::new("f1", ActionAlpha {}, None)),
        );
        assert_bindings_for_input_match_full_scan(&keymap, &old_input, &[]);
        assert_bindings_for_input_match_full_scan(&keymap, &new_input, &[]);
        assert_bindings_for_input_match_full_scan(&keymap, &[Keystroke::parse("f1").unwrap()], &[]);
        assert_bindings_for_input_match_full_scan(&keymap, &[], &[]);
    }

    #[track_caller]
    fn assert_bindings_for_input_match_full_scan(
        keymap: &Keymap,
        input: &[Keystroke],
        context: &[KeyContext],
    ) {
        let all = keymap
            .bindings()
            .rev()
            .filter(|binding| binding.match_keystrokes(input) == Some(false))
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            describe_bindings(&keymap.all_bindings_for_input(input)),
            describe_bindings(&all)
        );

        let (actual, actual_pending) = keymap.bindings_for_input(input, context);
        let (expected, expected_pending) =
            keymap.resolve_bindings_for_input(input, context, keymap.bindings().enumerate().rev());
        let expected = expected
            .into_iter()
            .map(|(_, binding)| binding.clone())
            .collect::<Vec<_>>();

        assert_eq!(
            (describe_bindings(&actual), actual_pending),
            (describe_bindings(&expected), expected_pending),
            "input: {input:?}, context: {context:?}"
        );
    }

    fn describe_bindings(bindings: &[KeyBinding]) -> Vec<(String, &'static str)> {
        bindings
            .iter()
            .map(|binding| {
                (
                    binding
                        .keystrokes()
                        .iter()
                        .map(|keystroke| keystroke.inner().unparse(crate::OperatingSystem::Mac))
                        .collect::<Vec<_>>()
                        .join(" "),
                    binding.action().name(),
                )
            })
            .collect()
    }
}
