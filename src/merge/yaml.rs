//! YAML merge operations
//!
//! This module provides functionality for merging YAML documents with support
//! for path navigation and various merge strategies for different value types.
//!
//! ## Features
//!
//! - Deep merging of YAML mappings with recursive descent
//! - Array merge modes: append, replace, append-unique
//! - Path-based targeting to merge at specific locations
//! - Type mismatch handling with warnings
//!
//! ## Example
//!
//! ```ignore
//! use common_repo::merge::apply_yaml_merge_operation;
//! use common_repo::config::YamlMergeOp;
//! use common_repo::filesystem::MemoryFS;
//!
//! let mut fs = MemoryFS::new();
//! // ... populate fs with source and dest files ...
//! let op = YamlMergeOp { /* ... */ };
//! apply_yaml_merge_operation(&mut fs, &op)?;
//! ```

use log::{trace, warn};
use serde_yaml::Value as YamlValue;

use super::keyed::{merge_vec_by_key, KeyedItems, MergeSite};
use super::{read_file_as_string, read_file_as_string_optional, write_string_to_file, PathSegment};
use crate::config::{ArrayMergeMode, InsertPosition, YamlMergeOp};
use crate::error::{Error, Result};
use crate::filesystem::MemoryFS;

#[cfg(test)]
use super::ensure_trailing_newline;
#[cfg(test)]
use crate::filesystem::File;

/// Navigate to a specific path within a YAML value, creating intermediate
/// structures as needed.
///
/// Supports both mapping (object) and sequence (array) navigation. For mappings,
/// uses string keys; for sequences, uses numeric indices. Creates missing
/// intermediate structures automatically.
///
/// # Arguments
///
/// * `value` - The root YAML value to navigate
/// * `path` - Slice of path segments to follow
///
/// # Returns
///
/// A mutable reference to the target value, or an error if the path is invalid
/// (e.g., trying to index into a scalar value).
///
/// # Errors
///
/// Returns `Error::Merge` if the path cannot be navigated due to type mismatches.
pub fn navigate_yaml_value<'a>(
    value: &'a mut YamlValue,
    path: &[PathSegment],
) -> Result<&'a mut YamlValue> {
    let mut current = value;
    for segment in path {
        match segment {
            PathSegment::Key(key) => {
                if !current.is_mapping() && !current.is_null() {
                    return Err(Error::Merge {
                        operation: "yaml merge".to_string(),
                        message: format!("Expected mapping while navigating to '{}'", key),
                    });
                }

                if current.is_null() {
                    *current = YamlValue::Mapping(Default::default());
                }

                let map = current.as_mapping_mut().unwrap();
                current = map
                    .entry(YamlValue::String(key.clone()))
                    .or_insert(YamlValue::Mapping(Default::default()));
            }
            PathSegment::Index(idx) => {
                if !current.is_sequence() && !current.is_null() {
                    return Err(Error::Merge {
                        operation: "yaml merge".to_string(),
                        message: format!("Expected sequence while navigating to index {}", idx),
                    });
                }

                if current.is_null() {
                    *current = YamlValue::Sequence(Vec::new());
                }

                let seq = current.as_sequence_mut().unwrap();
                while seq.len() <= *idx {
                    seq.push(YamlValue::Null);
                }
                current = &mut seq[*idx];
            }
        }
    }

    Ok(current)
}

/// Settings and diagnostic metadata for one YAML merge.
#[derive(Debug, Clone)]
pub struct YamlMergeContext<'a> {
    /// How to handle sequences
    pub mode: ArrayMergeMode,
    /// Where to insert sequence items (start, end, or anchored after/before a key)
    pub position: InsertPosition,
    /// Key field for merge_by_key mode (None auto-detects)
    pub array_key: Option<&'a str>,
    /// Current dot-separated path within the YAML structure
    pub path: String,
    /// Source file name for diagnostic messages
    pub src_file: &'a str,
    /// Destination file name for diagnostic messages
    pub dst_file: &'a str,
}

impl YamlMergeContext<'_> {
    /// The same context one mapping level down.
    fn child(&self, key: &str) -> Self {
        let path = if self.path.is_empty() {
            key.to_string()
        } else {
            format!("{}.{}", self.path, key)
        };
        Self {
            path,
            ..self.clone()
        }
    }

    fn site(&self) -> MergeSite<'_> {
        MergeSite {
            path: &self.path,
            src_file: self.src_file,
            dst_file: self.dst_file,
        }
    }
}

/// Recursively merge source YAML value into target
///
/// Handles different YAML types appropriately:
/// - Mappings: Recursively merge keys, with source values taking precedence for conflicts
/// - Sequences: Apply array merge mode (append, replace, append-unique, or merge-by-key)
/// - Scalars: Replace target with source (with warning)
///
/// # Arguments
///
/// * `target` - The target value to merge into (modified in place)
/// * `source` - The source value to merge from
/// * `ctx` - Merge settings plus path and file names for logging
pub fn merge_yaml_values(target: &mut YamlValue, source: &YamlValue, ctx: &YamlMergeContext<'_>) {
    let YamlMergeContext {
        mode,
        position,
        array_key,
        src_file,
        dst_file,
        ..
    } = ctx;
    let path = ctx.path.as_str();

    match target {
        YamlValue::Mapping(target_map) => {
            if let YamlValue::Mapping(source_map) = source {
                for (key, value) in source_map {
                    let key_str = match key {
                        YamlValue::String(s) => s.clone(),
                        _ => format!("{:?}", key),
                    };
                    let child_ctx = ctx.child(&key_str);
                    let new_path = child_ctx.path.as_str();

                    if let Some(existing) = target_map.get_mut(key) {
                        if existing.as_mapping().is_some() && value.as_mapping().is_some() {
                            merge_yaml_values(existing, value, &child_ctx);
                        } else if let Some(source_seq) = value.as_sequence() {
                            if let Some(target_seq) = existing.as_sequence_mut() {
                                match mode {
                                    ArrayMergeMode::Append => match position {
                                        InsertPosition::Start => {
                                            let mut new_seq = source_seq.clone();
                                            new_seq.append(target_seq);
                                            *target_seq = new_seq;
                                        }
                                        InsertPosition::End
                                        | InsertPosition::After(_)
                                        | InsertPosition::Before(_) => {
                                            target_seq.extend(source_seq.iter().cloned());
                                        }
                                    },
                                    ArrayMergeMode::Replace => {
                                        warn!(
                                            "{} -> {}: Replacing array at path '{}' (old size: {}, new size: {})",
                                            src_file, dst_file, new_path, target_seq.len(), source_seq.len()
                                        );
                                        *existing = YamlValue::Sequence(source_seq.clone());
                                    }
                                    ArrayMergeMode::AppendUnique => {
                                        let unique_items: Vec<_> = source_seq
                                            .iter()
                                            .filter(|item| !target_seq.contains(item))
                                            .cloned()
                                            .collect();
                                        match position {
                                            InsertPosition::Start => {
                                                let mut new_seq = unique_items;
                                                new_seq.append(target_seq);
                                                *target_seq = new_seq;
                                            }
                                            InsertPosition::End
                                            | InsertPosition::After(_)
                                            | InsertPosition::Before(_) => {
                                                target_seq.extend(unique_items);
                                            }
                                        }
                                    }
                                    ArrayMergeMode::MergeByKey => {
                                        // The closure owns a clone of the
                                        // child context so matched items
                                        // deep-merge with the operator's
                                        // settings (#372).
                                        let item_ctx = child_ctx.clone();
                                        merge_vec_by_key(
                                            &YamlItems,
                                            target_seq,
                                            source_seq,
                                            *array_key,
                                            position,
                                            &child_ctx.site(),
                                            |dest, source| {
                                                merge_yaml_values(dest, source, &item_ctx)
                                            },
                                        );
                                    }
                                }
                            } else {
                                warn!(
                                    "{} -> {}: Type mismatch at path '{}': replacing {:?} with Sequence",
                                    src_file, dst_file, new_path, get_yaml_type_name(existing)
                                );
                                *existing = YamlValue::Sequence(source_seq.clone());
                            }
                        } else if existing != value {
                            // An equal value is a no-op, not an overwrite:
                            // logging it makes every auto-merge read as a
                            // long list of routine clobbers (#392).
                            warn!(
                                "{} -> {}: Overwriting value at path '{}': {:?} -> {:?}",
                                src_file,
                                dst_file,
                                new_path,
                                get_yaml_type_name(existing),
                                get_yaml_type_name(value)
                            );
                            *existing = value.clone();
                        }
                    } else {
                        target_map.insert(key.clone(), value.clone());
                    }
                }
            } else {
                warn!(
                    "{} -> {}: Type mismatch at path '{}': replacing Mapping with {:?}",
                    src_file,
                    dst_file,
                    path,
                    get_yaml_type_name(source)
                );
                *target = source.clone();
            }
        }
        YamlValue::Sequence(target_seq) => {
            if let YamlValue::Sequence(source_seq) = source {
                match mode {
                    ArrayMergeMode::Append => match position {
                        InsertPosition::Start => {
                            let mut new_seq = source_seq.clone();
                            new_seq.append(target_seq);
                            *target_seq = new_seq;
                        }
                        InsertPosition::End
                        | InsertPosition::After(_)
                        | InsertPosition::Before(_) => {
                            target_seq.extend(source_seq.clone());
                        }
                    },
                    ArrayMergeMode::Replace => {
                        warn!(
                            "{} -> {}: Replacing array at path '{}' (old size: {}, new size: {})",
                            src_file,
                            dst_file,
                            path,
                            target_seq.len(),
                            source_seq.len()
                        );
                        *target = YamlValue::Sequence(source_seq.clone());
                    }
                    ArrayMergeMode::AppendUnique => {
                        let unique_items: Vec<_> = source_seq
                            .iter()
                            .filter(|item| !target_seq.contains(item))
                            .cloned()
                            .collect();
                        match position {
                            InsertPosition::Start => {
                                let mut new_seq = unique_items;
                                new_seq.append(target_seq);
                                *target_seq = new_seq;
                            }
                            InsertPosition::End
                            | InsertPosition::After(_)
                            | InsertPosition::Before(_) => {
                                target_seq.extend(unique_items);
                            }
                        }
                    }
                    ArrayMergeMode::MergeByKey => {
                        let item_ctx = ctx.clone();
                        merge_vec_by_key(
                            &YamlItems,
                            target_seq,
                            source_seq,
                            *array_key,
                            position,
                            &ctx.site(),
                            |dest, source| merge_yaml_values(dest, source, &item_ctx),
                        );
                    }
                }
            } else {
                warn!(
                    "{} -> {}: Type mismatch at path '{}': replacing Sequence with {:?}",
                    src_file,
                    dst_file,
                    path,
                    get_yaml_type_name(source)
                );
                *target = source.clone();
            }
        }
        _ => {
            if target != source {
                warn!(
                    "{} -> {}: Overwriting scalar at path '{}': {:?} -> {:?}",
                    src_file,
                    dst_file,
                    path,
                    get_yaml_type_name(target),
                    get_yaml_type_name(source)
                );
                *target = source.clone();
            }
        }
    }
}

/// YAML sequence items for the shared keyed merge: key fields are scalar
/// mapping entries and items compare by value. A matched pair deep-merges
/// through [`merge_yaml_values`] with the operator's settings (passed as a
/// closure by the caller) so consumer-added fields inside the item survive
/// the apply (issue #372).
struct YamlItems;

impl KeyedItems for YamlItems {
    type Item = YamlValue;
    type Key = YamlValue;

    fn key_value(&self, item: &YamlValue, field: &str) -> Option<YamlValue> {
        item.as_mapping()?
            .get(YamlValue::String(field.to_string()))
            .filter(|v| !v.is_sequence() && !v.is_mapping())
            .cloned()
    }

    fn items_equal(&self, a: &YamlValue, b: &YamlValue) -> bool {
        a == b
    }

    fn key_text(&self, key: &YamlValue) -> String {
        match key {
            YamlValue::String(s) => s.clone(),
            YamlValue::Bool(b) => b.to_string(),
            YamlValue::Number(n) => n.to_string(),
            YamlValue::Null => "null".to_string(),
            other => format!("{:?}", other),
        }
    }

    fn key_str<'a>(&self, key: &'a YamlValue) -> Option<&'a str> {
        key.as_str()
    }
}

/// Get a human-readable type name for a YAML value
///
/// Used for logging and error messages to describe the type of a value.
pub fn get_yaml_type_name(value: &YamlValue) -> &'static str {
    match value {
        YamlValue::Null => "Null",
        YamlValue::Bool(_) => "Bool",
        YamlValue::Number(_) => "Number",
        YamlValue::String(_) => "String",
        YamlValue::Sequence(_) => "Sequence",
        YamlValue::Mapping(_) => "Mapping",
        YamlValue::Tagged(_) => "Tagged",
    }
}

/// Apply a YAML merge operation to the filesystem
///
/// Reads the source and destination YAML files, merges them according to the
/// operation's configuration, and writes the result back to the destination.
///
/// # Arguments
///
/// * `fs` - The memory filesystem containing the files
/// * `op` - The merge operation configuration
///
/// # Returns
///
/// `Ok(())` on success, or an error if the merge fails.
///
/// # Errors
///
/// Returns `Error::Merge` if:
/// - Source file cannot be read
/// - Source or destination YAML is invalid
/// - Path navigation fails
/// - Result cannot be serialized
pub fn apply_yaml_merge_operation(fs: &mut MemoryFS, op: &YamlMergeOp) -> Result<()> {
    op.validate()?;
    let source_path = op.get_source().expect("source validated");
    let dest_path = op.get_dest().expect("dest validated");

    trace!(
        "yaml merge: source={}, dest={}, mode={:?}, position={:?}, path={:?}, auto_merge={}, source_in_fs={}, dest_in_fs={}",
        source_path,
        dest_path,
        op.array_mode,
        op.position,
        op.path,
        op.auto_merge.is_some(),
        fs.exists(source_path),
        fs.exists(dest_path),
    );

    // MissingSourceAutoMerge: auto-merge where neither side has the file -> warn and skip
    if op.auto_merge.is_some() && !fs.exists(source_path) && !fs.exists(dest_path) {
        warn!(
            "Auto-merge skipped, file not found on either side: {}. \
             Was the file possibly renamed or excluded by a preceding operation?",
            source_path
        );
        return Ok(());
    }

    let source_content = read_file_as_string(fs, source_path)?;
    let dest_read = read_file_as_string_optional(fs, dest_path)?;
    let dest_existed = dest_read.is_some();
    let dest_content = dest_read.unwrap_or_else(|| "---\n".to_string());

    let mut dest_value: YamlValue =
        serde_yaml::from_str(&dest_content).map_err(|err| Error::Merge {
            operation: "yaml merge".to_string(),
            message: format!("Failed to parse destination YAML '{}': {}", dest_path, err),
        })?;
    let before_merge = dest_value.clone();
    let source_value: YamlValue =
        serde_yaml::from_str(&source_content).map_err(|err| Error::Merge {
            operation: "yaml merge".to_string(),
            message: format!("Failed to parse source YAML: {}", err),
        })?;

    let path_str = op.path.as_deref().unwrap_or("");
    let path = super::parse_path(path_str);
    let target = navigate_yaml_value(&mut dest_value, &path)?;
    let ctx = YamlMergeContext {
        mode: op.array_mode,
        position: op.position.clone(),
        array_key: op.key.as_deref(),
        path: path_str.to_string(),
        src_file: source_path,
        dst_file: dest_path,
    };
    merge_yaml_values(target, &source_value, &ctx);

    // A merge that leaves the parsed destination unchanged leaves its bytes
    // alone: the writer cannot round-trip comments, flow styles, or list
    // indentation, so re-serializing would rewrite a file whose content did
    // not change (#376). A missing destination is created even when the
    // merge adds nothing (AutoCreateDestination).
    if dest_existed && dest_value == before_merge {
        return Ok(());
    }

    let serialized = serde_yaml::to_string(&dest_value).map_err(|err| Error::Merge {
        operation: "yaml merge".to_string(),
        message: format!("Failed to serialize YAML: {}", err),
    })?;

    write_string_to_file(fs, dest_path, serialized)
}

#[cfg(test)]
mod tests {
    use super::*;

    mod navigate_yaml_value_tests {
        use super::*;
        use crate::merge::parse_path;

        #[test]
        fn test_navigate_to_nested_key() {
            let mut value: YamlValue = serde_yaml::from_str("foo:\n  bar: 1").unwrap();
            let path = parse_path("foo.bar");
            let target = navigate_yaml_value(&mut value, &path).unwrap();
            assert_eq!(target, &YamlValue::Number(1.into()));
        }

        #[test]
        fn test_navigate_creates_missing_path() {
            let mut value = YamlValue::Null;
            let path = parse_path("foo.bar");
            let target = navigate_yaml_value(&mut value, &path).unwrap();
            // Should have created the path and returned an empty mapping
            assert!(target.is_mapping());
        }

        #[test]
        fn test_navigate_to_array_index() {
            let mut value: YamlValue = serde_yaml::from_str("items:\n  - a\n  - b").unwrap();
            let path = parse_path("items[1]");
            let target = navigate_yaml_value(&mut value, &path).unwrap();
            assert_eq!(target, &YamlValue::String("b".to_string()));
        }

        #[test]
        fn test_navigate_type_error() {
            let mut value: YamlValue = serde_yaml::from_str("foo: 42").unwrap();
            let path = parse_path("foo.bar");
            let result = navigate_yaml_value(&mut value, &path);
            assert!(result.is_err());
        }

        #[test]
        fn test_navigate_array_index_type_error() {
            // Trying to index into a scalar should fail
            let mut value: YamlValue = serde_yaml::from_str("foo: 42").unwrap();
            let path = parse_path("foo[0]");
            let result = navigate_yaml_value(&mut value, &path);
            assert!(result.is_err());
            let err_msg = result.unwrap_err().to_string();
            assert!(err_msg.contains("Expected sequence"));
        }

        #[test]
        fn test_navigate_creates_array_from_null() {
            let mut value: YamlValue = serde_yaml::from_str("items: null").unwrap();
            let path = parse_path("items[2]");
            let target = navigate_yaml_value(&mut value, &path).unwrap();
            // Should have created an array with null values up to index 2
            assert!(target.is_null()); // The element at index 2
                                       // Verify parent is now an array
            let items = value.get("items").unwrap();
            assert!(items.is_sequence());
            assert_eq!(items.as_sequence().unwrap().len(), 3);
        }

        #[test]
        fn test_navigate_extends_array_to_index() {
            let mut value: YamlValue = serde_yaml::from_str("items:\n  - a").unwrap();
            let path = parse_path("items[5]");
            let _ = navigate_yaml_value(&mut value, &path).unwrap();
            let items = value.get("items").unwrap().as_sequence().unwrap();
            assert_eq!(items.len(), 6); // Extended to fit index 5
        }
    }

    mod yaml_merge_integration_tests {
        use super::*;

        #[test]
        fn test_yaml_merge_at_root() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("new_key: new_value\nexisting_key: updated"),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("existing_key: original\nother: data"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();

            assert_eq!(
                parsed.get("new_key").unwrap(),
                &YamlValue::String("new_value".to_string())
            );
            assert_eq!(
                parsed.get("existing_key").unwrap(),
                &YamlValue::String("updated".to_string())
            );
            assert_eq!(
                parsed.get("other").unwrap(),
                &YamlValue::String("data".to_string())
            );
        }

        #[test]
        fn test_yaml_merge_at_path() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("timeout: 30\nretries: 3"))
                .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("database:\n  host: localhost\n  port: 5432"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                path: Some("database.connection".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();

            // Original keys preserved
            assert_eq!(
                parsed["database"]["host"],
                YamlValue::String("localhost".to_string())
            );
            // New nested path created
            assert_eq!(
                parsed["database"]["connection"]["timeout"],
                YamlValue::Number(30.into())
            );
        }

        #[test]
        fn test_yaml_merge_with_escaped_dots() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("value: merged"))
                .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("special.key:\n  original: data"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                path: Some(r"special\.key".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            assert_eq!(
                parsed["special.key"]["value"],
                YamlValue::String("merged".to_string())
            );
        }

        #[test]
        fn test_yaml_merge_creates_dest_if_missing() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("key: value"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("new_dest.yaml".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "new_dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            assert_eq!(parsed["key"], YamlValue::String("value".to_string()));
        }

        #[test]
        fn test_yaml_merge_empty_source_still_creates_missing_dest() {
            // AutoCreateDestination: even an empty source must produce the
            // destination file; the no-op skip only applies to a destination
            // that already exists (#376 review).
            let mut fs = MemoryFS::new();
            fs.add_file("empty.yaml", File::from_string("")).unwrap();

            let op = YamlMergeOp {
                source: Some("empty.yaml".to_string()),
                dest: Some("new_dest.yaml".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            assert!(
                fs.exists("new_dest.yaml"),
                "empty source must still create the missing destination"
            );
        }

        #[test]
        fn test_yaml_merge_array_mode_replace() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("items:\n  - x\n  - y"))
                .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("items:\n  - a\n  - b\n  - c"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::Replace,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let items = parsed["items"].as_sequence().unwrap();
            assert_eq!(items.len(), 2);
        }

        #[test]
        fn test_yaml_merge_array_mode_append() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("items:\n  - x\n  - y"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("items:\n  - a\n  - b"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::Append,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let items = parsed["items"].as_sequence().unwrap();
            assert_eq!(items.len(), 4);
        }

        #[test]
        fn test_yaml_merge_array_mode_append_unique() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("items:\n  - b\n  - c"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("items:\n  - a\n  - b"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::AppendUnique,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let items = parsed["items"].as_sequence().unwrap();
            // a, b, c - b is not duplicated
            assert_eq!(items.len(), 3);
        }

        #[test]
        fn test_yaml_merge_array_mode_append_direct() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("items:\n  - x"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("items:\n  - a"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::Append,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let items = parsed["items"].as_sequence().unwrap();
            assert_eq!(items.len(), 2);
        }

        #[test]
        fn test_yaml_merge_nested_path_array_mode() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("- new_item"))
                .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("config:\n  list:\n    - old_item"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                path: Some("config.list".to_string()),
                array_mode: ArrayMergeMode::Append,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let list = parsed["config"]["list"].as_sequence().unwrap();
            assert_eq!(list.len(), 2);
        }

        #[test]
        fn test_yaml_merge_type_mismatch_array_to_scalar() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("items:\n  - a\n  - b"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("items: scalar_value"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::Append,
                ..Default::default()
            };

            // Should succeed with a warning (type mismatch replaces value)
            apply_yaml_merge_operation(&mut fs, &op).unwrap();
        }

        #[test]
        fn test_yaml_merge_append_unique_non_string_items() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("items:\n  - 2\n  - 3"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("items:\n  - 1\n  - 2"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::AppendUnique,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let items = parsed["items"].as_sequence().unwrap();
            // 1, 2, 3 - 2 is not duplicated even though it's a number
            assert_eq!(items.len(), 3);
        }

        #[test]
        fn test_yaml_merge_top_level_sequence_append() {
            let mut fs = MemoryFS::new();
            // Both source and dest are top-level arrays
            fs.add_file("source.yaml", File::from_string("- x\n- y"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("- a\n- b"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::Append,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let items = parsed.as_sequence().unwrap();
            assert_eq!(items.len(), 4); // a, b, x, y
        }

        #[test]
        fn test_yaml_merge_top_level_sequence_replace() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("- new"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("- old1\n- old2\n- old3"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::Replace,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let items = parsed.as_sequence().unwrap();
            assert_eq!(items.len(), 1); // replaced with just [new]
        }

        #[test]
        fn test_yaml_merge_top_level_sequence_append_unique() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("- b\n- c"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("- a\n- b"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::AppendUnique,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let items = parsed.as_sequence().unwrap();
            assert_eq!(items.len(), 3); // a, b, c - b not duplicated
        }

        #[test]
        fn test_yaml_merge_source_not_found() {
            let mut fs = MemoryFS::new();
            fs.add_file("dest.yaml", File::from_string("key: value"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("nonexistent.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            let result = apply_yaml_merge_operation(&mut fs, &op);
            assert!(result.is_err());
            let err_msg = result.unwrap_err().to_string();
            assert!(err_msg.contains("File not found"));
        }

        #[test]
        fn test_yaml_merge_missing_source_includes_sequential_hint() {
            let mut fs = MemoryFS::new();
            fs.add_file("dest.yaml", File::from_string("key: value"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("missing.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            let err_msg = apply_yaml_merge_operation(&mut fs, &op)
                .unwrap_err()
                .to_string();
            assert!(
                err_msg.contains("renamed or excluded by a preceding operation"),
                "missing-source error should include sequential-context hint, got: {}",
                err_msg
            );
        }

        #[test]
        fn test_yaml_auto_merge_missing_source_and_dest_skips() {
            // Per MissingSourceAutoMerge spec rule: when auto_merge is set and
            // neither source nor dest exists, warn and skip (not error).
            let mut fs = MemoryFS::new();
            // Neither config.yaml source nor dest exists in the filesystem

            let op = YamlMergeOp {
                auto_merge: Some("config.yaml".to_string()),
                ..Default::default()
            };

            let result = apply_yaml_merge_operation(&mut fs, &op);
            assert!(
                result.is_ok(),
                "auto-merge with missing files should skip, not error"
            );
            // Filesystem should remain unchanged (no files created)
            assert!(!fs.exists("config.yaml"));
        }

        #[test]
        fn test_yaml_auto_merge_missing_source_but_dest_exists_errors() {
            // When auto_merge is set but only the source is missing (dest exists),
            // this should still error per MissingSourceExplicit behavior --
            // the skip only applies when neither file exists.
            let mut fs = MemoryFS::new();
            fs.add_file("config.yaml", File::from_string("key: value"))
                .unwrap();

            let op = YamlMergeOp {
                auto_merge: Some("config.yaml".to_string()),
                ..Default::default()
            };

            // Source and dest are the same path for auto_merge. Since the file
            // exists, source exists too, so this should proceed normally (not skip).
            // This is actually a valid merge (self-merge), so it should succeed.
            let result = apply_yaml_merge_operation(&mut fs, &op);
            assert!(result.is_ok());
        }

        #[test]
        fn test_yaml_merge_invalid_source_yaml() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("invalid: [yaml: {broken"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("key: value"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            let result = apply_yaml_merge_operation(&mut fs, &op);
            assert!(result.is_err());
            let err_msg = result.unwrap_err().to_string();
            assert!(err_msg.contains("parse source YAML"));
        }

        #[test]
        fn test_yaml_merge_invalid_dest_yaml_returns_error() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("key: value\n"))
                .unwrap();
            let broken_dest = "[unterminated\n";
            fs.add_file("dest.yaml", File::from_string(broken_dest))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            let result = apply_yaml_merge_operation(&mut fs, &op);
            assert!(result.is_err(), "unparseable destination YAML must error");
            let err_msg = result.unwrap_err().to_string();
            assert!(
                err_msg.contains("parse destination YAML") && err_msg.contains("dest.yaml"),
                "error should name destination YAML path, got: {}",
                err_msg
            );
            assert_eq!(
                read_file_as_string(&fs, "dest.yaml").unwrap(),
                broken_dest,
                "unparseable destination bytes must be left untouched"
            );
        }
    }

    mod helper_function_tests {
        use super::*;

        #[test]
        fn test_get_yaml_type_name_all_types() {
            assert_eq!(get_yaml_type_name(&YamlValue::Null), "Null");
            assert_eq!(get_yaml_type_name(&YamlValue::Bool(true)), "Bool");
            assert_eq!(get_yaml_type_name(&YamlValue::Number(42.into())), "Number");
            assert_eq!(
                get_yaml_type_name(&YamlValue::String("test".to_string())),
                "String"
            );
            assert_eq!(get_yaml_type_name(&YamlValue::Sequence(vec![])), "Sequence");
            assert_eq!(
                get_yaml_type_name(&YamlValue::Mapping(Default::default())),
                "Mapping"
            );
        }

        #[test]
        fn test_get_yaml_type_name_tagged() {
            // Tagged values are a special YAML feature
            let tagged = YamlValue::Tagged(Box::new(serde_yaml::value::TaggedValue {
                tag: serde_yaml::value::Tag::new("!custom"),
                value: YamlValue::String("value".to_string()),
            }));
            assert_eq!(get_yaml_type_name(&tagged), "Tagged");
        }

        #[test]
        fn test_ensure_trailing_newline_adds_when_missing() {
            let input = "content".to_string();
            let result = ensure_trailing_newline(input);
            assert!(result.ends_with('\n'));
            assert_eq!(result, "content\n");
        }

        #[test]
        fn test_ensure_trailing_newline_preserves_existing() {
            let input = "content\n".to_string();
            let result = ensure_trailing_newline(input);
            assert_eq!(result, "content\n");
        }
    }

    mod nested_merging_tests {
        use super::*;

        #[test]
        fn test_yaml_merge_deep_nested_objects() {
            // Test 4+ levels of nesting
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string(
                    "level1:\n  level2:\n    level3:\n      level4:\n        deep: value",
                ),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string(
                    "level1:\n  level2:\n    level3:\n      existing: data\n  other: preserved",
                ),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();

            // Verify deep nesting is merged correctly
            assert_eq!(
                parsed["level1"]["level2"]["level3"]["level4"]["deep"],
                YamlValue::String("value".to_string())
            );
            // Verify existing data is preserved at the same level
            assert_eq!(
                parsed["level1"]["level2"]["level3"]["existing"],
                YamlValue::String("data".to_string())
            );
            // Verify sibling branches are preserved
            assert_eq!(
                parsed["level1"]["other"],
                YamlValue::String("preserved".to_string())
            );
        }

        #[test]
        fn test_yaml_merge_nested_with_arrays() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("config:\n  servers:\n    - name: server1\n      port: 8080"),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("config:\n  servers:\n    - name: server0\n      port: 80"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::Append,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();

            let servers = parsed["config"]["servers"].as_sequence().unwrap();
            assert_eq!(servers.len(), 2);
            assert_eq!(servers[0]["name"], YamlValue::String("server0".to_string()));
            assert_eq!(servers[1]["name"], YamlValue::String("server1".to_string()));
        }

        #[test]
        fn test_yaml_merge_at_deep_path() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("timeout: 30\nretries: 5"))
                .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("app:\n  config:\n    database:\n      host: localhost"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                path: Some("app.config.database.connection".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();

            // Original data preserved
            assert_eq!(
                parsed["app"]["config"]["database"]["host"],
                YamlValue::String("localhost".to_string())
            );
            // New nested path created
            assert_eq!(
                parsed["app"]["config"]["database"]["connection"]["timeout"],
                YamlValue::Number(30.into())
            );
        }

        #[test]
        fn test_yaml_merge_with_array_indices_in_path() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("enabled: true"))
                .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("servers:\n  - name: server1\n  - name: server2"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                path: Some("servers[1].config".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();

            // First server unchanged
            assert_eq!(
                parsed["servers"][0]["name"],
                YamlValue::String("server1".to_string())
            );
            // Second server has new config added
            assert_eq!(
                parsed["servers"][1]["config"]["enabled"],
                YamlValue::Bool(true)
            );
        }

        #[test]
        fn test_yaml_merge_with_non_string_keys() {
            // YAML allows non-string keys; test formatting in merge path
            let mut target: YamlValue = serde_yaml::from_str("123:\n  nested: value").unwrap();
            let source: YamlValue = serde_yaml::from_str("456:\n  other: data").unwrap();

            merge_yaml_values(
                &mut target,
                &source,
                &YamlMergeContext {
                    mode: ArrayMergeMode::Replace,
                    position: InsertPosition::End,
                    array_key: None,
                    path: "".to_string(),
                    src_file: "src",
                    dst_file: "dst",
                },
            );

            // Both keys should exist
            let mapping = target.as_mapping().unwrap();
            assert_eq!(mapping.len(), 2);
        }
    }

    mod array_edge_case_tests {
        use super::*;

        #[test]
        fn test_yaml_merge_empty_source_array() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("items: []"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("items:\n  - a\n  - b"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::Append,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let items = parsed["items"].as_sequence().unwrap();
            // Appending empty array should preserve original
            assert_eq!(items.len(), 2);
        }

        #[test]
        fn test_yaml_merge_empty_dest_array() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("items:\n  - x\n  - y"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("items: []"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::Append,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let items = parsed["items"].as_sequence().unwrap();
            assert_eq!(items.len(), 2);
        }

        #[test]
        fn test_yaml_merge_arrays_of_objects() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("users:\n  - name: bob\n    role: admin"),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("users:\n  - name: alice\n    role: user"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::AppendUnique,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let users = parsed["users"].as_sequence().unwrap();
            // Both objects are unique (different content), so both should be present
            assert_eq!(users.len(), 2);
        }

        #[test]
        fn test_yaml_merge_arrays_of_objects_append_unique_duplicate() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("users:\n  - name: alice\n    role: user"),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("users:\n  - name: alice\n    role: user"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::AppendUnique,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let users = parsed["users"].as_sequence().unwrap();
            // Identical objects should not be duplicated
            assert_eq!(users.len(), 1);
        }

        #[test]
        fn test_yaml_merge_nested_arrays() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("matrix:\n  - [4, 5, 6]\n  - [7, 8, 9]"),
            )
            .unwrap();
            fs.add_file("dest.yaml", File::from_string("matrix:\n  - [1, 2, 3]"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::Append,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let matrix = parsed["matrix"].as_sequence().unwrap();
            assert_eq!(matrix.len(), 3);
        }

        #[test]
        fn test_yaml_merge_array_with_mixed_types() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("mixed:\n  - string\n  - 123\n  - true"),
            )
            .unwrap();
            fs.add_file("dest.yaml", File::from_string("mixed:\n  - null\n  - 3.14"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::Append,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let mixed = parsed["mixed"].as_sequence().unwrap();
            assert_eq!(mixed.len(), 5);
        }
    }

    mod type_overwrite_tests {
        use super::*;

        #[test]
        fn test_yaml_merge_mapping_replaced_by_scalar() {
            // When source is a scalar but target is a mapping
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("config: simple_value"))
                .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("config:\n  nested:\n    key: value"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            // Should succeed with warning logged
            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            // Mapping should be replaced by scalar
            assert_eq!(
                parsed["config"],
                YamlValue::String("simple_value".to_string())
            );
        }

        #[test]
        fn test_yaml_merge_sequence_replaced_by_mapping() {
            // When source is a mapping but target is a sequence
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("items:\n  key: value"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("items:\n  - a\n  - b"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            // Sequence should be replaced by mapping
            assert!(parsed["items"].is_mapping());
            assert_eq!(
                parsed["items"]["key"],
                YamlValue::String("value".to_string())
            );
        }

        #[test]
        fn test_yaml_merge_scalar_replaced_by_mapping() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("value:\n  nested: data"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("value: scalar"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            assert!(parsed["value"].is_mapping());
        }

        #[test]
        fn test_yaml_merge_top_level_mapping_replaced_by_sequence() {
            // Source is a sequence, target is a mapping
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("- item1\n- item2"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("key: value"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            // Mapping replaced by sequence
            assert!(parsed.is_sequence());
            assert_eq!(parsed.as_sequence().unwrap().len(), 2);
        }

        #[test]
        fn test_yaml_merge_top_level_sequence_replaced_by_scalar() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("just a string"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("- item1\n- item2"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            assert!(parsed.is_string());
        }

        #[test]
        fn test_yaml_merge_nested_type_conflicts() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("config:\n  setting: [1, 2, 3]"),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("config:\n  setting: old_value"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            // Scalar replaced by sequence
            assert!(parsed["config"]["setting"].is_sequence());
        }
    }

    mod error_path_tests {
        use super::*;

        #[test]
        fn test_yaml_merge_invalid_utf8_source() {
            let mut fs = MemoryFS::new();
            // Add file with invalid UTF-8 bytes
            let invalid_bytes: Vec<u8> = vec![0x80, 0x81, 0x82];
            fs.add_file("source.yaml", File::new(invalid_bytes))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("key: value"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            let result = apply_yaml_merge_operation(&mut fs, &op);
            assert!(result.is_err());
            let err_msg = result.unwrap_err().to_string();
            assert!(err_msg.contains("UTF-8"));
        }

        #[test]
        fn test_yaml_merge_invalid_utf8_dest() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("key: value"))
                .unwrap();
            // Add dest file with invalid UTF-8 bytes
            let invalid_bytes: Vec<u8> = vec![0x80, 0x81, 0x82];
            fs.add_file("dest.yaml", File::new(invalid_bytes)).unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            let result = apply_yaml_merge_operation(&mut fs, &op);
            assert!(result.is_err());
            let err_msg = result.unwrap_err().to_string();
            assert!(err_msg.contains("UTF-8"));
        }

        #[test]
        fn test_yaml_merge_empty_source() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("")).unwrap();
            fs.add_file("dest.yaml", File::from_string("key: value"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            // Empty YAML parses as null, which should merge fine
            let result = apply_yaml_merge_operation(&mut fs, &op);
            assert!(result.is_ok());
        }

        #[test]
        fn test_yaml_merge_null_source_value() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("null"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("key: value"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            let result = apply_yaml_merge_operation(&mut fs, &op);
            assert!(result.is_ok());
        }

        #[test]
        fn test_yaml_merge_invalid_path_through_scalar() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("new: value"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("config: simple_string"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                path: Some("config.nested".to_string()),
                ..Default::default()
            };

            // Trying to navigate through a scalar should fail
            let result = apply_yaml_merge_operation(&mut fs, &op);
            assert!(result.is_err());
            let err_msg = result.unwrap_err().to_string();
            assert!(err_msg.contains("Expected mapping"));
        }

        #[test]
        fn test_yaml_merge_path_through_array_expecting_key() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("value: test"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("config:\n  - item1"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                path: Some("config.key".to_string()),
                ..Default::default()
            };

            // Trying to access a key on an array should fail
            let result = apply_yaml_merge_operation(&mut fs, &op);
            assert!(result.is_err());
            let err_msg = result.unwrap_err().to_string();
            assert!(err_msg.contains("Expected mapping"));
        }

        #[test]
        fn test_yaml_merge_empty_dest() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("key: value"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("")).unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            let result = apply_yaml_merge_operation(&mut fs, &op);
            assert!(result.is_ok());

            let content = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&content).unwrap();
            assert_eq!(parsed["key"], YamlValue::String("value".to_string()));
        }

        #[test]
        fn test_yaml_merge_dest_with_only_comment() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.yaml", File::from_string("key: value"))
                .unwrap();
            fs.add_file("dest.yaml", File::from_string("# just a comment\n"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            let result = apply_yaml_merge_operation(&mut fs, &op);
            assert!(result.is_ok());

            let content = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&content).unwrap();
            assert_eq!(parsed["key"], YamlValue::String("value".to_string()));
        }

        #[test]
        fn test_yaml_merge_boolean_values() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("enabled: true\ndebug: false"),
            )
            .unwrap();
            fs.add_file("dest.yaml", File::from_string("enabled: false"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            assert_eq!(parsed["enabled"], YamlValue::Bool(true));
            assert_eq!(parsed["debug"], YamlValue::Bool(false));
        }

        #[test]
        fn test_yaml_merge_numeric_values() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("int: 42\nfloat: 3.14\nnegative: -100"),
            )
            .unwrap();
            fs.add_file("dest.yaml", File::from_string("int: 0"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            assert_eq!(parsed["int"], YamlValue::Number(42.into()));
        }
    }

    mod merge_by_key_tests {
        use super::*;

        #[test]
        fn test_yaml_merge_by_key_replaces_changed_step_in_place() {
            // Issue #370: upstream edits an existing workflow step;
            // append_unique appends the edited step as a duplicate while the
            // stale copy survives. merge_by_key must update the step in place.
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string(
                    "steps:\n  - name: Check coverage threshold\n    run: coverage verify --threshold 80\n  - uses: actions/checkout@11bd71901bbe5b1630ceea73d27597364c9af683\n    with:\n      persist-credentials: false",
                ),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string(
                    "steps:\n  - name: Check coverage threshold\n    run: coverage verify --threshold 70\n  - uses: actions/checkout@11bd71901bbe5b1630ceea73d27597364c9af683",
                ),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let steps = parsed["steps"].as_sequence().unwrap();
            // Changed steps are updated in place, never duplicated.
            assert_eq!(steps.len(), 2);
            assert_eq!(
                steps[0]["run"],
                YamlValue::String("coverage verify --threshold 80".to_string())
            );
            assert_eq!(
                steps[1]["with"]["persist-credentials"],
                YamlValue::Bool(false)
            );
        }
        #[test]
        fn test_yaml_merge_by_key_deep_merges_consumer_fields_inside_matched_step() {
            // Issue #372: matching a step by key means "this is the same
            // step, bring it up to date", not "discard it and take the
            // upstream copy". Consumer-added fields inside a matched step
            // survive; upstream fields win conflicts.
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string(
                    "steps:\n  - uses: actions/checkout@11bd71901bbe5b1630ceea73d27597364c9af683\n    with:\n      persist-credentials: false\n  - name: Check coverage threshold\n    run: coverage verify --threshold 80",
                ),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string(
                    "steps:\n  - uses: actions/checkout@11bd71901bbe5b1630ceea73d27597364c9af683\n    with:\n      persist-credentials: true\n      fetch-depth: 0\n  - name: Check coverage threshold\n    run: coverage verify --threshold 70\n    env:\n      COVERAGE_FILE: .coverage/combined",
                ),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let steps = parsed["steps"].as_sequence().unwrap();
            assert_eq!(steps.len(), 2);
            // Upstream field wins the conflict...
            assert_eq!(
                steps[0]["with"]["persist-credentials"],
                YamlValue::Bool(false)
            );
            // ...while the consumer's addition inside the matched step
            // survives the apply.
            assert_eq!(steps[0]["with"]["fetch-depth"], YamlValue::Number(0.into()));
            assert_eq!(
                steps[1]["run"],
                YamlValue::String("coverage verify --threshold 80".to_string())
            );
            assert_eq!(
                steps[1]["env"]["COVERAGE_FILE"],
                YamlValue::String(".coverage/combined".to_string())
            );
        }

        #[test]
        fn test_yaml_merge_by_key_second_apply_is_byte_no_op() {
            // After the deep merge, re-applying the same source must leave
            // the file's bytes alone: a consumer that keeps its extra
            // fields still gets a clean `diff` (issue #372).
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("steps:\n  - name: Lint\n    run: make lint"),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string(
                    "steps:\n  - name: Lint\n    run: make lint OLD\n    consumer-only: true",
                ),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();
            let after_first = read_file_as_string(&fs, "dest.yaml").unwrap();
            assert!(
                after_first.contains("consumer-only: true"),
                "consumer field must survive the first apply"
            );

            apply_yaml_merge_operation(&mut fs, &op).unwrap();
            let after_second = read_file_as_string(&fs, "dest.yaml").unwrap();
            assert_eq!(
                after_second, after_first,
                "second apply must be a byte-level no-op"
            );
        }

        #[test]
        fn test_yaml_merge_equal_values_do_not_rewrite_dest() {
            // An overwrite whose source value equals the destination value
            // is a no-op: no rewrite, so a stale-but-equal payload cannot
            // churn a consumer file (#392).
            let original = "name: CI\non:\n  pull_request:\n  push:\n    branches:\n      - main\n";
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string(
                    "name: CI\non:\n  pull_request: null\n  push:\n    branches:\n      - main\n",
                ),
            )
            .unwrap();
            fs.add_file("dest.yaml", File::from_string(original))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            assert_eq!(
                result, original,
                "equal values must keep the destination bytes"
            );
        }

        #[test]
        fn test_yaml_merge_by_key_appends_new_step_and_preserves_consumer_steps() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("steps:\n  - name: Lint\n    run: make lint\n  - name: Audit\n    run: cargo audit"),
            )
            .unwrap();
            // Consumer added a private step that upstream does not declare.
            fs.add_file(
                "dest.yaml",
                File::from_string("steps:\n  - name: Lint\n    run: make lint OLD\n  - name: Consumer-only\n    run: ./private.sh"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let steps = parsed["steps"].as_sequence().unwrap();
            assert_eq!(steps.len(), 3);
            assert_eq!(steps[0]["run"], YamlValue::String("make lint".to_string()));
            assert_eq!(
                steps[1]["name"],
                YamlValue::String("Consumer-only".to_string())
            );
            assert_eq!(steps[2]["name"], YamlValue::String("Audit".to_string()));
        }

        #[test]
        fn test_yaml_merge_by_key_explicit_key_field() {
            // pre-commit repos[] are keyed by `repo`, not by any default field.
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("repos:\n  - repo: https://github.com/pre-commit/pre-commit-hooks\n    rev: v5.0.0"),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("repos:\n  - repo: https://github.com/pre-commit/pre-commit-hooks\n    rev: v4.6.0"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                key: Some("repo".to_string()),
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let repos = parsed["repos"].as_sequence().unwrap();
            assert_eq!(repos.len(), 1);
            assert_eq!(repos[0]["rev"], YamlValue::String("v5.0.0".to_string()));
        }

        #[test]
        fn test_yaml_merge_by_key_id_fallback() {
            // Items without name/uses fall back to `id` (pre-commit hooks).
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("hooks:\n  - id: gofmt\n    args: [-w]"),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("hooks:\n  - id: gofmt\n    args: [-l]"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let hooks = parsed["hooks"].as_sequence().unwrap();
            assert_eq!(hooks.len(), 1);
            // Nested lists inside a matched item follow the same array mode
            // (#372): these keyless scalar items dedupe by equality, so the
            // consumer's flag stays and the upstream's is added.
            assert_eq!(
                hooks[0]["args"],
                serde_yaml::from_str::<YamlValue>("[-l, -w]").unwrap()
            );
        }

        #[test]
        fn test_yaml_merge_by_key_keyless_items_dedupe_by_equality() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("env:\n  - COVERALLS_TOKEN\n  - NEW_VAR"),
            )
            .unwrap();
            fs.add_file("dest.yaml", File::from_string("env:\n  - COVERALLS_TOKEN"))
                .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let env = parsed["env"].as_sequence().unwrap();
            assert_eq!(env.len(), 2);
            assert_eq!(env[0], YamlValue::String("COVERALLS_TOKEN".to_string()));
            assert_eq!(env[1], YamlValue::String("NEW_VAR".to_string()));
        }

        #[test]
        fn test_yaml_merge_by_key_position_start() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("steps:\n  - name: New\n    run: echo new"),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("steps:\n  - name: Old\n    run: echo old"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                position: InsertPosition::Start,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let steps = parsed["steps"].as_sequence().unwrap();
            assert_eq!(steps[0]["name"], YamlValue::String("New".to_string()));
            assert_eq!(steps[1]["name"], YamlValue::String("Old".to_string()));
        }

        #[test]
        fn test_yaml_merge_by_key_position_after_and_before() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("steps:\n  - name: Mise\n    run: mise install"),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string(
                    "steps:\n  - name: Checkout\n    run: git checkout\n  - name: Lint\n    run: cargo clippy",
                ),
            )
            .unwrap();

            let after_op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                position: InsertPosition::After("Checkout".to_string()),
                ..Default::default()
            };
            apply_yaml_merge_operation(&mut fs, &after_op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let steps = parsed["steps"].as_sequence().unwrap();
            assert_eq!(steps.len(), 3);
            assert_eq!(steps[0]["name"], YamlValue::String("Checkout".to_string()));
            assert_eq!(steps[1]["name"], YamlValue::String("Mise".to_string()));
            assert_eq!(steps[2]["name"], YamlValue::String("Lint".to_string()));

            let before_op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                position: InsertPosition::Before("Lint".to_string()),
                ..Default::default()
            };
            fs.add_file(
                "dest.yaml",
                File::from_string(
                    "steps:\n  - name: Checkout\n    run: git checkout\n  - name: Lint\n    run: cargo clippy",
                ),
            )
            .unwrap();
            apply_yaml_merge_operation(&mut fs, &before_op).unwrap();
            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let steps = parsed["steps"].as_sequence().unwrap();
            assert_eq!(steps.len(), 3);
            assert_eq!(steps[0]["name"], YamlValue::String("Checkout".to_string()));
            assert_eq!(steps[1]["name"], YamlValue::String("Mise".to_string()));
            assert_eq!(steps[2]["name"], YamlValue::String("Lint".to_string()));
        }

        #[test]
        fn test_yaml_merge_by_key_position_after_missing_anchor_falls_back_to_end() {
            testing_logger::setup();
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("steps:\n  - name: Mise\n    run: mise install"),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("steps:\n  - name: Checkout\n    run: git checkout"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                position: InsertPosition::After("Missing".to_string()),
                ..Default::default()
            };
            apply_yaml_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&result).unwrap();
            let steps = parsed["steps"].as_sequence().unwrap();
            assert_eq!(steps.len(), 2);
            assert_eq!(steps[0]["name"], YamlValue::String("Checkout".to_string()));
            assert_eq!(steps[1]["name"], YamlValue::String("Mise".to_string()));
            testing_logger::validate(|captured_logs| {
                assert!(
                    captured_logs.iter().any(|log| {
                        log.level == log::Level::Warn
                            && log.body.contains("Missing")
                            && log.body.contains("steps")
                    }),
                    "expected missing-anchor warning, got: {:?}",
                    captured_logs.iter().map(|l| &l.body).collect::<Vec<_>>()
                );
            });
        }

        #[test]
        fn test_yaml_merge_by_key_is_idempotent() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string("steps:\n  - name: Build\n    run: make build\n  - name: Test\n    run: make test"),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string("steps:\n  - name: Build\n    run: make OLD\n  - name: Deploy\n    run: make deploy"),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();
            let first = read_file_as_string(&fs, "dest.yaml").unwrap();
            apply_yaml_merge_operation(&mut fs, &op).unwrap();
            let second = read_file_as_string(&fs, "dest.yaml").unwrap();
            assert_eq!(first, second);
        }

        #[test]
        fn test_yaml_merge_by_key_updates_bare_uses_step_in_place_on_sha_bump() {
            // Issue #381: Renovate/Dependabot bumps the SHA after `@` on bare
            // `uses:` steps. The step must update in place while preserving
            // consumer-added `with:` fields and leaving a named consumer step
            // using the same action untouched.
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.yaml",
                File::from_string(
                    "steps:\n  - uses: actions/checkout@de0fac2\n    with:\n      persist-credentials: false\n  - name: Test\n    run: make test\n",
                ),
            )
            .unwrap();
            fs.add_file(
                "dest.yaml",
                File::from_string(
                    "steps:\n  - name: Checkout docs\n    uses: actions/checkout@11bd719\n    with:\n      repository: org/docs\n  - uses: actions/checkout@11bd719\n    with:\n      fetch-depth: 0\n  - name: Test\n    run: make test\n",
                ),
            )
            .unwrap();

            let op = YamlMergeOp {
                source: Some("source.yaml".to_string()),
                dest: Some("dest.yaml".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                ..Default::default()
            };

            apply_yaml_merge_operation(&mut fs, &op).unwrap();
            let first = read_file_as_string(&fs, "dest.yaml").unwrap();
            let parsed: YamlValue = serde_yaml::from_str(&first).unwrap();
            let steps = parsed["steps"].as_sequence().unwrap();

            assert_eq!(steps.len(), 3, "bare step must update in place, not append");
            assert_eq!(
                steps[0]["name"],
                YamlValue::String("Checkout docs".to_string())
            );
            assert_eq!(
                steps[0]["uses"],
                YamlValue::String("actions/checkout@11bd719".to_string())
            );
            assert_eq!(
                steps[1]["uses"],
                YamlValue::String("actions/checkout@de0fac2".to_string())
            );
            assert_eq!(
                steps[1]["with"]["persist-credentials"],
                YamlValue::Bool(false)
            );
            assert_eq!(steps[1]["with"]["fetch-depth"], YamlValue::Number(0.into()));
            assert_eq!(steps[2]["name"], YamlValue::String("Test".to_string()));

            // Re-apply must be a fixed point.
            apply_yaml_merge_operation(&mut fs, &op).unwrap();
            let second = read_file_as_string(&fs, "dest.yaml").unwrap();
            assert_eq!(first, second);
        }
    }

    mod merge_values_direct_tests {
        use super::*;

        #[test]
        fn test_merge_yaml_values_mapping_source_not_mapping() {
            // Direct test of merge_yaml_values when target is mapping but source is not
            let mut target: YamlValue =
                serde_yaml::from_str("key: value\nnested:\n  a: 1").unwrap();
            let source: YamlValue = serde_yaml::from_str("- item1\n- item2").unwrap();

            merge_yaml_values(
                &mut target,
                &source,
                &YamlMergeContext {
                    mode: ArrayMergeMode::Replace,
                    position: InsertPosition::End,
                    array_key: None,
                    path: "root".to_string(),
                    src_file: "src.yaml",
                    dst_file: "dst.yaml",
                },
            );

            // Target mapping should be replaced by source sequence
            assert!(target.is_sequence());
        }

        #[test]
        fn test_merge_yaml_values_sequence_source_not_sequence() {
            // Direct test when target is sequence but source is not
            let mut target: YamlValue = serde_yaml::from_str("- a\n- b\n- c").unwrap();
            let source: YamlValue = serde_yaml::from_str("replacement: value").unwrap();

            merge_yaml_values(
                &mut target,
                &source,
                &YamlMergeContext {
                    mode: ArrayMergeMode::Replace,
                    position: InsertPosition::End,
                    array_key: None,
                    path: "root".to_string(),
                    src_file: "src.yaml",
                    dst_file: "dst.yaml",
                },
            );

            // Target sequence should be replaced by source mapping
            assert!(target.is_mapping());
        }

        #[test]
        fn test_merge_yaml_values_scalar_overwrite() {
            // Direct test of scalar overwrite path
            let mut target = YamlValue::String("original".to_string());
            let source = YamlValue::Number(42.into());

            merge_yaml_values(
                &mut target,
                &source,
                &YamlMergeContext {
                    mode: ArrayMergeMode::Replace,
                    position: InsertPosition::End,
                    array_key: None,
                    path: "field".to_string(),
                    src_file: "src.yaml",
                    dst_file: "dst.yaml",
                },
            );

            assert_eq!(target, YamlValue::Number(42.into()));
        }

        #[test]
        fn test_merge_yaml_values_null_overwrite() {
            let mut target = YamlValue::String("value".to_string());
            let source = YamlValue::Null;

            merge_yaml_values(
                &mut target,
                &source,
                &YamlMergeContext {
                    mode: ArrayMergeMode::Replace,
                    position: InsertPosition::End,
                    array_key: None,
                    path: "field".to_string(),
                    src_file: "src.yaml",
                    dst_file: "dst.yaml",
                },
            );

            assert!(target.is_null());
        }

        #[test]
        fn test_merge_yaml_values_bool_overwrite() {
            let mut target = YamlValue::Bool(false);
            let source = YamlValue::Bool(true);

            merge_yaml_values(
                &mut target,
                &source,
                &YamlMergeContext {
                    mode: ArrayMergeMode::Replace,
                    position: InsertPosition::End,
                    array_key: None,
                    path: "field".to_string(),
                    src_file: "src.yaml",
                    dst_file: "dst.yaml",
                },
            );

            assert_eq!(target, YamlValue::Bool(true));
        }

        #[test]
        fn test_merge_yaml_values_empty_path_string() {
            // Test with empty path string for root-level merge
            let mut target: YamlValue = serde_yaml::from_str("a: 1").unwrap();
            let source: YamlValue = serde_yaml::from_str("b: 2").unwrap();

            merge_yaml_values(
                &mut target,
                &source,
                &YamlMergeContext {
                    mode: ArrayMergeMode::Replace,
                    position: InsertPosition::End,
                    array_key: None,
                    path: "".to_string(),
                    src_file: "src.yaml",
                    dst_file: "dst.yaml",
                },
            );

            let mapping = target.as_mapping().unwrap();
            assert_eq!(mapping.len(), 2);
        }

        #[test]
        fn test_yaml_merge_append_position_start() {
            // Source items should prepend when position=Start
            let mut target: YamlValue = serde_yaml::from_str("- a\n- b").unwrap();
            let source: YamlValue = serde_yaml::from_str("- x\n- y").unwrap();

            merge_yaml_values(
                &mut target,
                &source,
                &YamlMergeContext {
                    mode: ArrayMergeMode::Append,
                    position: InsertPosition::Start,
                    array_key: None,
                    path: "".to_string(),
                    src_file: "src.yaml",
                    dst_file: "dst.yaml",
                },
            );

            let seq = target.as_sequence().unwrap();
            assert_eq!(seq.len(), 4);
            assert_eq!(seq[0], YamlValue::String("x".to_string()));
            assert_eq!(seq[1], YamlValue::String("y".to_string()));
            assert_eq!(seq[2], YamlValue::String("a".to_string()));
            assert_eq!(seq[3], YamlValue::String("b".to_string()));
        }

        #[test]
        fn test_yaml_merge_append_unique_position_start() {
            // Unique items should prepend when position=Start, no duplication
            let mut target: YamlValue = serde_yaml::from_str("- a\n- b\n- c").unwrap();
            let source: YamlValue = serde_yaml::from_str("- x\n- b\n- y").unwrap();

            merge_yaml_values(
                &mut target,
                &source,
                &YamlMergeContext {
                    mode: ArrayMergeMode::AppendUnique,
                    position: InsertPosition::Start,
                    array_key: None,
                    path: "".to_string(),
                    src_file: "src.yaml",
                    dst_file: "dst.yaml",
                },
            );

            let seq = target.as_sequence().unwrap();
            // x and y are unique (b is duplicate), so prepended
            assert_eq!(seq.len(), 5);
            assert_eq!(seq[0], YamlValue::String("x".to_string()));
            assert_eq!(seq[1], YamlValue::String("y".to_string()));
            assert_eq!(seq[2], YamlValue::String("a".to_string()));
            assert_eq!(seq[3], YamlValue::String("b".to_string()));
            assert_eq!(seq[4], YamlValue::String("c".to_string()));
        }
    }
}
