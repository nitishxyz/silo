//! fff's bigram filter over a git work tree, kept in memory for a few recently searched roots.
//!
//! Only the filter comes from fff: its file picker, watcher, git status and frecency database are not used, because
//! a search has to see changes no watcher has reported yet. The index may skip a file only while the file's
//! [`Stamp`] is the one it was indexed with.

use super::{
    Stop,
    query::{FOLDED, Query},
    walk::{self, File, Filter, Stamp},
};
use fff_search::bigram_filter::{BigramFilter, BigramIndexBuilder};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

/// Roots kept at once; the least recently searched goes first.
const MAX_ROOTS: usize = 4;
/// An index unused this long is dropped.
pub(crate) const IDLE: Duration = Duration::from_secs(10 * 60);
/// Larger trees are searched without an index.
const MAX_FILES: usize = 100_000;
/// Smaller trees don't gain from one.
const MIN_FILES: usize = 64;
/// Larger files are always searched.
const MAX_FILE: u64 = 8 * 1024 * 1024;
/// Files changed this close to being indexed are always searched: a second write could leave the same times on a
/// file system with coarse clocks.
const SETTLED_SECS: i64 = 2;
const BUILD_LIMIT: Duration = Duration::from_secs(60);
/// The least time between two builds of one root.
const REBUILD: Duration = Duration::from_secs(30);
/// fff's cap on distinct bigrams in a filter; past it the filter would be incomplete.
const MAX_COLUMNS: u16 = 5000;
const BINARY: u32 = u32::MAX;
/// Files per filter. fff compresses filters of 512 KB (5000 bigrams by 64 files each) and more on a thread pool that
/// lives as long as the process; below that it needs no threads.
const SHARD: usize = 13 * 64;

pub(crate) struct Index {
    root: PathBuf,
    /// One for each [`SHARD`] files.
    filters: Vec<BigramFilter>,
    /// By path relative to the root: the bit in the filters ([`BINARY`]: no text) and the content it stands for.
    files: HashMap<OsString, (u32, Stamp)>,
}

/// The files of one search that can't match, by an index.
pub(crate) struct Skip {
    index: Arc<Index>,
    bits: Vec<Option<Vec<u64>>>,
}
impl Skip {
    pub fn new(index: Arc<Index>, query: &Query) -> Self {
        let bits = index.filters.iter().map(|f| query.candidates(f)).collect();
        Self { index, bits }
    }
    /// `None`: the index doesn't know this content.
    pub fn skips(&self, file: &File) -> Option<bool> {
        let (bit, stamp) = self.index.files.get(walk::below(&self.index.root, &file.path)?)?;
        if file.stamp != Some(*stamp) {
            return None;
        }
        let (shard, bit) = (*bit as usize / SHARD, *bit as usize % SHARD);
        Some(self.bits.get(shard).is_none_or(|bits| bits.as_ref().is_some_and(|bits| !BigramFilter::is_candidate(bits, bit))))
    }
}

enum State {
    Building,
    Ready(Arc<Index>),
    /// Too large or too small, or the build failed.
    Unfit,
}
struct Entry {
    state: State,
    used: Instant,
    built: Instant,
}
#[derive(Default)]
struct Cache(HashMap<PathBuf, Entry>);
impl Cache {
    fn evict(&mut self, now: Instant, idle: Duration) {
        self.0.retain(|_, e| now.saturating_duration_since(e.used) < idle);
        while self.0.len() > MAX_ROOTS {
            let Some(oldest) = self.0.iter().min_by_key(|(_, e)| e.used).map(|(p, _)| p.clone()) else { break };
            self.0.remove(&oldest);
        }
    }
}
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);
/// One build at a time.
static BUILD: Mutex<()> = Mutex::new(());

fn cache() -> MutexGuard<'static, Cache> {
    CACHE.lock().unwrap_or_else(PoisonError::into_inner)
}
/// Drops the indexes unused for `idle`.
pub(crate) fn evict(idle: Duration) {
    cache().evict(Instant::now(), idle);
}

/// The root an index for `path` would have: its git work tree, unless that is the home folder or holds it.
pub(crate) fn root_for(path: &Path) -> Option<PathBuf> {
    let root = walk::work_tree(path)?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let home = home.map(|h| std::fs::canonicalize(&h).unwrap_or(h));
    (root.parent().is_some() && !home.is_some_and(|h| h.starts_with(root))).then(|| root.to_owned())
}
pub(crate) fn get(root: &Path) -> Option<Arc<Index>> {
    let mut cache = cache();
    let entry = cache.0.get_mut(root)?;
    entry.used = Instant::now();
    match &entry.state {
        State::Ready(index) => Some(index.clone()),
        _ => None,
    }
}
/// After a search of `total` files under `root`, `unknown` of them not covered by the index: builds one in the
/// background when there is none, or when it has fallen behind.
pub(crate) fn refresh(root: &Path, total: usize, unknown: usize) {
    let now = Instant::now();
    let mut cache = cache();
    if let Some(entry) = cache.0.get_mut(root) {
        entry.used = now;
        let behind = unknown > 256 || (unknown > 32 && unknown > total / 4);
        match entry.state {
            State::Ready(_) if behind && now.duration_since(entry.built) > REBUILD => entry.built = now,
            State::Unfit if now.duration_since(entry.built) > IDLE => entry.state = State::Building,
            _ => return,
        }
    } else {
        cache.0.insert(root.to_owned(), Entry { state: State::Building, used: now, built: now });
        cache.evict(now, IDLE);
    }
    drop(cache);
    let owned = root.to_owned();
    // A plain thread, so a process that is done doesn't wait for it.
    let spawned = std::thread::Builder::new().name("otto-index".into()).spawn(move || {
        let _one = BUILD.lock().unwrap_or_else(PoisonError::into_inner);
        let index = if self::cache().0.contains_key(&owned) { build(&owned) } else { None };
        // Evicted meanwhile: dropped here.
        if let Some(entry) = self::cache().0.get_mut(&owned) {
            entry.state = index.map_or(State::Unfit, |i| State::Ready(Arc::new(i)));
            entry.built = Instant::now();
        }
    });
    if spawned.is_err() {
        self::cache().0.remove(root);
    }
}

/// How a file's head says it should be read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Text,
    Utf16,
    Binary,
}
pub(crate) const HEAD: usize = 8 * 1024;
/// As git does: binary when the first 8 KB have a NUL, except UTF-16 with a byte order mark.
pub(crate) fn kind(content: &[u8]) -> Kind {
    if content.starts_with(&[0xff, 0xfe]) || content.starts_with(&[0xfe, 0xff]) {
        Kind::Utf16
    } else if memchr::memchr(0, &content[..content.len().min(HEAD)]).is_some() {
        Kind::Binary
    } else {
        Kind::Text
    }
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

/// Reads `path` and says what it held, if it stood still meanwhile and wasn't just written.
fn settled(path: &Path, content: &mut Vec<u8>) -> Option<Stamp> {
    let now = unix_now();
    let mut file = crate::builtin::regular_open(path).ok()?;
    let before = file.metadata().ok()?;
    let stamp = Stamp::of(&before);
    if before.len() > MAX_FILE || stamp.since(now - SETTLED_SECS) {
        return None;
    }
    content.clear();
    file.by_ref().take(MAX_FILE + 1).read_to_end(content).ok()?;
    (content.len() as u64 == before.len() && Stamp::of(&file.metadata().ok()?) == stamp).then_some(stamp)
}

fn build(root: &Path) -> Option<Index> {
    let stop = Stop { cancel: Default::default(), deadline: Some(Instant::now() + BUILD_LIMIT) };
    let listing = walk::list(&[root.to_owned()], &Filter::default(), MAX_FILES, &stop);
    let files = listing.files;
    if listing.cut || files.len() < MIN_FILES || files.len() > MAX_FILES {
        return None;
    }
    let folded = FOLDED.map(|c| memchr::memmem::Finder::new(c.encode_utf8(&mut [0; 4]).as_bytes()).into_owned());
    let shards: Vec<&[File]> = files.chunks(SHARD).collect();
    let (next, failed) = (AtomicUsize::new(0), AtomicBool::new(false));
    let built = Mutex::new((Vec::with_capacity(shards.len()), HashMap::with_capacity(files.len())));
    std::thread::scope(|scope| {
        for _ in 0..super::threads().div_ceil(2).min(shards.len()) {
            scope.spawn(|| {
                let mut content = Vec::new();
                loop {
                    let shard = next.fetch_add(1, Ordering::Relaxed);
                    let Some(files) = shards.get(shard) else { break };
                    let mut known = Vec::with_capacity(files.len());
                    let (pairs, skips) = (BigramIndexBuilder::new(files.len()), BigramIndexBuilder::new(files.len()));
                    for (i, file) in files.iter().enumerate() {
                        if failed.load(Ordering::Relaxed) || stop.now() {
                            failed.store(true, Ordering::Relaxed);
                            return;
                        }
                        let Some(stamp) = settled(&file.path, &mut content) else { continue };
                        let bit = match kind(&content) {
                            Kind::Utf16 => continue,
                            Kind::Binary => BINARY,
                            Kind::Text if folded.iter().any(|f| f.find(&content).is_some()) => continue,
                            Kind::Text => {
                                pairs.add_file_content(&skips, i, &content);
                                u32::try_from(shard * SHARD + i).unwrap_or(BINARY)
                            }
                        };
                        if pairs.columns_used().max(skips.columns_used()) >= MAX_COLUMNS {
                            failed.store(true, Ordering::Relaxed);
                            return;
                        }
                        if let Some(path) = walk::below(root, &file.path) {
                            known.push((path.to_owned(), (bit, stamp)));
                        }
                    }
                    // Rare pairs are kept: they narrow a search the most, and are stored sparsely.
                    let mut filter = pairs.compress(Some(0));
                    filter.set_skip_index(skips.compress(Some(12)));
                    let mut built = built.lock().unwrap_or_else(PoisonError::into_inner);
                    built.0.push((shard, filter));
                    built.1.extend(known);
                }
            });
        }
    });
    if failed.into_inner() {
        return None;
    }
    let (mut filters, files) = built.into_inner().unwrap_or_else(PoisonError::into_inner);
    filters.sort_unstable_by_key(|(shard, _)| *shard);
    let filters: Vec<_> = filters.into_iter().map(|(_, filter)| filter).collect();
    let bytes: usize = filters.iter().map(BigramFilter::heap_bytes).sum();
    tracing::debug!(root = %root.display(), files = files.len(), bytes, "search index built");
    Some(Index { root: root.to_owned(), filters, files })
}

/// Builds the index of `root` now.
#[cfg(test)]
pub(crate) fn build_now(root: &Path) -> bool {
    let index = build(root);
    let built = index.is_some();
    let now = Instant::now();
    let state = index.map_or(State::Unfit, |i| State::Ready(Arc::new(i)));
    cache().0.insert(root.to_owned(), Entry { state, used: now, built: now });
    built
}
#[cfg(test)]
pub(crate) fn forget(root: &Path) {
    cache().0.remove(root);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn eviction_is_by_idle_time_then_by_age() {
        let now = Instant::now();
        let mut cache = Cache::default();
        for i in 0..6u64 {
            let used = now + Duration::from_secs(i);
            cache.0.insert(format!("/r{i}").into(), Entry { state: State::Unfit, used, built: now });
        }
        cache.evict(now + Duration::from_secs(6), IDLE);
        let mut left: Vec<_> = cache.0.keys().map(|p| p.display().to_string()).collect();
        left.sort();
        assert_eq!(left, ["/r2", "/r3", "/r4", "/r5"]);
        cache.evict(now + Duration::from_secs(4) + IDLE, IDLE);
        assert_eq!(cache.0.len(), 1);
    }
    #[test]
    fn roots_are_work_trees_below_home() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        assert_eq!(root_for(&root.join("a/b")), None);
        std::fs::create_dir(root.join(".git")).unwrap();
        assert_eq!(root_for(&root.join("a/b")), Some(root.clone()));
        // A linked work tree has a `.git` file.
        std::fs::write(root.join("a/.git"), "gitdir: elsewhere\n").unwrap();
        assert_eq!(root_for(&root.join("a/b")), Some(root.join("a")));
        let home = std::fs::canonicalize(std::env::var_os("HOME").unwrap()).unwrap();
        if !home.join(".git").exists() {
            assert_eq!(root_for(&home), None);
        }
    }
}
