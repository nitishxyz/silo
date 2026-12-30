//! Large blobs as files: content of [`FILE`] bytes or more lives beside the database (`otto.db` → `otto.blobs/ab/<sha256>`)
//! instead of in its `blobs` table, which images had grown to gigabytes. Smaller content stays in the table, where it is
//! faster to read. A file is written and synced before the transaction that refers to it commits, so a reference never
//! lacks its content; a transaction that rolls back leaves at most an unused file. In-memory databases have no files.
//!
//! Content stored before (schema < 7) moves in small steps while otto runs ([`Store::move_large`]).

use crate::{Error, Result, Store, refs};
use rusqlite::{Connection, TransactionBehavior};
use std::{
    fs, io,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Content this long or longer is a file.
pub(crate) const FILE: usize = 16 << 10;
/// Schema 7: finds the table's large blobs without reading it; empty once they moved.
pub(crate) const LARGE: i64 = 7;

pub(crate) fn large_index(conn: &Connection) -> Result<()> {
    Ok(conn.execute_batch(&format!("CREATE INDEX blobs_large ON blobs(sha256) WHERE length(data)>={FILE}"))?)
}

/// Where blob `hash`'s file is; `None` for an in-memory database, or a `hash` that is none (stored text may claim any).
fn path(conn: &Connection, hash: &str) -> Option<PathBuf> {
    let db = conn.path().filter(|p| !p.is_empty())?;
    (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then(|| Path::new(db).with_extension("blobs").join(&hash[..2]).join(hash))
}

/// Stores `bytes` as blob `hash`'s file when they are large; whether they are.
pub(crate) fn put(conn: &Connection, hash: &str, bytes: &[u8]) -> io::Result<bool> {
    let Some(path) = path(conn, hash).filter(|_| bytes.len() >= FILE) else { return Ok(false) };
    if fs::metadata(&path).is_ok_and(|m| m.len() == bytes.len() as u64) {
        return Ok(true);
    }
    let dir = path.parent().unwrap_or(&path);
    if !dir.is_dir() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        for made in dir.ancestors().skip(1).take(2) {
            rustix::fs::fsync(fs::File::open(made)?)?;
        }
    }
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temporary)?;
    let written = file.write_all(bytes).and_then(|()| Ok(rustix::fs::fsync(&file)?)).and_then(|()| fs::rename(&temporary, &path));
    if let Err(error) = written {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    rustix::fs::fsync(fs::File::open(dir)?)?;
    Ok(true)
}

/// Blob `hash`'s bytes when it is a file.
pub(crate) fn get(conn: &Connection, hash: &str) -> io::Result<Option<Vec<u8>>> {
    let Some(path) = path(conn, hash) else { return Ok(None) };
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Deletes blob `hash`'s file, if it is one. Only after the transaction dropping its last reference committed.
pub(crate) fn remove(conn: &Connection, hash: &str) -> bool {
    path(conn, hash).is_some_and(|path| fs::remove_file(path).is_ok())
}

/// What a [`Store::move_large`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moved {
    /// Blobs that became files, and their bytes.
    pub blobs: usize,
    pub bytes: usize,
    /// Pages given back to the file system.
    pub pages: i64,
}

impl Store {
    /// Moves up to `budget` bytes (one blob at least) of large blobs from the database to files, else gives up to
    /// `budget` bytes of free pages back; starts nothing more after `within`. Nothing done: all moved. Each file is read back and checked before its row
    /// goes; stopped anywhere, a blob is in the table, a file or both.
    /// # Errors
    /// Returns database and file errors, or a file that doesn't read back as written; the rows then stay.
    pub fn move_large(&mut self, budget: usize, within: Duration) -> Result<Moved> {
        let start = Instant::now();
        let mut moved = Moved::default();
        if self.connection.path().is_none_or(str::is_empty) {
            return Ok(moved);
        }
        let tx = self.connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut large = tx.prepare_cached(&format!("SELECT sha256 FROM blobs INDEXED BY blobs_large WHERE length(data)>={FILE} LIMIT 256"))?;
            let hashes = large.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let mut read = tx.prepare_cached("SELECT data FROM blobs WHERE sha256=?1")?;
            let mut delete = tx.prepare_cached("DELETE FROM blobs WHERE sha256=?1")?;
            let mut last = None;
            for hash in hashes {
                let bytes: Vec<u8> = read.query_row([&hash], |r| r.get(0))?;
                put(&tx, &hash, &bytes)?;
                if refs::hash(&bytes) != hash || get(&tx, &hash)?.as_deref() != Some(&bytes[..]) {
                    return Err(Error::Io(io::Error::other(format!("blob {hash} does not read back from its file"))));
                }
                delete.execute([&hash])?;
                moved.blobs += 1;
                moved.bytes += bytes.len();
                last = path(&tx, &hash);
                if moved.bytes >= budget || start.elapsed() >= within {
                    break;
                }
            }
            // Through the drive's cache too (macOS `fsync` stops there), before the only other copy goes.
            if let Some(last) = last {
                fs::File::open(last)?.sync_all()?;
            }
        }
        tx.commit()?;
        if moved.blobs == 0 {
            let size: i64 = self.connection.pragma_query_value(None, "page_size", |r| r.get(0))?;
            moved.pages = self.free_pages(i64::try_from(budget).unwrap_or(i64::MAX) / size.max(1), within)?;
        }
        Ok(moved)
    }
}

#[cfg(test)]
#[path = "files_tests.rs"]
pub(crate) mod tests;
