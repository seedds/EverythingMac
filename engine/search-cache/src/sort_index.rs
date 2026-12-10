//! Sorting uses indexed metadata and tracks mutations, including recycled slab IDs.
//! Broad searches share orders. A small filtered search can sort just its matches.
use crate::{FileNodes, SearchCache, SlabIndex, SlabNode};
use fswalk::NodeFileType;
use hashbrown::HashSet;
use search_cancel::CancellationToken;
use std::cmp::Ordering;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum SortColumn {
    Filename,
    FullPath,
    Size,
    Mtime,
    Ctime,
    AllocatedSize,
}
const COLUMNS: [SortColumn; 6] = [
    SortColumn::Filename,
    SortColumn::FullPath,
    SortColumn::Size,
    SortColumn::Mtime,
    SortColumn::Ctime,
    SortColumn::AllocatedSize,
];
const MAX_DIRECT_SORT: usize = 4096;

#[derive(Default)]
pub(crate) struct SortIndexes {
    orders: [Option<Order>; 6],
}
struct Order {
    ids: Vec<SlabIndex>,
    ranks: Vec<u32>,
    dirty: HashSet<SlabIndex>,
    rebuild: bool,
}
impl Order {
    fn new(ids: Vec<SlabIndex>) -> Self {
        let mut this = Self {
            ids,
            ranks: vec![],
            dirty: HashSet::new(),
            rebuild: false,
        };
        this.rank();
        this
    }

    fn is_clean(&self) -> bool {
        !self.rebuild && self.dirty.is_empty()
    }

    fn rank(&mut self) {
        let size = self.ids.iter().map(|id| id.get() + 1).max().unwrap_or(0);
        self.ranks.resize(size, u32::MAX);
        self.ranks.fill(u32::MAX);
        self.rank_from(0);
    }

    fn rank_from(&mut self, first: usize) {
        for (rank, id) in self.ids.iter().enumerate().skip(first) {
            self.ranks[id.get()] = rank as u32;
        }
    }

    /// Remove sorted positions in place. Only IDs from the first hole onward move.
    fn remove_positions(&mut self, positions: &[u32]) -> usize {
        let Some((&first, rest)) = positions.split_first() else {
            return self.ids.len();
        };
        let mut write = first as usize;
        let mut read = write + 1;
        for &position in rest {
            let end = position as usize;
            self.ids.copy_within(read..end, write);
            write += end - read;
            read = end + 1;
        }
        self.ids.copy_within(read.., write);
        self.ids.truncate(self.ids.len() - positions.len());
        first as usize
    }

    fn update(&mut self, nodes: &FileNodes, column: SortColumn) {
        let mut removed = Vec::new();
        let mut changed = Vec::new();
        for id in self.dirty.drain() {
            // A reused slab ID has both an old position and a live replacement.
            if let Some(rank) = self.ranks.get_mut(id.get())
                && *rank != u32::MAX
            {
                removed.push(*rank);
                *rank = u32::MAX;
            }
            if nodes.get(id).is_some() {
                changed.push(id);
            }
        }
        removed.sort_unstable();
        let first = self.remove_positions(&removed);
        if changed.is_empty() {
            self.rank_from(first);
            while self.ranks.last() == Some(&u32::MAX) {
                self.ranks.pop();
            }
            return;
        }

        changed.sort_unstable_by(|a, b| compare(nodes, *a, *b, column));
        let mut merged = Vec::with_capacity(self.ids.len() + changed.len());
        let mut start = 0;
        // Locate changed entries with binary searches, then copy intact spans.
        for id in changed {
            let end = start
                + self.ids[start..].partition_point(|old| compare(nodes, *old, id, column).is_lt());
            merged.extend_from_slice(&self.ids[start..end]);
            merged.push(id);
            start = end;
        }
        merged.extend_from_slice(&self.ids[start..]);
        self.ids = merged;
        self.rank();
    }
}
impl SortIndexes {
    /// A node was inserted or removed (including a reused slab ID).
    pub(crate) fn changed(&mut self, id: SlabIndex) {
        self.mark(id, |_| true);
    }

    /// A node's metadata was stored or replaced. Path order never depends on
    /// metadata, and name order only through the directory/file type hint, so a
    /// date/size backfill leaves both intact.
    pub(crate) fn metadata_changed(&mut self, id: SlabIndex, type_changed: bool) {
        self.mark(id, |column| match column {
            SortColumn::FullPath => false,
            SortColumn::Filename => type_changed,
            _ => true,
        });
    }

    fn mark(&mut self, id: SlabIndex, affects: impl Fn(SortColumn) -> bool) {
        for (column, order) in COLUMNS.into_iter().zip(&mut self.orders) {
            if !affects(column) {
                continue;
            }
            if let Some(order) = order
                && !order.rebuild
            {
                order.dirty.insert(id);
                // A rescan/backfill must not accumulate millions of hash entries.
                // Merging path-keyed orders compares full paths, so they rebuild
                // early; metadata orders merge up to an eighth of all entries.
                let limit = match column {
                    SortColumn::Filename | SortColumn::FullPath => 8192,
                    _ => (order.ids.len() / 8).max(8192),
                };
                if order.dirty.len() > limit {
                    order.dirty.clear();
                    order.rebuild = true;
                }
            }
        }
    }
}

impl SearchCache {
    /// Prepare once while opening/scanning, before the engine becomes ready.
    /// Orders are derived data; the existing snapshot format remains compatible.
    pub fn prepare_sort_indexes(&mut self) {
        for column in COLUMNS {
            self.ensure_sort_index(column);
        }
    }

    /// All in-scope IDs in display order. The maintained order already contains
    /// every live node, including the structural ancestors of a custom root.
    pub fn search_empty_sorted(
        &mut self,
        column: SortColumn,
        descending: bool,
        token: CancellationToken,
    ) -> Option<Vec<SlabIndex>> {
        token.is_cancelled()?;
        if self.get_total_files() < 2 {
            return self.search_empty(token);
        }
        self.ensure_sort_index(column);
        token.is_cancelled()?;
        let mut nodes = self.sort_indexes.orders[column as usize]
            .as_ref()
            .unwrap()
            .ids
            .clone();
        self.exclude_strict_ancestors(&mut nodes);
        if descending {
            nodes.reverse();
        }
        token.is_cancelled()?;
        Some(nodes)
    }

    /// Sort unique, live IDs returned by this cache's search. Small, sparse sets
    /// can skip building or repairing a full order. Clean ranks serve later searches.
    /// Cancellation leaves the engine's published results untouched.
    pub fn sort_results(
        &mut self,
        results: &mut Vec<SlabIndex>,
        column: SortColumn,
        descending: bool,
        token: CancellationToken,
    ) -> Option<()> {
        token.is_cancelled()?;
        if results.len() < 2 {
            return Some(());
        }
        let sparse = results.len().saturating_mul(32) < self.file_nodes.len();
        let clean_order = self.sort_indexes.orders[column as usize]
            .as_ref()
            .is_some_and(Order::is_clean);
        if sparse && results.len() <= MAX_DIRECT_SORT && !clean_order {
            self.sort_matches(results, column);
        } else {
            self.ensure_sort_index(column);
            token.is_cancelled()?;
            let order = self.sort_indexes.orders[column as usize].as_ref().unwrap();
            if results.len() == order.ids.len() {
                results.clone_from(&order.ids);
            } else if sparse {
                results.sort_unstable_by_key(|id| order.ranks[id.get()]);
            } else {
                let mut included = vec![0u64; order.ranks.len().div_ceil(64)];
                for (i, id) in results.iter().enumerate() {
                    token.is_cancelled_sparse(i)?;
                    included[id.get() / 64] |= 1 << (id.get() % 64);
                }
                results.clear();
                for (i, id) in order.ids.iter().enumerate() {
                    token.is_cancelled_sparse(i)?;
                    if included[id.get() / 64] & (1 << (id.get() % 64)) != 0 {
                        results.push(*id);
                    }
                }
            }
        }
        if descending {
            results.reverse();
        }
        token.is_cancelled()
    }

    fn sort_matches(&self, ids: &mut [SlabIndex], column: SortColumn) {
        let nodes = &self.file_nodes;
        // OsString orders the stored path bytes, including separators, as path_order does.
        let path = |id: &SlabIndex| nodes.node_path(*id).unwrap().into_os_string();
        if column == SortColumn::FullPath {
            ids.sort_by_cached_key(path);
            return;
        }
        // Numeric columns break ties by the same name, type and path order.
        if let Some(names) = &self.sort_indexes.orders[SortColumn::Filename as usize]
            && names.is_clean()
        {
            ids.sort_unstable_by_key(|id| (numeric(&nodes[*id], column), names.ranks[id.get()]));
            return;
        }
        let key = |id: &SlabIndex| sort_key(&nodes[*id], column);
        ids.sort_unstable_by_key(key);
        // Build a path once per tied item. Unique keys need no path at all.
        for tied in ids.chunk_by_mut(|a, b| key(a) == key(b)) {
            if tied.len() > 1 {
                tied.sort_by_cached_key(path);
            }
        }
    }

    fn ensure_sort_index(&mut self, column: SortColumn) {
        if let Some(mut order) = self.sort_indexes.orders[column as usize].take()
            && !order.rebuild
        {
            if !order.dirty.is_empty() {
                order.update(&self.file_nodes, column);
            }
            self.sort_indexes.orders[column as usize] = Some(order);
            return;
        }
        let ids = match column {
            SortColumn::FullPath => path_order(&self.file_nodes),
            SortColumn::Filename => {
                self.ensure_sort_index(SortColumn::FullPath);
                let paths = &self.sort_indexes.orders[SortColumn::FullPath as usize]
                    .as_ref()
                    .unwrap()
                    .ranks;
                let mut ids = Vec::with_capacity(self.file_nodes.len());
                for group in self.name_index.groups() {
                    let start = ids.len();
                    ids.extend(group.iter().copied());
                    ids[start..].sort_unstable_by_key(|id| {
                        (type_order(&self.file_nodes[*id]), paths[id.get()])
                    });
                }
                // The root's display name is '/', regardless of its internal name.
                if let Some(pos) = ids.iter().position(|id| *id == self.file_nodes.root()) {
                    let root = ids.remove(pos);
                    let pos = ids.partition_point(|id| self.file_nodes[*id].name() < "/");
                    ids.insert(pos, root);
                }
                ids
            }
            _ => {
                self.ensure_sort_index(SortColumn::Filename);
                let names = self.sort_indexes.orders[SortColumn::Filename as usize]
                    .as_ref()
                    .unwrap();
                let mut keys: Vec<_> = names
                    .ids
                    .iter()
                    .enumerate()
                    .map(|(rank, id)| (numeric(&self.file_nodes[*id], column), rank as u32, *id))
                    .collect();
                keys.sort_unstable_by_key(|&(value, rank, _)| (value, rank));
                keys.into_iter().map(|(_, _, id)| id).collect()
            }
        };
        self.sort_indexes.orders[column as usize] = Some(Order::new(ids));
    }
}

fn name(node: &SlabNode) -> &str {
    if node.parent().is_none() {
        "/"
    } else {
        node.name()
    }
}
/// Directories precede files with the same name. Scans index directories with
/// metadata, so loading a file's metadata later never changes its position.
fn type_order(node: &SlabNode) -> u8 {
    u8::from(node.file_type_hint() != NodeFileType::Dir)
}
fn numeric(node: &SlabNode, column: SortColumn) -> i64 {
    if matches!(column, SortColumn::Filename | SortColumn::FullPath) {
        return 0;
    }
    let Some(meta) = node.metadata.as_ref() else {
        return i64::MIN;
    };
    match column {
        SortColumn::Size => meta.size(),
        SortColumn::AllocatedSize => meta.allocated_size(),
        SortColumn::Mtime => meta.mtime().map(|v| i64::from(v.get())).unwrap_or(i64::MIN),
        SortColumn::Ctime => meta.ctime().map(|v| i64::from(v.get())).unwrap_or(i64::MIN),
        _ => 0,
    }
}
fn sort_key(node: &SlabNode, column: SortColumn) -> (i64, &str, u8) {
    (numeric(node, column), name(node), type_order(node))
}

fn compare(nodes: &FileNodes, a: SlabIndex, b: SlabIndex, column: SortColumn) -> Ordering {
    let path = || {
        nodes
            .node_path(a)
            .unwrap()
            .as_os_str()
            .as_encoded_bytes()
            .cmp(nodes.node_path(b).unwrap().as_os_str().as_encoded_bytes())
    };
    if column == SortColumn::FullPath {
        return path();
    }
    sort_key(&nodes[a], column)
        .cmp(&sort_key(&nodes[b], column))
        .then_with(path)
}

/// Lexical traversal without allocating a full path per file. A directory's
/// endpoint and its children prefix are separate events: '/a.txt' precedes
/// '/a/x', even though '/a' itself precedes both. Ordinary tree DFS is incorrect.
fn path_order(nodes: &FileNodes) -> Vec<SlabIndex> {
    if nodes.is_empty() {
        return vec![];
    }
    let mut ids = Vec::with_capacity(nodes.len());
    ids.push(nodes.root());
    let mut stack = vec![(nodes.root(), true)];
    while let Some((id, descend)) = stack.pop() {
        if !descend {
            ids.push(id);
            continue;
        }
        let start = stack.len();
        for child in &nodes[id].children {
            stack.push((*child, false));
            if !nodes[*child].children.is_empty() {
                stack.push((*child, true));
            }
        }
        stack[start..].sort_unstable_by(|(a, ad), (b, bd)| {
            let bytes = |id: SlabIndex, descend: bool| {
                nodes[id].name().bytes().chain(descend.then_some(b'/'))
            };
            bytes(*b, *bd).cmp(bytes(*a, *ad))
        });
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SlabNodeMetadataCompact;
    use fswalk::NodeMetadata;
    use std::fs;

    fn order_ids(cache: &mut SearchCache, column: SortColumn) -> Vec<SlabIndex> {
        cache.ensure_sort_index(column);
        cache.sort_indexes.orders[column as usize]
            .as_ref()
            .unwrap()
            .ids
            .clone()
    }

    fn is_clean(cache: &SearchCache, column: SortColumn) -> bool {
        cache.sort_indexes.orders[column as usize]
            .as_ref()
            .unwrap()
            .is_clean()
    }

    fn rebuilt_ids(cache: &mut SearchCache, column: SortColumn) -> Vec<SlabIndex> {
        cache.sort_indexes.orders[column as usize] = None;
        order_ids(cache, column)
    }

    fn built(cache: &SearchCache) -> Vec<SortColumn> {
        COLUMNS
            .into_iter()
            .filter(|column| cache.sort_indexes.orders[*column as usize].is_some())
            .collect()
    }

    #[test]
    fn deletions_keep_the_order_buffer_and_repair_survivor_ranks() {
        use everything_mac_sdk::{EventFlag, FsEvent};

        let temp = tempdir::TempDir::new("sort-deletions").unwrap();
        let root = temp.path();
        for name in ["!", "a", "b", "c", "d", "zzzz-next", "zzzz-last"] {
            fs::write(root.join(name), []).unwrap();
        }
        let mut cache = SearchCache::walk_fs(root);
        let column = SortColumn::Filename;
        let mut expected = order_ids(&mut cache, column);
        let event = |path, flag| FsEvent { path, flag, id: 0 };
        let buffer = cache.sort_indexes.orders[column as usize]
            .as_ref()
            .unwrap()
            .ids
            .as_ptr();
        for batch in [&["zzzz-next"][..], &["!", "b", "c", "zzzz-last"]] {
            let mut deleted = Vec::new();
            let mut events = Vec::new();
            for name in batch {
                let path = root.join(name);
                deleted.push(cache.node_index_for_path(&path).unwrap());
                fs::remove_file(&path).unwrap();
                events.push(event(path, EventFlag::ItemRemoved));
            }
            assert!(cache.handle_fs_events(events).unwrap());
            expected.retain(|id| !deleted.contains(id));
            assert_eq!(order_ids(&mut cache, column), expected);
            let order = cache.sort_indexes.orders[column as usize].as_ref().unwrap();
            assert_eq!(
                order.ids.as_ptr(),
                buffer,
                "deletions replaced the order buffer"
            );
            for (rank, id) in expected.iter().enumerate() {
                assert_eq!(order.ranks[id.get()], rank as u32);
            }
            for id in deleted {
                assert_eq!(
                    order.ranks.get(id.get()).copied().unwrap_or(u32::MAX),
                    u32::MAX
                );
            }
        }

        // A file can disappear before it ever gets a rank, then reuse the slot.
        let path = root.join("replacement");
        let notify = |cache: &mut SearchCache, flag| {
            assert!(
                cache
                    .handle_fs_events(vec![event(path.clone(), flag)])
                    .unwrap()
            );
        };
        fs::write(&path, []).unwrap();
        notify(&mut cache, EventFlag::ItemCreated);
        fs::remove_file(&path).unwrap();
        notify(&mut cache, EventFlag::ItemRemoved);
        assert_eq!(order_ids(&mut cache, column), expected);
        fs::write(&path, []).unwrap();
        notify(&mut cache, EventFlag::ItemCreated);
        let maintained = order_ids(&mut cache, column);
        assert!(maintained.contains(&cache.node_index_for_path(&path).unwrap()));
        assert_eq!(maintained, rebuilt_ids(&mut cache, column));
    }

    #[test]
    fn orders_are_built_only_when_a_sort_needs_them() {
        let temp = tempdir::TempDir::new("lazy-orders").unwrap();
        fs::write(temp.path().join("a"), "a").unwrap();
        let mut cache = SearchCache::walk_fs(temp.path());
        assert!(built(&cache).is_empty());
        let token = CancellationToken::noop();
        let mut results = cache.search_empty(token).unwrap();
        cache
            .sort_results(&mut results, SortColumn::Mtime, false, token)
            .unwrap();
        // A date order ranks ties by name, and the name order by path.
        assert_eq!(
            built(&cache),
            [
                SortColumn::Filename,
                SortColumn::FullPath,
                SortColumn::Mtime
            ]
        );
    }

    #[test]
    fn small_filtered_sorts_match_full_orders_without_building_them() {
        use everything_mac_sdk::{EventFlag, FsEvent};

        let temp = tempdir::TempDir::new("sort-small").unwrap();
        let root = temp.path();
        // Identical names and sizes, with a directory and two paths whose
        // byte ordering differs from their component ordering ("a." vs "a/").
        for dir in ["a", "a.txt", "z/twin"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for path in ["a/twin", "a.txt/twin", "unread"] {
            fs::write(root.join(path), "same").unwrap();
        }
        for i in 0..160 {
            fs::write(root.join(format!("filler-{i}")), []).unwrap();
        }
        let mut cache = SearchCache::walk_fs(root);
        let matches = ["z/twin", "a/twin", "a.txt/twin", "unread"]
            .map(|path| cache.node_index_for_path(&root.join(path)).unwrap());
        cache.expand_file_nodes(&matches[1..3]); // Leave one file's metadata unknown.
        let token = CancellationToken::noop();
        let mut direct = Vec::new();
        for column in COLUMNS {
            for descending in [false, true] {
                let mut rows = matches.to_vec();
                cache
                    .sort_results(&mut rows, column, descending, token)
                    .unwrap();
                direct.push((column, descending, rows));
            }
        }
        assert!(
            built(&cache).is_empty(),
            "sorting a few matches built a full order"
        );

        for &(column, descending, ref rows) in &direct {
            let mut all = cache
                .search_empty_sorted(column, descending, token)
                .unwrap();
            all.retain(|id| matches.contains(id));
            assert_eq!(*rows, all, "{column:?} descending={descending}");
            let mut cached = matches.to_vec();
            cache
                .sort_results(&mut cached, column, descending, token)
                .unwrap();
            assert_eq!(cached, all);
        }

        let removed = root.join("filler-0");
        fs::remove_file(&removed).unwrap();
        assert!(
            cache
                .handle_fs_events(vec![FsEvent {
                    path: removed,
                    flag: EventFlag::ItemRemoved,
                    id: 0,
                }])
                .unwrap()
        );
        for (column, descending, expected) in direct {
            let mut rows = matches.to_vec();
            cache
                .sort_results(&mut rows, column, descending, token)
                .unwrap();
            assert_eq!(rows, expected, "{column:?} descending={descending}");
            assert!(!is_clean(&cache, column), "sparse sort repaired {column:?}");
        }
        for column in COLUMNS {
            let repaired = order_ids(&mut cache, column);
            assert!(is_clean(&cache, column));
            assert_eq!(repaired, rebuilt_ids(&mut cache, column));
        }
    }

    #[test]
    fn metadata_backfill_keeps_name_and_path_orders() {
        let temp = tempdir::TempDir::new("sort-backfill").unwrap();
        for dir in ["a", "b", "c"] {
            fs::create_dir(temp.path().join(dir)).unwrap();
        }
        fs::write(temp.path().join("a/same.txt"), "a").unwrap();
        fs::write(temp.path().join("b/same.txt"), "b").unwrap();
        fs::create_dir(temp.path().join("c/same.txt")).unwrap();
        let mut cache = SearchCache::walk_fs(temp.path());
        let names = order_ids(&mut cache, SortColumn::Filename);
        let paths = order_ids(&mut cache, SortColumn::FullPath);
        let _ = order_ids(&mut cache, SortColumn::Mtime);
        let directory = cache
            .node_index_for_path(&temp.path().join("c/same.txt"))
            .unwrap();
        let later = cache
            .node_index_for_path(&temp.path().join("b/same.txt"))
            .unwrap();
        let same: Vec<_> = names
            .iter()
            .copied()
            .filter(|id| cache.file_nodes[*id].name() == "same.txt")
            .collect();
        assert_eq!(
            same[0], directory,
            "directories precede files of the same name"
        );

        // Loading one file's metadata previously moved it ahead of unloaded files.
        let path = cache.node_path(later).unwrap();
        let metadata = SlabNodeMetadataCompact::some(fs::symlink_metadata(&path).unwrap().into());
        let identity = cache.node_identity(later).unwrap();
        assert!(cache.store_indexed_metadata(&[(identity, metadata)]));
        assert!(is_clean(&cache, SortColumn::Filename));
        assert!(is_clean(&cache, SortColumn::FullPath));
        assert!(!is_clean(&cache, SortColumn::Mtime));
        assert_eq!(order_ids(&mut cache, SortColumn::Filename), names);
        assert_eq!(rebuilt_ids(&mut cache, SortColumn::Filename), names);
        assert_eq!(order_ids(&mut cache, SortColumn::FullPath), paths);
    }

    #[test]
    fn a_changed_type_hint_reorders_names_incrementally() {
        let temp = tempdir::TempDir::new("sort-type-change").unwrap();
        for dir in ["a", "b"] {
            fs::create_dir(temp.path().join(dir)).unwrap();
            fs::write(temp.path().join(dir).join("same"), dir).unwrap();
        }
        for i in 0..64 {
            fs::write(temp.path().join(format!("filler-{i}")), []).unwrap();
        }
        let mut cache = SearchCache::walk_fs(temp.path());
        let _ = order_ids(&mut cache, SortColumn::Filename);
        let _ = order_ids(&mut cache, SortColumn::FullPath);
        let id = cache
            .node_index_for_path(&temp.path().join("b/same"))
            .unwrap();
        // A node first indexed without metadata can turn out to be a directory.
        let identity = cache.node_identity(id).unwrap();
        let directory = SlabNodeMetadataCompact::some(NodeMetadata {
            r#type: NodeFileType::Dir,
            size: 0,
            allocated_size: 0,
            ctime: None,
            mtime: None,
        });
        assert!(cache.store_indexed_metadata(&[(identity, directory)]));
        assert!(!is_clean(&cache, SortColumn::Filename));
        assert!(is_clean(&cache, SortColumn::FullPath));
        // Both dates are unknown. The old name ranks still put the file first.
        let file = cache
            .node_index_for_path(&temp.path().join("a/same"))
            .unwrap();
        let mut tied_dates = vec![file, id];
        cache
            .sort_results(
                &mut tied_dates,
                SortColumn::Mtime,
                false,
                CancellationToken::noop(),
            )
            .unwrap();
        assert_eq!(tied_dates, [id, file]);
        let maintained = order_ids(&mut cache, SortColumn::Filename);
        let same: Vec<_> = maintained
            .iter()
            .copied()
            .filter(|node| cache.file_nodes[*node].name() == "same")
            .collect();
        assert_eq!(same[0], id);
        assert_eq!(maintained, rebuilt_ids(&mut cache, SortColumn::Filename));
    }

    #[test]
    fn empty_and_singleton_sorts_do_not_build_orders() {
        let temp = tempdir::TempDir::new("sort-trivial").unwrap();
        let mut root_only = SearchCache::walk_fs(temp.path());
        let token = CancellationToken::noop();
        assert_eq!(
            root_only.search_empty_sorted(SortColumn::Mtime, true, token),
            root_only.search_empty(token)
        );
        assert!(built(&root_only).is_empty());

        fs::write(temp.path().join("alpha.txt"), "a").unwrap();
        fs::write(temp.path().join("beta.txt"), "bb").unwrap();
        let mut cache = SearchCache::walk_fs(temp.path());
        let id = cache
            .node_index_for_path(&temp.path().join("alpha.txt"))
            .unwrap();

        let mut empty = Vec::new();
        assert!(
            cache
                .sort_results(&mut empty, SortColumn::Mtime, true, token)
                .is_some()
        );
        let mut single = vec![id];
        assert!(
            cache
                .sort_results(
                    &mut single,
                    SortColumn::Mtime,
                    true,
                    CancellationToken::noop()
                )
                .is_some()
        );
        assert_eq!(single, vec![id]);
        for col in [
            SortColumn::Filename,
            SortColumn::FullPath,
            SortColumn::Mtime,
        ] {
            assert!(
                cache.sort_indexes.orders[col as usize].is_none(),
                "{col:?} should stay unbuilt for < 2 results"
            );
        }

        // Cancelled trivial sort still reports cancellation.
        let cancelled = CancellationToken::new_search();
        let _ = CancellationToken::new_search();
        assert!(
            cache
                .search_empty_sorted(SortColumn::Mtime, true, cancelled)
                .is_none()
        );
        assert!(
            cache
                .sort_results(&mut empty, SortColumn::Mtime, false, cancelled)
                .is_none()
        );

        // Two-row sort still builds and orders properly.
        let other = cache
            .node_index_for_path(&temp.path().join("beta.txt"))
            .unwrap();
        let mut pair = vec![other, id];
        assert!(
            cache
                .sort_results(
                    &mut pair,
                    SortColumn::Filename,
                    false,
                    CancellationToken::noop()
                )
                .is_some()
        );
        assert_eq!(pair, vec![id, other]);
    }
}
