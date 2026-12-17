// SPDX-License-Identifier: MIT OR Apache-2.0
// This file is part of Static Web Server.
// See https://static-web-server.net/ for more information
// Copyright (C) 2019-present Jose Quintana <joseluisq.net>

//! Recursive sizes of directories when symlinks to directories are followed.
//!
//! The size of a directory is the sum of the own sizes of the readable directories reachable
//! from it through subdirectories and symlinks, each counted once. A directory with no symlink
//! below it keeps the sum of its subtree. The others, with the ancestors of every symlink
//! target, form a graph in which every other subtree is folded into its parent as a weight.
//! Directories that reach each other share one size. A group of them with a single successor
//! adds its own weight to the successor's size, so chains cost one step each; only a group
//! with several successors searches what it reaches, which is what keeps the count exact.
//!
//! A file reached through symlinks is a node of its own, so it is counted once however many
//! links reach it. When its directory counts it too, the file moves out of the directory's
//! own size into that node, which the directory then reaches.

use std::collections::HashMap;
use std::ffi::OsStr;

use super::tree::{FileLink, NodeId, WalkedDir};
use crate::Result;

/// Marks a node or group not assigned yet.
const NONE: u32 = u32::MAX;

/// Returns the recursive size of every readable directory of `dirs`, indexed by walk id.
///
/// `links` are symlinks `(from, to)` between walk ids. A link from an unreadable directory, to
/// an unreadable directory or the root, or to the directory itself or one of its filesystem
/// ancestors is ignored, and so is a link to a file from an unreadable directory. Every parent
/// must have a lower id than its children. Unreadable directories get `0`.
pub(super) fn totals(
    dirs: &[WalkedDir],
    links: &[(NodeId, NodeId)],
    file_links: &[FileLink],
) -> Result<Vec<u64>> {
    let mut forest = Forest::new(dirs);
    let links = valid_links(dirs, links);
    let files = Files::new(dirs, file_links, &mut forest);
    // Node ids and edge offsets are `u32`, with `NONE` kept free
    let edge_count = dirs.len() + links.len() + files.edges.len();
    if dirs.len() + files.lens.len() >= NONE as usize || edge_count >= NONE as usize {
        bail!("more than {} directories and symlinks", NONE - 1);
    }
    let mut totals = forest.subtree_sizes();
    if links.is_empty() && files.edges.is_empty() {
        return Ok(totals);
    }

    let sources = links.iter().chain(&files.edges).map(|&(from, _)| from);
    let affected = forest.with_ancestors(sources);
    let relevant = forest.with_ancestors(
        links
            .iter()
            .map(|&(_, to)| to)
            .chain((0..dirs.len()).filter(|&id| affected[id])),
    );
    let graph = Graph::new(&forest, &totals, &relevant, &links, &files);
    let groups = Groups::new(&graph, (0..dirs.len()).filter(|&id| affected[id]));
    let group_totals = groups.totals(&affected);
    for (id, total) in totals.iter_mut().enumerate() {
        if affected[id] {
            *total = group_totals[groups.of[id] as usize];
        }
    }
    Ok(totals)
}

/// Keeps the links that add to a size, as `(from, to)` indexes.
fn valid_links(dirs: &[WalkedDir], links: &[(NodeId, NodeId)]) -> Vec<(usize, usize)> {
    let mut valid: Vec<(usize, usize)> = links
        .iter()
        .map(|&(from, to)| (from as usize, to as usize))
        .filter(|&(from, to)| {
            to != 0
                && from < dirs.len()
                && to < dirs.len()
                && is_readable(dirs, from)
                && dirs[to].own_size.is_some()
                && !is_fs_ancestor(dirs, to, from)
        })
        .collect();
    valid.sort_unstable();
    valid.dedup();
    valid
}

fn is_readable(dirs: &[WalkedDir], id: usize) -> bool {
    id == 0 || dirs[id].own_size.is_some()
}

/// Returns whether `ancestor` is `id` or a filesystem ancestor of `id`.
///
/// Terminates because every directory's parent has a lower id.
fn is_fs_ancestor(dirs: &[WalkedDir], ancestor: usize, mut id: usize) -> bool {
    loop {
        if id == ancestor {
            return true;
        }
        if id == 0 {
            return false;
        }
        id = dirs[id].parent as usize;
    }
}

/// Distinct target files of the symlinks to files, and the directories that reach them.
struct Files {
    lens: Vec<u64>,
    /// `(dir, file)` for every readable directory that links to `file` or counts it.
    edges: Vec<(usize, usize)>,
}

impl Files {
    /// Collects the target files, taking each one out of the own size of a directory that
    /// counts it.
    fn new(dirs: &[WalkedDir], file_links: &[FileLink], forest: &mut Forest) -> Self {
        let mut index: HashMap<(NodeId, &OsStr), usize> = HashMap::new();
        let mut lens = Vec::new();
        let mut edges = Vec::new();
        for link in file_links {
            let (from, dir) = (link.from as usize, link.dir as usize);
            if from >= dirs.len() || dir >= dirs.len() || !is_readable(dirs, from) {
                continue;
            }
            let file = *index.entry((link.dir, &link.name)).or_insert_with(|| {
                let file = lens.len();
                lens.push(link.len);
                if link.is_counted_in_dir && is_readable(dirs, dir) {
                    forest.own_size[dir] = forest.own_size[dir].saturating_sub(link.len);
                    edges.push((dir, file));
                }
                file
            });
            edges.push((from, file));
        }
        Self { lens, edges }
    }
}

/// Readable directories linked to their readable parents.
struct Forest {
    parent: Vec<Option<usize>>,
    own_size: Vec<u64>,
}

impl Forest {
    fn new(dirs: &[WalkedDir]) -> Self {
        let parent = (0..dirs.len())
            .map(|id| {
                let parent = dirs[id].parent as usize;
                (id != 0 && is_readable(dirs, id) && is_readable(dirs, parent)).then_some(parent)
            })
            .collect();
        let own_size = dirs.iter().map(|dir| dir.own_size.unwrap_or(0)).collect();
        Self { parent, own_size }
    }

    /// Returns the sum of the own sizes in the subtree of every directory.
    fn subtree_sizes(&self) -> Vec<u64> {
        let mut sizes = self.own_size.clone();
        // A parent has a lower id, so every subtree is complete before its root is added up
        for id in (1..sizes.len()).rev() {
            if let Some(parent) = self.parent[id] {
                sizes[parent] = sizes[parent].saturating_add(sizes[id]);
            }
        }
        sizes
    }

    /// Marks `ids` and their ancestors in the forest.
    fn with_ancestors(&self, ids: impl Iterator<Item = usize>) -> Vec<bool> {
        let mut marked = vec![false; self.parent.len()];
        for id in ids {
            let mut at = Some(id);
            while let Some(id) = at
                && !marked[id]
            {
                marked[id] = true;
                at = self.parent[id];
            }
        }
        marked
    }
}

/// Directed graph in compressed sparse row form.
struct Graph {
    offsets: Vec<u32>,
    edges: Vec<u32>,
    weight: Vec<u64>,
}

impl Graph {
    /// Links every relevant directory to its relevant subdirectories, its link targets and
    /// the files it reaches, which follow the directories as nodes.
    ///
    /// A relevant directory weighs its own size plus the subtrees of its other subdirectories,
    /// which hold no link and no link target; a file weighs its length.
    fn new(
        forest: &Forest,
        subtree_sizes: &[u64],
        relevant: &[bool],
        links: &[(usize, usize)],
        files: &Files,
    ) -> Self {
        let mut weight = vec![0; relevant.len()];
        let mut edges = Vec::with_capacity(links.len());
        for id in 0..relevant.len() {
            if relevant[id] {
                weight[id] = forest.own_size[id];
            }
            let Some(parent) = forest.parent[id] else {
                continue;
            };
            if relevant[id] {
                edges.push((parent, id));
            } else if relevant[parent] {
                weight[parent] = weight[parent].saturating_add(subtree_sizes[id]);
            }
        }
        edges.extend_from_slice(links);
        let dir_count = relevant.len();
        edges.extend(
            files
                .edges
                .iter()
                .map(|&(dir, file)| (dir, dir_count + file)),
        );
        weight.extend_from_slice(&files.lens);
        let (offsets, edges) = to_csr(weight.len(), &mut edges);
        Self {
            offsets,
            edges,
            weight,
        }
    }

    fn len(&self) -> usize {
        self.offsets.len() - 1
    }

    fn successors(&self, node: usize) -> &[u32] {
        &self.edges[self.offsets[node] as usize..self.offsets[node + 1] as usize]
    }
}

/// Sorts and deduplicates `edges` into offsets and targets for `len` nodes.
///
/// Callers keep `len` and the edge count below `u32::MAX`.
fn to_csr(len: usize, edges: &mut Vec<(usize, usize)>) -> (Vec<u32>, Vec<u32>) {
    edges.sort_unstable();
    edges.dedup();
    let mut offsets = vec![0u32; len + 1];
    for &(from, _) in edges.iter() {
        offsets[from + 1] += 1;
    }
    for i in 0..len {
        offsets[i + 1] += offsets[i];
    }
    let targets = edges.iter().map(|&(_, to)| to as u32).collect();
    (offsets, targets)
}

/// Strongly connected components of the graph reachable from the affected directories,
/// numbered so that every group's successors have lower numbers.
struct Groups {
    /// Group of every node, `NONE` when unreachable.
    of: Vec<u32>,
    weight: Vec<u64>,
    successors: Graph,
}

impl Groups {
    /// Finds the groups with Tarjan's algorithm, iteratively so deep trees can't overflow the
    /// stack. A group is complete only after every group it reaches, which numbers them.
    fn new(graph: &Graph, starts: impl Iterator<Item = usize>) -> Self {
        let mut search = Search::new(graph.len());
        for start in starts {
            if search.index[start] == NONE {
                search.run(graph, start);
            }
        }
        let successors = Self::condense(graph, &search.group, search.weight.len());
        Self {
            of: search.group,
            weight: search.weight,
            successors,
        }
    }

    /// Returns the graph between groups, without edges inside a group.
    fn condense(graph: &Graph, of: &[u32], count: usize) -> Graph {
        let mut edges = Vec::new();
        for node in 0..graph.len() {
            let group = of[node];
            if group == NONE {
                continue;
            }
            for &succ in graph.successors(node) {
                let succ_group = of[succ as usize];
                if succ_group != group {
                    edges.push((group as usize, succ_group as usize));
                }
            }
        }
        let (offsets, edges) = to_csr(count, &mut edges);
        Graph {
            offsets,
            edges,
            weight: Vec::new(),
        }
    }

    /// Returns the total weight each group reaches, computed only for the groups of affected
    /// directories and the groups their sizes are built from.
    fn totals(&self, affected: &[bool]) -> Vec<u64> {
        let count = self.weight.len();
        let mut needed = vec![false; count];
        for (node, &is_affected) in affected.iter().enumerate() {
            if is_affected {
                needed[self.of[node] as usize] = true;
            }
        }
        for group in (0..count).rev() {
            if let [succ] = self.successors.successors(group)
                && needed[group]
            {
                needed[*succ as usize] = true;
            }
        }

        let mut totals = vec![0u64; count];
        let mut seen = vec![NONE; count];
        let mut pending: Vec<usize> = Vec::new();
        for group in 0..count {
            if !needed[group] {
                continue;
            }
            totals[group] = match self.successors.successors(group) {
                [] => self.weight[group],
                [succ] => self.weight[group].saturating_add(totals[*succ as usize]),
                _ => self.reached_weight(group, &mut seen, &mut pending),
            };
        }
        totals
    }

    /// Sums the weights of the groups reachable from `start`, `start` included, each once.
    fn reached_weight(&self, start: usize, seen: &mut [u32], pending: &mut Vec<usize>) -> u64 {
        let stamp = start as u32;
        seen[start] = stamp;
        pending.push(start);
        let mut sum = 0u64;
        while let Some(group) = pending.pop() {
            sum = sum.saturating_add(self.weight[group]);
            for &succ in self.successors.successors(group) {
                let succ = succ as usize;
                if seen[succ] != stamp {
                    seen[succ] = stamp;
                    pending.push(succ);
                }
            }
        }
        sum
    }
}

/// State of Tarjan's strongly connected components search.
struct Search {
    group: Vec<u32>,
    weight: Vec<u64>,
    index: Vec<u32>,
    low: Vec<u32>,
    on_stack: Vec<bool>,
    stack: Vec<usize>,
    /// Nodes being visited, with the position of their next successor.
    calls: Vec<(usize, usize)>,
    next_index: u32,
}

impl Search {
    fn new(len: usize) -> Self {
        Self {
            group: vec![NONE; len],
            weight: Vec::new(),
            index: vec![NONE; len],
            low: vec![0; len],
            on_stack: vec![false; len],
            stack: Vec::new(),
            calls: Vec::new(),
            next_index: 0,
        }
    }

    fn run(&mut self, graph: &Graph, start: usize) {
        self.enter(start);
        while let Some(&mut (node, ref mut next)) = self.calls.last_mut() {
            if let Some(&succ) = graph.successors(node).get(*next) {
                *next += 1;
                let succ = succ as usize;
                if self.index[succ] == NONE {
                    self.enter(succ);
                } else if self.on_stack[succ] {
                    self.low[node] = self.low[node].min(self.index[succ]);
                }
                continue;
            }
            self.calls.pop();
            if let Some(&(caller, _)) = self.calls.last() {
                self.low[caller] = self.low[caller].min(self.low[node]);
            }
            if self.low[node] == self.index[node] {
                self.close_group(graph, node);
            }
        }
    }

    fn enter(&mut self, node: usize) {
        self.index[node] = self.next_index;
        self.low[node] = self.next_index;
        self.next_index += 1;
        self.on_stack[node] = true;
        self.stack.push(node);
        self.calls.push((node, 0));
    }

    /// Pops the group rooted at `root` off the stack.
    fn close_group(&mut self, graph: &Graph, root: usize) {
        let group = self.weight.len() as u32;
        let mut weight = 0u64;
        while let Some(member) = self.stack.pop() {
            self.on_stack[member] = false;
            self.group[member] = group;
            weight = weight.saturating_add(graph.weight[member]);
            if member == root {
                break;
            }
        }
        self.weight.push(weight);
    }
}
