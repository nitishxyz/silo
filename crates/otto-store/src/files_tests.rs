use super::*;
use crate::{EventRecord, Item, Projection, tests::session};
use serde_json::json;

/// The blob files of the database at `path`.
pub(crate) fn files(path: &Path) -> Vec<PathBuf> {
    let list = |dir: PathBuf| fs::read_dir(dir).into_iter().flatten().map(|e| e.unwrap().path());
    list(path.with_extension("blobs")).flat_map(list).collect()
}
fn rows(store: &Store) -> i64 {
    store.connection.query_row("SELECT count(*) FROM blobs", [], |r| r.get(0)).unwrap()
}
fn put_item(store: &mut Store, id: &str, item: &Item) {
    let event = EventRecord { turn: 1, step: 1, kind: "item.done".into(), payload: json!({ "item": item }) };
    store.append(id, event, Projection::PutItem(item.clone())).unwrap();
}

#[test]
fn large_content_is_a_file_and_small_content_a_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("otto.db");
    let mut store = Store::open(&path).unwrap();
    let id = session(&mut store);
    let (large, small) = (Item::user_text("l", "x".repeat(FILE)), Item::user_text("s", "y".repeat(FILE - 1)));
    put_item(&mut store, &id, &large);
    put_item(&mut store, &id, &small);
    assert_eq!((files(&path).len(), rows(&store)), (1, 1));
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.items(&id).unwrap(), [large, small]);
    assert!(!serde_json::to_string(&store.events_since(&id, 0, 10).unwrap()).unwrap().contains("$otto"));
}

#[test]
fn stored_large_blobs_move_in_steps_and_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("otto.db");
    let mut store = Store::open(&path).unwrap();
    let id = session(&mut store);
    let items: Vec<_> = (0..5).map(|i| Item::user_text(format!("i{i}"), format!("{i}").repeat(FILE * 4))).collect();
    for item in &items {
        put_item(&mut store, &id, item);
    }
    // As a database from before files: every blob a row.
    for file in files(&path) {
        let hash = file.file_name().unwrap().to_str().unwrap().to_owned();
        store.connection.execute("INSERT INTO blobs VALUES(?1,?2)", rusqlite::params![hash, fs::read(&file).unwrap()]).unwrap();
    }
    fs::remove_dir_all(path.with_extension("blobs")).unwrap();
    assert_eq!(store.items(&id).unwrap(), items);
    let step = store.move_large(1, Duration::MAX).unwrap();
    assert_eq!((step.blobs, rows(&store), files(&path).len()), (1, 4, 1), "one at least");
    assert_eq!(store.items(&id).unwrap(), items, "part way");
    assert_eq!(store.move_large(usize::MAX, Duration::ZERO).unwrap().blobs, 1, "out of time");
    assert_eq!(store.move_large(usize::MAX, Duration::MAX).unwrap().blobs, 3);
    assert!(store.move_large(usize::MAX, Duration::MAX).unwrap().pages > 0, "then its space");
    assert_eq!(store.move_large(usize::MAX, Duration::MAX).unwrap(), Moved::default(), "then nothing");
    assert_eq!((rows(&store), store.items(&id).unwrap()), (0, items));
}

#[test]
fn a_blob_that_cannot_be_written_stays_a_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("otto.db");
    let mut store = Store::open(&path).unwrap();
    let bytes = vec![7_u8; FILE];
    store.connection.execute("INSERT INTO blobs VALUES(?1,?2)", rusqlite::params![refs::hash(&bytes), bytes]).unwrap();
    fs::write(path.with_extension("blobs"), "in the way").unwrap();
    assert!(store.move_large(usize::MAX, Duration::MAX).is_err());
    assert_eq!(refs::get(&store.connection, &refs::hash(&bytes)).unwrap(), Some(bytes));
}

#[test]
fn stored_text_cannot_name_other_files() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("otto.db")).unwrap();
    for hash in ["../../etc/passwd", "", &"/".repeat(64), &format!("../{}", "a".repeat(61))] {
        assert!(super::path(&store.connection, hash).is_none(), "{hash}");
    }
}
