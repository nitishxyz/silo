//! Lists files in parallel, `.gitignore` respected.

use super::Stop;
use ignore::{
    WalkBuilder, WalkState,
    gitignore::{Gitignore, GitignoreBuilder},
};
use std::ffi::OsStr;
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

/// Identifies one state of a file's content. The ctime can't be set back by programs, so an edit that restores the
/// size and mtime still changes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}
impl Stamp {
    pub fn of(m: &std::fs::Metadata) -> Self {
        Self { dev: m.dev(), ino: m.ino(), size: m.size(), mtime: (m.mtime(), m.mtime_nsec()), ctime: (m.ctime(), m.ctime_nsec()) }
    }
    /// Changed at or after `secs` (unix time).
    pub fn since(&self, secs: i64) -> bool {
        self.mtime.0.max(self.ctime.0) >= secs
    }
}

#[derive(Clone, Debug)]
pub(crate) struct File {
    pub path: PathBuf,
    /// With [`Filter::stat`].
    pub stamp: Option<Stamp>,
    pub modified: Option<SystemTime>,
}

/// Which files to list.
#[derive(Default)]
pub(crate) struct Filter {
    include: Vec<(globset::GlobMatcher, bool)>,
    exclude: Vec<Gitignore>,
    cwd: PathBuf,
    /// Also read each file's metadata.
    pub stat: bool,
}
impl Filter {
    /// `globs` select files (`!` excludes), `ignore` excludes files and folders. A glob without a slash matches the
    /// file name at any depth; one with a slash the path relative to the searched folder or to `cwd`.
    pub fn new(cwd: &Path, roots: &[PathBuf], globs: &[&str], ignore: &[&str]) -> Result<Self, String> {
        let mut include = Vec::new();
        let mut excluded = ignore.to_vec();
        for raw in globs {
            if raw.starts_with('!') {
                excluded.push(raw);
                continue;
            }
            let glob = raw.strip_prefix("./").unwrap_or(raw);
            let glob = if glob.ends_with('/') { format!("{glob}**") } else { glob.to_owned() };
            include.push((globset::Glob::new(&glob).map_err(|e| e.to_string())?.compile_matcher(), !glob.contains('/')));
        }
        let mut exclude = Vec::new();
        if !excluded.is_empty() {
            let mut bases: Vec<&Path> = roots.iter().map(PathBuf::as_path).chain([cwd]).collect();
            bases.sort_unstable();
            bases.dedup();
            for base in bases {
                let mut builder = GitignoreBuilder::new(base);
                for pattern in &excluded {
                    let pattern = pattern.strip_prefix('!').unwrap_or(pattern);
                    builder.add_line(None, pattern.strip_prefix("./").unwrap_or(pattern)).map_err(|e| e.to_string())?;
                }
                exclude.push(builder.build().map_err(|e| e.to_string())?);
            }
        }
        Ok(Self { include, exclude, cwd: cwd.to_owned(), stat: false })
    }
    fn excluded(&self, path: &Path, dir: bool) -> bool {
        self.exclude.iter().any(|g| path.starts_with(g.path()) && g.matched(path, dir).is_ignore())
    }
    fn included(&self, root: &Path, path: &Path) -> bool {
        self.include.is_empty()
            || self.include.iter().any(|(glob, name)| {
                if *name {
                    return path.file_name().is_some_and(|n| glob.is_match(n));
                }
                path.strip_prefix(root).is_ok_and(|p| glob.is_match(p))
                    || path.strip_prefix(&self.cwd).is_ok_and(|p| glob.is_match(p))
                    || glob.is_match(path)
            })
    }
}

#[derive(Default)]
pub(crate) struct Listing {
    /// Sorted by path, each once.
    pub files: Vec<File>,
    /// Folders that couldn't be read.
    pub errors: Vec<String>,
    /// Stopped early ([`Stop`] or the limit).
    pub cut: bool,
}

/// The files under `roots`. A root that is itself gitignored, or where the ignore rules leave nothing, is listed
/// without them: it was asked for by name.
pub(crate) fn list(roots: &[PathBuf], filter: &Filter, limit: usize, stop: &Stop) -> Listing {
    let mut out = Listing::default();
    for root in roots {
        if root.is_file() {
            let meta = std::fs::metadata(root).ok();
            out.files.push(File { path: root.clone(), stamp: meta.as_ref().map(Stamp::of), modified: meta.and_then(|m| m.modified().ok()) });
            continue;
        }
        let rules = !ignored(root);
        if walk(root, filter, rules, limit, stop, &mut out) == 0 && rules && !out.cut {
            walk(root, filter, false, limit, stop, &mut out);
        }
    }
    // As bytes, in `git ls-files` order: comparing paths by component costs more than the walk.
    out.files.sort_unstable_by(|a, b| a.path.as_os_str().cmp(b.path.as_os_str()));
    out.files.dedup_by(|a, b| a.path.as_os_str() == b.path.as_os_str());
    out
}

/// Adds the files under `root` and returns how many there were before the globs.
fn walk(root: &Path, filter: &Filter, rules: bool, limit: usize, stop: &Stop, out: &mut Listing) -> usize {
    struct Local<'a>(Vec<File>, &'a Mutex<Vec<File>>);
    impl Drop for Local<'_> {
        fn drop(&mut self) {
            self.1.lock().unwrap_or_else(std::sync::PoisonError::into_inner).append(&mut self.0);
        }
    }
    let (files, errors, seen) = (Mutex::new(Vec::new()), Mutex::new(Vec::new()), AtomicUsize::new(0));
    let cut = std::sync::atomic::AtomicBool::new(false);
    let mut builder = WalkBuilder::new(root);
    builder.standard_filters(rules).hidden(false).require_git(false).threads(super::threads());
    builder.build_parallel().run(|| {
        let mut local = Local(Vec::new(), &files);
        let (errors, seen, cut) = (&errors, &seen, &cut);
        Box::new(move |entry| {
            if stop.now() || seen.load(Ordering::Relaxed) > limit {
                cut.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    // Deleted while listing: gone is gone.
                    if e.io_error().is_none_or(|e| e.kind() != std::io::ErrorKind::NotFound) {
                        errors.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(e.to_string());
                    }
                    return WalkState::Continue;
                }
            };
            let Some(kind) = entry.file_type() else { return WalkState::Continue };
            if entry.depth() > 0 && (entry.file_name() == ".git" || filter.excluded(entry.path(), kind.is_dir())) {
                return WalkState::Skip;
            }
            if !kind.is_file() {
                return WalkState::Continue;
            }
            seen.fetch_add(1, Ordering::Relaxed);
            if filter.included(root, entry.path()) {
                let meta = if filter.stat { entry.metadata().ok() } else { None };
                local.0.push(File { stamp: meta.as_ref().map(Stamp::of), modified: meta.and_then(|m| m.modified().ok()), path: entry.into_path() });
            }
            WalkState::Continue
        })
    });
    out.files.append(&mut files.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner));
    out.errors.append(&mut errors.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner));
    out.cut |= cut.into_inner();
    seen.into_inner()
}

/// `path` relative to `root`, which it starts with. Byte-wise: this runs for every file of every search.
pub(crate) fn below<'a>(root: &Path, path: &'a Path) -> Option<&'a OsStr> {
    let rest = path.as_os_str().as_bytes().strip_prefix(root.as_os_str().as_bytes())?;
    Some(OsStr::from_bytes(rest.strip_prefix(b"/")?))
}

/// Whether the ignore files above `dir`, up to its work tree's root, exclude it.
fn ignored(dir: &Path) -> bool {
    if dir.join(".git").exists() {
        return false;
    }
    for parent in dir.ancestors().skip(1) {
        let top = parent.join(".git").exists();
        let mut names = vec![".ignore", ".gitignore"];
        if top {
            names.push(".git/info/exclude");
        }
        for name in names {
            let file = parent.join(name);
            if !file.is_file() {
                continue;
            }
            let mut builder = GitignoreBuilder::new(parent);
            builder.add(&file);
            match builder.build().map(|g| g.matched_path_or_any_parents(dir, true).map(|_| ())) {
                Ok(ignore::Match::Ignore(())) => return true,
                Ok(ignore::Match::Whitelist(())) => return false,
                _ => {}
            }
        }
        if top {
            break;
        }
    }
    false
}

/// The root of the git work tree holding `path`: the nearest folder with a `.git`, which is a file in linked work
/// trees and submodules, so each of those is its own root.
pub(crate) fn work_tree(path: &Path) -> Option<&Path> {
    path.ancestors().find(|p| p.join(".git").exists())
}
