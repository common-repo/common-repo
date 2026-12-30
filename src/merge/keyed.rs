//! Keyed array merge shared by the YAML, JSON, TOML and XML engines
//! (`array_mode: merge_by_key`).
//!
//! The algorithm is format-agnostic: each engine supplies a [`KeyedItems`]
//! adapter that says how to read a key field from an item and when two
//! items are the same, and gets back a [`KeyedMergePlan`] describing which
//! destination items to update in place and which source items to insert.
//! A matched item is deep-merged, not replaced whole, so consumer-added
//! fields inside an upstream-keyed item survive the apply (issue #372).
//! The `Vec`-backed formats apply that plan through [`merge_vec_by_key`];
//! XML applies it to its DOM in `xml.rs`.

use log::{info, warn};

use super::ARRAY_KEY_FIELD_CANDIDATES;
use crate::config::InsertPosition;

/// How a format exposes its array items to the keyed merge.
pub(crate) trait KeyedItems {
    /// One array item (a YAML mapping, a TOML table, an XML node handle).
    type Item;
    /// A key field's value, compared with `==` to find the matching item.
    type Key: PartialEq;

    /// The value of `field` on `item`, or `None` when the field is absent or
    /// is not a scalar. Only scalars can act as keys.
    fn key_value(&self, item: &Self::Item, field: &str) -> Option<Self::Key>;

    /// Whole-item equality, used to dedupe items that carry no key.
    fn items_equal(&self, a: &Self::Item, b: &Self::Item) -> bool;

    /// Plain text for a key value in log output (no quotes or type wrappers).
    fn key_text(&self, key: &Self::Key) -> String;

    /// String slice for a string-typed key, or `None` for non-string scalars.
    /// Used to derive the action path before `@` for unnamed `uses:` items
    /// (issue #381).
    fn key_str<'a>(&self, key: &'a Self::Key) -> Option<&'a str> {
        let _ = key;
        None
    }

    /// Fields tried in order when no explicit `key:` is configured.
    fn key_candidates(&self) -> &'static [&'static str] {
        &ARRAY_KEY_FIELD_CANDIDATES
    }

    /// Whether a replacement actually changed the item. Drives the per-item
    /// log line, so an idempotent re-apply stays quiet.
    fn item_changed(&self, old: &Self::Item, new: &Self::Item) -> bool {
        !self.items_equal(old, new)
    }
}

/// One in-place replacement: `source[source]` takes the slot of `dest[dest]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Replacement {
    pub source: usize,
    pub dest: usize,
    /// The key field the two items matched on.
    pub field: String,
    /// The matched key value, rendered for logging.
    pub key: String,
}

/// The outcome of matching a source array against a destination array.
///
/// Both lists are in source order. Destination items not named in
/// `replaced` are untouched.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct KeyedMergePlan {
    pub replaced: Vec<Replacement>,
    /// Indices into the source array of items to insert at `position`.
    pub new_items: Vec<usize>,
    /// Derived `uses:` action-path keys that paired items by order because
    /// more than one unnamed item shared the same action on either side
    /// (issue #381). Deduplicated in source order.
    pub ambiguous_derived_keys: Vec<String>,
}

/// For an unnamed item matched via the default `uses` candidate, derive its
/// identity from the action path before `@` so Renovate/Dependabot SHA or tag
/// bumps update the step in place (issue #381).
///
/// Local paths (`./.github/actions/local`) and image refs without `@`
/// (`docker://alpine`) have no `@` and are returned as written. A leading `@`
/// with an empty prefix is left as written rather than collapsing to `""`.
fn derive_uses_key(uses: &str) -> &str {
    match uses.split_once('@') {
        Some((path, _)) if !path.is_empty() => path,
        _ => uses,
    }
}

/// Derived `uses:` action-path key for `item` when `resolve_key` lands on the
/// default `uses` candidate (not an explicit `key: uses`) and its value is a
/// string scalar. Returns `None` for named items, items matched on another
/// field, or non-string `uses` values.
fn derived_uses_key<A: KeyedItems>(
    adapter: &A,
    item: &A::Item,
    explicit_key: Option<&str>,
) -> Option<String> {
    if explicit_key == Some("uses") {
        return None;
    }
    let (field, key) = resolve_key(adapter, item, explicit_key)?;
    if field != "uses" {
        return None;
    }
    adapter
        .key_str(&key)
        .map(|s| derive_uses_key(s).to_string())
}

/// Decide, for each source item, whether it replaces a destination item or
/// is new.
///
/// A source item's key field is the explicit `key` when the item carries it
/// as a scalar, otherwise the first candidate field the item carries as a
/// scalar. For an unnamed item that falls through to the default `uses`
/// candidate, the key is derived from the action path before `@` so a SHA or
/// version bump updates the step in place (issue #381); named destination
/// items stay out of that pool. A keyed item replaces the first
/// not-yet-consumed destination item with an equal key value, so the edit
/// lands in place instead of piling up as a duplicate (issue #370); with no
/// match it is new. A keyless item is new unless it equals an unconsumed
/// destination item or an item already marked new.
pub(crate) fn plan_keyed_merge<A: KeyedItems>(
    adapter: &A,
    dest: &[A::Item],
    source: &[A::Item],
    explicit_key: Option<&str>,
) -> KeyedMergePlan {
    let mut consumed = vec![false; dest.len()];
    let mut plan = KeyedMergePlan::default();

    // Precompute derived `uses:` keys for unnamed dest items once so matching
    // and ambiguity detection share the exact same pool.
    let dest_derived: Vec<Option<String>> = dest
        .iter()
        .map(|item| derived_uses_key(adapter, item, explicit_key))
        .collect();
    let source_derived: Vec<Option<String>> = source
        .iter()
        .map(|item| derived_uses_key(adapter, item, explicit_key))
        .collect();

    for (src_idx, src_item) in source.iter().enumerate() {
        if let Some(ref action_key) = source_derived[src_idx] {
            let matched = dest_derived
                .iter()
                .enumerate()
                .position(|(dst_idx, dst_key)| {
                    !consumed[dst_idx] && dst_key.as_deref() == Some(action_key.as_str())
                });
            match matched {
                Some(dst_idx) => {
                    consumed[dst_idx] = true;
                    plan.replaced.push(Replacement {
                        source: src_idx,
                        dest: dst_idx,
                        field: "uses".to_string(),
                        key: action_key.clone(),
                    });
                    let src_count = source_derived
                        .iter()
                        .filter(|k| k.as_deref() == Some(action_key.as_str()))
                        .count();
                    let dst_count = dest_derived
                        .iter()
                        .filter(|k| k.as_deref() == Some(action_key.as_str()))
                        .count();
                    if (src_count > 1 || dst_count > 1)
                        && !plan.ambiguous_derived_keys.contains(action_key)
                    {
                        plan.ambiguous_derived_keys.push(action_key.clone());
                    }
                }
                None => plan.new_items.push(src_idx),
            }
            continue;
        }

        match resolve_key(adapter, src_item, explicit_key) {
            Some((field, key)) => {
                let matched = dest.iter().enumerate().position(|(dst_idx, dst_item)| {
                    !consumed[dst_idx] && adapter.key_value(dst_item, field).as_ref() == Some(&key)
                });
                match matched {
                    Some(dst_idx) => {
                        consumed[dst_idx] = true;
                        plan.replaced.push(Replacement {
                            source: src_idx,
                            dest: dst_idx,
                            field: field.to_string(),
                            key: adapter.key_text(&key),
                        });
                    }
                    None => plan.new_items.push(src_idx),
                }
            }
            None => {
                let in_dest = dest.iter().enumerate().any(|(dst_idx, dst_item)| {
                    !consumed[dst_idx] && adapter.items_equal(dst_item, src_item)
                });
                let already_new = plan
                    .new_items
                    .iter()
                    .any(|&new_idx| adapter.items_equal(&source[new_idx], src_item));
                if !in_dest && !already_new {
                    plan.new_items.push(src_idx);
                }
            }
        }
    }

    plan
}

/// The key field and value for `item`: the explicit key when the item
/// carries it as a scalar, else the first candidate it carries as a scalar.
///
/// The candidate fallback matters for nested arrays: an explicit `key: repo`
/// on pre-commit `repos[]` also reaches the `hooks[]` inside each matched
/// repo when the pair deep-merges (#372), and hooks carry no `repo` — they
/// key on `id` instead, so a changed hook updates in place rather than
/// duplicating (issue #394).
pub(crate) fn resolve_key<'f, A: KeyedItems>(
    adapter: &A,
    item: &A::Item,
    explicit_key: Option<&'f str>,
) -> Option<(&'f str, A::Key)> {
    explicit_key
        .into_iter()
        .chain(adapter.key_candidates().iter().copied())
        .find_map(|field| adapter.key_value(item, field).map(|key| (field, key)))
}

/// Prefix under which the composite stages an upstream's copy of an
/// auto-merge target before merging it into the file at the real path.
pub(crate) const AUTO_MERGE_UPSTREAM_PREFIX: &str = ".__common_repo_auto_merge_temp__";
/// Prefix under which the composite stages a repo's own copy for the second
/// pass that lets own items win (see `merge_into_composite_file`).
pub(crate) const AUTO_MERGE_OWN_PREFIX: &str = ".__common_repo_auto_merge_own__";

/// Where a merge is happening, for log lines.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MergeSite<'a> {
    pub path: &'a str,
    pub src_file: &'a str,
    pub dst_file: &'a str,
}

/// Log one replaced item. Auto-merge stages copies under temporary names
/// ending in the destination path, which are noise to a reader, so those
/// read "from upstream" or "from this repo's own copy" instead.
pub(crate) fn log_replacement(site: &MergeSite<'_>, replacement: &Replacement) {
    let path = if site.path.is_empty() {
        "<root>"
    } else {
        site.path
    };
    let origin = if site.src_file.starts_with(AUTO_MERGE_OWN_PREFIX) {
        "this repo's own copy".to_string()
    } else if site.src_file.ends_with(site.dst_file) {
        "upstream".to_string()
    } else {
        site.src_file.to_string()
    };
    info!(
        "{}: updated {}[{}={}] from {}",
        site.dst_file, path, replacement.field, replacement.key, origin
    );
}

/// Warn once when a derived `uses:` action-path key paired items by order
/// because more than one unnamed item shared that action on either side
/// (issue #381).
fn log_ambiguous_derived_key(site: &MergeSite<'_>, key: &str) {
    let path = if site.path.is_empty() {
        "<root>"
    } else {
        site.path
    };
    warn!(
        "{}: matched {}[uses={}] by order (multiple unnamed items share this action); add a `name:` to each item to match them explicitly",
        site.dst_file, path, key
    );
}

/// Whether `item` carries the anchor key, either as its resolved key value
/// or (for unnamed `uses:` items) as the derived action path before `@`.
pub(crate) fn item_matches_anchor<A: KeyedItems>(
    adapter: &A,
    item: &A::Item,
    explicit_key: Option<&str>,
    anchor: &str,
) -> bool {
    if let Some((_, key)) = resolve_key(adapter, item, explicit_key) {
        if adapter.key_text(&key) == anchor {
            return true;
        }
    }
    derived_uses_key(adapter, item, explicit_key).as_deref() == Some(anchor)
}

/// Apply [`plan_keyed_merge`] to a `Vec`-backed array in place, then insert
/// the new items at `position`.
///
/// `merge_item` deep-merges a matched source item into the destination
/// item in place (issue #372): matching an item by key means "this is the
/// same item, bring it up to date", so the format's recursive merge applies
/// inside it — source fields win conflicts, destination-only fields
/// survive, nested arrays follow the same array mode. The log line fires
/// only when the merge actually changed the item, so an idempotent
/// re-apply stays quiet.
pub(crate) fn merge_vec_by_key<A, F>(
    adapter: &A,
    target: &mut Vec<A::Item>,
    source: &[A::Item],
    explicit_key: Option<&str>,
    position: &InsertPosition,
    site: &MergeSite<'_>,
    merge_item: F,
) where
    A: KeyedItems,
    A::Item: Clone,
    F: FnMut(&mut A::Item, &A::Item),
{
    let plan = plan_keyed_merge(adapter, target, source, explicit_key);
    let mut merge_item = merge_item;
    let mut changed_derived_keys: Vec<&str> = Vec::new();

    for replacement in &plan.replaced {
        let incoming = &source[replacement.source];
        // Deep-merge into a clone so the log decision compares the item
        // before and after the merge: a consumer-extended item whose
        // upstream fields are already current is not a change (#372).
        let mut merged = target[replacement.dest].clone();
        merge_item(&mut merged, incoming);
        if adapter.item_changed(&target[replacement.dest], &merged) {
            log_replacement(site, replacement);
            if replacement.field == "uses"
                && !changed_derived_keys.contains(&replacement.key.as_str())
            {
                changed_derived_keys.push(&replacement.key);
            }
        }
        target[replacement.dest] = merged;
    }

    for key in &plan.ambiguous_derived_keys {
        if changed_derived_keys.contains(&key.as_str()) {
            log_ambiguous_derived_key(site, key);
        }
    }

    if plan.new_items.is_empty() {
        return;
    }

    let new_items: Vec<A::Item> = plan
        .new_items
        .iter()
        .map(|&idx| source[idx].clone())
        .collect();
    let insert_at = match position {
        InsertPosition::Start => Some(0),
        InsertPosition::End => None,
        InsertPosition::After(anchor) | InsertPosition::Before(anchor) => {
            let anchor_idx = target
                .iter()
                .position(|item| item_matches_anchor(adapter, item, explicit_key, anchor));
            match anchor_idx {
                Some(idx) if matches!(position, InsertPosition::After(_)) => Some(idx + 1),
                Some(idx) => Some(idx),
                None => {
                    let path = if site.path.is_empty() {
                        "<root>"
                    } else {
                        site.path
                    };
                    warn!(
                        "{}: position anchor '{}' not found at path '{}'; appending new items at end",
                        site.dst_file, anchor, path
                    );
                    None
                }
            }
        }
    };
    match insert_at {
        Some(idx) => {
            target.splice(idx..idx, new_items);
        }
        None => target.extend(new_items),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal record: scalar fields only, keyed by name. Whole-item
    /// equality is field-list equality, and a matched pair merges field by
    /// field like the format engines do.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Rec(Vec<(&'static str, &'static str)>);

    fn rec(fields: &[(&'static str, &'static str)]) -> Rec {
        Rec(fields.to_vec())
    }

    struct RecItems;

    impl KeyedItems for RecItems {
        type Item = Rec;
        type Key = String;

        fn key_value(&self, item: &Rec, field: &str) -> Option<String> {
            item.0
                .iter()
                .find(|(name, _)| *name == field)
                .map(|(_, value)| value.to_string())
        }

        fn items_equal(&self, a: &Rec, b: &Rec) -> bool {
            a == b
        }

        fn key_text(&self, key: &String) -> String {
            key.clone()
        }

        fn key_str<'a>(&self, key: &'a String) -> Option<&'a str> {
            Some(key.as_str())
        }
    }

    /// Field-by-field merge of a matched pair, like the format engines do:
    /// source fields win, destination-only fields survive.
    fn merge_rec(dest: &mut Rec, source: &Rec) {
        for (name, value) in &source.0 {
            match dest.0.iter_mut().find(|(n, _)| n == name) {
                Some((_, old_value)) => *old_value = *value,
                None => dest.0.push((*name, *value)),
            }
        }
    }

    fn site() -> MergeSite<'static> {
        MergeSite {
            path: "steps",
            src_file: "src.yaml",
            dst_file: "dst.yaml",
        }
    }

    #[test]
    fn keyed_item_replaces_first_unconsumed_match_and_unmatched_is_new() {
        let dest = vec![
            rec(&[("name", "lint"), ("run", "old")]),
            rec(&[("name", "test"), ("run", "cargo test")]),
        ];
        let source = vec![
            rec(&[("name", "lint"), ("run", "new")]),
            rec(&[("name", "docs"), ("run", "mdbook")]),
        ];

        let plan = plan_keyed_merge(&RecItems, &dest, &source, None);

        assert_eq!(
            plan,
            KeyedMergePlan {
                replaced: vec![Replacement {
                    source: 0,
                    dest: 0,
                    field: "name".to_string(),
                    key: "lint".to_string(),
                }],
                new_items: vec![1],
                ambiguous_derived_keys: vec![],
            }
        );
    }

    #[test]
    fn keyless_item_is_new_only_when_not_in_dest_or_already_new() {
        let dest = vec![rec(&[("run", "echo hi")])];
        let source = vec![
            rec(&[("run", "echo hi")]),
            rec(&[("run", "echo new")]),
            rec(&[("run", "echo new")]),
        ];

        let plan = plan_keyed_merge(&RecItems, &dest, &source, None);

        assert_eq!(plan.replaced, Vec::<Replacement>::new());
        assert_eq!(plan.new_items, vec![1]);
    }

    #[test]
    fn missing_explicit_key_falls_back_to_candidates() {
        // Issue #394: with an explicit `key: repo` the nested `hooks` items
        // carry no `repo`, so a hook falls back to the candidates and keys on
        // its `id`; a changed hook then deep-merges in place instead of
        // piling up next to the stale copy as a duplicate.
        let dest = vec![rec(&[("id", "terraform_trivy"), ("args", "--old")])];
        let source = vec![rec(&[("id", "terraform_trivy"), ("args", "--new")])];

        let plan = plan_keyed_merge(&RecItems, &dest, &source, Some("repo"));

        assert_eq!(
            plan.replaced,
            vec![Replacement {
                source: 0,
                dest: 0,
                field: "id".to_string(),
                key: "terraform_trivy".to_string(),
            }]
        );
        assert_eq!(plan.new_items, Vec::<usize>::new());
    }

    #[test]
    fn resolve_key_prefers_explicit_key_over_candidates() {
        let item = rec(&[("name", "lint"), ("id", "lint")]);

        assert_eq!(
            resolve_key(&RecItems, &item, Some("id")),
            Some(("id", "lint".to_string()))
        );
    }

    #[test]
    fn explicit_key_overrides_candidates_and_keyless_items_dedupe() {
        let dest = vec![
            rec(&[("name", "a"), ("email", "x@example.com")]),
            rec(&[("run", "echo hi")]),
        ];
        let source = vec![
            rec(&[("name", "renamed"), ("email", "x@example.com")]),
            rec(&[("run", "echo hi")]),
        ];

        let plan = plan_keyed_merge(&RecItems, &dest, &source, Some("email"));

        assert_eq!(
            plan.replaced,
            vec![Replacement {
                source: 0,
                dest: 0,
                field: "email".to_string(),
                key: "x@example.com".to_string(),
            }]
        );
        // `{run: echo hi}` carries no `email` and no candidate field, so it
        // is keyless and dedupes by equality.
        assert_eq!(plan.new_items, Vec::<usize>::new());
    }

    #[test]
    fn candidates_are_tried_in_shared_order() {
        let dest = vec![
            rec(&[("uses", "actions/checkout@v4")]),
            rec(&[("id", "cache"), ("uses", "actions/cache@v4")]),
        ];
        let source = vec![
            rec(&[("uses", "actions/checkout@v4"), ("with", "fetch-depth=0")]),
            rec(&[("uses", "actions/other@v4"), ("id", "cache")]),
        ];

        let plan = plan_keyed_merge(&RecItems, &dest, &source, None);

        assert_eq!(
            plan.replaced,
            vec![Replacement {
                source: 0,
                dest: 0,
                field: "uses".to_string(),
                key: "actions/checkout".to_string(),
            }]
        );
        // `uses` outranks `id`, so a different action with the same `id` matches nothing.
        assert_eq!(plan.new_items, vec![1]);
    }

    #[test]
    fn unnamed_uses_step_matches_on_action_path_before_at() {
        // Issue #381: Renovate/Dependabot SHA bumps change only the part after
        // `@`, so unnamed `uses:` steps match on the action path before `@`.
        let dest = vec![
            rec(&[
                ("uses", "actions/checkout@11bd719"),
                ("with", "fetch-depth=0"),
            ]),
            rec(&[("uses", "./.github/actions/local")]),
            rec(&[("uses", "docker://alpine")]),
            rec(&[("uses", "docker://ghcr.io/org/img@sha256:old")]),
        ];
        let source = vec![
            rec(&[("uses", "actions/checkout@de0fac2")]),
            rec(&[("uses", "./.github/actions/local"), ("if", "always()")]),
            rec(&[("uses", "docker://alpine"), ("env", "A=1")]),
            rec(&[("uses", "docker://ghcr.io/org/img@sha256:new")]),
        ];

        let plan = plan_keyed_merge(&RecItems, &dest, &source, None);

        assert_eq!(
            plan.replaced,
            vec![
                Replacement {
                    source: 0,
                    dest: 0,
                    field: "uses".to_string(),
                    key: "actions/checkout".to_string(),
                },
                Replacement {
                    source: 1,
                    dest: 1,
                    field: "uses".to_string(),
                    key: "./.github/actions/local".to_string(),
                },
                Replacement {
                    source: 2,
                    dest: 2,
                    field: "uses".to_string(),
                    key: "docker://alpine".to_string(),
                },
                Replacement {
                    source: 3,
                    dest: 3,
                    field: "uses".to_string(),
                    key: "docker://ghcr.io/org/img".to_string(),
                },
            ]
        );
        assert_eq!(plan.new_items, Vec::<usize>::new());
        assert_eq!(plan.ambiguous_derived_keys, Vec::<String>::new());
    }

    #[test]
    fn named_dest_step_does_not_match_unnamed_uses_source_step() {
        // Naming a consumer-added step takes it out of the unnamed `uses:` pool
        // so an upstream bare `uses:` step updates the upstream's bare step
        // rather than clobbering the consumer's named step (issue #381).
        let dest = vec![
            rec(&[("name", "Checkout docs"), ("uses", "actions/checkout@old")]),
            rec(&[("uses", "actions/checkout@old")]),
        ];
        let source = vec![rec(&[("uses", "actions/checkout@new")])];

        let plan = plan_keyed_merge(&RecItems, &dest, &source, None);

        assert_eq!(
            plan.replaced,
            vec![Replacement {
                source: 0,
                dest: 1,
                field: "uses".to_string(),
                key: "actions/checkout".to_string(),
            }]
        );
        assert_eq!(plan.new_items, Vec::<usize>::new());
        assert_eq!(plan.ambiguous_derived_keys, Vec::<String>::new());
    }

    #[test]
    fn explicit_key_uses_matches_exact_value_without_stripping_at() {
        let dest = vec![rec(&[("uses", "actions/checkout@old")])];
        let source = vec![rec(&[("uses", "actions/checkout@new")])];

        let plan = plan_keyed_merge(&RecItems, &dest, &source, Some("uses"));

        assert_eq!(plan.replaced, Vec::<Replacement>::new());
        assert_eq!(plan.new_items, vec![0]);
    }

    #[test]
    fn multiple_unnamed_same_action_steps_pair_in_order_and_flag_ambiguity() {
        let dest = vec![
            rec(&[("uses", "actions/cache@old"), ("path", "a")]),
            rec(&[("uses", "actions/cache@old"), ("path", "b")]),
        ];
        let source = vec![
            rec(&[("uses", "actions/cache@new"), ("path", "a")]),
            rec(&[("uses", "actions/cache@new"), ("path", "b")]),
        ];

        let plan = plan_keyed_merge(&RecItems, &dest, &source, None);

        let slots: Vec<(usize, usize)> = plan.replaced.iter().map(|r| (r.source, r.dest)).collect();
        assert_eq!(slots, vec![(0, 0), (1, 1)]);
        assert_eq!(plan.new_items, Vec::<usize>::new());
        assert_eq!(
            plan.ambiguous_derived_keys,
            vec!["actions/cache".to_string()]
        );
    }

    #[test]
    fn leading_at_in_uses_is_not_collapsed_to_empty_key() {
        let dest = vec![rec(&[("uses", "@foo")])];
        let source = vec![rec(&[("uses", "@bar")])];

        let plan = plan_keyed_merge(&RecItems, &dest, &source, None);

        assert_eq!(plan.replaced, Vec::<Replacement>::new());
        assert_eq!(plan.new_items, vec![0]);
    }

    #[test]
    fn duplicate_keys_consume_dest_items_in_order() {
        let dest = vec![
            rec(&[("name", "x"), ("v", "1")]),
            rec(&[("name", "x"), ("v", "2")]),
        ];
        let source = vec![
            rec(&[("name", "x"), ("v", "3")]),
            rec(&[("name", "x"), ("v", "4")]),
            rec(&[("name", "x"), ("v", "5")]),
        ];

        let plan = plan_keyed_merge(&RecItems, &dest, &source, None);

        let slots: Vec<(usize, usize)> = plan.replaced.iter().map(|r| (r.source, r.dest)).collect();
        assert_eq!(slots, vec![(0, 0), (1, 1)]);
        assert_eq!(plan.new_items, vec![2]);
    }

    #[test]
    fn merge_vec_by_key_replaces_in_place_and_inserts_new_at_end() {
        let mut target = vec![
            rec(&[("name", "lint"), ("run", "old")]),
            rec(&[("name", "local-only")]),
        ];
        let source = vec![
            rec(&[("name", "docs")]),
            rec(&[("name", "lint"), ("run", "new")]),
        ];

        merge_vec_by_key(
            &RecItems,
            &mut target,
            &source,
            None,
            &InsertPosition::End,
            &site(),
            merge_rec,
        );

        assert_eq!(
            target,
            vec![
                rec(&[("name", "lint"), ("run", "new")]),
                rec(&[("name", "local-only")]),
                rec(&[("name", "docs")]),
            ]
        );
    }

    #[test]
    fn merge_vec_by_key_deep_merges_matched_items_keeping_dest_only_fields() {
        // Issue #372: a matched item is brought up to date, not discarded;
        // consumer-added fields inside it survive and source fields win.
        let mut target = vec![
            rec(&[("name", "lint"), ("run", "old"), ("consumer_extra", "keep")]),
            rec(&[("name", "local-only")]),
        ];
        let source = vec![rec(&[
            ("name", "lint"),
            ("run", "new"),
            ("upstream_new", "add"),
        ])];

        merge_vec_by_key(
            &RecItems,
            &mut target,
            &source,
            None,
            &InsertPosition::End,
            &site(),
            merge_rec,
        );

        assert_eq!(
            target,
            vec![
                rec(&[
                    ("name", "lint"),
                    ("run", "new"),
                    ("consumer_extra", "keep"),
                    ("upstream_new", "add"),
                ]),
                rec(&[("name", "local-only")]),
            ]
        );
    }

    #[test]
    fn merge_vec_by_key_is_a_fixed_point_after_deep_merge() {
        // Re-applying the same source after a deep merge changes nothing,
        // so a consumer that keeps its extra fields still gets a clean
        // `diff` (issue #372).
        let mut target = vec![rec(&[
            ("name", "lint"),
            ("run", "new"),
            ("consumer_extra", "keep"),
        ])];
        let source = vec![rec(&[("name", "lint"), ("run", "new")])];

        merge_vec_by_key(
            &RecItems,
            &mut target,
            &source,
            None,
            &InsertPosition::End,
            &site(),
            merge_rec,
        );

        assert_eq!(
            target,
            vec![rec(&[
                ("name", "lint"),
                ("run", "new"),
                ("consumer_extra", "keep"),
            ])]
        );
    }

    #[test]
    fn merge_vec_by_key_inserts_new_at_start() {
        let mut target = vec![rec(&[("name", "lint")])];
        let source = vec![rec(&[("name", "docs")]), rec(&[("name", "lint")])];

        merge_vec_by_key(
            &RecItems,
            &mut target,
            &source,
            None,
            &InsertPosition::Start,
            &site(),
            merge_rec,
        );

        assert_eq!(
            target,
            vec![rec(&[("name", "docs")]), rec(&[("name", "lint")])]
        );
    }

    #[test]
    fn merge_vec_by_key_inserts_new_after_anchor() {
        let mut target = vec![rec(&[("name", "checkout")]), rec(&[("name", "lint")])];
        let source = vec![
            rec(&[("name", "mise")]),
            rec(&[("name", "checkout"), ("run", "updated")]),
        ];

        merge_vec_by_key(
            &RecItems,
            &mut target,
            &source,
            None,
            &InsertPosition::After("checkout".into()),
            &site(),
            merge_rec,
        );

        assert_eq!(
            target,
            vec![
                rec(&[("name", "checkout"), ("run", "updated")]),
                rec(&[("name", "mise")]),
                rec(&[("name", "lint")]),
            ]
        );
    }

    #[test]
    fn merge_vec_by_key_inserts_new_before_anchor() {
        let mut target = vec![rec(&[("name", "checkout")]), rec(&[("name", "lint")])];
        let source = vec![rec(&[("name", "mise")])];

        merge_vec_by_key(
            &RecItems,
            &mut target,
            &source,
            None,
            &InsertPosition::Before("lint".into()),
            &site(),
            merge_rec,
        );

        assert_eq!(
            target,
            vec![
                rec(&[("name", "checkout")]),
                rec(&[("name", "mise")]),
                rec(&[("name", "lint")]),
            ]
        );
    }

    #[test]
    fn merge_vec_by_key_duplicate_anchor_uses_first_and_preserves_source_order() {
        let mut target = vec![
            rec(&[("name", "checkout"), ("run", "first")]),
            rec(&[("name", "lint")]),
            rec(&[("name", "checkout"), ("run", "second")]),
        ];
        let source = vec![rec(&[("name", "mise")]), rec(&[("name", "docs")])];

        merge_vec_by_key(
            &RecItems,
            &mut target,
            &source,
            None,
            &InsertPosition::After("checkout".into()),
            &site(),
            merge_rec,
        );

        assert_eq!(
            target,
            vec![
                rec(&[("name", "checkout"), ("run", "first")]),
                rec(&[("name", "mise")]),
                rec(&[("name", "docs")]),
                rec(&[("name", "lint")]),
                rec(&[("name", "checkout"), ("run", "second")]),
            ]
        );
    }

    #[test]
    fn merge_vec_by_key_missing_anchor_falls_back_to_end_with_warning() {
        testing_logger::setup();
        let mut target = vec![rec(&[("name", "checkout")])];
        let source = vec![rec(&[("name", "mise")])];

        merge_vec_by_key(
            &RecItems,
            &mut target,
            &source,
            None,
            &InsertPosition::After("missing".into()),
            &site(),
            merge_rec,
        );

        assert_eq!(
            target,
            vec![rec(&[("name", "checkout")]), rec(&[("name", "mise")])]
        );
        testing_logger::validate(|captured_logs| {
            let warning = captured_logs
                .iter()
                .find(|log| log.level == log::Level::Warn)
                .expect("missing anchor should warn");
            assert!(warning.body.contains("missing"));
            assert!(warning.body.contains("steps"));
        });
    }

    #[test]
    fn merge_vec_by_key_missing_anchor_without_new_items_does_not_warn() {
        testing_logger::setup();
        let mut target = vec![rec(&[("name", "checkout"), ("run", "current")])];
        let source = vec![rec(&[("name", "checkout"), ("run", "current")])];

        merge_vec_by_key(
            &RecItems,
            &mut target,
            &source,
            None,
            &InsertPosition::After("missing".into()),
            &site(),
            merge_rec,
        );

        assert_eq!(
            target,
            vec![rec(&[("name", "checkout"), ("run", "current")])]
        );
        testing_logger::validate(|captured_logs| {
            assert!(
                !captured_logs
                    .iter()
                    .any(|log| log.body.contains("position anchor")),
                "a no-op merge must not warn about an unused anchor"
            );
        });
    }

    #[test]
    fn merge_vec_by_key_anchor_matches_derived_uses_action_path() {
        let mut target = vec![rec(&[("uses", "actions/checkout@11bd719")])];
        let source = vec![rec(&[("uses", "jdx/mise-action@v2")])];

        merge_vec_by_key(
            &RecItems,
            &mut target,
            &source,
            None,
            &InsertPosition::After("actions/checkout".into()),
            &site(),
            merge_rec,
        );

        assert_eq!(
            target,
            vec![
                rec(&[("uses", "actions/checkout@11bd719")]),
                rec(&[("uses", "jdx/mise-action@v2")]),
            ]
        );
    }
}
