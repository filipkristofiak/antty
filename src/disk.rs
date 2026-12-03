use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};

use crate::context::PathKind;
use crate::sessions::Msg;
use crate::snapshot;

/// Gitignore-respecting listing of one checkout: root-relative path → kind (links not followed).
pub type Listing = HashMap<PathBuf, PathKind>;

#[derive(Default)]
pub struct DiskSnapshot {
    /// Per checkout; `None` until that checkout has been walked.
    pub listings: Vec<Option<Arc<Listing>>>,
    /// Merged-view FILES disk trie, available once every checkout has been walked.
    pub(crate) merged: Option<crate::tree::Trie>,
}

impl DiskSnapshot {
    pub fn new(listings: Vec<Option<Arc<Listing>>>) -> Self {
        let merged = (listings.len() > 1 && listings.iter().all(Option::is_some))
            .then(|| crate::tree::merged_disk_trie(&listings));
        Self { listings, merged }
    }

    /// Some(listed?) once checkout `root` was walked; None before.
    pub fn listed(&self, root: usize, rel: &Path) -> Option<bool> {
        self.listings.get(root)?.as_ref().map(|listing| listing.contains_key(rel))
    }

    /// The listed kind of `rel` in checkout `root`, once walked.
    pub fn kind(&self, root: usize, rel: &Path) -> Option<PathKind> {
        self.listings.get(root)?.as_ref()?.get(rel).copied()
    }
}

fn walk(root: &Path, nested: Vec<PathBuf>) -> Listing {
    let mut listing = Listing::new();
    for entry in snapshot::project_walker(root, nested).flatten() {
        let path = entry.path();
        if path == root {
            continue;
        }
        let Ok(rel) = path.strip_prefix(root) else { continue };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let kind = match entry.file_type() {
            Some(t) if t.is_symlink() => PathKind::Symlink,
            Some(t) if t.is_dir() => PathKind::Directory,
            _ => PathKind::Regular,
        };
        listing.insert(rel.to_path_buf(), kind);
    }
    listing
}

/// List checkouts off-thread, then refresh requested checkouts in coalesced batches.
pub fn spawn_lister(roots: Vec<(PathBuf, Vec<PathBuf>)>, tx: SyncSender<Msg>) -> Sender<usize> {
    let (request_tx, request_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let count = roots.len();
        let next = AtomicUsize::new(0);
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get()).min(count);
        let mut listings = vec![None; count];
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    let roots = &roots;
                    let next = &next;
                    scope.spawn(move || {
                        let mut walked = Vec::new();
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            let Some((root, nested)) = roots.get(i) else { break };
                            walked.push((i, walk(root, nested.clone())));
                        }
                        walked
                    })
                })
                .collect();
            for handle in handles {
                for (i, listing) in handle.join().expect("disk listing worker panicked") {
                    listings[i] = Some(Arc::new(listing));
                }
            }
        });
        let snapshot = Box::new(DiskSnapshot::new(listings.clone()));
        if tx.send(Msg::Disk { snapshot, walked: (0..count).collect() }).is_err() {
            return;
        }
        while let Ok(first) = request_rx.recv() {
            let batch: BTreeSet<usize> = std::iter::once(first).chain(request_rx.try_iter()).collect();
            for &i in &batch {
                let (root, nested) = &roots[i];
                let listing = walk(root, nested.clone());
                listings[i] = Some(Arc::new(listing));
            }
            let snapshot = Box::new(DiskSnapshot::new(listings.clone()));
            if tx.send(Msg::Disk { snapshot, walked: batch.into_iter().collect() }).is_err() {
                return;
            }
        }
    });
    request_tx
}

/// Populate cached disk listings synchronously, for callers that build a model without the background lister.
pub fn list_now(model: &mut crate::model::Model) {
    let listings = model
        .roots
        .iter()
        .enumerate()
        .map(|(i, root)| Some(Arc::new(walk(&root.path, model.nested_roots(i)))))
        .collect();
    model.disk = DiskSnapshot::new(listings);
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn walk_excludes_nested_checkout() {
        let base = std::env::temp_dir().join(format!("antty-disk-test-nested-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let outer = base.join("outer");
        let nested = outer.join("nested");
        fs::create_dir_all(outer.join("src")).unwrap();
        fs::create_dir_all(nested.join("src")).unwrap();
        fs::write(outer.join("src/a.rs"), "outer").unwrap();
        fs::write(nested.join("src/a.rs"), "inner").unwrap();

        let listing = walk(&outer, vec![nested]);
        assert_eq!(listing.get(Path::new("src")), Some(&PathKind::Directory));
        assert_eq!(listing.get(Path::new("src/a.rs")), Some(&PathKind::Regular));
        assert!(!listing.keys().any(|path| path.starts_with("nested")));

        fs::remove_dir_all(base).unwrap();
    }
}
