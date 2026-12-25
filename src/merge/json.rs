//! JSON merge operations
//!
//! This module provides functionality for merging JSON documents with support
//! for path navigation and recursive deep merging.
//!
//! ## Features
//!
//! - Deep merging of JSON objects with recursive descent
//! - Array handling with append or replace modes
//! - Path-based targeting to merge at specific locations
//!
//! ## Example
//!
//! ```ignore
//! use common_repo::merge::apply_json_merge_operation;
//! use common_repo::config::JsonMergeOp;
//! use common_repo::filesystem::MemoryFS;
//!
//! let mut fs = MemoryFS::new();
//! // ... populate fs with source and dest files ...
//! let op = JsonMergeOp { /* ... */ };
//! apply_json_merge_operation(&mut fs, &op)?;
//! ```

use log::warn;
use serde_json::Value as JsonValue;

use super::keyed::{merge_vec_by_key, KeyedItems, MergeSite};
use super::{read_file_as_string, read_file_as_string_optional, write_string_to_file, PathSegment};
use crate::config::{ArrayMergeMode, InsertPosition, JsonMergeOp};
use crate::error::{Error, Result};
use crate::filesystem::MemoryFS;

#[cfg(test)]
use super::ensure_trailing_newline;
#[cfg(test)]
use crate::filesystem::File;

/// Navigate to a specific path within a JSON value, creating intermediate
/// structures as needed.
///
/// Supports both object and array navigation. For objects, uses string keys;
/// for arrays, uses numeric indices. Creates missing intermediate structures
/// automatically.
///
/// # Arguments
///
/// * `value` - The root JSON value to navigate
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
pub fn navigate_json_value<'a>(
    value: &'a mut JsonValue,
    path: &[PathSegment],
) -> Result<&'a mut JsonValue> {
    let mut current = value;
    for segment in path {
        match segment {
            PathSegment::Key(key) => {
                if !current.is_object() && !current.is_null() {
                    return Err(Error::Merge {
                        operation: "json merge".to_string(),
                        message: format!("Expected object while navigating to '{}'", key),
                    });
                }

                if current.is_null() {
                    *current = JsonValue::Object(serde_json::Map::new());
                }

                let map = current.as_object_mut().unwrap();
                current = map
                    .entry(key.clone())
                    .or_insert(JsonValue::Object(serde_json::Map::new()));
            }
            PathSegment::Index(idx) => {
                if !current.is_array() && !current.is_null() {
                    return Err(Error::Merge {
                        operation: "json merge".to_string(),
                        message: format!("Expected array while navigating to index {}", idx),
                    });
                }

                if current.is_null() {
                    *current = JsonValue::Array(Vec::new());
                }

                let array = current.as_array_mut().unwrap();
                while array.len() <= *idx {
                    array.push(JsonValue::Null);
                }
                current = &mut array[*idx];
            }
        }
    }

    Ok(current)
}

/// Return a human-readable name for a JSON value type
fn json_type_name(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "Null",
        JsonValue::Bool(_) => "Bool",
        JsonValue::Number(_) => "Number",
        JsonValue::String(_) => "String",
        JsonValue::Array(_) => "Array",
        JsonValue::Object(_) => "Object",
    }
}

/// Context for a JSON merge operation, carrying diagnostic metadata
/// and collecting warnings emitted during the merge.
pub struct JsonMergeContext<'a> {
    /// Current dot-separated path within the JSON structure
    pub path: String,
    /// Source file name for diagnostic messages
    pub src_file: &'a str,
    /// Destination file name for diagnostic messages
    pub dst_file: &'a str,
    /// Key field for merge_by_key array mode (None auto-detects)
    pub array_key: Option<String>,
    /// Warnings collected during the merge (type mismatches, etc.)
    pub warnings: Vec<String>,
}

impl<'a> JsonMergeContext<'a> {
    /// Create a new context for a merge between the given files.
    pub fn new(src_file: &'a str, dst_file: &'a str) -> Self {
        Self {
            path: String::new(),
            src_file,
            dst_file,
            array_key: None,
            warnings: Vec::new(),
        }
    }

    fn child_path(&self, key: &str) -> String {
        if self.path.is_empty() {
            key.to_string()
        } else {
            format!("{}.{}", self.path, key)
        }
    }

    fn display_path(&self) -> &str {
        if self.path.is_empty() {
            "<root>"
        } else {
            &self.path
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

/// Recursively merge source JSON value into target
///
/// Handles different JSON types appropriately:
/// - Objects: Recursively merge keys, with source values taking precedence for conflicts
/// - Arrays: Append, replace, or append-unique based on `ArrayMergeMode`, with position control
/// - Scalars: Source always wins (ScalarOverwrite rule)
///
/// When a type mismatch occurs (e.g., merging an object into an array), the
/// source value replaces the target and a warning is recorded per the
/// `TypeMismatchReplace` rule in the merge spec.
///
/// # Arguments
///
/// * `target` - The target value to merge into (modified in place)
/// * `source` - The source value to merge from
/// * `mode` - How to handle array merging (Append, Replace, or AppendUnique)
/// * `position` - Where to insert array items (start, end, or anchored after/before a key)
/// * `ctx` - Merge context carrying path, file names, and warning collector
pub fn merge_json_values(
    target: &mut JsonValue,
    source: &JsonValue,
    mode: ArrayMergeMode,
    position: &InsertPosition,
    ctx: &mut JsonMergeContext<'_>,
) {
    match target {
        JsonValue::Object(target_map) => {
            if let JsonValue::Object(source_map) = source {
                for (key, value) in source_map {
                    let new_path = ctx.child_path(key);

                    if let Some(existing) = target_map.get_mut(key) {
                        if existing.is_object() && value.is_object() {
                            let saved_path = std::mem::replace(&mut ctx.path, new_path);
                            merge_json_values(existing, value, mode, position, ctx);
                            ctx.path = saved_path;
                        } else if let Some(source_array) = value.as_array() {
                            if let Some(target_array) = existing.as_array_mut() {
                                match mode {
                                    ArrayMergeMode::Append => match position {
                                        InsertPosition::Start => {
                                            let mut new_array = source_array.clone();
                                            new_array.append(target_array);
                                            *target_array = new_array;
                                        }
                                        InsertPosition::End
                                        | InsertPosition::After(_)
                                        | InsertPosition::Before(_) => {
                                            target_array.extend(source_array.iter().cloned());
                                        }
                                    },
                                    ArrayMergeMode::Replace => {
                                        *existing = JsonValue::Array(source_array.clone());
                                    }
                                    ArrayMergeMode::AppendUnique => {
                                        let unique_items: Vec<_> = source_array
                                            .iter()
                                            .filter(|item| !target_array.contains(item))
                                            .cloned()
                                            .collect();
                                        match position {
                                            InsertPosition::Start => {
                                                let mut new_array = unique_items;
                                                new_array.append(target_array);
                                                *target_array = new_array;
                                            }
                                            InsertPosition::End
                                            | InsertPosition::After(_)
                                            | InsertPosition::Before(_) => {
                                                target_array.extend(unique_items);
                                            }
                                        }
                                    }
                                    ArrayMergeMode::MergeByKey => {
                                        let site = MergeSite {
                                            path: &new_path,
                                            src_file: ctx.src_file,
                                            dst_file: ctx.dst_file,
                                        };
                                        // The closure owns copies of the
                                        // merge settings so matched items
                                        // deep-merge with them (#372);
                                        // warnings inside an item are
                                        // logged by `merge_json_values`
                                        // itself.
                                        let (item_mode, item_position) = (mode, position.clone());
                                        let item_key = ctx.array_key.clone();
                                        let item_path = new_path.clone();
                                        let item_src = ctx.src_file;
                                        let item_dst = ctx.dst_file;
                                        merge_vec_by_key(
                                            &JsonItems,
                                            target_array,
                                            source_array,
                                            ctx.array_key.as_deref(),
                                            position,
                                            &site,
                                            |dest, source| {
                                                let mut item_ctx =
                                                    JsonMergeContext::new(item_src, item_dst);
                                                item_ctx.path = item_path.clone();
                                                item_ctx.array_key = item_key.clone();
                                                merge_json_values(
                                                    dest,
                                                    source,
                                                    item_mode,
                                                    &item_position,
                                                    &mut item_ctx,
                                                );
                                            },
                                        );
                                    }
                                }
                            } else {
                                let msg =
                                    format!(
                                    "{} -> {}: Type mismatch at path '{}': replacing {} with Array",
                                    ctx.src_file, ctx.dst_file, new_path, json_type_name(existing)
                                );
                                warn!("{}", msg);
                                ctx.warnings.push(msg);
                                *existing = JsonValue::Array(source_array.clone());
                            }
                        } else if existing != value {
                            // An equal value is a no-op, not an overwrite
                            // (#392); only a real change replaces the
                            // destination value.
                            // Check for type mismatch before scalar overwrite
                            if existing.is_array() && !value.is_array() {
                                let msg =
                                    format!(
                                    "{} -> {}: Type mismatch at path '{}': replacing Array with {}",
                                    ctx.src_file, ctx.dst_file, new_path, json_type_name(value)
                                );
                                warn!("{}", msg);
                                ctx.warnings.push(msg);
                            }
                            // Scalars: source always wins
                            *existing = value.clone();
                        }
                    } else {
                        target_map.insert(key.clone(), value.clone());
                    }
                }
            } else {
                let msg = format!(
                    "{} -> {}: Type mismatch at path '{}': replacing Object with {}",
                    ctx.src_file,
                    ctx.dst_file,
                    ctx.display_path(),
                    json_type_name(source)
                );
                warn!("{}", msg);
                ctx.warnings.push(msg);
                *target = source.clone();
            }
        }
        JsonValue::Array(target_array) => {
            if let JsonValue::Array(source_array) = source {
                match mode {
                    ArrayMergeMode::Append => match position {
                        InsertPosition::Start => {
                            let mut new_array = source_array.clone();
                            new_array.append(target_array);
                            *target_array = new_array;
                        }
                        InsertPosition::End
                        | InsertPosition::After(_)
                        | InsertPosition::Before(_) => {
                            target_array.extend(source_array.clone());
                        }
                    },
                    ArrayMergeMode::Replace => {
                        *target = JsonValue::Array(source_array.clone());
                    }
                    ArrayMergeMode::AppendUnique => {
                        let unique_items: Vec<_> = source_array
                            .iter()
                            .filter(|item| !target_array.contains(item))
                            .cloned()
                            .collect();
                        match position {
                            InsertPosition::Start => {
                                let mut new_array = unique_items;
                                new_array.append(target_array);
                                *target_array = new_array;
                            }
                            InsertPosition::End
                            | InsertPosition::After(_)
                            | InsertPosition::Before(_) => {
                                target_array.extend(unique_items);
                            }
                        }
                    }
                    ArrayMergeMode::MergeByKey => {
                        let (item_mode, item_position) = (mode, position.clone());
                        let item_key = ctx.array_key.clone();
                        let item_path = ctx.path.clone();
                        let item_src = ctx.src_file;
                        let item_dst = ctx.dst_file;
                        merge_vec_by_key(
                            &JsonItems,
                            target_array,
                            source_array,
                            ctx.array_key.as_deref(),
                            position,
                            &ctx.site(),
                            |dest, source| {
                                let mut item_ctx = JsonMergeContext::new(item_src, item_dst);
                                item_ctx.path = item_path.clone();
                                item_ctx.array_key = item_key.clone();
                                merge_json_values(
                                    dest,
                                    source,
                                    item_mode,
                                    &item_position,
                                    &mut item_ctx,
                                );
                            },
                        );
                    }
                }
            } else {
                let msg = format!(
                    "{} -> {}: Type mismatch at path '{}': replacing Array with {}",
                    ctx.src_file,
                    ctx.dst_file,
                    ctx.display_path(),
                    json_type_name(source)
                );
                warn!("{}", msg);
                ctx.warnings.push(msg);
                *target = source.clone();
            }
        }
        _ => *target = source.clone(),
    }
}

/// JSON array items for the shared keyed merge: key fields are scalar
/// object members and items compare by value. A matched pair deep-merges
/// through [`merge_json_values`] with the operator's settings (passed as a
/// closure by the caller) so consumer-added members inside the item survive
/// the apply (issue #372).
struct JsonItems;

impl KeyedItems for JsonItems {
    type Item = JsonValue;
    type Key = JsonValue;

    fn key_value(&self, item: &JsonValue, field: &str) -> Option<JsonValue> {
        item.as_object()?
            .get(field)
            .filter(|v| !v.is_array() && !v.is_object())
            .cloned()
    }

    fn items_equal(&self, a: &JsonValue, b: &JsonValue) -> bool {
        a == b
    }

    fn key_text(&self, key: &JsonValue) -> String {
        match key {
            JsonValue::String(s) => s.clone(),
            other => other.to_string(),
        }
    }

    fn key_str<'a>(&self, key: &'a JsonValue) -> Option<&'a str> {
        key.as_str()
    }
}

/// Apply a JSON merge operation to the filesystem
///
/// Reads the source and destination JSON files, merges them according to the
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
/// - Source or destination JSON is invalid
/// - Path navigation fails
/// - Result cannot be serialized
pub fn apply_json_merge_operation(fs: &mut MemoryFS, op: &JsonMergeOp) -> Result<()> {
    op.validate()?;
    let source_path = op.get_source().expect("source validated");
    let dest_path = op.get_dest().expect("dest validated");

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
    let dest_content = dest_read.unwrap_or_else(|| "{}".to_string());

    let mut dest_value: JsonValue = if dest_content.trim().is_empty() {
        JsonValue::Object(serde_json::Map::new())
    } else {
        serde_json::from_str(&dest_content).map_err(|err| Error::Merge {
            operation: "json merge".to_string(),
            message: format!("Failed to parse destination JSON '{}': {}", dest_path, err),
        })?
    };
    let before_merge = dest_value.clone();
    let source_value: JsonValue =
        serde_json::from_str(&source_content).map_err(|err| Error::Merge {
            operation: "json merge".to_string(),
            message: format!("Failed to parse source JSON: {}", err),
        })?;

    let path = super::parse_path(op.path.as_deref().unwrap_or(""));
    let target = navigate_json_value(&mut dest_value, &path)?;
    let mode = op.array_mode;
    let mut ctx = JsonMergeContext::new(source_path, dest_path);
    ctx.array_key = op.key.clone();
    merge_json_values(target, &source_value, mode, &op.position, &mut ctx);

    // A merge that leaves the parsed destination unchanged leaves its bytes
    // alone: the writer has fixed indentation and expansion rules, so
    // re-serializing would rewrite a file whose content did not change
    // (#376). A missing destination is created even when the merge adds
    // nothing (AutoCreateDestination).
    if dest_existed && dest_value == before_merge {
        return Ok(());
    }

    let serialized = serde_json::to_string_pretty(&dest_value).map_err(|err| Error::Merge {
        operation: "json merge".to_string(),
        message: format!("Failed to serialize JSON: {}", err),
    })?;

    write_string_to_file(fs, dest_path, serialized)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper to call merge_json_values with default file/path context for tests
    /// that do not need to inspect warnings.
    fn merge_json_values_simple(
        target: &mut JsonValue,
        source: &JsonValue,
        mode: ArrayMergeMode,
        position: InsertPosition,
    ) {
        let mut ctx = JsonMergeContext::new("source.json", "dest.json");
        merge_json_values(target, source, mode, &position, &mut ctx);
    }

    mod navigate_json_value_tests {
        use super::*;
        use crate::merge::parse_path;

        #[test]
        fn test_navigate_to_nested_key() {
            let mut value: JsonValue = serde_json::from_str(r#"{"foo":{"bar":1}}"#).unwrap();
            let path = parse_path("foo.bar");
            let target = navigate_json_value(&mut value, &path).unwrap();
            assert_eq!(target, &JsonValue::Number(1.into()));
        }

        #[test]
        fn test_navigate_creates_missing_path() {
            let mut value = JsonValue::Null;
            let path = parse_path("foo.bar");
            let target = navigate_json_value(&mut value, &path).unwrap();
            // Should have created the path and returned an empty object
            assert!(target.is_object());
        }

        #[test]
        fn test_navigate_to_array_index() {
            let mut value: JsonValue = serde_json::from_str(r#"{"items":["a","b"]}"#).unwrap();
            let path = parse_path("items[1]");
            let target = navigate_json_value(&mut value, &path).unwrap();
            assert_eq!(target, &JsonValue::String("b".to_string()));
        }

        #[test]
        fn test_navigate_type_error() {
            let mut value: JsonValue = serde_json::from_str(r#"{"foo":42}"#).unwrap();
            let path = parse_path("foo.bar");
            let result = navigate_json_value(&mut value, &path);
            assert!(result.is_err());
        }
    }

    mod json_merge_integration_tests {
        use super::*;

        #[test]
        fn test_json_merge_at_root() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.json",
                File::from_string(r#"{"new_key": "new_value", "existing_key": "updated"}"#),
            )
            .unwrap();
            fs.add_file(
                "dest.json",
                File::from_string(r#"{"existing_key": "original", "other": "data"}"#),
            )
            .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                ..Default::default()
            };

            apply_json_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();

            assert_eq!(
                parsed.get("new_key").unwrap(),
                &JsonValue::String("new_value".to_string())
            );
            assert_eq!(
                parsed.get("existing_key").unwrap(),
                &JsonValue::String("updated".to_string())
            );
            assert_eq!(
                parsed.get("other").unwrap(),
                &JsonValue::String("data".to_string())
            );
        }

        #[test]
        fn test_json_merge_at_path() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.json",
                File::from_string(r#"{"timeout": 30, "retries": 3}"#),
            )
            .unwrap();
            fs.add_file(
                "dest.json",
                File::from_string(r#"{"database": {"host": "localhost", "port": 5432}}"#),
            )
            .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                path: Some("database.connection".to_string()),
                ..Default::default()
            };

            apply_json_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();

            // Original keys preserved
            assert_eq!(
                parsed["database"]["host"],
                JsonValue::String("localhost".to_string())
            );
            // New nested path created
            assert_eq!(
                parsed["database"]["connection"]["timeout"],
                JsonValue::Number(30.into())
            );
        }

        #[test]
        fn test_json_merge_creates_dest_if_missing() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.json", File::from_string(r#"{"key": "value"}"#))
                .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("new_dest.json".to_string()),
                ..Default::default()
            };

            apply_json_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "new_dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();
            assert_eq!(parsed["key"], JsonValue::String("value".to_string()));
        }

        #[test]
        fn test_json_merge_empty_source_still_creates_missing_dest() {
            // AutoCreateDestination: even an empty source must produce the
            // destination file; the no-op skip only applies to a destination
            // that already exists (#376 review).
            let mut fs = MemoryFS::new();
            fs.add_file("empty.json", File::from_string("{}")).unwrap();

            let op = JsonMergeOp {
                source: Some("empty.json".to_string()),
                dest: Some("new_dest.json".to_string()),
                ..Default::default()
            };

            apply_json_merge_operation(&mut fs, &op).unwrap();

            assert!(
                fs.exists("new_dest.json"),
                "empty source must still create the missing destination"
            );
        }

        #[test]
        fn test_json_merge_array_append() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.json", File::from_string(r#"{"items": ["x", "y"]}"#))
                .unwrap();
            fs.add_file("dest.json", File::from_string(r#"{"items": ["a", "b"]}"#))
                .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                array_mode: ArrayMergeMode::Append,
                ..Default::default()
            };

            apply_json_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();
            let items = parsed["items"].as_array().unwrap();
            assert_eq!(items.len(), 4);
        }

        #[test]
        fn test_json_merge_array_replace() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.json", File::from_string(r#"{"items": ["x", "y"]}"#))
                .unwrap();
            fs.add_file(
                "dest.json",
                File::from_string(r#"{"items": ["a", "b", "c"]}"#),
            )
            .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                ..Default::default()
            };

            apply_json_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();
            let items = parsed["items"].as_array().unwrap();
            assert_eq!(items.len(), 2);
        }

        #[test]
        fn test_json_merge_nested_objects() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.json",
                File::from_string(r#"{"config": {"nested": {"deep": "value"}}}"#),
            )
            .unwrap();
            fs.add_file(
                "dest.json",
                File::from_string(r#"{"config": {"existing": "data"}}"#),
            )
            .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                ..Default::default()
            };

            apply_json_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();

            // Both existing and new data should be present
            assert_eq!(
                parsed["config"]["existing"],
                JsonValue::String("data".to_string())
            );
            assert_eq!(
                parsed["config"]["nested"]["deep"],
                JsonValue::String("value".to_string())
            );
        }

        #[test]
        fn test_json_auto_merge_missing_source_and_dest_skips() {
            let mut fs = MemoryFS::new();

            let op = JsonMergeOp {
                auto_merge: Some("package.json".to_string()),
                ..Default::default()
            };

            let result = apply_json_merge_operation(&mut fs, &op);
            assert!(
                result.is_ok(),
                "auto-merge with missing files should skip, not error"
            );
            assert!(!fs.exists("package.json"));
        }
    }

    mod deep_merging_tests {
        use super::*;

        #[test]
        fn test_deep_merge_multiple_levels() {
            let mut target: JsonValue =
                serde_json::from_str(r#"{"a": {"b": {"c": {"d": 1}}, "e": 2}}"#).unwrap();
            let source: JsonValue =
                serde_json::from_str(r#"{"a": {"b": {"c": {"f": 3}}, "g": 4}}"#).unwrap();

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            // Original value preserved
            assert_eq!(target["a"]["b"]["c"]["d"], JsonValue::Number(1.into()));
            assert_eq!(target["a"]["e"], JsonValue::Number(2.into()));
            // New values merged
            assert_eq!(target["a"]["b"]["c"]["f"], JsonValue::Number(3.into()));
            assert_eq!(target["a"]["g"], JsonValue::Number(4.into()));
        }

        #[test]
        fn test_deep_merge_preserves_sibling_keys() {
            let mut target: JsonValue = serde_json::from_str(
                r#"{"level1": {"keep": "original", "modify": {"old": "value"}}}"#,
            )
            .unwrap();
            let source: JsonValue =
                serde_json::from_str(r#"{"level1": {"modify": {"new": "data"}}}"#).unwrap();

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            assert_eq!(
                target["level1"]["keep"],
                JsonValue::String("original".to_string())
            );
            assert_eq!(
                target["level1"]["modify"]["old"],
                JsonValue::String("value".to_string())
            );
            assert_eq!(
                target["level1"]["modify"]["new"],
                JsonValue::String("data".to_string())
            );
        }

        #[test]
        fn test_deep_merge_array_inside_nested_objects() {
            let mut target: JsonValue =
                serde_json::from_str(r#"{"config": {"items": [1, 2, 3]}}"#).unwrap();
            let source: JsonValue =
                serde_json::from_str(r#"{"config": {"items": [4, 5]}}"#).unwrap();

            // With append=true
            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Append,
                InsertPosition::End,
            );

            let items = target["config"]["items"].as_array().unwrap();
            assert_eq!(items.len(), 5);
            assert_eq!(items[0], JsonValue::Number(1.into()));
            assert_eq!(items[4], JsonValue::Number(5.into()));
        }

        #[test]
        fn test_deep_merge_empty_objects() {
            let mut target: JsonValue = serde_json::from_str(r#"{"a": {"b": {}}}"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"{"a": {"b": {"c": 1}}}"#).unwrap();

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            assert_eq!(target["a"]["b"]["c"], JsonValue::Number(1.into()));
        }

        #[test]
        fn test_deep_merge_with_null_values() {
            let mut target: JsonValue =
                serde_json::from_str(r#"{"a": null, "b": {"c": 1}}"#).unwrap();
            let source: JsonValue =
                serde_json::from_str(r#"{"a": {"nested": "value"}, "b": null}"#).unwrap();

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            // Source overrides target with non-object values
            assert_eq!(
                target["a"]["nested"],
                JsonValue::String("value".to_string())
            );
            assert!(target["b"].is_null());
        }
    }

    mod type_conflict_tests {
        use super::*;

        #[test]
        fn test_type_conflict_object_replaces_scalar() {
            let mut target: JsonValue = serde_json::from_str(r#"{"key": "string_value"}"#).unwrap();
            let source: JsonValue =
                serde_json::from_str(r#"{"key": {"nested": "object"}}"#).unwrap();

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            assert!(target["key"].is_object());
            assert_eq!(
                target["key"]["nested"],
                JsonValue::String("object".to_string())
            );
        }

        #[test]
        fn test_type_conflict_scalar_replaces_object() {
            let mut target: JsonValue =
                serde_json::from_str(r#"{"key": {"nested": "object"}}"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"{"key": "new_string"}"#).unwrap();

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            assert_eq!(target["key"], JsonValue::String("new_string".to_string()));
        }

        #[test]
        fn test_type_conflict_array_replaces_scalar_without_append() {
            let mut target: JsonValue = serde_json::from_str(r#"{"items": "not_array"}"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"{"items": [1, 2, 3]}"#).unwrap();

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            assert!(target["items"].is_array());
            assert_eq!(target["items"].as_array().unwrap().len(), 3);
        }

        #[test]
        fn test_type_conflict_array_vs_scalar_source_wins() {
            let mut target: JsonValue = serde_json::from_str(r#"{"items": "not_array"}"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"{"items": [1, 2, 3]}"#).unwrap();

            // Type mismatch: source array wins regardless of mode
            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Append,
                InsertPosition::End,
            );

            assert!(target["items"].is_array());
            assert_eq!(target["items"].as_array().unwrap().len(), 3);
        }

        #[test]
        fn test_type_conflict_scalar_replaces_array_without_append() {
            let mut target: JsonValue = serde_json::from_str(r#"{"items": [1, 2, 3]}"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"{"items": "now_a_string"}"#).unwrap();

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            assert_eq!(
                target["items"],
                JsonValue::String("now_a_string".to_string())
            );
        }

        #[test]
        fn test_type_conflict_scalar_overwrites_array() {
            let mut target: JsonValue = serde_json::from_str(r#"{"items": [1, 2, 3]}"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"{"items": "now_a_string"}"#).unwrap();

            // Scalars: source always wins regardless of mode
            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Append,
                InsertPosition::End,
            );

            assert_eq!(
                target["items"],
                JsonValue::String("now_a_string".to_string())
            );
        }

        #[test]
        fn test_source_object_replaces_target_completely() {
            let mut target: JsonValue = serde_json::from_str(r#"[1, 2, 3]"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"{"new": "object"}"#).unwrap();

            // Top-level replacement: array target, object source
            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            assert!(target.is_object());
            assert_eq!(target["new"], JsonValue::String("object".to_string()));
        }

        #[test]
        fn test_source_array_replaces_target_object() {
            let mut target: JsonValue = serde_json::from_str(r#"{"key": "value"}"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"[1, 2, 3]"#).unwrap();

            // Top-level: object target, array source -> line 152-154 in Object arm
            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            assert!(target.is_array());
            assert_eq!(target.as_array().unwrap().len(), 3);
        }
    }

    mod type_mismatch_warning_tests {
        use super::*;

        #[test]
        fn test_type_mismatch_object_into_array_emits_warning() {
            let mut target: JsonValue = serde_json::from_str(r#"[1, 2, 3]"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"{"key": "value"}"#).unwrap();
            let mut ctx = JsonMergeContext::new("source.json", "dest.json");

            merge_json_values(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                &InsertPosition::End,
                &mut ctx,
            );

            // Source wins on type mismatch
            assert!(target.is_object());
            assert_eq!(target["key"], JsonValue::String("value".to_string()));

            // A warning should have been emitted about the type mismatch
            assert_eq!(ctx.warnings.len(), 1);
            assert!(ctx.warnings[0].contains("Type mismatch"));
            assert!(ctx.warnings[0].contains("Array"));
            assert!(ctx.warnings[0].contains("Object"));
        }

        #[test]
        fn test_type_mismatch_array_into_object_emits_warning() {
            let mut target: JsonValue = serde_json::from_str(r#"{"key": "value"}"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"[1, 2, 3]"#).unwrap();
            let mut ctx = JsonMergeContext::new("source.json", "dest.json");

            merge_json_values(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                &InsertPosition::End,
                &mut ctx,
            );

            // Source wins on type mismatch
            assert!(target.is_array());

            // A warning should have been emitted
            assert_eq!(ctx.warnings.len(), 1);
            assert!(ctx.warnings[0].contains("Type mismatch"));
            assert!(ctx.warnings[0].contains("Object"));
            assert!(ctx.warnings[0].contains("Array"));
        }

        #[test]
        fn test_type_mismatch_nested_key_emits_warning_with_path() {
            let mut target: JsonValue = serde_json::from_str(r#"{"items": [1, 2, 3]}"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"{"items": "now_a_string"}"#).unwrap();
            let mut ctx = JsonMergeContext::new("source.json", "dest.json");

            merge_json_values(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                &InsertPosition::End,
                &mut ctx,
            );

            assert_eq!(
                target["items"],
                JsonValue::String("now_a_string".to_string())
            );

            assert_eq!(ctx.warnings.len(), 1);
            assert!(ctx.warnings[0].contains("items"));
            assert!(ctx.warnings[0].contains("Type mismatch"));
        }

        #[test]
        fn test_no_warning_for_same_type_merge() {
            let mut target: JsonValue = serde_json::from_str(r#"{"a": {"b": 1}}"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"{"a": {"c": 2}}"#).unwrap();
            let mut ctx = JsonMergeContext::new("source.json", "dest.json");

            merge_json_values(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                &InsertPosition::End,
                &mut ctx,
            );

            assert!(ctx.warnings.is_empty());
        }
    }

    mod error_path_tests {
        use super::*;

        #[test]
        fn test_source_file_not_found() {
            let mut fs = MemoryFS::new();
            fs.add_file("dest.json", File::from_string(r#"{"key": "value"}"#))
                .unwrap();

            let op = JsonMergeOp {
                source: Some("nonexistent.json".to_string()),
                dest: Some("dest.json".to_string()),
                ..Default::default()
            };

            let result = apply_json_merge_operation(&mut fs, &op);
            assert!(result.is_err());
            let err_msg = format!("{}", result.unwrap_err());
            assert!(err_msg.contains("File not found"));
        }

        #[test]
        fn test_json_merge_missing_source_includes_sequential_hint() {
            let mut fs = MemoryFS::new();
            fs.add_file("dest.json", File::from_string("{}")).unwrap();

            let op = JsonMergeOp {
                source: Some("missing.json".to_string()),
                dest: Some("dest.json".to_string()),
                ..Default::default()
            };

            let err_msg = apply_json_merge_operation(&mut fs, &op)
                .unwrap_err()
                .to_string();
            assert!(
                err_msg.contains("renamed or excluded by a preceding operation"),
                "missing-source error should include sequential-context hint, got: {}",
                err_msg
            );
        }

        #[test]
        fn test_invalid_source_json() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.json", File::from_string(r#"{"invalid": json}"#))
                .unwrap();
            fs.add_file("dest.json", File::from_string(r#"{"key": "value"}"#))
                .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                ..Default::default()
            };

            let result = apply_json_merge_operation(&mut fs, &op);
            assert!(result.is_err());
            let err_msg = format!("{}", result.unwrap_err());
            assert!(err_msg.contains("parse source JSON"));
        }

        #[test]
        fn test_invalid_dest_json_returns_error() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.json", File::from_string(r#"{"key": "value"}"#))
                .unwrap();
            let broken_dest = "not valid json\n";
            fs.add_file("dest.json", File::from_string(broken_dest))
                .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                ..Default::default()
            };

            let result = apply_json_merge_operation(&mut fs, &op);
            assert!(result.is_err(), "unparseable destination JSON must error");
            let err_msg = format!("{}", result.unwrap_err());
            assert!(
                err_msg.contains("parse destination JSON") && err_msg.contains("dest.json"),
                "error should name destination JSON path, got: {}",
                err_msg
            );
            assert_eq!(
                read_file_as_string(&fs, "dest.json").unwrap(),
                broken_dest,
                "unparseable destination bytes must be left untouched"
            );
        }

        #[test]
        fn test_empty_dest_json_defaults_to_empty_object() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.json", File::from_string(r#"{"key": "value"}"#))
                .unwrap();
            fs.add_file("dest.json", File::from_string("   \n"))
                .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                ..Default::default()
            };

            let result = apply_json_merge_operation(&mut fs, &op);
            assert!(result.is_ok());

            let content = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&content).unwrap();
            assert_eq!(parsed["key"], JsonValue::String("value".to_string()));
        }

        #[test]
        fn test_navigation_error_key_into_scalar() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.json", File::from_string(r#"{"new": "data"}"#))
                .unwrap();
            fs.add_file("dest.json", File::from_string(r#"{"scalar": 42}"#))
                .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                path: Some("scalar.nested".to_string()),
                ..Default::default()
            };

            let result = apply_json_merge_operation(&mut fs, &op);
            assert!(result.is_err());
            let err_msg = format!("{}", result.unwrap_err());
            assert!(err_msg.contains("Expected object"));
        }

        #[test]
        fn test_navigation_error_index_into_object() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.json", File::from_string(r#"{"new": "data"}"#))
                .unwrap();
            fs.add_file(
                "dest.json",
                File::from_string(r#"{"obj": {"key": "value"}}"#),
            )
            .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                path: Some("obj[0]".to_string()),
                ..Default::default()
            };

            let result = apply_json_merge_operation(&mut fs, &op);
            assert!(result.is_err());
            let err_msg = format!("{}", result.unwrap_err());
            assert!(err_msg.contains("Expected array"));
        }

        #[test]
        fn test_utf8_error_in_source() {
            let mut fs = MemoryFS::new();
            // Add file with invalid UTF-8 bytes
            fs.add_file("source.json", File::new(vec![0xFF, 0xFE, 0x00, 0x01]))
                .unwrap();
            fs.add_file("dest.json", File::from_string(r#"{"key": "value"}"#))
                .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                ..Default::default()
            };

            let result = apply_json_merge_operation(&mut fs, &op);
            assert!(result.is_err());
            let err_msg = format!("{}", result.unwrap_err());
            assert!(err_msg.contains("UTF-8"));
        }

        #[test]
        fn test_utf8_error_in_dest() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.json", File::from_string(r#"{"key": "value"}"#))
                .unwrap();
            // Add dest file with invalid UTF-8 bytes
            fs.add_file("dest.json", File::new(vec![0xFF, 0xFE, 0x00, 0x01]))
                .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                ..Default::default()
            };

            let result = apply_json_merge_operation(&mut fs, &op);
            assert!(result.is_err());
            let err_msg = format!("{}", result.unwrap_err());
            assert!(err_msg.contains("UTF-8"));
        }
    }

    mod array_position_tests {
        use super::*;

        #[test]
        fn test_array_prepend_with_position_start() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.json", File::from_string(r#"{"items": ["x", "y"]}"#))
                .unwrap();
            fs.add_file("dest.json", File::from_string(r#"{"items": ["a", "b"]}"#))
                .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                array_mode: ArrayMergeMode::Append,
                position: InsertPosition::Start,
                ..Default::default()
            };

            apply_json_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();
            let items = parsed["items"].as_array().unwrap();

            // Source items should be at the start
            assert_eq!(items.len(), 4);
            assert_eq!(items[0], JsonValue::String("x".to_string()));
            assert_eq!(items[1], JsonValue::String("y".to_string()));
            assert_eq!(items[2], JsonValue::String("a".to_string()));
            assert_eq!(items[3], JsonValue::String("b".to_string()));
        }

        #[test]
        fn test_array_append_with_position_end() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.json", File::from_string(r#"{"items": ["x", "y"]}"#))
                .unwrap();
            fs.add_file("dest.json", File::from_string(r#"{"items": ["a", "b"]}"#))
                .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                array_mode: ArrayMergeMode::Append,
                position: InsertPosition::End,
                ..Default::default()
            };

            apply_json_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();
            let items = parsed["items"].as_array().unwrap();

            // Source items should be at the end
            assert_eq!(items.len(), 4);
            assert_eq!(items[0], JsonValue::String("a".to_string()));
            assert_eq!(items[1], JsonValue::String("b".to_string()));
            assert_eq!(items[2], JsonValue::String("x".to_string()));
            assert_eq!(items[3], JsonValue::String("y".to_string()));
        }

        #[test]
        fn test_top_level_array_prepend() {
            let mut target: JsonValue = serde_json::from_str(r#"[1, 2, 3]"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"[4, 5]"#).unwrap();

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Append,
                InsertPosition::Start,
            );

            let arr = target.as_array().unwrap();
            assert_eq!(arr.len(), 5);
            assert_eq!(arr[0], JsonValue::Number(4.into()));
            assert_eq!(arr[1], JsonValue::Number(5.into()));
            assert_eq!(arr[2], JsonValue::Number(1.into()));
        }

        #[test]
        fn test_top_level_array_append() {
            let mut target: JsonValue = serde_json::from_str(r#"[1, 2, 3]"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"[4, 5]"#).unwrap();

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Append,
                InsertPosition::End,
            );

            let arr = target.as_array().unwrap();
            assert_eq!(arr.len(), 5);
            assert_eq!(arr[0], JsonValue::Number(1.into()));
            assert_eq!(arr[4], JsonValue::Number(5.into()));
        }

        #[test]
        fn test_position_ignored_when_append_false() {
            let mut fs = MemoryFS::new();
            fs.add_file("source.json", File::from_string(r#"{"items": ["x"]}"#))
                .unwrap();
            fs.add_file("dest.json", File::from_string(r#"{"items": ["a", "b"]}"#))
                .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                position: InsertPosition::Start, // Should be ignored
                ..Default::default()
            };

            apply_json_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();
            let items = parsed["items"].as_array().unwrap();

            // Replace mode: only source items
            assert_eq!(items.len(), 1);
            assert_eq!(items[0], JsonValue::String("x".to_string()));
        }
    }

    mod navigate_edge_case_tests {
        use super::*;
        use crate::merge::parse_path;

        #[test]
        fn test_navigate_extends_array_for_large_index() {
            let mut value: JsonValue = serde_json::from_str(r#"{"arr": [1]}"#).unwrap();
            let path = parse_path("arr[5]");

            {
                let target = navigate_json_value(&mut value, &path).unwrap();
                // Target should be null (auto-created element)
                assert!(target.is_null());
            }

            // Array should have been extended with nulls
            let arr = value["arr"].as_array().unwrap();
            assert_eq!(arr.len(), 6);
            assert!(arr[1].is_null());
            assert!(arr[4].is_null());
        }

        #[test]
        fn test_navigate_creates_array_from_null() {
            let mut value = JsonValue::Null;
            let path = parse_path("[0]");

            {
                let target = navigate_json_value(&mut value, &path).unwrap();
                assert!(target.is_null()); // First element
            }

            assert!(value.is_array());
            assert_eq!(value.as_array().unwrap().len(), 1);
        }

        #[test]
        fn test_navigate_nested_array_path_fails_when_object_at_intermediate() {
            // After key navigation, entry defaults to object, not array
            // So trying to index into that object should fail
            let mut value = JsonValue::Null;
            let path = parse_path("data[0][1]");

            let result = navigate_json_value(&mut value, &path);
            assert!(result.is_err());

            // Verify the structure that was created before failure
            assert!(value.is_object());
            assert!(value["data"].is_object()); // Default is object, not array
        }

        #[test]
        fn test_navigate_mixed_key_and_index_fails_when_object_at_intermediate() {
            // Similar: servers entry defaults to object, not array
            let mut value = JsonValue::Null;
            let path = parse_path("servers[0].host");

            let result = navigate_json_value(&mut value, &path);
            assert!(result.is_err());

            // Verify structure
            assert!(value.is_object());
            assert!(value["servers"].is_object()); // Default is object, not array
        }

        #[test]
        fn test_navigate_array_then_key_succeeds() {
            // Start with [0] to create an array, then navigate into first element
            let mut value = JsonValue::Null;
            let path = parse_path("[0].name");

            {
                let target = navigate_json_value(&mut value, &path).unwrap();
                assert!(target.is_object()); // name entry is an empty object
            }

            assert!(value.is_array());
            assert!(value[0].is_object());
            assert!(value[0]["name"].is_object());
        }

        #[test]
        fn test_navigate_empty_path_returns_root() {
            let mut value: JsonValue = serde_json::from_str(r#"{"key": "value"}"#).unwrap();
            let path: Vec<PathSegment> = Vec::new();

            let target = navigate_json_value(&mut value, &path).unwrap();

            assert!(target.is_object());
            assert_eq!(target["key"], JsonValue::String("value".to_string()));
        }
    }

    mod merge_by_key_tests {
        use super::*;

        #[test]
        fn test_json_merge_by_key_replaces_changed_item() {
            // Issue #370 analog: an edited object must update the matching
            // destination item instead of piling up as a duplicate.
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.json",
                File::from_string(
                    r#"{"steps": [
  {"name": "build", "run": "make build --release"},
  {"uses": "actions/checkout@v4", "with": {"persist-credentials": false}}
]}"#,
                ),
            )
            .unwrap();
            fs.add_file(
                "dest.json",
                File::from_string(
                    r#"{"steps": [
  {"name": "build", "run": "make build"},
  {"uses": "actions/checkout@v4"}
]}"#,
                ),
            )
            .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                ..Default::default()
            };

            apply_json_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();
            let steps = parsed["steps"].as_array().unwrap();
            assert_eq!(steps.len(), 2);
            assert_eq!(
                steps[0]["run"],
                JsonValue::String("make build --release".into())
            );
            assert_eq!(
                steps[1]["with"]["persist-credentials"],
                JsonValue::Bool(false)
            );
        }

        #[test]
        fn test_json_merge_by_key_deep_merges_consumer_fields_inside_matched_item() {
            // Issue #372: a matched item is updated in place, and fields the
            // consumer added inside it survive; source fields win conflicts.
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.json",
                File::from_string(
                    r#"{"steps": [
  {"uses": "actions/checkout@v4", "with": {"persist-credentials": false}}
]}"#,
                ),
            )
            .unwrap();
            fs.add_file(
                "dest.json",
                File::from_string(
                    r#"{"steps": [
  {"uses": "actions/checkout@v4", "with": {"persist-credentials": true, "fetch-depth": 0}}
]}"#,
                ),
            )
            .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                ..Default::default()
            };

            apply_json_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();
            let step = &parsed["steps"][0];
            assert_eq!(step["with"]["persist-credentials"], JsonValue::Bool(false));
            assert_eq!(step["with"]["fetch-depth"], JsonValue::Number(0.into()));
        }

        #[test]
        fn test_json_merge_by_key_updates_bare_uses_in_place_on_sha_bump() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.json",
                File::from_string(
                    r#"{"steps": [{"uses": "actions/checkout@de0fac2", "with": {"persist-credentials": false}}]}"#,
                ),
            )
            .unwrap();
            fs.add_file(
                "dest.json",
                File::from_string(
                    r#"{"steps": [{"uses": "actions/checkout@11bd719", "with": {"fetch-depth": 0}}]}"#,
                ),
            )
            .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                ..Default::default()
            };

            apply_json_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();
            let steps = parsed["steps"].as_array().unwrap();
            assert_eq!(steps.len(), 1);
            assert_eq!(
                steps[0]["uses"],
                JsonValue::String("actions/checkout@de0fac2".to_string())
            );
            assert_eq!(
                steps[0]["with"]["persist-credentials"],
                JsonValue::Bool(false)
            );
            assert_eq!(steps[0]["with"]["fetch-depth"], JsonValue::Number(0.into()));
        }

        #[test]
        fn test_json_merge_by_key_explicit_key_and_keyless_fallback() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.json",
                File::from_string(
                    r#"{"members": [
  {"email": "a@example.com", "role": "admin"},
  "plain-string"
]}"#,
                ),
            )
            .unwrap();
            fs.add_file(
                "dest.json",
                File::from_string(
                    r#"{"members": [
  {"email": "a@example.com", "role": "viewer"},
  "plain-string"
]}"#,
                ),
            )
            .unwrap();

            let op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                key: Some("email".to_string()),
                ..Default::default()
            };

            apply_json_merge_operation(&mut fs, &op).unwrap();

            let result = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();
            let members = parsed["members"].as_array().unwrap();
            assert_eq!(members.len(), 2);
            assert_eq!(members[0]["role"], JsonValue::String("admin".into()));
            // Keyless string item deduped by equality, not duplicated.
            assert_eq!(members[1], JsonValue::String("plain-string".into()));
        }

        #[test]
        fn test_json_merge_by_key_position_after_and_before() {
            let mut fs = MemoryFS::new();
            fs.add_file(
                "source.json",
                File::from_string(r#"{"steps": [{"name": "mise", "run": "mise install"}]}"#),
            )
            .unwrap();
            fs.add_file(
                "dest.json",
                File::from_string(
                    r#"{"steps": [{"name": "checkout", "run": "git checkout"}, {"name": "lint", "run": "cargo clippy"}]}"#,
                ),
            )
            .unwrap();

            let after_op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                position: InsertPosition::After("checkout".to_string()),
                ..Default::default()
            };
            apply_json_merge_operation(&mut fs, &after_op).unwrap();

            let result = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();
            let steps = parsed["steps"].as_array().unwrap();
            assert_eq!(steps.len(), 3);
            assert_eq!(steps[0]["name"], JsonValue::String("checkout".into()));
            assert_eq!(steps[1]["name"], JsonValue::String("mise".into()));
            assert_eq!(steps[2]["name"], JsonValue::String("lint".into()));

            let before_op = JsonMergeOp {
                source: Some("source.json".to_string()),
                dest: Some("dest.json".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                position: InsertPosition::Before("lint".to_string()),
                ..Default::default()
            };
            fs.add_file(
                "dest.json",
                File::from_string(
                    r#"{"steps": [{"name": "checkout", "run": "git checkout"}, {"name": "lint", "run": "cargo clippy"}]}"#,
                ),
            )
            .unwrap();
            apply_json_merge_operation(&mut fs, &before_op).unwrap();

            let result = read_file_as_string(&fs, "dest.json").unwrap();
            let parsed: JsonValue = serde_json::from_str(&result).unwrap();
            let steps = parsed["steps"].as_array().unwrap();
            assert_eq!(steps.len(), 3);
            assert_eq!(steps[0]["name"], JsonValue::String("checkout".into()));
            assert_eq!(steps[1]["name"], JsonValue::String("mise".into()));
            assert_eq!(steps[2]["name"], JsonValue::String("lint".into()));
        }
    }

    mod merge_values_direct_tests {
        use super::*;

        #[test]
        fn test_merge_scalar_into_scalar() {
            let mut target = JsonValue::String("old".to_string());
            let source = JsonValue::String("new".to_string());

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            assert_eq!(target, JsonValue::String("new".to_string()));
        }

        #[test]
        fn test_merge_number_types() {
            let mut target = JsonValue::Number(42.into());
            let source = JsonValue::Number(serde_json::Number::from_f64(2.5).unwrap());

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            assert_eq!(target.as_f64().unwrap(), 2.5);
        }

        #[test]
        fn test_merge_boolean_values() {
            let mut target = JsonValue::Bool(true);
            let source = JsonValue::Bool(false);

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            assert_eq!(target, JsonValue::Bool(false));
        }

        #[test]
        fn test_merge_null_source_overwrites() {
            let mut target = JsonValue::String("value".to_string());
            let source = JsonValue::Null;

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            assert!(target.is_null());
        }

        #[test]
        fn test_merge_into_null_target() {
            let mut target = JsonValue::Null;
            let source: JsonValue = serde_json::from_str(r#"{"key": "value"}"#).unwrap();

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            assert!(target.is_object());
            assert_eq!(target["key"], JsonValue::String("value".to_string()));
        }

        #[test]
        fn test_merge_new_keys_added() {
            let mut target: JsonValue = serde_json::from_str(r#"{"a": 1}"#).unwrap();
            let source: JsonValue = serde_json::from_str(r#"{"b": 2, "c": 3}"#).unwrap();

            merge_json_values_simple(
                &mut target,
                &source,
                ArrayMergeMode::Replace,
                InsertPosition::End,
            );

            assert_eq!(target["a"], JsonValue::Number(1.into()));
            assert_eq!(target["b"], JsonValue::Number(2.into()));
            assert_eq!(target["c"], JsonValue::Number(3.into()));
        }
    }

    mod file_io_helper_tests {
        use super::*;

        #[test]
        fn test_ensure_trailing_newline_adds_newline() {
            let content = "no newline".to_string();
            let result = ensure_trailing_newline(content);
            assert!(result.ends_with('\n'));
            assert_eq!(result, "no newline\n");
        }

        #[test]
        fn test_ensure_trailing_newline_preserves_existing() {
            let content = "has newline\n".to_string();
            let result = ensure_trailing_newline(content);
            assert_eq!(result, "has newline\n");
        }

        #[test]
        fn test_read_file_as_string_optional_returns_none() {
            let fs = MemoryFS::new();
            let result = read_file_as_string_optional(&fs, "nonexistent.json").unwrap();
            assert!(result.is_none());
        }

        #[test]
        fn test_read_file_as_string_optional_returns_content() {
            let mut fs = MemoryFS::new();
            fs.add_file("test.json", File::from_string(r#"{"key": "value"}"#))
                .unwrap();

            let result = read_file_as_string_optional(&fs, "test.json").unwrap();
            assert!(result.is_some());
            assert!(result.unwrap().contains("key"));
        }

        #[test]
        fn test_write_string_to_file_adds_newline() {
            let mut fs = MemoryFS::new();
            write_string_to_file(&mut fs, "test.txt", "content".to_string()).unwrap();

            let file = fs.get_file("test.txt").unwrap();
            let content = String::from_utf8(file.content.clone()).unwrap();
            assert!(content.ends_with('\n'));
        }
    }
}
