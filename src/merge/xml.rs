//! XML merge operations
//!
//! Merges XML documents with support for path navigation, recursive deep
//! merging, namespace-aware element matching, and repeated element handling.

use log::warn;
use xot::Xot;

use super::keyed::{
    item_matches_anchor, log_replacement, plan_keyed_merge, resolve_key, KeyedItems, MergeSite,
};
use super::{
    read_file_as_string, read_file_as_string_optional, write_string_to_file, PathSegment,
    XML_KEY_ATTRIBUTE_CANDIDATES,
};
use crate::config::{ArrayMergeMode, InsertPosition, XmlMergeOp};
use crate::error::{Error, Result};
use crate::filesystem::MemoryFS;

#[cfg(test)]
use crate::filesystem::File;

/// Settings and diagnostic metadata for one XML merge.
pub(crate) struct XmlMergeContext<'a> {
    mode: ArrayMergeMode,
    position: InsertPosition,
    array_key: Option<&'a str>,
    path: &'a str,
    src_file: &'a str,
    dst_file: &'a str,
}

impl<'a> XmlMergeContext<'a> {
    /// The same context one element level down.
    fn child(&self, path: &'a str) -> Self {
        Self {
            path,
            mode: self.mode,
            position: self.position.clone(),
            array_key: self.array_key,
            src_file: self.src_file,
            dst_file: self.dst_file,
        }
    }

    fn site(&self) -> MergeSite<'a> {
        MergeSite {
            path: self.path,
            src_file: self.src_file,
            dst_file: self.dst_file,
        }
    }
}

/// Navigate to a specific path within an XML tree, returning the target element.
///
/// Path segments map to element local names. For example, path "project.dependencies"
/// navigates to the first `<dependencies>` child of the first `<project>` element.
/// Creates intermediate elements as needed for missing path segments.
pub fn navigate_xml_path(
    xot: &mut Xot,
    node: xot::Node,
    path: &[PathSegment],
) -> Result<xot::Node> {
    let mut current = node;
    for segment in path {
        match segment {
            PathSegment::Key(name) => {
                // Find existing child element with this local name
                let name_id = xot.add_name(name);
                let existing = xot
                    .children(current)
                    .find(|&child| xot.element(child).is_some_and(|el| el.name() == name_id));
                match existing {
                    Some(child) => current = child,
                    None => {
                        // Create intermediate element
                        let new_el = xot.new_element(name_id);
                        xot.append(current, new_el).map_err(|e| Error::Merge {
                            operation: "xml merge".to_string(),
                            message: format!("Failed to create element '{}': {}", name, e),
                        })?;
                        current = new_el;
                    }
                }
            }
            PathSegment::Index(_) => {
                return Err(Error::Merge {
                    operation: "xml merge".to_string(),
                    message: "Array index path segments are not supported for XML navigation"
                        .to_string(),
                });
            }
        }
    }
    Ok(current)
}

/// Recursively merge source element children into target element.
///
/// Elements merge by matching on (local name, namespace URI). Unique source
/// children are appended. Source attributes override target attributes.
/// Repeated siblings with the same name use the unified array merge model.
/// Text content uses last-write-wins.
///
/// When the source content type differs from the target content type (text vs.
/// child elements), the source wins and a warning is emitted per the
/// `TypeMismatchReplace` spec rule.
pub fn merge_xml_elements(
    xot: &mut Xot,
    target: xot::Node,
    source: xot::Node,
    ctx: &XmlMergeContext<'_>,
) -> Result<()> {
    // Step 1: merge attributes — source attributes override target attributes
    merge_attributes(xot, target, source)?;

    // Step 2: collect source children by (name_id) to detect repeated elements
    let source_children: Vec<xot::Node> = xot.children(source).collect();

    // Group source element children by name_id
    let mut source_groups: Vec<(xot::NameId, Vec<xot::Node>)> = Vec::new();
    let mut seen_names: Vec<xot::NameId> = Vec::new();
    // Track non-element source children separately
    let mut source_text_content: Option<String> = None;
    // Full text of all direct text children, used to detect a no-op text
    // merge (the write path above only carries the last text node).
    let mut source_text_full = String::new();
    // Comments and PIs from source that need to be carried over
    let mut source_comments_and_pis: Vec<xot::Node> = Vec::new();

    for &child in &source_children {
        if let Some(el) = xot.element(child) {
            let name_id = el.name();
            if let Some(pos) = seen_names.iter().position(|&n| n == name_id) {
                source_groups[pos].1.push(child);
            } else {
                seen_names.push(name_id);
                source_groups.push((name_id, vec![child]));
            }
        } else if let Some(text) = xot.text_str(child) {
            source_text_content = Some(text.to_string());
            source_text_full.push_str(text);
        } else if xot.is_comment(child) || xot.is_processing_instruction(child) {
            source_comments_and_pis.push(child);
        }
    }

    // Check target content type for type mismatch detection
    let target_has_elements = xot
        .children(target)
        .any(|child| xot.element(child).is_some());
    let target_has_text = xot.children(target).any(|child| xot.text(child).is_some());
    let source_has_elements = !source_groups.is_empty();

    // Step 3: handle text content (last-write-wins from source)
    if let Some(src_text) = &source_text_content {
        if target_has_elements && !target_has_text {
            warn!(
                "{} -> {}: Type mismatch at path '{}': replacing child elements with text content",
                ctx.src_file, ctx.dst_file, ctx.path
            );
        }
        // Applying the text moves whitespace-only text nodes around even
        // when the element's text is identical, so a merge of a file with
        // itself would rewrite bytes without changing content (#376). Only
        // apply when the text actually differs.
        if child_text_content(xot, target) != source_text_full {
            apply_text_content(xot, target, src_text)?;
        }
    }

    // Step 4: carry over comments and processing instructions from source
    for &node in &source_comments_and_pis {
        clone_subtree_into(xot, target, node, None)?;
    }

    if source_has_elements && target_has_text && !target_has_elements {
        warn!(
            "{} -> {}: Type mismatch at path '{}': replacing text content with child elements",
            ctx.src_file, ctx.dst_file, ctx.path
        );
    }

    // Step 5: merge element children
    for (name_id, source_elems) in &source_groups {
        let (local_name, _ns) = xot.name_ns_str(*name_id);
        let child_path = if ctx.path.is_empty() {
            local_name.to_string()
        } else {
            format!("{}.{}", ctx.path, local_name)
        };
        let child_ctx = ctx.child(&child_path);

        let dest_elems: Vec<xot::Node> = xot
            .children(target)
            .filter(|&child| xot.element(child).is_some_and(|el| el.name() == *name_id))
            .collect();

        // Under merge_by_key a lone same-name pair is still a keyed list of
        // one: deciding by sibling count alone would deep-merge a consumer's
        // `<server name="cache">` with an upstream's `<server name="web">`,
        // overwriting the consumer's element instead of adding the upstream's
        // beside it, and would give a matched key a different (deep) result
        // than the repeated path. A pair with no key attribute on either side
        // is a single config element such as `<settings>` and keeps deep
        // merging.
        let keyed_pair = ctx.mode == ArrayMergeMode::MergeByKey && {
            let items = XmlItems { xot };
            source_elems
                .iter()
                .chain(dest_elems.iter())
                .any(|node| resolve_key(&items, node, ctx.array_key).is_some())
        };
        let is_repeated = source_elems.len() > 1 || dest_elems.len() > 1 || keyed_pair;

        if is_repeated {
            merge_repeated_elements(xot, target, &dest_elems, source_elems, *name_id, &child_ctx)?;
        } else if dest_elems.len() == 1 && source_elems.len() == 1 {
            merge_xml_elements(xot, dest_elems[0], source_elems[0], &child_ctx)?;
        } else {
            for &src_elem in source_elems {
                clone_subtree_into(xot, target, src_elem, None)?;
            }
        }
    }

    Ok(())
}

/// Merge attributes from source element onto target element.
/// Source attributes override target attributes with the same name.
fn merge_attributes(xot: &mut Xot, target: xot::Node, source: xot::Node) -> Result<()> {
    // Collect source attributes
    let source_attrs: Vec<(xot::NameId, String)> = xot
        .attributes(source)
        .iter()
        .map(|(name, value)| (name, value.to_string()))
        .collect();

    // Apply to target
    let mut target_attrs = xot.attributes_mut(target);
    for (name, value) in source_attrs {
        target_attrs.insert(name, value);
    }
    Ok(())
}

/// Concatenation of an element's direct text children (mixed-content aware,
/// unlike `text_content_str`, which also descends into child elements).
fn child_text_content(xot: &Xot, node: xot::Node) -> String {
    let mut out = String::new();
    for child in xot.children(node) {
        if let Some(text) = xot.text_str(child) {
            out.push_str(text);
        }
    }
    out
}

/// Set text content of an element, replacing any existing text child.
fn apply_text_content(xot: &mut Xot, target: xot::Node, text: &str) -> Result<()> {
    // Find and update existing text child, or create one
    let existing_text = xot
        .children(target)
        .find(|&child| xot.text(child).is_some());
    if let Some(text_node) = existing_text {
        xot.text_mut(text_node).unwrap().set(text);
    } else {
        xot.append_text(target, text).map_err(|e| Error::Merge {
            operation: "xml merge".to_string(),
            message: format!("Failed to set text content: {}", e),
        })?;
    }
    Ok(())
}

/// Handle repeated sibling elements using the unified array merge model.
fn merge_repeated_elements(
    xot: &mut Xot,
    parent: xot::Node,
    dest_elems: &[xot::Node],
    source_elems: &[xot::Node],
    name_id: xot::NameId,
    ctx: &XmlMergeContext<'_>,
) -> Result<()> {
    let position = &ctx.position;
    match ctx.mode {
        ArrayMergeMode::Replace => {
            // Remove all dest siblings with this name
            for &node in dest_elems {
                xot.remove(node).map_err(|e| Error::Merge {
                    operation: "xml merge".to_string(),
                    message: format!("Failed to remove element: {}", e),
                })?;
            }
            // Add source siblings
            for &src in source_elems {
                clone_subtree_into(xot, parent, src, None)?;
            }
        }
        ArrayMergeMode::Append => {
            match position {
                InsertPosition::Start => {
                    // Insert source siblings before the first dest sibling
                    let insert_before = dest_elems.first().copied();
                    for &src in source_elems {
                        clone_subtree_into(xot, parent, src, insert_before)?;
                    }
                }
                InsertPosition::End | InsertPosition::After(_) | InsertPosition::Before(_) => {
                    // Insert source siblings after the last dest sibling
                    let insert_after = dest_elems.last().copied();
                    // Find the node after the last dest element (if any)
                    let insert_before = insert_after.and_then(|n| xot.next_sibling(n));
                    for &src in source_elems {
                        clone_subtree_into(xot, parent, src, insert_before)?;
                    }
                }
            }
        }
        ArrayMergeMode::AppendUnique => {
            // Collect text content of existing dest elements
            let dest_texts: Vec<String> = dest_elems
                .iter()
                .map(|&node| xot.text_content_str(node).unwrap_or("").to_string())
                .collect();

            // Filter source elements whose text content is not in dest
            let unique_sources: Vec<xot::Node> = source_elems
                .iter()
                .filter(|&&node| {
                    let text = xot.text_content_str(node).unwrap_or("").to_string();
                    !dest_texts.contains(&text)
                })
                .copied()
                .collect();

            match position {
                InsertPosition::Start => {
                    let insert_before = dest_elems.first().copied();
                    for &src in &unique_sources {
                        clone_subtree_into(xot, parent, src, insert_before)?;
                    }
                }
                InsertPosition::End | InsertPosition::After(_) | InsertPosition::Before(_) => {
                    let insert_after = dest_elems.last().copied();
                    let insert_before = insert_after.and_then(|n| xot.next_sibling(n));
                    for &src in &unique_sources {
                        clone_subtree_into(xot, parent, src, insert_before)?;
                    }
                }
            }
        }
        ArrayMergeMode::MergeByKey => {
            // Keyed merge: a source element deep-merges into the same-name
            // dest element carrying an equal key attribute value, in place,
            // so consumer-added children and attributes survive the update
            // regardless of sibling count (issue #372). Keyless or
            // unmatched elements fall back to text-content uniqueness.
            let items = XmlItems { xot };
            let plan = plan_keyed_merge(&items, dest_elems, source_elems, ctx.array_key);
            let site = ctx.site();

            for replacement in &plan.replaced {
                let src = source_elems[replacement.source];
                let dst = dest_elems[replacement.dest];
                // The log decision compares the element before and after
                // the merge: a consumer-extended element whose upstream
                // attributes are already current is not a change (#372).
                let before = xot.to_string(dst).ok();
                merge_xml_elements(xot, dst, src, ctx)?;
                if xot.to_string(dst).ok() != before {
                    log_replacement(&site, replacement);
                }
            }

            let new_sources: Vec<xot::Node> = plan
                .new_items
                .iter()
                .map(|&idx| source_elems[idx])
                .collect();

            if !new_sources.is_empty() {
                match position {
                    InsertPosition::Start => {
                        // Re-query the group: the original first dest element
                        // may have been removed by an in-place replacement.
                        let insert_before = xot
                            .children(parent)
                            .find(|&c| xot.element(c).is_some_and(|el| el.name() == name_id));
                        for &src in &new_sources {
                            clone_subtree_into(xot, parent, src, insert_before)?;
                        }
                    }
                    InsertPosition::End => {
                        for &src in &new_sources {
                            let last_of_group = xot
                                .children(parent)
                                .filter(|&c| xot.element(c).is_some_and(|el| el.name() == name_id))
                                .last();
                            let insert_before = last_of_group.and_then(|n| xot.next_sibling(n));
                            clone_subtree_into(xot, parent, src, insert_before)?;
                        }
                    }
                    InsertPosition::After(anchor) | InsertPosition::Before(anchor) => {
                        let anchor_node = {
                            let items = XmlItems { xot };
                            xot.children(parent)
                                .filter(|&c| xot.element(c).is_some_and(|el| el.name() == name_id))
                                .find(|&c| item_matches_anchor(&items, &c, ctx.array_key, anchor))
                        };
                        let insert_before = match (anchor_node, position) {
                            (Some(node), InsertPosition::After(_)) => xot.next_sibling(node),
                            (Some(node), _) => Some(node),
                            (None, _) => {
                                warn!(
                                    "{}: position anchor '{}' not found at path '{}'; appending new items at end",
                                    ctx.dst_file, anchor, ctx.path
                                );
                                xot.children(parent)
                                    .filter(|&c| {
                                        xot.element(c).is_some_and(|el| el.name() == name_id)
                                    })
                                    .last()
                                    .and_then(|n| xot.next_sibling(n))
                            }
                        };
                        for &src in &new_sources {
                            clone_subtree_into(xot, parent, src, insert_before)?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Look up an attribute value by local name, ignoring prefix and namespace.
fn xml_attribute_local(xot: &Xot, node: xot::Node, local: &str) -> Option<String> {
    xot.attributes(node)
        .iter()
        .find(|(name_id, _)| xot.local_name_str(*name_id) == local)
        .map(|(_, value)| value.to_string())
}

/// XML sibling elements for the shared keyed merge: key fields are
/// attributes looked up by local name, and two elements are the same when
/// their text content matches, as in `append_unique`.
struct XmlItems<'x> {
    xot: &'x Xot,
}

impl KeyedItems for XmlItems<'_> {
    type Item = xot::Node;
    type Key = String;

    fn key_value(&self, item: &xot::Node, field: &str) -> Option<String> {
        xml_attribute_local(self.xot, *item, field)
    }

    fn items_equal(&self, a: &xot::Node, b: &xot::Node) -> bool {
        self.xot.text_content_str(*a).unwrap_or("") == self.xot.text_content_str(*b).unwrap_or("")
    }

    fn key_text(&self, key: &String) -> String {
        key.clone()
    }

    fn key_candidates(&self) -> &'static [&'static str] {
        &XML_KEY_ATTRIBUTE_CANDIDATES
    }

    /// Text content misses attribute edits, which are the usual keyed
    /// update, so the log decision compares the serialized subtrees.
    fn item_changed(&self, old: &xot::Node, new: &xot::Node) -> bool {
        self.xot.to_string(*old).ok() != self.xot.to_string(*new).ok()
    }
}

/// Deep-clone a subtree from source into parent (optionally before a reference node).
fn clone_subtree_into(
    xot: &mut Xot,
    parent: xot::Node,
    source: xot::Node,
    insert_before: Option<xot::Node>,
) -> Result<()> {
    let cloned = xot.clone_with_prefixes(source);
    if let Some(before) = insert_before {
        xot.insert_before(before, cloned)
            .map_err(|e| Error::Merge {
                operation: "xml merge".to_string(),
                message: format!("Failed to insert element: {}", e),
            })?;
    } else {
        xot.append(parent, cloned).map_err(|e| Error::Merge {
            operation: "xml merge".to_string(),
            message: format!("Failed to append element: {}", e),
        })?;
    }
    Ok(())
}

/// Apply an XML merge operation to the filesystem.
///
/// Reads source and destination XML files, merges them according to the
/// operation's configuration, and writes the result back to the destination.
pub fn apply_xml_merge_operation(fs: &mut MemoryFS, op: &XmlMergeOp) -> Result<()> {
    op.validate()?;
    let source_path = op.get_source().expect("source validated");
    let dest_path = op.get_dest().expect("dest validated");

    let source_content = read_file_as_string(fs, source_path)?;
    let dest_content = read_file_as_string_optional(fs, dest_path)?;
    let dest_existed = dest_content.is_some();

    let mut xot = Xot::new();

    // Parse source
    let source_root = xot.parse(&source_content).map_err(|e| Error::Merge {
        operation: "xml merge".to_string(),
        message: format!("Failed to parse source XML: {}", e),
    })?;
    let source_doc_el = xot
        .document_element(source_root)
        .map_err(|e| Error::Merge {
            operation: "xml merge".to_string(),
            message: format!("Source XML has no document element: {}", e),
        })?;

    // Parse or create dest
    let dest_root = if let Some(content) = dest_content {
        xot.parse(&content).map_err(|e| Error::Merge {
            operation: "xml merge".to_string(),
            message: format!("Failed to parse destination XML '{}': {}", dest_path, e),
        })?
    } else {
        // Auto-create dest with root element matching source
        let source_el = xot.element(source_doc_el).ok_or_else(|| Error::Merge {
            operation: "xml merge".to_string(),
            message: "Source root is not an element".to_string(),
        })?;
        let root_name = source_el.name();
        let new_root = xot.parse("<placeholder/>").map_err(|e| Error::Merge {
            operation: "xml merge".to_string(),
            message: format!("Failed to create destination stub: {}", e),
        })?;
        let new_doc_el = xot.document_element(new_root).unwrap();
        // Rename the placeholder to match source root
        xot.element_mut(new_doc_el).unwrap().set_name(root_name);
        new_root
    };
    let dest_doc_el = xot.document_element(dest_root).map_err(|e| Error::Merge {
        operation: "xml merge".to_string(),
        message: format!("Destination XML has no document element: {}", e),
    })?;

    // Navigate to target path within dest
    let path = super::parse_path(op.path.as_deref().unwrap_or(""));
    let target = navigate_xml_path(&mut xot, dest_doc_el, &path)?;

    let ctx = XmlMergeContext {
        mode: op.array_mode,
        position: op.position.clone(),
        array_key: op.key.as_deref(),
        path: op.path.as_deref().unwrap_or(""),
        src_file: source_path,
        dst_file: dest_path,
    };

    // Serialize the destination before and after the merge with the same
    // writer: a merge that leaves the document unchanged leaves its bytes
    // alone, since the writer cannot round-trip a hand-written file's
    // formatting (#376).
    let xml_params = || xot::output::xml::Parameters {
        declaration: Some(xot::output::xml::Declaration::default()),
        ..Default::default()
    };
    let before_merge = xot
        .serialize_xml_string(xml_params(), dest_root)
        .map_err(|e| Error::Merge {
            operation: "xml merge".to_string(),
            message: format!("Failed to serialize XML: {}", e),
        })?;

    // Merge source into target
    merge_xml_elements(&mut xot, target, source_doc_el, &ctx)?;

    let serialized = xot
        .serialize_xml_string(xml_params(), dest_root)
        .map_err(|e| Error::Merge {
            operation: "xml merge".to_string(),
            message: format!("Failed to serialize XML: {}", e),
        })?;

    // A merge that leaves the document unchanged leaves the destination's
    // bytes alone, since the writer cannot round-trip a hand-written file's
    // formatting (#376). A missing destination is created even when the
    // merge adds nothing (AutoCreateDestination).
    if dest_existed && serialized == before_merge {
        return Ok(());
    }

    write_string_to_file(fs, dest_path, serialized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ArrayMergeMode;
    use crate::merge::parse_path;

    // =====================================================================
    // merge_by_key: keyed repeated elements are replaced in place, not
    // duplicated (issue #370). Key attribute auto-detects name, then id.
    // =====================================================================

    #[test]
    fn merge_by_key_replaces_matched_element_and_keeps_consumer_elements() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string(
                "<servers><server name=\"web\" replicas=\"3\"/><server name=\"db\" replicas=\"1\"/></servers>",
            ),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string(
                "<servers><server name=\"web\" replicas=\"1\"/><server name=\"cache\" replicas=\"9\"/></servers>",
            ),
        )
        .unwrap();

        let op = XmlMergeOp::new()
            .source("source.xml")
            .dest("dest.xml")
            .array_mode(ArrayMergeMode::MergeByKey);
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert_eq!(result.matches("name=\"web\"").count(), 1);
        assert!(result.contains("<server name=\"web\" replicas=\"3\"/>"));
        // unmatched source element is added, consumer-only element preserved
        assert!(result.contains("<server name=\"db\" replicas=\"1\"/>"));
        assert!(result.contains("<server name=\"cache\" replicas=\"9\"/>"));
    }

    #[test]
    fn merge_by_key_deep_merges_matched_element_keeping_consumer_children() {
        // Issue #372: a matched keyed element is brought up to date, not
        // discarded. The consumer's child element and extra attributes
        // survive the update regardless of how many siblings sit next to
        // it — the single-sibling and repeated paths must agree.
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string(
                "<servers><server name=\"web\" replicas=\"3\"/><server name=\"db\" replicas=\"1\"/></servers>",
            ),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string(
                "<servers><server name=\"web\" replicas=\"1\" owner=\"consumer\"><probe path=\"/healthz\"/></server><server name=\"cache\" replicas=\"9\"/></servers>",
            ),
        )
        .unwrap();

        let op = XmlMergeOp::new()
            .source("source.xml")
            .dest("dest.xml")
            .array_mode(ArrayMergeMode::MergeByKey);
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert_eq!(result.matches("name=\"web\"").count(), 1);
        // Upstream attribute wins the conflict...
        assert!(result.contains("replicas=\"3\""), "in {result}");
        // ...consumer attribute and child element survive the merge.
        assert!(result.contains("owner=\"consumer\""), "in {result}");
        assert!(result.contains("<probe path=\"/healthz\"/>"), "in {result}");
        assert!(result.contains("name=\"db\""));
        assert!(result.contains("name=\"cache\""));
    }

    #[test]
    fn merge_by_key_explicit_attribute_key() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<env><var id=\"PATH\" value=\"/usr/local/bin:/usr/bin\"/></env>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string("<env><var id=\"PATH\" value=\"/usr/bin\"/></env>"),
        )
        .unwrap();

        let op = XmlMergeOp::new()
            .source("source.xml")
            .dest("dest.xml")
            .array_mode(ArrayMergeMode::MergeByKey)
            .key("id");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert_eq!(result.matches("id=\"PATH\"").count(), 1);
        assert!(result.contains("value=\"/usr/local/bin:/usr/bin\""));
    }

    #[test]
    fn merge_by_key_position_start_after_replacing_first_element() {
        // The first dest element is replaced in place; a new keyed element
        // with position=start must land before the group, not reference the
        // removed node.
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string(
                "<servers><server name=\"web\" replicas=\"3\"/><server name=\"new\" replicas=\"1\"/></servers>",
            ),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string(
                "<servers><server name=\"web\" replicas=\"1\"/><server name=\"cache\" replicas=\"9\"/></servers>",
            ),
        )
        .unwrap();

        let op = XmlMergeOp::new()
            .source("source.xml")
            .dest("dest.xml")
            .array_mode(ArrayMergeMode::MergeByKey)
            .position(crate::config::InsertPosition::Start);
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(result.contains("<server name=\"web\" replicas=\"3\"/>"));
        assert!(result.contains("<server name=\"cache\" replicas=\"9\"/>"));
        let new_pos = result.find("name=\"new\"").unwrap();
        let web_pos = result.find("name=\"web\"").unwrap();
        assert!(
            new_pos < web_pos,
            "position=start must insert new elements before the group: {result}"
        );
    }

    #[test]
    fn merge_by_key_position_after_and_before_anchor() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<servers><server name=\"mise\" replicas=\"1\"/></servers>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string(
                "<servers><server name=\"checkout\" replicas=\"1\"/><server name=\"lint\" replicas=\"1\"/></servers>",
            ),
        )
        .unwrap();

        let op = XmlMergeOp::new()
            .source("source.xml")
            .dest("dest.xml")
            .array_mode(ArrayMergeMode::MergeByKey)
            .position(InsertPosition::After("checkout".into()));
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(
            result.contains(
                "<server name=\"checkout\" replicas=\"1\"/><server name=\"mise\" replicas=\"1\"/><server name=\"lint\" replicas=\"1\"/>"
            ),
            "{result}"
        );

        fs.add_file(
            "dest.xml",
            File::from_string(
                "<servers><server name=\"checkout\" replicas=\"1\"/><server name=\"lint\" replicas=\"1\"/></servers>",
            ),
        )
        .unwrap();
        let op = XmlMergeOp::new()
            .source("source.xml")
            .dest("dest.xml")
            .array_mode(ArrayMergeMode::MergeByKey)
            .position(InsertPosition::Before("lint".into()));
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(
            result.contains(
                "<server name=\"checkout\" replicas=\"1\"/><server name=\"mise\" replicas=\"1\"/><server name=\"lint\" replicas=\"1\"/>"
            ),
            "{result}"
        );
    }

    #[test]
    fn merge_by_key_duplicate_anchor_uses_first_and_preserves_source_order() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<servers><server name=\"mise\"/><server name=\"docs\"/></servers>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string(
                "<servers><server name=\"checkout\" id=\"first\"/><server name=\"lint\"/><server name=\"checkout\" id=\"second\"/></servers>",
            ),
        )
        .unwrap();

        let op = XmlMergeOp::new()
            .source("source.xml")
            .dest("dest.xml")
            .array_mode(ArrayMergeMode::MergeByKey)
            .position(InsertPosition::After("checkout".into()));
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        let first = result.find("id=\"first\"").unwrap();
        let mise = result.find("name=\"mise\"").unwrap();
        let docs = result.find("name=\"docs\"").unwrap();
        let lint = result.find("name=\"lint\"").unwrap();
        let second = result.find("id=\"second\"").unwrap();
        assert!(
            first < mise && mise < docs && docs < lint && lint < second,
            "new elements must follow the first anchor in source order: {result}"
        );
    }

    #[test]
    fn merge_by_key_single_elements_with_different_keys_are_both_kept() {
        // One `<server>` on each side is still a keyed list: the consumer's
        // element must survive and the upstream's be added, not deep-merged
        // over it as a lone same-name pair would be without a key.
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<servers><server name=\"web\" replicas=\"3\"/></servers>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string("<servers><server name=\"cache\" replicas=\"9\"/></servers>"),
        )
        .unwrap();

        let op = XmlMergeOp::new()
            .source("source.xml")
            .dest("dest.xml")
            .array_mode(ArrayMergeMode::MergeByKey);
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(result.contains(
            "<servers><server name=\"cache\" replicas=\"9\"/><server name=\"web\" replicas=\"3\"/></servers>"
        ), "{result}");
    }

    // =====================================================================
    // Spec: AutoCreateDestination (XML case)
    // When dest file does not exist, create it with XML declaration and root
    // element matching the source document's root element.
    // =====================================================================

    #[test]
    fn creates_dest_if_missing() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<config><key>value</key></config>"),
        )
        .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(result.contains("<config>"));
        assert!(result.contains("<key>value</key>"));
    }

    #[test]
    fn empty_source_still_creates_missing_dest() {
        // AutoCreateDestination: even a source that merges to nothing must
        // produce the destination file; the no-op skip only applies to a
        // destination that already exists (#376 review).
        let mut fs = MemoryFS::new();
        fs.add_file("source.xml", File::from_string("<root/>"))
            .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        assert!(
            fs.exists("dest.xml"),
            "empty source must still create the missing destination"
        );
    }

    #[test]
    fn auto_created_dest_includes_xml_declaration() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<root><item>data</item></root>"),
        )
        .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(
            result.starts_with("<?xml"),
            "Auto-created XML dest should start with XML declaration, got: {}",
            &result[..result.len().min(80)]
        );
    }

    // =====================================================================
    // Spec: MissingSourceExplicit
    // Explicit source/dest with missing source file is an error.
    // =====================================================================

    #[test]
    fn missing_source_explicit_is_error() {
        let mut fs = MemoryFS::new();
        fs.add_file("dest.xml", File::from_string("<root/>"))
            .unwrap();

        let op = XmlMergeOp::new().source("missing.xml").dest("dest.xml");
        let result = apply_xml_merge_operation(&mut fs, &op);
        assert!(result.is_err());
    }

    #[test]
    fn test_xml_merge_missing_source_includes_sequential_hint() {
        let mut fs = MemoryFS::new();
        fs.add_file("dest.xml", File::from_string("<root/>"))
            .unwrap();

        let op = XmlMergeOp {
            source: Some("missing.xml".to_string()),
            dest: Some("dest.xml".to_string()),
            ..Default::default()
        };

        let err_msg = apply_xml_merge_operation(&mut fs, &op)
            .unwrap_err()
            .to_string();
        assert!(
            err_msg.contains("renamed or excluded by a preceding operation"),
            "missing-source error should include sequential-context hint, got: {}",
            err_msg
        );
    }

    // =====================================================================
    // Spec: XmlDeepMerge — basic recursive element merge
    // Elements merge by matching on (local name, namespace URI).
    // Source attributes override dest attributes on same element.
    // Destination-only elements and attributes are preserved.
    // Text content uses last-write-wins.
    // =====================================================================

    #[test]
    fn deep_merge_at_root() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<config><db><port>5433</port></db></config>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string("<config><db><host>localhost</host><port>5432</port></db></config>"),
        )
        .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        // Source text wins for <port>
        assert!(result.contains("<port>5433</port>"));
        // Dest-only element <host> is preserved
        assert!(result.contains("<host>localhost</host>"));
    }

    #[test]
    fn source_attributes_override_dest() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string(r#"<config><server host="new-host"/></config>"#),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string(r#"<config><server host="old-host" port="8080"/></config>"#),
        )
        .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        // Source attribute wins
        assert!(result.contains(r#"host="new-host""#));
        // Dest-only attribute preserved
        assert!(result.contains(r#"port="8080""#));
    }

    #[test]
    fn dest_only_elements_preserved() {
        let mut fs = MemoryFS::new();
        fs.add_file("source.xml", File::from_string("<root><a>1</a></root>"))
            .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string("<root><a>0</a><b>2</b></root>"),
        )
        .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(result.contains("<a>1</a>"));
        assert!(result.contains("<b>2</b>"));
    }

    #[test]
    fn source_new_elements_added() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<root><a>1</a><c>3</c></root>"),
        )
        .unwrap();
        fs.add_file("dest.xml", File::from_string("<root><a>0</a></root>"))
            .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(result.contains("<a>1</a>"));
        assert!(result.contains("<c>3</c>"));
    }

    // =====================================================================
    // Spec: NavigatePath — dot-notation path targeting
    // Path uses parse_path() to navigate by element local name.
    // =====================================================================

    #[test]
    fn merge_at_path() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<wrapper><timeout>30</timeout></wrapper>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string("<project><settings><timeout>10</timeout></settings></project>"),
        )
        .unwrap();

        let op = XmlMergeOp::new()
            .source("source.xml")
            .dest("dest.xml")
            .path("project.settings");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(result.contains("<timeout>30</timeout>"));
    }

    #[test]
    fn path_creates_intermediate_elements() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<wrapper><key>val</key></wrapper>"),
        )
        .unwrap();
        fs.add_file("dest.xml", File::from_string("<root/>"))
            .unwrap();

        let op = XmlMergeOp::new()
            .source("source.xml")
            .dest("dest.xml")
            .path("root.nested.deep");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(result.contains("<nested>"));
        assert!(result.contains("<deep>"));
        assert!(result.contains("<key>val</key>"));
    }

    // =====================================================================
    // Spec: XmlRepeatedElements — array merge modes
    // Repeated sibling elements with the same name act as arrays.
    // =====================================================================

    #[test]
    fn repeated_elements_replace() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<deps><dep>new-a</dep><dep>new-b</dep></deps>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string("<deps><dep>old-a</dep><dep>old-b</dep><dep>old-c</dep></deps>"),
        )
        .unwrap();

        let op = XmlMergeOp::new()
            .source("source.xml")
            .dest("dest.xml")
            .array_mode(ArrayMergeMode::Replace);
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(result.contains("<dep>new-a</dep>"));
        assert!(result.contains("<dep>new-b</dep>"));
        assert!(!result.contains("<dep>old-a</dep>"));
        assert!(!result.contains("<dep>old-c</dep>"));
    }

    #[test]
    fn repeated_elements_append_end() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<deps><dep>new-a</dep><dep>new-b</dep></deps>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string("<deps><dep>old-a</dep><dep>old-b</dep></deps>"),
        )
        .unwrap();

        let op = XmlMergeOp::new()
            .source("source.xml")
            .dest("dest.xml")
            .array_mode(ArrayMergeMode::Append)
            .position(InsertPosition::End);
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        // All present, old before new
        assert!(result.contains("<dep>old-a</dep>"));
        assert!(result.contains("<dep>old-b</dep>"));
        assert!(result.contains("<dep>new-a</dep>"));
        assert!(result.contains("<dep>new-b</dep>"));
        let old_pos = result.find("<dep>old-a</dep>").unwrap();
        let new_pos = result.find("<dep>new-a</dep>").unwrap();
        assert!(old_pos < new_pos);
    }

    #[test]
    fn repeated_elements_append_start() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<deps><dep>new-a</dep><dep>new-b</dep></deps>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string("<deps><dep>old-a</dep><dep>old-b</dep></deps>"),
        )
        .unwrap();

        let op = XmlMergeOp::new()
            .source("source.xml")
            .dest("dest.xml")
            .array_mode(ArrayMergeMode::Append)
            .position(InsertPosition::Start);
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        let new_pos = result.find("<dep>new-a</dep>").unwrap();
        let old_pos = result.find("<dep>old-a</dep>").unwrap();
        assert!(new_pos < old_pos);
    }

    #[test]
    fn repeated_elements_append_unique() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<deps><dep>existing</dep><dep>fresh</dep></deps>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string("<deps><dep>existing</dep></deps>"),
        )
        .unwrap();

        let op = XmlMergeOp::new()
            .source("source.xml")
            .dest("dest.xml")
            .array_mode(ArrayMergeMode::AppendUnique);
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        // "existing" appears only once
        let count = result.matches("<dep>existing</dep>").count();
        assert_eq!(count, 1);
        // "fresh" is added
        assert!(result.contains("<dep>fresh</dep>"));
    }

    // =====================================================================
    // Spec: XmlNamespaceHandling
    // Elements matched by (local name, namespace URI), not prefix.
    // Different namespace URIs are distinct elements.
    // =====================================================================

    #[test]
    fn namespace_aware_matching() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string(
                r#"<root xmlns:ns="http://example.com"><ns:item>updated</ns:item></root>"#,
            ),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string(
                r#"<root xmlns:ns="http://example.com"><ns:item>original</ns:item></root>"#,
            ),
        )
        .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(result.contains("updated"));
        assert!(!result.contains("original"));
    }

    #[test]
    fn different_namespaces_are_distinct() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string(r#"<root xmlns:a="http://ns-a"><a:item>from-a</a:item></root>"#),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string(r#"<root xmlns:b="http://ns-b"><b:item>from-b</b:item></root>"#),
        )
        .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        // Both preserved because different namespace URIs make them distinct
        assert!(result.contains("from-a"));
        assert!(result.contains("from-b"));
    }

    // =====================================================================
    // Spec: TrailingNewline invariant
    // All merge output ends with a trailing newline.
    // =====================================================================

    #[test]
    fn output_ends_with_trailing_newline() {
        let mut fs = MemoryFS::new();
        fs.add_file("source.xml", File::from_string("<r><a>1</a></r>"))
            .unwrap();
        fs.add_file("dest.xml", File::from_string("<r/>")).unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(result.ends_with('\n'));
    }

    // =====================================================================
    // Spec: MergeNeverCorrupts invariant
    // Output must be well-formed XML.
    // =====================================================================

    #[test]
    fn output_is_well_formed_xml() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<root><a x=\"1\">text</a><b/></root>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string("<root><a y=\"2\">old</a><c/></root>"),
        )
        .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        // Must parse as valid XML
        let mut xot = Xot::new();
        assert!(xot.parse(&result).is_ok());
    }

    // =====================================================================
    // Spec: ValidateMergeOperation
    // auto_merge XOR (source + dest)
    // =====================================================================

    #[test]
    fn validate_rejects_auto_merge_with_explicit_source() {
        let op = XmlMergeOp {
            source: Some("s.xml".to_string()),
            auto_merge: Some("a.xml".to_string()),
            ..Default::default()
        };
        assert!(op.validate().is_err());
    }

    #[test]
    fn validate_rejects_missing_source_and_dest() {
        let op = XmlMergeOp {
            source: Some("s.xml".to_string()),
            ..Default::default()
        };
        assert!(op.validate().is_err());
    }

    // =====================================================================
    // Spec: Comments and PIs preserved
    // =====================================================================

    #[test]
    fn dest_comments_preserved_in_output() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<root><new>val</new></root>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string("<root><!-- important --><existing>1</existing></root>"),
        )
        .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(result.contains("<!-- important -->"));
    }

    #[test]
    fn source_comments_preserved_in_merged_output() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<root><!-- source comment --><item>val</item></root>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string("<root><existing>1</existing></root>"),
        )
        .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(
            result.contains("<!-- source comment -->"),
            "Source comments should be preserved in merged output, got: {}",
            result
        );
    }

    #[test]
    fn source_processing_instructions_preserved_in_merged_output() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<root><?my-pi some data?><item>val</item></root>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string("<root><existing>1</existing></root>"),
        )
        .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(
            result.contains("<?my-pi some data?>"),
            "Source PIs should be preserved in merged output, got: {}",
            result
        );
    }

    #[test]
    fn both_source_and_dest_comments_preserved() {
        let mut fs = MemoryFS::new();
        fs.add_file(
            "source.xml",
            File::from_string("<root><!-- from source --><item>val</item></root>"),
        )
        .unwrap();
        fs.add_file(
            "dest.xml",
            File::from_string("<root><!-- from dest --><existing>1</existing></root>"),
        )
        .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(
            result.contains("<!-- from dest -->"),
            "Dest comments should be preserved, got: {}",
            result
        );
        assert!(
            result.contains("<!-- from source -->"),
            "Source comments should be preserved, got: {}",
            result
        );
    }

    // =====================================================================
    // navigate_xml_path unit tests
    // =====================================================================

    #[test]
    fn navigate_empty_path_returns_node_itself() {
        let mut xot = Xot::new();
        let root = xot.parse("<root/>").unwrap();
        let doc_el = xot.document_element(root).unwrap();

        let path: Vec<PathSegment> = vec![];
        let result = navigate_xml_path(&mut xot, doc_el, &path).unwrap();
        assert_eq!(result, doc_el);
    }

    #[test]
    fn navigate_finds_existing_child() {
        let mut xot = Xot::new();
        let root = xot.parse("<root><child/></root>").unwrap();
        let doc_el = xot.document_element(root).unwrap();

        let path = parse_path("child");
        let result = navigate_xml_path(&mut xot, doc_el, &path).unwrap();
        let el = xot.element(result).unwrap();
        let (local_name, _ns) = xot.name_ns_str(el.name());
        assert_eq!(local_name, "child");
    }

    #[test]
    fn navigate_creates_missing_element() {
        let mut xot = Xot::new();
        let root = xot.parse("<root/>").unwrap();
        let doc_el = xot.document_element(root).unwrap();

        let path = parse_path("child.grandchild");
        let result = navigate_xml_path(&mut xot, doc_el, &path).unwrap();
        let el = xot.element(result).unwrap();
        let (local_name, _ns) = xot.name_ns_str(el.name());
        assert_eq!(local_name, "grandchild");
    }

    // =====================================================================
    // Spec: TypeMismatchReplace — warn on text vs elements mismatch
    // When source has text content and dest has child elements (or vice
    // versa), replace with a warning per the spec rule.
    // =====================================================================

    #[test]
    fn text_into_element_children_warns_type_mismatch() {
        testing_logger::setup();

        let mut fs = MemoryFS::new();
        // Source has only text content
        fs.add_file(
            "source.xml",
            File::from_string("<root><item>just text</item></root>"),
        )
        .unwrap();
        // Dest has child elements under <item>
        fs.add_file(
            "dest.xml",
            File::from_string("<root><item><child>nested</child></item></root>"),
        )
        .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        // Source wins: text replaces child elements
        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(
            result.contains("just text"),
            "Source text should replace dest children, got: {}",
            result
        );

        // A warning should have been emitted about the type mismatch
        testing_logger::validate(|captured_logs| {
            let found = captured_logs.iter().any(|log| {
                log.level == log::Level::Warn
                    && log.body.contains("Type mismatch")
                    && log.body.contains("item")
            });
            assert!(
                found,
                "Expected a type mismatch warning mentioning 'item', got: {:?}",
                captured_logs.iter().map(|l| &l.body).collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn elements_into_text_content_warns_type_mismatch() {
        testing_logger::setup();

        let mut fs = MemoryFS::new();
        // Source has child elements
        fs.add_file(
            "source.xml",
            File::from_string("<root><item><child>nested</child></item></root>"),
        )
        .unwrap();
        // Dest has only text content
        fs.add_file(
            "dest.xml",
            File::from_string("<root><item>just text</item></root>"),
        )
        .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        apply_xml_merge_operation(&mut fs, &op).unwrap();

        // Source wins: child elements replace text
        let result = read_file_as_string(&fs, "dest.xml").unwrap();
        assert!(
            result.contains("<child>nested</child>"),
            "Source elements should be merged in, got: {}",
            result
        );

        // A warning should have been emitted about the type mismatch
        testing_logger::validate(|captured_logs| {
            let found = captured_logs.iter().any(|log| {
                log.level == log::Level::Warn
                    && log.body.contains("Type mismatch")
                    && log.body.contains("item")
            });
            assert!(
                found,
                "Expected a type mismatch warning mentioning 'item', got: {:?}",
                captured_logs.iter().map(|l| &l.body).collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn test_xml_merge_invalid_dest_returns_error_and_preserves_bytes() {
        let mut fs = MemoryFS::new();
        fs.add_file("source.xml", File::from_string("<root><a/></root>"))
            .unwrap();
        let broken_dest = "<root><unclosed>";
        fs.add_file("dest.xml", File::from_string(broken_dest))
            .unwrap();

        let op = XmlMergeOp::new().source("source.xml").dest("dest.xml");
        let result = apply_xml_merge_operation(&mut fs, &op);
        assert!(result.is_err(), "unparseable destination XML must error");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("parse destination XML") && err_msg.contains("dest.xml"),
            "error should name destination XML path, got: {}",
            err_msg
        );
        assert_eq!(
            read_file_as_string(&fs, "dest.xml").unwrap(),
            broken_dest,
            "unparseable destination bytes must be left untouched"
        );
    }
}
