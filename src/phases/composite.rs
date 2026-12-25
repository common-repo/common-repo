//! Phase 4: Composite Filesystem Construction
//!
//! This is the fourth phase of the `common-repo` execution pipeline. Its
//! responsibility is to construct a single, composite filesystem from all the
//! intermediate filesystems produced by Phase 2, using the operation order
//! calculated in Phase 3.
//!
//! The sequential `self:` pipeline merges one sub-composite at a time using
//! [`integrate_sub_composite`] instead of calling `execute` over the full
//! intermediate map. That path applies the same auto-merge rules as the batch
//! merge: when the incoming sub-composite declares auto-merge for a path that
//! already exists in the parent, content is merged in a format-aware way
//! rather than overwriting blindly.
//!
//! ## Process
//!
//! 1.  **Variable Consolidation**: Template variables from every level of
//!     the tree are combined into a single set. On conflict the precedence
//!     is, highest first:
//!     - **Own blocks**: a repo's own `template-vars` blocks, no matter
//!       where they appear in its config file. For an upstream, "own"
//!       includes the `with:` operations a consumer appends to it, and
//!       those beat the upstream's own blocks because they are applied
//!       after them.
//!     - **Later sibling**: the later of two sibling `repo:` entries at the
//!       same level, compared by each sibling's whole resolved result, so a
//!       value a later sibling inherits from its own ancestor beats an
//!       earlier sibling's own value.
//!     - **Earlier sibling**: applies wherever no later sibling defines the
//!       variable.
//!     - **Ancestor gap-fill**: within one `repo:` entry's chain, a nearer
//!       level beats a more distant one; ancestors only fill in variables
//!       nothing nearer defines.
//!
//!     The user-facing description of these tiers is the "Variable
//!     Cascading" section of `docs/src/configuration.md`
//!     (`docs/src/configuration.md#variable-cascading`); keep the two in
//!     sync. The production implementation lives in
//!     [`super::orchestrator::execute_sequential_pipeline`] (the consumer
//!     level) and [`super::orchestrator::resolve_repo_inline`] (nested
//!     levels). The `execute` function in this module is the retired batch
//!     path, compiled for tests only; it applies a plain last-write-wins
//!     over the `OperationOrder`.
//!
//! 2.  **Template Processing**: Once the variables are consolidated, each
//!     `IntermediateFS`'s underlying `MemoryFS` is processed for templates
//!     using the consolidated set of variables. This step substitutes all the
//!     `__COMMON_REPO__VAR__` placeholders with their final values.
//!
//! 3.  **Filesystem Merging**: After template processing, the `MemoryFS` from
//!     each `IntermediateFS` is merged into the composite filesystem. The merge
//!     is performed in the `OperationOrder`, which again ensures a "last-write-wins"
//!     behavior, where files from more specific repositories overwrite those
//!     from their ancestors.
//!
//! 4.  **Collect Deferred Merge Operations**: Merge operations from each
//!     repository are collected in operation order but not executed. They are
//!     returned alongside the composite filesystem for execution during Phase 5,
//!     after local files are available as merge destinations.
//!
//! This phase produces a `MemoryFS` and a `Vec<Operation>` of deferred merge
//! operations, ready for the final local merge in the next phase.

use std::collections::{HashMap, HashSet};

use log::warn;

use super::IntermediateFS;
#[cfg(test)]
use super::OperationOrder;
use crate::config::Operation;
use crate::error::{Error, Result};
use crate::filesystem::MemoryFS;

/// Executes Phase 4 of the pipeline (batch mode).
///
/// This function orchestrates the construction of the composite filesystem
/// by first processing all templates with a unified set of variables and
/// then merging the resulting filesystems in the correct order.
///
/// Compiled for tests only. The production pipeline uses the sequential
/// model via [`super::orchestrator::execute_sequential_pipeline`].
#[cfg(test)]
pub fn execute(
    order: &OperationOrder,
    intermediate_fss: &HashMap<String, IntermediateFS>,
) -> Result<(MemoryFS, Vec<Operation>)> {
    // First, collect all template variables from all intermediate filesystems in operation order
    let mut all_template_vars = HashMap::new();
    for repo_key in &order.order {
        if let Some(intermediate_fs) = intermediate_fss.get(repo_key) {
            for (key, value) in &intermediate_fs.template_vars {
                // Later repositories override earlier ones (consistent with other operations)
                all_template_vars.insert(key.clone(), value.clone());
            }
        }
    }

    // Process templates in each intermediate filesystem
    let mut processed_fss = HashMap::new();
    for (repo_key, intermediate_fs) in intermediate_fss {
        let mut processed_fs = intermediate_fs.fs.clone();
        crate::operators::template::process(&mut processed_fs, &all_template_vars)?;
        processed_fss.insert(repo_key.clone(), processed_fs);
    }

    // Merge processed filesystems in the operation order
    // Later filesystems in the order take precedence (last-write-wins),
    // EXCEPT when the incoming repo declares an auto-merge for a file that
    // already exists in the composite — in that case, perform format-aware
    // merging to accumulate content from multiple upstreams.
    let mut composite_fs = MemoryFS::new();
    let mut deferred_ops = Vec::new();

    for repo_key in &order.order {
        if let Some(processed_fs) = processed_fss.get(repo_key) {
            // Get this repo's merge operations to check for auto-merge declarations
            let merge_ops = intermediate_fss
                .get(repo_key)
                .map(|ifs| &ifs.merge_operations)
                .cloned()
                .unwrap_or_default();

            // Build a map of auto-merge target paths -> operations for this repo
            let auto_merge_targets = collect_auto_merge_targets(&merge_ops);

            // Merge files individually, checking for auto-merge conflicts
            merge_filesystem_with_auto_merge(
                &mut composite_fs,
                processed_fs,
                &auto_merge_targets,
                &HashSet::new(),
            )?;

            // Collect merge operations for Phase 5 deferred execution
            if let Some(intermediate_fs) = intermediate_fss.get(repo_key) {
                deferred_ops.extend(intermediate_fs.merge_operations.clone());
            }
        } else {
            // This shouldn't happen if Phase 2 and Phase 3 are implemented correctly
            return Err(Error::Filesystem {
                message: format!(
                    "Missing intermediate filesystem for repository: {}",
                    repo_key
                ),
            });
        }
    }

    Ok((composite_fs, deferred_ops))
}

/// Merge a source filesystem into a target filesystem
///
/// All files from source_fs are copied to target_fs. If a file already exists
/// in target_fs, it is overwritten (last-write-wins strategy).
/// This preserves file metadata from the source filesystem.
#[cfg(test)]
fn merge_filesystem(target_fs: &mut MemoryFS, source_fs: &MemoryFS) -> Result<()> {
    for (path, file) in source_fs.files() {
        target_fs.add_file(path, file.clone())?;
    }
    Ok(())
}

/// Collect auto-merge target paths from a set of merge operations.
///
/// Returns a map from target file path to the corresponding Operation,
/// for operations that have `auto_merge` set.
///
/// Only collects non-explicitly-deferred ops. Used by the test-only batch
/// pipeline (`execute`) where `defer: true` ops are reserved for Phase 5.
#[cfg(test)]
fn collect_auto_merge_targets(ops: &[Operation]) -> HashMap<String, Operation> {
    let mut targets = HashMap::new();
    for op in ops {
        // Only collect non-explicitly-deferred auto-merge ops for Phase 4 inter-repo merging.
        // Ops with explicit `defer: true` are reserved for Phase 5 (consumer local file merge).
        if !is_explicitly_deferred(op) {
            if let Some(path) = get_auto_merge_path(op) {
                targets.insert(path.to_string(), op.clone());
            }
        }
    }
    targets
}

/// Collect ALL auto-merge target paths regardless of defer status.
///
/// Used by the sequential pipeline where there is no separate Phase 4/5
/// split — all auto-merge conflict resolution happens during integration.
///
/// `ops` is ordered nearest-first: the integrating repo's own declarations
/// come before the ones it inherited from its upstreams, and inherited ones
/// nearer-first (the order [`super::orchestrator::resolve_repo_inline_inner`]
/// builds). When several declarations name the same path, the nearest one
/// wins (issue #383); a duplicate whose parameters differ is announced so
/// the discarded declaration is visible instead of silently dropped.
fn collect_all_auto_merge_targets(ops: &[Operation]) -> HashMap<String, Operation> {
    use std::collections::hash_map::Entry;

    let mut targets: HashMap<String, Operation> = HashMap::new();
    for op in ops {
        let Some(path) = get_auto_merge_path(op) else {
            continue;
        };
        match targets.entry(path.to_string()) {
            Entry::Occupied(existing) => {
                if existing.get() != op {
                    warn!(
                        "auto-merge declared more than once for {}: keeping the nearer \
                         declaration ({}), discarding {} from a farther upstream",
                        path,
                        describe_merge_declaration(existing.get()),
                        describe_merge_declaration(op),
                    );
                }
                // Nearest wins: the first declaration in the list is the
                // one closest to the consumer.
            }
            Entry::Vacant(slot) => {
                slot.insert(op.clone());
            }
        }
    }
    targets
}

/// Whether `path` matches any of an `exclude` operator's glob patterns,
/// using the same matcher as the exclude operator itself. An invalid
/// pattern cannot match (the exclude operator itself errors on it before
/// cancellation sites run).
pub(crate) fn path_matches_any(path: &str, patterns: &[String]) -> bool {
    patterns
        .iter()
        .any(|pattern| crate::path::glob_match(pattern, path).unwrap_or(false))
}

/// Short description of an auto-merge declaration for the duplicate
/// warning: the merge format, array mode, and key.
fn describe_merge_declaration(op: &Operation) -> String {
    use crate::config::ArrayMergeMode;
    let (format, mode, key) = match op {
        Operation::Yaml { yaml } => ("yaml", yaml.array_mode, yaml.key.as_deref()),
        Operation::Json { json } => ("json", json.array_mode, json.key.as_deref()),
        Operation::Toml { toml } => ("toml", toml.array_mode, toml.key.as_deref()),
        Operation::Ini { .. } => return "ini merge".to_string(),
        Operation::Markdown { .. } => return "markdown merge".to_string(),
        Operation::Xml { xml } => ("xml", xml.array_mode, xml.key.as_deref()),
        _ => return "merge".to_string(),
    };
    let mode_name = match mode {
        ArrayMergeMode::Replace => "replace",
        ArrayMergeMode::Append => "append",
        ArrayMergeMode::AppendUnique => "append_unique",
        ArrayMergeMode::MergeByKey => "merge_by_key",
    };
    match key {
        Some(key) => format!("{format} array_mode={mode_name} key={key}"),
        None => format!("{format} array_mode={mode_name}"),
    }
}

/// Returns true if the operation has `defer: true` set explicitly.
/// A plain `auto_merge` op without `defer: true` is an inter-repo merge (Phase 4).
fn is_explicitly_deferred(op: &Operation) -> bool {
    match op {
        Operation::Yaml { yaml } => yaml.defer.unwrap_or(false),
        Operation::Json { json } => json.defer.unwrap_or(false),
        Operation::Toml { toml } => toml.defer.unwrap_or(false),
        Operation::Ini { ini } => ini.defer.unwrap_or(false),
        Operation::Markdown { markdown } => markdown.defer.unwrap_or(false),
        Operation::Xml { xml } => xml.defer.unwrap_or(false),
        _ => false,
    }
}

/// Extract the auto-merge target path from an operation, if it has one.
pub(crate) fn get_auto_merge_path(op: &Operation) -> Option<&str> {
    match op {
        Operation::Yaml { yaml } => yaml.auto_merge.as_deref(),
        Operation::Json { json } => json.auto_merge.as_deref(),
        Operation::Toml { toml } => toml.auto_merge.as_deref(),
        Operation::Ini { ini } => ini.auto_merge.as_deref(),
        Operation::Markdown { markdown } => markdown.auto_merge.as_deref(),
        Operation::Xml { xml } => xml.auto_merge.as_deref(),
        _ => None,
    }
}

/// Whether an auto-merge operation merges arrays by key. Only the keyed mode
/// replaces matched items, so only it needs the own-file precedence handling
/// in [`merge_into_composite_file`].
fn uses_merge_by_key(op: &Operation) -> bool {
    use crate::config::ArrayMergeMode::MergeByKey;
    match op {
        Operation::Yaml { yaml } => yaml.array_mode == MergeByKey,
        Operation::Json { json } => json.array_mode == MergeByKey,
        Operation::Toml { toml } => toml.array_mode == MergeByKey,
        Operation::Xml { xml } => xml.array_mode == MergeByKey,
        _ => false,
    }
}

/// Stage `source` under a temporary name and merge it into the composite file
/// at `dest`, driven by the auto-merge declaration `merge_op`.
fn merge_staged_file(
    fs: &mut MemoryFS,
    merge_op: &Operation,
    source: &crate::filesystem::File,
    dest: &str,
    temp_prefix: &str,
) -> Result<()> {
    let temp_path = format!("{temp_prefix}{dest}");
    fs.add_file(&temp_path, source.clone())?;
    let explicit_op = make_explicit_merge_op(merge_op, &temp_path, dest);
    execute_merge_operation(fs, &explicit_op)?;
    fs.remove_file(&temp_path)?;
    Ok(())
}

/// Merge an upstream's copy of an auto-merge target into the composite file
/// already at `path`.
///
/// `own` says whether the file at `path` entered the composite through the
/// repo's own `include` rather than from another upstream. The merge
/// operators take the source's version of every keyed match, so with the
/// upstream as the source a middle tier's deliberate edit to an inherited
/// step would be reverted to its base's copy (the multi-tier shape of issue
/// #370). For an own file under `merge_by_key`, the upstream is merged in
/// first, which keeps the own item order and appends upstream-only items,
/// and the own content is then re-applied so its versions of matched items
/// win. The other array modes keep the single upstream-as-source pass:
/// `append_unique` never replaces an existing item, so the own edit survives
/// without a second pass, and changing its scalar precedence would alter
/// behavior that existing fixtures pin down.
pub(crate) fn merge_into_composite_file(
    fs: &mut MemoryFS,
    merge_op: &Operation,
    path: &str,
    upstream: &crate::filesystem::File,
    own: bool,
) -> Result<()> {
    let own_snapshot = if own && uses_merge_by_key(merge_op) {
        fs.get_file(path).cloned()
    } else {
        None
    };

    merge_staged_file(
        fs,
        merge_op,
        upstream,
        path,
        crate::merge::keyed::AUTO_MERGE_UPSTREAM_PREFIX,
    )?;

    if let Some(own_file) = own_snapshot {
        merge_staged_file(
            fs,
            merge_op,
            &own_file,
            path,
            crate::merge::keyed::AUTO_MERGE_OWN_PREFIX,
        )?;
    }
    Ok(())
}

/// Create a synthetic merge operation with explicit source and dest paths,
/// preserving all other parameters from the original auto-merge operation.
pub(crate) fn make_explicit_merge_op(op: &Operation, source: &str, dest: &str) -> Operation {
    match op {
        Operation::Yaml { yaml } => Operation::Yaml {
            yaml: crate::config::YamlMergeOp {
                source: Some(source.to_string()),
                dest: Some(dest.to_string()),
                path: yaml.path.clone(),
                // Inter-repo accumulation: upgrade default Replace to AppendUnique
                // so each upstream's array entries are preserved, not overwritten.
                array_mode: if yaml.array_mode == crate::config::ArrayMergeMode::Replace {
                    crate::config::ArrayMergeMode::AppendUnique
                } else {
                    yaml.array_mode
                },
                position: yaml.position.clone(),
                key: yaml.key.clone(),
                defer: None,
                auto_merge: None,
            },
        },
        Operation::Json { json } => Operation::Json {
            json: crate::config::JsonMergeOp {
                source: Some(source.to_string()),
                dest: Some(dest.to_string()),
                path: json.path.clone(),
                array_mode: if json.array_mode == crate::config::ArrayMergeMode::Replace {
                    crate::config::ArrayMergeMode::AppendUnique
                } else {
                    json.array_mode
                },
                position: json.position.clone(),
                key: json.key.clone(),
                defer: None,
                auto_merge: None,
            },
        },
        Operation::Toml { toml } => Operation::Toml {
            toml: crate::config::TomlMergeOp {
                source: Some(source.to_string()),
                dest: Some(dest.to_string()),
                path: toml.path.clone(),
                array_mode: if toml.array_mode == crate::config::ArrayMergeMode::Replace {
                    crate::config::ArrayMergeMode::AppendUnique
                } else {
                    toml.array_mode
                },
                position: toml.position.clone(),
                preserve_comments: toml.preserve_comments,
                key: toml.key.clone(),
                defer: None,
                auto_merge: None,
            },
        },
        Operation::Ini { ini } => Operation::Ini {
            ini: crate::config::IniMergeOp {
                source: Some(source.to_string()),
                dest: Some(dest.to_string()),
                section: ini.section.clone(),
                append: ini.append,
                allow_duplicates: ini.allow_duplicates,
                defer: None,
                auto_merge: None,
            },
        },
        Operation::Markdown { markdown } => Operation::Markdown {
            markdown: crate::config::MarkdownMergeOp {
                source: Some(source.to_string()),
                dest: Some(dest.to_string()),
                section: markdown.section.clone(),
                append: markdown.append,
                level: markdown.level,
                position: markdown.position.clone(),
                create_section: markdown.create_section,
                defer: None,
                auto_merge: None,
            },
        },
        Operation::Xml { xml } => Operation::Xml {
            xml: crate::config::XmlMergeOp {
                source: Some(source.to_string()),
                dest: Some(dest.to_string()),
                path: xml.path.clone(),
                // Inter-repo accumulation: upgrade default Replace to AppendUnique
                // so each upstream's array entries are preserved, not overwritten.
                array_mode: if xml.array_mode == crate::config::ArrayMergeMode::Replace {
                    crate::config::ArrayMergeMode::AppendUnique
                } else {
                    xml.array_mode
                },
                position: xml.position.clone(),
                key: xml.key.clone(),
                defer: None,
                auto_merge: None,
            },
        },
        // Should not be called with non-merge operations
        _ => op.clone(),
    }
}

/// Overlay composite files onto a target FS, using format-aware auto-merge
/// for paths that have auto-merge declarations.
///
/// This is the public entry point used by the orchestrator to merge the
/// composite (built during the sequential pass) onto local files during
/// Phase 5. For paths where both target and source have a file and an
/// auto-merge declaration exists, the content is merged rather than
/// overwritten.
pub(crate) fn merge_composite_with_auto_merge(
    target_fs: &mut MemoryFS,
    source_fs: &MemoryFS,
    auto_merge_targets: &HashMap<String, Operation>,
) -> Result<()> {
    // The consumer's local file never counts as own-authored here: the
    // upstream composite wins keyed matches so upstream bumps land.
    merge_filesystem_with_auto_merge(target_fs, source_fs, auto_merge_targets, &HashSet::new())
}

/// Merge a source filesystem into a target filesystem with auto-merge awareness.
///
/// For each file in source_fs:
/// - If the file does NOT exist in target_fs: add it (normal behaviour)
/// - If the file exists AND has an auto-merge declaration: perform format-aware
///   merge to accumulate content from both repos
/// - If the file exists but NO auto-merge: overwrite (last-write-wins, normal behaviour)
///
/// `own_paths` lists target files that entered through the integrating
/// repo's own `include`; see [`merge_into_composite_file`] for why they keep
/// precedence over the source under `merge_by_key`.
fn merge_filesystem_with_auto_merge(
    target_fs: &mut MemoryFS,
    source_fs: &MemoryFS,
    auto_merge_targets: &HashMap<String, Operation>,
    own_paths: &HashSet<String>,
) -> Result<()> {
    for (path, file) in source_fs.files() {
        let path_str = path.to_string_lossy();
        if target_fs.exists(path) {
            if let Some(merge_op) = auto_merge_targets.get(path_str.as_ref()) {
                // Auto-merge conflict: merge instead of overwrite.
                let own = own_paths.contains(path_str.as_ref());
                merge_into_composite_file(target_fs, merge_op, &path_str, file, own)?;
            } else {
                // No auto-merge declaration: last-write-wins
                target_fs.add_file(path, file.clone())?;
            }
        } else {
            // No conflict: just add the file
            target_fs.add_file(path, file.clone())?;
        }
    }
    Ok(())
}

/// Integrate a sub-composite into an existing parent composite at the
/// current declaration position.
///
/// This is the incremental counterpart to the batch [`execute`] function.
/// When a `repo:` operation fires during a sequential pass, the sub-repo's
/// pipeline produces an [`IntermediateFS`]. This function merges that
/// sub-composite into the parent composite:
///
/// 1. Files from the sub-composite are merged into the parent. Conflicts
///    where the sub-composite declares an auto-merge trigger format-aware
///    merging (reusing [`merge_filesystem_with_auto_merge`]). Other
///    conflicts use last-write-wins.
///
/// 2. Deferred merge operations whose destination already exists in the
///    parent composite execute immediately (the dest file is available).
///
/// 3. Deferred merge operations whose destination is not yet in the
///    parent are returned for later execution during Phase 5, after local
///    files become available.
///
/// # Returns
///
/// A `Vec<Operation>` of residual deferred merge operations that could
/// not be executed because their destination was missing from the parent
/// composite at this point.
#[cfg(test)]
pub(crate) fn integrate_sub_composite(
    parent_fs: &mut MemoryFS,
    sub_composite: &IntermediateFS,
) -> Result<Vec<Operation>> {
    let mut targets = HashMap::new();
    integrate_sub_composite_with_targets(parent_fs, sub_composite, &mut targets, &HashSet::new())
}

/// Variant of [`integrate_sub_composite`] that maintains an accumulated set of
/// auto-merge targets across multiple sequential integrations.
///
/// In the sequential pipeline, repos are integrated one at a time. If repo A
/// declares auto-merge for a file and repo B also provides that file later,
/// the auto-merge from repo A must still trigger even though repo A was already
/// integrated. The `accumulated_targets` map carries forward auto-merge
/// declarations from all previously integrated repos.
///
/// Auto-merge ops with `defer: true` are included in the targets (unlike the
/// batch pipeline) because there is no separate Phase 5 — conflict resolution
/// happens entirely during integration.
///
/// `own_paths` names parent files that the integrating repo pulled in through
/// its own `include`; under `merge_by_key` those keep precedence over the
/// sub-composite (see [`merge_into_composite_file`]).
pub(crate) fn integrate_sub_composite_with_targets(
    parent_fs: &mut MemoryFS,
    sub_composite: &IntermediateFS,
    accumulated_targets: &mut HashMap<String, Operation>,
    own_paths: &HashSet<String>,
) -> Result<Vec<Operation>> {
    // 1. Add this sub-composite's auto-merge targets (including deferred) to the
    //    accumulated set so that future integrations can also trigger merges for
    //    these files.
    let new_targets = collect_all_auto_merge_targets(&sub_composite.merge_operations);
    accumulated_targets.extend(new_targets);

    // 2. Merge sub-composite files into parent (with auto-merge awareness).
    //    Uses the accumulated targets from ALL prior + current integrations.
    merge_filesystem_with_auto_merge(parent_fs, &sub_composite.fs, accumulated_targets, own_paths)?;

    // 3. Execute deferred merges where dest exists in parent; collect rest.
    //    Auto-merge ops are skipped here because they were already handled
    //    during the file merge above (the incoming file was staged under a
    //    temp name and merged format-aware). Only explicit source/dest deferred
    //    ops need processing.
    let mut residual_ops = Vec::new();
    for op in &sub_composite.merge_operations {
        if !is_explicitly_deferred(op) {
            // Non-deferred ops were already handled during file merge above
            // (auto-merge conflicts). Skip them here.
            continue;
        }
        // Auto-merge ops were already handled during file merge; executing
        // them again with source==dest would be a no-op at best.
        if get_auto_merge_path(op).is_some() {
            continue;
        }
        // Deferred op with explicit source/dest: check if dest exists in parent
        let dest_exists = op
            .merge_effective_dest()
            .is_some_and(|d| parent_fs.exists(d));

        if dest_exists {
            execute_merge_operation(parent_fs, op)?;
        } else {
            residual_ops.push(op.clone());
        }
    }

    Ok(residual_ops)
}

/// Execute a single merge operation on the composite filesystem
///
/// This function dispatches to the appropriate merge operation handler
/// based on the operation type (YAML, JSON, TOML, INI, Markdown, or XML).
///
/// Made `pub(crate)` so Phase 5 can execute deferred merge operations
/// after local files are available.
pub(crate) fn execute_merge_operation(fs: &mut MemoryFS, operation: &Operation) -> Result<()> {
    match operation {
        Operation::Yaml { yaml } => crate::merge::yaml::apply_yaml_merge_operation(fs, yaml),
        Operation::Json { json } => crate::merge::json::apply_json_merge_operation(fs, json),
        Operation::Toml { toml } => crate::merge::toml::apply_toml_merge_operation(fs, toml),
        Operation::Ini { ini } => crate::merge::ini::apply_ini_merge_operation(fs, ini),
        Operation::Markdown { markdown } => {
            crate::merge::markdown::apply_markdown_merge_operation(fs, markdown)
        }
        Operation::Xml { xml } => crate::merge::xml::apply_xml_merge_operation(fs, xml),
        _ => {
            // Non-merge operations should not be passed to this function
            Err(Error::Filesystem {
                message: format!("Unexpected non-merge operation: {:?}", operation),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{
        collect_all_auto_merge_targets, execute, make_explicit_merge_op, IntermediateFS,
        OperationOrder,
    };
    use crate::error::Error;
    use crate::filesystem::MemoryFS;

    #[test]
    fn test_collect_all_auto_merge_targets_nearest_declaration_wins() {
        use crate::config::{ArrayMergeMode, Operation, YamlMergeOp};

        // The merge-operations list is nearest-first: the integrating
        // repo's own declaration precedes the ones it inherited. When both
        // name the same path, the nearer one wins (issue #383) — the old
        // behavior kept the last, i.e. the farthest upstream's.
        let ops = vec![
            Operation::Yaml {
                yaml: YamlMergeOp::new()
                    .auto_merge(".github/workflows/ci.yaml")
                    .array_mode(ArrayMergeMode::MergeByKey),
            },
            Operation::Yaml {
                yaml: YamlMergeOp::new()
                    .auto_merge(".github/workflows/ci.yaml")
                    .array_mode(ArrayMergeMode::AppendUnique),
            },
        ];

        let targets = collect_all_auto_merge_targets(&ops);
        assert_eq!(targets.len(), 1, "one path, one winning declaration");
        match &targets[".github/workflows/ci.yaml"] {
            Operation::Yaml { yaml } => {
                assert_eq!(yaml.array_mode, ArrayMergeMode::MergeByKey);
            }
            other => panic!("expected yaml op, got {:?}", other),
        }
    }

    #[test]
    fn test_collect_all_auto_merge_targets_keeps_first_across_formats() {
        use crate::config::{ArrayMergeMode, JsonMergeOp, Operation};

        // A nearer json declaration beats a farther xml declaration for
        // the same path; formats do not matter, distance does.
        let ops = vec![
            Operation::Json {
                json: JsonMergeOp::new()
                    .auto_merge("config")
                    .array_mode(ArrayMergeMode::MergeByKey)
                    .key("name"),
            },
            Operation::Xml {
                xml: crate::config::XmlMergeOp::new()
                    .auto_merge("config")
                    .array_mode(ArrayMergeMode::AppendUnique),
            },
        ];

        let targets = collect_all_auto_merge_targets(&ops);
        assert_eq!(targets.len(), 1);
        assert!(
            matches!(targets["config"], Operation::Json { .. }),
            "the nearer json declaration must win"
        );
    }

    #[test]
    fn test_collect_all_auto_merge_targets_identical_duplicates_collapse() {
        use crate::config::{ArrayMergeMode, Operation, YamlMergeOp};

        let decl = || Operation::Yaml {
            yaml: YamlMergeOp::new()
                .auto_merge("ci.yaml")
                .array_mode(ArrayMergeMode::AppendUnique),
        };
        let targets = collect_all_auto_merge_targets(&[decl(), decl()]);
        assert_eq!(targets.len(), 1);
    }

    #[test]
    fn test_make_explicit_merge_op_preserves_merge_by_key_and_key() {
        use crate::config::{ArrayMergeMode, Operation, YamlMergeOp};

        let op = Operation::Yaml {
            yaml: YamlMergeOp::new()
                .auto_merge(".github/workflows/ci.yaml")
                .array_mode(ArrayMergeMode::MergeByKey)
                .key("name"),
        };

        let explicit = make_explicit_merge_op(&op, "staged.yaml", "local.yaml");
        match explicit {
            Operation::Yaml { yaml } => {
                // merge_by_key must NOT be upgraded to AppendUnique (which
                // would reintroduce issue #370's duplication).
                assert_eq!(yaml.array_mode, ArrayMergeMode::MergeByKey);
                assert_eq!(yaml.key.as_deref(), Some("name"));
                assert_eq!(yaml.source.as_deref(), Some("staged.yaml"));
                assert_eq!(yaml.dest.as_deref(), Some("local.yaml"));
            }
            other => panic!("expected yaml op, got {:?}", other),
        }
    }

    #[test]
    fn test_make_explicit_merge_op_preserves_merge_by_key_for_json() {
        use crate::config::{ArrayMergeMode, JsonMergeOp, Operation};

        let op = Operation::Json {
            json: JsonMergeOp::new()
                .auto_merge("deploy.json")
                .array_mode(ArrayMergeMode::MergeByKey)
                .key("id"),
        };

        let explicit = make_explicit_merge_op(&op, "staged.json", "deploy.json");
        match explicit {
            Operation::Json { json } => {
                assert_eq!(json.array_mode, ArrayMergeMode::MergeByKey);
                assert_eq!(json.key.as_deref(), Some("id"));
                assert_eq!(json.source.as_deref(), Some("staged.json"));
                assert_eq!(json.dest.as_deref(), Some("deploy.json"));
            }
            other => panic!("expected json op, got {:?}", other),
        }
    }

    #[test]
    fn test_make_explicit_merge_op_preserves_merge_by_key_for_toml() {
        use crate::config::{ArrayMergeMode, Operation, TomlMergeOp};

        let op = Operation::Toml {
            toml: TomlMergeOp::new()
                .auto_merge("Cargo.toml")
                .array_mode(ArrayMergeMode::MergeByKey)
                .key("name"),
        };

        let explicit = make_explicit_merge_op(&op, "staged.toml", "Cargo.toml");
        match explicit {
            Operation::Toml { toml } => {
                assert_eq!(toml.array_mode, ArrayMergeMode::MergeByKey);
                assert_eq!(toml.key.as_deref(), Some("name"));
                assert_eq!(toml.source.as_deref(), Some("staged.toml"));
                assert_eq!(toml.dest.as_deref(), Some("Cargo.toml"));
            }
            other => panic!("expected toml op, got {:?}", other),
        }
    }

    #[test]
    fn test_make_explicit_merge_op_preserves_merge_by_key_for_xml() {
        use crate::config::{ArrayMergeMode, Operation, XmlMergeOp};

        let op = Operation::Xml {
            xml: XmlMergeOp::new()
                .auto_merge("config.xml")
                .array_mode(ArrayMergeMode::MergeByKey)
                .key("id"),
        };

        let explicit = make_explicit_merge_op(&op, "staged.xml", "config.xml");
        match explicit {
            Operation::Xml { xml } => {
                assert_eq!(xml.array_mode, ArrayMergeMode::MergeByKey);
                assert_eq!(xml.key.as_deref(), Some("id"));
                assert_eq!(xml.source.as_deref(), Some("staged.xml"));
                assert_eq!(xml.dest.as_deref(), Some("config.xml"));
            }
            other => panic!("expected xml op, got {:?}", other),
        }
    }

    /// Issue #370, multi-tier shape: a repo that includes its own copy of a
    /// keyed auto-merge target and then integrates the upstream that declared
    /// the merge must keep its own version of matched items, in its own
    /// order, with upstream-only items appended.
    #[test]
    fn test_integration_keeps_own_keyed_items_over_upstream() {
        use std::collections::HashSet;

        use crate::config::{ArrayMergeMode, Operation, YamlMergeOp};
        use crate::phases::composite::integrate_sub_composite_with_targets;

        let own = "\
jobs:
  test:
    steps:
    - name: Check coverage threshold
      run: coverage verify --threshold 80
    - name: Middle only
      run: echo middle
";
        let upstream = "\
jobs:
  test:
    steps:
    - name: Check coverage threshold
      run: coverage verify --threshold 70
    - name: Base only
      run: echo base
";
        let mut parent = MemoryFS::new();
        parent
            .add_file_string(".github/workflows/ci.yaml", own)
            .unwrap();
        let own_paths: HashSet<String> = [".github/workflows/ci.yaml".to_string()].into();

        let mut base_fs = MemoryFS::new();
        base_fs
            .add_file_string(".github/workflows/ci.yaml", upstream)
            .unwrap();
        let mut base = IntermediateFS::new(base_fs, "../base".to_string(), String::new());
        base.merge_operations.push(Operation::Yaml {
            yaml: YamlMergeOp::new()
                .auto_merge(".github/workflows/ci.yaml")
                .array_mode(ArrayMergeMode::MergeByKey),
        });

        let mut accumulated = HashMap::new();
        integrate_sub_composite_with_targets(&mut parent, &base, &mut accumulated, &own_paths)
            .unwrap();

        let merged = String::from_utf8(
            parent
                .get_file(".github/workflows/ci.yaml")
                .unwrap()
                .content
                .clone(),
        )
        .unwrap();
        assert_eq!(
            merged,
            "\
jobs:
  test:
    steps:
    - name: Check coverage threshold
      run: coverage verify --threshold 80
    - name: Middle only
      run: echo middle
    - name: Base only
      run: echo base
"
        );
    }

    /// A later sibling upstream still wins keyed matches over an earlier
    /// sibling's file: nothing in the parent composite is own-authored.
    #[test]
    fn test_integration_later_sibling_wins_keyed_items_when_not_own() {
        use std::collections::HashSet;

        use crate::config::{ArrayMergeMode, Operation, YamlMergeOp};
        use crate::phases::composite::integrate_sub_composite_with_targets;

        let mut parent = MemoryFS::new();
        parent
            .add_file_string("ci.yaml", "steps:\n- name: Check\n  run: a\n")
            .unwrap();

        let mut b_fs = MemoryFS::new();
        b_fs.add_file_string("ci.yaml", "steps:\n- name: Check\n  run: b\n")
            .unwrap();
        let mut b = IntermediateFS::new(b_fs, "../b".to_string(), String::new());
        b.merge_operations.push(Operation::Yaml {
            yaml: YamlMergeOp::new()
                .auto_merge("ci.yaml")
                .array_mode(ArrayMergeMode::MergeByKey),
        });

        let mut accumulated = HashMap::new();
        integrate_sub_composite_with_targets(&mut parent, &b, &mut accumulated, &HashSet::new())
            .unwrap();

        let merged =
            String::from_utf8(parent.get_file("ci.yaml").unwrap().content.clone()).unwrap();
        assert_eq!(merged, "steps:\n- name: Check\n  run: b\n");
    }

    #[test]
    fn test_phase4_execute_merge_no_conflicts() {
        // Test merging two filesystems with no conflicts
        let mut fs1 = MemoryFS::new();
        fs1.add_file_string("file1.txt", "content1").unwrap();
        let mut fs2 = MemoryFS::new();
        fs2.add_file_string("file2.txt", "content2").unwrap();

        let mut intermediate_fss = HashMap::new();
        intermediate_fss.insert(
            "https://github.com/repo-a.git@main".to_string(),
            IntermediateFS::new(
                fs1,
                "https://github.com/repo-a.git".to_string(),
                "main".to_string(),
            ),
        );
        intermediate_fss.insert(
            "https://github.com/repo-b.git@main".to_string(),
            IntermediateFS::new(
                fs2,
                "https://github.com/repo-b.git".to_string(),
                "main".to_string(),
            ),
        );

        let order = OperationOrder::new(vec![
            "https://github.com/repo-a.git@main".to_string(),
            "https://github.com/repo-b.git@main".to_string(),
        ]);

        let (composite, _deferred_ops) = execute(&order, &intermediate_fss).unwrap();

        assert_eq!(composite.len(), 2);
        assert!(composite.exists("file1.txt"));
        assert!(composite.exists("file2.txt"));
    }

    #[test]
    fn test_phase4_execute_merge_with_conflicts() {
        // Test merging filesystems with file conflicts (last-write-wins)
        let mut fs1 = MemoryFS::new();
        fs1.add_file_string("common.txt", "version1").unwrap();
        let mut fs2 = MemoryFS::new();
        fs2.add_file_string("common.txt", "version2").unwrap();

        let mut intermediate_fss = HashMap::new();
        intermediate_fss.insert(
            "https://github.com/repo-a.git@main".to_string(),
            IntermediateFS::new(
                fs1,
                "https://github.com/repo-a.git".to_string(),
                "main".to_string(),
            ),
        );
        intermediate_fss.insert(
            "https://github.com/repo-b.git@main".to_string(),
            IntermediateFS::new(
                fs2,
                "https://github.com/repo-b.git".to_string(),
                "main".to_string(),
            ),
        );

        let order = OperationOrder::new(vec![
            "https://github.com/repo-a.git@main".to_string(),
            "https://github.com/repo-b.git@main".to_string(),
        ]);

        let (composite, _deferred_ops) = execute(&order, &intermediate_fss).unwrap();

        // Last filesystem should win
        assert_eq!(composite.len(), 1);
        let file = composite.get_file("common.txt").unwrap();
        assert_eq!(String::from_utf8(file.content.clone()).unwrap(), "version2");
    }

    #[test]
    fn test_phase4_execute_merge_multiple_filesystems() {
        // Test merging multiple filesystems in correct order
        let mut fs1 = MemoryFS::new();
        fs1.add_file_string("file1.txt", "content1").unwrap();
        let mut fs2 = MemoryFS::new();
        fs2.add_file_string("file2.txt", "content2").unwrap();
        let mut fs3 = MemoryFS::new();
        fs3.add_file_string("file3.txt", "content3").unwrap();

        let mut intermediate_fss = HashMap::new();
        intermediate_fss.insert(
            "https://github.com/repo-a.git@main".to_string(),
            IntermediateFS::new(
                fs1,
                "https://github.com/repo-a.git".to_string(),
                "main".to_string(),
            ),
        );
        intermediate_fss.insert(
            "https://github.com/repo-b.git@main".to_string(),
            IntermediateFS::new(
                fs2,
                "https://github.com/repo-b.git".to_string(),
                "main".to_string(),
            ),
        );
        intermediate_fss.insert(
            "https://github.com/repo-c.git@main".to_string(),
            IntermediateFS::new(
                fs3,
                "https://github.com/repo-c.git".to_string(),
                "main".to_string(),
            ),
        );

        let order = OperationOrder::new(vec![
            "https://github.com/repo-a.git@main".to_string(),
            "https://github.com/repo-b.git@main".to_string(),
            "https://github.com/repo-c.git@main".to_string(),
        ]);

        let (composite, _deferred_ops) = execute(&order, &intermediate_fss).unwrap();

        assert_eq!(composite.len(), 3);
        assert!(composite.exists("file1.txt"));
        assert!(composite.exists("file2.txt"));
        assert!(composite.exists("file3.txt"));
    }

    #[test]
    fn test_phase4_execute_missing_intermediate_fs() {
        // Test error when intermediate filesystem is missing
        let intermediate_fss = HashMap::new();
        let order = OperationOrder::new(vec!["https://github.com/repo-a.git@main".to_string()]);

        let result = execute(&order, &intermediate_fss);
        assert!(result.is_err());
        if let Err(Error::Filesystem { message: msg }) = result {
            assert!(msg.contains("Missing intermediate filesystem"));
        } else {
            panic!("Expected Filesystem error");
        }
    }

    #[test]
    fn test_phase4_execute_template_processing() {
        // Test that templates are processed with collected variables during Phase 4
        let mut fs1 = MemoryFS::new();
        fs1.add_file_string(
            "template.txt",
            "Hello __COMMON_REPO__NAME__ from __COMMON_REPO__REPO__!",
        )
        .unwrap();

        // Mark template.txt as a template
        let template_op = crate::config::TemplateOp {
            patterns: vec!["*.txt".to_string()],
        };
        crate::operators::template::mark(&template_op, &mut fs1).unwrap();

        let mut fs2 = MemoryFS::new();
        fs2.add_file_string("config.txt", "Config file").unwrap();

        // Create template variables for each repo
        let mut vars1 = HashMap::new();
        vars1.insert("NAME".to_string(), "Alice".to_string());
        vars1.insert("REPO".to_string(), "repo1".to_string());

        let mut vars2 = HashMap::new();
        vars2.insert("NAME".to_string(), "Bob".to_string()); // Should override
        vars2.insert("VERSION".to_string(), "1.0".to_string()); // Additional var

        let mut intermediate_fss = HashMap::new();
        intermediate_fss.insert(
            "https://github.com/repo-a.git@main".to_string(),
            IntermediateFS::new_with_vars(
                fs1,
                "https://github.com/repo-a.git".to_string(),
                "main".to_string(),
                vars1,
            ),
        );
        intermediate_fss.insert(
            "https://github.com/repo-b.git@main".to_string(),
            IntermediateFS::new_with_vars(
                fs2,
                "https://github.com/repo-b.git".to_string(),
                "main".to_string(),
                vars2,
            ),
        );

        let order = OperationOrder::new(vec![
            "https://github.com/repo-a.git@main".to_string(),
            "https://github.com/repo-b.git@main".to_string(),
        ]);

        let (composite, _deferred_ops) = execute(&order, &intermediate_fss).unwrap();

        // Template should be processed with merged variables (later repos override)
        assert!(composite.exists("template.txt"));
        let template_file = composite.get_file("template.txt").unwrap();
        let content = String::from_utf8(template_file.content.clone()).unwrap();
        assert_eq!(content, "Hello Bob from repo1!"); // NAME overridden, REPO from first repo
        assert!(!template_file.is_template); // Should be unmarked after processing

        // Non-template file should be unchanged
        assert!(composite.exists("config.txt"));
        let config_file = composite.get_file("config.txt").unwrap();
        let config_content = String::from_utf8(config_file.content.clone()).unwrap();
        assert_eq!(config_content, "Config file");
    }

    #[test]
    fn test_phase4_execute_template_processing_multiple_templates() {
        // Test processing multiple template files from different repositories
        let mut fs1 = MemoryFS::new();
        fs1.add_file_string("greeting.txt", "Hello __COMMON_REPO__USER__!")
            .unwrap();

        let mut fs2 = MemoryFS::new();
        fs2.add_file_string("version.txt", "Version: __COMMON_REPO__VERSION__")
            .unwrap();

        // Mark templates
        let template_op = crate::config::TemplateOp {
            patterns: vec!["*.txt".to_string()],
        };
        crate::operators::template::mark(&template_op, &mut fs1).unwrap();
        crate::operators::template::mark(&template_op, &mut fs2).unwrap();

        // Template variables
        let mut vars1 = HashMap::new();
        vars1.insert("USER".to_string(), "Alice".to_string());

        let mut vars2 = HashMap::new();
        vars2.insert("VERSION".to_string(), "2.1.0".to_string());

        let mut intermediate_fss = HashMap::new();
        intermediate_fss.insert(
            "https://github.com/repo-a.git@main".to_string(),
            IntermediateFS::new_with_vars(
                fs1,
                "https://github.com/repo-a.git".to_string(),
                "main".to_string(),
                vars1,
            ),
        );
        intermediate_fss.insert(
            "https://github.com/repo-b.git@main".to_string(),
            IntermediateFS::new_with_vars(
                fs2,
                "https://github.com/repo-b.git".to_string(),
                "main".to_string(),
                vars2,
            ),
        );

        let order = OperationOrder::new(vec![
            "https://github.com/repo-a.git@main".to_string(),
            "https://github.com/repo-b.git@main".to_string(),
        ]);

        let (composite, _deferred_ops) = execute(&order, &intermediate_fss).unwrap();

        // Both templates should be processed
        let greeting_file = composite.get_file("greeting.txt").unwrap();
        let greeting_content = String::from_utf8(greeting_file.content.clone()).unwrap();
        assert_eq!(greeting_content, "Hello Alice!");

        let version_file = composite.get_file("version.txt").unwrap();
        let version_content = String::from_utf8(version_file.content.clone()).unwrap();
        assert_eq!(version_content, "Version: 2.1.0");

        // Both should be unmarked as templates
        assert!(!greeting_file.is_template);
        assert!(!version_file.is_template);
    }

    #[test]
    fn test_phase4_execute_with_json_merge_operations() {
        // Test that JSON merge operations are executed during Phase 4
        use crate::config::{JsonMergeOp, Operation};

        // Create a filesystem with source and destination JSON files
        let mut fs1 = MemoryFS::new();
        fs1.add_file_string("fragment.json", r#"{"newKey": "newValue"}"#)
            .unwrap();
        fs1.add_file_string("package.json", r#"{"name": "test-package"}"#)
            .unwrap();

        // Create a JSON merge operation
        let json_merge_op = JsonMergeOp {
            source: Some("fragment.json".to_string()),
            dest: Some("package.json".to_string()),
            ..Default::default()
        };

        let merge_operations = vec![Operation::Json {
            json: json_merge_op,
        }];

        let mut intermediate_fss = HashMap::new();
        intermediate_fss.insert(
            "https://github.com/repo-a.git@main".to_string(),
            IntermediateFS::new_with_vars_and_merges(
                fs1,
                "https://github.com/repo-a.git".to_string(),
                "main".to_string(),
                HashMap::new(),
                merge_operations,
            ),
        );

        let order = OperationOrder::new(vec!["https://github.com/repo-a.git@main".to_string()]);

        let (composite, deferred_ops) = execute(&order, &intermediate_fss).unwrap();

        // Merge ops should be collected, not executed
        assert_eq!(deferred_ops.len(), 1);
        assert!(matches!(deferred_ops[0], Operation::Json { .. }));

        // package.json should still have original content (not merged)
        assert!(composite.exists("package.json"));
        let package_file = composite.get_file("package.json").unwrap();
        let content = String::from_utf8(package_file.content.clone()).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(json["name"], "test-package");
        assert!(json.get("newKey").is_none());
    }

    #[test]
    fn test_phase4_execute_with_ini_merge_operations() {
        // Test that INI merge operations are executed during Phase 4
        use crate::config::{IniMergeOp, Operation};

        // Create a filesystem with source and destination INI files
        let mut fs1 = MemoryFS::new();
        fs1.add_file_string(
            "fragment.ini",
            r#"
[database]
pool_size = 10
timeout = 30
"#,
        )
        .unwrap();
        fs1.add_file_string(
            "config.ini",
            r#"
[database]
host = localhost
port = 5432

[server]
port = 8080
"#,
        )
        .unwrap();

        // Create an INI merge operation
        let ini_merge_op = IniMergeOp {
            source: Some("fragment.ini".to_string()),
            dest: Some("config.ini".to_string()),
            section: Some("database".to_string()),
            ..Default::default()
        };

        let merge_operations = vec![Operation::Ini { ini: ini_merge_op }];

        let mut intermediate_fss = HashMap::new();
        intermediate_fss.insert(
            "https://github.com/repo-a.git@main".to_string(),
            IntermediateFS::new_with_vars_and_merges(
                fs1,
                "https://github.com/repo-a.git".to_string(),
                "main".to_string(),
                HashMap::new(),
                merge_operations,
            ),
        );

        let order = OperationOrder::new(vec!["https://github.com/repo-a.git@main".to_string()]);

        let (composite, deferred_ops) = execute(&order, &intermediate_fss).unwrap();

        // Merge ops should be collected, not executed
        assert_eq!(deferred_ops.len(), 1);
        assert!(matches!(deferred_ops[0], Operation::Ini { .. }));

        // config.ini should still have original content (not merged with fragment)
        assert!(composite.exists("config.ini"));
        let config_file = composite.get_file("config.ini").unwrap();
        let content = String::from_utf8(config_file.content.clone()).unwrap();
        assert!(content.contains("[database]"));
        assert!(content.contains("host = localhost"));
        // Fragment values should NOT be merged yet
        assert!(!content.contains("pool_size"));
        assert!(!content.contains("timeout"));
    }

    // ========================================================================
    // execute_merge_operation Tests
    // ========================================================================

    mod execute_merge_operation_tests {
        use super::*;
        use crate::config::{
            ExcludeOp, IfExists, IncludeOp, InsertPosition, MarkdownMergeOp, Operation,
            TomlMergeOp, YamlMergeOp,
        };
        use crate::phases::composite::execute_merge_operation;

        #[test]
        fn test_execute_merge_operation_yaml() {
            // Test executing a YAML merge operation
            let mut fs = MemoryFS::new();
            fs.add_file_string("fragment.yaml", "new_key: new_value")
                .unwrap();
            fs.add_file_string("config.yaml", "existing_key: existing_value")
                .unwrap();

            let operation = Operation::Yaml {
                yaml: YamlMergeOp {
                    source: Some("fragment.yaml".to_string()),
                    dest: Some("config.yaml".to_string()),
                    ..Default::default()
                },
            };

            let result = execute_merge_operation(&mut fs, &operation);
            assert!(result.is_ok());

            // Verify the merge happened
            let content = fs.get_file("config.yaml").unwrap();
            let content_str = String::from_utf8(content.content.clone()).unwrap();
            assert!(content_str.contains("new_key"));
            assert!(content_str.contains("existing_key"));
        }

        #[test]
        fn test_execute_merge_operation_toml() {
            // Test executing a TOML merge operation
            let mut fs = MemoryFS::new();
            fs.add_file_string("fragment.toml", "value = 42").unwrap();
            fs.add_file_string("config.toml", "[section]\noriginal = true")
                .unwrap();

            let operation = Operation::Toml {
                toml: TomlMergeOp {
                    source: Some("fragment.toml".to_string()),
                    dest: Some("config.toml".to_string()),
                    path: Some("section".to_string()),
                    ..Default::default()
                },
            };

            let result = execute_merge_operation(&mut fs, &operation);
            assert!(result.is_ok());

            // Verify the merge happened
            let content = fs.get_file("config.toml").unwrap();
            let content_str = String::from_utf8(content.content.clone()).unwrap();
            assert!(content_str.contains("section"));
            assert!(content_str.contains("value"));
        }

        #[test]
        fn test_execute_merge_operation_markdown() {
            // Test executing a Markdown merge operation
            let mut fs = MemoryFS::new();
            fs.add_file_string("fragment.md", "New content to insert")
                .unwrap();
            fs.add_file_string(
                "README.md",
                "# Title\n\n## Features\n\nExisting content\n\n## Other",
            )
            .unwrap();

            let operation = Operation::Markdown {
                markdown: MarkdownMergeOp {
                    source: Some("fragment.md".to_string()),
                    dest: Some("README.md".to_string()),
                    section: "Features".to_string(),
                    append: true,
                    level: 2,
                    position: InsertPosition::End,
                    ..Default::default()
                },
            };

            let result = execute_merge_operation(&mut fs, &operation);
            assert!(result.is_ok());

            // Verify the merge happened
            let content = fs.get_file("README.md").unwrap();
            let content_str = String::from_utf8(content.content.clone()).unwrap();
            assert!(content_str.contains("Features"));
            assert!(content_str.contains("New content"));
        }

        #[test]
        fn test_execute_merge_operation_non_merge_operation_include() {
            // Test that non-merge operations return an error
            let mut fs = MemoryFS::new();
            fs.add_file_string("test.txt", "content").unwrap();

            let operation = Operation::Include {
                include: IncludeOp {
                    patterns: vec!["**/*".to_string()],
                    if_exists: IfExists::Overwrite,
                },
                if_exists: IfExists::Overwrite,
            };

            let result = execute_merge_operation(&mut fs, &operation);
            assert!(result.is_err());

            // Verify the error message
            if let Err(Error::Filesystem { message }) = result {
                assert!(message.contains("Unexpected non-merge operation"));
            } else {
                panic!("Expected Filesystem error");
            }
        }

        #[test]
        fn test_execute_merge_operation_non_merge_operation_exclude() {
            // Test that Exclude operations return an error
            let mut fs = MemoryFS::new();
            fs.add_file_string("test.txt", "content").unwrap();

            let operation = Operation::Exclude {
                exclude: ExcludeOp {
                    patterns: vec!["*.tmp".to_string()],
                },
            };

            let result = execute_merge_operation(&mut fs, &operation);
            assert!(result.is_err());

            if let Err(Error::Filesystem { message }) = result {
                assert!(message.contains("Unexpected non-merge operation"));
            } else {
                panic!("Expected Filesystem error");
            }
        }

        #[test]
        fn test_execute_merge_operation_missing_source_file() {
            // Test error handling when source file doesn't exist
            let mut fs = MemoryFS::new();
            fs.add_file_string("config.yaml", "existing: value")
                .unwrap();
            // Note: fragment.yaml does NOT exist

            let operation = Operation::Yaml {
                yaml: YamlMergeOp {
                    source: Some("nonexistent.yaml".to_string()),
                    dest: Some("config.yaml".to_string()),
                    ..Default::default()
                },
            };

            let result = execute_merge_operation(&mut fs, &operation);
            assert!(result.is_err());
        }

        #[test]
        fn test_execute_merge_operation_creates_dest_if_missing() {
            // Test that YAML merge creates destination file if it doesn't exist
            let mut fs = MemoryFS::new();
            fs.add_file_string("fragment.yaml", "new: value").unwrap();
            // Note: nonexistent.yaml does NOT exist initially

            let operation = Operation::Yaml {
                yaml: YamlMergeOp {
                    source: Some("fragment.yaml".to_string()),
                    dest: Some("nonexistent.yaml".to_string()),
                    ..Default::default()
                },
            };

            let result = execute_merge_operation(&mut fs, &operation);
            // YAML merge creates the destination file if it doesn't exist
            assert!(result.is_ok());
            assert!(fs.exists("nonexistent.yaml"));

            // Verify the content was merged
            let content = fs.get_file("nonexistent.yaml").unwrap();
            let content_str = String::from_utf8(content.content.clone()).unwrap();
            assert!(content_str.contains("new"));
        }
    }

    // ========================================================================
    // merge_filesystem Tests
    // ========================================================================

    mod merge_filesystem_tests {
        use super::*;
        use crate::phases::composite::merge_filesystem;

        #[test]
        fn test_merge_filesystem_empty_source() {
            let mut target = MemoryFS::new();
            target.add_file_string("existing.txt", "content").unwrap();

            let source = MemoryFS::new();

            let result = merge_filesystem(&mut target, &source);
            assert!(result.is_ok());
            assert_eq!(target.len(), 1);
            assert!(target.exists("existing.txt"));
        }

        #[test]
        fn test_merge_filesystem_empty_target() {
            let mut target = MemoryFS::new();

            let mut source = MemoryFS::new();
            source.add_file_string("new.txt", "new content").unwrap();

            let result = merge_filesystem(&mut target, &source);
            assert!(result.is_ok());
            assert_eq!(target.len(), 1);
            assert!(target.exists("new.txt"));
        }

        #[test]
        fn test_merge_filesystem_no_conflicts() {
            let mut target = MemoryFS::new();
            target.add_file_string("file1.txt", "content1").unwrap();

            let mut source = MemoryFS::new();
            source.add_file_string("file2.txt", "content2").unwrap();

            let result = merge_filesystem(&mut target, &source);
            assert!(result.is_ok());
            assert_eq!(target.len(), 2);
            assert!(target.exists("file1.txt"));
            assert!(target.exists("file2.txt"));
        }

        #[test]
        fn test_merge_filesystem_with_conflicts_source_wins() {
            let mut target = MemoryFS::new();
            target
                .add_file_string("common.txt", "target version")
                .unwrap();

            let mut source = MemoryFS::new();
            source
                .add_file_string("common.txt", "source version")
                .unwrap();

            let result = merge_filesystem(&mut target, &source);
            assert!(result.is_ok());
            assert_eq!(target.len(), 1);

            // Source should overwrite target (last-write-wins)
            let file = target.get_file("common.txt").unwrap();
            assert_eq!(
                String::from_utf8(file.content.clone()).unwrap(),
                "source version"
            );
        }

        #[test]
        fn test_merge_filesystem_nested_directories() {
            let mut target = MemoryFS::new();
            target
                .add_file_string("dir1/file.txt", "target content")
                .unwrap();

            let mut source = MemoryFS::new();
            source
                .add_file_string("dir2/file.txt", "source content")
                .unwrap();

            let result = merge_filesystem(&mut target, &source);
            assert!(result.is_ok());
            assert_eq!(target.len(), 2);
            assert!(target.exists("dir1/file.txt"));
            assert!(target.exists("dir2/file.txt"));
        }

        #[test]
        fn test_merge_filesystem_multiple_files() {
            let mut target = MemoryFS::new();
            target.add_file_string("a.txt", "a").unwrap();
            target.add_file_string("b.txt", "b").unwrap();

            let mut source = MemoryFS::new();
            source.add_file_string("c.txt", "c").unwrap();
            source.add_file_string("d.txt", "d").unwrap();
            source.add_file_string("e.txt", "e").unwrap();

            let result = merge_filesystem(&mut target, &source);
            assert!(result.is_ok());
            assert_eq!(target.len(), 5);
        }
    }

    #[test]
    fn test_phase4_collects_deferred_merge_ops_without_executing() {
        use crate::config::{JsonMergeOp, Operation};

        let mut fs1 = MemoryFS::new();
        fs1.add_file_string("fragment.json", r#"{"newKey": "newValue"}"#)
            .unwrap();
        fs1.add_file_string("package.json", r#"{"name": "test-package"}"#)
            .unwrap();

        let json_merge_op = JsonMergeOp {
            source: Some("fragment.json".to_string()),
            dest: Some("package.json".to_string()),
            ..Default::default()
        };
        let merge_operations = vec![Operation::Json {
            json: json_merge_op,
        }];

        let mut intermediate_fss = HashMap::new();
        intermediate_fss.insert(
            "https://github.com/repo-a.git@main".to_string(),
            IntermediateFS::new_with_vars_and_merges(
                fs1,
                "https://github.com/repo-a.git".to_string(),
                "main".to_string(),
                HashMap::new(),
                merge_operations,
            ),
        );

        let order = OperationOrder::new(vec!["https://github.com/repo-a.git@main".to_string()]);

        let (composite, deferred_ops) = execute(&order, &intermediate_fss).unwrap();

        // Deferred ops should be collected, not executed
        assert_eq!(deferred_ops.len(), 1);
        assert!(matches!(deferred_ops[0], Operation::Json { .. }));

        // package.json should NOT have been merged (still original content)
        let package_file = composite.get_file("package.json").unwrap();
        let content = String::from_utf8(package_file.content.clone()).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(json["name"], "test-package");
        assert!(json.get("newKey").is_none()); // NOT merged
    }

    #[test]
    fn test_phase4_source_template_vars_overridden_by_consumer() {
        // Simulates: upstream repo declares template + template-vars defaults,
        // consumer overrides some vars via with: clause
        let mut fs1 = MemoryFS::new();
        fs1.add_file_string(
            "workflow.yaml",
            "app_id: __COMMON_REPO__GH_APP_ID_VAR__\napp_key: __COMMON_REPO__GH_APP_KEY_SECRET__\nowner: __COMMON_REPO__GH_APP_OWNER__",
        )
        .unwrap();

        // Mark as template (upstream repo declared template:)
        let template_op = crate::config::TemplateOp {
            patterns: vec!["workflow.yaml".to_string()],
        };
        crate::operators::template::mark(&template_op, &mut fs1).unwrap();

        // Upstream repo's default template-vars
        let mut source_vars = HashMap::new();
        source_vars.insert(
            "GH_APP_ID_VAR".to_string(),
            "CHRISTMAS_ISLAND_APP_ID".to_string(),
        );
        source_vars.insert(
            "GH_APP_KEY_SECRET".to_string(),
            "CHRISTMAS_ISLAND_PRIVATE_KEY".to_string(),
        );
        source_vars.insert("GH_APP_OWNER".to_string(), "christmas-island".to_string());

        // Consumer's override vars (only overrides owner)
        let mut consumer_vars = HashMap::new();
        consumer_vars.insert("GH_APP_OWNER".to_string(), "my-org".to_string());

        let mut intermediate_fss = HashMap::new();
        // Upstream repo provides the filesystem + default vars
        intermediate_fss.insert(
            "https://github.com/upstream-repo.git@main".to_string(),
            IntermediateFS::new_with_vars(
                fs1,
                "https://github.com/upstream-repo.git".to_string(),
                "main".to_string(),
                source_vars,
            ),
        );
        // Consumer provides override vars (empty filesystem, just vars)
        intermediate_fss.insert(
            "local@local".to_string(),
            IntermediateFS::new_with_vars(
                MemoryFS::new(),
                "local".to_string(),
                "local".to_string(),
                consumer_vars,
            ),
        );

        // Upstream first, then consumer (consumer overrides)
        let order = OperationOrder::new(vec![
            "https://github.com/upstream-repo.git@main".to_string(),
            "local@local".to_string(),
        ]);

        let (composite, _deferred_ops) = execute(&order, &intermediate_fss).unwrap();

        let file = composite.get_file("workflow.yaml").unwrap();
        let content = String::from_utf8(file.content.clone()).unwrap();

        // Upstream defaults preserved for non-overridden vars
        assert!(content.contains("CHRISTMAS_ISLAND_APP_ID"));
        assert!(content.contains("CHRISTMAS_ISLAND_PRIVATE_KEY"));
        // Consumer override applied
        assert!(content.contains("my-org"));
        assert!(!content.contains("christmas-island"));
    }

    // ===================================================================
    // Auto-merge composition tests
    // ===================================================================

    mod auto_merge_composition_tests {
        use super::*;
        use crate::config::{ArrayMergeMode, Operation, YamlMergeOp};

        #[test]
        fn test_auto_merge_combines_yaml_from_two_repos() {
            // Simulates: pre-commit provides builtin hooks, conventional-commits
            // provides the conventional hook. Both declare auto-merge for
            // .pre-commit-config.yaml. Consumer should get both.
            let pre_commit_yaml = r#"repos:
  - repo: https://github.com/pre-commit/pre-commit-hooks
    rev: v4.5.0
    hooks:
      - id: trailing-whitespace
      - id: check-json
"#;
            let conventional_yaml = r#"repos:
  - repo: https://github.com/compilerla/conventional-pre-commit
    rev: v3.1.0
    hooks:
      - id: conventional-pre-commit
"#;

            let mut fs_pre_commit = MemoryFS::new();
            fs_pre_commit
                .add_file_string(".pre-commit-config.yaml", pre_commit_yaml)
                .unwrap();

            let mut fs_conventional = MemoryFS::new();
            fs_conventional
                .add_file_string(".pre-commit-config.yaml", conventional_yaml)
                .unwrap();

            // pre-commit repo's intermediate FS with auto-merge op
            let mut ifs_pre_commit = IntermediateFS::new(
                fs_pre_commit,
                "https://github.com/common-repo/pre-commit.git".to_string(),
                "v1.0.0".to_string(),
            );
            ifs_pre_commit.merge_operations.push(Operation::Yaml {
                yaml: YamlMergeOp::new()
                    .auto_merge(".pre-commit-config.yaml")
                    .array_mode(ArrayMergeMode::Append),
            });

            // conventional-commits repo's intermediate FS with auto-merge op
            let mut ifs_conventional = IntermediateFS::new(
                fs_conventional,
                "https://github.com/common-repo/conventional-commits.git".to_string(),
                "v1.0.0".to_string(),
            );
            ifs_conventional.merge_operations.push(Operation::Yaml {
                yaml: YamlMergeOp::new()
                    .auto_merge(".pre-commit-config.yaml")
                    .array_mode(ArrayMergeMode::Append),
            });

            let mut intermediate_fss = HashMap::new();
            let key_pre = "https://github.com/common-repo/pre-commit.git@v1.0.0".to_string();
            let key_conv =
                "https://github.com/common-repo/conventional-commits.git@v1.0.0".to_string();
            intermediate_fss.insert(key_pre.clone(), ifs_pre_commit);
            intermediate_fss.insert(key_conv.clone(), ifs_conventional);

            // pre-commit first (deepest in chain), then conventional-commits
            let order = OperationOrder::new(vec![key_pre, key_conv]);

            let (composite, deferred_ops) = execute(&order, &intermediate_fss).unwrap();

            // The composite should have .pre-commit-config.yaml with BOTH repos' hooks
            assert!(composite.exists(".pre-commit-config.yaml"));
            let content = String::from_utf8(
                composite
                    .get_file(".pre-commit-config.yaml")
                    .unwrap()
                    .content
                    .clone(),
            )
            .unwrap();

            assert!(
                content.contains("pre-commit-hooks"),
                "Should contain pre-commit-hooks repo: {}",
                content
            );
            assert!(
                content.contains("conventional-pre-commit"),
                "Should contain conventional-pre-commit repo: {}",
                content
            );

            // Deferred ops should still be collected for Phase 5
            assert_eq!(deferred_ops.len(), 2);

            // No temp files should remain
            assert!(!composite.exists(".__common_repo_auto_merge_temp__.pre-commit-config.yaml"));
        }

        #[test]
        fn test_no_auto_merge_still_uses_last_write_wins() {
            // When there's no auto-merge declaration, last-write-wins as before
            let mut fs1 = MemoryFS::new();
            fs1.add_file_string("shared.txt", "from-repo-a").unwrap();
            let mut fs2 = MemoryFS::new();
            fs2.add_file_string("shared.txt", "from-repo-b").unwrap();

            let ifs1 = IntermediateFS::new(
                fs1,
                "https://github.com/repo-a.git".to_string(),
                "main".to_string(),
            );
            let ifs2 = IntermediateFS::new(
                fs2,
                "https://github.com/repo-b.git".to_string(),
                "main".to_string(),
            );

            let mut intermediate_fss = HashMap::new();
            let key_a = "https://github.com/repo-a.git@main".to_string();
            let key_b = "https://github.com/repo-b.git@main".to_string();
            intermediate_fss.insert(key_a.clone(), ifs1);
            intermediate_fss.insert(key_b.clone(), ifs2);

            let order = OperationOrder::new(vec![key_a, key_b]);
            let (composite, _) = execute(&order, &intermediate_fss).unwrap();

            let content =
                String::from_utf8(composite.get_file("shared.txt").unwrap().content.clone())
                    .unwrap();
            assert_eq!(content, "from-repo-b");
        }

        #[test]
        fn test_auto_merge_three_repos_accumulate() {
            // Three repos in chain all provide the same file with auto-merge
            let yaml_a = "repos:\n  - repo: repo-a\n    hooks:\n      - id: hook-a\n";
            let yaml_b = "repos:\n  - repo: repo-b\n    hooks:\n      - id: hook-b\n";
            let yaml_c = "repos:\n  - repo: repo-c\n    hooks:\n      - id: hook-c\n";

            let mut fs_a = MemoryFS::new();
            fs_a.add_file_string("config.yaml", yaml_a).unwrap();
            let mut fs_b = MemoryFS::new();
            fs_b.add_file_string("config.yaml", yaml_b).unwrap();
            let mut fs_c = MemoryFS::new();
            fs_c.add_file_string("config.yaml", yaml_c).unwrap();

            let make_ifs = |fs: MemoryFS, url: &str| {
                let mut ifs = IntermediateFS::new(fs, url.to_string(), "v1".to_string());
                ifs.merge_operations.push(Operation::Yaml {
                    yaml: YamlMergeOp::new()
                        .auto_merge("config.yaml")
                        .array_mode(ArrayMergeMode::Append),
                });
                ifs
            };

            let mut intermediate_fss = HashMap::new();
            let key_a = "a@v1".to_string();
            let key_b = "b@v1".to_string();
            let key_c = "c@v1".to_string();
            intermediate_fss.insert(key_a.clone(), make_ifs(fs_a, "a"));
            intermediate_fss.insert(key_b.clone(), make_ifs(fs_b, "b"));
            intermediate_fss.insert(key_c.clone(), make_ifs(fs_c, "c"));

            let order = OperationOrder::new(vec![key_a, key_b, key_c]);
            let (composite, _) = execute(&order, &intermediate_fss).unwrap();

            let content =
                String::from_utf8(composite.get_file("config.yaml").unwrap().content.clone())
                    .unwrap();

            assert!(content.contains("repo-a"), "Missing repo-a: {}", content);
            assert!(content.contains("repo-b"), "Missing repo-b: {}", content);
            assert!(content.contains("repo-c"), "Missing repo-c: {}", content);
        }

        #[test]
        fn test_first_repo_no_conflict_just_adds() {
            // First repo in order has auto-merge but no conflict (first occurrence)
            // Should just add the file normally
            let yaml = "repos:\n  - repo: first\n";

            let mut fs = MemoryFS::new();
            fs.add_file_string("config.yaml", yaml).unwrap();

            let mut ifs = IntermediateFS::new(
                fs,
                "https://github.com/first.git".to_string(),
                "v1".to_string(),
            );
            ifs.merge_operations.push(Operation::Yaml {
                yaml: YamlMergeOp::new()
                    .auto_merge("config.yaml")
                    .array_mode(ArrayMergeMode::Append),
            });

            let mut intermediate_fss = HashMap::new();
            let key = "https://github.com/first.git@v1".to_string();
            intermediate_fss.insert(key.clone(), ifs);

            let order = OperationOrder::new(vec![key]);
            let (composite, _) = execute(&order, &intermediate_fss).unwrap();

            let content =
                String::from_utf8(composite.get_file("config.yaml").unwrap().content.clone())
                    .unwrap();
            assert!(content.contains("first"));
        }

        #[test]
        fn test_xml_auto_merge_upgrades_array_mode_from_replace() {
            use crate::config::{ArrayMergeMode, Operation, XmlMergeOp};

            // Two repos both provide config.xml with default (Replace) array_mode
            // and repeated <plugin> elements (array-like).
            // The auto-merge upgrade should change Replace -> AppendUnique so both
            // repos' array entries are preserved, not overwritten.
            let xml_a = "\
<?xml version=\"1.0\"?>\
<config>\
<plugin>lint</plugin>\
<plugin>fmt</plugin>\
</config>";
            let xml_b = "\
<?xml version=\"1.0\"?>\
<config>\
<plugin>test</plugin>\
<plugin>fmt</plugin>\
</config>";

            let mut fs_a = MemoryFS::new();
            fs_a.add_file_string("config.xml", xml_a).unwrap();
            let mut ifs_a = IntermediateFS::new(
                fs_a,
                "https://github.com/repo-a.git".to_string(),
                "main".to_string(),
            );
            ifs_a.merge_operations.push(Operation::Xml {
                xml: XmlMergeOp::new()
                    .auto_merge("config.xml")
                    .array_mode(ArrayMergeMode::Replace),
            });

            let mut fs_b = MemoryFS::new();
            fs_b.add_file_string("config.xml", xml_b).unwrap();
            let mut ifs_b = IntermediateFS::new(
                fs_b,
                "https://github.com/repo-b.git".to_string(),
                "main".to_string(),
            );
            ifs_b.merge_operations.push(Operation::Xml {
                xml: XmlMergeOp::new()
                    .auto_merge("config.xml")
                    .array_mode(ArrayMergeMode::Replace),
            });

            let mut intermediate_fss = HashMap::new();
            let key_a = "https://github.com/repo-a.git@main".to_string();
            let key_b = "https://github.com/repo-b.git@main".to_string();
            intermediate_fss.insert(key_a.clone(), ifs_a);
            intermediate_fss.insert(key_b.clone(), ifs_b);

            let order = OperationOrder::new(vec![key_a, key_b]);
            let (composite, _) = execute(&order, &intermediate_fss).unwrap();

            let content =
                String::from_utf8(composite.get_file("config.xml").unwrap().content.clone())
                    .unwrap();
            // With AppendUnique upgrade, all unique plugins from both repos should
            // be present. "fmt" appears in both but should only appear once.
            assert!(
                content.contains("<plugin>lint</plugin>"),
                "repo-a 'lint' preserved"
            );
            assert!(
                content.contains("<plugin>test</plugin>"),
                "repo-b 'test' preserved"
            );
            assert!(
                content.contains("<plugin>fmt</plugin>"),
                "shared 'fmt' preserved"
            );
        }
    }

    mod integrate_sub_composite_tests {
        use super::*;
        use crate::phases::composite::integrate_sub_composite;

        #[test]
        fn test_no_conflicts_merges_all_files() {
            let mut parent = MemoryFS::new();
            parent
                .add_file_string("existing.txt", "parent content")
                .unwrap();

            let mut sub_fs = MemoryFS::new();
            sub_fs
                .add_file_string("new_file.txt", "sub content")
                .unwrap();
            let sub_composite = IntermediateFS::new(
                sub_fs,
                "https://github.com/sub.git".to_string(),
                "main".to_string(),
            );

            let residual = integrate_sub_composite(&mut parent, &sub_composite).unwrap();

            assert!(parent.exists("existing.txt"));
            assert!(parent.exists("new_file.txt"));
            assert_eq!(
                String::from_utf8(parent.get_file("new_file.txt").unwrap().content.clone())
                    .unwrap(),
                "sub content"
            );
            assert!(residual.is_empty());
        }

        #[test]
        fn test_conflict_without_auto_merge_uses_last_write_wins() {
            let mut parent = MemoryFS::new();
            parent
                .add_file_string("shared.txt", "parent version")
                .unwrap();

            let mut sub_fs = MemoryFS::new();
            sub_fs.add_file_string("shared.txt", "sub version").unwrap();
            let sub_composite = IntermediateFS::new(
                sub_fs,
                "https://github.com/sub.git".to_string(),
                "main".to_string(),
            );

            let residual = integrate_sub_composite(&mut parent, &sub_composite).unwrap();

            // Sub-composite wins (last-write-wins)
            assert_eq!(
                String::from_utf8(parent.get_file("shared.txt").unwrap().content.clone()).unwrap(),
                "sub version"
            );
            assert!(residual.is_empty());
        }

        #[test]
        fn test_auto_merge_conflict_triggers_format_aware_merge() {
            use crate::config::{ArrayMergeMode, Operation, YamlMergeOp};

            // Parent already has a .pre-commit-config.yaml from a prior repo
            let parent_yaml =
                "repos:\n  - repo: hooks-a\n    hooks:\n      - id: trailing-whitespace\n";
            let mut parent = MemoryFS::new();
            parent
                .add_file_string(".pre-commit-config.yaml", parent_yaml)
                .unwrap();

            // Sub-composite brings its own version + auto-merge declaration
            let sub_yaml = "repos:\n  - repo: hooks-b\n    hooks:\n      - id: conventional\n";
            let mut sub_fs = MemoryFS::new();
            sub_fs
                .add_file_string(".pre-commit-config.yaml", sub_yaml)
                .unwrap();

            let mut sub_ifs = IntermediateFS::new(
                sub_fs,
                "https://github.com/sub.git".to_string(),
                "main".to_string(),
            );
            sub_ifs.merge_operations.push(Operation::Yaml {
                yaml: YamlMergeOp::new()
                    .auto_merge(".pre-commit-config.yaml")
                    .array_mode(ArrayMergeMode::Append),
            });

            let residual = integrate_sub_composite(&mut parent, &sub_ifs).unwrap();

            // Both hooks should be present (format-aware merge, not overwrite)
            let content = String::from_utf8(
                parent
                    .get_file(".pre-commit-config.yaml")
                    .unwrap()
                    .content
                    .clone(),
            )
            .unwrap();
            assert!(content.contains("hooks-a"), "parent hooks-a preserved");
            assert!(content.contains("hooks-b"), "sub hooks-b merged in");

            // The auto-merge op was non-deferred, so nothing residual
            assert!(residual.is_empty());
        }

        #[test]
        fn test_deferred_merge_executes_when_dest_exists_in_parent() {
            use crate::config::{ArrayMergeMode, Operation, YamlMergeOp};

            // Parent already has the dest file (e.g., pulled in by a prior include)
            let dest_yaml = "repos:\n  - repo: local-hooks\n    hooks:\n      - id: mycheck\n";
            let mut parent = MemoryFS::new();
            parent
                .add_file_string(".pre-commit-config.yaml", dest_yaml)
                .unwrap();

            // Sub-composite has a source file and a deferred merge op targeting the dest
            let source_yaml =
                "repos:\n  - repo: upstream-hooks\n    hooks:\n      - id: upstream-check\n";
            let mut sub_fs = MemoryFS::new();
            sub_fs
                .add_file_string(".pre-commit-config.yaml.common-repo-merge", source_yaml)
                .unwrap();

            let mut sub_ifs = IntermediateFS::new(
                sub_fs,
                "https://github.com/sub.git".to_string(),
                "main".to_string(),
            );
            sub_ifs.merge_operations.push(Operation::Yaml {
                yaml: YamlMergeOp::new()
                    .source(".pre-commit-config.yaml.common-repo-merge")
                    .dest(".pre-commit-config.yaml")
                    .array_mode(ArrayMergeMode::Append)
                    .defer(true),
            });

            let residual = integrate_sub_composite(&mut parent, &sub_ifs).unwrap();

            // Deferred merge should have executed (dest existed in parent)
            let content = String::from_utf8(
                parent
                    .get_file(".pre-commit-config.yaml")
                    .unwrap()
                    .content
                    .clone(),
            )
            .unwrap();
            assert!(content.contains("local-hooks"), "local content preserved");
            assert!(
                content.contains("upstream-hooks"),
                "upstream content merged in"
            );
            assert!(residual.is_empty(), "no residual ops");
        }

        #[test]
        fn test_deferred_merge_returned_when_dest_missing() {
            use crate::config::{Operation, YamlMergeOp};

            let mut parent = MemoryFS::new();
            parent.add_file_string("other.txt", "something").unwrap();

            // Sub-composite has a source file and deferred merge targeting a
            // file that does NOT exist in the parent
            let mut sub_fs = MemoryFS::new();
            sub_fs
                .add_file_string("merge-source.yaml", "key: value\n")
                .unwrap();

            let mut sub_ifs = IntermediateFS::new(
                sub_fs,
                "https://github.com/sub.git".to_string(),
                "main".to_string(),
            );
            sub_ifs.merge_operations.push(Operation::Yaml {
                yaml: YamlMergeOp::new()
                    .source("merge-source.yaml")
                    .dest("not-in-parent.yaml")
                    .defer(true),
            });

            let residual = integrate_sub_composite(&mut parent, &sub_ifs).unwrap();

            // Dest doesn't exist in parent, so op is returned as residual
            assert_eq!(residual.len(), 1);
            // The source file was still merged into the parent FS
            assert!(parent.exists("merge-source.yaml"));
        }

        #[test]
        fn test_mixed_deferred_ops_some_execute_some_residual() {
            use crate::config::{Operation, YamlMergeOp};

            let mut parent = MemoryFS::new();
            // Only dest-a.yaml exists in parent
            parent
                .add_file_string("dest-a.yaml", "key_a: original\n")
                .unwrap();

            let mut sub_fs = MemoryFS::new();
            sub_fs
                .add_file_string("source-a.yaml", "key_a: merged\n")
                .unwrap();
            sub_fs
                .add_file_string("source-b.yaml", "key_b: pending\n")
                .unwrap();

            let mut sub_ifs = IntermediateFS::new(
                sub_fs,
                "https://github.com/sub.git".to_string(),
                "main".to_string(),
            );
            // Deferred op whose dest exists → should execute
            sub_ifs.merge_operations.push(Operation::Yaml {
                yaml: YamlMergeOp::new()
                    .source("source-a.yaml")
                    .dest("dest-a.yaml")
                    .defer(true),
            });
            // Deferred op whose dest is missing → should be residual
            sub_ifs.merge_operations.push(Operation::Yaml {
                yaml: YamlMergeOp::new()
                    .source("source-b.yaml")
                    .dest("dest-b.yaml")
                    .defer(true),
            });

            let residual = integrate_sub_composite(&mut parent, &sub_ifs).unwrap();

            // dest-a.yaml was merged (source-a merged into it)
            let content_a =
                String::from_utf8(parent.get_file("dest-a.yaml").unwrap().content.clone()).unwrap();
            assert!(content_a.contains("merged"), "source-a merged into dest-a");

            // dest-b.yaml still doesn't exist; its op is residual
            assert!(!parent.exists("dest-b.yaml"));
            assert_eq!(residual.len(), 1);
        }

        /// When two repos are integrated sequentially and both provide the same
        /// file with auto-merge declarations, the second integration must
        /// format-aware merge even if its auto-merge op has `defer: true`.
        ///
        /// Reproduces a bug where `is_explicitly_deferred` excluded `defer: true`
        /// ops from auto_merge_targets, causing the second repo to overwrite the
        /// first via last-write-wins instead of merging.
        #[test]
        fn test_sequential_integration_auto_merge_with_defer_true() {
            use crate::config::{ArrayMergeMode, Operation, YamlMergeOp};
            use crate::phases::composite::integrate_sub_composite_with_targets;

            let mut parent = MemoryFS::new();
            let mut accumulated = HashMap::new();

            // --- First repo: conventional-commits (auto-merge, no explicit defer) ---
            let yaml_a =
                "repos:\n  - repo: conventional\n    hooks:\n      - id: conventional-commit\n";
            let mut fs_a = MemoryFS::new();
            fs_a.add_file_string(".pre-commit-config.yaml", yaml_a)
                .unwrap();

            let mut ifs_a = IntermediateFS::new(
                fs_a,
                "https://github.com/org/conventional.git".to_string(),
                "v1.0.0".to_string(),
            );
            ifs_a.merge_operations.push(Operation::Yaml {
                yaml: YamlMergeOp::new()
                    .auto_merge(".pre-commit-config.yaml")
                    .array_mode(ArrayMergeMode::AppendUnique),
            });

            let residual_a = integrate_sub_composite_with_targets(
                &mut parent,
                &ifs_a,
                &mut accumulated,
                &std::collections::HashSet::new(),
            )
            .unwrap();
            assert!(residual_a.is_empty());

            // --- Second repo: pre-commit (auto-merge with defer: true) ---
            let yaml_b = "repos:\n  - repo: builtin\n    hooks:\n      - id: trailing-whitespace\n";
            let mut fs_b = MemoryFS::new();
            fs_b.add_file_string(".pre-commit-config.yaml", yaml_b)
                .unwrap();

            let mut ifs_b = IntermediateFS::new(
                fs_b,
                "https://github.com/org/pre-commit.git".to_string(),
                "v1.0.0".to_string(),
            );
            ifs_b.merge_operations.push(Operation::Yaml {
                yaml: YamlMergeOp {
                    auto_merge: Some(".pre-commit-config.yaml".to_string()),
                    array_mode: ArrayMergeMode::AppendUnique,
                    defer: Some(true),
                    ..Default::default()
                },
            });

            let residual_b = integrate_sub_composite_with_targets(
                &mut parent,
                &ifs_b,
                &mut accumulated,
                &std::collections::HashSet::new(),
            )
            .unwrap();
            assert!(residual_b.is_empty());

            // --- Verify: both repos' hooks must be present ---
            let content = String::from_utf8(
                parent
                    .get_file(".pre-commit-config.yaml")
                    .unwrap()
                    .content
                    .clone(),
            )
            .unwrap();
            assert!(
                content.contains("conventional"),
                "first repo's hooks must survive; got:\n{}",
                content
            );
            assert!(
                content.contains("trailing-whitespace"),
                "second repo's hooks must be merged in; got:\n{}",
                content
            );
        }

        /// Reverse order: the repo with defer: true comes FIRST, no-defer second.
        /// The accumulated targets from the first repo must trigger auto-merge
        /// when the second repo's file conflicts.
        #[test]
        fn test_sequential_integration_defer_true_first() {
            use crate::config::{ArrayMergeMode, Operation, YamlMergeOp};
            use crate::phases::composite::integrate_sub_composite_with_targets;

            let mut parent = MemoryFS::new();
            let mut accumulated = HashMap::new();

            // --- First repo: pre-commit (defer: true) ---
            let yaml_a = "repos:\n  - repo: builtin\n    hooks:\n      - id: trailing-whitespace\n";
            let mut fs_a = MemoryFS::new();
            fs_a.add_file_string(".pre-commit-config.yaml", yaml_a)
                .unwrap();
            let mut ifs_a = IntermediateFS::new(
                fs_a,
                "https://github.com/org/pre-commit.git".to_string(),
                "v1.0.0".to_string(),
            );
            ifs_a.merge_operations.push(Operation::Yaml {
                yaml: YamlMergeOp {
                    auto_merge: Some(".pre-commit-config.yaml".to_string()),
                    array_mode: ArrayMergeMode::AppendUnique,
                    defer: Some(true),
                    ..Default::default()
                },
            });

            let residual_a = integrate_sub_composite_with_targets(
                &mut parent,
                &ifs_a,
                &mut accumulated,
                &std::collections::HashSet::new(),
            )
            .unwrap();
            assert!(residual_a.is_empty());

            // --- Second repo: conventional-commits (no explicit defer) ---
            let yaml_b =
                "repos:\n  - repo: conventional\n    hooks:\n      - id: conventional-commit\n";
            let mut fs_b = MemoryFS::new();
            fs_b.add_file_string(".pre-commit-config.yaml", yaml_b)
                .unwrap();
            let mut ifs_b = IntermediateFS::new(
                fs_b,
                "https://github.com/org/conventional.git".to_string(),
                "v1.0.0".to_string(),
            );
            ifs_b.merge_operations.push(Operation::Yaml {
                yaml: YamlMergeOp::new()
                    .auto_merge(".pre-commit-config.yaml")
                    .array_mode(ArrayMergeMode::AppendUnique),
            });

            let residual_b = integrate_sub_composite_with_targets(
                &mut parent,
                &ifs_b,
                &mut accumulated,
                &std::collections::HashSet::new(),
            )
            .unwrap();
            assert!(residual_b.is_empty());

            let content = String::from_utf8(
                parent
                    .get_file(".pre-commit-config.yaml")
                    .unwrap()
                    .content
                    .clone(),
            )
            .unwrap();
            assert!(
                content.contains("trailing-whitespace"),
                "first repo's hooks must survive; got:\n{}",
                content
            );
            assert!(
                content.contains("conventional"),
                "second repo's hooks must be merged in; got:\n{}",
                content
            );
        }

        /// Three repos providing the same file; middle one has defer: true.
        /// All three contributions must survive in the final output.
        #[test]
        fn test_sequential_integration_three_repos_accumulated() {
            use crate::config::{ArrayMergeMode, Operation, YamlMergeOp};
            use crate::phases::composite::integrate_sub_composite_with_targets;

            let mut parent = MemoryFS::new();
            let mut accumulated = HashMap::new();

            let make_yaml = |hook_id: &str| -> String {
                format!(
                    "repos:\n  - repo: hooks\n    hooks:\n      - id: {}\n",
                    hook_id
                )
            };

            let make_ifs = |hook_id: &str, url: &str, defer: Option<bool>| -> IntermediateFS {
                let mut fs = MemoryFS::new();
                fs.add_file_string(".pre-commit-config.yaml", &make_yaml(hook_id))
                    .unwrap();
                let mut ifs = IntermediateFS::new(fs, url.to_string(), "v1.0.0".to_string());
                ifs.merge_operations.push(Operation::Yaml {
                    yaml: YamlMergeOp {
                        auto_merge: Some(".pre-commit-config.yaml".to_string()),
                        array_mode: ArrayMergeMode::AppendUnique,
                        defer,
                        ..Default::default()
                    },
                });
                ifs
            };

            // Repo 1: no defer
            let ifs1 = make_ifs("hook-alpha", "https://a.git", None);
            integrate_sub_composite_with_targets(
                &mut parent,
                &ifs1,
                &mut accumulated,
                &std::collections::HashSet::new(),
            )
            .unwrap();

            // Repo 2: defer: true
            let ifs2 = make_ifs("hook-beta", "https://b.git", Some(true));
            integrate_sub_composite_with_targets(
                &mut parent,
                &ifs2,
                &mut accumulated,
                &std::collections::HashSet::new(),
            )
            .unwrap();

            // Repo 3: no defer
            let ifs3 = make_ifs("hook-gamma", "https://c.git", None);
            integrate_sub_composite_with_targets(
                &mut parent,
                &ifs3,
                &mut accumulated,
                &std::collections::HashSet::new(),
            )
            .unwrap();

            let content = String::from_utf8(
                parent
                    .get_file(".pre-commit-config.yaml")
                    .unwrap()
                    .content
                    .clone(),
            )
            .unwrap();
            assert!(content.contains("hook-alpha"), "repo 1 missing:\n{content}");
            assert!(content.contains("hook-beta"), "repo 2 missing:\n{content}");
            assert!(content.contains("hook-gamma"), "repo 3 missing:\n{content}");
        }
    }
}
