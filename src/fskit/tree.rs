/*
 * Copyright (c) 2026 Daphne Pfister
 * SPDX-License-Identifier: BSD-2-Clause
 * See LICENSE file for full license text
 */

//! The items of a mounted volume and where each one sits.
//!
//! [`crate::symlink::confine`] counts `..` steps from a link's
//! directory, so the module must know that directory's depth *as the
//! host kernel walked it* — overestimating it would let a relative
//! target climb out of the mount. Every entry therefore records its
//! parent entry and name (what this volume answered, which is what the
//! kernel saw), not a path string: a rename moves its whole subtree.
//!
//! One server node is one item, except symlinks, which are keyed by
//! (parent, name): a hard-linked symlink at two depths needs two
//! different confinements. Linux has no directory hard links, so a
//! directory has one place; a server that claims otherwise (a node that
//! would become its own ancestor) is refused, never looped on.
//!
//! `H` is the front end's handle for an entry (the `FSItem` object);
//! the tree hands back the same handle for the same item so the kernel
//! sees one vnode per file.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::proto::{FileKind, NodeId, ROOT};

/// Deepest chain the tree will walk — far beyond any real tree, it only
/// bounds the work a confused server can cause.
const MAX_DEPTH: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Node(NodeId),
    Link { parent: NodeId, name: Vec<u8> },
}

#[derive(Debug)]
struct Place {
    parent: Option<Arc<Entry>>,
    name: Vec<u8>,
}

/// One item: a server node and its place in the volume.
#[derive(Debug)]
pub struct Entry {
    pub node: NodeId,
    pub kind: FileKind,
    place: Mutex<Place>,
    /// Lookups not yet returned to the server with `Forget`.
    lookups: AtomicU64,
    /// The file id last presented for it (0 until known).
    file_id: AtomicU64,
}

/// The server sent a tree shape no filesystem has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cycle;

impl Entry {
    fn place(&self) -> MutexGuard<'_, Place> {
        self.place.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[must_use]
    pub fn parent(&self) -> Option<Arc<Entry>> {
        self.place().parent.clone()
    }

    #[must_use]
    pub fn name(&self) -> Vec<u8> {
        self.place().name.clone()
    }

    /// The components of the directory holding this entry, from the
    /// root (empty for the root and its children).
    #[must_use]
    pub fn dir_components(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut at = self.parent();
        while let Some(e) = at {
            if e.parent().is_none() {
                break; // the root has no name
            }
            out.push(e.name());
            if out.len() > MAX_DEPTH {
                break;
            }
            at = e.parent();
        }
        out.reverse();
        out
    }

    /// Whether `self` is `other` or one of its ancestors.
    fn is_ancestor_of(self: &Arc<Self>, other: &Arc<Entry>) -> bool {
        let mut at = Some(Arc::clone(other));
        let mut steps = 0;
        while let Some(e) = at {
            if Arc::ptr_eq(self, &e) || steps > MAX_DEPTH {
                return true;
            }
            steps += 1;
            at = e.parent();
        }
        false
    }

    /// The file id last presented for this entry, 0 if none yet.
    #[must_use]
    pub fn file_id(&self) -> u64 {
        self.file_id.load(Ordering::Relaxed)
    }

    pub fn set_file_id(&self, id: u64) {
        self.file_id.store(id, Ordering::Relaxed);
    }

    fn take_lookups(&self) -> u64 {
        self.lookups.swap(0, Ordering::Relaxed)
    }
}

/// Every live item of one volume.
pub struct Tree<H> {
    root: Arc<Entry>,
    items: Mutex<HashMap<Key, (Arc<Entry>, H)>>,
}

impl<H: Clone> Tree<H> {
    /// A tree holding only the root, whose handle `make` builds.
    pub fn new(root_kind: FileKind, make: impl FnOnce(&Arc<Entry>) -> H) -> Tree<H> {
        let root = Arc::new(Entry {
            node: ROOT,
            kind: root_kind,
            place: Mutex::new(Place {
                parent: None,
                name: Vec::new(),
            }),
            lookups: AtomicU64::new(0),
            file_id: AtomicU64::new(0),
        });
        let handle = make(&root);
        let mut items = HashMap::new();
        items.insert(Key::Node(ROOT), (Arc::clone(&root), handle));
        Tree {
            root,
            items: Mutex::new(items),
        }
    }

    #[must_use]
    pub fn root(&self) -> &Arc<Entry> {
        &self.root
    }

    fn items(&self) -> MutexGuard<'_, HashMap<Key, (Arc<Entry>, H)>> {
        self.items.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn key(parent: &Entry, name: &[u8], node: NodeId, kind: FileKind) -> Key {
        if kind == FileKind::Symlink {
            Key::Link {
                parent: parent.node,
                name: name.to_vec(),
            }
        } else {
            Key::Node(node)
        }
    }

    /// Record a server answer: `node` of `kind` is `name` in `parent`
    /// (a `Lookup`, `Create`, `Mkdir`, …, each of which counts one
    /// lookup). Returns the item's handle, building it with `make` the
    /// first time.
    pub fn found(
        &self,
        parent: &Arc<Entry>,
        name: &[u8],
        node: NodeId,
        kind: FileKind,
        make: impl FnOnce(&Arc<Entry>) -> H,
    ) -> Result<H, Cycle> {
        let key = Self::key(parent, name, node, kind);
        let mut items = self.items();
        if let Some((e, h)) = items.get(&key)
            && e.kind == kind
        {
            if kind == FileKind::Dir {
                if e.is_ancestor_of(parent) {
                    return Err(Cycle);
                }
                *e.place() = Place {
                    parent: Some(Arc::clone(parent)),
                    name: name.to_vec(),
                };
            }
            e.lookups.fetch_add(1, Ordering::Relaxed);
            return Ok(h.clone());
        }
        if node == ROOT {
            return Err(Cycle);
        }
        // New, or the node id now names a different kind of file (an
        // inode reused after its last forget): a fresh item.
        let e = Arc::new(Entry {
            node,
            kind,
            place: Mutex::new(Place {
                parent: Some(Arc::clone(parent)),
                name: name.to_vec(),
            }),
            lookups: AtomicU64::new(1),
            file_id: AtomicU64::new(0),
        });
        let h = make(&e);
        items.insert(key, (e, h.clone()));
        Ok(h)
    }

    /// The key `entry` is filed under now.
    fn key_of(&self, entry: &Entry) -> Key {
        let parent = entry.parent().unwrap_or_else(|| Arc::clone(&self.root));
        Self::key(&parent, &entry.name(), entry.node, entry.kind)
    }

    /// The handle of a live `entry`, counting one more lookup — for
    /// answers FSKit gets without a server round trip (the root at
    /// activation, `.`, `..`). `None` once FSKit has reclaimed it.
    pub fn handle(&self, entry: &Arc<Entry>) -> Option<H> {
        let items = self.items();
        let (e, h) = items
            .get(&self.key_of(entry))
            .filter(|(e, _)| Arc::ptr_eq(e, entry))?;
        e.lookups.fetch_add(1, Ordering::Relaxed);
        Some(h.clone())
    }

    /// The handle filed under `Key::Node(node)` — cache-invalidation
    /// events name nodes, and (like lookup) this stays a borrow:
    /// symlinks keyed by name are invisible to it.
    pub fn by_node(&self, node: NodeId) -> Option<H> {
        self.items().get(&Key::Node(node)).map(|(_, h)| h.clone())
    }

    /// FSKit is done with `entry`: drop it and return how many lookups
    /// to `Forget`.
    pub fn reclaim(&self, entry: &Arc<Entry>) -> u64 {
        if Arc::ptr_eq(entry, &self.root) {
            return 0;
        }
        let key = self.key_of(entry);
        let mut items = self.items();
        if items.get(&key).is_some_and(|(e, _)| Arc::ptr_eq(e, entry)) {
            items.remove(&key);
        }
        entry.take_lookups()
    }

    /// `entry` was renamed to `name` in `parent`.
    pub fn renamed(
        &self,
        entry: &Arc<Entry>,
        parent: &Arc<Entry>,
        name: &[u8],
    ) -> Result<(), Cycle> {
        if entry.is_ancestor_of(parent) {
            return Err(Cycle);
        }
        let mut items = self.items();
        if entry.kind == FileKind::Symlink {
            let old = self.key_of(entry);
            if items.get(&old).is_some_and(|(e, _)| Arc::ptr_eq(e, entry))
                && let Some(v) = items.remove(&old)
            {
                items.insert(Self::key(parent, name, entry.node, entry.kind), v);
            }
        }
        *entry.place() = Place {
            parent: Some(Arc::clone(parent)),
            name: name.to_vec(),
        };
        Ok(())
    }

    /// `name` was removed from `parent`: a new link created there later
    /// is a new item. Other kinds stay keyed by node (hard links).
    pub fn removed(&self, parent: &Arc<Entry>, name: &[u8]) {
        self.items().remove(&Key::Link {
            parent: parent.node,
            name: name.to_vec(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type T = Tree<u32>;

    fn tree() -> (T, std::cell::Cell<u32>) {
        (Tree::new(FileKind::Dir, |_| 0), std::cell::Cell::new(1))
    }

    fn add(
        t: &T,
        n: &std::cell::Cell<u32>,
        parent: &Arc<Entry>,
        name: &str,
        node: NodeId,
        kind: FileKind,
    ) -> (u32, Arc<Entry>) {
        let mut entry = None;
        let h = t
            .found(parent, name.as_bytes(), node, kind, |e| {
                entry = Some(Arc::clone(e));
                n.set(n.get() + 1);
                n.get()
            })
            .unwrap();
        let e = entry.unwrap_or_else(|| {
            t.items()
                .values()
                .find(|(_, x)| *x == h)
                .map(|(e, _)| Arc::clone(e))
                .unwrap()
        });
        (h, e)
    }

    fn dir(e: &Entry) -> String {
        e.dir_components()
            .iter()
            .map(|c| String::from_utf8_lossy(c).into_owned())
            .collect::<Vec<_>>()
            .join("/")
    }

    #[test]
    fn test_same_node_same_handle_and_lookups_accumulate() {
        let (t, n) = tree();
        let root = Arc::clone(t.root());
        let (a, ea) = add(&t, &n, &root, "etc", 5, FileKind::Dir);
        let (b, _) = add(&t, &n, &root, "etc", 5, FileKind::Dir);
        assert_eq!(a, b);
        assert_eq!(t.reclaim(&ea), 2);
        // After reclaim the node is a new item again.
        let (c, _) = add(&t, &n, &root, "etc", 5, FileKind::Dir);
        assert_ne!(a, c);
    }

    #[test]
    fn test_symlinks_are_per_place_and_know_their_depth() {
        let (t, n) = tree();
        let root = Arc::clone(t.root());
        let (_, a) = add(&t, &n, &root, "a", 2, FileKind::Dir);
        let (_, b) = add(&t, &n, &a, "b", 3, FileKind::Dir);
        let (deep, l1) = add(&t, &n, &b, "l", 9, FileKind::Symlink);
        let (top, l2) = add(&t, &n, &root, "l", 9, FileKind::Symlink);
        assert_ne!(
            deep, top,
            "a hard-linked symlink at two depths is two items"
        );
        assert_eq!(dir(&l1), "a/b");
        assert_eq!(dir(&l2), "");
        assert_eq!(dir(&b), "a");
    }

    #[test]
    fn test_rename_moves_the_subtree() {
        let (t, n) = tree();
        let root = Arc::clone(t.root());
        let (_, x) = add(&t, &n, &root, "x", 2, FileKind::Dir);
        let (_, y) = add(&t, &n, &x, "y", 3, FileKind::Dir);
        let (_, z) = add(&t, &n, &y, "z", 4, FileKind::Dir);
        let (h, l) = add(&t, &n, &z, "l", 5, FileKind::Symlink);
        assert_eq!(dir(&l), "x/y/z");
        // Deep to shallow: the link's depth must shrink with it.
        t.renamed(&z, &root, b"z2").unwrap();
        assert_eq!(dir(&l), "z2");
        // A renamed link keeps its handle under the new key.
        t.renamed(&l, &x, b"m").unwrap();
        assert_eq!(dir(&l), "x");
        assert_eq!(add(&t, &n, &x, "m", 5, FileKind::Symlink).0, h);
    }

    #[test]
    fn test_cycles_from_a_lying_server_are_refused() {
        let (t, n) = tree();
        let root = Arc::clone(t.root());
        let (_, a) = add(&t, &n, &root, "a", 2, FileKind::Dir);
        let (_, b) = add(&t, &n, &a, "b", 3, FileKind::Dir);
        // `a` claimed as a child of its own child.
        assert_eq!(t.found(&b, b"a", 2, FileKind::Dir, |_| 0), Err(Cycle));
        // The root claimed as a child.
        assert_eq!(t.found(&b, b"r", ROOT, FileKind::Dir, |_| 0), Err(Cycle));
        assert_eq!(t.renamed(&a, &b, b"q"), Err(Cycle));
        assert_eq!(dir(&b), "a");
    }

    #[test]
    fn test_handle_returns_live_items_and_counts_a_lookup() {
        let (t, n) = tree();
        let root = Arc::clone(t.root());
        assert_eq!(t.handle(&root), Some(0));
        let (h, a) = add(&t, &n, &root, "a", 2, FileKind::Dir);
        assert_eq!(t.handle(&a), Some(h));
        assert_eq!(t.reclaim(&a), 2);
        assert_eq!(t.handle(&a), None);
    }

    #[test]
    fn test_removed_link_name_gets_a_new_item_and_kind_change_too() {
        let (t, n) = tree();
        let root = Arc::clone(t.root());
        let (old, _) = add(&t, &n, &root, "l", 7, FileKind::Symlink);
        t.removed(&root, b"l");
        let (new, _) = add(&t, &n, &root, "l", 7, FileKind::Symlink);
        assert_ne!(old, new);
        let (f, _) = add(&t, &n, &root, "f", 8, FileKind::File);
        let (d, _) = add(&t, &n, &root, "f", 8, FileKind::Dir);
        assert_ne!(f, d);
        assert_eq!(t.reclaim(t.root()), 0);
    }
}
