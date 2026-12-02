use crate::{
    FileNodes, NameIndex, SearchOptions, SearchResultNode, SlabIndex, SlabNode,
    SlabNodeMetadataCompact, State, ThinSlab,
    highlight::derive_highlight_terms,
    names::Names,
    node_set::NodeSet,
    persistent::{
        PersistentStorage, PersistentStorageRef, read_cache_from_file, write_cache_to_file,
    },
    query_preprocessor::{expand_query_home_dirs, strip_query_quotes},
    segment::literal_name_matcher,
};
use anyhow::{Context, Result, anyhow};
use everything_mac_sdk::{EventFlag, FsEvent, ScanType, current_event_id, event_history_id};
use everything_mac_syntax::{Expr, Filter, FilterKind, Term, optimize_query, parse_query};
use fswalk::{
    Node, NodeFileType, NodeMetadata, OtherVolumes, WalkData, walk_it, walk_it_without_root_chain,
};
use hashbrown::HashSet;
use search_cancel::CancellationToken;
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};
use tracing::{debug, info, warn};
use typed_num::Num;

/// A flag that is never set
static NEVER_STOPPED: AtomicBool = AtomicBool::new(false);

/// Distinguishes caches so identities from a replaced cache never match.
static NEXT_INSTANCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Identifies a node for as long as it exists: a removed node's slot can be reused
/// by another node, which then has a different generation. Compare only with
/// identities from the same cache instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeIdentity {
    index: SlabIndex,
    generation: u32,
}

impl NodeIdentity {
    pub fn index(&self) -> SlabIndex {
        self.index
    }
}

pub struct SearchCache {
    pub(crate) file_nodes: FileNodes,
    pub(crate) sort_indexes: crate::sort_index::SortIndexes,
    last_event_id: u64,
    /// The FSEvents history `last_event_id` belongs to; see `event_history`.
    event_history: Option<u128>,
    rescan_count: u64,
    pub(crate) name_index: NameIndex,
    stop: &'static AtomicBool,
    /// Set when events updated an item's metadata in place; see `take_metadata_changed`.
    pub(crate) metadata_changed: bool,
    /// Set when a size or date filter read metadata; see `take_metadata_loaded`.
    pub(crate) metadata_loaded: bool,
    /// Per-slot counters bumped when a node is removed; in memory only.
    pub(crate) slot_generations: Vec<u32>,
    instance: u64,
    /// Structural ancestors above the configured monitor root (`file_nodes.path()`).
    /// Retained in `file_nodes` and `name_index` for path reconstruction, multi-segment
    /// path queries, and snapshot validation, but excluded from user-facing results,
    /// counts, and selection. Empty when the monitor root is `/`.
    strict_ancestors: Vec<SlabIndex>,
}

#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    /// Directory query
    pub directory_query: Option<String>,
    /// File query
    pub query: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SearchOutcome {
    /// `None` means search was cancelled (not "no match");
    /// `Some(vec![])` means completed search with zero matches.
    pub nodes: Option<Vec<SlabIndex>>,
    pub highlights: Vec<String>,
}

impl SearchOutcome {
    fn new(nodes: Option<Vec<SlabIndex>>, highlights: Vec<String>) -> Self {
        Self { nodes, highlights }
    }

    fn cancelled() -> Self {
        Self {
            nodes: None,
            highlights: vec![],
        }
    }

    fn is_cancelled(&self) -> bool {
        self.nodes.is_none()
    }

    fn merge_preserve_order<T>(lhs: Vec<T>, rhs: Vec<T>) -> Vec<T>
    where
        T: Eq + std::hash::Hash + Clone,
    {
        let mut merged = Vec::with_capacity(lhs.len() + rhs.len());
        let mut seen = HashSet::with_capacity(lhs.len() + rhs.len());

        for item in lhs.into_iter().chain(rhs.into_iter()) {
            if seen.insert(item.clone()) {
                merged.push(item);
            }
        }

        merged
    }
}

impl std::fmt::Debug for SearchCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchCache")
            .field("path", &self.file_nodes.path())
            .field("last_event_id", &self.last_event_id)
            .field("rescan_count", &self.rescan_count)
            .field("slab_root", &self.file_nodes.root())
            .field("slab.len()", &self.file_nodes.len())
            .field("name_index.len()", &self.name_index.len())
            .finish()
    }
}

impl SearchCache {
    pub fn exclusion_patterns(&self) -> &[String] {
        self.file_nodes.exclusions.patterns()
    }

    pub fn ignore_paths(&self) -> Box<[PathBuf]> {
        self.file_nodes.ignore_paths().clone().into_boxed_slice()
    }

    pub fn include_paths(&self) -> Box<[PathBuf]> {
        self.file_nodes.include_paths().clone().into_boxed_slice()
    }

    /// The `path` is the root path of the constructed cache and fsevent watch path.
    pub fn try_read_persistent_cache(
        path: &Path,
        cache_path: &Path,
        current_ignore_paths: &Vec<PathBuf>,
        current_include_paths: &Vec<PathBuf>,
        cancel: &'static AtomicBool,
    ) -> Result<Self> {
        read_cache_from_file(cache_path)
            .and_then(|x| {
                (x.path == path)
                    .then_some(())
                    .ok_or_else(|| {
                        anyhow!(
                            "Inconsistent root path: expected: {:?}, actual: {:?}",
                            path,
                            &x.path
                        )
                    })
                    .map(|()| x)
            })
            .and_then(|x| {
                (&x.ignore_paths == current_ignore_paths)
                    .then_some(())
                    .ok_or_else(|| {
                        anyhow!(
                            "Inconsistent ignore paths: expected: {:?}, actual: {:?}",
                            &current_ignore_paths,
                            &x.ignore_paths
                        )
                    })
                    .map(|()| x)
            })
            .and_then(|x| {
                (&x.include_paths == current_include_paths)
                    .then_some(())
                    .ok_or_else(|| {
                        anyhow!(
                            "Inconsistent include paths: expected: {:?}, actual: {:?}",
                            &current_include_paths,
                            &x.include_paths
                        )
                    })
                    .map(|()| x)
            })
            .map(|storage| Self::from_persistent_storage(storage, cancel))
    }

    /// Constructs a cache using the configuration recorded in a decoded snapshot.
    /// Callers enforcing a current configuration should use `try_read_persistent_cache`.
    /// This does not start a watcher or write the snapshot.
    pub fn from_persistent_storage(
        storage: PersistentStorage,
        cancel: &'static AtomicBool,
    ) -> Self {
        let PersistentStorage {
            version: _,
            exclusion_patterns,
            path,
            ignore_paths,
            include_paths,
            slab_root,
            slab,
            name_index,
            last_event_id,
            event_history,
            rescan_count,
        } = storage;
        let name_index = NameIndex::from_persistent(name_index);
        let exclusions = fswalk::Exclusions::compile(&path, &exclusion_patterns)
            .expect("validated snapshot patterns");
        let mut slab = FileNodes::new(path, ignore_paths, include_paths, slab, slab_root);
        slab.exclusions = exclusions;
        crate::changes::sort_children(&mut slab);
        let mut cache = Self::new(slab, last_event_id, rescan_count, name_index, cancel);
        cache.event_history = event_history;
        cache
    }

    /// Get the total number of in-scope files and directories in the cache.
    pub fn get_total_files(&self) -> usize {
        self.file_nodes
            .len()
            .saturating_sub(self.strict_ancestors.len())
    }

    /// Whether `index` is a live node at or under the configured monitor root.
    pub fn is_in_scope(&self, index: SlabIndex) -> bool {
        self.file_nodes.get(index).is_some() && !self.is_strict_ancestor(index)
    }

    pub(crate) fn is_strict_ancestor(&self, index: SlabIndex) -> bool {
        !self.strict_ancestors.is_empty() && self.strict_ancestors.contains(&index)
    }

    pub(crate) fn exclude_strict_ancestors(&self, nodes: &mut Vec<SlabIndex>) {
        if !self.strict_ancestors.is_empty() {
            nodes.retain(|index| !self.strict_ancestors.contains(index));
        }
    }

    pub fn walk_fs_with_ignore(path: &Path, ignore_paths: &[PathBuf]) -> Self {
        Self::walk_fs_with_walk_data(
            &WalkData::new(path, ignore_paths, &[], false, || false),
            &NEVER_STOPPED,
        )
        .unwrap()
    }

    pub fn walk_fs(path: &Path) -> Self {
        Self::walk_fs_with_walk_data(
            &WalkData::new(path, &[], &[], false, || false),
            &NEVER_STOPPED,
        )
        .unwrap()
    }

    /// This function is expected to be called with WalkData which metadata is not fetched.
    /// If cancelled during walking, None is returned.
    pub fn walk_fs_with_walk_data<F>(
        walk_data: &WalkData<'_, F>,
        cancel: &'static AtomicBool,
    ) -> Option<Self>
    where
        F: Fn() -> bool + Send + Sync,
    {
        // Return None if cancelled
        fn walkfs_to_slab<F>(
            walk_data: &WalkData<'_, F>,
        ) -> Option<(SlabIndex, ThinSlab<SlabNode>, NameIndex)>
        where
            F: Fn() -> bool + Send + Sync,
        {
            // Build the tree of file names in parallel first (we cannot construct the slab directly
            // because slab nodes reference each other and we prefer to avoid locking).
            let visit_time = Instant::now();
            let Some(node) = walk_it(walk_data) else {
                info!("walk filesystem cancelled during walk_it.");
                return None;
            };
            info!(
                "Walk data: {:?}, time: {:?}",
                walk_data,
                visit_time.elapsed()
            );

            // Then create the slab.
            let slab_time = Instant::now();
            let mut slab = ThinSlab::new();
            // Every walked item, and the few folders above the root.
            let walked = walk_data.num_files.load(Ordering::Relaxed)
                + walk_data.num_dirs.load(Ordering::Relaxed);
            let mut postings = Vec::with_capacity(walked + 64);
            let mut names = Names::default();
            let slab_root = construct_node_slab(None, node, &mut slab, &mut postings, &mut names);
            let name_index = NameIndex::from_path_order(postings, &slab, names);
            info!(
                "Slab & NameIndex construction time: {:?}, slab root: {:?}, slab len: {:?}",
                slab_time.elapsed(),
                slab_root,
                slab.len()
            );

            Some((slab_root, slab, name_index))
        }

        let last_event_id = current_event_id();
        let event_history = event_history_id(walk_data.root_path);
        let (slab_root, slab, name_index) = walkfs_to_slab(walk_data)?;
        let mut slab = FileNodes::new(
            walk_data.root_path.to_path_buf(),
            walk_data.ignore_directories.to_vec(),
            walk_data.include_paths.to_vec(),
            slab,
            slab_root,
        );
        slab.exclusions = walk_data.exclusions.clone();
        // metadata cache inits later
        let mut cache = Self::new(slab, last_event_id, 0, name_index, cancel);
        cache.event_history = event_history;
        Some(cache)
    }

    fn new(
        slab: FileNodes,
        last_event_id: u64,
        rescan_count: u64,
        mut name_index: NameIndex,
        cancel: &'static AtomicBool,
    ) -> Self {
        name_index.refresh_splits();
        let strict_ancestors = compute_strict_ancestors(&slab);
        Self {
            file_nodes: slab,
            last_event_id,
            event_history: None,
            rescan_count,
            name_index,
            stop: cancel,
            metadata_changed: false,
            metadata_loaded: false,
            slot_generations: Vec::new(),
            instance: NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed),
            sort_indexes: Default::default(),
            strict_ancestors,
        }
    }

    /// Create a simple SearchCache which doesn't contain any file node and is
    /// expected to be used when walk_fs is cancelled.
    pub fn noop(
        path: PathBuf,
        ignore_paths: Vec<PathBuf>,
        include_paths: Vec<PathBuf>,
        cancel: &'static AtomicBool,
    ) -> Self {
        Self {
            file_nodes: FileNodes::new(
                path,
                ignore_paths,
                include_paths,
                ThinSlab::new(),
                SlabIndex::new(0),
            ),
            last_event_id: 0,
            event_history: None,
            rescan_count: 0,
            name_index: NameIndex::default(),
            stop: cancel,
            metadata_changed: false,
            metadata_loaded: false,
            slot_generations: Vec::new(),
            instance: NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed),
            sort_indexes: Default::default(),
            strict_ancestors: Vec::new(),
        }
    }

    pub fn is_noop(&self) -> bool {
        self.file_nodes.is_empty() && self.name_index.is_empty()
    }

    pub fn search_empty(&self, cancellation_token: CancellationToken) -> Option<Vec<SlabIndex>> {
        let mut nodes = self.name_index.all_indices(cancellation_token)?;
        self.exclude_strict_ancestors(&mut nodes);
        Some(nodes)
    }

    #[cfg(test)]
    pub fn search(&mut self, line: &str) -> Result<Vec<SlabIndex>> {
        self.search_with_options(line, SearchOptions::default(), CancellationToken::noop())
            .map(|outcome| outcome.nodes.unwrap_or_default())
    }

    pub fn search_query_with_options(
        &mut self,
        query: SearchQuery,
        options: SearchOptions,
        cancellation_token: CancellationToken,
    ) -> Result<SearchOutcome> {
        match (&query.directory_query, &query.query) {
            // Both fields are active: resolve folder scope first, then use that
            // descendant set as the base for the normal file search.
            (Some(directory_query), Some(query)) => self.search_with_directory_scope(
                directory_query,
                query,
                options,
                cancellation_token,
            ),
            // Only the main search box is active: keep the existing single-pass behavior.
            (None, Some(query)) => self.search_with_options(query, options, cancellation_token),
            // Only the folder scope box is active: run a single-pass folder-only search.
            (Some(directory_query), None) => {
                self.search_folder_with_options(directory_query, options, cancellation_token)
            }
            // No user input: return the existing empty-query result set directly.
            (None, None) => Ok(self
                .search_empty(cancellation_token)
                .map(|nodes| SearchOutcome::new(Some(nodes), vec![]))
                .unwrap_or_else(SearchOutcome::cancelled)),
        }
    }

    pub fn search_with_options(
        &mut self,
        line: &str,
        options: SearchOptions,
        cancellation_token: CancellationToken,
    ) -> Result<SearchOutcome> {
        self.search_with_options_base(line, None, options, cancellation_token)
    }

    fn search_folder_with_options(
        &mut self,
        line: &str,
        options: SearchOptions,
        cancellation_token: CancellationToken,
    ) -> Result<SearchOutcome> {
        self.search_with_expr_transform(
            line,
            None,
            options,
            cancellation_token,
            require_folder_expr,
        )
    }

    fn search_with_options_base(
        &mut self,
        line: &str,
        base: Option<&Vec<SlabIndex>>,
        options: SearchOptions,
        cancellation_token: CancellationToken,
    ) -> Result<SearchOutcome> {
        self.search_with_expr_transform(line, base, options, cancellation_token, |expr| expr)
    }

    fn search_with_expr_transform(
        &mut self,
        line: &str,
        base: Option<&Vec<SlabIndex>>,
        options: SearchOptions,
        cancellation_token: CancellationToken,
        transform: impl Fn(Expr) -> Expr + Copy,
    ) -> Result<SearchOutcome> {
        let mut outcome = self.search_with_query_line_transform_base(
            line,
            base,
            options,
            cancellation_token,
            transform,
        )?;
        if let Some(nodes) = &mut outcome.nodes {
            self.exclude_strict_ancestors(nodes);
        }
        Ok(outcome)
    }

    fn search_directory_scope(
        &mut self,
        directory_query: &str,
        options: SearchOptions,
        cancellation_token: CancellationToken,
    ) -> Result<SearchOutcome> {
        let outcome =
            self.search_folder_with_options(directory_query, options, cancellation_token)?;
        if outcome.is_cancelled() {
            return Ok(SearchOutcome::cancelled());
        }

        let SearchOutcome { nodes, highlights } = outcome;
        let Some(nodes) = nodes else {
            return Ok(SearchOutcome::cancelled());
        };

        let Some(scoped_nodes) = self.all_subnodes_once(&nodes, cancellation_token) else {
            return Ok(SearchOutcome::cancelled());
        };
        Ok(SearchOutcome {
            nodes: Some(scoped_nodes),
            highlights,
        })
    }

    fn search_with_directory_scope(
        &mut self,
        directory_query: &str,
        query: &str,
        options: SearchOptions,
        cancellation_token: CancellationToken,
    ) -> Result<SearchOutcome> {
        let scope = self.search_directory_scope(directory_query, options, cancellation_token)?;
        let SearchOutcome {
            nodes: scope_nodes,
            highlights: scope_highlights,
        } = scope;
        let Some(scope_nodes) = scope_nodes else {
            return Ok(SearchOutcome::cancelled());
        };

        let primary =
            self.search_with_options_base(query, Some(&scope_nodes), options, cancellation_token)?;
        let SearchOutcome {
            nodes: primary_nodes,
            highlights: primary_highlights,
        } = primary;
        let Some(primary_nodes) = primary_nodes else {
            return Ok(SearchOutcome::cancelled());
        };

        let highlights = SearchOutcome::merge_preserve_order(scope_highlights, primary_highlights);
        Ok(SearchOutcome {
            nodes: Some(primary_nodes),
            highlights,
        })
    }

    fn search_with_query_line_transform_base(
        &mut self,
        line: &str,
        base: Option<&Vec<SlabIndex>>,
        options: SearchOptions,
        cancellation_token: CancellationToken,
        transform: impl Fn(Expr) -> Expr,
    ) -> Result<SearchOutcome> {
        let parsed = parse_query(line).map_err(|err| anyhow!("Failed to parse query: {err}"))?;
        let expanded = expand_query_home_dirs(parsed);
        let mut unquoted = strip_query_quotes(expanded);
        let highlights = expand_highlight_normalizations(derive_highlight_terms(&unquoted.expr));
        unquoted.expr = transform(unquoted.expr);
        let optimized = optimize_query(unquoted);
        let search_time = Instant::now();
        let result = self.evaluate_expr(&optimized.expr, base, options, cancellation_token);
        debug!("Search time: {:?}", search_time.elapsed());
        result.map(|nodes| SearchOutcome { nodes, highlights })
    }

    /// Get the path of the node in the slab.
    pub fn node_path(&self, index: SlabIndex) -> Option<PathBuf> {
        self.file_nodes.node_path(index)
    }

    /// The folder that holds the node, or `None` for the top of the index.
    pub fn node_parent(&self, index: SlabIndex) -> Option<SlabIndex> {
        self.file_nodes.get(index).and_then(|node| node.parent())
    }

    /// Locate the slab index for an absolute path when it belongs to the watch root.
    pub fn node_index_for_path(&self, path: &Path) -> Option<SlabIndex> {
        self.node_index_for_path_with_case(path, false)
            .filter(|&index| !self.is_strict_ancestor(index))
    }

    pub(crate) fn node_index_for_path_with_case(
        &self,
        path: &Path,
        case_insensitive: bool,
    ) -> Option<SlabIndex> {
        let Ok(path) = path.strip_prefix("/") else {
            return None;
        };
        let mut current = self.file_nodes.root();
        for segment in path {
            // Children are in name order, so the exact spelling is found at once.
            let segment = segment.to_str()?;
            current = match self.child_named(current, segment) {
                Some(child) => child,
                // Only K, Greek question mark and Greek varia decompose entirely to
                // ASCII (K, semicolon and grave accent). Other ASCII misses are final.
                None if !case_insensitive
                    && segment.is_ascii()
                    && memchr::memchr3(b'K', b';', b'`', segment.as_bytes()).is_none() =>
                {
                    return None;
                }
                None => {
                    let matches = literal_name_matcher(segment, case_insensitive);
                    self.file_nodes[current]
                        .children
                        .iter()
                        .copied()
                        .find(|&child| matches(self.file_nodes[child].name()))?
                }
            };
        }
        Some(current)
    }

    /// The node at `path`, spelled exactly as indexed.
    pub(crate) fn find_exact_path(&self, path: &Path) -> Option<SlabIndex> {
        let path = path.strip_prefix("/").ok()?;
        let mut current = self.file_nodes.root();
        for name in path {
            current = self.child_named(current, &name.to_string_lossy())?;
        }
        Some(current)
    }

    /// Get all subnode indices of a given node index
    pub fn all_subnodes(
        &self,
        index: SlabIndex,
        cancel: CancellationToken,
    ) -> Option<Vec<SlabIndex>> {
        let mut result = Vec::new();
        let mut i = 0;
        self.all_subnodes_recursive(index, &mut result, &mut i, cancel)?;
        Some(result)
    }

    fn all_subnodes_recursive(
        &self,
        index: SlabIndex,
        out: &mut Vec<SlabIndex>,
        i: &mut usize,
        cancel: CancellationToken,
    ) -> Option<()> {
        for &child in &self.file_nodes[index].children {
            cancel.is_cancelled_sparse(*i)?;
            *i += 1;
            out.push(child);
            self.all_subnodes_recursive(child, out, i, cancel)?;
        }
        Some(())
    }

    /// The subnodes of every root, each listed once: the order of `all_subnodes` of
    /// each root in turn with repeats removed. Walks each node at most once, so
    /// nested roots, such as the many folders matching a short folder search, do
    /// not walk their shared subtrees again.
    pub(crate) fn all_subnodes_once(
        &self,
        roots: &[SlabIndex],
        cancel: CancellationToken,
    ) -> Option<Vec<SlabIndex>> {
        let mut out = Vec::new();
        let mut listed = NodeSet::default();
        // Roots whose subnodes are all listed.
        let mut walked = NodeSet::default();
        let mut i = 0;
        for &root in roots {
            cancel.is_cancelled_sparse(i)?;
            i += 1;
            // A listed node's subnodes were listed after it.
            if listed.contains(root) || !walked.insert(root) {
                continue;
            }
            self.list_new_subnodes(root, &mut out, &mut listed, &walked, &mut i, cancel)?;
        }
        Some(out)
    }

    fn list_new_subnodes(
        &self,
        index: SlabIndex,
        out: &mut Vec<SlabIndex>,
        listed: &mut NodeSet,
        walked: &NodeSet,
        i: &mut usize,
        cancel: CancellationToken,
    ) -> Option<()> {
        for &child in &self.file_nodes[index].children {
            cancel.is_cancelled_sparse(*i)?;
            *i += 1;
            if !listed.insert(child) {
                continue;
            }
            out.push(child);
            if !walked.contains(child) {
                self.list_new_subnodes(child, out, listed, walked, i, cancel)?;
            }
        }
        Some(())
    }

    /// Adds a node to the slab and the name index. The caller lists it among its
    /// parent's children.
    pub(crate) fn push_node(
        &mut self,
        parent: Option<SlabIndex>,
        name: impl AsRef<str> + Into<Box<str>>,
        metadata: SlabNodeMetadataCompact,
    ) -> SlabIndex {
        // The node points at its name's key in the name index.
        let index = match self.name_index.postings_of(name.as_ref()) {
            Some((key, postings)) => {
                let index = self.file_nodes.insert(SlabNode::new(parent, key, metadata));
                postings.insert(index, &self.file_nodes);
                index
            }
            None => {
                let key: Box<str> = name.into();
                let text = unsafe { std::str::from_raw_parts(key.as_ptr(), key.len()) };
                let index = self
                    .file_nodes
                    .insert(SlabNode::new(parent, text, metadata));
                self.name_index.add_name(key, index);
                index
            }
        };
        self.sort_indexes.changed(index);
        index
    }

    /// Removes a node by path and its children recursively.
    fn remove_node_path(&mut self, path: &Path) -> Option<SlabIndex> {
        let current = self.find_exact_path(path)?;
        self.remove_node(current);
        Some(current)
    }

    // Create node chain of specific path
    pub(crate) fn create_node_chain(&mut self, path: &Path) -> SlabIndex {
        let path = path
            .strip_prefix("/")
            .expect("create_node_chain only accepts absolute path");
        let mut current = self.file_nodes.root();
        let mut current_path = PathBuf::from("/");
        for name in path {
            current_path.push(name);
            let name = name.to_string_lossy();
            current = if let Some(index) = self.child_named(current, &name) {
                index
            } else {
                let metadata = std::fs::symlink_metadata(&current_path)
                    .map(NodeMetadata::from)
                    .ok();
                // Each item on the path holds the next, so it is a folder even when
                // its metadata cannot be read.
                let index = self.push_node(
                    Some(current),
                    name,
                    match metadata {
                        Some(metadata) => SlabNodeMetadataCompact::some(metadata),
                        None => SlabNodeMetadataCompact::unaccessible_dir(),
                    },
                );
                self.insert_child(current, index);
                index
            };
        }
        current
    }

    /// Walks `path` again and applies what it found; returns the path's node.
    /// - If path is not under the watch root, None is returned.
    /// - Procedure contains metadata fetching, if metadata fetching failed, None is returned.
    #[cfg(test)]
    fn scan_path_recursive(&mut self, path: &Path) -> Option<SlabIndex> {
        let stop = self.stop;
        let scanned = self
            .scan_config()
            .scan(path.to_path_buf(), &move || stop.load(Ordering::Relaxed))?;
        let ScanOutcome::Walked { path: walked, .. } = &scanned.outcome else {
            self.apply_fs_events(ScannedEvents {
                paths: vec![scanned],
                attributes: vec![],
                root_rescan: false,
                max_event_id: None,
            });
            return None;
        };
        let walked = walked.clone();
        self.apply_fs_events(ScannedEvents {
            paths: vec![scanned],
            attributes: vec![],
            root_rescan: false,
            max_event_id: None,
        });
        self.find_exact_path(&walked)
    }

    /// Copies what walks of event paths need, so that they can run without the cache.
    fn scan_config(&self) -> ScanConfig {
        ScanConfig {
            root: self.file_nodes.path().to_path_buf(),
            ignores: self.file_nodes.ignore_paths().clone(),
            includes: self.file_nodes.include_paths().clone(),
            exclusions: self.file_nodes.exclusions.clone(),
            volumes: None,
        }
    }

    pub fn walk_data<'p>(
        &self,
        phantom1: &'p mut PathBuf,
        phantom2: &'p mut Vec<PathBuf>,
        phantom3: &'p mut Vec<PathBuf>,
        scan_cancellation_token: CancellationToken,
    ) -> WalkData<'p, impl Fn() -> bool + Send + Sync + Copy + 'static> {
        *phantom1 = self.file_nodes.path().to_path_buf();
        *phantom2 = self.file_nodes.ignore_paths().clone();
        *phantom3 = self.file_nodes.include_paths().clone();
        let stop = self.stop;
        WalkData::new(phantom1, phantom2, phantom3, false, move || {
            stop.load(Ordering::Relaxed) || scan_cancellation_token.is_cancelled().is_none()
        })
        .with_exclusions(self.file_nodes.exclusions.clone())
    }

    pub fn rescan_with_walk_data<F>(&mut self, walk_data: &WalkData<'_, F>) -> Option<()>
    where
        F: Fn() -> bool + Send + Sync,
    {
        let Some(new_cache) = Self::walk_fs_with_walk_data(walk_data, self.stop) else {
            info!("Rescan cancelled.");
            return None;
        };
        *self = new_cache;
        Some(())
    }

    pub fn rescan(&mut self) {
        // Remove all memory consuming cache early for memory consumption in Self::walk_fs_new.
        let Some(new_cache) = Self::walk_fs_with_walk_data(
            &WalkData::new(
                self.file_nodes.path(),
                self.file_nodes.ignore_paths(),
                self.file_nodes.include_paths(),
                false,
                || self.stop.load(Ordering::Relaxed),
            )
            .with_exclusions(self.file_nodes.exclusions.clone()),
            self.stop,
        ) else {
            info!("Rescan cancelled.");
            return;
        };
        *self = new_cache;
    }

    /// Removes a node and its children recursively by index.
    fn remove_node(&mut self, index: SlabIndex) {
        // Remove parent reference, make whole subtree unreachable.
        if let Some(parent) = self.file_nodes[index].parent() {
            self.detach_child(parent, index);
        }
        let mut removed = vec![];
        let mut stack = vec![index];
        while let Some(current) = stack.pop() {
            stack.extend_from_slice(&self.file_nodes[current].children);
            removed.push(current);
        }
        self.remove_nodes(removed);
    }

    /// Checks that the index is whole: every node is under the root once, with its
    /// folder's children in name order; each node points at its name's key in the
    /// name index; and each key has nodes, so no removed name is left.
    #[cfg(test)]
    pub(crate) fn assert_whole(&self) {
        let mut reached = 1;
        let mut stack = vec![self.file_nodes.root()];
        while let Some(index) = stack.pop() {
            let children = &self.file_nodes[index].children;
            assert!(
                children.is_sorted_by_key(|&child| self.file_nodes[child].name()),
                "children of {:?} are out of order",
                self.node_path(index)
            );
            for &child in children {
                assert_eq!(self.file_nodes[child].parent(), Some(index));
                reached += 1;
                stack.push(child);
            }
        }
        assert_eq!(reached, self.file_nodes.len(), "items outside the tree");
        let mut listed = 0;
        for (name, indices) in self.name_index.map() {
            assert!(!indices.is_empty(), "{name:?} is kept without items");
            for &index in indices.iter() {
                let own = self.file_nodes[index].name();
                assert_eq!(
                    (own.as_ptr(), own.len()),
                    (name.as_ptr(), name.len()),
                    "item {} does not point at {name:?}",
                    index.get()
                );
                listed += 1;
            }
        }
        assert_eq!(listed, self.file_nodes.len());
    }

    /// The identity of an existing node; `None` if the slot is empty.
    pub fn node_identity(&self, index: SlabIndex) -> Option<NodeIdentity> {
        self.file_nodes.get(index)?;
        let generation = self.slot_generations.get(index.get()).copied().unwrap_or(0);
        Some(NodeIdentity { index, generation })
    }

    /// Whether the node `identity` was taken from still exists, unmoved.
    pub fn is_current(&self, identity: NodeIdentity) -> bool {
        self.node_identity(identity.index) == Some(identity)
    }

    /// Unique per cache; identities are only comparable within one instance.
    pub fn instance(&self) -> u64 {
        self.instance
    }

    /// Writes a snapshot directly from the cache, without copying the slab or the
    /// name index.
    pub fn flush_snapshot_to_file(&self, cache_path: &Path) -> Result<()> {
        self.flush_snapshot_to_file_at(cache_path, self.last_event_id)
    }

    /// Like `flush_snapshot_to_file`, recording `last_event_id` as the durable
    /// replay cursor (used to stay behind stalled event work).
    pub fn flush_snapshot_to_file_at(&self, cache_path: &Path, last_event_id: u64) -> Result<()> {
        let storage = PersistentStorageRef {
            version: Num,
            exclusion_patterns: self.exclusion_patterns(),
            last_event_id,
            event_history: self.event_history,
            path: self.file_nodes.path(),
            ignore_paths: self.file_nodes.ignore_paths(),
            include_paths: self.file_nodes.include_paths(),
            slab_root: self.file_nodes.root(),
            slab: self.file_nodes.slab(),
            name_index: self.name_index.map(),
            rescan_count: self.rescan_count,
        };
        write_cache_to_file(cache_path, &storage).context("Write cache to file failed.")
    }

    pub(crate) fn update_last_event_id(&mut self, event_id: u64) {
        if event_id <= self.last_event_id {
            debug!("last_event_id {} |< {event_id}", self.last_event_id);
        } else {
            debug!("last_event_id {} => {event_id}", self.last_event_id);
            self.last_event_id = event_id;
        }
    }

    pub fn last_event_id(&mut self) -> u64 {
        self.last_event_id
    }

    /// The FSEvents history that `last_event_id` counts in, recorded when the
    /// index was scanned; see `everything_mac_sdk::event_history_id`. `None` for
    /// an index saved before 0.1.77 until the watcher records the current one.
    pub fn event_history(&self) -> Option<u128> {
        self.event_history
    }

    pub fn set_event_history(&mut self, history: Option<u128>) {
        self.event_history = history;
    }

    /// Whether events updated sizes or dates in place since the last call. Those
    /// updates keep node IDs, so they do not count as structural changes.
    pub fn take_metadata_changed(&mut self) -> bool {
        std::mem::take(&mut self.metadata_changed)
    }

    /// Whether a size or date filter read metadata the indexer had not stored yet
    /// since the last call. The index then differs from its saved copy.
    pub fn take_metadata_loaded(&mut self) -> bool {
        std::mem::take(&mut self.metadata_loaded)
    }

    /// Plans an in-place attribute read for an indexed item without touching the
    /// filesystem. Returns `None` when the item is missing or its indexed type does
    /// not match `kind` (requiring a structural scan, or a rescan for the root).
    fn plan_attribute_read(&self, path: &Path, kind: NodeFileType) -> Option<AttributeScan> {
        let index = self.node_index_for_path(path)?;
        if self.file_nodes[index].file_type_hint() != kind {
            return None;
        }
        let identity = self.node_identity(index)?;
        Some(AttributeScan {
            identity,
            path: path.to_path_buf(),
            kind,
            is_root: path == self.file_nodes.path(),
        })
    }

    pub fn rescan_count(&self) -> u64 {
        self.rescan_count
    }

    /// Note that this function doesn't fetch metadata (even if it's not cached) for the nodes.
    pub fn query_files(
        &mut self,
        query: &str,
        cancellation_token: CancellationToken,
    ) -> Result<Option<Vec<SearchResultNode>>> {
        self.search_with_options(query, SearchOptions::default(), cancellation_token)
            .map(|outcome| {
                outcome
                    .nodes
                    .map(|nodes| self.expand_file_nodes_inner::<false>(&nodes))
            })
    }

    /// Returns a node info vector with the same length as the input nodes.
    /// If the given node is not found, an empty SearchResultNode is returned.
    pub fn expand_file_nodes(&mut self, nodes: &[SlabIndex]) -> Vec<SearchResultNode> {
        self.expand_file_nodes_inner::<true>(nodes)
    }

    /// Expand indexed paths and already cached metadata without filesystem I/O.
    /// Interactive viewports can display names before loading optional metadata.
    pub fn expand_cached_file_nodes(&mut self, nodes: &[SlabIndex]) -> Vec<SearchResultNode> {
        self.expand_file_nodes_inner::<false>(nodes)
    }

    /// IDs only: collect work for a background metadata indexer without filesystem I/O.
    pub fn pending_metadata_ids(&self) -> Vec<SlabIndex> {
        self.file_nodes
            .iter()
            .filter_map(|(id, node)| node.metadata.is_none().then_some(id))
            .collect()
    }

    /// Resolve outstanding jobs immediately before dispatching their filesystem reads.
    /// Skips nodes that were removed or already have metadata. Files in one folder
    /// share its path, which is built once for each run of siblings.
    pub fn pending_metadata_jobs(&self, ids: &[SlabIndex]) -> Vec<(NodeIdentity, PathBuf)> {
        let mut jobs = Vec::with_capacity(ids.len());
        let mut folder: Option<(SlabIndex, PathBuf)> = None;
        for &id in ids {
            let Some(node) = self.file_nodes.get(id) else {
                continue;
            };
            if !node.metadata.is_none() {
                continue;
            }
            let path = match node.parent() {
                Some(parent) => {
                    if folder.as_ref().is_none_or(|(known, _)| *known != parent) {
                        folder = self.node_path(parent).map(|path| (parent, path));
                    }
                    let Some((_, path)) = &folder else {
                        continue;
                    };
                    path.join(node.name())
                }
                None => match self.node_path(id) {
                    Some(path) => path,
                    None => continue,
                },
            };
            if let Some(identity) = self.node_identity(id) {
                jobs.push((identity, path));
            }
        }
        jobs
    }

    /// Stores metadata read for `pending_metadata_jobs`, ignoring late reads for nodes
    /// that a filesystem event removed, replaced, or refreshed in the meantime.
    /// The existing snapshot format already persists size, creation and modification dates.
    pub fn store_indexed_metadata(
        &mut self,
        read: &[(NodeIdentity, SlabNodeMetadataCompact)],
    ) -> bool {
        let mut stored = false;
        for &(identity, metadata) in read {
            let id = identity.index;
            if !self.is_current(identity) || !self.file_nodes[id].metadata.is_none() {
                continue;
            }
            let type_changed = self.file_nodes[id].file_type_hint() != metadata.file_type_hint();
            self.file_nodes[id].metadata = metadata;
            self.sort_indexes.metadata_changed(id, type_changed);
            stored = true;
        }
        stored
    }

    fn expand_file_nodes_inner<const FETCH_META: bool>(
        &mut self,
        nodes: &[SlabIndex],
    ) -> Vec<SearchResultNode> {
        nodes
            .iter()
            .copied()
            .map(|node_index| {
                let path = self.node_path(node_index);
                let metadata = self
                    .file_nodes
                    .get_mut(node_index)
                    .map(|node| {
                        match (node.state(), &path) {
                            (State::None, Some(path)) if FETCH_META => {
                                // try fetching metadata if it's not cached and cache them
                                let metadata = match std::fs::symlink_metadata(path) {
                                    Ok(metadata) => SlabNodeMetadataCompact::some(metadata.into()),
                                    Err(_) => SlabNodeMetadataCompact::unaccessible(),
                                };
                                let type_changed =
                                    node.file_type_hint() != metadata.file_type_hint();
                                node.metadata = metadata;
                                self.sort_indexes.metadata_changed(node_index, type_changed);
                                metadata
                            }
                            _ => node.metadata,
                        }
                    })
                    .unwrap_or_else(SlabNodeMetadataCompact::unaccessible);
                SearchResultNode {
                    path: path.unwrap_or_default(),
                    metadata,
                }
            })
            .collect()
    }

    /// Returns whether a batch touched indexed data (including removals).
    /// Ignored paths and history/no-op events still advance the event checkpoint.
    pub fn handle_fs_events(&mut self, events: Vec<FsEvent>) -> Result<bool, HandleFSEError> {
        let stop = self.stop;
        let scan = self.plan_fs_events(events)?;
        // Stopping leaves the batch unapplied, to be replayed from FSEvents.
        let Some(scanned) = scan.scan(move || stop.load(Ordering::Relaxed)) else {
            return Ok(false);
        };
        if scanned.needs_rescan() {
            self.rescan_count = self.rescan_count.saturating_add(1);
            return Err(HandleFSEError::Rescan);
        }
        Ok(self.apply_fs_events(scanned))
    }

    /// Handles a batch of events without filesystem I/O: reports when a full rescan
    /// is needed and separates structural folder walks from in-place attribute reads.
    /// The returned scan needs no access to the cache, so it can run off-lock while
    /// searches continue; pass its result to `apply_fs_events` or `apply_changes`.
    pub fn plan_fs_events(&mut self, events: Vec<FsEvent>) -> Result<EventScan, HandleFSEError> {
        let max_event_id = events.iter().map(|e| e.id).max();
        let root = self.file_nodes.path().to_path_buf();
        // If rescan needed, early exit. Attribute changes of the root itself, such as
        // a touch or a Finder tag, are read in place off-lock below instead.
        let mut dropped = false;
        if events.iter().any(|event| {
            if event.flag.contains(EventFlag::HistoryDone) {
                info!("History processing done: {:?}", event);
            }
            if !event.should_rescan(&root)
                || (event.path == root && in_place_kind(event.flag).is_some())
            {
                false
            } else if is_replayable_drop(event.flag) {
                info!("Events dropped: {:?}", event);
                dropped = true;
                false
            } else {
                warn!("Event rescan: {:?}", event);
                true
            }
        }) {
            self.rescan_count = self.rescan_count.saturating_add(1);
            return Err(HandleFSEError::Rescan);
        }
        if dropped {
            return Err(HandleFSEError::Dropped);
        }
        // Attribute-only changes read fresh metadata off-lock and update indexed items
        // in place: IDs stay valid and a folder's subtree is not walked again.
        let mut root_not_updated = false;
        let mut attr_by_path: hashbrown::HashMap<PathBuf, Option<AttributeScan>> =
            hashbrown::HashMap::new();
        let mut structural_events = Vec::new();
        for event in events {
            let Some(kind) = in_place_kind(event.flag) else {
                structural_events.push(event);
                continue;
            };
            if let Some(planned) = self.plan_attribute_read(&event.path, kind) {
                match attr_by_path.entry(event.path.clone()) {
                    hashbrown::hash_map::Entry::Vacant(slot) => {
                        slot.insert(Some(planned));
                    }
                    hashbrown::hash_map::Entry::Occupied(mut slot) => {
                        if let Some(existing) = slot.get()
                            && existing.kind != kind
                        {
                            // Conflicting types for the same path in one batch:
                            // fall back to a structural scan (or rescan for root).
                            slot.insert(None);
                            if event.path == root {
                                root_not_updated = true;
                            } else {
                                structural_events.push(event);
                            }
                        }
                    }
                }
            } else {
                // Walking the root again would read everything; rescan instead.
                root_not_updated |= event.path == root;
                structural_events.push(event);
            }
        }
        if root_not_updated {
            warn!("Root attribute event not applied in place");
            self.rescan_count = self.rescan_count.saturating_add(1);
            return Err(HandleFSEError::Rescan);
        }
        let paths = scan_paths(structural_events);
        let attributes = attr_by_path
            .into_values()
            .flatten()
            .filter(|attr| !paths.iter().any(|p| attr.path.starts_with(p)))
            .collect();
        Ok(EventScan {
            paths,
            attributes,
            max_event_id,
            config: self.scan_config(),
        })
    }

    /// Reads `paths` and `attribute_paths` from disk again, such as those of a walk
    /// that was set aside; applying the result records no event position. Attribute
    /// retries stay attribute-only rather than turning into recursive folder walks.
    pub fn walk_again(
        &mut self,
        mut paths: Vec<PathBuf>,
        attribute_paths: Vec<(PathBuf, NodeFileType)>,
    ) -> Result<EventScan, HandleFSEError> {
        let root = self.file_nodes.path().to_path_buf();
        let mut attr_by_path: hashbrown::HashMap<PathBuf, Option<AttributeScan>> =
            hashbrown::HashMap::new();
        for (path, kind) in attribute_paths {
            if let Some(planned) = self.plan_attribute_read(&path, kind) {
                match attr_by_path.entry(path.clone()) {
                    hashbrown::hash_map::Entry::Vacant(slot) => {
                        slot.insert(Some(planned));
                    }
                    hashbrown::hash_map::Entry::Occupied(mut slot) => {
                        if let Some(existing) = slot.get()
                            && existing.kind != kind
                        {
                            slot.insert(None);
                            if path == root {
                                self.rescan_count = self.rescan_count.saturating_add(1);
                                return Err(HandleFSEError::Rescan);
                            }
                            paths.push(path);
                        }
                    }
                }
            } else if path == root {
                self.rescan_count = self.rescan_count.saturating_add(1);
                return Err(HandleFSEError::Rescan);
            } else {
                paths.push(path);
            }
        }
        let paths = topmost_paths(paths);
        let attributes = attr_by_path
            .into_values()
            .flatten()
            .filter(|attr| !paths.iter().any(|p| attr.path.starts_with(p)))
            .collect();
        Ok(EventScan {
            paths,
            attributes,
            max_event_id: None,
            config: self.scan_config(),
        })
    }

    /// Applies what an `EventScan` read from disk. Returns whether indexed items changed.
    /// Items whose metadata alone changed are updated in place; see
    /// `take_metadata_changed`. To apply large changes in steps, use
    /// `ScannedEvents::into_changes` and `apply_changes`.
    pub fn apply_fs_events(&mut self, scanned: ScannedEvents) -> bool {
        self.apply_changes(&mut scanned.into_changes(), None)
    }

    /// Removes items on other volumes, which scans now skip, from an index saved
    /// before they did. Returns whether any were indexed.
    pub fn remove_other_volumes(&mut self) -> bool {
        let volumes = crate::other_volumes(self.file_nodes.path(), self.file_nodes.include_paths());
        self.remove_volumes(&volumes)
    }

    pub(crate) fn remove_volumes(&mut self, volumes: &OtherVolumes) -> bool {
        let mut changed = false;
        for mount in volumes.skipped() {
            changed |= self.remove_node_path(mount).is_some();
        }
        changed
    }
}

/// An indexed item whose attribute-only FSEvent will be read from disk off-lock.
struct AttributeScan {
    identity: NodeIdentity,
    path: PathBuf,
    kind: NodeFileType,
    is_root: bool,
}

/// The paths a batch of events must read again from disk, with the settings their
/// walks need; see `SearchCache::plan_fs_events`.
pub struct EventScan {
    paths: Vec<PathBuf>,
    attributes: Vec<AttributeScan>,
    max_event_id: Option<u64>,
    config: ScanConfig,
}

impl EventScan {
    /// Whether nothing needs to be read from disk.
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.attributes.is_empty()
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Attribute-only targets in this scan, kept separate so retries never turn a
    /// directory attribute event into a recursive subtree walk.
    pub fn attribute_retries(&self) -> Vec<(PathBuf, NodeFileType)> {
        self.attributes
            .iter()
            .map(|attr| (attr.path.clone(), attr.kind))
            .collect()
    }

    /// Every path this scan will touch (both structural walks and attribute reads).
    pub fn all_paths(&self) -> Vec<PathBuf> {
        self.paths
            .iter()
            .cloned()
            .chain(self.attributes.iter().map(|attr| attr.path.clone()))
            .collect()
    }

    /// Uses `volumes` instead of the mount table.
    pub fn with_volumes(mut self, volumes: OtherVolumes) -> Self {
        self.config.volumes = Some(volumes);
        self
    }

    /// Reads the paths and attribute updates from disk. Returns `None` if `cancel`
    /// returned true.
    pub fn scan(mut self, cancel: impl Fn() -> bool + Send + Sync) -> Option<ScannedEvents> {
        let mut paths = Vec::with_capacity(self.paths.len());
        let mut attributes = Vec::with_capacity(self.attributes.len());
        let mut root_rescan = false;
        let ensure_volumes = |config: &mut ScanConfig| {
            if config.volumes.is_none() {
                config.volumes = Some(crate::other_volumes(&config.root, &config.includes));
            }
        };
        for attr in self.attributes {
            if cancel() {
                return None;
            }
            if let Ok(meta) = attr.path.symlink_metadata() {
                let compact = SlabNodeMetadataCompact::some(meta.into());
                if compact.file_type_hint() == attr.kind {
                    attributes.push((attr.identity, compact));
                    continue;
                }
            }
            if attr.is_root {
                root_rescan = true;
            } else {
                ensure_volumes(&mut self.config);
                paths.push(self.config.scan(attr.path, &cancel)?);
            }
        }
        if !self.paths.is_empty() {
            ensure_volumes(&mut self.config);
            for path in self.paths {
                paths.push(self.config.scan(path, &cancel)?);
            }
        }
        Some(ScannedEvents {
            paths,
            attributes,
            root_rescan,
            max_event_id: self.max_event_id,
        })
    }
}

/// What an `EventScan` found on disk, for `SearchCache::apply_fs_events`.
pub struct ScannedEvents {
    pub(crate) paths: Vec<ScannedPath>,
    pub(crate) attributes: Vec<(NodeIdentity, SlabNodeMetadataCompact)>,
    pub(crate) root_rescan: bool,
    pub(crate) max_event_id: Option<u64>,
}

impl ScannedEvents {
    /// Whether an in-place root attribute read could not be applied and requires a rescan.
    pub fn needs_rescan(&self) -> bool {
        self.root_rescan
    }
}

struct ScanConfig {
    root: PathBuf,
    ignores: Vec<PathBuf>,
    includes: Vec<PathBuf>,
    exclusions: fswalk::Exclusions,
    /// Read from the mount table when a scan starts, unless set.
    volumes: Option<OtherVolumes>,
}

pub(crate) struct ScannedPath {
    /// The path an event named.
    pub(crate) requested: PathBuf,
    pub(crate) outcome: ScanOutcome,
}

pub(crate) enum ScanOutcome {
    Missing,
    /// The path, as spelled on disk, is ignored, excluded or on another volume.
    Ignored(PathBuf),
    /// The walked item, at its path as spelled on disk.
    Walked {
        path: PathBuf,
        node: Node,
    },
}

impl ScanConfig {
    /// Returns `None` if cancelled.
    fn scan(&self, requested: PathBuf, cancel: &(impl Fn() -> bool + Sync)) -> Option<ScannedPath> {
        debug!("Scanning path: {requested:?}");
        // A path that is gone, or below a folder that cannot be entered, is left out
        // of the index, as a full scan could not list it either.
        if requested.symlink_metadata().is_err() {
            return Some(ScannedPath {
                requested,
                outcome: ScanOutcome::Missing,
            });
        }
        // Case-insensitive volumes also resolve a name that differs from the stored
        // one only by case or Unicode normalization, such as the old side of
        // `mv Foo foo`. Index the stored name, and drop siblings whose spelling no
        // longer exists.
        let path = match (
            requested.parent(),
            requested.file_name(),
            on_disk_name(&requested),
        ) {
            (Some(parent), Some(name), Some(stored)) if stored != name => parent.join(stored),
            _ => requested.clone(),
        };
        let none = OtherVolumes::default();
        let volumes = self.volumes.as_ref().unwrap_or(&none);
        // For incremental data, we need metadata
        let walk_data = WalkData::new(&path, &self.ignores, &self.includes, true, cancel)
            .with_exclusions(self.exclusions.clone())
            .with_volumes(volumes);
        let outcome = if walk_data.ignores(&path)
            || self
                .exclusions
                .is_excluded(&path, path.symlink_metadata().is_ok_and(|m| m.is_dir()))
        {
            ScanOutcome::Ignored(path)
        } else {
            let node = walk_it_without_root_chain(&walk_data)?;
            ScanOutcome::Walked { path, node }
        };
        Some(ScannedPath { requested, outcome })
    }
}

/// The item's name as stored on disk, which on case-insensitive volumes can differ
/// from `path`'s last component by case or Unicode normalization. A final symlink
/// is not followed.
pub(crate) fn on_disk_name(path: &Path) -> Option<std::ffi::OsString> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    #[repr(C, align(8))]
    struct Reply([u8; 4096]);
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_NAME,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut reply = Reply([0; 4096]);
    let status = unsafe {
        libc::getattrlist(
            path.as_ptr(),
            (&raw mut request).cast(),
            reply.0.as_mut_ptr().cast(),
            reply.0.len(),
            libc::FSOPT_NOFOLLOW,
        )
    };
    if status != 0 {
        return None;
    }
    // A u32 length, then an attrreference_t whose data offset is relative to the
    // reference itself and points at the NUL-terminated name.
    const REFERENCE: usize = size_of::<u32>();
    let reference: libc::attrreference_t =
        unsafe { std::ptr::read_unaligned(reply.0.as_ptr().add(REFERENCE).cast()) };
    let start = REFERENCE.checked_add(usize::try_from(reference.attr_dataoffset).ok()?)?;
    let end = start.checked_add(reference.attr_length as usize)?;
    let name = reply.0.get(start..end)?.split(|&byte| byte == 0).next()?;
    Some(std::ffi::OsString::from_vec(name.to_vec()))
}

/// Events dropped only on their way to this process. The kernel dropping them,
/// a new event history, or a change to the watched root itself means the history
/// cannot replay what changed.
fn is_replayable_drop(flag: EventFlag) -> bool {
    flag.contains(EventFlag::UserDropped)
        && !flag.intersects(
            EventFlag::KernelDropped | EventFlag::RootChanged | EventFlag::EventIdsWrapped,
        )
}

/// Attribute changes can update one item in place when they cannot affect its descendants.
fn in_place_kind(flag: EventFlag) -> Option<NodeFileType> {
    const ATTRIBUTES: EventFlag = EventFlag::ItemInodeMetaMod
        .union(EventFlag::ItemFinderInfoMod)
        .union(EventFlag::ItemChangeOwner)
        .union(EventFlag::ItemXattrMod);
    const STRUCTURAL: EventFlag = EventFlag::ItemCreated
        .union(EventFlag::ItemRemoved)
        .union(EventFlag::ItemRenamed)
        .union(EventFlag::MustScanSubDirs)
        .union(EventFlag::Cloned)
        .union(EventFlag::IsHardlink)
        .union(EventFlag::IsLastHardlink)
        .union(EventFlag::Mount)
        .union(EventFlag::Unmount)
        .union(EventFlag::RootChanged)
        .union(EventFlag::UserDropped)
        .union(EventFlag::KernelDropped)
        .union(EventFlag::EventIdsWrapped)
        .union(EventFlag::HistoryDone);
    const TYPES: EventFlag = EventFlag::ItemIsFile
        .union(EventFlag::ItemIsDir)
        .union(EventFlag::ItemIsSymlink);
    // A directory permission change can reveal or hide every descendant.
    if flag.intersects(STRUCTURAL)
        || flag.contains(EventFlag::ItemIsDir | EventFlag::ItemChangeOwner)
    {
        return None;
    }
    let kind = flag & TYPES;
    if kind == EventFlag::ItemIsFile && flag.intersects(ATTRIBUTES | EventFlag::ItemModified) {
        Some(NodeFileType::File)
    } else if kind == EventFlag::ItemIsDir
        && flag.intersects(ATTRIBUTES)
        && (flag - EventFlag::ItemIsDir - EventFlag::OwnEvent - ATTRIBUTES).is_empty()
    {
        Some(NodeFileType::Dir)
    } else {
        None
    }
}

/// Returns the slab indices of strict ancestors above `file_nodes.path()`
/// (excluding the configured root itself). Empty when the monitor root is `/`.
fn compute_strict_ancestors(file_nodes: &FileNodes) -> Vec<SlabIndex> {
    if file_nodes.is_empty() || file_nodes.path() == Path::new("/") {
        return Vec::new();
    }
    let Ok(rel) = file_nodes.path().strip_prefix("/") else {
        return Vec::new();
    };
    let mut current = file_nodes.root();
    let mut ancestors = Vec::new();
    for segment in rel {
        let Some(children) = file_nodes.get(current).map(|node| &node.children) else {
            return Vec::new();
        };
        let Some(name) = segment.to_str() else {
            return Vec::new();
        };
        let next = children
            .binary_search_by(|&child| file_nodes[child].name().cmp(name))
            .ok()
            .map(|pos| children[pos])
            .or_else(|| {
                let matches = literal_name_matcher(name, false);
                children
                    .iter()
                    .copied()
                    .find(|&child| matches(file_nodes[child].name()))
            });
        let Some(next) = next else {
            return Vec::new();
        };
        ancestors.push(current);
        current = next;
    }
    ancestors
}

fn expand_highlight_normalizations(terms: Vec<String>) -> Vec<String> {
    let mut expanded = Vec::with_capacity(terms.len());
    let mut seen = HashSet::with_capacity(terms.len());
    for term in terms {
        for variant in crate::segment::normalization_variants(&term) {
            if seen.insert(variant.clone()) {
                expanded.push(variant);
            }
        }
    }
    expanded
}

/// Compute the minimal set of paths that must be rescanned for a batch of FsEvents.
///
/// Goals:
/// 1. Filter out events that do not require incremental rescans (e.g. `ReScan` / `Nop` variants
///    such as RootChanged or HistoryDone). Higher-level logic either rebuilds the cache or simply
///    updates the event id for those.
/// 2. Keep only `ScanType::SingleNode` and `ScanType::Folder` paths.
/// 3. Deduplicate ancestors and descendants:
///    - Skip a path if it is already covered by an ancestor (`path.starts_with(ancestor)`).
///    - When inserting an ancestor, remove all of its descendants that were previously added.
///    - Keep only a single entry for identical paths; later duplicates are considered covered.
/// 4. Return the minimal cover—the smallest set of paths whose rescans still cover every change.
///
/// Usage:
/// - `SearchCache::handle_fs_events` iterates over the returned paths and calls
///   `scan_path_recursive` on each of them to avoid redundant rescans of descendants or duplicates.
/// - High-frequency FSEvents often bubble many changes from the same subtree; merging them here
///   significantly reduces IO and metadata fetch work downstream.
///
/// Complexity:
/// - Approximately O(n log n + m * depth): sort by depth first, then scan linearly while checking
///   ancestors.
/// - If we ever need additional speed we can explore trie/prefix-tree structures.
///
/// Corner cases:
/// - Empty input → returns an empty `Vec`.
/// - Duplicate identical paths → only one is kept (later duplicates are skipped via `starts_with`).
/// - Child path seen before its ancestor → the ancestor replaces all children, so only the ancestor remains.
/// - Ancestor seen before its child → the child is skipped.
/// - Sibling paths never interfere with each other and are all kept.
/// - Paths that merely share prefixes (e.g. `/foo/bar` vs `/foo/barista`) are both retained because
///   `Path::starts_with` compares path components.
/// - Folder and `SingleNode` events participate together; we only look at the hierarchy.
/// - `PathBuf` values are compared as-is without normalisation, so symlinks are left untouched—the
///   caller must provide consistent inputs.
///
/// Result:
/// - Local benchmarks skipped rescans for 173,034 events out of 415,449.
fn scan_paths(events: Vec<FsEvent>) -> Vec<PathBuf> {
    topmost_paths(
        events
            .into_iter()
            .filter(|event| {
                // Sometimes there are ridiculous events assuming dir as file, so we always scan them as folder
                matches!(
                    event.flag.scan_type(),
                    ScanType::SingleNode | ScanType::Folder
                )
            })
            .map(|event| event.path),
    )
}

/// `paths` without those below another, which walks of it read.
fn topmost_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut candidates: Vec<(PathBuf, usize)> = paths
        .into_iter()
        .map(|path| {
            let depth = path_depth(&path);
            (path, depth)
        })
        .collect();

    candidates.sort_unstable_by(|(path_a, depth_a), (path_b, depth_b)| {
        depth_a.cmp(depth_b).then_with(|| path_a.cmp(path_b))
    });
    candidates.dedup_by(|(path_a, _), (path_b, _)| path_a == path_b);

    let mut selected = Vec::with_capacity(candidates.len());
    let mut selected_set = HashSet::with_capacity(candidates.len());
    for (path, _) in candidates {
        if has_selected_ancestor(&path, &selected_set) {
            continue;
        }
        selected_set.insert(path.clone());
        selected.push(path);
    }
    selected
}

fn path_depth(path: &Path) -> usize {
    path.components().count()
}

fn has_selected_ancestor(path: &Path, selected: &HashSet<PathBuf>) -> bool {
    if selected.is_empty() {
        return false;
    }
    if selected.contains(path) {
        return true;
    }
    let mut ancestor = path.to_path_buf();
    while ancestor.pop() {
        if selected.contains(&ancestor) {
            return true;
        }
    }
    false
}

/// Error type for `SearchCache::handle_fs_event`.
#[derive(Debug)]
pub enum HandleFSEError {
    /// Full rescan is required.
    Rescan,
    /// macOS dropped events on their way to this process, as it does when many
    /// arrive at once, but kept them in the volume's event history. Watching again
    /// from `last_event_id` replays them, this batch included, without a rescan.
    Dropped,
}

/// Note: This function is expected to be called with WalkData which metadata is not fetched.
/// Adds `node` and its descendants to the slab, and the address of each one's
/// name, interned in `names`, to `postings`. The walked tree is freed as it goes.
fn construct_node_slab(
    parent: Option<SlabIndex>,
    node: Node,
    slab: &mut ThinSlab<SlabNode>,
    postings: &mut Vec<(usize, SlabIndex)>,
    names: &mut Names,
) -> SlabIndex {
    let Node {
        children,
        name,
        metadata,
        is_dir,
    } = node;
    let metadata = match metadata {
        Some(metadata) => SlabNodeMetadataCompact::some(metadata),
        // Walks read the metadata of every folder, so they could not read this one's.
        None if is_dir => SlabNodeMetadataCompact::unaccessible_dir(),
        None => SlabNodeMetadataCompact::none(),
    };
    let name = names.intern_owned(name);
    let slab_node = SlabNode::new(parent, name, metadata);
    let index = slab.insert(slab_node);
    // fswalk sorts each directory's children by name before we recurse, so this
    // preorder traversal visits nodes in lexicographic path order.
    postings.push((name.as_ptr() as usize, index));
    slab[index].children = children
        .into_iter()
        .map(|node| construct_node_slab(Some(index), node, slab, postings, names))
        .collect();
    index
}

fn require_folder_expr(expr: Expr) -> Expr {
    let folder_filter = Expr::Term(Term::Filter(Filter {
        kind: FilterKind::Folder,
        argument: None,
    }));

    match expr {
        Expr::Empty => folder_filter,
        expr => Expr::And(vec![expr, folder_filter]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fswalk::NodeFileType;
    use std::{
        fs,
        path::{Component, Path, PathBuf},
    };
    use tempdir::TempDir;
    use unicode_normalization::UnicodeNormalization;

    fn depth(path: &Path) -> usize {
        path.components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count()
    }

    /// How many items below `root` match `query`. The root and its ancestors are
    /// left out: a temporary folder's random name can contain a short query.
    fn matches_below(cache: &mut SearchCache, root: &Path, query: &str) -> usize {
        let hits = cache.search(query).unwrap();
        hits.into_iter()
            .filter(|&hit| {
                cache
                    .node_path(hit)
                    .is_some_and(|path| path.starts_with(root) && path != root)
            })
            .count()
    }

    fn guard_indices(result: Result<SearchOutcome>) -> Vec<SlabIndex> {
        result
            .expect("search should succeed")
            .nodes
            .expect("noop cancellation token should not cancel")
    }

    fn guard_nodes(result: Result<Option<Vec<SearchResultNode>>>) -> Vec<SearchResultNode> {
        result
            .expect("query should succeed")
            .expect("noop cancellation token should not cancel")
    }

    fn query(cache: &mut SearchCache, query: &str) -> Vec<SearchResultNode> {
        guard_nodes(cache.query_files(query, CancellationToken::noop()))
    }

    fn scoped_search(
        cache: &mut SearchCache,
        directory_query: Option<&str>,
        query: Option<&str>,
    ) -> Vec<SearchResultNode> {
        scoped_search_with_options(
            cache,
            directory_query,
            query,
            SearchOptions::default(),
            CancellationToken::noop(),
        )
    }

    fn scoped_search_with_options(
        cache: &mut SearchCache,
        directory_query: Option<&str>,
        query: Option<&str>,
        options: SearchOptions,
        token: CancellationToken,
    ) -> Vec<SearchResultNode> {
        let indices = guard_indices(cache.search_query_with_options(
            SearchQuery {
                directory_query: directory_query.map(ToString::to_string),
                query: query.map(ToString::to_string),
            },
            options,
            token,
        ));
        cache.expand_file_nodes(&indices)
    }

    fn scoped_search_outcome(
        cache: &mut SearchCache,
        directory_query: Option<&str>,
        query: Option<&str>,
        token: CancellationToken,
    ) -> SearchOutcome {
        cache
            .search_query_with_options(
                SearchQuery {
                    directory_query: directory_query.map(ToString::to_string),
                    query: query.map(ToString::to_string),
                },
                SearchOptions::default(),
                token,
            )
            .expect("search should succeed")
    }

    fn paths_from_nodes(nodes: &[SearchResultNode]) -> Vec<String> {
        nodes
            .iter()
            .map(|node| node.path.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
    }

    fn assert_path_suffixes(paths: &[String], expected: &[&str]) {
        assert_eq!(
            paths.len(),
            expected.len(),
            "expected suffixes {expected:?}, got paths {paths:?}"
        );
        for suffix in expected {
            assert!(
                paths.iter().any(|path| path.ends_with(suffix)),
                "missing suffix {suffix:?} in {paths:?}"
            );
        }
    }

    fn assert_node_suffixes(nodes: &[SearchResultNode], expected: &[&str]) {
        let paths = paths_from_nodes(nodes);
        assert_path_suffixes(&paths, expected);
    }

    fn bytes_with_prefix(prefix: &str, len: usize) -> Vec<u8> {
        let mut bytes = prefix.as_bytes().to_vec();
        bytes.resize(len, b'x');
        bytes
    }

    fn write_sized_file(path: &Path, prefix: &str, len: usize) {
        fs::write(path, bytes_with_prefix(prefix, len)).unwrap();
    }

    fn build_base_filter_fixture(name: &str) -> (TempDir, PathBuf, SearchCache) {
        let temp_dir = TempDir::new(name).unwrap();
        let root = temp_dir.path().to_path_buf();
        for dir in [
            "Work/Docs/Nested",
            "Work/Docs/FolderMatch",
            "Work/Images",
            "Personal/Docs/Nested",
            "Personal/Docs/FolderMatch",
            "Personal/Images",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }

        write_sized_file(
            &root.join("Work/Docs/report.md"),
            "needle report document",
            4096,
        );
        write_sized_file(
            &root.join("Personal/Docs/report.md"),
            "needle report document",
            4096,
        );
        write_sized_file(&root.join("Work/Docs/notes.txt"), "needle notes", 2048);
        write_sized_file(&root.join("Personal/Docs/notes.txt"), "needle notes", 2048);
        write_sized_file(&root.join("Work/Docs/archive.md"), "needle archive", 4096);
        write_sized_file(
            &root.join("Personal/Docs/archive.md"),
            "needle archive",
            4096,
        );
        write_sized_file(&root.join("Work/Docs/draft.pdf"), "needle draft", 512);
        write_sized_file(&root.join("Personal/Docs/draft.pdf"), "needle draft", 512);
        write_sized_file(
            &root.join("Work/Docs/Nested/nested.md"),
            "needle nested document",
            2048,
        );
        write_sized_file(
            &root.join("Personal/Docs/Nested/nested.md"),
            "needle nested document",
            2048,
        );
        write_sized_file(
            &root.join("Work/Images/report.md"),
            "needle image scope",
            4096,
        );
        write_sized_file(
            &root.join("Personal/Images/report.md"),
            "needle image scope",
            4096,
        );
        write_sized_file(&root.join("Work/Docs/song.mp3"), "needle song", 1024);
        write_sized_file(&root.join("Personal/Docs/song.mp3"), "needle song", 1024);
        write_sized_file(&root.join("Work/Docs/clip.mp4"), "needle clip", 1024);
        write_sized_file(&root.join("Personal/Docs/clip.mp4"), "needle clip", 1024);
        write_sized_file(&root.join("Work/Docs/tool.exe"), "needle tool", 1024);
        write_sized_file(&root.join("Personal/Docs/tool.exe"), "needle tool", 1024);

        let cache = SearchCache::walk_fs(&root);
        (temp_dir, root, cache)
    }

    fn make_node(name: &str, children: Vec<Node>) -> Node {
        Node {
            children,
            name: name.into(),
            metadata: None,
            is_dir: false,
        }
    }

    fn make_leaf(name: &str) -> Node {
        make_node(name, vec![])
    }

    /// A name for a node built by hand, kept for the rest of the tests.
    fn leaked(name: &str) -> &'static str {
        Box::leak(Box::from(name))
    }

    fn push_child(slab: &mut ThinSlab<SlabNode>, parent: SlabIndex, name: &str) -> SlabIndex {
        let idx = slab.insert(SlabNode::new(
            Some(parent),
            leaked(name),
            SlabNodeMetadataCompact::none(),
        ));
        slab[parent].children.push(idx);
        idx
    }

    fn find_node_index(cache: &SearchCache, path: &Path) -> SlabIndex {
        let path = path.strip_prefix("/").expect("absolute path");
        let mut current = cache.file_nodes.root();
        for name in path {
            let name = name.to_string_lossy();
            current = *cache.file_nodes[current]
                .children
                .iter()
                .find(|&&idx| cache.file_nodes[idx].name() == name.as_ref())
                .expect("node should exist");
        }
        current
    }

    #[test]
    fn directory_query_only_returns_matching_directories() {
        let temp_dir = TempDir::new("directory_query_only").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Projects/Alpha/src")).unwrap();
        fs::create_dir_all(root.join("Archive/Alpha")).unwrap();
        fs::write(root.join("Projects/Alpha/src/notes.md"), b"notes").unwrap();
        fs::write(root.join("Archive/Alpha/old.md"), b"old").unwrap();
        fs::write(root.join("Alpha.txt"), b"not a directory").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some("Projects/Alpha"), None);
        let paths = paths_from_nodes(&nodes);

        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("/Projects/Alpha"));
        assert!(
            !paths
                .iter()
                .any(|path| path.ends_with("/Projects/Alpha/src"))
        );
        assert!(
            !paths
                .iter()
                .any(|path| path.ends_with("/Archive/Alpha/old.md"))
        );
        assert!(!paths.iter().any(|path| path.ends_with("/Alpha.txt")));
    }

    #[test]
    fn directory_query_only_rejects_file_type_filters() {
        let temp_dir = TempDir::new("directory_query_only_file_filter").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Folder")).unwrap();
        fs::write(root.join("OnlyFile"), b"not a directory").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some("file:OnlyFile"), None);

        assert!(nodes.is_empty());
    }

    #[test]
    fn empty_search_query_returns_all_nodes() {
        let temp_dir = TempDir::new("directory_query_none").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Projects/Alpha")).unwrap();
        fs::write(root.join("Projects/Alpha/notes.md"), b"notes").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, None, None);
        let paths = paths_from_nodes(&nodes);

        assert!(paths.iter().any(|path| path.ends_with("/Projects")));
        assert!(paths.iter().any(|path| path.ends_with("/Projects/Alpha")));
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with("/Projects/Alpha/notes.md"))
        );
    }

    #[test]
    fn empty_directory_query_is_explicit_folder_only_search() {
        let temp_dir = TempDir::new("directory_query_empty_string").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Projects/Alpha")).unwrap();
        fs::write(root.join("Projects/Alpha/notes.md"), b"notes").unwrap();
        fs::write(root.join("root.txt"), b"root").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some(""), None);
        let paths = paths_from_nodes(&nodes);

        assert!(paths.iter().any(|path| path.ends_with("/Projects")));
        assert!(paths.iter().any(|path| path.ends_with("/Projects/Alpha")));
        assert!(
            !paths
                .iter()
                .any(|path| path.ends_with("/Projects/Alpha/notes.md"))
        );
        assert!(!paths.iter().any(|path| path.ends_with("/root.txt")));
    }

    #[test]
    fn whitespace_directory_query_is_not_treated_as_absent() {
        let temp_dir = TempDir::new("directory_query_whitespace_string").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Projects/Alpha")).unwrap();
        fs::write(root.join("Projects/Alpha/notes.md"), b"notes").unwrap();
        fs::write(root.join("root.txt"), b"root").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some("   "), None);
        let paths = paths_from_nodes(&nodes);

        assert!(paths.iter().any(|path| path.ends_with("/Projects")));
        assert!(paths.iter().any(|path| path.ends_with("/Projects/Alpha")));
        assert!(
            !paths
                .iter()
                .any(|path| path.ends_with("/Projects/Alpha/notes.md"))
        );
        assert!(!paths.iter().any(|path| path.ends_with("/root.txt")));
    }

    #[test]
    fn query_only_runs_normal_single_pass_search() {
        let temp_dir = TempDir::new("query_only").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Work/Docs")).unwrap();
        fs::create_dir_all(root.join("Personal/Docs")).unwrap();
        fs::write(root.join("Work/Docs/report.md"), b"report").unwrap();
        fs::write(root.join("Personal/Docs/report.md"), b"report").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, None, Some("report*.md"));
        let paths = paths_from_nodes(&nodes);

        assert_eq!(paths.len(), 2);
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with("/Work/Docs/report.md"))
        );
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with("/Personal/Docs/report.md"))
        );
    }

    #[test]
    fn directory_query_intersects_with_main_query() {
        let temp_dir = TempDir::new("directory_query_main_query").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Work/Docs")).unwrap();
        fs::create_dir_all(root.join("Personal/Docs")).unwrap();
        fs::write(root.join("Work/Docs/report.md"), b"report").unwrap();
        fs::write(root.join("Work/Docs/report.txt"), b"report").unwrap();
        fs::write(root.join("Personal/Docs/report.md"), b"report").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some("Work/Docs"), Some("report*.md"));
        let paths = paths_from_nodes(&nodes);

        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("/Work/Docs/report.md"));
    }

    #[test]
    fn directory_query_scope_includes_deep_descendants_for_main_query() {
        let temp_dir = TempDir::new("directory_query_deep_descendants").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Scope/Target/one/two")).unwrap();
        fs::create_dir_all(root.join("Other/Target/one/two")).unwrap();
        fs::write(root.join("Scope/Target/one/two/deep.md"), b"deep").unwrap();
        fs::write(root.join("Other/Target/one/two/deep.md"), b"deep").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some("Scope/Target"), Some("deep.md"));
        let paths = paths_from_nodes(&nodes);

        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("/Scope/Target/one/two/deep.md"));
    }

    #[test]
    fn search_with_options_base_limits_main_query_to_scope_nodes() {
        let temp_dir = TempDir::new("search_with_options_base_scope").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Work/Docs")).unwrap();
        fs::create_dir_all(root.join("Personal/Docs")).unwrap();
        fs::write(root.join("Work/Docs/report.md"), b"work").unwrap();
        fs::write(root.join("Personal/Docs/report.md"), b"personal").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let scope = guard_indices(cache.search_directory_scope(
            "Work/Docs",
            SearchOptions::default(),
            CancellationToken::noop(),
        ));
        let indices = guard_indices(cache.search_with_options_base(
            "report*.md",
            Some(&scope),
            SearchOptions::default(),
            CancellationToken::noop(),
        ));
        let paths = paths_from_nodes(&cache.expand_file_nodes(&indices));

        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("/Work/Docs/report.md"));
    }

    #[test]
    fn directory_query_with_empty_main_query_returns_scope_descendants() {
        let temp_dir = TempDir::new("directory_query_empty_main_scope").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Work/Docs/Nested")).unwrap();
        fs::create_dir_all(root.join("Personal/Docs")).unwrap();
        fs::write(root.join("Work/Docs/report.md"), b"work").unwrap();
        fs::write(root.join("Work/Docs/Nested/notes.md"), b"notes").unwrap();
        fs::write(root.join("Personal/Docs/report.md"), b"personal").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some("Work/Docs"), Some(""));
        let paths = paths_from_nodes(&nodes);

        assert_eq!(paths.len(), 3);
        assert!(paths.iter().any(|path| path.ends_with("/Work/Docs/Nested")));
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with("/Work/Docs/report.md"))
        );
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with("/Work/Docs/Nested/notes.md"))
        );
        assert!(
            !paths
                .iter()
                .any(|path| path.ends_with("/Work/Docs") || path.ends_with("/Personal/Docs"))
        );
        assert!(
            !paths
                .iter()
                .any(|path| path.ends_with("/Personal/Docs/report.md"))
        );
    }

    #[test]
    fn directory_query_with_or_main_query_respects_scope_base() {
        let temp_dir = TempDir::new("directory_query_or_scope").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Work/Docs")).unwrap();
        fs::create_dir_all(root.join("Personal/Docs")).unwrap();
        fs::write(root.join("Work/Docs/report.md"), b"work report").unwrap();
        fs::write(root.join("Work/Docs/notes.md"), b"work notes").unwrap();
        fs::write(root.join("Personal/Docs/report.md"), b"personal report").unwrap();
        fs::write(root.join("Personal/Docs/notes.md"), b"personal notes").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some("Work/Docs"), Some("report.md | notes.md"));
        let paths = paths_from_nodes(&nodes);

        assert_eq!(paths.len(), 2);
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with("/Work/Docs/report.md"))
        );
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with("/Work/Docs/notes.md"))
        );
        assert!(!paths.iter().any(|path| path.contains("/Personal/Docs/")));
    }

    #[test]
    fn directory_query_with_not_main_query_uses_scope_as_universe() {
        let temp_dir = TempDir::new("directory_query_not_scope").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Work/Docs")).unwrap();
        fs::create_dir_all(root.join("Personal/Docs")).unwrap();
        fs::write(root.join("Work/Docs/report.md"), b"report").unwrap();
        fs::write(root.join("Work/Docs/draft.md"), b"draft").unwrap();
        fs::write(root.join("Personal/Docs/report.md"), b"report").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some("Work/Docs"), Some("!draft.md"));
        let paths = paths_from_nodes(&nodes);

        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("/Work/Docs/report.md"));
    }

    #[test]
    fn directory_query_with_regex_main_query_respects_scope_base() {
        let temp_dir = TempDir::new("directory_query_regex_scope").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Work/Docs")).unwrap();
        fs::create_dir_all(root.join("Personal/Docs")).unwrap();
        fs::write(root.join("Work/Docs/report-2026.md"), b"work").unwrap();
        fs::write(root.join("Work/Docs/notes.md"), b"notes").unwrap();
        fs::write(root.join("Personal/Docs/report-2026.md"), b"personal").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(
            &mut cache,
            Some("Work/Docs"),
            Some(r"regex:^report-\d+\.md$"),
        );
        let paths = paths_from_nodes(&nodes);

        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("/Work/Docs/report-2026.md"));
    }

    #[test]
    fn directory_query_with_filter_only_main_query_uses_scope_base() {
        let temp_dir = TempDir::new("directory_query_filter_scope").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Work/Docs")).unwrap();
        fs::create_dir_all(root.join("Personal/Docs")).unwrap();
        fs::write(root.join("Work/Docs/report.md"), b"work").unwrap();
        fs::write(root.join("Work/Docs/report.txt"), b"work txt").unwrap();
        fs::write(root.join("Personal/Docs/report.md"), b"personal").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some("Work/Docs"), Some("ext:md"));
        let paths = paths_from_nodes(&nodes);

        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("/Work/Docs/report.md"));
    }

    #[test]
    fn directory_query_with_and_main_query_keeps_filter_order_base_aware() {
        let temp_dir = TempDir::new("directory_query_and_order_scope").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Work/Docs")).unwrap();
        fs::create_dir_all(root.join("Personal/Docs")).unwrap();
        fs::write(root.join("Work/Docs/report.md"), b"work").unwrap();
        fs::write(root.join("Work/Docs/report.txt"), b"work txt").unwrap();
        fs::write(root.join("Personal/Docs/report.md"), b"personal").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        for query in ["report ext:md", "ext:md report"] {
            let nodes = scoped_search(&mut cache, Some("Work/Docs"), Some(query));
            let paths = paths_from_nodes(&nodes);

            assert_eq!(paths.len(), 1, "query {query:?}");
            assert!(
                paths[0].ends_with("/Work/Docs/report.md"),
                "query {query:?} returned {paths:?}"
            );
        }
    }

    #[test]
    fn directory_query_with_empty_scope_base_returns_no_main_results() {
        let temp_dir = TempDir::new("directory_query_empty_scope_base").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Empty/Scope")).unwrap();
        fs::write(root.join("outside.md"), b"outside").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some("Empty/Scope"), Some("*"));

        assert!(nodes.is_empty());
    }

    #[test]
    fn directory_query_with_parent_filter_main_query_respects_scope_base() {
        let temp_dir = TempDir::new("directory_query_parent_scope").unwrap();
        let root = temp_dir.path();
        let work_docs = root.join("Work/Docs");
        let personal_docs = root.join("Personal/Docs");
        fs::create_dir_all(&work_docs).unwrap();
        fs::create_dir_all(&personal_docs).unwrap();
        fs::write(work_docs.join("report.md"), b"work").unwrap();
        fs::write(personal_docs.join("report.md"), b"personal").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let personal_parent_query = format!(r#"parent:"{}""#, personal_docs.display());
        let work_parent_query = format!(r#"parent:"{}""#, work_docs.display());

        let outside_nodes =
            scoped_search(&mut cache, Some("Work/Docs"), Some(&personal_parent_query));
        assert!(outside_nodes.is_empty());

        let inside_nodes = scoped_search(&mut cache, Some("Work/Docs"), Some(&work_parent_query));
        let paths = paths_from_nodes(&inside_nodes);
        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("/Work/Docs/report.md"));
    }

    #[test]
    fn directory_query_with_infolder_filter_main_query_respects_scope_base() {
        let temp_dir = TempDir::new("directory_query_infolder_scope").unwrap();
        let root = temp_dir.path();
        let work_docs = root.join("Work/Docs");
        let personal_docs = root.join("Personal/Docs");
        fs::create_dir_all(work_docs.join("Nested")).unwrap();
        fs::create_dir_all(personal_docs.join("Nested")).unwrap();
        fs::write(work_docs.join("Nested/report.md"), b"work").unwrap();
        fs::write(personal_docs.join("Nested/report.md"), b"personal").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let personal_query = format!(r#"infolder:"{}""#, personal_docs.display());
        let work_query = format!(r#"infolder:"{}""#, work_docs.display());

        let outside_nodes = scoped_search(&mut cache, Some("Work/Docs"), Some(&personal_query));
        assert!(outside_nodes.is_empty());

        let inside_nodes = scoped_search(&mut cache, Some("Work/Docs"), Some(&work_query));
        let paths = paths_from_nodes(&inside_nodes);
        assert_eq!(paths.len(), 2);
        assert!(paths.iter().any(|path| path.ends_with("/Work/Docs/Nested")));
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with("/Work/Docs/Nested/report.md"))
        );
    }

    #[test]
    fn directory_query_with_nosubfolders_filter_main_query_respects_scope_base() {
        let temp_dir = TempDir::new("directory_query_nosubfolders_scope").unwrap();
        let root = temp_dir.path();
        let work_docs = root.join("Work/Docs");
        let personal_docs = root.join("Personal/Docs");
        fs::create_dir_all(work_docs.join("Nested")).unwrap();
        fs::create_dir_all(&personal_docs).unwrap();
        fs::write(work_docs.join("report.md"), b"work").unwrap();
        fs::write(work_docs.join("Nested/deep.md"), b"deep").unwrap();
        fs::write(personal_docs.join("report.md"), b"personal").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let personal_query = format!(r#"nosubfolders:"{}""#, personal_docs.display());
        let work_query = format!(r#"nosubfolders:"{}""#, work_docs.display());

        let outside_nodes = scoped_search(&mut cache, Some("Work/Docs"), Some(&personal_query));
        assert!(outside_nodes.is_empty());

        let inside_nodes = scoped_search(&mut cache, Some("Work/Docs"), Some(&work_query));
        let paths = paths_from_nodes(&inside_nodes);
        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("/Work/Docs/report.md"));
    }

    #[test]
    fn search_with_options_base_propagates_primary_cancellation() {
        let temp_dir = TempDir::new("search_with_options_base_cancel").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Work/Docs")).unwrap();
        fs::write(root.join("Work/Docs/report.md"), b"work").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let scope = guard_indices(cache.search_directory_scope(
            "Work/Docs",
            SearchOptions::default(),
            CancellationToken::noop(),
        ));
        let token = CancellationToken::new_search();
        let _ = CancellationToken::new_search();
        let outcome = cache
            .search_with_options_base("report.md", Some(&scope), SearchOptions::default(), token)
            .expect("search should not fail");

        assert!(outcome.is_cancelled());
    }

    #[test]
    fn directory_query_with_normalization_fallback_respects_scope_base() {
        let temp_dir = TempDir::new("directory_query_normalization_scope").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Work/Docs")).unwrap();
        fs::create_dir_all(root.join("Personal/Docs")).unwrap();
        fs::write(root.join("Work/Docs/cafe\u{301}.md"), b"work").unwrap();
        fs::write(root.join("Personal/Docs/cafe\u{301}.md"), b"personal").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some("Work/Docs"), Some("café.md"));
        let paths = paths_from_nodes(&nodes);

        assert_eq!(paths.len(), 1);
        assert!(
            paths[0].ends_with("/Work/Docs/café.md")
                || paths[0].ends_with("/Work/Docs/cafe\u{301}.md")
        );
    }

    #[test]
    fn directory_query_with_base_filter_permutations_stay_inside_scope() {
        let (_temp_dir, _root, mut cache) =
            build_base_filter_fixture("base_filter_permutations_scope");

        for query in [
            "file: report ext:md size:>3k dm:today",
            "size:>3k ext:md file: report dm:today",
            "dm:today report ext:md size:>3k file:",
        ] {
            let nodes = scoped_search(&mut cache, Some("Work/Docs"), Some(query));
            assert_node_suffixes(&nodes, &["/Work/Docs/report.md"]);
        }
    }

    #[test]
    fn directory_query_with_base_filter_or_and_not_combinations_do_not_escape_scope() {
        let (_temp_dir, _root, mut cache) = build_base_filter_fixture("base_filter_boolean_scope");

        for query in [
            "(ext:md | ext:txt) !archive",
            "!archive (ext:md | ext:txt)",
            "!(archive) (ext:md | ext:txt)",
        ] {
            let nodes = scoped_search(&mut cache, Some("Work/Docs"), Some(query));
            assert_node_suffixes(
                &nodes,
                &[
                    "/Work/Docs/report.md",
                    "/Work/Docs/notes.txt",
                    "/Work/Docs/Nested/nested.md",
                ],
            );
        }
    }

    #[test]
    fn directory_query_with_base_path_filters_compose_with_other_filters() {
        let (_temp_dir, root, mut cache) = build_base_filter_fixture("base_path_filters_scope");
        let work_docs = root.join("Work/Docs");
        let work_nested = root.join("Work/Docs/Nested");
        let personal_docs = root.join("Personal/Docs");
        let personal_nested = root.join("Personal/Docs/Nested");

        for query in [
            format!(r#"parent:"{}" ext:md !archive"#, work_docs.display()),
            format!(r#"ext:md !archive parent:"{}""#, work_docs.display()),
            format!(r#"nosubfolders:"{}" ext:md !archive"#, work_docs.display()),
        ] {
            let nodes = scoped_search(&mut cache, Some("Work/Docs"), Some(&query));
            assert_node_suffixes(&nodes, &["/Work/Docs/report.md"]);
        }

        let nested_query = format!(r#"infolder:"{}" ext:md"#, work_nested.display());
        let nodes = scoped_search(&mut cache, Some("Work/Docs"), Some(&nested_query));
        assert_node_suffixes(&nodes, &["/Work/Docs/Nested/nested.md"]);

        let outside_query = format!(
            r#"parent:"{}" | infolder:"{}""#,
            personal_docs.display(),
            personal_nested.display()
        );
        let nodes = scoped_search(&mut cache, Some("Work/Docs"), Some(&outside_query));
        assert!(nodes.is_empty(), "outside path filters leaked {nodes:?}");
    }

    #[test]
    fn directory_query_with_base_type_filters_with_arguments_stay_inside_scope() {
        let (_temp_dir, _root, mut cache) =
            build_base_filter_fixture("base_type_argument_filters_scope");

        for (query, expected) in [
            ("file:report", vec!["/Work/Docs/report.md"]),
            ("folder:FolderMatch", vec!["/Work/Docs/FolderMatch"]),
            ("doc:report", vec!["/Work/Docs/report.md"]),
            ("type:doc report", vec!["/Work/Docs/report.md"]),
            (
                "folder: | file:",
                vec![
                    "/Work/Docs/FolderMatch",
                    "/Work/Docs/Nested",
                    "/Work/Docs/archive.md",
                    "/Work/Docs/clip.mp4",
                    "/Work/Docs/draft.pdf",
                    "/Work/Docs/notes.txt",
                    "/Work/Docs/report.md",
                    "/Work/Docs/song.mp3",
                    "/Work/Docs/tool.exe",
                    "/Work/Docs/Nested/nested.md",
                ],
            ),
        ] {
            let nodes = scoped_search(&mut cache, Some("Work/Docs"), Some(query));
            assert_node_suffixes(&nodes, &expected);
        }
    }

    #[test]
    fn directory_query_with_base_media_executable_and_created_filters_stay_inside_scope() {
        let (_temp_dir, _root, mut cache) =
            build_base_filter_fixture("base_media_executable_filters_scope");

        for (query, expected) in [
            ("audio:song dc:today", vec!["/Work/Docs/song.mp3"]),
            ("video:clip dc:today", vec!["/Work/Docs/clip.mp4"]),
            ("exe:tool dc:today", vec!["/Work/Docs/tool.exe"]),
            (
                "(type:audio | type:video | type:exe) dc:today",
                vec![
                    "/Work/Docs/clip.mp4",
                    "/Work/Docs/song.mp3",
                    "/Work/Docs/tool.exe",
                ],
            ),
        ] {
            let nodes = scoped_search(&mut cache, Some("Work/Docs"), Some(query));
            assert_node_suffixes(&nodes, &expected);
        }
    }

    #[test]
    fn search_with_options_base_filter_branches_all_share_base() {
        let (_temp_dir, root, mut cache) =
            build_base_filter_fixture("explicit_base_filter_branches");
        let work_docs = root.join("Work/Docs");
        let personal_docs = root.join("Personal/Docs");
        let personal_nested = root.join("Personal/Docs/Nested");
        let scope = guard_indices(cache.search_directory_scope(
            "Work/Docs",
            SearchOptions::default(),
            CancellationToken::noop(),
        ));

        let or_query = format!(r#"(parent:"{}" | ext:txt)"#, personal_docs.display());
        let indices = guard_indices(cache.search_with_options_base(
            &or_query,
            Some(&scope),
            SearchOptions::default(),
            CancellationToken::noop(),
        ));
        let nodes = cache.expand_file_nodes(&indices);
        assert_node_suffixes(&nodes, &["/Work/Docs/notes.txt"]);

        let mixed_query = format!(
            r#"(infolder:"{}" | parent:"{}") ext:md !archive"#,
            personal_nested.display(),
            work_docs.display()
        );
        let indices = guard_indices(cache.search_with_options_base(
            &mixed_query,
            Some(&scope),
            SearchOptions::default(),
            CancellationToken::noop(),
        ));
        let nodes = cache.expand_file_nodes(&indices);
        assert_node_suffixes(&nodes, &["/Work/Docs/report.md"]);

        let not_query = format!(r#"!(parent:"{}") ext:md !archive"#, personal_docs.display());
        let indices = guard_indices(cache.search_with_options_base(
            &not_query,
            Some(&scope),
            SearchOptions::default(),
            CancellationToken::noop(),
        ));
        let nodes = cache.expand_file_nodes(&indices);
        assert_node_suffixes(
            &nodes,
            &["/Work/Docs/report.md", "/Work/Docs/Nested/nested.md"],
        );
    }

    #[test]
    fn overlapping_directory_scope_matches_do_not_duplicate_results() {
        let temp_dir = TempDir::new("directory_query_overlapping_scopes").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("dup/dup")).unwrap();
        fs::write(root.join("dup/dup/target.txt"), b"target").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some("dup"), Some("target.txt"));
        let paths = paths_from_nodes(&nodes);

        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("/dup/dup/target.txt"));
    }

    #[test]
    fn directory_query_respects_case_sensitivity_option() {
        let temp_dir = TempDir::new("directory_query_case_sensitivity").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Work/Docs")).unwrap();
        fs::write(root.join("Work/Docs/report.md"), b"report").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let sensitive = scoped_search_with_options(
            &mut cache,
            Some("work/docs"),
            Some("report.md"),
            SearchOptions {
                case_insensitive: false,
            },
            CancellationToken::noop(),
        );
        assert!(sensitive.is_empty());

        let insensitive = scoped_search_with_options(
            &mut cache,
            Some("work/docs"),
            Some("report.md"),
            SearchOptions {
                case_insensitive: true,
            },
            CancellationToken::noop(),
        );
        let paths = paths_from_nodes(&insensitive);

        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("/Work/Docs/report.md"));
    }

    #[test]
    fn directory_query_with_main_query_rejects_file_type_scope() {
        let temp_dir = TempDir::new("directory_query_file_type_scope").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Folder")).unwrap();
        fs::write(root.join("Folder/inside.txt"), b"inside").unwrap();
        fs::write(root.join("OnlyFile"), b"not a directory").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some("file:OnlyFile"), Some("*"));

        assert!(nodes.is_empty());
    }

    #[test]
    fn directory_query_requires_directory_matches() {
        let temp_dir = TempDir::new("directory_query_requires_directory").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Folder")).unwrap();
        fs::write(root.join("Folder/inside.txt"), b"inside").unwrap();
        fs::write(root.join("OnlyFile"), b"not a directory").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let nodes = scoped_search(&mut cache, Some("OnlyFile"), Some("*"));

        assert!(nodes.is_empty());
    }

    #[test]
    fn directory_query_search_propagates_cancelled_token() {
        let temp_dir = TempDir::new("directory_query_cancelled").unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("Folder")).unwrap();
        fs::write(root.join("Folder/inside.txt"), b"inside").unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let token = CancellationToken::new_search();
        let _ = CancellationToken::new_search();
        let outcome = scoped_search_outcome(&mut cache, Some("Folder"), Some("*"), token);

        assert!(outcome.is_cancelled());
    }

    fn manual_target_tree_file_nodes() -> (FileNodes, [SlabIndex; 3]) {
        let mut slab = ThinSlab::new();
        let root_idx = slab.insert(SlabNode::new(
            None,
            leaked("root"),
            SlabNodeMetadataCompact::none(),
        ));
        let alpha = push_child(&mut slab, root_idx, "alpha");
        let beta = push_child(&mut slab, root_idx, "beta");
        let root_target = push_child(&mut slab, root_idx, "target.txt");
        let alpha_target = push_child(&mut slab, alpha, "target.txt");
        let beta_target = push_child(&mut slab, beta, "target.txt");
        let file_nodes = FileNodes::new(
            PathBuf::from("/virtual/root"),
            Vec::new(),
            Vec::new(),
            slab,
            root_idx,
        );
        (file_nodes, [root_target, alpha_target, beta_target])
    }

    #[test]
    fn test_construct_node_slab_preserves_path_order() {
        let tree = make_node(
            "root",
            vec![
                make_node("alpha", vec![make_leaf("shared")]),
                make_node("beta", vec![make_node("gamma", vec![make_leaf("shared")])]),
                make_leaf("shared"),
            ],
        );
        let mut slab = ThinSlab::new();
        let mut postings = Vec::new();
        let mut names = Names::default();
        let root = construct_node_slab(None, tree, &mut slab, &mut postings, &mut names);
        let name_index = NameIndex::from_path_order(postings, &slab, names);
        let file_nodes = FileNodes::new(
            PathBuf::from("/virtual/root"),
            Vec::new(),
            Vec::new(),
            slab,
            root,
        );

        let shared_entries = name_index.get("shared").expect("shared entries");
        assert_eq!(shared_entries.len(), 3);
        let paths: Vec<PathBuf> = shared_entries
            .iter()
            .map(|index| file_nodes.node_path(*index).expect("path must exist"))
            .collect();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(
            paths, sorted,
            "shared entries must follow lexicographic path order"
        );
    }

    #[test]
    fn test_name_index_add_index_sorts_paths() {
        let (file_nodes, targets) = manual_target_tree_file_nodes();
        let mut name_index = NameIndex::default();

        for &index in targets.iter().rev() {
            name_index.add_index("target.txt", index, &file_nodes);
        }

        let entries = name_index
            .get("target.txt")
            .expect("target.txt entries must exist");
        assert_eq!(entries.len(), 3);
        let paths: Vec<PathBuf> = entries
            .iter()
            .map(|index| file_nodes.node_path(*index).expect("path exists"))
            .collect();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted, "add_index must maintain lexicographic order");
    }

    #[test]
    fn test_walk_fs_with_walk_data_preserves_name_index_order() {
        let temp_dir =
            TempDir::new("walk_fs_with_walk_data_orders").expect("Failed to create temp dir");
        let root = temp_dir.path();
        fs::create_dir(root.join("beta")).unwrap();
        fs::create_dir(root.join("alpha")).unwrap();
        fs::File::create(root.join("target.txt")).unwrap();
        fs::File::create(root.join("alpha/target.txt")).unwrap();
        fs::File::create(root.join("beta/target.txt")).unwrap();

        let walk_data = WalkData::simple(root, false);
        let cache =
            SearchCache::walk_fs_with_walk_data(&walk_data, &NEVER_STOPPED).expect("walk cache");

        let entries = cache
            .name_index
            .get("target.txt")
            .expect("target.txt entries");
        assert_eq!(entries.len(), 3);
        let paths: Vec<PathBuf> = entries
            .iter()
            .map(|index| cache.file_nodes.node_path(*index).expect("path exists"))
            .collect();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(
            paths, sorted,
            "walk_fs_with_walk_data must yield lexicographically ordered slab indices"
        );
    }

    #[test]
    fn test_search_cache_walk_and_verify() {
        let temp_dir = TempDir::new("test_cache").expect("Failed to create temp directory");
        let temp_path = temp_dir.path();

        fs::create_dir_all(temp_path.join("subdir")).expect("Failed to create subdirectory");
        fs::File::create(temp_path.join("file1.txt")).expect("Failed to create file");
        fs::File::create(temp_path.join("subdir/file2.txt")).expect("Failed to create file");

        let cache = SearchCache::walk_fs(temp_path);

        assert_eq!(cache.file_nodes.len(), 4 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 4 + depth(temp_path));
    }

    #[test]
    fn create_node_chain_existing_path_is_idempotent() {
        let temp_dir = TempDir::new("create_node_chain_existing_path_is_idempotent")
            .expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("alpha/beta")).expect("Failed to create directories");

        let mut cache = SearchCache::walk_fs(root);
        let target = root.join("alpha/beta");
        let before = cache.file_nodes.len();
        let first = cache.create_node_chain(&target);
        let after_first = cache.file_nodes.len();
        let second = cache.create_node_chain(&target);

        assert_eq!(first, second, "existing path should return stable index");
        assert_eq!(before, after_first, "existing path should not add nodes");
        assert_eq!(
            cache.file_nodes.node_path(first).expect("node path exists"),
            target
        );
    }

    #[test]
    fn create_node_chain_creates_missing_tail_with_unaccessible_metadata() {
        let temp_dir = TempDir::new("create_node_chain_creates_missing_tail")
            .expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("existing")).expect("Failed to create directories");

        let mut cache = SearchCache::walk_fs(root);
        let target = root.join("existing/missing/leaf");
        let before = cache.file_nodes.len();
        let index = cache.create_node_chain(&target);
        let after = cache.file_nodes.len();

        assert_eq!(after, before + 2, "missing tail should add two nodes");
        assert_eq!(
            cache.file_nodes.node_path(index).expect("node path exists"),
            target
        );

        let existing_index = find_node_index(&cache, &root.join("existing"));
        let missing_index = find_node_index(&cache, &root.join("existing/missing"));
        let leaf_index = find_node_index(&cache, &target);

        assert_eq!(cache.file_nodes[existing_index].state(), State::Some);
        assert_eq!(cache.file_nodes[missing_index].state(), State::Unaccessible);
        assert_eq!(cache.file_nodes[leaf_index].state(), State::Unaccessible);
        // Only folders hold the items an event names.
        assert_eq!(
            cache.file_nodes[missing_index].file_type_hint(),
            NodeFileType::Dir
        );
        assert_eq!(
            cache.file_nodes[leaf_index].file_type_hint(),
            NodeFileType::Dir
        );

        let missing_entries = cache
            .name_index
            .get("missing")
            .expect("missing entry should exist");
        assert!(missing_entries.iter().any(|&idx| idx == missing_index));
        let leaf_entries = cache
            .name_index
            .get("leaf")
            .expect("leaf entry should exist");
        assert!(leaf_entries.iter().any(|&idx| idx == leaf_index));
    }

    #[test]
    fn create_node_chain_existing_file_metadata_is_unchanged() {
        let temp_dir = TempDir::new("create_node_chain_existing_file_metadata")
            .expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("dir")).expect("Failed to create directories");
        fs::File::create(root.join("dir/file.txt")).expect("Failed to create file");

        let mut cache = SearchCache::walk_fs(root);
        let target = root.join("dir/file.txt");
        let index = cache.create_node_chain(&target);

        assert_eq!(cache.file_nodes[index].state(), State::None);
        assert_eq!(cache.file_nodes[index].file_type_hint(), NodeFileType::File);
    }

    #[test]
    fn create_node_chain_root_returns_root() {
        let temp_dir = TempDir::new("create_node_chain_root_returns_root")
            .expect("Failed to create temp directory");
        let root = temp_dir.path();
        let mut cache = SearchCache::walk_fs(root);
        let before = cache.file_nodes.len();

        let index = cache.create_node_chain(Path::new("/"));

        assert_eq!(index, cache.file_nodes.root());
        assert_eq!(cache.file_nodes.len(), before);
    }

    #[test]
    #[should_panic(expected = "create_node_chain only accepts absolute path")]
    fn create_node_chain_rejects_relative_paths() {
        let temp_dir = TempDir::new("create_node_chain_rejects_relative_paths")
            .expect("Failed to create temp directory");
        let root = temp_dir.path();
        let mut cache = SearchCache::walk_fs(root);

        let _ = cache.create_node_chain(Path::new("relative/path"));
    }

    // --- New comprehensive tests for recent changes ---

    #[test]
    fn node_index_for_path_with_absolute_paths() {
        let temp_dir =
            TempDir::new("node_index_for_path_absolute").expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("alpha/beta/gamma")).expect("Failed to create directories");
        fs::File::create(root.join("alpha/beta/file.txt")).expect("Failed to create file");

        let cache = SearchCache::walk_fs(root);

        // Test retrieval with absolute paths
        let alpha_index = cache.node_index_for_path(&root.join("alpha"));
        assert!(alpha_index.is_some(), "should find alpha directory");

        let beta_index = cache.node_index_for_path(&root.join("alpha/beta"));
        assert!(beta_index.is_some(), "should find alpha/beta directory");

        let file_index = cache.node_index_for_path(&root.join("alpha/beta/file.txt"));
        assert!(file_index.is_some(), "should find file.txt");

        let nonexistent = cache.node_index_for_path(&root.join("alpha/nonexistent"));
        assert!(nonexistent.is_none(), "should not find nonexistent path");
    }

    #[test]
    fn node_index_for_path_with_relative_path_fails() {
        let temp_dir =
            TempDir::new("node_index_for_path_relative").expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("dir")).expect("Failed to create directory");

        let cache = SearchCache::walk_fs(root);

        // Relative paths should not be found
        let result = cache.node_index_for_path(Path::new("dir"));
        assert!(result.is_none(), "relative paths should not match");
    }

    #[test]
    fn node_path_returns_absolute_paths() {
        let temp_dir = TempDir::new("node_path_absolute").expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("folder/subfolder")).expect("Failed to create directories");
        fs::File::create(root.join("folder/file.txt")).expect("Failed to create file");

        let cache = SearchCache::walk_fs(root);

        let folder_index = cache
            .node_index_for_path(&root.join("folder"))
            .expect("folder should exist");
        let folder_path = cache
            .node_path(folder_index)
            .expect("should get folder path");
        assert!(
            folder_path.is_absolute(),
            "returned path should be absolute"
        );
        assert_eq!(folder_path, root.join("folder"));

        let file_index = cache
            .node_index_for_path(&root.join("folder/file.txt"))
            .expect("file should exist");
        let file_path = cache.node_path(file_index).expect("should get file path");
        assert!(file_path.is_absolute(), "returned path should be absolute");
        assert_eq!(file_path, root.join("folder/file.txt"));
    }

    #[test]
    fn walk_it_creates_full_parent_chain() {
        let temp_dir =
            TempDir::new("walk_it_parent_chain").expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("deep/nested/structure"))
            .expect("Failed to create directories");

        let cache = SearchCache::walk_fs(root);

        // Verify root node exists at the filesystem root
        let root_index = cache.file_nodes.root();
        let root_name = cache.file_nodes[root_index].name();
        assert_eq!(root_name, "/", "root node should be named '/'");

        // Traverse down to verify the chain is complete
        let mut current_index = root_index;
        for segment in root.strip_prefix("/").unwrap() {
            let found = cache.file_nodes[current_index]
                .children
                .iter()
                .find(|&&child_idx| cache.file_nodes[child_idx].name() == segment);
            assert!(found.is_some(), "should find segment in parent chain",);
            current_index = *found.unwrap();
        }
    }

    #[test]
    fn walk_it_deep_path_has_all_ancestors() {
        let temp_dir =
            TempDir::new("walk_it_deep_ancestors").expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("a/b/c/d/e")).expect("Failed to create directories");

        let cache = SearchCache::walk_fs(root);

        // Find the deepest node
        let e_index = cache
            .node_index_for_path(&root.join("a/b/c/d/e"))
            .expect("deepest node should exist");

        // Verify we can navigate all the way back to root
        let mut current = e_index;
        let mut visited = vec![];

        // Traverse upwards to collect all ancestors
        loop {
            visited.push(current);
            if current == cache.file_nodes.root() {
                break;
            }
            let parent = cache.file_nodes[current].parent();
            if let Some(p) = parent {
                current = p;
            } else {
                panic!("Node should have parent until reaching root");
            }
        }

        // Should have at least: /, <temp_dir_segments...>, a, b, c, d, e
        assert!(
            visited.len() >= 6,
            "should have visited at least 6 ancestors (including self)"
        );
    }

    #[test]
    fn remove_node_path_with_absolute_paths() {
        let temp_dir =
            TempDir::new("remove_node_absolute").expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("to_remove/child")).expect("Failed to create directories");
        fs::File::create(root.join("to_remove/file.txt")).expect("Failed to create file");

        let mut cache = SearchCache::walk_fs(root);

        let before_count = cache.file_nodes.len();
        let target_path = root.join("to_remove");

        // Verify node exists before removal
        assert!(cache.node_index_for_path(&target_path).is_some());

        // Remove the node
        let removed = cache.remove_node_path(&target_path);
        assert!(removed.is_some(), "should return removed node index");

        let after_count = cache.file_nodes.len();
        assert!(
            after_count < before_count,
            "node count should decrease after removal"
        );

        // Verify node no longer exists
        assert!(cache.node_index_for_path(&target_path).is_none());
        assert!(
            cache
                .node_index_for_path(&target_path.join("child"))
                .is_none()
        );
    }

    #[test]
    fn create_node_chain_with_deep_missing_ancestors() {
        let temp_dir = TempDir::new("create_node_chain_deep_missing")
            .expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("exists")).expect("Failed to create directory");

        let mut cache = SearchCache::walk_fs(root);
        let before = cache.file_nodes.len();

        // Create chain for a deeply nested path that doesn't exist on disk
        let target = root.join("exists/missing1/missing2/missing3/leaf");
        let index = cache.create_node_chain(&target);
        let after = cache.file_nodes.len();

        // Should add 4 new nodes: missing1, missing2, missing3, leaf
        assert_eq!(after, before + 4, "should add 4 missing nodes");

        // Verify path is correct
        assert_eq!(
            cache.node_path(index).expect("node path should exist"),
            target
        );

        // Verify all intermediate nodes are marked as unaccessible
        let missing1_index = cache
            .node_index_for_path(&root.join("exists/missing1"))
            .expect("missing1 should exist");
        assert_eq!(
            cache.file_nodes[missing1_index].state(),
            State::Unaccessible
        );
    }

    #[test]
    fn create_node_chain_preserves_existing_metadata() {
        let temp_dir = TempDir::new("create_node_chain_preserves_metadata")
            .expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("dir")).expect("Failed to create directory");
        fs::File::create(root.join("dir/existing.txt")).expect("Failed to create file");

        let mut cache = SearchCache::walk_fs(root);

        // Get the original metadata state
        let existing_index = cache
            .node_index_for_path(&root.join("dir/existing.txt"))
            .expect("file should exist");
        let original_state = cache.file_nodes[existing_index].state();
        let original_type = cache.file_nodes[existing_index].file_type_hint();

        // Call create_node_chain on the existing path
        let new_index = cache.create_node_chain(&root.join("dir/existing.txt"));

        // Should return the same index
        assert_eq!(new_index, existing_index);

        // Metadata should be unchanged
        assert_eq!(cache.file_nodes[new_index].state(), original_state);
        assert_eq!(cache.file_nodes[new_index].file_type_hint(), original_type);
    }

    #[test]
    fn scan_path_recursive_with_absolute_path() {
        let temp_dir =
            TempDir::new("scan_path_recursive_absolute").expect("Failed to create temp directory");
        let root = temp_dir.path();

        let mut cache = SearchCache::walk_fs(root);
        let initial_count = cache.file_nodes.len();

        // Create new content after initial walk
        fs::create_dir_all(root.join("new_dir/sub")).expect("Failed to create directories");
        fs::File::create(root.join("new_dir/file.txt")).expect("Failed to create file");

        // Scan the new path with absolute path
        let result = cache.scan_path_recursive(&root.join("new_dir"));
        assert!(result.is_some(), "should successfully scan new directory");

        let after_count = cache.file_nodes.len();
        assert!(
            after_count > initial_count,
            "should have added nodes from scan"
        );

        // Verify the new nodes are accessible
        assert!(cache.node_index_for_path(&root.join("new_dir")).is_some());
        assert!(
            cache
                .node_index_for_path(&root.join("new_dir/sub"))
                .is_some()
        );
        assert!(
            cache
                .node_index_for_path(&root.join("new_dir/file.txt"))
                .is_some()
        );
    }

    #[test]
    fn scan_path_recursive_handles_nonexistent_file() {
        let temp_dir =
            TempDir::new("scan_path_nonexistent").expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("existing")).expect("Failed to create directory");

        let mut cache = SearchCache::walk_fs(root);

        // Try to scan a path that doesn't exist
        let result = cache.scan_path_recursive(&root.join("existing/nonexistent.txt"));
        assert!(result.is_none(), "should return None for nonexistent path");
    }

    #[test]
    fn event_scans_run_apart_from_the_cache_and_apply_later() {
        let temp_dir = TempDir::new("event_scan_apart").unwrap();
        let root = temp_dir.path();
        let mut cache = SearchCache::walk_fs(root);
        fs::create_dir_all(root.join("new/sub")).unwrap();
        fs::File::create(root.join("new/sub/a.txt")).unwrap();
        let id = cache.last_event_id() + 1;
        let scan = cache
            .plan_fs_events(vec![FsEvent {
                path: root.join("new"),
                id,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsDir,
            }])
            .unwrap();
        assert_eq!(scan.paths(), [root.join("new")]);
        let scanned = scan.scan(|| false).unwrap();
        // Nothing changes, including the event position, until the scan is applied.
        assert!(cache.node_index_for_path(&root.join("new")).is_none());
        assert_ne!(cache.last_event_id(), id);
        assert!(cache.apply_fs_events(scanned));
        assert!(
            cache
                .node_index_for_path(&root.join("new/sub/a.txt"))
                .is_some()
        );
        assert_eq!(cache.last_event_id(), id);
        // A cancelled scan leaves the batch unapplied.
        let scan = cache
            .plan_fs_events(vec![FsEvent {
                path: root.join("new"),
                id: id + 1,
                flag: EventFlag::ItemRemoved | EventFlag::ItemIsDir,
            }])
            .unwrap();
        assert!(scan.scan(|| true).is_none());
        assert_eq!(cache.last_event_id(), id);
    }

    #[test]
    fn other_volumes_are_left_out_of_live_updates_and_old_indexes() {
        let temp_dir = TempDir::new("other_volumes_live").unwrap();
        let root = temp_dir.path();
        for dir in ["usb/sub", "backup/keep", "backup/other"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        // An index saved before scans skipped other volumes.
        let mut cache = SearchCache::walk_fs(root);
        let includes = [root.join("backup/keep")];
        let volumes =
            fswalk::OtherVolumes::new(root, &includes, [root.join("usb"), root.join("backup")]);
        assert!(cache.remove_volumes(&volumes));
        assert!(cache.node_index_for_path(&root.join("usb")).is_none());
        assert!(!cache.remove_volumes(&volumes), "Nothing is left to remove");
        // Events on a skipped volume, including its mount, add nothing.
        fs::File::create(root.join("usb/sub/new.txt")).unwrap();
        let id = cache.last_event_id() + 1;
        let events = vec![
            FsEvent {
                path: root.join("usb"),
                id,
                flag: EventFlag::Mount | EventFlag::ItemIsDir,
            },
            FsEvent {
                path: root.join("usb/sub/new.txt"),
                id,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsFile,
            },
        ];
        let scanned = cache
            .plan_fs_events(events)
            .unwrap()
            .with_volumes(volumes)
            .scan(|| false)
            .unwrap();
        assert!(!cache.apply_fs_events(scanned));
        assert!(cache.node_index_for_path(&root.join("usb")).is_none());
        assert!(
            cache
                .node_index_for_path(&root.join("usb/sub/new.txt"))
                .is_none()
        );
    }

    #[test]
    fn path_handling_with_unicode_characters() {
        let temp_dir = TempDir::new("path_unicode").expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("文件夹/子目录")).expect("Failed to create directories");
        fs::File::create(root.join("文件夹/文件.txt")).expect("Failed to create file");

        let cache = SearchCache::walk_fs(root);

        // Verify Unicode paths work correctly
        let folder_index = cache.node_index_for_path(&root.join("文件夹"));
        assert!(folder_index.is_some(), "should find Unicode folder");

        let file_index = cache.node_index_for_path(&root.join("文件夹/文件.txt"));
        assert!(file_index.is_some(), "should find Unicode file");

        // Verify path reconstruction
        let file_path = cache
            .node_path(file_index.unwrap())
            .expect("should get file path");
        assert_eq!(file_path, root.join("文件夹/文件.txt"));
    }

    #[test]
    fn path_handling_with_special_characters() {
        let temp_dir = TempDir::new("path_special").expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("dir with spaces/sub-dir"))
            .expect("Failed to create directories");
        fs::File::create(root.join("dir with spaces/file (1).txt")).expect("Failed to create file");

        let cache = SearchCache::walk_fs(root);

        // Verify paths with spaces and special chars work
        let dir_index = cache.node_index_for_path(&root.join("dir with spaces"));
        assert!(dir_index.is_some(), "should find directory with spaces");

        let file_index = cache.node_index_for_path(&root.join("dir with spaces/file (1).txt"));
        assert!(
            file_index.is_some(),
            "should find file with special characters"
        );
    }

    #[test]
    fn walk_it_without_root_chain_comparison() {
        let temp_dir =
            TempDir::new("walk_without_root_chain").expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("test_dir")).expect("Failed to create directory");

        let walk_data = WalkData::simple(root, true);

        // Test walk_it_without_root_chain
        let tree_without_chain = walk_it_without_root_chain(&walk_data).expect("walk succeeded");
        assert_eq!(
            &*tree_without_chain.name,
            root.file_name().unwrap().to_str().unwrap(),
            "root node should match directory name"
        );

        // Test walk_it (with root chain)
        let tree_with_chain = walk_it(&walk_data).expect("walk succeeded");
        assert_eq!(
            &*tree_with_chain.name, "/",
            "root of chain should be filesystem root"
        );

        // Navigate down the chain to find the actual root directory
        let root_name = root.file_name().unwrap().to_str().unwrap();

        // Traverse to find the target directory in the chain
        let mut found_root = false;
        fn find_in_tree<'a>(node: &'a Node, name: &str) -> Option<&'a Node> {
            if &*node.name == name {
                return Some(node);
            }
            for child in &node.children {
                if let Some(found) = find_in_tree(child, name) {
                    return Some(found);
                }
            }
            None
        }

        if let Some(target_node) = find_in_tree(&tree_with_chain, root_name) {
            found_root = true;
            // This node should have same structure as tree_without_chain
            assert_eq!(&*target_node.name, &*tree_without_chain.name);
        }

        assert!(found_root, "should find target directory in parent chain");
    }

    #[test]
    fn node_path_edge_cases() {
        let temp_dir = TempDir::new("node_path_edge").expect("Failed to create temp directory");
        let root = temp_dir.path();

        let cache = SearchCache::walk_fs(root);

        // Test root node path
        let root_index = cache.file_nodes.root();
        let root_path = cache.node_path(root_index);
        assert!(root_path.is_some(), "root should have a path");
        assert_eq!(
            root_path.unwrap(),
            PathBuf::from("/"),
            "root path should be '/'"
        );
    }

    #[test]
    fn create_node_chain_intermediate_nodes_have_correct_parents() {
        let temp_dir =
            TempDir::new("create_node_chain_parents").expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::create_dir_all(root.join("a")).expect("Failed to create directory");

        let mut cache = SearchCache::walk_fs(root);

        // Create a chain with multiple missing levels
        let target = root.join("a/b/c/d");
        cache.create_node_chain(&target);

        // Verify parent relationships
        let d_index = cache.node_index_for_path(&target).expect("d should exist");
        let c_index = cache
            .node_index_for_path(&root.join("a/b/c"))
            .expect("c should exist");
        let b_index = cache
            .node_index_for_path(&root.join("a/b"))
            .expect("b should exist");

        // Check parent pointers
        assert_eq!(
            cache.file_nodes[d_index].parent(),
            Some(c_index),
            "d's parent should be c"
        );
        assert_eq!(
            cache.file_nodes[c_index].parent(),
            Some(b_index),
            "c's parent should be b"
        );
    }

    #[test]
    fn test_handle_fs_event_add() {
        // Create a temporary directory.
        let temp_dir = TempDir::new("test_events").expect("Failed to create temp directory");
        let temp_path = temp_dir.path();

        let mut cache = SearchCache::walk_fs(temp_dir.path());

        assert_eq!(cache.file_nodes.len(), 1 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 1 + depth(temp_path));

        fs::File::create(temp_path.join("new_file.txt")).expect("Failed to create file");

        let mock_events = vec![FsEvent {
            path: temp_path.join("new_file.txt"),
            id: cache.last_event_id + 1,
            flag: EventFlag::ItemCreated,
        }];

        assert!(cache.handle_fs_events(mock_events).unwrap());

        assert_eq!(cache.file_nodes.len(), 2 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 2 + depth(temp_path));
        assert_eq!(cache.search("new_file.txt").unwrap().len(), 1);
    }

    #[test]
    fn event_refresh_signal_tracks_ignored_paths_modifications_and_removals() {
        let temp = TempDir::new("event_refresh_signal").unwrap();
        let root = temp.path();
        let ignored = root.join("ignored");
        fs::create_dir(&ignored).unwrap();
        let file = root.join("file.txt");
        fs::write(&file, b"before").unwrap();
        let mut cache = SearchCache::walk_fs_with_ignore(root, std::slice::from_ref(&ignored));
        let send = |cache: &mut SearchCache, path: PathBuf, flag| {
            let id = cache.last_event_id() + 1;
            let changed = cache
                .handle_fs_events(vec![FsEvent { path, id, flag }])
                .unwrap();
            assert_eq!(cache.last_event_id(), id);
            changed
        };
        assert!(!send(
            &mut cache,
            root.to_path_buf(),
            EventFlag::HistoryDone
        ));
        fs::write(ignored.join("log.txt"), b"noise").unwrap();
        assert!(!send(
            &mut cache,
            ignored.join("log.txt"),
            EventFlag::ItemCreated
        ));
        assert!(!send(
            &mut cache,
            root.join("never-indexed"),
            EventFlag::ItemRemoved
        ));
        // A rewritten file keeps its node; only its size and dates change.
        fs::write(&file, b"after").unwrap();
        assert!(!send(&mut cache, file.clone(), EventFlag::ItemModified));
        assert!(cache.take_metadata_changed());
        fs::remove_file(&file).unwrap();
        assert!(send(&mut cache, file, EventFlag::ItemRemoved));
        assert!(cache.search("file.txt").unwrap().is_empty());
    }

    #[test]
    fn test_handle_fs_event_add_before_search() {
        let temp_dir = TempDir::new("test_events").expect("Failed to create temp directory");
        let temp_path = temp_dir.path();
        fs::File::create(temp_path.join("new_file.txt")).expect("Failed to create file");

        let mut cache = SearchCache::walk_fs(temp_dir.path());

        assert_eq!(cache.file_nodes.len(), 2 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 2 + depth(temp_path));

        let mock_events = vec![FsEvent {
            path: temp_path.join("new_file.txt"),
            id: cache.last_event_id + 1,
            flag: EventFlag::ItemCreated,
        }];

        cache.handle_fs_events(mock_events).unwrap();

        assert_eq!(cache.file_nodes.len(), 2 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 2 + depth(temp_path));
        assert_eq!(cache.search("new_file.txt").unwrap().len(), 1);
    }

    // Processing outdated fs event is required to avoid bouncing.
    #[test]
    fn test_handle_outdated_fs_event() {
        let temp_dir = TempDir::new("test_events").expect("Failed to create temp directory");
        let temp_path = temp_dir.path();

        let mut cache = SearchCache::walk_fs(temp_dir.path());

        assert_eq!(cache.file_nodes.len(), 1 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 1 + depth(temp_path));

        fs::File::create(temp_path.join("new_file.txt")).expect("Failed to create file");

        let mock_events = vec![FsEvent {
            path: temp_path.join("new_file.txt"),
            id: cache.last_event_id.saturating_sub(1),
            flag: EventFlag::ItemCreated,
        }];

        cache.handle_fs_events(mock_events).unwrap();

        assert_eq!(cache.file_nodes.len(), 2 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 2 + depth(temp_path));
        assert_eq!(cache.search("new_file.txt").unwrap().len(), 1);
    }

    #[test]
    fn test_search_with_regex_query() {
        let temp_dir = TempDir::new("test_search_regex_query").unwrap();
        let dir = temp_dir.path();

        fs::File::create(dir.join("foo123.txt")).unwrap();
        fs::File::create(dir.join("bar.txt")).unwrap();

        let mut cache = SearchCache::walk_fs(dir);
        let indices = cache.search("regex:foo\\d+").unwrap();
        assert_eq!(indices.len(), 1);
        let nodes = cache.expand_file_nodes(&indices);
        assert_eq!(nodes.len(), 1);
        assert!(nodes[0].path.ends_with("foo123.txt"));

        // ensure other names are not matched
        let miss = cache.search("regex:bar\\d+").unwrap();
        assert!(miss.is_empty());
    }

    #[test]
    fn and_with_not_propagates_cancellation() {
        let temp_dir = TempDir::new("and_with_not_propagates_cancellation").unwrap();
        let dir = temp_dir.path();

        fs::File::create(dir.join("foo.txt")).unwrap();
        fs::File::create(dir.join("bar.txt")).unwrap();

        let mut cache = SearchCache::walk_fs(dir);
        let token = CancellationToken::new_search();
        let _ = CancellationToken::new_search(); // cancel previous token

        let result = cache.search_with_options(
            "bar !foo",
            SearchOptions {
                case_insensitive: false,
            },
            token,
        );
        assert!(matches!(result, Ok(SearchOutcome { nodes: None, .. })));
    }

    #[test]
    fn test_search_case_insensitive_option() {
        let temp_dir = TempDir::new("test_search_case_insensitive_option").unwrap();
        let dir = temp_dir.path();

        fs::File::create(dir.join("Alpha.TXT")).unwrap();
        fs::File::create(dir.join("beta.txt")).unwrap();

        let mut cache = SearchCache::walk_fs(dir);
        let opts = SearchOptions {
            case_insensitive: true,
        };
        let indices =
            guard_indices(cache.search_with_options("alpha.txt", opts, CancellationToken::noop()));
        assert_eq!(indices.len(), 1);
        let nodes = cache.expand_file_nodes(&indices);
        assert_eq!(nodes.len(), 1);
        assert!(nodes[0].path.ends_with("Alpha.TXT"));

        let opts = SearchOptions {
            case_insensitive: true,
        };
        let miss =
            guard_indices(cache.search_with_options("gamma.txt", opts, CancellationToken::noop()));
        assert!(miss.is_empty());
    }

    #[test]
    fn test_wildcard_search_case_sensitivity() {
        let temp_dir = TempDir::new("test_wildcard_search_case_sensitivity").unwrap();
        let dir = temp_dir.path();

        fs::File::create(dir.join("AlphaOne.md")).unwrap();
        fs::File::create(dir.join("alphaTwo.md")).unwrap();
        fs::File::create(dir.join("beta.txt")).unwrap();

        let mut cache = SearchCache::walk_fs(dir);

        let opts = SearchOptions {
            case_insensitive: false,
        };
        let indices =
            guard_indices(cache.search_with_options("alpha*.md", opts, CancellationToken::noop()));
        let nodes = cache.expand_file_nodes(&indices);
        assert_eq!(nodes.len(), 1);
        assert!(nodes[0].path.ends_with("alphaTwo.md"));

        let opts = SearchOptions {
            case_insensitive: true,
        };
        let indices =
            guard_indices(cache.search_with_options("alpha*.md", opts, CancellationToken::noop()));
        let nodes = cache.expand_file_nodes(&indices);
        assert_eq!(nodes.len(), 2);
        assert!(nodes.iter().any(|node| node.path.ends_with("AlphaOne.md")));
        assert!(nodes.iter().any(|node| node.path.ends_with("alphaTwo.md")));
    }

    #[test]
    fn test_search_empty_cancelled_returns_none() {
        let temp_dir = TempDir::new("search_empty_cancelled").unwrap();
        fs::File::create(temp_dir.path().join("alpha.txt")).unwrap();
        let cache = SearchCache::walk_fs(temp_dir.path());

        let token = CancellationToken::new_search();
        let _ = CancellationToken::new_search();

        assert!(cache.search_empty(token).is_none());
    }

    #[test]
    fn test_search_with_options_cancelled_returns_none() {
        let temp_dir = TempDir::new("search_with_options_cancelled").unwrap();
        fs::File::create(temp_dir.path().join("file_a.txt")).unwrap();
        let mut cache = SearchCache::walk_fs(temp_dir.path());

        let token = CancellationToken::new_search();
        let _ = CancellationToken::new_search();

        let result = cache.search_with_options(
            "file_a",
            SearchOptions {
                case_insensitive: false,
            },
            token,
        );
        assert!(matches!(result, Ok(SearchOutcome { nodes: None, .. })));
    }

    #[test]
    fn normalization_variants_ascii_and_inert_return_single() {
        assert_eq!(
            crate::segment::normalization_variants("office/report.txt"),
            vec!["office/report.txt"]
        );
        // CJK characters are normalization-inert in this context.
        assert_eq!(
            crate::segment::normalization_variants("文件/项目"),
            vec!["文件/项目"]
        );
    }

    #[test]
    fn normalization_variants_cover_nfc_nfd_and_noncanonical() {
        let nfc = "B\u{00FC}ro";
        let nfd = "Bu\u{0308}ro";
        assert_eq!(
            crate::segment::normalization_variants(nfc),
            vec![nfc.to_string(), nfd.to_string()]
        );
        assert_eq!(
            crate::segment::normalization_variants(nfd),
            vec![nfd.to_string(), nfc.to_string()]
        );

        let noncanonical = "a\u{0302}\u{0323}";
        let canonical_nfc: String = noncanonical.nfc().collect();
        let canonical_nfd = "a\u{0323}\u{0302}";
        let variants = crate::segment::normalization_variants(noncanonical);
        assert!(variants.contains(&canonical_nfc));
        assert!(variants.contains(&canonical_nfd.to_string()));
    }

    #[test]
    fn search_with_options_merges_highlights_from_secondary_normalization_pass() {
        let temp_dir =
            TempDir::new("search_with_options_merges_highlights_from_secondary_normalization_pass")
                .unwrap();
        let root = temp_dir.path();
        let nfd_dir = "Bu\u{0308}ro";
        fs::create_dir_all(root.join(nfd_dir)).unwrap();
        fs::File::create(root.join(nfd_dir).join("angebot.pdf")).unwrap();

        let mut cache = SearchCache::walk_fs(root);
        let result = cache
            .search_with_options(
                "B\u{00FC}ro",
                SearchOptions {
                    case_insensitive: false,
                },
                CancellationToken::noop(),
            )
            .expect("search should succeed");

        let nodes = result
            .nodes
            .expect("noop cancellation token should not cancel");
        assert!(
            !nodes.is_empty(),
            "secondary normalization pass should match NFD path"
        );
        assert!(
            result.highlights.contains(&"büro".to_string()),
            "highlights should keep primary NFC form"
        );
        assert!(
            result.highlights.contains(&"bu\u{0308}ro".to_string()),
            "highlights should include secondary NFD form"
        );
    }

    #[test]
    fn test_query_files_cancelled_returns_none() {
        let temp_dir = TempDir::new("query_files_cancelled").unwrap();
        fs::File::create(temp_dir.path().join("item.txt")).unwrap();
        let mut cache = SearchCache::walk_fs(temp_dir.path());

        let token = CancellationToken::new_search();
        let _ = CancellationToken::new_search();

        let result = cache.query_files("item.txt", token);
        assert!(matches!(result, Ok(None)));
    }

    #[test]
    fn test_handle_fs_event_removal() {
        let temp_dir = TempDir::new("test_events").expect("Failed to create temp directory");
        let temp_path = temp_dir.path();
        fs::File::create(temp_path.join("new_file.txt")).expect("Failed to create file");

        let mut cache = SearchCache::walk_fs(temp_dir.path());

        assert_eq!(cache.file_nodes.len(), 2 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 2 + depth(temp_path));

        fs::remove_file(temp_path.join("new_file.txt")).expect("Failed to remove file");

        let mock_events = vec![FsEvent {
            path: temp_path.join("new_file.txt"),
            id: cache.last_event_id + 1,
            flag: EventFlag::ItemRemoved,
        }];

        cache.handle_fs_events(mock_events).unwrap();

        // Though the file in fsevents removed, we should still preserve it since it exists on disk.
        assert_eq!(cache.file_nodes.len(), 1 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 1 + depth(temp_path));
        assert_eq!(cache.search("new_file.txt").unwrap().len(), 0);
    }

    #[test]
    #[ignore]
    fn test_handle_fs_event_simulator() {
        let instant = std::time::Instant::now();
        let root = Path::new("/Library/Developer/CoreSimulator");
        let mut cache = SearchCache::walk_fs(root);
        let mut event_id = cache.last_event_id + 1;
        println!(
            "Cache size: {}, process time: {:?}",
            cache.file_nodes.len(),
            instant.elapsed()
        );
        // test speed of handling fs event
        loop {
            let instant = std::time::Instant::now();
            let mock_events = vec![FsEvent {
                path: PathBuf::from("/Library/Developer/CoreSimulator/Volumes/iOS_23A343"),
                id: event_id,
                flag: EventFlag::ItemCreated,
            }];

            cache.handle_fs_events(mock_events).unwrap();
            event_id += 1;
            println!(
                "Event id: {}, process time: {:?}",
                cache.last_event_id,
                instant.elapsed()
            );
        }
    }

    #[test]
    fn test_handle_fs_event_removal_fake() {
        let temp_dir = TempDir::new("test_events").expect("Failed to create temp directory");
        let temp_path = temp_dir.path();
        let mut cache = SearchCache::walk_fs(temp_dir.path());

        assert_eq!(cache.file_nodes.len(), 1 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 1 + depth(temp_path));

        fs::File::create(temp_path.join("new_file.txt")).expect("Failed to create file");

        let mock_events = vec![FsEvent {
            path: temp_path.join("new_file.txt"),
            id: cache.last_event_id + 1,
            flag: EventFlag::ItemRemoved,
        }];

        cache.handle_fs_events(mock_events).unwrap();

        // Though the file in fsevents removed, we should still preserve it since it exists on disk.
        assert_eq!(cache.file_nodes.len(), 2 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 2 + depth(temp_path));
        assert_eq!(cache.search("new_file.txt").unwrap().len(), 1);
    }

    #[test]
    fn test_handle_fs_event_add_and_removal() {
        let temp_dir = TempDir::new("test_events").expect("Failed to create temp directory");
        let temp_path = temp_dir.path();
        let mut cache = SearchCache::walk_fs(temp_dir.path());

        assert_eq!(cache.file_nodes.len(), 1 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 1 + depth(temp_path));

        fs::File::create(temp_path.join("new_file.txt")).expect("Failed to create file");

        let mock_events = vec![
            FsEvent {
                path: temp_path.join("new_file.txt"),
                id: cache.last_event_id + 1,
                flag: EventFlag::ItemCreated,
            },
            FsEvent {
                path: temp_path.join("new_file.txt"),
                id: cache.last_event_id + 1,
                flag: EventFlag::ItemRemoved,
            },
        ];

        cache.handle_fs_events(mock_events).unwrap();

        // Though the file in fsevents removed, we should still preserve it since it exists on disk.
        assert_eq!(cache.file_nodes.len(), 2 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 2 + depth(temp_path));
        assert_eq!(cache.search("new_file.txt").unwrap().len(), 1);
    }

    #[test]
    fn test_handle_fs_event_rescan0() {
        let temp_dir = TempDir::new("test_events").expect("Failed to create temp directory");
        let temp_path = temp_dir.path();
        fs::File::create(temp_path.join("new_file.txt")).expect("Failed to create file");
        fs::File::create(temp_path.join("new_file2.txt")).expect("Failed to create file");
        fs::File::create(temp_path.join("new_file3.txt")).expect("Failed to create file");
        fs::create_dir_all(temp_path.join("src/foo")).expect("Failed to create dir");
        fs::File::create(temp_path.join("src/foo/good.rs")).expect("Failed to create file");
        let mut cache = SearchCache::walk_fs(temp_dir.path());

        assert_eq!(cache.file_nodes.len(), 7 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 7 + depth(temp_path));

        let mock_events = vec![FsEvent {
            path: temp_path.to_path_buf(),
            id: cache.last_event_id + 1,
            flag: EventFlag::RootChanged,
        }];

        cache.handle_fs_events(mock_events).unwrap_err();

        assert_eq!(cache.file_nodes.len(), 7 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 7 + depth(temp_path));
        assert_eq!(cache.search("new_file").unwrap().len(), 3);
        assert_eq!(cache.search("good.rs").unwrap().len(), 1);
        assert_eq!(cache.search("foo").unwrap().len(), 1);
    }

    #[test]
    fn recovery_reconciles_mixed_batches_without_checkpointing_lost_changes() {
        for flag in [
            EventFlag::RootChanged,
            EventFlag::UserDropped,
            EventFlag::KernelDropped,
            EventFlag::EventIdsWrapped,
            EventFlag::ItemModified,
        ] {
            let temp_dir = TempDir::new("event_recovery").unwrap();
            let removed = temp_dir.path().join("removed.txt");
            fs::write(&removed, "old").unwrap();
            let mut cache = SearchCache::walk_fs(temp_dir.path());
            let checkpoint = cache.last_event_id();
            fs::remove_file(&removed).unwrap();
            fs::write(temp_dir.path().join("unreported.txt"), "new").unwrap();

            let result = cache.handle_fs_events(vec![
                FsEvent {
                    path: removed,
                    id: checkpoint + 1,
                    flag: EventFlag::ItemRemoved | EventFlag::ItemIsFile,
                },
                FsEvent {
                    path: temp_dir.path().to_path_buf(),
                    id: checkpoint + 2,
                    flag,
                },
            ]);
            // Events dropped on their way to the app are replayed from the history;
            // a rescan recovers them too.
            if flag == EventFlag::UserDropped {
                assert!(matches!(result, Err(HandleFSEError::Dropped)));
            } else {
                assert!(matches!(result, Err(HandleFSEError::Rescan)));
            }
            assert_eq!(cache.last_event_id(), checkpoint);

            let (mut root, mut ignores, mut includes) = Default::default();
            let walk = cache.walk_data(
                &mut root,
                &mut ignores,
                &mut includes,
                CancellationToken::noop(),
            );
            cache.rescan_with_walk_data(&walk).unwrap();
            assert!(cache.search("removed.txt").unwrap().is_empty());
            assert_eq!(cache.search("unreported.txt").unwrap().len(), 1);

            let db = temp_dir.path().join("recovered.db");
            cache.flush_snapshot_to_file(&db).unwrap();
            let mut restored = SearchCache::try_read_persistent_cache(
                temp_dir.path(),
                &db,
                &vec![],
                &vec![],
                &NEVER_STOPPED,
            )
            .unwrap();
            assert!(restored.search("removed.txt").unwrap().is_empty());
            assert_eq!(restored.search("unreported.txt").unwrap().len(), 1);
        }
    }

    #[test]
    fn events_dropped_on_their_way_are_replayed_and_lost_ones_rescan() {
        let temp_dir = TempDir::new("dropped_events").unwrap();
        let root = temp_dir.path().to_path_buf();
        let file = root.join("kept.txt");
        fs::write(&file, "old").unwrap();
        let mut cache = SearchCache::walk_fs(&root);
        let checkpoint = cache.last_event_id();
        let batch = |flag| {
            vec![
                FsEvent {
                    path: file.clone(),
                    id: checkpoint + 1,
                    flag: EventFlag::ItemModified | EventFlag::ItemIsFile,
                },
                FsEvent {
                    path: root.clone(),
                    id: checkpoint + 2,
                    flag,
                },
            ]
        };
        let drop = EventFlag::UserDropped | EventFlag::MustScanSubDirs;
        assert!(matches!(
            cache.plan_fs_events(batch(drop)),
            Err(HandleFSEError::Dropped)
        ));
        // Nothing in the batch is applied; the replay delivers it again.
        assert_eq!(cache.last_event_id(), checkpoint);
        assert_eq!(cache.rescan_count(), 0);
        for lost in [
            drop | EventFlag::KernelDropped,
            drop | EventFlag::RootChanged,
            drop | EventFlag::EventIdsWrapped,
            EventFlag::KernelDropped | EventFlag::MustScanSubDirs,
        ] {
            assert!(matches!(
                cache.plan_fs_events(batch(lost)),
                Err(HandleFSEError::Rescan)
            ));
        }
        // A drop together with a change that needs a rescan rescans.
        let mut mixed = batch(drop);
        mixed.push(FsEvent {
            path: root.clone(),
            id: checkpoint + 3,
            flag: EventFlag::ItemRemoved | EventFlag::ItemIsDir,
        });
        assert!(matches!(
            cache.plan_fs_events(mixed),
            Err(HandleFSEError::Rescan)
        ));
        assert_eq!(cache.last_event_id(), checkpoint);
    }

    #[test]
    fn test_handle_fs_event_rescan1() {
        let temp_dir = TempDir::new("test_events").expect("Failed to create temp directory");
        let temp_path = temp_dir.path();
        let mut cache = SearchCache::walk_fs(temp_dir.path());

        assert_eq!(cache.file_nodes.len(), 1 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 1 + depth(temp_path));

        fs::File::create(temp_path.join("new_file.txt")).expect("Failed to create file");
        fs::File::create(temp_path.join("new_file2.txt")).expect("Failed to create file");
        fs::File::create(temp_path.join("new_file3.txt")).expect("Failed to create file");
        fs::create_dir_all(temp_path.join("src/foo")).expect("Failed to create dir");
        fs::File::create(temp_path.join("src/foo/good.rs")).expect("Failed to create file");

        let mock_events = vec![FsEvent {
            path: temp_path.to_path_buf(),
            id: cache.last_event_id + 1,
            flag: EventFlag::RootChanged,
        }];

        cache.handle_fs_events(mock_events).unwrap_err();

        // Rescan is required
        assert_eq!(cache.file_nodes.len(), 1 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 1 + depth(temp_path));
    }

    #[test]
    fn test_handle_fs_event_rescan_by_modify() {
        let temp_dir = TempDir::new("test_events").expect("Failed to create temp directory");
        let temp_path = temp_dir.path();
        let mut cache = SearchCache::walk_fs(temp_dir.path());

        assert_eq!(cache.file_nodes.len(), 1 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 1 + depth(temp_path));

        fs::File::create(temp_path.join("new_file.txt")).expect("Failed to create file");
        fs::File::create(temp_path.join("new_file2.txt")).expect("Failed to create file");
        fs::File::create(temp_path.join("new_file3.txt")).expect("Failed to create file");
        fs::create_dir_all(temp_path.join("src/foo")).expect("Failed to create dir");
        fs::File::create(temp_path.join("src/foo/good.rs")).expect("Failed to create file");

        let mock_events = vec![FsEvent {
            path: temp_path.to_path_buf(),
            id: cache.last_event_id + 1,
            flag: EventFlag::ItemModified,
        }];

        cache.handle_fs_events(mock_events).unwrap_err();

        assert_eq!(cache.file_nodes.len(), 1 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 1 + depth(temp_path));
    }

    #[test]
    fn test_handle_fs_event_dir_removal0() {
        let temp_dir = TempDir::new("test_events").expect("Failed to create temp directory");
        let temp_path = temp_dir.path();
        fs::create_dir_all(temp_path.join("Cargo.toml")).expect("Failed to create file");
        fs::File::create(temp_path.join("new_file.txt")).expect("Failed to create file");
        fs::File::create(temp_path.join("new_file2.txt")).expect("Failed to create file");
        fs::File::create(temp_path.join("new_file3.txt")).expect("Failed to create file");
        fs::create_dir_all(temp_path.join("src/foo")).expect("Failed to create dir");
        fs::File::create(temp_path.join("src/foo/good.rs")).expect("Failed to create file");
        fs::File::create(temp_path.join("src/foo.rs")).expect("Failed to create file");
        fs::File::create(temp_path.join("src/lib.rs")).expect("Failed to create file");
        fs::File::create(temp_path.join("src/boo.rs")).expect("Failed to create file");
        let mut cache = SearchCache::walk_fs(temp_dir.path());

        assert_eq!(cache.file_nodes.len(), 11 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 11 + depth(temp_path));
        assert_eq!(cache.search("src").unwrap().len(), 1);
        assert_eq!(cache.search("new_file").unwrap().len(), 3);
        assert_eq!(cache.search("good.rs").unwrap().len(), 1);
        assert_eq!(cache.search("foo").unwrap().len(), 2);
        assert_eq!(cache.search("oo.rs/").unwrap().len(), 2);
        assert_eq!(matches_below(&mut cache, temp_path, "oo"), 4);

        fs::remove_dir_all(temp_path.join("src")).expect("Failed to remove dir");

        let mock_events = vec![FsEvent {
            path: temp_path.join("src"),
            id: cache.last_event_id + 1,
            flag: EventFlag::ItemRemoved | EventFlag::ItemIsDir,
        }];

        cache.handle_fs_events(mock_events).unwrap();

        assert_eq!(cache.file_nodes.len(), 5 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 5 + depth(temp_path));
        assert_eq!(cache.search("src").unwrap().len(), 0);
        assert_eq!(cache.search("new_file").unwrap().len(), 3);
        assert_eq!(cache.search("good.rs").unwrap().len(), 0);
        assert_eq!(cache.search("foo").unwrap().len(), 0);
        assert_eq!(cache.search("/foo").unwrap().len(), 0);
    }

    #[test]
    fn test_handle_fs_event_dir_removal_triggered_by_subdir_event() {
        let temp_dir = TempDir::new("test_events").expect("Failed to create temp directory");
        let temp_path = temp_dir.path();
        fs::create_dir_all(temp_path.join("Cargo.toml")).expect("Failed to create file");
        fs::File::create(temp_path.join("new_file.txt")).expect("Failed to create file");
        fs::File::create(temp_path.join("new_file2.txt")).expect("Failed to create file");
        fs::File::create(temp_path.join("new_file3.txt")).expect("Failed to create file");
        fs::create_dir_all(temp_path.join("src/foo")).expect("Failed to create dir");
        fs::File::create(temp_path.join("src/foo/good.rs")).expect("Failed to create file");
        fs::File::create(temp_path.join("src/foo.rs")).expect("Failed to create file");
        fs::File::create(temp_path.join("src/lib.rs")).expect("Failed to create file");
        fs::File::create(temp_path.join("src/boo.rs")).expect("Failed to create file");
        let mut cache = SearchCache::walk_fs(temp_dir.path());

        assert_eq!(cache.file_nodes.len(), 11 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 11 + depth(temp_path));
        assert_eq!(cache.search("src").unwrap().len(), 1);
        assert_eq!(cache.search("new_file").unwrap().len(), 3);
        assert_eq!(cache.search("good.rs").unwrap().len(), 1);
        assert_eq!(cache.search("foo").unwrap().len(), 2);
        assert_eq!(cache.search("oo.rs/").unwrap().len(), 2);
        assert_eq!(matches_below(&mut cache, temp_path, "oo"), 4);

        fs::remove_dir_all(temp_path.join("src")).expect("Failed to remove dir");

        let mock_events = vec![FsEvent {
            path: temp_path.join("src/foo"),
            id: cache.last_event_id + 1,
            flag: EventFlag::ItemRemoved | EventFlag::ItemIsDir,
        }];

        cache.handle_fs_events(mock_events).unwrap();

        assert_eq!(cache.file_nodes.len(), 9 + depth(temp_path));
        assert_eq!(cache.name_index.len(), 9 + depth(temp_path));
        assert_eq!(cache.search("src").unwrap().len(), 1);
        assert_eq!(cache.search("new_file").unwrap().len(), 3);
        assert_eq!(cache.search("good.rs").unwrap().len(), 0);
        assert_eq!(cache.search("foo").unwrap().len(), 1);
        assert_eq!(cache.search("/foo").unwrap().len(), 1);
        assert_eq!(cache.search("oo.rs/").unwrap().len(), 2);
        assert_eq!(matches_below(&mut cache, temp_path, "oo"), 2);
    }

    #[test]
    fn attribute_changes_of_the_root_update_it_in_place() {
        let temp_dir = TempDir::new("root_attributes").expect("Failed to create temp directory");
        let root = temp_dir.path();
        fs::write(root.join("kept.txt"), "kept").unwrap();
        let mut cache = SearchCache::walk_fs(root);
        let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::open(root)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let id = cache.last_event_id + 1;
        let event = |flag| {
            vec![FsEvent {
                path: root.to_path_buf(),
                id,
                flag,
            }]
        };
        for flag in [
            EventFlag::ItemInodeMetaMod,
            EventFlag::ItemXattrMod,
            EventFlag::ItemFinderInfoMod,
        ] {
            let handled = cache.handle_fs_events(event(flag | EventFlag::ItemIsDir));
            assert!(matches!(handled, Ok(false)), "{flag:?}");
        }
        let root_node = &cache.file_nodes[cache.node_index_for_path(root).unwrap()];
        let mtime = root_node.metadata.as_ref().and_then(|m| m.mtime());
        assert_eq!(mtime.map(|t| t.get()), Some(1_000_000_000));
        assert!(cache.take_metadata_changed());
        assert_eq!(matches_below(&mut cache, root, "kept"), 1);
        // Anything else on the root, or an attribute event it cannot take, rescans.
        for flag in [
            EventFlag::ItemChangeOwner | EventFlag::ItemIsDir,
            EventFlag::ItemRemoved | EventFlag::ItemIsDir,
            EventFlag::ItemRenamed | EventFlag::ItemIsDir,
            EventFlag::MustScanSubDirs | EventFlag::ItemIsDir,
            EventFlag::ItemXattrMod | EventFlag::ItemIsFile,
        ] {
            let handled = cache.handle_fs_events(event(flag));
            assert!(matches!(handled, Err(HandleFSEError::Rescan)), "{flag:?}");
        }
    }

    #[test]
    fn paths_in_folders_that_cannot_be_entered_are_not_indexed() {
        use std::os::unix::fs::PermissionsExt;
        let temp_dir = TempDir::new("unreadable").expect("Failed to create temp directory");
        let root = temp_dir.path();
        let locked = root.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("secret.txt"), "s").unwrap();
        let mut cache = SearchCache::walk_fs(root);
        assert_eq!(matches_below(&mut cache, root, "secret"), 1);
        fs::write(locked.join("new.txt"), "n").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let id = cache.last_event_id + 1;
        let events = [
            ("new.txt", EventFlag::ItemCreated | EventFlag::ItemIsFile),
            (
                "sub/deep.txt",
                EventFlag::ItemCreated | EventFlag::ItemIsFile,
            ),
            ("secret.txt", EventFlag::ItemRemoved | EventFlag::ItemIsFile),
        ];
        let events = events
            .into_iter()
            .map(|(name, flag)| FsEvent {
                path: locked.join(name),
                id,
                flag,
            })
            .collect();
        let handled = cache.handle_fs_events(events);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(handled, Ok(true)));
        for name in ["new", "sub", "deep", "secret"] {
            assert_eq!(matches_below(&mut cache, root, name), 0, "{name}");
        }
        assert_eq!(matches_below(&mut cache, root, "locked"), 1);
    }

    #[test]
    fn test_walk_fs_new_metadata_is_always_none() {
        let temp_dir =
            TempDir::new("test_walk_fs_new_meta").expect("Failed to create temp directory");
        let root_path = temp_dir.path();

        fs::File::create(root_path.join("file1.txt")).expect("Failed to create file1.txt");
        fs::create_dir(root_path.join("subdir1")).expect("Failed to create subdir1");
        fs::File::create(root_path.join("subdir1/file2.txt")).expect("Failed to create file1.txt");

        let mut cache = SearchCache::walk_fs(root_path);

        // Directory nodes should always carry metadata.
        assert!(cache.file_nodes[cache.file_nodes.root()].metadata.is_some());

        // Check metadata for a file node
        let file_nodes = cache
            .search("file1.txt")
            .expect("Search for file1.txt failed");
        assert_eq!(file_nodes.len(), 1, "Expected 1 node for file1.txt");
        let file_node_idx = file_nodes.into_iter().next().unwrap();
        // File nodes should always have `metadata` set to `None`.
        assert!(
            cache.file_nodes[file_node_idx].metadata.is_none(),
            "Metadata for file node created by walk_fs_new should be None"
        );

        // Check metadata for a file node
        let file_nodes = cache
            .search("file2.txt")
            .expect("Search for file1.txt failed");
        assert_eq!(file_nodes.len(), 1);
        let file_node_idx = file_nodes.into_iter().next().unwrap();
        // File nodes should always have `metadata` set to `None`.
        assert!(
            cache.file_nodes[file_node_idx].metadata.is_none(),
            "Metadata for file node created by walk_fs_new should be None"
        );

        // Check metadata for a subdirectory node
        let dir_nodes = cache.search("subdir1").expect("Search for subdir1 failed");
        assert_eq!(dir_nodes.len(), 1, "Expected 1 node for subdir1");
        let dir_node_idx = dir_nodes.into_iter().next().unwrap();
        // Directory nodes should always carry metadata.
        assert!(
            cache.file_nodes[dir_node_idx].metadata.is_some(),
            "Metadata for directory node created by walk_fs_new should be Some"
        );
    }

    #[test]
    fn test_handle_fs_events_metadata() {
        let temp_dir = TempDir::new("test_event_meta").expect("Failed to create temp directory");
        let root_path = temp_dir.path();

        fs::File::create(root_path.join("file1.txt")).expect("Failed to create file1.txt");
        fs::create_dir(root_path.join("subdir1")).expect("Failed to create subdir1");
        fs::File::create(root_path.join("subdir1/file2.txt")).expect("Failed to create file1.txt");

        let mut cache = SearchCache::walk_fs(root_path);
        let mut last_event_id = cache.last_event_id();

        let new_file_path = root_path.join("event_file.txt");
        fs::write(&new_file_path, b"heck").expect("Failed to create event_file.txt");

        let new_file_meta_on_disk = fs::symlink_metadata(&new_file_path).unwrap();
        last_event_id += 1;

        let file_event = FsEvent {
            path: new_file_path.clone(),
            id: last_event_id,
            flag: EventFlag::ItemCreated,
        };
        cache.handle_fs_events(vec![file_event]).unwrap();

        let file_nodes = cache
            .search("event_file.txt")
            .expect("Search for event_file.txt failed");
        assert_eq!(
            file_nodes.len(),
            1,
            "Expected 1 node for event_file.txt after event"
        );
        let file_node_idx = file_nodes.into_iter().next().unwrap();
        let file_slab_meta = cache.file_nodes[file_node_idx]
            .metadata
            .as_ref()
            .expect("Metadata for event_file.txt should be populated by event handler");
        assert_eq!(
            file_slab_meta.size(),
            new_file_meta_on_disk.len() as i64,
            "Size mismatch for event_file.txt"
        );
        assert_eq!(file_slab_meta.size(), 4, "Size mismatch for event_file.txt");
        assert!(
            file_slab_meta.mtime().is_some(),
            "mtime should be populated for event_file.txt"
        );

        // Part 2: Event for a newly created directory (should populate metadata for itself and its children)
        let new_subdir_path = root_path.join("event_subdir");
        fs::create_dir(&new_subdir_path).expect("Failed to create event_subdir");

        let file_in_subdir_path = new_subdir_path.join("file_in_event_subdir.txt");
        fs::File::create(&file_in_subdir_path).expect("Failed to create file_in_event_subdir.txt");
        let file_in_subdir_meta_on_disk = fs::symlink_metadata(&file_in_subdir_path).unwrap();
        last_event_id += 1;

        let dir_event = FsEvent {
            path: new_subdir_path.clone(), // Event is for the directory
            id: last_event_id,
            flag: EventFlag::ItemCreated | EventFlag::ItemIsDir,
        };
        cache.handle_fs_events(vec![dir_event]).unwrap();

        // Check metadata for the directory itself
        let dir_nodes = cache
            .search("/event_subdir/")
            .expect("Search for event_subdir failed");
        assert_eq!(
            dir_nodes.len(),
            1,
            "Expected 1 node for event_subdir after event"
        );
        let dir_node_idx = dir_nodes.into_iter().next().unwrap();
        let dir_slab_meta = cache.file_nodes[dir_node_idx]
            .metadata
            .as_ref()
            .expect("Metadata for event_subdir should be populated by event handler");
        assert!(
            dir_slab_meta.mtime().is_some(),
            "mtime should be populated for event_subdir"
        );

        // Check metadata for the file inside the directory
        let file_in_subdir_nodes = cache
            .search("file_in_event_subdir.txt")
            .expect("Search for file_in_event_subdir.txt failed");
        assert_eq!(
            file_in_subdir_nodes.len(),
            1,
            "Expected 1 node for file_in_event_subdir.txt after event"
        );
        let file_in_subdir_node_idx = file_in_subdir_nodes.into_iter().next().unwrap();
        let file_in_subdir_slab_meta = cache.file_nodes[file_in_subdir_node_idx]
            .metadata
            .as_ref()
            .expect("Metadata for file_in_event_subdir.txt should be populated");
        assert_eq!(
            file_in_subdir_slab_meta.size(),
            file_in_subdir_meta_on_disk.len() as i64,
            "Size mismatch for file_in_event_subdir.txt"
        );
        assert!(
            file_in_subdir_slab_meta.mtime().is_some(),
            "mtime should be populated for file_in_event_subdir.txt"
        );
    }

    #[test]
    fn test_query_files_basic_and_no_results() {
        let temp_dir = TempDir::new("test_query_files_basic").unwrap();
        let root_path = temp_dir.path();

        fs::File::create(root_path.join("file_a.txt")).unwrap();
        fs::create_dir(root_path.join("dir_b")).unwrap();
        fs::File::create(root_path.join("dir_b/file_c.md")).unwrap();

        let mut cache = SearchCache::walk_fs(root_path);

        // 1. Query for a specific file
        let results1 = query(&mut cache, "file_a.txt");
        assert_eq!(results1.len(), 1);
        assert!(
            results1[0].path.ends_with("file_a.txt"),
            "Path was: {:?}",
            results1[0].path
        );
        assert!(
            results1[0].metadata.is_none(),
            "File metadata should be None after walk_fs_new"
        );

        // 2. Query for a file in a subdirectory
        let results2 = query(&mut cache, "file_c.md");
        assert_eq!(results2.len(), 1);
        assert!(
            results2[0].path.ends_with("dir_b/file_c.md"),
            "Path was: {:?}",
            results2[0].path
        );
        assert!(results2[0].metadata.is_none());

        // 3. Query for a directory
        let results3 = query(&mut cache, "dir_b");
        assert_eq!(results3.len(), 1);
        assert!(
            results3[0].path.ends_with("dir_b"),
            "Path was: {:?}",
            results3[0].path
        );
        assert!(
            results3[0].metadata.is_some(),
            "Directory metadata should be Some after walk_fs_new"
        );

        // 4. Query with no results
        let results4 = query(&mut cache, "non_existent.zip");
        assert_eq!(results4.len(), 0);
    }

    #[test]
    fn test_query_files_multiple_matches_and_segments() {
        let temp_dir = TempDir::new("test_query_files_multi").unwrap();
        let root_path = temp_dir.path();

        fs::File::create(root_path.join("file_a.txt")).unwrap();
        fs::File::create(root_path.join("another_file_a.log")).unwrap();
        fs::create_dir(root_path.join("dir_b")).unwrap();
        fs::File::create(root_path.join("dir_b/file_c.md")).unwrap();

        let mut cache = SearchCache::walk_fs(root_path);

        // 5. Query matching multiple files (substring)
        let results5 = query(&mut cache, "file_a");
        assert_eq!(
            results5.len(),
            2,
            "Expected to find 'file_a.txt' and 'another_file_a.log'"
        );
        let paths5: Vec<_> = results5.iter().map(|r| r.path.clone()).collect();
        assert!(paths5.iter().any(|p| p.ends_with("file_a.txt")));
        assert!(paths5.iter().any(|p| p.ends_with("another_file_a.log")));

        // 6. Query with multiple segments (path-like search)
        // "dir_b/file_c" should find "dir_b/file_c.md"
        let results6 = query(&mut cache, "dir_b/file_c");
        assert_eq!(results6.len(), 1);
        assert!(
            results6[0].path.ends_with("dir_b/file_c.md"),
            "Path was: {:?}",
            results6[0].path
        );
    }

    #[test]
    fn test_query_files_root_directory() {
        let temp_dir = TempDir::new("test_query_files_root").unwrap();
        let root_path = temp_dir.path();
        fs::File::create(root_path.join("some_file.txt")).unwrap(); // Add a file to make cache non-trivial

        let mut cache = SearchCache::walk_fs(root_path);
        let root_dir_name = root_path.file_name().unwrap().to_str().unwrap();

        let results = query(&mut cache, root_dir_name);
        assert_eq!(results.len(), 1, "Should find the root directory itself");
        let expected_path = root_path;
        assert_eq!(
            results[0].path, expected_path,
            "Path for root query mismatch. Expected: {:?}, Got: {:?}",
            expected_path, results[0].path
        );
        assert!(
            results[0].metadata.is_some(),
            "Root directory metadata should be Some"
        );
    }

    #[test]
    fn test_query_files_empty_query_string() {
        let temp_dir = TempDir::new("test_query_files_empty_q").unwrap();
        let mut cache = SearchCache::walk_fs(temp_dir.path());
        // Empty queries match everything.
        let result = cache.query_files("", CancellationToken::noop());
        assert!(result.is_ok(), "empty query should succeed");
    }

    #[test]
    fn test_query_files_deep_path_construction_and_multi_segment() {
        let temp_dir = TempDir::new("test_query_deep_path").unwrap();
        let root = temp_dir.path();
        let sub1 = root.join("alpha_dir");
        let sub2 = sub1.join("beta_subdir");
        let file_in_sub2 = sub2.join("gamma_file.txt");

        fs::create_dir_all(&sub2).unwrap();
        fs::File::create(&file_in_sub2).unwrap();

        let mut cache = SearchCache::walk_fs(root);

        // Query for the deep file directly
        let results_deep_file = query(&mut cache, "gamma_file.txt");
        assert_eq!(results_deep_file.len(), 1);
        let expected_suffix_deep = "alpha_dir/beta_subdir/gamma_file.txt".to_string();
        assert!(
            results_deep_file[0].path.ends_with(&expected_suffix_deep),
            "Path was: {:?}",
            results_deep_file[0].path
        );

        // Query for intermediate directory
        let results_sub1 = query(&mut cache, "alpha_dir");
        assert_eq!(results_sub1.len(), 1);
        assert!(
            results_sub1[0].path.ends_with("alpha_dir"),
            "Path was: {:?}",
            results_sub1[0].path
        );

        // Query for nested intermediate directory
        let results_sub2 = query(&mut cache, "beta_subdir");
        assert_eq!(results_sub2.len(), 1);
        assert!(
            results_sub2[0].path.ends_with("alpha_dir/beta_subdir"),
            "Path was: {:?}",
            results_sub2[0].path
        );

        // Test multi-segment query for the deep file
        let results_multi_segment = query(&mut cache, "alpha_dir/beta_subdir/gamma_file");
        assert_eq!(results_multi_segment.len(), 1);
        assert!(
            results_multi_segment[0]
                .path
                .ends_with(&expected_suffix_deep),
            "Path was: {:?}",
            results_multi_segment[0].path
        );

        // Test multi-segment query for an intermediate directory
        let results_multi_segment_dir = query(&mut cache, "alpha_dir/beta_subdir");
        assert_eq!(results_multi_segment_dir.len(), 1);
        assert!(
            results_multi_segment_dir[0]
                .path
                .ends_with("alpha_dir/beta_subdir"),
            "Path was: {:?}",
            results_multi_segment_dir[0].path
        );
    }

    #[test]
    fn test_multi_segment_suffix_wildcard_matches_suffix_segments() {
        let temp_dir = TempDir::new("test_query_multi_segment_suffix_wildcard").unwrap();
        let root = temp_dir.path();
        let files = [
            "alpha_direct/mid_shared/goal.txt",
            "src_alpha_dir/mid_shared/goal.txt",
            "beta_segment/mid_shared/goal.txt",
        ];
        for relative in files {
            let full = root.join(relative);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::File::create(&full).unwrap();
        }

        let mut cache = SearchCache::walk_fs(root);
        let results = query(&mut cache, "alpha*/mid_shared/goal.txt");
        let mut matched: Vec<_> = results
            .into_iter()
            .map(|node| {
                node.path
                    .strip_prefix(root)
                    .expect("path inside temp dir")
                    .to_path_buf()
            })
            .collect();
        matched.sort();

        assert_eq!(matched.len(), 1, "expected one suffix matches");
        let expected_alpha_direct = std::path::Path::new("alpha_direct")
            .join("mid_shared")
            .join("goal.txt");
        assert!(matched.iter().any(|path| path == &expected_alpha_direct));
    }

    #[test]
    fn test_multi_segment_exact_wildcard_matches_middle_segment() {
        let temp_dir = TempDir::new("test_query_multi_segment_exact_wildcard").unwrap();
        let root = temp_dir.path();
        let files = [
            "work-anchor/mid_release/goal.txt",
            "work-anchor/mid_research/goal.txt",
            "work-anchor/mid_exact/goal.txt",
        ];
        for relative in files {
            let full = root.join(relative);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::File::create(&full).unwrap();
        }

        let mut cache = SearchCache::walk_fs(root);
        let results = query(&mut cache, "anchor/mid_re*/goal.txt");
        let mut matched: Vec<_> = results
            .into_iter()
            .map(|node| {
                node.path
                    .strip_prefix(root)
                    .expect("path inside temp dir")
                    .to_path_buf()
            })
            .collect();
        matched.sort();

        assert_eq!(matched.len(), 2, "expected two middle exact matches");
        let expected_release = std::path::Path::new("work-anchor")
            .join("mid_release")
            .join("goal.txt");
        let expected_research = std::path::Path::new("work-anchor")
            .join("mid_research")
            .join("goal.txt");
        assert!(matched.iter().any(|path| path == &expected_release));
        assert!(matched.iter().any(|path| path == &expected_research));
    }

    #[test]
    fn test_multi_segment_prefix_wildcard_matches_last_segment() {
        let temp_dir = TempDir::new("test_query_multi_segment_prefix_wildcard").unwrap();
        let root = temp_dir.path();
        let files = [
            "work-anchor/mid_release/prefix-target-alpha.txt",
            "work-anchor/mid_release/prefix-target-beta.txt",
            "work-anchor/mid_release/prefix-tool.txt",
        ];
        for relative in files {
            let full = root.join(relative);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::File::create(&full).unwrap();
        }

        let mut cache = SearchCache::walk_fs(root);
        let results = query(&mut cache, "anchor/mid_release/prefix-target*");
        let mut matched: Vec<_> = results
            .into_iter()
            .map(|node| {
                node.path
                    .strip_prefix(root)
                    .expect("path inside temp dir")
                    .to_path_buf()
            })
            .collect();
        matched.sort();

        assert_eq!(matched.len(), 2, "expected two prefix matches");
        let expected_alpha = std::path::Path::new("work-anchor")
            .join("mid_release")
            .join("prefix-target-alpha.txt");
        let expected_beta = std::path::Path::new("work-anchor")
            .join("mid_release")
            .join("prefix-target-beta.txt");
        assert!(matched.iter().any(|path| path == &expected_alpha));
        assert!(matched.iter().any(|path| path == &expected_beta));
    }

    #[test]
    fn test_boolean_queries() {
        let temp_dir = TempDir::new("test_boolean_queries").unwrap();
        let root = temp_dir.path();
        fs::File::create(root.join("foo.txt")).unwrap();
        fs::File::create(root.join("bar.txt")).unwrap();
        fs::File::create(root.join("foobar.txt")).unwrap();

        let mut cache = SearchCache::walk_fs(root);

        let results_and = query(&mut cache, "foo bar");
        assert_eq!(results_and.len(), 1);
        assert!(
            results_and[0].path.ends_with("foobar.txt"),
            "AND query should keep files matching both terms"
        );

        let mut names_or: Vec<_> = query(&mut cache, "foo|bar")
            .into_iter()
            .filter_map(|node| {
                node.path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .collect();
        names_or.sort();
        assert!(
            names_or.contains(&"foo.txt".to_string())
                && names_or.contains(&"bar.txt".to_string())
                && names_or.contains(&"foobar.txt".to_string()),
            "OR query should include any matching term. Found: {names_or:?}"
        );

        let excluded = query(&mut cache, "!foo");
        assert!(
            excluded.iter().all(|node| !node.path.ends_with("foo.txt")),
            "NOT query should exclude foo.txt"
        );
        assert!(
            excluded.iter().any(|node| node.path.ends_with("bar.txt")),
            "NOT query should keep unrelated files"
        );
    }

    #[test]
    fn test_type_filters() {
        let temp_dir = TempDir::new("test_type_filters").unwrap();
        let root = temp_dir.path();
        fs::create_dir(root.join("alpha_dir")).unwrap();
        fs::File::create(root.join("alpha_dir/file_a.txt")).unwrap();
        fs::File::create(root.join("beta.txt")).unwrap();

        let mut cache = SearchCache::walk_fs(root);

        let files = query(&mut cache, "file:beta");
        assert_eq!(files.len(), 1);
        assert!(files[0].path.ends_with("beta.txt"));

        let folders = query(&mut cache, "folder:alpha");
        assert_eq!(folders.len(), 1);
        assert!(folders[0].path.ends_with("alpha_dir"));
    }

    #[test]
    fn test_extension_and_path_filters() {
        let temp_dir = TempDir::new("test_extension_filters").unwrap();
        let root = temp_dir.path();
        let nested = root.join("nested");
        fs::create_dir(&nested).unwrap();
        fs::File::create(root.join("top.txt")).unwrap();
        fs::File::create(root.join("top.md")).unwrap();
        fs::File::create(nested.join("child.txt")).unwrap();

        let mut cache = SearchCache::walk_fs(root);

        let txt_results = query(&mut cache, "ext:txt");
        let mut txt_paths: Vec<_> = txt_results
            .into_iter()
            .filter_map(|node| {
                node.path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .collect();
        txt_paths.sort();
        assert_eq!(
            txt_paths,
            vec!["child.txt".to_string(), "top.txt".to_string()]
        );

        let parent_query = format!(r#"parent:"{}""#, root.to_string_lossy());
        let direct_children = query(&mut cache, &parent_query);
        let mut child_names: Vec<_> = direct_children
            .into_iter()
            .filter_map(|node| {
                node.path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .collect();
        child_names.sort();
        assert!(
            child_names.contains(&"top.txt".to_string())
                && child_names.contains(&"top.md".to_string()),
            "parent: filter should return direct children"
        );

        let infolder_query = format!(r#"infolder:"{}""#, nested.to_string_lossy());
        let infolder_results = query(&mut cache, &infolder_query);
        assert_eq!(infolder_results.len(), 1);
        assert!(infolder_results[0].path.ends_with("nested/child.txt"));
    }

    #[test]
    fn test_query_files_metadata_consistency_after_walk_and_event() {
        let temp_dir = TempDir::new("test_query_meta_consistency").unwrap();
        let root_path = temp_dir.path();

        let file_path_walk = root_path.join("walk_file.txt");
        let dir_path_walk = root_path.join("walk_dir");
        fs::File::create(&file_path_walk).unwrap();
        fs::create_dir(&dir_path_walk).unwrap();

        let mut cache = SearchCache::walk_fs(root_path);

        // Check metadata from initial walk_fs_new
        let results_file_walk = query(&mut cache, "walk_file.txt");
        assert_eq!(results_file_walk.len(), 1);
        assert!(
            results_file_walk[0].metadata.is_none(),
            "File metadata from walk_fs_new should be None"
        );

        let results_dir_walk = query(&mut cache, "walk_dir");
        assert_eq!(results_dir_walk.len(), 1);
        assert!(
            results_dir_walk[0].metadata.is_some(),
            "Directory metadata from walk_fs_new should be Some"
        );

        // Simulate an event for a new file
        let event_file_path = root_path.join("event_added_file.txt");
        fs::write(&event_file_path, "content123").unwrap(); // content of size 10
        let last_event_id = cache.last_event_id();
        let event = FsEvent {
            path: event_file_path.clone(),
            id: last_event_id + 1,
            flag: EventFlag::ItemCreated,
        };
        cache.handle_fs_events(vec![event]).unwrap();

        let results_event_file = query(&mut cache, "event_added_file.txt");
        assert_eq!(results_event_file.len(), 1);
        let event_file_meta = results_event_file[0]
            .metadata
            .as_ref()
            .expect("File metadata should be Some after event processing");
        assert_eq!(event_file_meta.size(), 10);

        // Simulate an event for a new directory with a file in it
        let event_dir_path = root_path.join("event_added_dir");
        fs::create_dir(&event_dir_path).unwrap();
        let file_in_event_dir_path = event_dir_path.join("inner_event.dat");
        fs::write(&file_in_event_dir_path, "data").unwrap(); // content of size 4

        let last_event_id_2 = cache.last_event_id();
        let event_dir = FsEvent {
            path: event_dir_path.clone(), // Event is for the directory
            id: last_event_id_2 + 1,
            flag: EventFlag::ItemCreated | EventFlag::ItemIsDir, // scan_path_recursive will scan children
        };
        cache.handle_fs_events(vec![event_dir]).unwrap();

        let results_event_dir = query(&mut cache, "event_added_dir");
        assert_eq!(results_event_dir.len(), 1);
        assert!(
            results_event_dir[0].metadata.is_some(),
            "Dir metadata should be Some after event processing for dir"
        );

        let results_file_in_event_dir = query(&mut cache, "inner_event.dat");
        assert_eq!(results_file_in_event_dir.len(), 1);
        let inner_file_meta = results_file_in_event_dir[0]
            .metadata
            .as_ref()
            .expect("File in event-added dir metadata should be Some");
        assert_eq!(inner_file_meta.size(), 4);
    }

    // --- scan_paths focused tests ---
    #[test]
    fn test_scan_paths_empty() {
        assert!(scan_paths(vec![]).is_empty());
    }

    #[test]
    fn test_scan_paths_only_rescan_events_kept_when_called_directly() {
        let root = PathBuf::from("/tmp/root");
        let events = vec![FsEvent {
            path: root.clone(),
            id: 1,
            flag: EventFlag::RootChanged,
        }];
        assert!(scan_paths(events).is_empty());
    }

    #[test]
    fn test_scan_paths_history_done_filtered() {
        let p = PathBuf::from("/tmp/a");
        let events = vec![FsEvent {
            path: p,
            id: 1,
            flag: EventFlag::HistoryDone,
        }];
        // HistoryDone => ScanType::Nop
        assert!(scan_paths(events).is_empty());
    }

    #[test]
    fn test_scan_paths_dedup_same_path() {
        let p = PathBuf::from("/tmp/a/b");
        let events = vec![
            FsEvent {
                path: p.clone(),
                id: 1,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsDir,
            },
            FsEvent {
                path: p.clone(),
                id: 2,
                flag: EventFlag::ItemModified | EventFlag::ItemIsFile,
            }, // Assume the flag is incorrect; treat it as SingleNode anyway.
            FsEvent {
                path: p,
                id: 3,
                flag: EventFlag::ItemRemoved | EventFlag::ItemIsFile,
            },
        ];
        let out = scan_paths(events);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], PathBuf::from("/tmp/a/b"));
    }

    #[test]
    fn test_scan_paths_child_then_parent_collapses() {
        let events = vec![
            FsEvent {
                path: PathBuf::from("/t/a/b/c"),
                id: 1,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsFile,
            },
            FsEvent {
                path: PathBuf::from("/t/a/b"),
                id: 2,
                flag: EventFlag::ItemModified | EventFlag::ItemIsDir,
            },
            FsEvent {
                path: PathBuf::from("/t/a"),
                id: 3,
                flag: EventFlag::ItemModified | EventFlag::ItemIsDir,
            },
        ];
        let out = scan_paths(events);
        // Expect the ancestor /t/a to absorb the whole subtree.
        assert_eq!(out, vec![PathBuf::from("/t/a")]);
    }

    #[test]
    fn test_scan_paths_parent_then_child_skip_child() {
        let events = vec![
            FsEvent {
                path: PathBuf::from("/t/a"),
                id: 1,
                flag: EventFlag::ItemModified | EventFlag::ItemIsDir,
            },
            FsEvent {
                path: PathBuf::from("/t/a/b"),
                id: 2,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsFile,
            },
            FsEvent {
                path: PathBuf::from("/t/a/b/c"),
                id: 3,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsFile,
            },
        ];
        let out = scan_paths(events);
        assert_eq!(out, vec![PathBuf::from("/t/a")]);
    }

    #[test]
    fn test_scan_paths_siblings_all_retained() {
        let events = vec![
            FsEvent {
                path: PathBuf::from("/t/a/x"),
                id: 1,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsFile,
            },
            FsEvent {
                path: PathBuf::from("/t/a/y"),
                id: 2,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsFile,
            },
            FsEvent {
                path: PathBuf::from("/t/a/z"),
                id: 3,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsFile,
            },
        ];
        let mut out = scan_paths(events);
        out.sort();
        assert_eq!(
            out,
            vec!["/t/a/x", "/t/a/y", "/t/a/z"]
                .into_iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_scan_paths_prefix_but_not_parent() {
        // /foo/bar and /foo/barista share a prefix but are not parent/child; both should stay.
        let events = vec![
            FsEvent {
                path: PathBuf::from("/foo/bar"),
                id: 1,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsDir,
            },
            FsEvent {
                path: PathBuf::from("/foo/barista"),
                id: 2,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsDir,
            },
        ];
        let mut out = scan_paths(events);
        out.sort();
        assert_eq!(
            out,
            vec![PathBuf::from("/foo/bar"), PathBuf::from("/foo/barista")]
        );
    }

    #[test]
    fn test_scan_paths_mix_folder_and_single_node() {
        // Directory creation plus file modification: the directory should absorb its child.
        let events = vec![
            FsEvent {
                path: PathBuf::from("/mix/dir/sub/file.txt"),
                id: 1,
                flag: EventFlag::ItemModified | EventFlag::ItemIsFile,
            },
            FsEvent {
                path: PathBuf::from("/mix/dir/sub"),
                id: 2,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsDir,
            },
        ];
        let out = scan_paths(events);
        assert_eq!(out, vec![PathBuf::from("/mix/dir/sub")]);
    }

    #[test]
    fn test_scan_paths_depth_then_lexicographic_ordering() {
        let events = vec![
            FsEvent {
                path: PathBuf::from("/z/child"),
                id: 1,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsFile,
            },
            FsEvent {
                path: PathBuf::from("/a"),
                id: 2,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsDir,
            },
            FsEvent {
                path: PathBuf::from("/m"),
                id: 3,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsDir,
            },
            FsEvent {
                path: PathBuf::from("/a/child"),
                id: 4,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsFile,
            },
        ];
        let out = scan_paths(events);
        assert_eq!(
            out,
            vec![
                PathBuf::from("/a"),
                PathBuf::from("/m"),
                PathBuf::from("/z/child")
            ]
        );
    }

    #[test]
    fn test_scan_paths_handles_root_ancestor() {
        let events = vec![
            FsEvent {
                path: PathBuf::from("/foo/bar"),
                id: 1,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsFile,
            },
            FsEvent {
                path: PathBuf::from("/"),
                id: 2,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsDir,
            },
        ];
        let out = scan_paths(events);
        assert_eq!(out, vec![PathBuf::from("/")]);
    }

    #[test]
    fn test_scan_paths_large_chain_collapse() {
        // Build a long chain where the ancestor arrives at the end.
        let mut events = Vec::new();
        let depth = ["a", "b", "c", "d", "e", "f"];
        for i in 0..depth.len() {
            let path = format!("/long/{}", depth[..=i].join("/"));
            events.push(FsEvent {
                path: PathBuf::from(path),
                id: i as u64,
                flag: EventFlag::ItemCreated | EventFlag::ItemIsDir,
            });
        }
        // Add the real ancestor /long.
        events.push(FsEvent {
            path: PathBuf::from("/long"),
            id: 99,
            flag: EventFlag::ItemModified | EventFlag::ItemIsDir,
        });
        let out = scan_paths(events);
        assert_eq!(out, vec![PathBuf::from("/long")]);
    }

    fn event(cache: &mut SearchCache, path: PathBuf, flag: EventFlag) -> FsEvent {
        let id = cache.last_event_id() + 1;
        FsEvent { path, id, flag }
    }

    #[test]
    fn in_place_events_are_attribute_only() {
        use EventFlag as F;
        assert_eq!(
            in_place_kind(F::ItemModified | F::ItemIsFile),
            Some(NodeFileType::File)
        );
        assert_eq!(
            in_place_kind(F::ItemXattrMod | F::ItemIsDir),
            Some(NodeFileType::Dir)
        );
        assert_eq!(
            in_place_kind(F::ItemInodeMetaMod | F::ItemFinderInfoMod | F::ItemIsDir | F::OwnEvent),
            Some(NodeFileType::Dir)
        );
        assert_eq!(
            in_place_kind(F::ItemChangeOwner | F::ItemIsFile),
            Some(NodeFileType::File)
        );
        for flag in [
            F::ItemChangeOwner | F::ItemIsDir,
            F::ItemInodeMetaMod | F::ItemChangeOwner | F::ItemIsDir | F::OwnEvent,
            F::ItemModified,
            F::ItemIsFile,
            F::ItemModified | F::ItemIsDir,
            F::ItemCreated | F::ItemModified | F::ItemIsFile,
            F::ItemRemoved | F::ItemInodeMetaMod | F::ItemIsFile,
            F::ItemRenamed | F::ItemXattrMod | F::ItemIsDir,
            F::ItemInodeMetaMod | F::ItemIsSymlink,
            F::ItemModified | F::ItemIsFile | F::IsHardlink,
            F::ItemModified | F::ItemIsFile | F::Cloned,
            F::MustScanSubDirs | F::ItemInodeMetaMod | F::ItemIsDir,
        ] {
            assert_eq!(in_place_kind(flag), None, "{flag:?}");
        }
    }

    #[test]
    fn directory_permission_events_reconcile_descendants() {
        use EventFlag as F;
        let temp = TempDir::new("directory_permissions").unwrap();
        let root = temp.path();
        let folder = root.join("folder");
        fs::create_dir(&folder).unwrap();
        let mut cache = SearchCache::walk_fs(root);
        let file = folder.join("visible.txt");
        fs::write(&file, b"").unwrap();
        let changed = F::ItemIsDir | F::ItemChangeOwner | F::ItemInodeMetaMod;
        let perm = event(&mut cache, folder.clone(), changed);
        let tag = event(
            &mut cache,
            folder.clone(),
            F::ItemIsDir | F::ItemFinderInfoMod,
        );
        let scan = cache.plan_fs_events(vec![tag, perm]).unwrap();
        assert_eq!(scan.paths(), [folder]);
        assert!(scan.attribute_retries().is_empty());
        assert!(cache.apply_fs_events(scan.scan(|| false).unwrap()));
        assert!(cache.node_index_for_path(&file).is_some());
    }

    #[test]
    fn attribute_events_update_items_in_place() {
        let temp = TempDir::new("in_place_file").unwrap();
        let root = temp.path();
        let file = root.join("dir/file.txt");
        fs::create_dir(root.join("dir")).unwrap();
        fs::write(&file, b"before").unwrap();
        let mut cache = SearchCache::walk_fs(root);
        let id = cache.node_index_for_path(&file).unwrap();
        fs::write(&file, b"after, and longer").unwrap();
        let modified = event(
            &mut cache,
            file.clone(),
            EventFlag::ItemModified | EventFlag::ItemIsFile,
        );
        let event_id = modified.id;
        assert!(
            !cache.handle_fs_events(vec![modified]).unwrap(),
            "not a structural change"
        );
        assert!(cache.take_metadata_changed());
        assert!(!cache.take_metadata_changed());
        assert_eq!(cache.last_event_id(), event_id);
        assert_eq!(
            cache.node_index_for_path(&file),
            Some(id),
            "the node keeps its ID"
        );
        assert_eq!(cache.file_nodes[id].metadata.as_ref().unwrap().size(), 17);
        // Metadata that did not change is not reported.
        let unchanged = event(
            &mut cache,
            file.clone(),
            EventFlag::ItemInodeMetaMod | EventFlag::ItemIsFile,
        );
        assert!(!cache.handle_fs_events(vec![unchanged]).unwrap());
        assert!(!cache.take_metadata_changed());
        // A replaced item of another type is scanned instead.
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        let replaced = event(
            &mut cache,
            file.clone(),
            EventFlag::ItemModified | EventFlag::ItemIsFile,
        );
        assert!(cache.handle_fs_events(vec![replaced]).unwrap());
        let replaced_id = cache.node_index_for_path(&file).unwrap();
        assert_eq!(
            cache.file_nodes[replaced_id].file_type_hint(),
            NodeFileType::Dir
        );
    }

    #[test]
    fn folder_attribute_events_keep_the_subtree_and_its_new_children() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new("in_place_folder").unwrap();
        let root = temp.path();
        let big = root.join("big");
        fs::create_dir_all(big.join("sub")).unwrap();
        fs::write(big.join("sub/a.txt"), b"").unwrap();
        fs::write(big.join("b.txt"), b"").unwrap();
        let mut cache = SearchCache::walk_fs(root);
        let existing = [
            big.clone(),
            big.join("sub"),
            big.join("sub/a.txt"),
            big.join("b.txt"),
        ];
        let ids: Vec<_> = existing
            .iter()
            .map(|path| cache.node_index_for_path(path).unwrap())
            .collect();
        fs::set_permissions(&big, fs::Permissions::from_mode(0o750)).unwrap();
        fs::write(big.join("new.txt"), b"").unwrap();
        let events = vec![
            event(
                &mut cache,
                big.clone(),
                EventFlag::ItemInodeMetaMod | EventFlag::ItemIsDir,
            ),
            event(
                &mut cache,
                big.join("new.txt"),
                EventFlag::ItemCreated | EventFlag::ItemIsFile,
            ),
        ];
        assert!(
            cache.handle_fs_events(events).unwrap(),
            "the new file is structural"
        );
        let after: Vec<_> = existing
            .iter()
            .map(|path| cache.node_index_for_path(path).unwrap())
            .collect();
        assert_eq!(after, ids, "the folder's subtree was not walked again");
        assert_eq!(cache.search("new.txt").unwrap().len(), 1);
    }

    #[test]
    fn name_postings_stay_in_path_order_through_live_changes() {
        let temp = TempDir::new("postings_order").unwrap();
        let root = temp.path();
        let posted = |dir: &str| {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("index.js"), b"").unwrap();
        };
        for dir in ["a", "a/b", "a.b", "c", "c/a", "z"] {
            posted(dir);
        }
        for i in 0..2_000 {
            posted(&format!("del/m{i:04}"));
        }
        let mut cache = SearchCache::walk_fs(root);
        for dir in ["b/x", "a/b/c", "a b", "c/a/index.js.d"] {
            posted(dir);
        }
        fs::remove_dir_all(root.join("del")).unwrap();
        fs::remove_dir_all(root.join("c")).unwrap();
        posted("c/new");
        let events = ["b", "a/b/c", "a b", "del", "c"]
            .into_iter()
            .map(|dir| {
                event(
                    &mut cache,
                    root.join(dir),
                    EventFlag::ItemCreated | EventFlag::ItemIsDir,
                )
            })
            .collect();
        assert!(cache.handle_fs_events(events).unwrap());
        let paths = |cache: &SearchCache| -> Vec<PathBuf> {
            cache
                .name_index
                .get("index.js")
                .unwrap()
                .iter()
                .map(|id| cache.node_path(*id).unwrap())
                .collect()
        };
        let live = paths(&cache);
        assert_eq!(live, paths(&SearchCache::walk_fs(root)));
        assert!(live.is_sorted(), "postings follow PathBuf order");
        // a, a/b, a/b/c, a b, a.b, b/x, c/new, z: `del` and the old `c` are gone.
        assert_eq!(live.len(), 8);
    }

    #[test]
    fn case_only_renames_leave_one_node() {
        let temp = TempDir::new("case_rename").unwrap();
        let root = temp.path();
        fs::write(root.join("Probe"), b"").unwrap();
        if !root.join("probe").exists() {
            // A case-sensitive volume keeps Foo and foo as different items.
            return;
        }
        fs::create_dir_all(root.join("Folder/inner")).unwrap();
        fs::write(root.join("Folder/inner/file.txt"), b"").unwrap();
        fs::write(root.join("Report.TXT"), b"").unwrap();
        let mut cache = SearchCache::walk_fs(root);
        fs::rename(root.join("Folder"), root.join("folder")).unwrap();
        fs::rename(root.join("Report.TXT"), root.join("report.txt")).unwrap();
        let events = [
            ("Folder", EventFlag::ItemIsDir),
            ("folder", EventFlag::ItemIsDir),
            ("Report.TXT", EventFlag::ItemIsFile),
            ("report.txt", EventFlag::ItemIsFile),
        ]
        .into_iter()
        .map(|(name, kind)| event(&mut cache, root.join(name), EventFlag::ItemRenamed | kind))
        .collect();
        assert!(cache.handle_fs_events(events).unwrap());
        let root_id = cache.node_index_for_path(root).unwrap();
        let mut names: Vec<_> = cache.file_nodes[root_id]
            .children
            .iter()
            .map(|&child| cache.file_nodes[child].name())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["Probe", "folder", "report.txt"]);
        assert_eq!(cache.search("file.txt").unwrap().len(), 1);
        assert!(cache.name_index.get("Folder").is_none());
    }

    #[test]
    fn unicode_rename_keeps_the_spellings_that_exist_on_disk() {
        let temp = TempDir::new("unicode_rename").unwrap();
        let root = temp.path();
        let renames = [
            ("Οδηγός", "ΟΔΗΓΌΣ"),
            ("İ", "i\u{307}"),
            ("Straße", "STRASSE"),
        ];
        for (old, _) in renames {
            fs::write(root.join(old), b"renamed").unwrap();
        }
        if !root.join("ΟΔΗΓΌΣ").exists() {
            fs::write(root.join("οδηγόσ"), b"case-sensitive sibling").unwrap();
        }
        let mut cache = SearchCache::walk_fs(root);
        let mut paths = Vec::new();
        for (old, new) in renames {
            let (old, new) = (root.join(old), root.join(new));
            fs::rename(&old, &new).unwrap();
            paths.extend([old, new]);
        }
        // A normalization-insensitive volume can also report the new name in NFD.
        let nfd = root.join("ΟΔΗΓΟ\u{301}Σ");
        if nfd.exists() {
            paths.push(nfd);
        }
        let events = paths
            .into_iter()
            .map(|path| {
                event(
                    &mut cache,
                    path,
                    EventFlag::ItemRenamed | EventFlag::ItemIsFile,
                )
            })
            .collect();
        cache.handle_fs_events(events).unwrap();
        let root_id = cache.node_index_for_path(root).unwrap();
        let indexed: Vec<_> = cache.file_nodes[root_id]
            .children
            .iter()
            .map(|&i| cache.file_nodes[i].name().to_owned())
            .collect();
        let mut disk: Vec<_> = fs::read_dir(root)
            .unwrap()
            .map(|item| item.unwrap().file_name().into_string().unwrap())
            .collect();
        disk.sort();
        assert_eq!(indexed, disk);
    }

    #[test]
    fn node_identities_survive_updates_but_not_slot_reuse() {
        let temp = TempDir::new("node_identity").unwrap();
        let root = temp.path();
        let file = root.join("a.txt");
        fs::write(&file, b"a").unwrap();
        let mut cache = SearchCache::walk_fs(root);
        let id = cache.node_index_for_path(&file).unwrap();
        let identity = cache.node_identity(id).unwrap();
        assert_eq!(identity.index(), id);
        // An in-place update keeps the node and its identity.
        fs::write(&file, b"longer").unwrap();
        let modified = event(
            &mut cache,
            file.clone(),
            EventFlag::ItemModified | EventFlag::ItemIsFile,
        );
        cache.handle_fs_events(vec![modified]).unwrap();
        assert!(cache.is_current(identity));
        // Another file created after the deletion reuses the slot, but not the identity.
        fs::remove_file(&file).unwrap();
        let removed = event(
            &mut cache,
            file.clone(),
            EventFlag::ItemRemoved | EventFlag::ItemIsFile,
        );
        cache.handle_fs_events(vec![removed]).unwrap();
        assert!(!cache.is_current(identity));
        assert!(cache.node_identity(id).is_none());
        let other = root.join("b.txt");
        fs::write(&other, b"b").unwrap();
        let created = event(
            &mut cache,
            other.clone(),
            EventFlag::ItemCreated | EventFlag::ItemIsFile,
        );
        cache.handle_fs_events(vec![created]).unwrap();
        let reused = cache.node_index_for_path(&other).unwrap();
        assert_eq!(reused, id, "the slab reuses the freed slot");
        assert!(!cache.is_current(identity));
        assert!(cache.is_current(cache.node_identity(reused).unwrap()));
        // A rebuilt cache is a new instance, so earlier identities are never compared.
        let instance = cache.instance();
        cache.rescan();
        assert_ne!(cache.instance(), instance);
    }

    #[test]
    fn custom_root_excludes_strict_ancestors_from_results_counts_and_lookup() {
        let temp = TempDir::new("custom-root-scope").unwrap();
        let nested = temp.path().canonicalize().unwrap().join("one/two/three");
        fs::create_dir_all(&nested).unwrap();
        let mut cache = SearchCache::walk_fs(&nested);

        assert_eq!(cache.get_total_files(), 1);
        let empty = cache.search_empty(CancellationToken::noop()).unwrap();
        assert_eq!(empty.len(), 1);
        assert_eq!(cache.node_path(empty[0]).unwrap(), nested);
        assert!(cache.node_index_for_path(&nested).is_some());
        assert!(cache.node_index_for_path(Path::new("/")).is_none());
        assert!(
            cache
                .node_index_for_path(nested.parent().unwrap())
                .is_none()
        );
        assert!(cache.search("two").unwrap().is_empty());
        assert!(cache.search("folder:two").unwrap().is_empty());

        let file = nested.join("inside.txt");
        fs::write(&file, b"ok").unwrap();
        let cache = SearchCache::walk_fs(&nested);
        let snapshot = temp.path().join("scoped.db");
        cache.flush_snapshot_to_file(&snapshot).unwrap();
        let storage = read_cache_from_file(&snapshot).unwrap();
        let mut reopened = SearchCache::from_persistent_storage(storage, &NEVER_STOPPED);
        assert_eq!(reopened.get_total_files(), 2);
        let all = reopened.search_empty(CancellationToken::noop()).unwrap();
        assert_eq!(all.len(), 2);
        let paths: Vec<_> = all
            .iter()
            .map(|&id| reopened.node_path(id).unwrap())
            .collect();
        assert!(paths.contains(&nested));
        assert!(paths.contains(&file));
        assert!(!paths.contains(&PathBuf::from("/")));
        assert!(!paths.contains(&nested.parent().unwrap().to_path_buf()));
        assert!(reopened.search("two").unwrap().is_empty());
        assert_eq!(
            reopened
                .search_query_with_options(
                    SearchQuery {
                        directory_query: Some("two".into()),
                        query: Some("inside".into()),
                    },
                    SearchOptions::default(),
                    CancellationToken::noop(),
                )
                .unwrap()
                .nodes
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn unicode_negation_and_folder_scope_match_at_leaf() {
        let temp = TempDir::new("unicode-negation").unwrap();
        let root = temp.path().canonicalize().unwrap();
        let nfc_file = root.join("caf\u{00e9}.txt");
        let plain_file = root.join("plain.txt");
        let nfd_dir = root.join("Bu\u{0308}ro");
        fs::create_dir(&nfd_dir).unwrap();
        let inside_nfd = nfd_dir.join("note.txt");
        fs::write(&nfc_file, b"a").unwrap();
        fs::write(&plain_file, b"b").unwrap();
        fs::write(&inside_nfd, b"c").unwrap();

        let mut cache = SearchCache::walk_fs(&root);
        let plain_id = cache.node_index_for_path(&plain_file).unwrap();
        let cafe_id = cache.node_index_for_path(&nfc_file).unwrap();
        let inside_id = cache.node_index_for_path(&inside_nfd).unwrap();

        // Both NFC and NFD positive queries match café.txt once.
        for q in ["caf\u{00e9}", "cafe\u{0301}"] {
            let found = cache.search(q).unwrap();
            assert_eq!(found, vec![cafe_id], "positive {q:?}");
        }
        // Both NFC and NFD negated queries exclude café.txt.
        for q in ["!caf\u{00e9} ext:txt", "!cafe\u{0301} ext:txt"] {
            let found = cache.search(q).unwrap();
            assert!(!found.contains(&cafe_id), "negated {q:?} included café.txt");
            assert!(found.contains(&plain_id), "negated {q:?} missed plain.txt");
            assert!(found.contains(&inside_id), "negated {q:?} missed note.txt");
        }
        // Regex negation also excludes café.txt for both NFC and NFD patterns.
        for q in ["!regex:caf\u{00e9} ext:txt", "!regex:cafe\u{0301} ext:txt"] {
            let found = cache.search(q).unwrap();
            assert!(!found.contains(&cafe_id), "negated regex {q:?}");
            assert!(found.contains(&plain_id), "negated regex {q:?}");
        }
        // Folder-only negation excludes NFD folder even when queried in NFC.
        let folders = cache
            .search_query_with_options(
                SearchQuery {
                    directory_query: Some("!B\u{00fc}ro".into()),
                    query: None,
                },
                SearchOptions::default(),
                CancellationToken::noop(),
            )
            .unwrap()
            .nodes
            .unwrap();
        let nfd_dir_id = cache.node_index_for_path(&nfd_dir).unwrap();
        assert!(!folders.contains(&nfd_dir_id));
    }
}
