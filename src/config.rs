//! # Configuration Schema and Parsing
//!
//! This module defines the data structures that represent the `.common-repo.yaml`
//! configuration file, as well as the logic for parsing it. The schema is
//! designed to be flexible and expressive, supporting a wide range of operations
//! for managing repository configurations.
//!
//! ## Key Components
//!
//! - **`Schema`**: A type alias for `Vec<Operation>`, representing the entire
//!   configuration as a sequence of operations.
//!
//! - **`Operation`**: An enum that encompasses all possible actions that can be
//!   defined in the configuration, such as `Repo`, `Include`, `Exclude`, `Rename`,
//!   and various merge operations.
//!
//! - **Operator Structs**: Each variant of the `Operation` enum has a corresponding
//!   struct (e.g., `RepoOp`, `IncludeOp`) that holds its specific configuration.
//!
//! ## Parsing
//!
//! The `parse` function is the main entry point for parsing a YAML string into a
//! `Schema`. It is designed to be backward compatible and supports two formats:
//!
//! 1.  **Current Format**: A more structured format where each operation is
//!     explicitly defined with its parameters. This is the recommended format.
//!
//! 2.  **Original Format**: A more concise, user-friendly format that is supported
//!     for backward compatibility.
//!
//! The parser will first attempt to parse the input using the current format, and
//! if that fails, it will fall back to the original format parser. This ensures
//! that older configuration files continue to work without modification.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

/// Represents a tool requirement with version constraint
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tool {
    /// Tool name (e.g., "pre-commit", "rustc")
    pub name: String,
    /// Version constraint (e.g., "*", ">=1.70", "^3.9")
    pub version: String,
}

/// Template variables context
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateVars {
    /// Variable name to value mapping
    pub vars: HashMap<String, String>,
}

/// Self operator configuration
///
/// Contains a sub-list of operations that run in an isolated pipeline.
/// Output is written locally but never enters the composite filesystem
/// seen by downstream consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SelfOp {
    /// The list of operations to execute in the isolated self pipeline.
    pub operations: Vec<Operation>,
}

/// Repo operator configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoOp {
    /// The URL of the Git repository to inherit from, or a relative/absolute
    /// filesystem path (`./`, `../`, `/`) for a local filesystem repo.
    pub url: String,
    /// The Git reference (branch, tag, or commit hash). Required for git URLs;
    /// optional for local filesystem paths. If supplied on a local path, the
    /// value is not used when loading the directory.
    #[serde(default)]
    pub r#ref: Option<String>,
    /// An optional sub-path within the repository.
    ///
    /// If specified, this path will be treated as the effective root of the
    /// repository, and only files under this path will be included.
    #[serde(default)]
    pub path: Option<String>,
    /// A list of optional inline operations to apply to this repository before
    /// it is merged. This allows for fine-grained control over the inherited
    /// content.
    #[serde(default)]
    pub with: Vec<Operation>,
}

impl RepoOp {
    /// Returns true when `url` refers to a local filesystem path rather than
    /// a git repository. Callers use this to route a repo operation through
    /// the local-directory loader instead of the git clone/cache path.
    ///
    /// A URL is local when it starts with `./`, `../`, or `/`.
    pub fn is_local(&self) -> bool {
        crate::repository::is_local_url(&self.url)
    }
}

/// Include operator configuration
///
/// Deserializes from a list of patterns:
/// ```yaml
/// - include:
///     - "**/*"
///     - "*.md"
/// ```
///
/// The `if_exists` field is the canonical location for downstream
/// consumers. After [`parse`], it always reflects the correct value: the
/// original-format parser (`convert_yaml_mapping_to_operation`) writes it
/// directly, and the standard-format path writes it via the post-parse
/// `normalize_include_if_exists` step that copies from the
/// `Operation::Include` variant's `if_exists` field. The field is not
/// deserialized from this struct's wire form, which remains a bare list
/// of patterns for backward compatibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncludeOp {
    /// A list of glob patterns specifying the files to include.
    pub patterns: Vec<String>,
    /// Behavior when the destination of an included file exists locally.
    pub if_exists: IfExists,
}

impl<'de> serde::Deserialize<'de> for IncludeOp {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let patterns: Vec<String> = Vec::deserialize(deserializer)?;
        Ok(IncludeOp {
            patterns,
            if_exists: IfExists::Overwrite,
        })
    }
}

impl serde::Serialize for IncludeOp {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.patterns.serialize(serializer)
    }
}

/// Exclude operator configuration
///
/// Deserializes directly from a list of patterns:
/// ```yaml
/// - exclude:
///     - ".git/**"
///     - "*.tmp"
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ExcludeOp {
    /// A list of glob patterns specifying the files to exclude.
    pub patterns: Vec<String>,
}

/// Template operator configuration
///
/// Deserializes directly from a list of patterns:
/// ```yaml
/// - template:
///     - "templates/**"
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TemplateOp {
    /// A list of glob patterns specifying the files to mark as templates.
    pub patterns: Vec<String>,
}

/// Rename operation mapping
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenameMapping {
    /// A regular expression used to match file paths.
    pub from: String,
    /// A replacement pattern that can include capture groups from the `from`
    /// regex (e.g., `$1`, `$2`).
    pub to: String,
}

/// Rename operator configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenameOp {
    /// List of rename mappings
    pub mappings: Vec<RenameMapping>,
}

/// Tools operator configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolsOp {
    /// A list of required tools and their version constraints.
    pub tools: Vec<Tool>,
}

////// CONVERSION IMPLEMENTATIONS //////

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ArrayMergeMode {
    #[default]
    Replace,
    Append,
    #[serde(rename = "append_unique")]
    AppendUnique,
    #[serde(rename = "merge_by_key")]
    MergeByKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum InsertPosition {
    Start,
    #[default]
    End,
    /// Insert new keyed items immediately after the destination item with
    /// this key. Only valid with `array_mode: merge_by_key`.
    After(Arc<str>),
    /// Insert new keyed items immediately before the destination item with
    /// this key. Only valid with `array_mode: merge_by_key`.
    Before(Arc<str>),
}

impl Serialize for InsertPosition {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;
        match self {
            InsertPosition::Start => serializer.serialize_str("start"),
            InsertPosition::End => serializer.serialize_str("end"),
            InsertPosition::After(key) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("after", &**key)?;
                map.end()
            }
            InsertPosition::Before(key) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("before", &**key)?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for InsertPosition {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct InsertPositionVisitor;

        impl<'de> serde::de::Visitor<'de> for InsertPositionVisitor {
            type Value = InsertPosition;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("'start', 'end', {after: <key>}, or {before: <key>}")
            }

            fn visit_str<E: serde::de::Error>(
                self,
                value: &str,
            ) -> std::result::Result<Self::Value, E> {
                match value {
                    "start" => Ok(InsertPosition::Start),
                    "end" => Ok(InsertPosition::End),
                    other => Err(E::unknown_variant(
                        other,
                        &["start", "end", "after", "before"],
                    )),
                }
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let key: String = map
                    .next_key()?
                    .ok_or_else(|| serde::de::Error::custom("expected 'after' or 'before'"))?;
                let anchor: String = map.next_value()?;
                if map.next_key::<String>()?.is_some() {
                    return Err(serde::de::Error::custom(
                        "position accepts exactly one of 'after' or 'before'",
                    ));
                }
                match key.as_str() {
                    "after" => Ok(InsertPosition::After(anchor.into())),
                    "before" => Ok(InsertPosition::Before(anchor.into())),
                    other => Err(serde::de::Error::unknown_field(other, &["after", "before"])),
                }
            }
        }

        deserializer.deserialize_any(InsertPositionVisitor)
    }
}

/// Reject anchored `position: {after: ...}` / `position: {before: ...}` on
/// operators that have no keyed array to anchor to.
fn validate_insert_position(
    position: &InsertPosition,
    mode: Option<ArrayMergeMode>,
    op_name: &str,
) -> Result<()> {
    if matches!(
        position,
        InsertPosition::After(_) | InsertPosition::Before(_)
    ) && mode != Some(ArrayMergeMode::MergeByKey)
    {
        return Err(Error::ConfigParse {
            message: format!(
                "{}: 'position' with 'after' or 'before' is only valid with array_mode: merge_by_key",
                op_name
            ),
            hint: Some(
                "Set 'array_mode: merge_by_key', or use 'position: start' or 'position: end'"
                    .to_string(),
            ),
        });
    }
    Ok(())
}

/// Reject `key:` on merge operators that are not in merge_by_key array mode,
/// so a typo cannot silently fall back to whole-item matching.
fn validate_array_key(key: Option<&str>, mode: ArrayMergeMode, op_name: &str) -> Result<()> {
    if key.is_some() && mode != ArrayMergeMode::MergeByKey {
        return Err(Error::ConfigParse {
            message: format!(
                "{}: 'key' is only valid with array_mode: merge_by_key",
                op_name
            ),
            hint: Some(
                "Set 'array_mode: merge_by_key', or remove 'key' to keep the current mode"
                    .to_string(),
            ),
        });
    }
    Ok(())
}

/// Behavior when an `include`-tagged file's destination already exists
/// in the consumer's working tree at write time.
///
/// `Overwrite` is the default and matches pre-`if-exists:` behavior:
/// the include result clobbers any local content at the destination.
/// `Preserve` skips the write so consumer-authored content survives.
/// `Error` fails the propagation with a clear message naming the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum IfExists {
    /// Overwrite the destination (default, matches pre-feature behavior).
    #[default]
    Overwrite,
    /// Skip the write when the destination exists in the local working tree.
    Preserve,
    /// Fail propagation when the destination exists in the local working tree.
    Error,
}

/// YAML merge operator configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct YamlMergeOp {
    /// Source fragment file (required unless auto_merge is set)
    #[serde(default)]
    pub source: Option<String>,
    /// Destination file to merge into (required unless auto_merge is set)
    #[serde(default)]
    pub dest: Option<String>,
    /// Path within the destination to merge at (optional - merges at root if omitted)
    #[serde(default)]
    pub path: Option<String>,
    /// Array merge mode: replace, append, append_unique, or merge_by_key
    #[serde(default, rename = "array_mode")]
    pub array_mode: ArrayMergeMode,
    /// Key field for merge_by_key array mode (auto-detects name/uses/id when unset)
    #[serde(default)]
    pub key: Option<String>,
    /// Position for array insertion (start, end, or anchored after/before a key)
    #[serde(default)]
    pub position: InsertPosition,
    /// Mark this operation as deferred (applies when repo is used as an upstream)
    #[serde(default)]
    pub defer: Option<bool>,
    /// Shorthand: sets source=dest to this value and implies defer=true
    #[serde(default, rename = "auto-merge")]
    pub auto_merge: Option<String>,
}

impl YamlMergeOp {
    /// Validate the merge operation configuration
    pub fn validate(&self) -> Result<()> {
        // If auto_merge is set, source/dest must not be set
        if self.auto_merge.is_some() && (self.source.is_some() || self.dest.is_some()) {
            return Err(Error::ConfigParse {
                message: "Cannot use auto-merge with explicit source or dest".to_string(),
                hint: Some(
                    "Use either 'auto-merge: file.yaml' OR 'source' and 'dest', not both"
                        .to_string(),
                ),
            });
        }
        // If auto_merge is not set, both source and dest are required
        if self.auto_merge.is_none() && (self.source.is_none() || self.dest.is_none()) {
            return Err(Error::ConfigParse {
                message: "YAML merge requires source and dest (or use auto-merge)".to_string(),
                hint: Some(
                    "Add 'source:' and 'dest:' fields, or use 'auto-merge:' for same-name files"
                        .to_string(),
                ),
            });
        }
        validate_array_key(self.key.as_deref(), self.array_mode, "YAML merge")?;
        validate_insert_position(&self.position, Some(self.array_mode), "YAML merge")?;
        Ok(())
    }

    /// Get the effective source path (from auto_merge or source field)
    pub fn get_source(&self) -> Option<&str> {
        self.auto_merge.as_deref().or(self.source.as_deref())
    }

    /// Get the effective dest path (from auto_merge or dest field)
    pub fn get_dest(&self) -> Option<&str> {
        self.auto_merge.as_deref().or(self.dest.as_deref())
    }

    /// Check if this operation is deferred
    pub fn is_deferred(&self) -> bool {
        // auto_merge implies defer=true
        self.auto_merge.is_some() || self.defer.unwrap_or(false)
    }

    // Builder methods for fluent construction

    /// Create a new YAML merge operation with default values
    ///
    /// # Examples
    ///
    /// ```
    /// use common_repo::config::YamlMergeOp;
    ///
    /// let op = YamlMergeOp::new()
    ///     .source("fragment.yaml")
    ///     .dest("config.yaml")
    ///     .path("metadata.labels");
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the source file path
    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Set the destination file path
    pub fn dest(mut self, dest: impl Into<String>) -> Self {
        self.dest = Some(dest.into());
        self
    }

    /// Set the path within the destination to merge at
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// Set the array merge mode
    pub fn array_mode(mut self, mode: ArrayMergeMode) -> Self {
        self.array_mode = mode;
        self
    }

    /// Set the key field for merge_by_key array mode
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// Set the position for array insertion
    pub fn position(mut self, position: InsertPosition) -> Self {
        self.position = position;
        self
    }

    /// Set whether this operation is deferred
    pub fn defer(mut self, defer: bool) -> Self {
        self.defer = Some(defer);
        self
    }

    /// Set auto-merge mode (source=dest, implies defer)
    pub fn auto_merge(mut self, path: impl Into<String>) -> Self {
        self.auto_merge = Some(path.into());
        self
    }
}

/// JSON merge operator configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct JsonMergeOp {
    /// Source fragment file (required unless auto_merge is set)
    #[serde(default)]
    pub source: Option<String>,
    /// Destination file to merge into (required unless auto_merge is set)
    #[serde(default)]
    pub dest: Option<String>,
    /// Path within the destination to merge at (optional - merges at root if omitted)
    #[serde(default)]
    pub path: Option<String>,
    /// Array merge mode: replace, append, append_unique, or merge_by_key
    #[serde(default, rename = "array_mode")]
    pub array_mode: ArrayMergeMode,
    /// Key field for merge_by_key array mode (auto-detects name/uses/id when unset)
    #[serde(default)]
    pub key: Option<String>,
    /// Position for array insertion (start, end, or anchored after/before a key)
    #[serde(default)]
    pub position: InsertPosition,
    /// Mark this operation as deferred (applies when repo is used as an upstream)
    #[serde(default)]
    pub defer: Option<bool>,
    /// Shorthand: sets source=dest to this value and implies defer=true
    #[serde(default, rename = "auto-merge")]
    pub auto_merge: Option<String>,
}

/// TOML merge operator configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TomlMergeOp {
    /// Source fragment file (required unless auto_merge is set)
    #[serde(default)]
    pub source: Option<String>,
    /// Destination file to merge into (required unless auto_merge is set)
    #[serde(default)]
    pub dest: Option<String>,
    /// Path within the destination to merge at (optional - merges at root if omitted)
    #[serde(default)]
    pub path: Option<String>,
    /// Whether to preserve comments
    #[serde(default, rename = "preserve-comments")]
    pub preserve_comments: bool,
    /// Array merge mode: replace, append, append_unique, or merge_by_key
    #[serde(default, rename = "array_mode")]
    pub array_mode: ArrayMergeMode,
    /// Key field for merge_by_key array mode (auto-detects name/uses/id when unset)
    #[serde(default)]
    pub key: Option<String>,
    /// Position for array insertion (start, end, or anchored after/before a key)
    #[serde(default)]
    pub position: InsertPosition,
    /// Mark this operation as deferred (applies when repo is used as an upstream)
    #[serde(default)]
    pub defer: Option<bool>,
    /// Shorthand: sets source=dest to this value and implies defer=true
    #[serde(default, rename = "auto-merge")]
    pub auto_merge: Option<String>,
}

impl TomlMergeOp {
    /// Validate the merge operation configuration
    pub fn validate(&self) -> Result<()> {
        if self.auto_merge.is_some() && (self.source.is_some() || self.dest.is_some()) {
            return Err(Error::ConfigParse {
                message: "Cannot use auto-merge with explicit source or dest".to_string(),
                hint: Some(
                    "Use either 'auto-merge: file.toml' OR 'source' and 'dest', not both"
                        .to_string(),
                ),
            });
        }
        if self.auto_merge.is_none() && (self.source.is_none() || self.dest.is_none()) {
            return Err(Error::ConfigParse {
                message: "TOML merge requires source and dest (or use auto-merge)".to_string(),
                hint: Some(
                    "Add 'source:' and 'dest:' fields, or use 'auto-merge:' for same-name files"
                        .to_string(),
                ),
            });
        }
        validate_array_key(self.key.as_deref(), self.array_mode, "TOML merge")?;
        validate_insert_position(&self.position, Some(self.array_mode), "TOML merge")?;
        Ok(())
    }

    /// Get the effective source path (from auto_merge or source field)
    pub fn get_source(&self) -> Option<&str> {
        self.auto_merge.as_deref().or(self.source.as_deref())
    }

    /// Get the effective dest path (from auto_merge or dest field)
    pub fn get_dest(&self) -> Option<&str> {
        self.auto_merge.as_deref().or(self.dest.as_deref())
    }

    /// Check if this operation is deferred
    pub fn is_deferred(&self) -> bool {
        self.auto_merge.is_some() || self.defer.unwrap_or(false)
    }

    // Builder methods for fluent construction

    /// Create a new TOML merge operation with default values
    ///
    /// # Examples
    ///
    /// ```
    /// use common_repo::config::{TomlMergeOp, ArrayMergeMode};
    ///
    /// let op = TomlMergeOp::new()
    ///     .source("fragment.toml")
    ///     .dest("Cargo.toml")
    ///     .path("dependencies")
    ///     .preserve_comments(true)
    ///     .array_mode(ArrayMergeMode::Append);
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the source file path
    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Set the destination file path
    pub fn dest(mut self, dest: impl Into<String>) -> Self {
        self.dest = Some(dest.into());
        self
    }

    /// Set the path within the destination to merge at
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// Set the array merge mode
    pub fn array_mode(mut self, mode: ArrayMergeMode) -> Self {
        self.array_mode = mode;
        self
    }

    /// Set the key field for merge_by_key array mode
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// Set whether to preserve comments in the output
    pub fn preserve_comments(mut self, preserve: bool) -> Self {
        self.preserve_comments = preserve;
        self
    }

    /// Set the position for array insertion
    pub fn position(mut self, position: InsertPosition) -> Self {
        self.position = position;
        self
    }

    /// Set whether this operation is deferred
    pub fn defer(mut self, defer: bool) -> Self {
        self.defer = Some(defer);
        self
    }

    /// Set auto-merge mode (source=dest, implies defer)
    pub fn auto_merge(mut self, path: impl Into<String>) -> Self {
        self.auto_merge = Some(path.into());
        self
    }
}

impl JsonMergeOp {
    /// Validate the merge operation configuration
    pub fn validate(&self) -> Result<()> {
        if self.auto_merge.is_some() && (self.source.is_some() || self.dest.is_some()) {
            return Err(Error::ConfigParse {
                message: "Cannot use auto-merge with explicit source or dest".to_string(),
                hint: Some(
                    "Use either 'auto-merge: file.json' OR 'source' and 'dest', not both"
                        .to_string(),
                ),
            });
        }
        if self.auto_merge.is_none() && (self.source.is_none() || self.dest.is_none()) {
            return Err(Error::ConfigParse {
                message: "JSON merge requires source and dest (or use auto-merge)".to_string(),
                hint: Some(
                    "Add 'source:' and 'dest:' fields, or use 'auto-merge:' for same-name files"
                        .to_string(),
                ),
            });
        }
        validate_array_key(self.key.as_deref(), self.array_mode, "JSON merge")?;
        validate_insert_position(&self.position, Some(self.array_mode), "JSON merge")?;
        Ok(())
    }

    /// Get the effective source path (from auto_merge or source field)
    pub fn get_source(&self) -> Option<&str> {
        self.auto_merge.as_deref().or(self.source.as_deref())
    }

    /// Get the effective dest path (from auto_merge or dest field)
    pub fn get_dest(&self) -> Option<&str> {
        self.auto_merge.as_deref().or(self.dest.as_deref())
    }

    /// Check if this operation is deferred
    pub fn is_deferred(&self) -> bool {
        self.auto_merge.is_some() || self.defer.unwrap_or(false)
    }

    // Builder methods for fluent construction

    /// Create a new JSON merge operation with default values
    ///
    /// # Examples
    ///
    /// ```
    /// use common_repo::config::{JsonMergeOp, ArrayMergeMode, InsertPosition};
    ///
    /// let op = JsonMergeOp::new()
    ///     .source("fragment.json")
    ///     .dest("package.json")
    ///     .path("dependencies")
    ///     .array_mode(ArrayMergeMode::Append)
    ///     .position(InsertPosition::End);
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the source file path
    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Set the destination file path
    pub fn dest(mut self, dest: impl Into<String>) -> Self {
        self.dest = Some(dest.into());
        self
    }

    /// Set the path within the destination to merge at
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// Set the position for array insertion
    pub fn position(mut self, position: InsertPosition) -> Self {
        self.position = position;
        self
    }

    /// Set the array merge mode
    pub fn array_mode(mut self, mode: ArrayMergeMode) -> Self {
        self.array_mode = mode;
        self
    }

    /// Set the key field for merge_by_key array mode
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// Set whether this operation is deferred
    pub fn defer(mut self, defer: bool) -> Self {
        self.defer = Some(defer);
        self
    }

    /// Set auto-merge mode (source=dest, implies defer)
    pub fn auto_merge(mut self, path: impl Into<String>) -> Self {
        self.auto_merge = Some(path.into());
        self
    }
}

/// INI merge operator configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct IniMergeOp {
    /// Source fragment file (required unless auto_merge is set)
    #[serde(default)]
    pub source: Option<String>,
    /// Destination file to merge into (required unless auto_merge is set)
    #[serde(default)]
    pub dest: Option<String>,
    /// Section to merge into (optional - if omitted, merge all sections)
    #[serde(default)]
    pub section: Option<String>,
    /// Whether to append (true) or replace (false)
    #[serde(default)]
    pub append: bool,
    /// Whether to allow duplicate keys
    #[serde(default, rename = "allow-duplicates")]
    pub allow_duplicates: bool,
    /// Mark this operation as deferred (applies when repo is used as an upstream)
    #[serde(default)]
    pub defer: Option<bool>,
    /// Shorthand: sets source=dest to this value and implies defer=true
    #[serde(default, rename = "auto-merge")]
    pub auto_merge: Option<String>,
}

impl IniMergeOp {
    /// Validate the merge operation configuration
    pub fn validate(&self) -> Result<()> {
        if self.auto_merge.is_some() && (self.source.is_some() || self.dest.is_some()) {
            return Err(Error::ConfigParse {
                message: "Cannot use auto-merge with explicit source or dest".to_string(),
                hint: Some(
                    "Use either 'auto-merge: file.ini' OR 'source' and 'dest', not both"
                        .to_string(),
                ),
            });
        }
        if self.auto_merge.is_none() && (self.source.is_none() || self.dest.is_none()) {
            return Err(Error::ConfigParse {
                message: "INI merge requires source and dest (or use auto-merge)".to_string(),
                hint: Some(
                    "Add 'source:' and 'dest:' fields, or use 'auto-merge:' for same-name files"
                        .to_string(),
                ),
            });
        }
        Ok(())
    }

    /// Get the effective source path (from auto_merge or source field)
    pub fn get_source(&self) -> Option<&str> {
        self.auto_merge.as_deref().or(self.source.as_deref())
    }

    /// Get the effective dest path (from auto_merge or dest field)
    pub fn get_dest(&self) -> Option<&str> {
        self.auto_merge.as_deref().or(self.dest.as_deref())
    }

    /// Check if this operation is deferred
    pub fn is_deferred(&self) -> bool {
        self.auto_merge.is_some() || self.defer.unwrap_or(false)
    }

    // Builder methods for fluent construction

    /// Create a new INI merge operation with default values
    ///
    /// # Examples
    ///
    /// ```
    /// use common_repo::config::IniMergeOp;
    ///
    /// let op = IniMergeOp::new()
    ///     .source("fragment.ini")
    ///     .dest("config.ini")
    ///     .section("database")
    ///     .allow_duplicates(true);
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the source file path
    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Set the destination file path
    pub fn dest(mut self, dest: impl Into<String>) -> Self {
        self.dest = Some(dest.into());
        self
    }

    /// Set the section to merge into
    pub fn section(mut self, section: impl Into<String>) -> Self {
        self.section = Some(section.into());
        self
    }

    /// Set whether to append (true) or replace (false)
    pub fn append(mut self, append: bool) -> Self {
        self.append = append;
        self
    }

    /// Set whether to allow duplicate keys
    pub fn allow_duplicates(mut self, allow: bool) -> Self {
        self.allow_duplicates = allow;
        self
    }

    /// Set whether this operation is deferred
    pub fn defer(mut self, defer: bool) -> Self {
        self.defer = Some(defer);
        self
    }

    /// Set auto-merge mode (source=dest, implies defer)
    pub fn auto_merge(mut self, path: impl Into<String>) -> Self {
        self.auto_merge = Some(path.into());
        self
    }
}

/// Markdown merge operator configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkdownMergeOp {
    /// Source fragment file (required unless auto_merge is set)
    #[serde(default)]
    pub source: Option<String>,
    /// Destination file to merge into (required unless auto_merge is set)
    #[serde(default)]
    pub dest: Option<String>,
    /// Section header to merge under (empty string means merge entire file)
    #[serde(default)]
    pub section: String,
    /// Whether to append (true) or replace (false)
    #[serde(default)]
    pub append: bool,
    /// Header level (1-6)
    #[serde(default = "default_header_level")]
    pub level: u8,
    /// Position to insert (start or end)
    #[serde(default)]
    pub position: InsertPosition,
    /// Whether to create section if it doesn't exist
    #[serde(default, rename = "create-section")]
    pub create_section: bool,
    /// Mark this operation as deferred (applies when repo is used as an upstream)
    #[serde(default)]
    pub defer: Option<bool>,
    /// Shorthand: sets source=dest to this value and implies defer=true
    #[serde(default, rename = "auto-merge")]
    pub auto_merge: Option<String>,
}

/// Get the default header level for markdown operations
///
/// # Examples
///
/// ```
/// use common_repo::config::default_header_level;
///
/// assert_eq!(default_header_level(), 2);
/// ```
pub fn default_header_level() -> u8 {
    2
}

impl MarkdownMergeOp {
    /// Validate the merge operation configuration
    pub fn validate(&self) -> Result<()> {
        if self.auto_merge.is_some() && (self.source.is_some() || self.dest.is_some()) {
            return Err(Error::ConfigParse {
                message: "Cannot use auto-merge with explicit source or dest".to_string(),
                hint: Some(
                    "Use either 'auto-merge: file.md' OR 'source' and 'dest', not both".to_string(),
                ),
            });
        }
        if self.auto_merge.is_none() && (self.source.is_none() || self.dest.is_none()) {
            return Err(Error::ConfigParse {
                message: "Markdown merge requires source and dest (or use auto-merge)".to_string(),
                hint: Some(
                    "Add 'source:' and 'dest:' fields, or use 'auto-merge:' for same-name files"
                        .to_string(),
                ),
            });
        }
        validate_insert_position(&self.position, None, "Markdown merge")?;
        Ok(())
    }

    /// Get the effective source path (from auto_merge or source field)
    pub fn get_source(&self) -> Option<&str> {
        self.auto_merge.as_deref().or(self.source.as_deref())
    }

    /// Get the effective dest path (from auto_merge or dest field)
    pub fn get_dest(&self) -> Option<&str> {
        self.auto_merge.as_deref().or(self.dest.as_deref())
    }

    /// Check if this operation is deferred
    pub fn is_deferred(&self) -> bool {
        self.auto_merge.is_some() || self.defer.unwrap_or(false)
    }

    // Builder methods for fluent construction

    /// Create a new Markdown merge operation with default values
    ///
    /// # Examples
    ///
    /// ```
    /// use common_repo::config::{MarkdownMergeOp, InsertPosition};
    ///
    /// let op = MarkdownMergeOp::new()
    ///     .source("fragment.md")
    ///     .dest("README.md")
    ///     .section("Installation")
    ///     .level(2)
    ///     .position(InsertPosition::End)
    ///     .create_section(true);
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the source file path
    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Set the destination file path
    pub fn dest(mut self, dest: impl Into<String>) -> Self {
        self.dest = Some(dest.into());
        self
    }

    /// Set the section header to merge under (required)
    pub fn section(mut self, section: impl Into<String>) -> Self {
        self.section = section.into();
        self
    }

    /// Set whether to append (true) or replace (false)
    pub fn append(mut self, append: bool) -> Self {
        self.append = append;
        self
    }

    /// Set the header level (1-6)
    pub fn level(mut self, level: u8) -> Self {
        self.level = level;
        self
    }

    /// Set the position to insert (start or end)
    pub fn position(mut self, position: InsertPosition) -> Self {
        self.position = position;
        self
    }

    /// Set whether to create section if it doesn't exist
    pub fn create_section(mut self, create: bool) -> Self {
        self.create_section = create;
        self
    }

    /// Set whether this operation is deferred
    pub fn defer(mut self, defer: bool) -> Self {
        self.defer = Some(defer);
        self
    }

    /// Set auto-merge mode (source=dest, implies defer)
    pub fn auto_merge(mut self, path: impl Into<String>) -> Self {
        self.auto_merge = Some(path.into());
        self
    }
}

impl Default for MarkdownMergeOp {
    fn default() -> Self {
        Self {
            source: None,
            dest: None,
            section: String::new(),
            append: false,
            level: default_header_level(),
            position: InsertPosition::default(),
            create_section: false,
            defer: None,
            auto_merge: None,
        }
    }
}

/// XML merge operator configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct XmlMergeOp {
    /// Source fragment file (required unless auto_merge is set)
    #[serde(default)]
    pub source: Option<String>,
    /// Destination file to merge into (required unless auto_merge is set)
    #[serde(default)]
    pub dest: Option<String>,
    /// Path within the destination to merge at (optional - merges at root if omitted)
    #[serde(default)]
    pub path: Option<String>,
    /// Array merge mode: replace, append, append_unique, or merge_by_key
    #[serde(default, rename = "array_mode")]
    pub array_mode: ArrayMergeMode,
    /// Key attribute for merge_by_key array mode (auto-detects name/id when unset)
    #[serde(default)]
    pub key: Option<String>,
    /// Position for array insertion (start, end, or anchored after/before a key)
    #[serde(default)]
    pub position: InsertPosition,
    /// Mark this operation as deferred (applies when repo is used as an upstream)
    #[serde(default)]
    pub defer: Option<bool>,
    /// Shorthand: sets source=dest to this value and implies defer=true
    #[serde(default, rename = "auto-merge")]
    pub auto_merge: Option<String>,
}

impl XmlMergeOp {
    /// Validate the merge operation configuration
    pub fn validate(&self) -> Result<()> {
        if self.auto_merge.is_some() && (self.source.is_some() || self.dest.is_some()) {
            return Err(Error::ConfigParse {
                message: "Cannot use auto-merge with explicit source or dest".to_string(),
                hint: Some(
                    "Use either 'auto-merge: file.xml' OR 'source' and 'dest', not both"
                        .to_string(),
                ),
            });
        }
        if self.auto_merge.is_none() && (self.source.is_none() || self.dest.is_none()) {
            return Err(Error::ConfigParse {
                message: "XML merge requires source and dest (or use auto-merge)".to_string(),
                hint: Some(
                    "Add 'source:' and 'dest:' fields, or use 'auto-merge:' for same-name files"
                        .to_string(),
                ),
            });
        }
        validate_array_key(self.key.as_deref(), self.array_mode, "XML merge")?;
        validate_insert_position(&self.position, Some(self.array_mode), "XML merge")?;
        Ok(())
    }

    /// Get the effective source path (from auto_merge or source field)
    pub fn get_source(&self) -> Option<&str> {
        self.auto_merge.as_deref().or(self.source.as_deref())
    }

    /// Get the effective dest path (from auto_merge or dest field)
    pub fn get_dest(&self) -> Option<&str> {
        self.auto_merge.as_deref().or(self.dest.as_deref())
    }

    /// Check if this operation is deferred
    pub fn is_deferred(&self) -> bool {
        self.auto_merge.is_some() || self.defer.unwrap_or(false)
    }

    /// Create a new XML merge operation with default values
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the source file path
    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Set the destination file path
    pub fn dest(mut self, dest: impl Into<String>) -> Self {
        self.dest = Some(dest.into());
        self
    }

    /// Set the path within the destination to merge at
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// Set the position for array insertion
    pub fn position(mut self, position: InsertPosition) -> Self {
        self.position = position;
        self
    }

    /// Set the array merge mode
    pub fn array_mode(mut self, mode: ArrayMergeMode) -> Self {
        self.array_mode = mode;
        self
    }

    /// Set the key field for merge_by_key array mode
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// Set whether this operation is deferred
    pub fn defer(mut self, defer: bool) -> Self {
        self.defer = Some(defer);
        self
    }

    /// Set auto-merge mode (source=dest, implies defer)
    pub fn auto_merge(mut self, path: impl Into<String>) -> Self {
        self.auto_merge = Some(path.into());
        self
    }
}

/// All possible operation types in the configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Operation {
    /// Inherit from another repository. This is the core operation for sharing
    /// configurations.
    Repo { repo: RepoOp },
    /// Include a set of files in the final output.
    ///
    /// `if_exists` is captured at the variant level for the standard YAML
    /// format (`include: [...]` with `if-exists:` as a sibling key); a
    /// post-parse normalize step copies it into `IncludeOp.if_exists`,
    /// which is the canonical location consumers read from.
    Include {
        include: IncludeOp,
        #[serde(default, rename = "if-exists")]
        if_exists: IfExists,
    },
    /// Exclude a set of files from the final output.
    Exclude { exclude: ExcludeOp },
    /// Mark a set of files as templates to be processed for variable
    /// substitution.
    Template { template: TemplateOp },
    /// Rename files based on regular expression patterns.
    Rename { rename: RenameOp },
    /// Declare required tools and their versions, which can be validated.
    Tools { tools: ToolsOp },
    /// Define variables to be used in template substitution.
    TemplateVars { template_vars: TemplateVars },
    /// Merge the content of two YAML files.
    Yaml { yaml: YamlMergeOp },
    /// Merge the content of two JSON files.
    Json { json: JsonMergeOp },
    /// Merge the content of two TOML files.
    Toml { toml: TomlMergeOp },
    /// Merge the content of two INI files.
    Ini { ini: IniMergeOp },
    /// Merge fragments of two Markdown files.
    Markdown { markdown: MarkdownMergeOp },
    /// Merge the content of two XML files.
    Xml { xml: XmlMergeOp },
    /// Operations for this repo itself (local-only, isolated pipeline).
    /// Uses `Self_` because `Self` is a Rust keyword.
    Self_ {
        #[serde(rename = "self")]
        self_: SelfOp,
    },
}

impl Operation {
    /// Check if this operation is deferred (applies when repo is used as an upstream)
    ///
    /// Deferred operations have `defer: true` or `auto-merge` set.
    /// Only merge operators (yaml, json, toml, ini, markdown, xml) can be deferred.
    pub fn is_deferred(&self) -> bool {
        match self {
            Operation::Yaml { yaml } => yaml.is_deferred(),
            Operation::Json { json } => json.is_deferred(),
            Operation::Toml { toml } => toml.is_deferred(),
            Operation::Ini { ini } => ini.is_deferred(),
            Operation::Markdown { markdown } => markdown.is_deferred(),
            Operation::Xml { xml } => xml.is_deferred(),
            // Non-merge operators cannot be deferred
            _ => false,
        }
    }

    /// Returns the effective source path for merge operations, or `None`
    /// for non-merge operations.
    ///
    /// The effective source is derived from `auto_merge` (if set) or the
    /// explicit `source` field.
    pub fn merge_effective_source(&self) -> Option<&str> {
        match self {
            Operation::Yaml { yaml } => yaml.get_source(),
            Operation::Json { json } => json.get_source(),
            Operation::Toml { toml } => toml.get_source(),
            Operation::Ini { ini } => ini.get_source(),
            Operation::Markdown { markdown } => markdown.get_source(),
            Operation::Xml { xml } => xml.get_source(),
            _ => None,
        }
    }

    /// Returns the effective destination path for merge operations, or `None`
    /// for non-merge operations.
    ///
    /// The effective destination is derived from `dest` (if set), falling back
    /// to `auto_merge` (which names the file that content merges into).
    pub fn merge_effective_dest(&self) -> Option<&str> {
        match self {
            Operation::Yaml { yaml } => yaml.dest.as_deref().or(yaml.auto_merge.as_deref()),
            Operation::Json { json } => json.dest.as_deref().or(json.auto_merge.as_deref()),
            Operation::Toml { toml } => toml.dest.as_deref().or(toml.auto_merge.as_deref()),
            Operation::Ini { ini } => ini.dest.as_deref().or(ini.auto_merge.as_deref()),
            Operation::Markdown { markdown } => {
                markdown.dest.as_deref().or(markdown.auto_merge.as_deref())
            }
            Operation::Xml { xml } => xml.dest.as_deref().or(xml.auto_merge.as_deref()),
            _ => None,
        }
    }

    /// Returns true if this is a merge operation (yaml, json, toml, ini, markdown, xml).
    pub fn is_merge_operation(&self) -> bool {
        matches!(
            self,
            Operation::Yaml { .. }
                | Operation::Json { .. }
                | Operation::Toml { .. }
                | Operation::Ini { .. }
                | Operation::Markdown { .. }
                | Operation::Xml { .. }
        )
    }
}

/// A warning about a consumer merge operation whose source was not declared
/// by any upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeProvenanceWarning {
    /// Index of the operation in the consumer config
    pub operation_index: usize,
    /// The effective source path of the merge operation
    pub source_path: String,
}

/// Check consumer merge operations for provenance warnings.
///
/// Returns a warning for each non-deferred merge operation in the consumer
/// config whose effective source does not appear as an effective source in
/// any of the upstream deferred operations. This catches merge operations
/// that reference files not provided by any upstream.
pub fn check_merge_provenance(
    consumer_config: &Schema,
    upstream_deferred_ops: &[Operation],
) -> Vec<MergeProvenanceWarning> {
    // Collect all effective source paths from upstream deferred operations
    let upstream_sources: std::collections::HashSet<&str> = upstream_deferred_ops
        .iter()
        .filter_map(|op| op.merge_effective_source())
        .collect();

    let mut warnings = Vec::new();

    for (idx, op) in consumer_config.iter().enumerate() {
        // Only check merge operations that are not deferred
        if !op.is_merge_operation() || op.is_deferred() {
            continue;
        }

        if let Some(source) = op.merge_effective_source() {
            if !upstream_sources.contains(source) {
                warnings.push(MergeProvenanceWarning {
                    operation_index: idx,
                    source_path: source.to_string(),
                });
            }
        }
    }

    warnings
}

/// The complete configuration schema, represented as a list of operations.
///
/// The operations are executed in the order they are defined in the file.
pub type Schema = Vec<Operation>;

/// After deserialization, copy each `Operation::Include` variant's
/// `if_exists` into its inner `IncludeOp.if_exists`. Recurses into
/// `Operation::Repo`'s `with:` clauses and `Operation::Self_`'s
/// inner operations.
///
/// The variant field is the wire-format capture point (it sees the
/// sibling key in standard-format YAML); the inner `IncludeOp.if_exists`
/// is the canonical location every downstream consumer (`include::apply`,
/// `filter_if_exists`, etc.) reads from.
fn normalize_include_if_exists(schema: &mut Schema) {
    for op in schema.iter_mut() {
        match op {
            Operation::Include { include, if_exists } => {
                include.if_exists = *if_exists;
            }
            Operation::Repo { repo } => {
                normalize_include_if_exists(&mut repo.with);
            }
            Operation::Self_ { self_ } => {
                normalize_include_if_exists(&mut self_.operations);
            }
            _ => {}
        }
    }
}

/// Parses a YAML string into a `Schema`.
///
/// This function supports both the current, more structured format and the
/// original, more concise format for backward compatibility. It will first
/// attempt to parse as the current format, and if that fails, it will fall back
/// to the original format parser.
pub fn parse(yaml_content: &str) -> Result<Schema> {
    // First try parsing as the current format
    let mut schema = match serde_yaml::from_str::<Schema>(yaml_content) {
        Ok(schema) => schema,
        Err(_) => {
            // If that fails, try parsing as the original user-friendly format
            parse_original_format(yaml_content)?
        }
    };
    normalize_include_if_exists(&mut schema);
    validate_self_operations(&schema)?;
    validate_repo_ref(&schema)?;
    Ok(schema)
}

/// Validate repo operations' ref requirement.
///
/// Git URLs must have a ref; local filesystem URLs (starting with `./`,
/// `../`, or `/`) may omit ref. A local URL with an explicit ref logs a
/// warning and the ref is ignored downstream.
pub fn validate_repo_ref(schema: &Schema) -> Result<()> {
    for op in schema {
        if let Operation::Repo { repo } = op {
            if repo.is_local() {
                if let Some(ref_value) = repo.r#ref.as_deref() {
                    log::warn!(
                        "ref '{}' ignored on local-path repo {}",
                        ref_value,
                        repo.url
                    );
                }
            } else if repo.r#ref.is_none() {
                return Err(Error::ConfigParse {
                    message: "Repo operation missing ref".to_string(),
                    hint: Some(
                        "Add 'ref: main' or 'ref: v1.0.0' to the repo block, \
                         or use a local path URL (./foo, ../foo, /foo)"
                            .to_string(),
                    ),
                });
            }
            // Recurse into with: clauses
            validate_repo_ref(&repo.with)?;
        }
    }
    Ok(())
}

/// Validate self: operations in a schema.
///
/// Rules:
/// - self: blocks must not be empty
/// - self: blocks must not contain nested self: blocks
pub fn validate_self_operations(schema: &Schema) -> Result<()> {
    for op in schema {
        if let Operation::Self_ { self_ } = op {
            if self_.operations.is_empty() {
                return Err(Error::ConfigParse {
                    message: "Self operator must contain at least one operation".to_string(),
                    hint: Some("Add operations inside the self: block".to_string()),
                });
            }
            for inner in &self_.operations {
                if matches!(inner, Operation::Self_ { .. }) {
                    return Err(Error::ConfigParse {
                        message: "Self operator cannot be nested".to_string(),
                        hint: Some("Move inner self: operations to the top level".to_string()),
                    });
                }
            }
        }
    }
    Ok(())
}

/// Parse a YAML string using only the original user-friendly format
pub fn parse_original_format(yaml_content: &str) -> Result<Schema> {
    use serde_yaml::Value;

    // Parse as raw YAML values first
    let raw_values: Vec<Value> = serde_yaml::from_str(yaml_content).map_err(Error::Yaml)?;

    let mut operations = Vec::new();

    for value in raw_values {
        if let Value::Mapping(map) = value {
            // Convert the mapping to an Operation
            let operation = convert_yaml_mapping_to_operation(map)?;
            operations.push(operation);
        } else {
            return Err(Error::ConfigParse {
                message: "Expected YAML mapping for operation".to_string(),
                hint: None,
            });
        }
    }

    Ok(operations)
}

/// Extracts the `if-exists:` value from the operator-level sibling
/// mapping. Returns `IfExists::Overwrite` (the default) when the key is
/// absent. A malformed value (e.g. `if-exists: garbage`) is a parse
/// error.
fn extract_if_exists_sibling(siblings: &serde_yaml::Mapping) -> Result<IfExists> {
    siblings
        .get("if-exists")
        .map_or(Ok(IfExists::Overwrite), |value| {
            serde_yaml::from_value(value.clone()).map_err(Error::Yaml)
        })
}

/// Accepted inner fields for each mapping-based operator.
const REPO_FIELDS: &[&str] = &["url", "ref", "path", "with"];
const YAML_MERGE_FIELDS: &[&str] = &[
    "source",
    "dest",
    "path",
    "array_mode",
    "key",
    "position",
    "defer",
    "auto-merge",
];
const JSON_MERGE_FIELDS: &[&str] = &[
    "source",
    "dest",
    "path",
    "array_mode",
    "key",
    "position",
    "defer",
    "auto-merge",
];
const TOML_MERGE_FIELDS: &[&str] = &[
    "source",
    "dest",
    "path",
    "preserve-comments",
    "array_mode",
    "key",
    "position",
    "defer",
    "auto-merge",
];
const INI_MERGE_FIELDS: &[&str] = &[
    "source",
    "dest",
    "section",
    "append",
    "allow-duplicates",
    "defer",
    "auto-merge",
];
const MARKDOWN_MERGE_FIELDS: &[&str] = &[
    "source",
    "dest",
    "section",
    "append",
    "level",
    "position",
    "create-section",
    "defer",
    "auto-merge",
];
const XML_MERGE_FIELDS: &[&str] = &[
    "source",
    "dest",
    "path",
    "array_mode",
    "key",
    "position",
    "defer",
    "auto-merge",
];

/// Sanitize control characters (newlines, ANSI escapes, etc.) in a YAML key
/// so malformed keys cannot inject fake lines into error messages or output.
fn sanitize_key(key: &str) -> String {
    key.chars()
        .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
        .collect()
}

/// Reject any field in `mapping` not listed in `accepted`, returning an
/// [`Error::ConfigParse`] naming the unknown field, the operator, and the
/// accepted fields (issue #378).
fn reject_unknown_fields(
    op_type: &str,
    mapping: &serde_yaml::Mapping,
    accepted: &[&str],
) -> Result<()> {
    for (key, _) in mapping {
        let key_display = key
            .as_str()
            .map(sanitize_key)
            .unwrap_or_else(|| format!("{key:?}"));
        if key.as_str().is_none_or(|k| !accepted.contains(&k)) {
            let hint = if accepted.is_empty() {
                format!("'{key_display}' is not a valid sibling key for '{op_type}'")
            } else {
                format!("Accepted fields: {}", accepted.join(", "))
            };
            return Err(Error::ConfigParse {
                message: format!("unknown field `{key_display}` in `{op_type}` operation"),
                hint: Some(hint),
            });
        }
    }
    Ok(())
}

/// Deserialize a merge operator settings struct, reporting any unknown key
/// with a precise `Error::ConfigParse` naming the operator and accepted fields.
fn parse_merge_op<T: serde::de::DeserializeOwned>(
    op_type: &str,
    value: serde_yaml::Value,
    accepted: &[&str],
) -> Result<T> {
    if let serde_yaml::Value::Mapping(ref map) = value {
        reject_unknown_fields(op_type, map, accepted)?;
    }
    serde_yaml::from_value(value).map_err(Error::Yaml)
}

/// Convert a YAML mapping to an Operation (handles original format)
fn convert_yaml_mapping_to_operation(map: serde_yaml::Mapping) -> Result<Operation> {
    let mut iter = map.into_iter();
    let (key, value) = iter.next().ok_or_else(|| Error::ConfigParse {
        message: "Empty operation mapping".to_string(),
        hint: None,
    })?;

    let op_type = key
        .as_str()
        .ok_or_else(|| Error::ConfigParse {
            message: "Operation key must be string".to_string(),
            hint: None,
        })?
        .to_string();

    // Collect remaining sibling keys so individual op arms can read recognized
    // siblings (e.g. `if-exists:` on `include:`) and reject unknown ones.
    let siblings: serde_yaml::Mapping = iter.collect();

    match op_type.as_str() {
        "repo" => {
            reject_unknown_fields(&op_type, &siblings, &[])?;
            // Special handling for repo operations since they may contain 'with' operations
            // that are also in the original format
            let mut repo_map = match value {
                serde_yaml::Value::Mapping(m) => m,
                _ => {
                    return Err(Error::ConfigParse {
                        message: "Repo operation must be a mapping".to_string(),
                        hint: Some("Use 'repo: {url: ..., ref: ...}' format".to_string()),
                    });
                }
            };
            reject_unknown_fields(&op_type, &repo_map, REPO_FIELDS)?;

            let url = repo_map
                .remove(serde_yaml::Value::String("url".to_string()))
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .ok_or_else(|| Error::ConfigParse {
                    message: "Repo operation missing url".to_string(),
                    hint: Some("Add 'url: https://github.com/...' to the repo block".to_string()),
                })?;

            let r#ref = repo_map
                .remove(serde_yaml::Value::String("ref".to_string()))
                .and_then(|v| v.as_str().map(|s| s.to_string()));

            let path = repo_map
                .remove(serde_yaml::Value::String("path".to_string()))
                .and_then(|v| v.as_str().map(|s| s.to_string()));

            let with = if let Some(with_value) =
                repo_map.remove(serde_yaml::Value::String("with".to_string()))
            {
                match with_value {
                    serde_yaml::Value::Sequence(seq) => {
                        let mut with_ops = Vec::new();
                        for item in seq {
                            if let serde_yaml::Value::Mapping(map) = item {
                                let op = convert_yaml_mapping_to_operation(map)?;
                                with_ops.push(op);
                            } else {
                                return Err(Error::ConfigParse {
                                    message: "With clause items must be mappings".to_string(),
                                    hint: None,
                                });
                            }
                        }
                        with_ops
                    }
                    _ => {
                        return Err(Error::ConfigParse {
                            message: "With clause must be a sequence".to_string(),
                            hint: Some("Use 'with: [{ include: [...] }, ...]' format".to_string()),
                        })
                    }
                }
            } else {
                Vec::new()
            };

            Ok(Operation::Repo {
                repo: RepoOp {
                    url,
                    r#ref,
                    path,
                    with,
                },
            })
        }
        "include" => {
            reject_unknown_fields(&op_type, &siblings, &["if-exists"])?;
            let patterns: Vec<String> = serde_yaml::from_value(value).map_err(Error::Yaml)?;
            let if_exists = extract_if_exists_sibling(&siblings)?;
            Ok(Operation::Include {
                include: IncludeOp {
                    patterns,
                    if_exists,
                },
                if_exists,
            })
        }
        "exclude" => {
            reject_unknown_fields(&op_type, &siblings, &[])?;
            let patterns: Vec<String> = serde_yaml::from_value(value).map_err(Error::Yaml)?;
            Ok(Operation::Exclude {
                exclude: ExcludeOp { patterns },
            })
        }
        "template" => {
            reject_unknown_fields(&op_type, &siblings, &[])?;
            let patterns: Vec<String> = serde_yaml::from_value(value).map_err(Error::Yaml)?;
            Ok(Operation::Template {
                template: TemplateOp { patterns },
            })
        }
        "rename" => {
            reject_unknown_fields(&op_type, &siblings, &[])?;
            if let serde_yaml::Value::Mapping(ref map) = value {
                reject_unknown_fields(&op_type, map, &["mappings"])?;
                let rename: RenameOp = serde_yaml::from_value(value).map_err(Error::Yaml)?;
                return Ok(Operation::Rename { rename });
            }
            // Try parsing as the current format first (Vec<RenameMapping>)
            match serde_yaml::from_value::<Vec<RenameMapping>>(value.clone()) {
                Ok(mappings) => Ok(Operation::Rename {
                    rename: RenameOp { mappings },
                }),
                Err(_) => {
                    // Reject multi-key mappings with unknown fields instead of
                    // falling through to legacy single-pair {regex: replacement} syntax.
                    if let serde_yaml::Value::Sequence(ref seq) = value {
                        for item in seq {
                            if let serde_yaml::Value::Mapping(ref map) = item {
                                if map.len() > 1 {
                                    reject_unknown_fields(&op_type, map, &["from", "to"])?;
                                }
                            }
                        }
                    }
                    // Fall back to original format: Vec<HashMap<String, String>>
                    // where each hashmap represents {"regex": "replacement"}
                    let original_mappings: Vec<std::collections::HashMap<String, String>> =
                        serde_yaml::from_value(value).map_err(Error::Yaml)?;

                    let mappings: Vec<RenameMapping> = original_mappings
                        .into_iter()
                        .map(|map| {
                            let mut iter = map.into_iter();
                            let (from, to) = iter.next().ok_or_else(|| Error::ConfigParse {
                                message: "Empty rename mapping".to_string(),
                                hint: Some("Use 'rename: [{ from: \"pattern\", to: \"replacement\" }]' format".to_string()),
                            })?;
                            Ok(RenameMapping { from, to })
                        })
                        .collect::<Result<Vec<_>>>()?;

                    Ok(Operation::Rename {
                        rename: RenameOp { mappings },
                    })
                }
            }
        }
        "tools" => {
            reject_unknown_fields(&op_type, &siblings, &[])?;
            if let serde_yaml::Value::Mapping(ref map) = value {
                reject_unknown_fields(&op_type, map, &["tools"])?;
                let tools: ToolsOp = serde_yaml::from_value(value).map_err(Error::Yaml)?;
                return Ok(Operation::Tools { tools });
            }
            // Try parsing as the current format first (Vec<Tool>)
            match serde_yaml::from_value::<Vec<Tool>>(value.clone()) {
                Ok(tools) => Ok(Operation::Tools {
                    tools: ToolsOp { tools },
                }),
                Err(_) => {
                    if let serde_yaml::Value::Sequence(ref seq) = value {
                        for item in seq {
                            if let serde_yaml::Value::Mapping(ref map) = item {
                                if map.len() > 1 {
                                    reject_unknown_fields(&op_type, map, &["name", "version"])?;
                                }
                            }
                        }
                    }
                    // Fall back to original format: Vec<HashMap<String, String>>
                    // where each hashmap represents {"tool_name": "version"}
                    let original_tools: Vec<std::collections::HashMap<String, String>> =
                        serde_yaml::from_value(value).map_err(Error::Yaml)?;

                    let tools: Vec<Tool> = original_tools
                        .into_iter()
                        .map(|map| {
                            let mut iter = map.into_iter();
                            let (name, version) =
                                iter.next().ok_or_else(|| Error::ConfigParse {
                                    message: "Empty tool specification".to_string(),
                                    hint: Some("Use 'tools: [{ name: \"tool\", version: \">=1.0\" }]' format".to_string()),
                                })?;
                            Ok(Tool { name, version })
                        })
                        .collect::<Result<Vec<_>>>()?;

                    Ok(Operation::Tools {
                        tools: ToolsOp { tools },
                    })
                }
            }
        }
        "template-vars" | "template_vars" => {
            reject_unknown_fields(&op_type, &siblings, &[])?;
            // Try parsing as the current format first (TemplateVars with vars field)
            match serde_yaml::from_value::<TemplateVars>(value.clone()) {
                Ok(template_vars) => Ok(Operation::TemplateVars { template_vars }),
                Err(_) => {
                    // Fall back to original format: direct HashMap<String, String>
                    let vars: std::collections::HashMap<String, String> =
                        serde_yaml::from_value(value).map_err(Error::Yaml)?;

                    Ok(Operation::TemplateVars {
                        template_vars: TemplateVars { vars },
                    })
                }
            }
        }
        "yaml" => {
            reject_unknown_fields(&op_type, &siblings, &[])?;
            let yaml = parse_merge_op(&op_type, value, YAML_MERGE_FIELDS)?;
            Ok(Operation::Yaml { yaml })
        }
        "json" => {
            reject_unknown_fields(&op_type, &siblings, &[])?;
            let json = parse_merge_op(&op_type, value, JSON_MERGE_FIELDS)?;
            Ok(Operation::Json { json })
        }
        "toml" => {
            reject_unknown_fields(&op_type, &siblings, &[])?;
            let toml = parse_merge_op(&op_type, value, TOML_MERGE_FIELDS)?;
            Ok(Operation::Toml { toml })
        }
        "ini" => {
            reject_unknown_fields(&op_type, &siblings, &[])?;
            let ini = parse_merge_op(&op_type, value, INI_MERGE_FIELDS)?;
            Ok(Operation::Ini { ini })
        }
        "markdown" => {
            reject_unknown_fields(&op_type, &siblings, &[])?;
            let markdown = parse_merge_op(&op_type, value, MARKDOWN_MERGE_FIELDS)?;
            Ok(Operation::Markdown { markdown })
        }
        "xml" => {
            reject_unknown_fields(&op_type, &siblings, &[])?;
            let xml = parse_merge_op(&op_type, value, XML_MERGE_FIELDS)?;
            Ok(Operation::Xml { xml })
        }
        "self" => {
            reject_unknown_fields(&op_type, &siblings, &[])?;
            // Self operations contain a sub-list of operations
            match value {
                serde_yaml::Value::Sequence(seq) => {
                    let mut operations = Vec::new();
                    for item in seq {
                        if let serde_yaml::Value::Mapping(map) = item {
                            let op = convert_yaml_mapping_to_operation(map)?;
                            operations.push(op);
                        } else {
                            return Err(Error::ConfigParse {
                                message: "Self clause items must be mappings".to_string(),
                                hint: None,
                            });
                        }
                    }
                    Ok(Operation::Self_ {
                        self_: SelfOp { operations },
                    })
                }
                _ => Err(Error::ConfigParse {
                    message: "Self operator must be a sequence of operations".to_string(),
                    hint: Some(
                        "Use 'self: [{ include: [...] }, ...]' format".to_string(),
                    ),
                }),
            }
        }
        _ => Err(Error::ConfigParse {
            message: format!("Unknown operation type: {}", op_type),
            hint: Some("Valid operations: repo, include, exclude, template, template-vars, rename, tools, yaml, json, toml, ini, markdown, xml, self".to_string()),
        }),
    }
}

/// Parse a Schema from a YAML file path
pub fn from_file<P: AsRef<std::path::Path>>(path: P) -> Result<Schema> {
    let content = std::fs::read_to_string(path).map_err(Error::Io)?;
    parse(&content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_simple_config() {
        let yaml = r#"
- repo:
    url: https://github.com/example/repo
    ref: main
- include:
    - "**/*"
    - "*.md"
- exclude:
    - ".git/**"
    - "*.tmp"
"#;

        let schema = parse(yaml).unwrap();
        assert_eq!(schema.len(), 3);

        match &schema[0] {
            Operation::Repo { repo } => {
                assert_eq!(repo.url, "https://github.com/example/repo");
                assert_eq!(repo.r#ref.as_deref(), Some("main"));
                assert!(repo.with.is_empty());
            }
            _ => panic!("Expected Repo operation"),
        }

        match &schema[1] {
            Operation::Include { include, .. } => {
                assert_eq!(include.patterns, vec!["**/*", "*.md"]);
            }
            _ => panic!("Expected Include operation"),
        }

        match &schema[2] {
            Operation::Exclude { exclude } => {
                assert_eq!(exclude.patterns, vec![".git/**", "*.tmp"]);
            }
            _ => panic!("Expected Exclude operation"),
        }
    }

    #[test]
    fn test_parse_rename_operation() {
        let yaml = r#"
- rename:
    mappings:
      - from: "badname/(.*)"
        to: "goodname/$1"
      - from: "^files/(.*)"
        to: "$1"
"#;

        let schema = parse(yaml).unwrap();
        assert_eq!(schema.len(), 1);

        match &schema[0] {
            Operation::Rename { rename } => {
                assert_eq!(rename.mappings.len(), 2);
                assert_eq!(rename.mappings[0].from, "badname/(.*)");
                assert_eq!(rename.mappings[0].to, "goodname/$1");
                assert_eq!(rename.mappings[1].from, "^files/(.*)");
                assert_eq!(rename.mappings[1].to, "$1");
            }
            _ => panic!("Expected Rename operation"),
        }
    }

    #[test]
    fn test_parse_invalid_yaml() {
        // A repo operation without a url is invalid (url is required).
        let invalid_yaml = r#"
- repo:
    ref: main
"#;

        let result = parse(invalid_yaml);
        match result {
            Err(crate::error::Error::ConfigParse { message, .. }) => {
                assert!(
                    message.contains("missing url"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("expected ConfigParse for missing url, got: {other:?}"),
        }
    }

    #[test]
    fn test_parse_empty_config() {
        let empty_yaml = "";
        let result = parse(empty_yaml);
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn test_parse_malformed_operation() {
        let malformed_yaml = r#"
- invalid_operation:
    some_field: value
"#;

        let result = parse(malformed_yaml);
        // This should fail because the YAML doesn't match any known operation variant
        assert!(result.is_err());
    }

    #[test]
    fn test_from_file_nonexistent() {
        let result = from_file("nonexistent_file.yaml");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_complex_config_with_all_operations() {
        let complex_yaml = r#"
- repo:
    url: https://github.com/example/repo
    ref: main
    with:
      - include:
          - "src/**/*"
- include:
    - "**/*.md"
    - "docs/**"
- exclude:
    - ".git/**"
    - "*.tmp"
- template:
    - "*.template"
- rename:
    mappings:
      - from: "old_(.*)"
        to: "new_$1"
- tools:
    tools:
      - name: rustc
        version: ">=1.70"
- template_vars:
    vars:
      project_name: "my-project"
- yaml:
    source: "config.yaml"
    dest: "merged.yaml"
    path: "$.config"
    array_mode: append
- json:
    source: "data.json"
    dest: "config.json"
    path: "$.data"
- toml:
    source: "settings.toml"
    dest: "config.toml"
    path: "package"
- ini:
    source: "config.ini"
    dest: "merged.ini"
    section: "main"
    append: true
- markdown:
    source: "readme.md"
    dest: "README.md"
    section: "Features"
    append: false
    level: 2
"#;

        let schema = parse(complex_yaml).unwrap();
        assert_eq!(schema.len(), 12);

        // Verify a few key operations
        match &schema[0] {
            Operation::Repo { repo } => {
                assert_eq!(repo.url, "https://github.com/example/repo");
                assert_eq!(repo.r#ref.as_deref(), Some("main"));
                assert_eq!(repo.with.len(), 1);
            }
            _ => panic!("Expected Repo operation"),
        }

        match &schema[1] {
            Operation::Include { include, .. } => {
                assert_eq!(include.patterns, vec!["**/*.md", "docs/**"]);
            }
            _ => panic!("Expected Include operation"),
        }

        match &schema[4] {
            Operation::Rename { rename } => {
                assert_eq!(rename.mappings.len(), 1);
                assert_eq!(rename.mappings[0].from, "old_(.*)");
                assert_eq!(rename.mappings[0].to, "new_$1");
            }
            _ => panic!("Expected Rename operation"),
        }
    }

    #[test]
    fn test_parse_nested_repo_operations() {
        let nested_yaml = r#"
- repo:
    url: https://github.com/parent/repo
    ref: v1.0.0
    with:
      - repo:
          url: https://github.com/child/repo
          ref: main
          with:
            - include:
                - "src/**"
      - exclude:
          - "tests/**"
"#;

        let schema = parse(nested_yaml).unwrap();
        assert_eq!(schema.len(), 1);

        match &schema[0] {
            Operation::Repo { repo } => {
                assert_eq!(repo.url, "https://github.com/parent/repo");
                assert_eq!(repo.with.len(), 2);

                match &repo.with[0] {
                    Operation::Repo { repo: child_repo } => {
                        assert_eq!(child_repo.url, "https://github.com/child/repo");
                        assert_eq!(child_repo.with.len(), 1);
                    }
                    _ => panic!("Expected nested Repo operation"),
                }

                match &repo.with[1] {
                    Operation::Exclude { exclude } => {
                        assert_eq!(exclude.patterns, vec!["tests/**"]);
                    }
                    _ => panic!("Expected Exclude operation"),
                }
            }
            _ => panic!("Expected Repo operation"),
        }
    }

    #[test]
    fn test_default_header_level() {
        assert_eq!(default_header_level(), 2);
    }

    #[test]
    fn test_parse_schema_yaml_examples() {
        // Test that all the YAML examples in schema.yaml can be parsed
        // This extracts the actual YAML content from the commented schema file

        // Test repo operation with with clause (original format)
        let repo_yaml = r#"
- repo:
    url: https://github.com/shakefu/commonrepo
    ref: v1.1.0
    with:
      - include: [.*]
      - exclude: [.gitignore]
      - rename: [{".*\\.md": "docs/%[1]s"}]
"#;
        let schema = parse(repo_yaml).expect("Failed to parse repo example from schema.yaml");
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::Repo { repo } => {
                assert_eq!(repo.url, "https://github.com/shakefu/commonrepo");
                assert_eq!(repo.r#ref.as_deref(), Some("v1.1.0"));
                assert_eq!(repo.with.len(), 3);
            }
            _ => panic!("Expected Repo operation"),
        }

        // Test include operation
        let include_yaml = r#"
- include:
    - "**/*"
    - .*/**/*
    - .gitignore
"#;
        let schema = parse(include_yaml).expect("Failed to parse include example from schema.yaml");
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::Include { include, .. } => {
                assert_eq!(include.patterns, vec!["**/*", ".*/**/*", ".gitignore"]);
            }
            _ => panic!("Expected Include operation"),
        }

        // Test exclude operation
        let exclude_yaml = r#"
- exclude:
    - .github/workflows/template_*
    - "**/*.md"
"#;
        let schema = parse(exclude_yaml).expect("Failed to parse exclude example from schema.yaml");
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::Exclude { exclude } => {
                assert_eq!(
                    exclude.patterns,
                    vec![".github/workflows/template_*", "**/*.md"]
                );
            }
            _ => panic!("Expected Exclude operation"),
        }

        // Test template operation
        let template_yaml = r#"
- template:
    - "templates/**"
"#;
        let schema =
            parse(template_yaml).expect("Failed to parse template example from schema.yaml");
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::Template { template } => {
                assert_eq!(template.patterns, vec!["templates/**"]);
            }
            _ => panic!("Expected Template operation"),
        }

        // Test rename operation (original compact format)
        let rename_yaml = r#"
- rename:
    - "badname/(.*)": "goodname/%[1]s"
    - "^files/(.*)": "%[1]s"
    - "parent/([^/]+)/dir/(.*)": "%[1]s/%[2]s"
    - "(.*\\.md)": "docs/%[1]s"
"#;
        let schema = parse(rename_yaml).expect("Failed to parse rename example from schema.yaml");
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::Rename { rename } => {
                assert_eq!(rename.mappings.len(), 4);
                assert_eq!(rename.mappings[0].from, "badname/(.*)");
                assert_eq!(rename.mappings[0].to, "goodname/%[1]s");
                assert_eq!(rename.mappings[1].from, "^files/(.*)");
                assert_eq!(rename.mappings[1].to, "%[1]s");
            }
            _ => panic!("Expected Rename operation"),
        }

        // Test tools operation
        let tools_yaml = r#"
- tools:
    - pre-commit: "*"
    - rustc: ">=1.70"
    - python: "^3.9"
    - node: "~18.0"
"#;
        let schema = parse(tools_yaml).expect("Failed to parse tools example from schema.yaml");
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::Tools { tools } => {
                assert_eq!(tools.tools.len(), 4);
                assert_eq!(tools.tools[0].name, "pre-commit");
                assert_eq!(tools.tools[0].version, "*");
                assert_eq!(tools.tools[1].name, "rustc");
                assert_eq!(tools.tools[1].version, ">=1.70");
            }
            _ => panic!("Expected Tools operation"),
        }

        // Test template-vars operation
        let template_vars_yaml = r#"
- template-vars:
    project: myprojectname
"#;
        let schema = parse(template_vars_yaml)
            .expect("Failed to parse template-vars example from schema.yaml");
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::TemplateVars { template_vars } => {
                assert_eq!(
                    template_vars.vars.get("project"),
                    Some(&"myprojectname".to_string())
                );
            }
            _ => panic!("Expected TemplateVars operation"),
        }

        // Test yaml merge operation
        let yaml_yaml = r#"
- yaml:
    source: fragment.yml
    dest: config.yml
    path: metadata.labels
    array_mode: append
"#;
        let schema = parse(yaml_yaml).expect("Failed to parse yaml merge example from schema.yaml");
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::Yaml { yaml } => {
                assert_eq!(yaml.source.as_deref(), Some("fragment.yml"));
                assert_eq!(yaml.dest.as_deref(), Some("config.yml"));
                assert_eq!(yaml.path.as_deref(), Some("metadata.labels"));
                assert_eq!(yaml.array_mode, ArrayMergeMode::Append);
            }
            _ => panic!("Expected Yaml operation"),
        }

        // Test json merge operation
        let json_yaml = r#"
- json:
    source: fragment.json
    dest: package.json
    path: dependencies
    array_mode: append
    position: end
"#;
        let schema = parse(json_yaml).expect("Failed to parse json merge example from schema.yaml");
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::Json { json } => {
                assert_eq!(json.source.as_deref(), Some("fragment.json"));
                assert_eq!(json.dest.as_deref(), Some("package.json"));
                assert_eq!(json.path, Some("dependencies".to_string()));
                assert_eq!(json.array_mode, ArrayMergeMode::Append);
                assert_eq!(json.position, InsertPosition::End);
            }
            _ => panic!("Expected Json operation"),
        }

        // Test toml merge operation
        let toml_yaml = r#"
- toml:
    source: fragment.toml
    dest: Cargo.toml
    path: dependencies
    array_mode: append
    preserve-comments: true
"#;
        let schema = parse(toml_yaml).expect("Failed to parse toml merge example from schema.yaml");
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::Toml { toml } => {
                assert_eq!(toml.source.as_deref(), Some("fragment.toml"));
                assert_eq!(toml.dest.as_deref(), Some("Cargo.toml"));
                assert_eq!(toml.path.as_deref(), Some("dependencies"));
                assert_eq!(toml.array_mode, ArrayMergeMode::Append);
                assert!(toml.preserve_comments);
            }
            _ => panic!("Expected Toml operation"),
        }

        // Test ini merge operation
        let ini_yaml = r#"
- ini:
    source: fragment.ini
    dest: config.ini
    section: database
    append: true
    allow-duplicates: false
"#;
        let schema = parse(ini_yaml).expect("Failed to parse ini merge example from schema.yaml");
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::Ini { ini } => {
                assert_eq!(ini.source.as_deref(), Some("fragment.ini"));
                assert_eq!(ini.dest.as_deref(), Some("config.ini"));
                assert_eq!(ini.section, Some("database".to_string()));
                assert!(ini.append);
                assert!(!ini.allow_duplicates);
            }
            _ => panic!("Expected Ini operation"),
        }

        // Test markdown merge operation
        let markdown_yaml = r#"
- markdown:
    source: fragment.md
    dest: README.md
    section: "Installation"
    append: true
    level: 2
    position: end
    create-section: true
"#;
        let schema =
            parse(markdown_yaml).expect("Failed to parse markdown merge example from schema.yaml");
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::Markdown { markdown } => {
                assert_eq!(markdown.source.as_deref(), Some("fragment.md"));
                assert_eq!(markdown.dest.as_deref(), Some("README.md"));
                assert_eq!(markdown.section, "Installation");
                assert!(markdown.append);
                assert_eq!(markdown.level, 2);
                assert_eq!(markdown.position, InsertPosition::End);
                assert!(markdown.create_section);
            }
            _ => panic!("Expected Markdown operation"),
        }

        println!("✅ All schema.yaml examples parse successfully!");
    }

    #[test]
    fn test_parse_original_format() {
        // Test parsing the original user-friendly format (without nested field names)
        let yaml = r#"
- repo:
    url: https://github.com/example/repo
    ref: main
    with:
    - include: [".*"]
    - exclude: [".git/**"]
    - rename: [{"old_(.*)": "new_$1"}]
    - tools: [{name: "rustc", version: ">=1.70"}]
- include: ["src/**", "tests/**"]
- template: ["templates/**"]
"#;

        let schema = parse_original_format(yaml).expect("Failed to parse original format");

        assert_eq!(schema.len(), 3);

        // Check repo operation
        match &schema[0] {
            Operation::Repo { repo } => {
                assert_eq!(repo.url, "https://github.com/example/repo");
                assert_eq!(repo.r#ref.as_deref(), Some("main"));
                assert_eq!(repo.with.len(), 4);

                // Check include in with clause (original format)
                match &repo.with[0] {
                    Operation::Include { include, .. } => {
                        assert_eq!(include.patterns, vec![".*"]);
                    }
                    _ => panic!("Expected Include operation"),
                }

                // Check exclude in with clause (original format)
                match &repo.with[1] {
                    Operation::Exclude { exclude } => {
                        assert_eq!(exclude.patterns, vec![".git/**"]);
                    }
                    _ => panic!("Expected Exclude operation"),
                }

                // Check rename in with clause (original format)
                match &repo.with[2] {
                    Operation::Rename { rename } => {
                        assert_eq!(rename.mappings.len(), 1);
                        assert_eq!(rename.mappings[0].from, "old_(.*)");
                        assert_eq!(rename.mappings[0].to, "new_$1");
                    }
                    _ => panic!("Expected Rename operation"),
                }

                // Check tools in with clause (original format)
                match &repo.with[3] {
                    Operation::Tools { tools } => {
                        assert_eq!(tools.tools.len(), 1);
                        assert_eq!(tools.tools[0].name, "rustc");
                        assert_eq!(tools.tools[0].version, ">=1.70");
                    }
                    _ => panic!("Expected Tools operation"),
                }
            }
            _ => panic!("Expected Repo operation"),
        }

        // Check include operation (original format)
        match &schema[1] {
            Operation::Include { include, .. } => {
                assert_eq!(include.patterns, vec!["src/**", "tests/**"]);
            }
            _ => panic!("Expected Include operation"),
        }

        // Check template operation (original format)
        match &schema[2] {
            Operation::Template { template } => {
                assert_eq!(template.patterns, vec!["templates/**"]);
            }
            _ => panic!("Expected Template operation"),
        }
    }

    #[test]
    fn test_parse_yaml_value_not_mapping() {
        // Test parsing YAML where an operation is not a mapping (covers lines 295-296)
        let yaml = r#"
- "not a mapping"
"#;
        let result = parse(yaml);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Expected YAML mapping for operation"));
    }

    #[test]
    fn test_parse_empty_operation_mapping() {
        // Test parsing YAML with empty operation mapping (covers lines 307-308)
        let yaml = r#"
- {}
"#;
        let result = parse(yaml);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Empty operation mapping"));
    }

    #[test]
    fn test_parse_non_string_operation_key() {
        // Test parsing YAML where operation key is not a string (covers lines 311-312)
        let yaml = r#"
- 123: value
"#;
        let result = parse(yaml);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Operation key must be string"));
    }

    #[test]
    fn test_parse_repo_not_mapping() {
        // Test parsing YAML where repo operation is not a mapping (covers lines 322-323)
        let yaml = r#"
- repo: "not a mapping"
"#;
        let result = parse(yaml);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Repo operation must be a mapping"));
    }

    #[test]
    fn test_parse_with_clause_items_not_mappings() {
        // Test parsing YAML where with clause items are not mappings (covers lines 357-358)
        let yaml = r#"
- repo:
    url: https://github.com/example/repo
    ref: main
    with:
      - "not a mapping"
"#;
        let result = parse(yaml);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("With clause items must be mappings"));
    }

    #[test]
    fn test_parse_with_clause_not_sequence() {
        // Test parsing YAML where with clause is not a sequence (covers lines 365-366)
        let yaml = r#"
- repo:
    url: https://github.com/example/repo
    ref: main
    with: "not a sequence"
"#;
        let result = parse(yaml);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("With clause must be a sequence"));
    }

    #[test]
    fn test_parse_empty_rename_mapping() {
        // Test parsing YAML with empty rename mapping (covers line 418)
        let yaml = r#"
- rename: [{}]
"#;
        let result = parse(yaml);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Empty rename mapping"));
    }

    #[test]
    fn test_parse_empty_tool_specification() {
        // Test parsing YAML with empty tool specification (covers line 448)
        let yaml = r#"
- tools: [{}]
"#;
        let result = parse(yaml);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Empty tool specification"));
    }

    // ========================================================================
    // ArrayMergeMode Tests
    // ========================================================================

    mod array_merge_mode_tests {
        use super::*;

        #[test]
        fn test_array_merge_mode_default() {
            // Default should be Replace
            let mode = ArrayMergeMode::default();
            assert_eq!(mode, ArrayMergeMode::Replace);
        }

        #[test]
        fn test_yaml_merge_op_array_mode_default() {
            // Default array_mode should be Replace
            let op = YamlMergeOp {
                source: Some("s.yaml".to_string()),
                dest: Some("d.yaml".to_string()),
                ..Default::default()
            };
            assert_eq!(op.array_mode, ArrayMergeMode::Replace);
        }

        #[test]
        fn test_yaml_merge_op_array_mode_append() {
            let op = YamlMergeOp {
                source: Some("s.yaml".to_string()),
                dest: Some("d.yaml".to_string()),
                array_mode: ArrayMergeMode::Append,
                ..Default::default()
            };
            assert_eq!(op.array_mode, ArrayMergeMode::Append);
        }

        #[test]
        fn test_yaml_merge_op_array_mode_append_unique() {
            let op = YamlMergeOp {
                source: Some("s.yaml".to_string()),
                dest: Some("d.yaml".to_string()),
                array_mode: ArrayMergeMode::AppendUnique,
                ..Default::default()
            };
            assert_eq!(op.array_mode, ArrayMergeMode::AppendUnique);
        }

        #[test]
        fn test_parse_merge_by_key_with_explicit_key() {
            let yaml = r#"
- yaml:
    source: fragment.yml
    dest: .pre-commit-config.yaml
    array_mode: merge_by_key
    key: repo
"#;
            let config = parse(yaml).expect("merge_by_key op should parse");
            match &config[0] {
                Operation::Yaml { yaml } => {
                    assert_eq!(yaml.array_mode, ArrayMergeMode::MergeByKey);
                    assert_eq!(yaml.key.as_deref(), Some("repo"));
                }
                other => panic!("expected yaml op, got {:?}", other),
            }
        }

        #[test]
        fn test_validate_rejects_key_without_merge_by_key() {
            let op = YamlMergeOp {
                source: Some("s.yaml".to_string()),
                dest: Some("d.yaml".to_string()),
                array_mode: ArrayMergeMode::AppendUnique,
                key: Some("name".to_string()),
                ..Default::default()
            };
            let err = op.validate().expect_err("key requires merge_by_key");
            assert!(err.to_string().contains("merge_by_key"));
        }

        #[test]
        fn test_validate_accepts_key_with_merge_by_key() {
            let op = YamlMergeOp {
                source: Some("s.yaml".to_string()),
                dest: Some("d.yaml".to_string()),
                array_mode: ArrayMergeMode::MergeByKey,
                key: Some("name".to_string()),
                ..Default::default()
            };
            assert!(op.validate().is_ok());
        }

        #[test]
        fn test_parse_json_merge_by_key_with_explicit_key() {
            let yaml = r#"
- json:
    source: members.json
    dest: directory.json
    array_mode: merge_by_key
    key: email
"#;
            let config = parse(yaml).expect("json merge_by_key op should parse");
            match &config[0] {
                Operation::Json { json } => {
                    assert_eq!(json.array_mode, ArrayMergeMode::MergeByKey);
                    assert_eq!(json.key.as_deref(), Some("email"));
                }
                other => panic!("expected json op, got {:?}", other),
            }
        }

        #[test]
        fn test_json_validate_rejects_key_without_merge_by_key() {
            let op = JsonMergeOp {
                source: Some("s.json".to_string()),
                dest: Some("d.json".to_string()),
                array_mode: ArrayMergeMode::Append,
                key: Some("email".to_string()),
                ..Default::default()
            };
            let err = op.validate().expect_err("key requires merge_by_key");
            assert!(err.to_string().contains("merge_by_key"));
        }

        #[test]
        fn test_parse_toml_merge_by_key_with_explicit_key() {
            let yaml = r#"
- toml:
    source: mirrors.toml
    dest: .cargo/config.toml
    path: mirrors
    array_mode: merge_by_key
    key: url
"#;
            let config = parse(yaml).expect("toml merge_by_key op should parse");
            match &config[0] {
                Operation::Toml { toml } => {
                    assert_eq!(toml.array_mode, ArrayMergeMode::MergeByKey);
                    assert_eq!(toml.key.as_deref(), Some("url"));
                }
                other => panic!("expected toml op, got {:?}", other),
            }
        }

        #[test]
        fn test_toml_validate_rejects_key_without_merge_by_key() {
            let op = TomlMergeOp {
                source: Some("s.toml".to_string()),
                dest: Some("d.toml".to_string()),
                path: Some("mirrors".to_string()),
                array_mode: ArrayMergeMode::Replace,
                key: Some("url".to_string()),
                ..Default::default()
            };
            let err = op.validate().expect_err("key requires merge_by_key");
            assert!(err.to_string().contains("merge_by_key"));
        }

        #[test]
        fn test_parse_xml_merge_by_key_with_explicit_key() {
            let yaml = r#"
- xml:
    source: servers.xml
    dest: config.xml
    array_mode: merge_by_key
    key: host
"#;
            let config = parse(yaml).expect("xml merge_by_key op should parse");
            match &config[0] {
                Operation::Xml { xml } => {
                    assert_eq!(xml.array_mode, ArrayMergeMode::MergeByKey);
                    assert_eq!(xml.key.as_deref(), Some("host"));
                }
                other => panic!("expected xml op, got {:?}", other),
            }
        }

        #[test]
        fn test_xml_validate_rejects_key_without_merge_by_key() {
            let op = XmlMergeOp {
                source: Some("s.xml".to_string()),
                dest: Some("d.xml".to_string()),
                array_mode: ArrayMergeMode::AppendUnique,
                key: Some("host".to_string()),
                ..Default::default()
            };
            let err = op.validate().expect_err("key requires merge_by_key");
            assert!(err.to_string().contains("merge_by_key"));
        }

        #[test]
        fn test_toml_merge_op_array_mode_default() {
            let op = TomlMergeOp {
                source: Some("s.toml".to_string()),
                dest: Some("d.toml".to_string()),
                path: Some("section".to_string()),
                preserve_comments: false,
                array_mode: ArrayMergeMode::Replace,
                position: InsertPosition::End,
                key: None,
                defer: None,
                auto_merge: None,
            };
            assert_eq!(op.array_mode, ArrayMergeMode::Replace);
        }

        #[test]
        fn test_toml_merge_op_array_mode_append() {
            let op = TomlMergeOp {
                source: Some("s.toml".to_string()),
                dest: Some("d.toml".to_string()),
                path: Some("section".to_string()),
                preserve_comments: false,
                array_mode: ArrayMergeMode::Append,
                position: InsertPosition::End,
                key: None,
                defer: None,
                auto_merge: None,
            };
            assert_eq!(op.array_mode, ArrayMergeMode::Append);
        }

        #[test]
        fn test_toml_merge_op_array_mode_append_unique() {
            let op = TomlMergeOp {
                source: Some("s.toml".to_string()),
                dest: Some("d.toml".to_string()),
                path: Some("section".to_string()),
                preserve_comments: false,
                array_mode: ArrayMergeMode::AppendUnique,
                position: InsertPosition::End,
                key: None,
                defer: None,
                auto_merge: None,
            };
            assert_eq!(op.array_mode, ArrayMergeMode::AppendUnique);
        }
    }

    // ========================================================================
    // Merge Configuration Parsing Tests
    // ========================================================================

    mod merge_config_parsing_tests {
        use super::*;

        #[test]
        fn test_parse_yaml_merge_with_array_mode() {
            let yaml = r#"
- yaml:
    source: fragment.yaml
    dest: config.yaml
    path: data.items
    array_mode: append_unique
"#;
            let schema = parse(yaml).expect("Should parse YAML merge with array_mode");
            assert_eq!(schema.len(), 1);
            match &schema[0] {
                Operation::Yaml { yaml } => {
                    assert_eq!(yaml.source.as_deref(), Some("fragment.yaml"));
                    assert_eq!(yaml.dest.as_deref(), Some("config.yaml"));
                    assert_eq!(yaml.path, Some("data.items".to_string()));
                    assert_eq!(yaml.array_mode, ArrayMergeMode::AppendUnique);
                }
                _ => panic!("Expected Yaml operation"),
            }
        }

        #[test]
        fn test_parse_yaml_merge_with_replace_array_mode() {
            let yaml = r#"
- yaml:
    source: fragment.yaml
    dest: config.yaml
    array_mode: replace
"#;
            let schema = parse(yaml).expect("Should parse YAML merge");
            match &schema[0] {
                Operation::Yaml { yaml } => {
                    assert_eq!(yaml.array_mode, ArrayMergeMode::Replace);
                }
                _ => panic!("Expected Yaml operation"),
            }
        }

        #[test]
        fn test_parse_yaml_merge_with_append_array_mode() {
            let yaml = r#"
- yaml:
    source: fragment.yaml
    dest: config.yaml
    array_mode: append
"#;
            let schema = parse(yaml).expect("Should parse YAML merge");
            match &schema[0] {
                Operation::Yaml { yaml } => {
                    assert_eq!(yaml.array_mode, ArrayMergeMode::Append);
                }
                _ => panic!("Expected Yaml operation"),
            }
        }

        #[test]
        fn test_parse_yaml_merge_defaults() {
            let yaml = r#"
- yaml:
    source: fragment.yaml
    dest: config.yaml
"#;
            let schema = parse(yaml).expect("Should parse YAML merge");
            match &schema[0] {
                Operation::Yaml { yaml } => {
                    assert_eq!(yaml.source.as_deref(), Some("fragment.yaml"));
                    assert_eq!(yaml.dest.as_deref(), Some("config.yaml"));
                    assert_eq!(yaml.path, None);
                    assert_eq!(yaml.array_mode, ArrayMergeMode::Replace);
                }
                _ => panic!("Expected Yaml operation"),
            }
        }

        #[test]
        fn test_parse_json_merge_with_position() {
            let yaml = r#"
- json:
    source: fragment.json
    dest: package.json
    path: dependencies
    position: start
    array_mode: append
"#;
            let schema = parse(yaml).expect("Should parse JSON merge");
            match &schema[0] {
                Operation::Json { json } => {
                    assert_eq!(json.source.as_deref(), Some("fragment.json"));
                    assert_eq!(json.dest.as_deref(), Some("package.json"));
                    assert_eq!(json.path, Some("dependencies".to_string()));
                    assert_eq!(json.position, InsertPosition::Start);
                    assert_eq!(json.array_mode, ArrayMergeMode::Append);
                }
                _ => panic!("Expected Json operation"),
            }
        }

        #[test]
        fn test_parse_json_merge_defaults() {
            let yaml = r#"
- json:
    source: fragment.json
    dest: package.json
"#;
            let schema = parse(yaml).expect("Should parse JSON merge");
            match &schema[0] {
                Operation::Json { json } => {
                    assert_eq!(json.path, None);
                    assert_eq!(json.position, InsertPosition::End);
                    assert_eq!(json.array_mode, ArrayMergeMode::Replace);
                }
                _ => panic!("Expected Json operation"),
            }
        }

        #[test]
        fn test_parse_toml_merge_with_preserve_comments() {
            let yaml = r#"
- toml:
    source: fragment.toml
    dest: Cargo.toml
    path: dependencies
    preserve-comments: true
    array_mode: append
"#;
            let schema = parse(yaml).expect("Should parse TOML merge");
            match &schema[0] {
                Operation::Toml { toml } => {
                    assert_eq!(toml.source.as_deref(), Some("fragment.toml"));
                    assert_eq!(toml.dest.as_deref(), Some("Cargo.toml"));
                    assert_eq!(toml.path.as_deref(), Some("dependencies"));
                    assert!(toml.preserve_comments);
                    assert_eq!(toml.array_mode, ArrayMergeMode::Append);
                }
                _ => panic!("Expected Toml operation"),
            }
        }

        #[test]
        fn test_parse_ini_merge_with_all_options() {
            let yaml = r#"
- ini:
    source: fragment.ini
    dest: config.ini
    section: database
    append: true
    allow-duplicates: true
"#;
            let schema = parse(yaml).expect("Should parse INI merge");
            match &schema[0] {
                Operation::Ini { ini } => {
                    assert_eq!(ini.source.as_deref(), Some("fragment.ini"));
                    assert_eq!(ini.dest.as_deref(), Some("config.ini"));
                    assert_eq!(ini.section, Some("database".to_string()));
                    assert!(ini.append);
                    assert!(ini.allow_duplicates);
                }
                _ => panic!("Expected Ini operation"),
            }
        }

        #[test]
        fn test_parse_ini_merge_defaults() {
            let yaml = r#"
- ini:
    source: fragment.ini
    dest: config.ini
"#;
            let schema = parse(yaml).expect("Should parse INI merge");
            match &schema[0] {
                Operation::Ini { ini } => {
                    assert_eq!(ini.section, None);
                    assert!(!ini.append);
                    assert!(!ini.allow_duplicates);
                }
                _ => panic!("Expected Ini operation"),
            }
        }

        #[test]
        fn test_parse_markdown_merge_with_all_options() {
            let yaml = r###"
- markdown:
    source: fragment.md
    dest: README.md
    section: "## Installation"
    append: true
    level: 3
    position: start
    create-section: true
"###;
            let schema = parse(yaml).expect("Should parse Markdown merge");
            match &schema[0] {
                Operation::Markdown { markdown } => {
                    assert_eq!(markdown.source.as_deref(), Some("fragment.md"));
                    assert_eq!(markdown.dest.as_deref(), Some("README.md"));
                    assert_eq!(markdown.section, "## Installation");
                    assert!(markdown.append);
                    assert_eq!(markdown.level, 3);
                    assert_eq!(markdown.position, InsertPosition::Start);
                    assert!(markdown.create_section);
                }
                _ => panic!("Expected Markdown operation"),
            }
        }

        #[test]
        fn test_parse_markdown_merge_defaults() {
            let yaml = r#"
- markdown:
    source: fragment.md
    dest: README.md
    section: Features
"#;
            let schema = parse(yaml).expect("Should parse Markdown merge");
            match &schema[0] {
                Operation::Markdown { markdown } => {
                    assert!(!markdown.append);
                    assert_eq!(markdown.level, 2); // default_header_level()
                    assert_eq!(markdown.position, InsertPosition::End);
                    assert!(!markdown.create_section);
                }
                _ => panic!("Expected Markdown operation"),
            }
        }

        #[test]
        fn test_parse_merge_ops_with_special_path_characters() {
            // Test that special characters in paths are handled correctly
            let yaml = r#"
- yaml:
    source: data.yaml
    dest: config.yaml
    path: "metadata.labels[\"special.key\"]"
"#;
            let schema = parse(yaml).expect("Should parse path with special characters");
            match &schema[0] {
                Operation::Yaml { yaml } => {
                    assert_eq!(
                        yaml.path,
                        Some("metadata.labels[\"special.key\"]".to_string())
                    );
                }
                _ => panic!("Expected Yaml operation"),
            }
        }

        #[test]
        fn test_parse_merge_ops_with_empty_path() {
            let yaml = r#"
- yaml:
    source: fragment.yaml
    dest: config.yaml
    path: ""
"#;
            let schema = parse(yaml).expect("Should parse empty path");
            match &schema[0] {
                Operation::Yaml { yaml } => {
                    assert_eq!(yaml.path, Some("".to_string()));
                }
                _ => panic!("Expected Yaml operation"),
            }
        }

        #[test]
        fn test_parse_multiple_merge_operations() {
            let yaml = r#"
- yaml:
    source: yaml-fragment.yaml
    dest: config.yaml
- json:
    source: json-fragment.json
    dest: package.json
- toml:
    source: toml-fragment.toml
    dest: Cargo.toml
    path: dependencies
- ini:
    source: ini-fragment.ini
    dest: config.ini
- markdown:
    source: md-fragment.md
    dest: README.md
    section: "Features"
"#;
            let schema = parse(yaml).expect("Should parse multiple merge operations");
            assert_eq!(schema.len(), 5);
            assert!(matches!(schema[0], Operation::Yaml { .. }));
            assert!(matches!(schema[1], Operation::Json { .. }));
            assert!(matches!(schema[2], Operation::Toml { .. }));
            assert!(matches!(schema[3], Operation::Ini { .. }));
            assert!(matches!(schema[4], Operation::Markdown { .. }));
        }
    }

    // ========================================================================
    // Invalid Merge Configuration Tests
    // ========================================================================

    mod invalid_merge_config_tests {
        use super::*;

        #[test]
        fn test_parse_yaml_merge_missing_source() {
            // source/dest are now Optional, validation happens at validate() time
            let op = YamlMergeOp {
                dest: Some("config.yaml".to_string()),
                ..Default::default()
            };
            let result = op.validate();
            assert!(result.is_err());
            assert!(result.unwrap_err().to_string().contains("source and dest"));
        }

        #[test]
        fn test_parse_yaml_merge_missing_dest() {
            let op = YamlMergeOp {
                source: Some("fragment.yaml".to_string()),
                ..Default::default()
            };
            let result = op.validate();
            assert!(result.is_err());
            assert!(result.unwrap_err().to_string().contains("source and dest"));
        }

        #[test]
        fn test_parse_json_merge_missing_source() {
            let op = JsonMergeOp {
                dest: Some("package.json".to_string()),
                ..Default::default()
            };
            let result = op.validate();
            assert!(result.is_err());
            assert!(result.unwrap_err().to_string().contains("source and dest"));
        }

        #[test]
        fn test_parse_json_merge_missing_dest() {
            let op = JsonMergeOp {
                source: Some("fragment.json".to_string()),
                ..Default::default()
            };
            let result = op.validate();
            assert!(result.is_err());
            assert!(result.unwrap_err().to_string().contains("source and dest"));
        }

        #[test]
        fn test_parse_toml_merge_without_path() {
            // TOML merge path is optional - merges at root if omitted
            let yaml = r#"
- toml:
    source: fragment.toml
    dest: Cargo.toml
"#;
            let result = parse(yaml);
            assert!(result.is_ok());
            let schema = result.unwrap();
            match &schema[0] {
                Operation::Toml { toml } => {
                    assert_eq!(toml.source.as_deref(), Some("fragment.toml"));
                    assert_eq!(toml.dest.as_deref(), Some("Cargo.toml"));
                    assert_eq!(toml.path, None); // path is optional, defaults to None
                }
                _ => panic!("Expected Toml operation"),
            }
        }

        #[test]
        fn test_parse_ini_merge_missing_source() {
            let op = IniMergeOp {
                dest: Some("config.ini".to_string()),
                ..Default::default()
            };
            let result = op.validate();
            assert!(result.is_err());
            assert!(result.unwrap_err().to_string().contains("source and dest"));
        }

        #[test]
        fn test_parse_markdown_merge_section_optional() {
            // Markdown merge section is optional (defaults to empty string)
            let yaml = r#"
- markdown:
    source: fragment.md
    dest: README.md
"#;
            let result = parse(yaml);
            assert!(result.is_ok());
            let ops = result.unwrap();
            match &ops[0] {
                Operation::Markdown { markdown } => {
                    assert_eq!(markdown.section, "");
                }
                _ => panic!("Expected Markdown operation"),
            }
        }

        #[test]
        fn test_parse_yaml_merge_invalid_array_mode() {
            let yaml = r#"
- yaml:
    source: fragment.yaml
    dest: config.yaml
    array_mode: invalid_mode
"#;
            let result = parse(yaml);
            assert!(result.is_err());
        }

        #[test]
        fn test_parse_markdown_invalid_level() {
            // Level should be a number, not a string
            let yaml = r#"
- markdown:
    source: fragment.md
    dest: README.md
    section: Features
    level: "two"
"#;
            let result = parse(yaml);
            assert!(result.is_err());
        }

        #[test]
        fn test_parse_ini_invalid_append() {
            // append should be a boolean
            let yaml = r#"
- ini:
    source: fragment.ini
    dest: config.ini
    append: "yes"
"#;
            let result = parse(yaml);
            assert!(result.is_err());
        }
    }

    // ========================================================================
    // Defer and Auto-Merge Tests
    // ========================================================================

    mod defer_auto_merge_tests {
        use super::*;

        #[test]
        fn test_auto_merge_implies_deferred() {
            let op = YamlMergeOp {
                auto_merge: Some("config.yaml".to_string()),
                ..Default::default()
            };
            assert!(op.is_deferred());
        }

        #[test]
        fn test_defer_true_is_deferred() {
            let op = YamlMergeOp {
                source: Some("s.yaml".to_string()),
                dest: Some("d.yaml".to_string()),
                defer: Some(true),
                ..Default::default()
            };
            assert!(op.is_deferred());
        }

        #[test]
        fn test_defer_false_not_deferred() {
            let op = YamlMergeOp {
                source: Some("s.yaml".to_string()),
                dest: Some("d.yaml".to_string()),
                defer: Some(false),
                ..Default::default()
            };
            assert!(!op.is_deferred());
        }

        #[test]
        fn test_no_defer_not_deferred() {
            let op = YamlMergeOp {
                source: Some("s.yaml".to_string()),
                dest: Some("d.yaml".to_string()),
                ..Default::default()
            };
            assert!(!op.is_deferred());
        }

        #[test]
        fn test_auto_merge_sets_source_and_dest() {
            let op = YamlMergeOp {
                auto_merge: Some("config.yaml".to_string()),
                ..Default::default()
            };
            assert_eq!(op.get_source(), Some("config.yaml"));
            assert_eq!(op.get_dest(), Some("config.yaml"));
        }

        #[test]
        fn test_auto_merge_conflicts_with_source() {
            let op = YamlMergeOp {
                auto_merge: Some("config.yaml".to_string()),
                source: Some("other.yaml".to_string()),
                ..Default::default()
            };
            let result = op.validate();
            assert!(result.is_err());
            assert!(result.unwrap_err().to_string().contains("auto-merge"));
        }

        #[test]
        fn test_auto_merge_conflicts_with_dest() {
            let op = YamlMergeOp {
                auto_merge: Some("config.yaml".to_string()),
                dest: Some("other.yaml".to_string()),
                ..Default::default()
            };
            let result = op.validate();
            assert!(result.is_err());
            assert!(result.unwrap_err().to_string().contains("auto-merge"));
        }

        #[test]
        fn test_auto_merge_validates_successfully() {
            let op = YamlMergeOp {
                auto_merge: Some("config.yaml".to_string()),
                ..Default::default()
            };
            assert!(op.validate().is_ok());
        }

        #[test]
        fn test_explicit_source_dest_validates_successfully() {
            let op = YamlMergeOp {
                source: Some("s.yaml".to_string()),
                dest: Some("d.yaml".to_string()),
                ..Default::default()
            };
            assert!(op.validate().is_ok());
        }

        #[test]
        fn test_json_auto_merge() {
            let op = JsonMergeOp {
                auto_merge: Some("package.json".to_string()),
                ..Default::default()
            };
            assert!(op.is_deferred());
            assert_eq!(op.get_source(), Some("package.json"));
            assert_eq!(op.get_dest(), Some("package.json"));
            assert!(op.validate().is_ok());
        }

        #[test]
        fn test_toml_auto_merge() {
            let op = TomlMergeOp {
                auto_merge: Some("Cargo.toml".to_string()),
                path: Some("dependencies".to_string()),
                ..Default::default()
            };
            assert!(op.is_deferred());
            assert_eq!(op.get_source(), Some("Cargo.toml"));
            assert_eq!(op.get_dest(), Some("Cargo.toml"));
            assert!(op.validate().is_ok());
        }

        #[test]
        fn test_markdown_auto_merge() {
            let op = MarkdownMergeOp {
                auto_merge: Some("CLAUDE.md".to_string()),
                section: "Rules".to_string(),
                ..Default::default()
            };
            assert!(op.is_deferred());
            assert_eq!(op.get_source(), Some("CLAUDE.md"));
            assert_eq!(op.get_dest(), Some("CLAUDE.md"));
            assert!(op.validate().is_ok());
        }

        #[test]
        fn test_ini_auto_merge() {
            let op = IniMergeOp {
                auto_merge: Some("config.ini".to_string()),
                ..Default::default()
            };
            assert!(op.is_deferred());
            assert_eq!(op.get_source(), Some("config.ini"));
            assert_eq!(op.get_dest(), Some("config.ini"));
            assert!(op.validate().is_ok());
        }

        #[test]
        fn test_parse_yaml_with_auto_merge() {
            let yaml = r#"
- yaml:
    auto-merge: config.yaml
    path: metadata
"#;
            let ops = parse(yaml).unwrap();
            match &ops[0] {
                Operation::Yaml { yaml: op } => {
                    assert!(op.is_deferred());
                    assert_eq!(op.get_source(), Some("config.yaml"));
                    assert_eq!(op.get_dest(), Some("config.yaml"));
                }
                _ => panic!("Expected Yaml operation"),
            }
        }

        #[test]
        fn test_parse_yaml_with_defer() {
            let yaml = r#"
- yaml:
    source: fragment.yaml
    dest: config.yaml
    defer: true
"#;
            let ops = parse(yaml).unwrap();
            match &ops[0] {
                Operation::Yaml { yaml: op } => {
                    assert!(op.is_deferred());
                    assert_eq!(op.get_source(), Some("fragment.yaml"));
                    assert_eq!(op.get_dest(), Some("config.yaml"));
                }
                _ => panic!("Expected Yaml operation"),
            }
        }

        #[test]
        fn test_parse_markdown_with_auto_merge() {
            let yaml =
                "- markdown:\n    auto-merge: CLAUDE.md\n    section: Rules\n    append: true\n";
            let ops = parse(yaml).unwrap();
            match &ops[0] {
                Operation::Markdown { markdown: op } => {
                    assert!(op.is_deferred());
                    assert_eq!(op.get_source(), Some("CLAUDE.md"));
                }
                _ => panic!("Expected Markdown operation"),
            }
        }

        // Tests for Operation::is_deferred() method
        #[test]
        fn test_operation_is_deferred_yaml() {
            let op = Operation::Yaml {
                yaml: YamlMergeOp {
                    auto_merge: Some("config.yaml".to_string()),
                    ..Default::default()
                },
            };
            assert!(op.is_deferred());
        }

        #[test]
        fn test_operation_is_deferred_json() {
            let op = Operation::Json {
                json: JsonMergeOp {
                    defer: Some(true),
                    source: Some("s.json".to_string()),
                    dest: Some("d.json".to_string()),
                    ..Default::default()
                },
            };
            assert!(op.is_deferred());
        }

        #[test]
        fn test_operation_is_deferred_non_merge_op() {
            // Include operations cannot be deferred
            let op = Operation::Include {
                include: IncludeOp {
                    patterns: vec!["*.rs".to_string()],
                    if_exists: IfExists::Overwrite,
                },
                if_exists: IfExists::Overwrite,
            };
            assert!(!op.is_deferred());
        }

        #[test]
        fn test_operation_is_deferred_exclude_op() {
            // Exclude operations cannot be deferred
            let op = Operation::Exclude {
                exclude: ExcludeOp {
                    patterns: vec!["*.tmp".to_string()],
                },
            };
            assert!(!op.is_deferred());
        }

        #[test]
        fn test_operation_is_deferred_repo_op() {
            // Repo operations cannot be deferred
            let op = Operation::Repo {
                repo: RepoOp {
                    url: "https://example.com/repo".to_string(),
                    r#ref: Some("main".to_string()),
                    path: None,
                    with: vec![],
                },
            };
            assert!(!op.is_deferred());
        }

        #[test]
        fn test_operation_is_deferred_merge_without_defer() {
            // Merge op without defer flag should not be deferred
            let op = Operation::Yaml {
                yaml: YamlMergeOp {
                    source: Some("s.yaml".to_string()),
                    dest: Some("d.yaml".to_string()),
                    ..Default::default()
                },
            };
            assert!(!op.is_deferred());
        }
    }

    // ========================================================================
    // Builder Pattern Tests
    // ========================================================================

    mod builder_tests {
        use super::*;

        #[test]
        fn test_yaml_merge_op_builder() {
            let op = YamlMergeOp::new()
                .source("fragment.yaml")
                .dest("config.yaml")
                .path("metadata.labels")
                .array_mode(ArrayMergeMode::AppendUnique)
                .defer(true);

            assert_eq!(op.source.as_deref(), Some("fragment.yaml"));
            assert_eq!(op.dest.as_deref(), Some("config.yaml"));
            assert_eq!(op.path.as_deref(), Some("metadata.labels"));
            assert_eq!(op.array_mode, ArrayMergeMode::AppendUnique);
            assert_eq!(op.defer, Some(true));
            assert!(op.validate().is_ok());
        }

        #[test]
        fn test_yaml_merge_op_builder_auto_merge() {
            let op = YamlMergeOp::new()
                .auto_merge("config.yaml")
                .path("metadata");

            assert!(op.is_deferred());
            assert_eq!(op.get_source(), Some("config.yaml"));
            assert_eq!(op.get_dest(), Some("config.yaml"));
            assert!(op.validate().is_ok());
        }

        #[test]
        fn test_json_merge_op_builder() {
            let op = JsonMergeOp::new()
                .source("fragment.json")
                .dest("package.json")
                .path("dependencies")
                .array_mode(ArrayMergeMode::Append)
                .position(InsertPosition::End);

            assert_eq!(op.source.as_deref(), Some("fragment.json"));
            assert_eq!(op.dest.as_deref(), Some("package.json"));
            assert_eq!(op.path.as_deref(), Some("dependencies"));
            assert_eq!(op.array_mode, ArrayMergeMode::Append);
            assert_eq!(op.position, InsertPosition::End);
            assert!(op.validate().is_ok());
        }

        #[test]
        fn test_toml_merge_op_builder() {
            let op = TomlMergeOp::new()
                .source("fragment.toml")
                .dest("Cargo.toml")
                .path("dependencies")
                .array_mode(ArrayMergeMode::Append)
                .preserve_comments(true);

            assert_eq!(op.source.as_deref(), Some("fragment.toml"));
            assert_eq!(op.dest.as_deref(), Some("Cargo.toml"));
            assert_eq!(op.path.as_deref(), Some("dependencies"));
            assert_eq!(op.array_mode, ArrayMergeMode::Append);
            assert!(op.preserve_comments);
            assert!(op.validate().is_ok());
        }

        #[test]
        fn test_ini_merge_op_builder() {
            let op = IniMergeOp::new()
                .source("fragment.ini")
                .dest("config.ini")
                .section("database")
                .append(true)
                .allow_duplicates(true);

            assert_eq!(op.source.as_deref(), Some("fragment.ini"));
            assert_eq!(op.dest.as_deref(), Some("config.ini"));
            assert_eq!(op.section.as_deref(), Some("database"));
            assert!(op.append);
            assert!(op.allow_duplicates);
            assert!(op.validate().is_ok());
        }

        #[test]
        fn test_markdown_merge_op_builder() {
            let op = MarkdownMergeOp::new()
                .source("fragment.md")
                .dest("README.md")
                .section("Installation")
                .level(3)
                .position(InsertPosition::End)
                .append(true)
                .create_section(true);

            assert_eq!(op.source.as_deref(), Some("fragment.md"));
            assert_eq!(op.dest.as_deref(), Some("README.md"));
            assert_eq!(op.section, "Installation");
            assert_eq!(op.level, 3);
            assert_eq!(op.position, InsertPosition::End);
            assert!(op.append);
            assert!(op.create_section);
            assert!(op.validate().is_ok());
        }

        #[test]
        fn test_builder_chain_validates() {
            // Ensure builders create valid configurations
            let yaml = YamlMergeOp::new().source("s.yaml").dest("d.yaml");
            assert!(yaml.validate().is_ok());

            let json = JsonMergeOp::new().source("s.json").dest("d.json");
            assert!(json.validate().is_ok());

            let toml = TomlMergeOp::new().source("s.toml").dest("d.toml");
            assert!(toml.validate().is_ok());

            let ini = IniMergeOp::new().source("s.ini").dest("d.ini");
            assert!(ini.validate().is_ok());

            let md = MarkdownMergeOp::new()
                .source("s.md")
                .dest("d.md")
                .section("Test");
            assert!(md.validate().is_ok());
        }

        #[test]
        fn test_builder_new_returns_default() {
            // Ensure new() returns the same as Default::default()
            let yaml_new = YamlMergeOp::new();
            let yaml_default = YamlMergeOp::default();
            assert_eq!(yaml_new, yaml_default);

            let json_new = JsonMergeOp::new();
            let json_default = JsonMergeOp::default();
            assert_eq!(json_new, json_default);

            let toml_new = TomlMergeOp::new();
            let toml_default = TomlMergeOp::default();
            assert_eq!(toml_new, toml_default);

            let ini_new = IniMergeOp::new();
            let ini_default = IniMergeOp::default();
            assert_eq!(ini_new, ini_default);

            let md_new = MarkdownMergeOp::new();
            let md_default = MarkdownMergeOp::default();
            assert_eq!(md_new, md_default);
        }
    }

    #[test]
    fn test_parse_template_vars_in_with_clause() {
        let yaml = r#"
- repo:
    url: https://github.com/christmas-island/cr-semantic-release
    ref: main
    with:
      - template-vars:
          GH_APP_OWNER: my-cool-org
"#;
        let schema = parse(yaml).unwrap();
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::Repo { repo } => {
                assert_eq!(
                    repo.url,
                    "https://github.com/christmas-island/cr-semantic-release"
                );
                assert_eq!(repo.r#ref.as_deref(), Some("main"));
                assert_eq!(
                    repo.with.len(),
                    1,
                    "with: clause should have 1 operation, got: {:?}",
                    repo.with
                );
                match &repo.with[0] {
                    Operation::TemplateVars { template_vars } => {
                        assert_eq!(
                            template_vars.vars.get("GH_APP_OWNER"),
                            Some(&"my-cool-org".to_string())
                        );
                    }
                    other => panic!("Expected TemplateVars, got: {:?}", other),
                }
            }
            _ => panic!("Expected Repo operation"),
        }
    }

    #[test]
    fn test_parse_self_operator() {
        let yaml = r#"
- self:
    - repo:
        url: https://github.com/example/upstream
        ref: v1
    - exclude:
        - ".releaserc.yaml"
- include:
    - "src/**"
"#;
        let schema = parse(yaml).expect("should parse self operator");
        assert_eq!(schema.len(), 2);
        match &schema[0] {
            Operation::Self_ { self_ } => {
                assert_eq!(self_.operations.len(), 2);
            }
            other => panic!("expected Self_, got {:?}", other),
        }
    }

    #[test]
    fn test_self_operator_not_deferred() {
        let yaml = r#"
- self:
    - include:
        - "**/*"
"#;
        let schema = parse(yaml).unwrap();
        assert!(!schema[0].is_deferred());
    }

    #[test]
    fn test_parse_self_original_format() {
        let yaml = r#"
- self:
    - include:
        - "src/**"
    - exclude:
        - "*.tmp"
"#;
        let schema = parse_original_format(yaml).expect("should parse self in original format");
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::Self_ { self_ } => {
                assert_eq!(self_.operations.len(), 2);
            }
            other => panic!("expected Self_, got {:?}", other),
        }
    }

    #[test]
    fn test_validate_rejects_nested_self() {
        let yaml = r#"
- self:
    - self:
        - include:
            - "**/*"
"#;
        let result = parse(yaml);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("cannot be nested"), "Error was: {}", err);
    }

    #[test]
    fn test_validate_rejects_empty_self() {
        let yaml = r#"
- self: []
"#;
        let result = parse(yaml);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("at least one operation"), "Error was: {}", err);
    }

    #[test]
    fn test_insert_position_deserialize() {
        let start: InsertPosition = serde_yaml::from_str("start").unwrap();
        assert_eq!(start, InsertPosition::Start);
        let end: InsertPosition = serde_yaml::from_str("end").unwrap();
        assert_eq!(end, InsertPosition::End);
        let after: InsertPosition = serde_yaml::from_str("after: actions/checkout").unwrap();
        assert_eq!(after, InsertPosition::After("actions/checkout".into()));
        let before: InsertPosition = serde_yaml::from_str("before: lint").unwrap();
        assert_eq!(before, InsertPosition::Before("lint".into()));
    }

    #[test]
    fn test_insert_position_serialize_round_trip() {
        let cases = [
            (InsertPosition::Start, "start\n"),
            (InsertPosition::End, "end\n"),
            (
                InsertPosition::After("actions/checkout".into()),
                "after: actions/checkout\n",
            ),
            (InsertPosition::Before("lint".into()), "before: lint\n"),
        ];

        for (position, expected) in cases {
            let yaml = serde_yaml::to_string(&position).unwrap();
            assert_eq!(yaml, expected);
            let round_trip: InsertPosition = serde_yaml::from_str(&yaml).unwrap();
            assert_eq!(round_trip, position);
        }
    }

    #[test]
    fn test_parse_merge_by_key_position_after() {
        let yaml = r#"
- yaml:
    source: fragment.yml
    dest: ci.yaml
    array_mode: merge_by_key
    position:
      after: actions/checkout
"#;
        let schema = parse(yaml).expect("anchored position should parse");
        match &schema[0] {
            Operation::Yaml { yaml } => {
                assert_eq!(
                    yaml.position,
                    InsertPosition::After("actions/checkout".into())
                );
            }
            other => panic!("expected yaml op, got {:?}", other),
        }
    }

    #[test]
    fn test_validate_rejects_anchored_position_without_merge_by_key() {
        let op = YamlMergeOp {
            source: Some("s.yaml".to_string()),
            dest: Some("d.yaml".to_string()),
            array_mode: ArrayMergeMode::Append,
            position: InsertPosition::After("actions/checkout".into()),
            ..Default::default()
        };
        let err = op
            .validate()
            .expect_err("anchored position requires merge_by_key");
        assert!(err.to_string().contains("merge_by_key"));
    }

    #[test]
    fn test_validate_rejects_anchored_position_on_markdown() {
        let op = MarkdownMergeOp {
            source: Some("s.md".to_string()),
            dest: Some("d.md".to_string()),
            position: InsertPosition::Before("Installation".into()),
            ..Default::default()
        };
        let err = op.validate().expect_err("markdown has no keyed array");
        assert!(err.to_string().contains("merge_by_key"));
    }

    #[test]
    fn test_insert_position_default() {
        let pos = InsertPosition::default();
        assert_eq!(pos, InsertPosition::End);
    }

    mod merge_provenance_tests {
        use super::*;

        #[test]
        fn test_consumer_merge_without_upstream_produces_warning() {
            // Consumer has a JSON merge op with source "fragment.json"
            // No upstream declares a deferred merge for that source
            let consumer_config = vec![Operation::Json {
                json: JsonMergeOp {
                    source: Some("fragment.json".to_string()),
                    dest: Some("package.json".to_string()),
                    ..Default::default()
                },
            }];
            let upstream_deferred_ops: Vec<Operation> = vec![];

            let warnings = check_merge_provenance(&consumer_config, &upstream_deferred_ops);

            assert_eq!(warnings.len(), 1);
            assert_eq!(warnings[0].operation_index, 0);
            assert_eq!(warnings[0].source_path, "fragment.json");
        }

        #[test]
        fn test_consumer_merge_with_matching_upstream_no_warning() {
            // Consumer has a JSON merge op with source "fragment.json"
            // Upstream also declares a deferred merge for "fragment.json"
            let consumer_config = vec![Operation::Json {
                json: JsonMergeOp {
                    source: Some("fragment.json".to_string()),
                    dest: Some("package.json".to_string()),
                    ..Default::default()
                },
            }];
            let upstream_deferred_ops = vec![Operation::Json {
                json: JsonMergeOp {
                    source: Some("fragment.json".to_string()),
                    dest: Some("package.json".to_string()),
                    defer: Some(true),
                    ..Default::default()
                },
            }];

            let warnings = check_merge_provenance(&consumer_config, &upstream_deferred_ops);

            assert_eq!(warnings.len(), 0);
        }

        #[test]
        fn test_deferred_consumer_merge_is_not_warned() {
            // Consumer has a deferred merge op -- this is an upstream declaration,
            // not a consumer merge, so no provenance warning
            let consumer_config = vec![Operation::Yaml {
                yaml: YamlMergeOp {
                    source: Some("fragment.yaml".to_string()),
                    dest: Some("config.yaml".to_string()),
                    defer: Some(true),
                    ..Default::default()
                },
            }];
            let upstream_deferred_ops: Vec<Operation> = vec![];

            let warnings = check_merge_provenance(&consumer_config, &upstream_deferred_ops);

            assert_eq!(warnings.len(), 0);
        }

        #[test]
        fn test_non_merge_operations_are_skipped() {
            let consumer_config = vec![
                Operation::Exclude {
                    exclude: ExcludeOp {
                        patterns: vec!["*.tmp".to_string()],
                    },
                },
                Operation::Include {
                    include: IncludeOp {
                        patterns: vec!["src/**".to_string()],
                        if_exists: IfExists::Overwrite,
                    },
                    if_exists: IfExists::Overwrite,
                },
            ];
            let upstream_deferred_ops: Vec<Operation> = vec![];

            let warnings = check_merge_provenance(&consumer_config, &upstream_deferred_ops);

            assert_eq!(warnings.len(), 0);
        }

        #[test]
        fn test_multiple_consumer_merges_mixed_provenance() {
            // Two consumer merge ops: one has a matching upstream, one does not
            let consumer_config = vec![
                Operation::Json {
                    json: JsonMergeOp {
                        source: Some("known-fragment.json".to_string()),
                        dest: Some("output.json".to_string()),
                        ..Default::default()
                    },
                },
                Operation::Toml {
                    toml: TomlMergeOp {
                        source: Some("unknown-fragment.toml".to_string()),
                        dest: Some("config.toml".to_string()),
                        ..Default::default()
                    },
                },
            ];
            let upstream_deferred_ops = vec![Operation::Json {
                json: JsonMergeOp {
                    source: Some("known-fragment.json".to_string()),
                    dest: Some("output.json".to_string()),
                    defer: Some(true),
                    ..Default::default()
                },
            }];

            let warnings = check_merge_provenance(&consumer_config, &upstream_deferred_ops);

            assert_eq!(warnings.len(), 1);
            assert_eq!(warnings[0].operation_index, 1);
            assert_eq!(warnings[0].source_path, "unknown-fragment.toml");
        }

        #[test]
        fn test_upstream_auto_merge_matches_consumer_source() {
            // Upstream uses auto_merge shorthand, consumer uses explicit source
            let consumer_config = vec![Operation::Yaml {
                yaml: YamlMergeOp {
                    source: Some("config.yaml".to_string()),
                    dest: Some("config.yaml".to_string()),
                    ..Default::default()
                },
            }];
            let upstream_deferred_ops = vec![Operation::Yaml {
                yaml: YamlMergeOp {
                    auto_merge: Some("config.yaml".to_string()),
                    ..Default::default()
                },
            }];

            let warnings = check_merge_provenance(&consumer_config, &upstream_deferred_ops);

            assert_eq!(warnings.len(), 0);
        }

        #[test]
        fn test_xml_merge_is_recognized_as_merge_operation() {
            let xml_op = Operation::Xml {
                xml: XmlMergeOp {
                    source: Some("fragment.xml".to_string()),
                    dest: Some("config.xml".to_string()),
                    ..Default::default()
                },
            };
            assert!(xml_op.is_merge_operation());
        }

        #[test]
        fn test_xml_merge_triggers_provenance_warning() {
            // An XML consumer merge whose source is not in upstream deferred ops
            // should produce a provenance warning
            let consumer_config = vec![Operation::Xml {
                xml: XmlMergeOp {
                    source: Some("unknown-fragment.xml".to_string()),
                    dest: Some("config.xml".to_string()),
                    ..Default::default()
                },
            }];
            let upstream_deferred_ops: Vec<Operation> = vec![];

            let warnings = check_merge_provenance(&consumer_config, &upstream_deferred_ops);

            assert_eq!(warnings.len(), 1);
            assert_eq!(warnings[0].operation_index, 0);
            assert_eq!(warnings[0].source_path, "unknown-fragment.xml");
        }
    }

    #[test]
    fn repo_op_is_local_recognises_prefixes() {
        let cases = [
            ("./foo", true),
            ("../foo", true),
            ("/abs/foo", true),
            ("https://github.com/x/y", false),
            ("git@github.com:x/y.git", false),
            ("local", false),
            ("", false),
            ("./", true),
        ];
        for (url, expected) in cases {
            let op = RepoOp {
                url: url.to_string(),
                r#ref: None,
                path: None,
                with: vec![],
            };
            assert_eq!(op.is_local(), expected, "url={url}");
        }
    }

    #[test]
    fn validate_repo_ref_rejects_git_url_without_ref() {
        let schema: Schema = vec![Operation::Repo {
            repo: RepoOp {
                url: "https://github.com/foo/bar".to_string(),
                r#ref: None,
                path: None,
                with: vec![],
            },
        }];
        let result = validate_repo_ref(&schema);
        assert!(matches!(
            result,
            Err(Error::ConfigParse { ref message, .. }) if message.contains("missing ref")
        ));
    }

    #[test]
    fn validate_repo_ref_allows_local_without_ref() {
        let schema: Schema = vec![Operation::Repo {
            repo: RepoOp {
                url: "./sibling".to_string(),
                r#ref: None,
                path: None,
                with: vec![],
            },
        }];
        assert!(validate_repo_ref(&schema).is_ok());
    }

    #[test]
    fn validate_repo_ref_allows_local_with_ref_but_emits_warning() {
        testing_logger::setup();
        let schema: Schema = vec![Operation::Repo {
            repo: RepoOp {
                url: "./sibling".to_string(),
                r#ref: Some("main".to_string()),
                path: None,
                with: vec![],
            },
        }];
        assert!(validate_repo_ref(&schema).is_ok());
        testing_logger::validate(|captured_logs| {
            assert_eq!(captured_logs.len(), 1);
            assert_eq!(captured_logs[0].level, log::Level::Warn);
            assert!(captured_logs[0].body.contains("main"));
            assert!(captured_logs[0].body.contains("./sibling"));
        });
    }

    #[test]
    fn validate_repo_ref_allows_git_with_ref() {
        let schema: Schema = vec![Operation::Repo {
            repo: RepoOp {
                url: "https://github.com/foo/bar".to_string(),
                r#ref: Some("v1.0.0".to_string()),
                path: None,
                with: vec![],
            },
        }];
        assert!(validate_repo_ref(&schema).is_ok());
    }

    #[test]
    fn if_exists_default_is_overwrite() {
        let value: IfExists = Default::default();
        assert_eq!(value, IfExists::Overwrite);
    }

    #[test]
    fn if_exists_deserializes_overwrite_lowercase() {
        let parsed: IfExists = serde_yaml::from_str("overwrite").unwrap();
        assert_eq!(parsed, IfExists::Overwrite);
    }

    #[test]
    fn if_exists_deserializes_preserve_lowercase() {
        let parsed: IfExists = serde_yaml::from_str("preserve").unwrap();
        assert_eq!(parsed, IfExists::Preserve);
    }

    #[test]
    fn if_exists_deserializes_error_lowercase() {
        let parsed: IfExists = serde_yaml::from_str("error").unwrap();
        assert_eq!(parsed, IfExists::Error);
    }

    #[test]
    fn if_exists_rejects_invalid_value() {
        let result: std::result::Result<IfExists, _> = serde_yaml::from_str("garbage");
        assert!(result.is_err());
    }

    #[test]
    fn include_op_default_if_exists_is_overwrite() {
        let op = IncludeOp {
            patterns: vec!["src/**".to_string()],
            if_exists: IfExists::Overwrite,
        };
        assert_eq!(op.if_exists, IfExists::Overwrite);
        assert_eq!(op.patterns, vec!["src/**".to_string()]);
    }

    #[test]
    fn include_op_parses_bare_list_form() {
        let yaml = r#"
- "src/**"
- "*.md"
"#;
        let op: IncludeOp = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(op.patterns, vec!["src/**".to_string(), "*.md".to_string()]);
        assert_eq!(op.if_exists, IfExists::Overwrite);
    }

    #[test]
    fn include_op_serializes_to_bare_list() {
        let op = IncludeOp {
            patterns: vec!["src/**".to_string(), "*.md".to_string()],
            if_exists: IfExists::Preserve, // intentionally non-default to prove if_exists is NOT serialized
        };
        let yaml = serde_yaml::to_string(&op).unwrap();
        // Round-trip: parse it back and confirm we get a bare list (and if_exists drops back to Overwrite default)
        let parsed: IncludeOp = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(
            parsed.patterns,
            vec!["src/**".to_string(), "*.md".to_string()]
        );
        assert_eq!(parsed.if_exists, IfExists::Overwrite); // because Serialize never emitted if_exists
    }

    #[test]
    fn operation_include_variant_captures_if_exists_sibling() {
        let yaml = r#"
- include: ["src/**"]
  if-exists: preserve
"#;
        let schema: Schema = serde_yaml::from_str(yaml).unwrap();
        match &schema[0] {
            Operation::Include { if_exists, .. } => {
                assert_eq!(*if_exists, IfExists::Preserve);
            }
            _ => panic!("expected Operation::Include"),
        }
    }

    #[test]
    fn convert_yaml_mapping_include_reads_if_exists_sibling() {
        let yaml = r#"
- include: ["src/**"]
  if-exists: preserve
"#;
        let schema = parse_original_format(yaml).unwrap();
        match &schema[0] {
            Operation::Include { include, if_exists } => {
                assert_eq!(include.patterns, vec!["src/**".to_string()]);
                assert_eq!(*if_exists, IfExists::Preserve);
                assert_eq!(include.if_exists, IfExists::Preserve);
            }
            _ => panic!("expected Operation::Include"),
        }
    }

    #[test]
    fn convert_yaml_mapping_include_rejects_invalid_if_exists() {
        let yaml = r#"
- include: ["src/**"]
  if-exists: garbage
"#;
        let result = parse_original_format(yaml);
        assert!(result.is_err());
    }

    #[test]
    fn convert_yaml_mapping_include_reads_if_exists_overwrite() {
        let yaml = r#"
- include: ["src/**"]
  if-exists: overwrite
"#;
        let schema = parse_original_format(yaml).unwrap();
        match &schema[0] {
            Operation::Include { include, if_exists } => {
                assert_eq!(*if_exists, IfExists::Overwrite);
                assert_eq!(include.if_exists, IfExists::Overwrite);
            }
            _ => panic!("expected Operation::Include"),
        }
    }

    #[test]
    fn convert_yaml_mapping_include_reads_if_exists_error() {
        let yaml = r#"
- include: ["src/**"]
  if-exists: error
"#;
        let schema = parse_original_format(yaml).unwrap();
        match &schema[0] {
            Operation::Include { include, if_exists } => {
                assert_eq!(*if_exists, IfExists::Error);
                assert_eq!(include.if_exists, IfExists::Error);
            }
            _ => panic!("expected Operation::Include"),
        }
    }

    // Cross-task test: full normalize lands in Task 5.
    #[test]
    fn operation_include_parses_with_if_exists_sibling_standard_format() {
        let yaml = r#"
- include: ["src/**"]
  if-exists: preserve
"#;
        let schema: Schema = parse(yaml).unwrap();
        assert_eq!(schema.len(), 1);
        match &schema[0] {
            Operation::Include { include, .. } => {
                assert_eq!(include.patterns, vec!["src/**".to_string()]);
                assert_eq!(include.if_exists, IfExists::Preserve);
            }
            _ => panic!("expected Operation::Include"),
        }
    }

    #[test]
    fn normalize_recurses_into_repo_with() {
        let yaml = r#"
- repo:
    url: https://example.com/foo
    ref: main
    with:
      - include: ["**"]
        if-exists: preserve
"#;
        let schema = parse(yaml).unwrap();
        if let Operation::Repo { repo } = &schema[0] {
            if let Operation::Include { include, if_exists } = &repo.with[0] {
                assert_eq!(*if_exists, IfExists::Preserve);
                assert_eq!(include.if_exists, IfExists::Preserve);
            } else {
                panic!("expected Include in with");
            }
        } else {
            panic!("expected Repo");
        }
    }

    #[test]
    fn normalize_recurses_into_self_block() {
        let yaml = r#"
- self:
  - include: ["*.bak"]
    if-exists: preserve
"#;
        let schema = parse(yaml).unwrap();
        if let Operation::Self_ { self_ } = &schema[0] {
            if let Operation::Include { include, if_exists } = &self_.operations[0] {
                assert_eq!(*if_exists, IfExists::Preserve);
                assert_eq!(include.if_exists, IfExists::Preserve);
            } else {
                panic!("expected Include in self");
            }
        } else {
            panic!("expected Self_");
        }
    }

    #[test]
    fn parse_rejects_unknown_sibling_on_include() {
        let yaml = r#"
- include: ["src/**"]
  if-exits: preserve
"#;
        let err = parse(yaml).expect_err("unknown sibling key on include must fail");
        let msg = err.to_string();
        assert!(msg.contains("if-exits"), "error: {msg}");
        assert!(msg.contains("include"), "error: {msg}");
        assert!(
            msg.contains("if-exists"),
            "hint should list accepted fields: {msg}"
        );
    }

    #[test]
    fn reject_unknown_fields_sanitizes_control_characters() {
        let mut mapping = serde_yaml::Mapping::new();
        mapping.insert(
            serde_yaml::Value::String("if-exits\nFAKE".to_string()),
            serde_yaml::Value::String("preserve".to_string()),
        );
        let err = reject_unknown_fields("include", &mapping, &["if-exists"])
            .expect_err("unknown key with control char must fail");
        let msg = err.to_string();
        assert!(
            !msg.contains("if-exits\nFAKE"),
            "error must not contain literal newline from key: {msg:?}"
        );
        assert!(
            msg.contains('\u{FFFD}'),
            "error should replace control char with U+FFFD: {msg:?}"
        );
    }

    #[test]
    fn parse_rejects_unknown_sibling_on_repo_and_merge_ops() {
        for (op_name, bad_key, yaml) in [
            (
                "repo",
                "if-exists",
                "- repo:\n    url: https://example.com/foo\n    ref: main\n  if-exists: preserve\n",
            ),
            (
                "yaml",
                "also-bogus",
                "- yaml:\n    auto-merge: ci.yaml\n  also-bogus: true\n",
            ),
            ("exclude", "bogus", "- exclude: ['*.tmp']\n  bogus: 1\n"),
        ] {
            let err = parse(yaml).expect_err(&format!(
                "parse should return Err for unknown sibling on {op_name}"
            ));
            let msg = err.to_string();
            assert!(msg.contains(bad_key), "op {op_name}: error: {msg}");
            assert!(msg.contains(op_name), "op {op_name}: error: {msg}");
        }
    }

    #[test]
    fn parse_rejects_unknown_inner_fields_across_operators() {
        let cases: &[(&str, &str, &str, &str)] = &[
            (
                "repo",
                "- repo:\n    url: ../upstream\n    bogus: 1\n",
                "bogus",
                "url",
            ),
            (
                "yaml",
                "- yaml:\n    source: extra-hooks.yml\n    dest: .pre-commit-config.yaml\n    path: repos\n    append: true\n",
                "append",
                "array_mode",
            ),
            (
                "yaml",
                "- yaml:\n    auto-merge: ci.yaml\n    array-mode: append_unique\n",
                "array-mode",
                "array_mode",
            ),
            (
                "json",
                "- json:\n    auto-merge: package.json\n    nonsense: true\n",
                "nonsense",
                "array_mode",
            ),
            (
                "toml",
                "- toml:\n    auto-merge: Cargo.toml\n    append: true\n",
                "append",
                "preserve-comments",
            ),
            (
                "ini",
                "- ini:\n    auto-merge: config.ini\n    bogus: 1\n",
                "bogus",
                "allow-duplicates",
            ),
            (
                "markdown",
                "- markdown:\n    auto-merge: README.md\n    bogus: 1\n",
                "bogus",
                "create-section",
            ),
            (
                "xml",
                "- xml:\n    auto-merge: config.xml\n    nonsense: true\n",
                "nonsense",
                "array_mode",
            ),
            (
                "repo.with",
                "- repo:\n    url: ../upstream\n    with:\n      - yaml:\n          auto-merge: ci.yaml\n          append: true\n",
                "append",
                "array_mode",
            ),
            (
                "self",
                "- self:\n    - yaml:\n        source: a.yaml\n        dest: b.yaml\n        append: true\n",
                "append",
                "array_mode",
            ),
        ];

        for (label, yaml, bad_field, expected_hint) in cases {
            let err = parse(yaml).expect_err(&format!(
                "case {label}: unknown field `{bad_field}` must fail"
            ));
            let msg = err.to_string();
            assert!(
                msg.contains(bad_field),
                "case {label}: error should name `{bad_field}`, got: {msg}"
            );
            assert!(
                msg.contains(expected_hint),
                "case {label}: error hint should mention `{expected_hint}`, got: {msg}"
            );
        }
    }

    #[test]
    fn convert_yaml_mapping_include_rejects_non_string_if_exists() {
        let yaml = r#"
- include: ["src/**"]
  if-exists: 42
"#;
        let result = parse_original_format(yaml);
        assert!(
            result.is_err(),
            "non-string if-exists value should error: got {:?}",
            result
        );
    }
}
