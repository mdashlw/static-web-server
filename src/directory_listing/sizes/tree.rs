// SPDX-License-Identifier: MIT OR Apache-2.0
// This file is part of Static Web Server.
// See https://static-web-server.net/ for more information
// Copyright (C) 2019-present Jose Quintana <joseluisq.net>

//! Compact trees of directory sizes, one per root directory.
//!
//! Nodes are stored breadth-first: the children of a node are contiguous and sorted by name,
//! so a directory is found with one binary search per path component and no path is stored
//! whole: each directory costs 32 bytes plus its name, however deep it is.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use crate::Result;

/// Index of a node in a `DirTree`; the root is `0`.
pub(super) type NodeId = u32;

/// A directory of a `DirTree`.
pub(super) struct Node {
    /// File name; empty for the root.
    pub(super) name: Box<OsStr>,
    /// Recursive size in bytes.
    pub(super) size: u64,
    /// Index of the first child; meaningless when `child_count` is `0`.
    pub(super) first_child: NodeId,
    pub(super) child_count: u32,
}

/// Sizes of the directories below one canonical root directory.
pub(super) struct DirTree {
    root: PathBuf,
    nodes: Vec<Node>,
    /// Sorted ids of ancestor-only nodes kept so symlink targets below them can be looked up,
    /// whose own sizes are unknown. Empty when every directory below the root was walked.
    bridge_nodes: Vec<NodeId>,
}

impl DirTree {
    /// Builds a tree from `nodes` in breadth-first order, as `nodes()` returns them.
    ///
    /// `first_child` is recomputed from the child counts. Fails when the nodes don't form a
    /// tree rooted at the first node, siblings aren't in strictly increasing name order, or
    /// `bridge_nodes` isn't strictly increasing within `1..nodes.len()`.
    pub(super) fn from_breadth_first(
        root: PathBuf,
        mut nodes: Vec<Node>,
        bridge_nodes: Vec<NodeId>,
    ) -> Result<Self> {
        if nodes.is_empty() || u32::try_from(nodes.len()).is_err() {
            bail!("invalid directory count {}", nodes.len());
        }
        let mut next: usize = 1;
        for i in 0..nodes.len() {
            let child_count = nodes[i].child_count as usize;
            if child_count == 0 {
                continue;
            }
            // Children come after their parent, otherwise the nodes would form a cycle
            let end = next.saturating_add(child_count);
            if next <= i || end > nodes.len() {
                bail!("directory {i} has children out of range");
            }
            if !is_sorted_by_name(&nodes[next..end]) {
                bail!("children of directory {i} are not sorted");
            }
            nodes[i].first_child = to_node_id(next)?;
            next = end;
        }
        if next != nodes.len() {
            bail!("{} directories have no parent", nodes.len() - next);
        }
        validate_bridge_nodes(&bridge_nodes, nodes.len())?;
        Ok(Self {
            root,
            nodes,
            bridge_nodes,
        })
    }

    /// Returns the canonical root directory.
    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the nodes in breadth-first order, the root first.
    pub(super) fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    /// Returns the sorted ids of bridge nodes whose own sizes are unknown.
    pub(super) fn bridge_nodes(&self) -> &[NodeId] {
        &self.bridge_nodes
    }

    /// Returns the node of the canonical directory `dir`, `None` when it isn't in the tree.
    pub(super) fn find(&self, dir: &Path) -> Option<NodeId> {
        let mut node = 0;
        for component in dir.strip_prefix(&self.root).ok()?.components() {
            let Component::Normal(name) = component else {
                return None;
            };
            node = self.child(node, name)?;
        }
        Some(node)
    }

    /// Returns the child directory `name` of `node`.
    pub(super) fn child(&self, node: NodeId, name: &OsStr) -> Option<NodeId> {
        let parent = self.nodes.get(node as usize)?;
        let first = parent.first_child as usize;
        let children = self.nodes.get(first..first + parent.child_count as usize)?;
        let i = children
            .binary_search_by(|child| child.name.as_encoded_bytes().cmp(name.as_encoded_bytes()))
            .ok()?;
        to_node_id(first + i).ok()
    }

    /// Returns the size of `node`, `None` for the root or a bridge node.
    pub(super) fn size(&self, node: NodeId) -> Option<u64> {
        if node == 0 {
            return None;
        }
        if !self.bridge_nodes.is_empty() && self.bridge_nodes.binary_search(&node).is_ok() {
            return None;
        }
        self.nodes.get(node as usize).map(|node| node.size)
    }

    /// Returns the number of directories below the root with a known size.
    pub(super) fn len(&self) -> usize {
        self.nodes.len() - 1 - self.bridge_nodes.len()
    }
}

/// A directory found by the walk, identified by the order it was found in.
#[derive(Debug)]
pub(super) struct WalkedDir {
    /// Walk id of the parent, lower than the id of the directory itself.
    pub(super) parent: NodeId,
    pub(super) name: Box<OsStr>,
    /// Size of the files directly in the directory, `None` when it couldn't be read.
    pub(super) own_size: Option<u64>,
}

/// Builds the tree of `root` from the walked directories, indexed by walk id.
///
/// Id `0` is the root. A directory that couldn't be read is left out, root aside. Fails when a
/// directory's parent doesn't have a lower id, or there are more than `NodeId::MAX`.
pub(super) fn build(root: PathBuf, dirs: Vec<WalkedDir>) -> Result<DirTree> {
    if dirs.is_empty() {
        bail!("walk of {} has no root", root.display());
    }
    to_node_id(dirs.len())?;
    let (totals, child_counts) = sum_into_parents(&dirs)?;
    let children = Children::group(&dirs, &child_counts, |id| dirs[id].own_size.is_some());
    Ok(assemble_tree(
        root,
        dirs,
        &totals,
        &child_counts,
        children,
        false,
    ))
}

/// Builds the tree of `root` from walked directories and directory symlink edges.
///
/// Id `0` is `root`, and every directory's parent must have a lower id. Each directory's size
/// sums the unique readable directories reachable from it through real subdirectories and
/// `symlink_edges`, skipping direct links to a directory itself or its filesystem ancestors.
/// Unwalked ancestors of readable symlink targets (such as a hidden directory holding mounted
/// targets) are kept as bridge nodes whose own sizes stay `None`.
pub(super) fn build_with_symlinks(
    root: PathBuf,
    dirs: Vec<WalkedDir>,
    symlink_edges: &[(NodeId, NodeId)],
) -> Result<DirTree> {
    if dirs.is_empty() {
        bail!("walk of {} has no root", root.display());
    }
    to_node_id(dirs.len())?;
    for (id, dir) in dirs.iter().enumerate().skip(1) {
        if (dir.parent as usize) >= id {
            bail!("directory {id} was found before its parent {}", dir.parent);
        }
    }

    let forest = RealForest::build(&dirs);
    let totals = compute_symlink_totals(&dirs, &forest, symlink_edges);
    let (keep, child_counts) = mark_kept_nodes(&dirs);
    let children = Children::group(&dirs, &child_counts, |id| keep[id]);
    Ok(assemble_tree(
        root,
        dirs,
        &totals,
        &child_counts,
        children,
        true,
    ))
}

/// Marks every readable directory and any bridge ancestors needed to reach them from the root.
fn mark_kept_nodes(dirs: &[WalkedDir]) -> (Vec<bool>, Vec<u32>) {
    let mut keep = vec![false; dirs.len()];
    keep[0] = true;
    let mut child_counts = vec![0u32; dirs.len()];
    for id in (1..dirs.len()).rev() {
        if dirs[id].own_size.is_some() || keep[id] {
            keep[id] = true;
            let parent = dirs[id].parent as usize;
            keep[parent] = true;
            child_counts[parent] += 1;
        }
    }
    (keep, child_counts)
}

/// Materializes a breadth-first `DirTree` from grouped children, moving directory names in place.
fn assemble_tree(
    root: PathBuf,
    mut dirs: Vec<WalkedDir>,
    totals: &[u64],
    child_counts: &[u32],
    children: Children,
    track_bridges: bool,
) -> DirTree {
    let mut first_child: NodeId = 1;
    let mut nodes = Vec::with_capacity(children.ids.len() + 1);
    let mut bridge_nodes = Vec::new();
    for id in children.breadth_first() {
        let bfs_id = nodes.len() as NodeId;
        let id = id as usize;
        let child_count = child_counts[id];
        let is_bridge = track_bridges && id != 0 && dirs[id].own_size.is_none();
        if is_bridge {
            bridge_nodes.push(bfs_id);
        }
        nodes.push(Node {
            name: std::mem::take(&mut dirs[id].name),
            size: if is_bridge { 0 } else { totals[id] },
            first_child,
            child_count,
        });
        first_child += child_count;
    }
    DirTree {
        root,
        nodes,
        bridge_nodes,
    }
}

/// Real filesystem forest of readable walked directories, with Euler tour intervals.
struct RealForest {
    parent: Vec<Option<NodeId>>,
    tin: Vec<u32>,
    tout: Vec<u32>,
    tree_size: Vec<u64>,
}

impl RealForest {
    fn build(dirs: &[WalkedDir]) -> Self {
        let len = dirs.len();
        let mut parent = vec![None; len];
        let mut child_counts = vec![0u32; len];
        for (id, dir) in dirs.iter().enumerate().skip(1) {
            if dir.own_size.is_none() {
                continue;
            }
            let p = dir.parent as usize;
            if is_readable(p, dirs) {
                parent[id] = Some(dir.parent);
                child_counts[p] += 1;
            }
        }

        let (offsets, children) = build_csr(len, &child_counts, |id| parent[id]);

        let mut tin = vec![0u32; len];
        let mut tout = vec![0u32; len];
        let mut tree_size = vec![0u64; len];
        let mut timer: u32 = 0;
        let mut stack: Vec<(NodeId, bool)> = Vec::new();

        for (id, p) in parent.iter().enumerate() {
            if !is_readable(id, dirs) || p.is_some() {
                continue;
            }
            stack.push((id as NodeId, true));
            while let Some((u, entering)) = stack.pop() {
                let u_idx = u as usize;
                let range = offsets[u_idx] as usize..offsets[u_idx + 1] as usize;
                if entering {
                    tin[u_idx] = timer;
                    timer += 1;
                    stack.push((u, false));
                    for &child in &children[range] {
                        stack.push((child, true));
                    }
                } else {
                    let mut sum = dirs[u_idx].own_size.unwrap_or(0);
                    for &child in &children[range] {
                        sum = sum.saturating_add(tree_size[child as usize]);
                    }
                    tree_size[u_idx] = sum;
                    tout[u_idx] = timer;
                }
            }
        }

        Self {
            parent,
            tin,
            tout,
            tree_size,
        }
    }
}

fn is_readable(id: usize, dirs: &[WalkedDir]) -> bool {
    id == 0 || dirs[id].own_size.is_some()
}

/// Returns whether `ancestor` is `node` or a filesystem ancestor of `node`.
///
/// Relies on every directory having `parent < id`, which guarantees termination.
fn is_fs_ancestor(dirs: &[WalkedDir], ancestor: NodeId, mut node: NodeId) -> bool {
    loop {
        if node == ancestor {
            return true;
        }
        if node == 0 {
            return false;
        }
        node = dirs[node as usize].parent;
    }
}

/// Computes each readable directory's recursive size across both real subtrees and symlinks.
fn compute_symlink_totals(
    dirs: &[WalkedDir],
    forest: &RealForest,
    symlink_edges: &[(NodeId, NodeId)],
) -> Vec<u64> {
    let mut edges: Vec<(u32, NodeId)> = Vec::new();
    let mut affected = vec![false; dirs.len()];

    for &(from, to) in symlink_edges {
        let from_idx = from as usize;
        let to_idx = to as usize;
        if to == 0 || from_idx >= dirs.len() || to_idx >= dirs.len() {
            continue;
        }
        if !is_readable(from_idx, dirs) || dirs[to_idx].own_size.is_none() {
            continue;
        }
        // Skip links back to a directory itself or its filesystem ancestors
        if is_fs_ancestor(dirs, to, from) {
            continue;
        }
        edges.push((forest.tin[from_idx], to));
        let mut cur = Some(from);
        while let Some(c) = cur {
            let c_idx = c as usize;
            if affected[c_idx] {
                break;
            }
            affected[c_idx] = true;
            cur = forest.parent[c_idx];
        }
    }

    let mut totals = forest.tree_size.clone();
    if edges.is_empty() {
        return totals;
    }
    edges.sort_unstable();
    edges.dedup();

    let mut visited: HashSet<NodeId> = HashSet::new();
    let mut worklist: Vec<NodeId> = Vec::new();
    let mut intervals: Vec<(u32, u32, u64)> = Vec::new();

    for (v, is_affected) in affected.into_iter().enumerate() {
        if !is_affected {
            continue;
        }
        visited.clear();
        worklist.clear();
        intervals.clear();

        let v_id = v as NodeId;
        visited.insert(v_id);
        worklist.push(v_id);

        while let Some(w) = worklist.pop() {
            let w_idx = w as usize;
            let lo = forest.tin[w_idx];
            let hi = forest.tout[w_idx];
            intervals.push((lo, hi, forest.tree_size[w_idx]));

            let start = edges.partition_point(|&(tin_u, _)| tin_u < lo);
            let end = edges.partition_point(|&(tin_u, _)| tin_u < hi);
            for &(_, target) in &edges[start..end] {
                if visited.insert(target) {
                    worklist.push(target);
                }
            }
        }

        intervals.sort_unstable_by_key(|&(lo, _, _)| lo);
        let mut sum = 0u64;
        let mut covered_end = 0u32;
        for &(lo, hi, size) in &intervals {
            if hi <= covered_end {
                continue;
            }
            debug_assert!(lo >= covered_end);
            sum = sum.saturating_add(size);
            covered_end = hi;
        }
        totals[v] = sum;
    }

    totals
}

/// Builds a compressed-sparse-row child table from `parent_of(id)` for `id in 1..len`.
fn build_csr(
    len: usize,
    child_counts: &[u32],
    parent_of: impl Fn(usize) -> Option<NodeId>,
) -> (Vec<u32>, Vec<NodeId>) {
    let mut offsets = Vec::with_capacity(len + 1);
    let mut offset: u32 = 0;
    for &count in child_counts {
        offsets.push(offset);
        offset += count;
    }
    offsets.push(offset);

    let mut next = offsets.clone();
    let mut ids = vec![0 as NodeId; offset as usize];
    for id in 1..len {
        if let Some(parent) = parent_of(id) {
            let slot = &mut next[parent as usize];
            ids[*slot as usize] = id as NodeId;
            *slot += 1;
        }
    }
    (offsets, ids)
}

fn validate_bridge_nodes(bridge_nodes: &[NodeId], node_count: usize) -> Result {
    let mut prev: Option<NodeId> = None;
    for &id in bridge_nodes {
        if id == 0 || (id as usize) >= node_count {
            bail!("bridge directory id {id} out of range");
        }
        if let Some(p) = prev
            && id <= p
        {
            bail!("bridge directory ids are not sorted");
        }
        prev = Some(id);
    }
    Ok(())
}

/// Returns the recursive size of each directory and its number of readable subdirectories.
///
/// Fails unless every parent has a lower id than its children, which the other build steps
/// rely on to index safely. Walk ids grow from parent to child, so going down the ids adds
/// each directory to its parent after all of its own subdirectories.
fn sum_into_parents(dirs: &[WalkedDir]) -> Result<(Vec<u64>, Vec<u32>)> {
    let mut totals: Vec<u64> = dirs.iter().map(|dir| dir.own_size.unwrap_or(0)).collect();
    let mut child_counts = vec![0u32; dirs.len()];
    for id in (1..dirs.len()).rev() {
        let parent = dirs[id].parent as usize;
        if parent >= id {
            bail!("directory {id} was found before its parent {parent}");
        }
        if dirs[id].own_size.is_some() {
            totals[parent] = totals[parent].saturating_add(totals[id]);
            child_counts[parent] += 1;
        }
    }
    Ok((totals, child_counts))
}

/// Readable subdirectories of every directory, each group sorted by name, in one array.
struct Children {
    /// Start of each directory's group in `ids`, then the end of the last group.
    offsets: Vec<u32>,
    ids: Vec<NodeId>,
}

impl Children {
    /// Groups kept directories by parent, sorting each sibling group by name.
    fn group(dirs: &[WalkedDir], child_counts: &[u32], keep: impl Fn(usize) -> bool) -> Self {
        let (offsets, ids) = build_csr(dirs.len(), child_counts, |id| {
            keep(id).then_some(dirs[id].parent)
        });
        let mut children = Self { offsets, ids };
        for parent in 0..dirs.len() {
            let range = children.range(parent);
            children.ids[range].sort_unstable_by(|a, b| {
                let a = dirs[*a as usize].name.as_encoded_bytes();
                a.cmp(dirs[*b as usize].name.as_encoded_bytes())
            });
        }
        children
    }

    fn range(&self, id: usize) -> std::ops::Range<usize> {
        self.offsets[id] as usize..self.offsets[id + 1] as usize
    }

    /// Returns the ids reachable from the root, breadth-first: the root, then the children
    /// of each node in turn.
    fn breadth_first(&self) -> Vec<NodeId> {
        let mut order: Vec<NodeId> = Vec::with_capacity(self.ids.len() + 1);
        order.push(0);
        let mut i = 0;
        while let Some(&id) = order.get(i) {
            order.extend_from_slice(&self.ids[self.range(id as usize)]);
            i += 1;
        }
        order
    }
}

fn is_sorted_by_name(nodes: &[Node]) -> bool {
    nodes
        .windows(2)
        .all(|pair| pair[0].name.as_encoded_bytes() < pair[1].name.as_encoded_bytes())
}

fn to_node_id(i: usize) -> Result<NodeId> {
    NodeId::try_from(i).map_err(|_| anyhow!("more than {} directories", NodeId::MAX))
}

/// Size trees of all the root directories.
#[derive(Default)]
pub(crate) struct SizeIndex {
    trees: Vec<DirTree>,
}

impl SizeIndex {
    pub(super) fn new(trees: Vec<DirTree>) -> Self {
        Self { trees }
    }

    pub(super) fn trees(&self) -> &[DirTree] {
        &self.trees
    }

    /// Returns the tree and node of the canonical directory `dir`.
    pub(super) fn find(&self, dir: &Path) -> Option<(&DirTree, NodeId)> {
        self.trees
            .iter()
            .find_map(|tree| Some((tree, tree.find(dir)?)))
    }

    /// Returns the size of the canonical directory `dir`, `None` for a root.
    pub(super) fn size(&self, dir: &Path) -> Option<u64> {
        let (tree, node) = self.find(dir)?;
        tree.size(node)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.trees.iter().all(|tree| tree.len() == 0)
    }

    /// Returns the number of directories below the roots.
    pub(super) fn len(&self) -> usize {
        self.trees.iter().map(DirTree::len).sum()
    }
}

/// Random walks for property tests: each directory's parent, name and own size.
#[cfg(test)]
pub(super) mod arbitrary {
    use super::*;
    use proptest::prelude::*;

    /// Up to `max` directories; a parent always has a lower id, as the walk guarantees.
    /// `None` sizes are directories that couldn't be read.
    pub(in crate::directory_listing::sizes) fn walk(
        max: usize,
    ) -> impl Strategy<Value = Vec<WalkedDir>> {
        proptest::collection::vec((any::<prop::sample::Index>(), any::<Option<u16>>()), 0..max)
            .prop_map(|dirs| {
                let root = WalkedDir {
                    parent: 0,
                    name: Box::default(),
                    own_size: Some(1),
                };
                std::iter::once(root)
                    .chain(dirs.into_iter().enumerate().map(|(i, (parent, size))| {
                        WalkedDir {
                            parent: parent.index(i + 1) as NodeId,
                            // Names are unique, like entries of one directory
                            name: OsStr::new(&format!("d{}", i + 1)).into(),
                            own_size: size.map(u64::from),
                        }
                    }))
                    .collect()
            })
    }

    /// Returns the path of `id` below `root` and its expected size, `None` when it or an
    /// ancestor couldn't be read, computed independently from `build`.
    pub(in crate::directory_listing::sizes) fn expected(
        root: &Path,
        dirs: &[WalkedDir],
        id: usize,
    ) -> Option<(PathBuf, u64)> {
        let mut names = Vec::new();
        let mut at = id;
        while at != 0 {
            dirs[at].own_size?;
            names.push(&dirs[at].name);
            at = dirs[at].parent as usize;
        }
        let path = names
            .iter()
            .rev()
            .fold(root.to_path_buf(), |path, name| path.join::<&OsStr>(name));
        let size = (id..dirs.len())
            .filter(|&other| is_readable_below(dirs, other, id))
            .map(|other| dirs[other].own_size.unwrap_or(0))
            .sum();
        Some((path, size))
    }

    fn is_readable_below(dirs: &[WalkedDir], mut id: usize, ancestor: usize) -> bool {
        loop {
            if dirs[id].own_size.is_none() {
                return false;
            }
            if id == ancestor {
                return true;
            }
            if id == 0 {
                return false;
            }
            id = dirs[id].parent as usize;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn dir_tree_matches_brute_force_sizes(dirs in arbitrary::walk(200)) {
            let root = Path::new("/r");
            let expected: Vec<_> = (1..dirs.len())
                .map(|id| arbitrary::expected(root, &dirs, id))
                .collect();
            let readable = expected.iter().flatten().count();
            let tree = build(root.to_path_buf(), dirs).unwrap();

            prop_assert_eq!(tree.len(), readable);
            for (path, size) in expected.into_iter().flatten() {
                let node = tree.find(&path);
                prop_assert!(node.is_some(), "{} not found", path.display());
                prop_assert_eq!(tree.size(node.unwrap()), Some(size));
            }
        }

        #[test]
        fn dir_tree_with_symlinks_matches_brute_force_reachability(
            dirs in arbitrary::walk(60),
            raw_edges in proptest::collection::vec((any::<prop::sample::Index>(), any::<prop::sample::Index>()), 0..40),
        ) {
            let root = PathBuf::from("/r");
            let mut paths: Vec<PathBuf> = vec![root.clone()];
            for id in 1..dirs.len() {
                let p = paths[dirs[id].parent as usize].join(&*dirs[id].name);
                paths.push(p);
            }
            let edges: Vec<(NodeId, NodeId)> = raw_edges
                .into_iter()
                .map(|(a, b)| (a.index(dirs.len()) as NodeId, b.index(dirs.len()) as NodeId))
                .collect();

            let is_readable_id = |id: usize| id == 0 || dirs[id].own_size.is_some();
            let mut adj: Vec<Vec<usize>> = vec![Vec::new(); dirs.len()];
            for (id, dir) in dirs.iter().enumerate().skip(1) {
                let parent = dir.parent as usize;
                if is_readable_id(id) && is_readable_id(parent) {
                    adj[parent].push(id);
                }
            }
            for &(from, to) in &edges {
                let from = from as usize;
                let to = to as usize;
                if to != 0
                    && is_readable_id(from)
                    && is_readable_id(to)
                    && !paths[from].starts_with(&paths[to])
                {
                    adj[from].push(to);
                }
            }

            let own_sizes: Vec<Option<u64>> = dirs.iter().map(|d| d.own_size).collect();
            let tree = build_with_symlinks(root.clone(), dirs, &edges).unwrap();
            let readable_count = own_sizes.iter().skip(1).filter(|s| s.is_some()).count();
            prop_assert_eq!(tree.len(), readable_count);

            for (id, own_size) in own_sizes.iter().enumerate().skip(1) {
                let found = tree.find(&paths[id]).and_then(|n| tree.size(n));
                if own_size.is_none() {
                    prop_assert_eq!(found, None, "{} is unreadable", paths[id].display());
                    continue;
                }
                let mut seen = vec![false; own_sizes.len()];
                let mut stack = vec![id];
                seen[id] = true;
                let mut expected_size = 0u64;
                while let Some(u) = stack.pop() {
                    expected_size = expected_size.saturating_add(own_sizes[u].unwrap_or(0));
                    for &next in &adj[u] {
                        if !seen[next] {
                            seen[next] = true;
                            stack.push(next);
                        }
                    }
                }
                prop_assert_eq!(found, Some(expected_size), "{}", paths[id].display());
            }
        }
    }

    fn walked(parent: NodeId, name: &str, own_size: Option<u64>) -> WalkedDir {
        WalkedDir {
            parent,
            name: OsStr::new(name).into(),
            own_size,
        }
    }

    /// `/r` with `b` (`b/x`, `b/y`), `a` and an unreadable `c`, found out of name order.
    fn sample() -> DirTree {
        build(
            PathBuf::from("/r"),
            vec![
                walked(0, "", Some(1)),
                walked(0, "b", Some(10)),
                walked(0, "a", Some(100)),
                walked(0, "c", None),
                walked(1, "y", Some(1000)),
                walked(1, "x", Some(10000)),
            ],
        )
        .unwrap()
    }

    #[test]
    fn dir_tree_totals_children_and_skips_unreadable() {
        let tree = sample();
        assert_eq!(
            tree.size(tree.find(Path::new("/r/b")).unwrap()),
            Some(11010)
        );
        assert_eq!(tree.size(tree.find(Path::new("/r/a")).unwrap()), Some(100));
        assert_eq!(
            tree.size(tree.find(Path::new("/r/b/x")).unwrap()),
            Some(10000)
        );
        assert_eq!(tree.find(Path::new("/r/c")), None);
        assert_eq!(tree.len(), 4);
    }

    #[test]
    fn dir_tree_root_size_is_hidden() {
        let tree = sample();
        assert_eq!(tree.find(Path::new("/r")), Some(0));
        assert_eq!(tree.size(0), None);
        assert_eq!(tree.nodes()[0].size, 11111);
    }

    #[test]
    fn dir_tree_find_outside_or_missing_is_none() {
        let tree = sample();
        assert_eq!(tree.find(Path::new("/other/b")), None);
        assert_eq!(tree.find(Path::new("/r/b/z")), None);
        assert_eq!(tree.find(Path::new("/r/b/../a")), None);
    }

    #[test]
    fn dir_tree_nodes_are_breadth_first_and_sorted() {
        let tree = sample();
        let names: Vec<_> = tree
            .nodes()
            .iter()
            .map(|node| node.name.to_str().unwrap())
            .collect();
        assert_eq!(names, ["", "a", "b", "x", "y"]);
    }

    #[test]
    fn dir_tree_child_found_before_parent_fails() {
        let dirs = vec![
            walked(0, "", Some(0)),
            walked(2, "a", Some(0)),
            walked(0, "b", Some(0)),
        ];
        assert!(build(PathBuf::from("/r"), dirs).is_err());
    }

    fn node(name: &str, child_count: u32) -> Node {
        Node {
            name: OsStr::new(name).into(),
            size: 0,
            first_child: 0,
            child_count,
        }
    }

    #[test]
    fn dir_tree_from_breadth_first_round_trips() {
        let tree = sample();
        let nodes = tree
            .nodes()
            .iter()
            .map(|n| Node {
                name: n.name.clone(),
                size: n.size,
                first_child: 0,
                child_count: n.child_count,
            })
            .collect();
        let rebuilt = DirTree::from_breadth_first(PathBuf::from("/r"), nodes, Vec::new()).unwrap();
        let b = rebuilt.find(Path::new("/r/b/y")).unwrap();
        assert_eq!(rebuilt.size(b), Some(1000));
    }

    #[test]
    fn dir_tree_handles_very_deep_and_large_trees_with_symlinks() {
        // 5,000-level deep chain plus a 5,000-node hidden subtree linked from the bottom,
        // exercising iterative Euler tour, ancestor checks, and BFS without stack overflow.
        let depth: u32 = 5_000;
        let mut dirs = Vec::with_capacity((depth as usize) * 2 + 2);
        dirs.push(walked(0, "", Some(0)));
        for i in 1..=depth {
            dirs.push(walked(i - 1, &format!("d{i}"), Some(1)));
        }
        let hidden_root = dirs.len() as NodeId;
        dirs.push(walked(0, ".hidden", None));
        let target_root = dirs.len() as NodeId;
        dirs.push(walked(hidden_root, "target", Some(10)));
        for i in 1..depth {
            dirs.push(walked(target_root + i - 1, &format!("t{i}"), Some(1)));
        }

        // Link deepest visible node to the hidden target, plus a link back to an ancestor
        let edges = [(depth, target_root), (target_root + depth - 1, 1)];
        let tree = build_with_symlinks(PathBuf::from("/r"), dirs, &edges).unwrap();

        let target_total = 10 + u64::from(depth - 1);
        // `target_root + depth - 1` links to `d1` (not its filesystem ancestor), so target
        // and visible chain mutually reach each other (each counted once).
        let combined = u64::from(depth) + target_total;
        assert_eq!(
            tree.size(tree.find(Path::new("/r/d1")).unwrap()),
            Some(combined)
        );
        assert_eq!(
            tree.size(tree.find(Path::new("/r/.hidden/target")).unwrap()),
            Some(combined)
        );
        assert_eq!(tree.size(tree.find(Path::new("/r/.hidden")).unwrap()), None);
        assert_eq!(tree.len(), (depth as usize) * 2);
    }

    #[test]
    fn dir_tree_from_breadth_first_rejects_invalid_shapes() {
        let root = || PathBuf::from("/r");
        assert!(DirTree::from_breadth_first(root(), vec![], vec![]).is_err());
        // Unsorted siblings
        let nodes = vec![node("", 2), node("b", 0), node("a", 0)];
        assert!(DirTree::from_breadth_first(root(), nodes, vec![]).is_err());
        // Duplicate siblings
        let nodes = vec![node("", 2), node("a", 0), node("a", 0)];
        assert!(DirTree::from_breadth_first(root(), nodes, vec![]).is_err());
        // More children than nodes
        let nodes = vec![node("", 3), node("a", 0)];
        assert!(DirTree::from_breadth_first(root(), nodes, vec![]).is_err());
        // A node without a parent
        let nodes = vec![node("", 1), node("a", 0), node("b", 0)];
        assert!(DirTree::from_breadth_first(root(), nodes, vec![]).is_err());
        // A child pointing back at its parent
        let nodes = vec![node("", 1), node("a", 1)];
        assert!(DirTree::from_breadth_first(root(), nodes, vec![]).is_err());
        // Invalid bridge node ids: root, out of range, unsorted, duplicate
        let valid = || vec![node("", 2), node("a", 0), node("b", 0)];
        assert!(DirTree::from_breadth_first(root(), valid(), vec![0]).is_err());
        assert!(DirTree::from_breadth_first(root(), valid(), vec![3]).is_err());
        assert!(DirTree::from_breadth_first(root(), valid(), vec![2, 1]).is_err());
        assert!(DirTree::from_breadth_first(root(), valid(), vec![1, 1]).is_err());
    }
}
