use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::scan::getattrlistbulk::{self, DirEntry};

/// Index path from root to a node in the tree (e.g. [2, 0, 1] = root's 3rd child → 1st child → 2nd child).
pub type TreePath = Vec<usize>;

thread_local! {
    static LOCAL_EXT_MAP: RefCell<HashMap<Box<str>, u64>> = RefCell::new(HashMap::new());
}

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
}

impl FileTree {
    /// Build a file tree by scanning the given path using getattrlistbulk.
    pub fn scan(root: &Path) -> Self {
        let ext_map = Mutex::new(HashMap::<Box<str>, u64>::new());
        let root_node = build_root_node(root);

        // Drain the main thread's local ext map
        LOCAL_EXT_MAP.with(|m| {
            let local = m.replace(HashMap::new());
            if !local.is_empty() {
                let mut global = ext_map.lock().unwrap_or_else(|e| e.into_inner());
                for (k, v) in local {
                    *global.entry(k).or_default() += v;
                }
            }
        });

        // Drain all rayon worker thread local ext maps
        rayon::broadcast(|_| {
            LOCAL_EXT_MAP.with(|m| {
                let local = m.replace(HashMap::new());
                if !local.is_empty() {
                    let mut global = ext_map.lock().unwrap_or_else(|e| e.into_inner());
                    for (k, v) in local {
                        *global.entry(k).or_default() += v;
                    }
                }
            });
        });

        let mut extensions: Vec<(Box<str>, u64)> = ext_map
            .into_inner()
            .unwrap_or_else(|e| e.into_inner())
            .into_iter()
            .collect();
        extensions.sort_unstable_by(|a, b| b.1.cmp(&a.1));

        FileTree {
            root: root_node,
            root_path: root.display().to_string(),
            extensions,
            modified: false,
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
        let (size, files, dirs) = (target.size, target.file_count, target.dir_count);
        let mut node = &mut self.root;
        for &idx in path {
            node.size = node.size.saturating_sub(size);
            node.deleted_size += size;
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
    let mut children = std::mem::take(&mut node.children).into_vec();
    children.retain(|c| !c.deleted);
    for child in children.iter_mut() {
        clear_modifications(child);
    }
    children.sort_unstable_by(|a, b| b.size.cmp(&a.size));
    node.children = children.into();
}

fn build_root_node(path: &Path) -> FileNode {
    let fd = getattrlistbulk::open_dir(path);
    if fd < 0 {
        eprintln!(
            "Warning: could not open directory {:?} (permission denied or not found)",
            path
        );
    }
    let name: Box<str> = path.display().to_string().into();
    let node = build_node_fd(fd, name, &firmlink_skips(path));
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
fn build_node_fd(parent_fd: libc::c_int, node_name: Box<str>, skips: &[PathBuf]) -> FileNode {
    use rayon::prelude::*;

    let entries = getattrlistbulk::scan_dir_entries_fd(parent_fd);

    // Separate files and directories
    let mut file_nodes: Vec<FileNode> = Vec::new();
    let mut dir_names: Vec<&DirEntry> = Vec::new();
    let mut total_size: u64 = 0;
    let mut total_file_count: u64 = 0;

    for entry in &entries {
        if entry.is_dir {
            if !skips.iter().any(|s| s == Path::new(&*entry.name)) {
                dir_names.push(entry);
            }
        } else {
            total_size += entry.file_size;
            total_file_count += 1;
            LOCAL_EXT_MAP.with(|m| {
                let mut map = m.borrow_mut();
                let ext = raw_extension(&entry.name);
                let key: Box<str> = if ext.is_empty() {
                    "(no ext)".into()
                } else {
                    ext.into()
                };
                *map.entry(key).or_default() += entry.file_size;
            });
            file_nodes.push(FileNode {
                name: entry.name.clone(),
                size: entry.file_size,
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
        let node = build_node_fd(child_fd, entry.name.clone(), &child_skips);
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
    }
}
