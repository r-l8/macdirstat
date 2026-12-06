use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::scan::getattrlistbulk::{self, DirEntry};

/// Index path from root to a node in the tree (e.g. [2, 0, 1] = root's 3rd child → 1st child → 2nd child).
pub type TreePath = Vec<usize>;

/// Hard-linked files seen during a scan: (dev, inode) -> id, and links seen per id.
type Hardlinks = Mutex<(HashMap<(i32, u64), u32>, Vec<u32>)>;
const NO_LINK: u32 = u32::MAX;

fn raw_extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((_, ext)) if !ext.is_empty() => ext,
        _ => "",
    }
}

/// A node in the file tree. Uses compact representation (Box<str> + Box<[T]>)
/// as validated by memory benchmarks: 40 bytes/struct, ~78 bytes RSS/node.
pub struct FileNode {
    pub name: Box<str>,
    pub size: u64,
    pub is_dir: bool,
    pub children: Box<[FileNode]>,
    /// Treemap rectangle, set during layout.
    pub rect: treemap::Rect,
    /// Cached file count (1 for files, sum of children for dirs).
    pub file_count: u64,
    /// Cached directory count (0 for files, 1 + sum of children for dirs).
    pub dir_count: u64,
    /// Deleted since the baseline scan; such nodes have size/counts of 0.
    pub deleted: bool,
    /// Not present in the baseline scan (the first this session, or since the
    /// last Clear Modifications).
    pub added: bool,
    /// Bytes of deleted entries in this subtree (a deleted node's own bytes live here).
    pub deleted_size: u64,
    /// `size` / `deleted_size` in the inactive size mode (apparent vs on disk).
    pub alt_size: u64,
    pub alt_deleted_size: u64,
    /// Hardlinks id from the scan, NO_LINK if the file has a single link.
    hardlink: u32,
}

impl FileNode {
    /// Get the file extension, "(no ext)" for extensionless files (the scan's color
    /// map key), or empty string for dirs.
    pub fn extension(&self) -> &str {
        if self.is_dir {
            ""
        } else {
            match raw_extension(&self.name) {
                "" => "(no ext)",
                ext => ext,
            }
        }
    }

    /// Walk a path of child indices to reach a descendant node.
    pub fn resolve_path(&self, path: &[usize]) -> Option<&FileNode> {
        let mut node = self;
        for &idx in path {
            node = node.children.get(idx)?;
        }
        Some(node)
    }

    /// Treemap weight: live plus deleted bytes.
    pub fn weight(&self) -> u64 {
        self.size + self.deleted_size
    }

    /// Mark this subtree deleted, moving its live bytes into `deleted_size`.
    fn mark_deleted(&mut self) {
        self.deleted = true;
        self.deleted_size += self.size;
        self.size = 0;
        self.alt_deleted_size += self.alt_size;
        self.alt_size = 0;
        self.file_count = 0;
        self.dir_count = 0;
        for child in self.children.iter_mut() {
            child.mark_deleted();
        }
    }

    fn mark_added(&mut self) {
        self.added = true;
        for child in self.children.iter_mut() {
            child.mark_added();
        }
    }
}

/// The complete scanned file tree with precomputed extension statistics.
pub struct FileTree {
    pub root: FileNode,
    pub root_path: String,
    /// Extension -> total bytes mapping, sorted by size descending.
    pub extensions: Vec<(Box<str>, u64)>,
    /// Has deleted or added entries relative to the baseline scan.
    pub modified: bool,
    /// `size` is bytes allocated on disk if true, else apparent (logical) size.
    pub on_disk: bool,
}

impl FileTree {
    /// Build a file tree by scanning the given path using getattrlistbulk.
    pub fn scan(root: &Path) -> Self {
        let links = Hardlinks::default();
        let mut root_node = build_root_node(root, &links);

        // Split each hard-linked file's bytes evenly over the links seen in this scan.
        let (_, seen) = links.into_inner().unwrap_or_else(|e| e.into_inner());
        if seen.iter().any(|&n| n > 1) {
            split_hardlinks(&mut root_node, &seen);
        }

        let mut tree = FileTree {
            root: root_node,
            root_path: root.display().to_string(),
            extensions: Vec::new(),
            modified: false,
            on_disk: true,
        };
        tree.rebuild_extensions();
        tree
    }

    /// Switch `size` between bytes on disk and apparent size, re-sorting by the new sizes.
    pub fn set_on_disk(&mut self, on_disk: bool) {
        if self.on_disk != on_disk {
            self.on_disk = on_disk;
            swap_sizes(&mut self.root);
            self.rebuild_extensions();
        }
    }

    /// Build the full filesystem path for a node identified by index path.
    pub fn build_fs_path(&self, path: &[usize]) -> Option<std::path::PathBuf> {
        let mut fs_path = std::path::PathBuf::from(&self.root_path);
        let mut node = &self.root;
        for &idx in path {
            let child = node.children.get(idx)?;
            fs_path.push(&*child.name);
            node = child;
        }
        Some(fs_path)
    }

    /// Mark the node at `path` deleted, moving its bytes to `deleted_size` on it and
    /// all ancestors. Treemap weights are unchanged, so the layout stays put.
    pub fn mark_deleted_at_path(&mut self, path: &[usize]) {
        let Some(target) = self.root.resolve_path(path) else {
            return;
        };
        let (size, alt, files, dirs) =
            (target.size, target.alt_size, target.file_count, target.dir_count);
        let mut node = &mut self.root;
        for &idx in path {
            node.size = node.size.saturating_sub(size);
            node.deleted_size += size;
            node.alt_size = node.alt_size.saturating_sub(alt);
            node.alt_deleted_size += alt;
            node.file_count = node.file_count.saturating_sub(files);
            node.dir_count = node.dir_count.saturating_sub(dirs);
            node = &mut node.children[idx];
        }
        node.mark_deleted();
        self.modified = true;
    }

    /// Diff against `prev` (same root): entries of `prev` missing here become deleted
    /// nodes, and entries missing from `prev` are marked added.
    pub fn merge_prev(&mut self, prev: FileTree) {
        self.modified = merge_prev(&mut self.root, prev.root);
    }

    /// Recount extension statistics over live (non-deleted) files.
    pub fn rebuild_extensions(&mut self) {
        let mut ext_map: HashMap<Box<str>, u64> = HashMap::new();
        collect_extensions(&self.root, &mut ext_map);
        let mut extensions: Vec<(Box<str>, u64)> = ext_map.into_iter().collect();
        extensions.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        self.extensions = extensions;
    }

    /// Drop deleted entries and clear added marks, making this tree the new baseline.
    pub fn clear_modifications(&mut self) {
        clear_modifications(&mut self.root);
        self.modified = false;
    }
}

/// Match `prev`'s children to `node`'s by name. Unmatched old ones become deleted
/// children (unless they were themselves added after the baseline); unmatched new
/// ones are marked added. Returns whether anything is deleted or added.
fn merge_prev(node: &mut FileNode, prev: FileNode) -> bool {
    let mut children = std::mem::take(&mut node.children).into_vec();
    let mut matched = vec![false; children.len()];
    let mut modified = false;
    let matches: Vec<Option<usize>> = {
        let index: HashMap<&str, usize> = children
            .iter()
            .enumerate()
            .map(|(i, c)| (&*c.name, i))
            .collect();
        prev.children
            .iter()
            .map(|p| index.get(&*p.name).copied())
            .collect()
    };
    for (mut old, m) in prev.children.into_vec().into_iter().zip(matches) {
        match m {
            Some(i) => {
                matched[i] = true;
                let child = &mut children[i];
                if old.added {
                    child.mark_added();
                    modified = true;
                } else if child.is_dir && old.is_dir {
                    modified |= merge_prev(child, old);
                }
            }
            None if old.added => {}
            None => {
                old.mark_deleted();
                children.push(old);
                modified = true;
            }
        }
    }
    // `matched` covers only this scan's children, not the deleted ones pushed above.
    for (child, &m) in children.iter_mut().zip(&matched) {
        if !m {
            child.mark_added();
            modified = true;
        }
    }
    node.deleted_size = children.iter().map(|c| c.deleted_size).sum();
    node.alt_deleted_size = children.iter().map(|c| c.alt_deleted_size).sum();
    children.sort_unstable_by(|a, b| b.weight().cmp(&a.weight()));
    node.children = children.into();
    modified
}

fn collect_extensions(node: &FileNode, map: &mut HashMap<Box<str>, u64>) {
    if node.deleted {
        return;
    }
    if !node.is_dir {
        *map.entry(node.extension().into()).or_default() += node.size;
    }
    for child in node.children.iter() {
        collect_extensions(child, map);
    }
}

fn clear_modifications(node: &mut FileNode) {
    node.added = false;
    node.deleted_size = 0;
    node.alt_deleted_size = 0;
    let mut children = std::mem::take(&mut node.children).into_vec();
    children.retain(|c| !c.deleted);
    for child in children.iter_mut() {
        clear_modifications(child);
    }
    children.sort_unstable_by(|a, b| b.size.cmp(&a.size));
    node.children = children.into();
}

fn build_root_node(path: &Path, links: &Hardlinks) -> FileNode {
    let fd = getattrlistbulk::open_dir(path);
    if fd < 0 {
        eprintln!(
            "Warning: could not open directory {:?} (permission denied or not found)",
            path
        );
    }
    let name: Box<str> = path.display().to_string().into();
    let node = build_node_fd(fd, name, &firmlink_skips(path), links);
    getattrlistbulk::close_dir(fd);
    node
}

/// Data-volume aliases of firmlinked dirs whose firmlink source is also under `root`,
/// relative to `root`. Skipping them avoids counting e.g. /Users twice when scanning /.
fn firmlink_skips(root: &Path) -> Vec<PathBuf> {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let table = std::fs::read_to_string("/usr/share/firmlinks").unwrap_or_default();
    table
        .lines()
        .filter_map(|line| {
            let (src, target) = line.split_once('\t')?;
            if !Path::new(src).starts_with(&root) {
                return None;
            }
            let data = Path::new("/System/Volumes/Data").join(target);
            data.strip_prefix(&root).ok().map(Path::to_path_buf)
        })
        .collect()
}

/// Build a FileNode from an already-opened directory fd.
/// `node_name` is the display name for this node; `skips` are paths relative to it to omit.
/// Sizes start in on-disk mode: `size` is allocated bytes, `alt_size` apparent size.
fn build_node_fd(
    parent_fd: libc::c_int,
    node_name: Box<str>,
    skips: &[PathBuf],
    links: &Hardlinks,
) -> FileNode {
    use rayon::prelude::*;

    let entries = getattrlistbulk::scan_dir_entries_fd(parent_fd);

    // Separate files and directories
    let mut file_nodes: Vec<FileNode> = Vec::new();
    let mut dir_names: Vec<&DirEntry> = Vec::new();
    let mut total_size: u64 = 0;
    let mut total_alt: u64 = 0;
    let mut total_file_count: u64 = 0;

    for entry in &entries {
        if entry.is_dir {
            if !skips.iter().any(|s| s == Path::new(&*entry.name)) {
                dir_names.push(entry);
            }
        } else {
            total_size += entry.alloc_size;
            total_alt += entry.file_size;
            total_file_count += 1;
            let hardlink = entry.hardlink.map_or(NO_LINK, |key| {
                let mut guard = links.lock().unwrap_or_else(|e| e.into_inner());
                let (ids, seen) = &mut *guard;
                let id = *ids.entry(key).or_insert_with(|| {
                    seen.push(0);
                    (seen.len() - 1) as u32
                });
                seen[id as usize] += 1;
                id
            });
            file_nodes.push(FileNode {
                name: entry.name.clone(),
                size: entry.alloc_size,
                alt_size: entry.file_size,
                alt_deleted_size: 0,
                hardlink,
                is_dir: false,
                children: Box::new([]),
                rect: treemap::Rect::new(),
                file_count: 1,
                dir_count: 0,
                deleted: false,
                added: false,
                deleted_size: 0,
            });
        }
    }

    // Recurse into subdirectories — use openat() relative to parent fd
    let build_child = |entry: &&DirEntry| -> FileNode {
        let child_skips: Vec<PathBuf> = skips
            .iter()
            .filter_map(|s| s.strip_prefix(&*entry.name).ok().map(Path::to_path_buf))
            .collect();
        let child_fd = getattrlistbulk::openat_dir(parent_fd, &entry.name);
        let node = build_node_fd(child_fd, entry.name.clone(), &child_skips, links);
        getattrlistbulk::close_dir(child_fd);
        node
    };

    let dir_nodes: Vec<FileNode> = if dir_names.len() >= 2 {
        dir_names.par_iter().map(build_child).collect()
    } else {
        dir_names.iter().map(build_child).collect()
    };

    let mut total_dir_count: u64 = 0;
    for child in &dir_nodes {
        total_size += child.size;
        total_alt += child.alt_size;
        total_file_count += child.file_count;
        total_dir_count += child.dir_count;
    }

    let mut children: Vec<FileNode> = Vec::with_capacity(file_nodes.len() + dir_nodes.len());
    children.extend(file_nodes);
    children.extend(dir_nodes);

    children.sort_unstable_by(|a, b| b.size.cmp(&a.size));

    FileNode {
        name: node_name,
        size: total_size,
        is_dir: true,
        children: children.into(),
        rect: treemap::Rect::new(),
        file_count: total_file_count,
        dir_count: total_dir_count + 1,
        deleted: false,
        added: false,
        deleted_size: 0,
        alt_size: total_alt,
        alt_deleted_size: 0,
        hardlink: NO_LINK,
    }
}

/// Divide hard-linked files' sizes by links seen, recomputing dir totals.
fn split_hardlinks(node: &mut FileNode, seen: &[u32]) {
    if node.hardlink != NO_LINK {
        let n = seen[node.hardlink as usize] as u64;
        node.size /= n;
        node.alt_size /= n;
    }
    if node.is_dir {
        let mut children = std::mem::take(&mut node.children).into_vec();
        node.size = 0;
        node.alt_size = 0;
        for child in children.iter_mut() {
            split_hardlinks(child, seen);
            node.size += child.size;
            node.alt_size += child.alt_size;
        }
        children.sort_unstable_by(|a, b| b.size.cmp(&a.size));
        node.children = children.into();
    }
}

/// Swap active and inactive size modes throughout the subtree, re-sorting by weight.
fn swap_sizes(node: &mut FileNode) {
    std::mem::swap(&mut node.size, &mut node.alt_size);
    std::mem::swap(&mut node.deleted_size, &mut node.alt_deleted_size);
    let mut children = std::mem::take(&mut node.children).into_vec();
    for child in children.iter_mut() {
        swap_sizes(child);
    }
    children.sort_unstable_by(|a, b| b.weight().cmp(&a.weight()));
    node.children = children.into();
}
