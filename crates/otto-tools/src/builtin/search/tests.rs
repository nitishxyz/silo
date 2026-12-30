use super::*;
use crate::Tool;
use std::fs;

/// A git work tree with enough files for an index.
fn tree() -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    fs::create_dir(root.join(".git")).unwrap();
    for i in 0..100 {
        let dir = root.join(format!("src/m{}", i % 7));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("f{i}.rs")), format!("fn item_{i}() {{\n    call_{i}(needle{});\n}}\n", i % 10)).unwrap();
    }
    (d, root)
}
/// Indexes `root` with files old enough to be trusted.
fn indexed(root: &Path) {
    settle();
    assert!(index::build_now(root));
}
/// The index ignores files changed in the last two seconds; the clock it compares has whole seconds.
fn settle() {
    std::thread::sleep(Duration::from_millis(3100));
}
async fn search(root: &Path, input: Value) -> String {
    Search::default().call(input, ToolCx::new("t", root)).await.unwrap().joined_text()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_indexed_tree_is_searched_as_it_is_now() {
    let (_d, root) = tree();
    indexed(&root);
    // The index is in use: the files it knows are skipped.
    let skip = Skip::new(index::get(&root).unwrap(), &Query::new("item_42", false));
    let mut filter = Filter::default();
    filter.stat = true;
    let stop = Stop { cancel: Default::default(), deadline: None };
    let listing = walk::list(std::slice::from_ref(&root), &filter, usize::MAX, &stop);
    let skipped = listing.files.iter().filter(|f| skip.skips(f) == Some(true)).count();
    assert!(skipped > 50, "{skipped}");
    assert_eq!(search(&root, json!({"pattern":"item_42"})).await, "src/m0/f42.rs:1:fn item_42() {\n");

    // Each change is searched right after it, over and over, with no pause for a watcher.
    let file = root.join("src/m0/f42.rs");
    let times = fs::metadata(&file).unwrap().modified().unwrap();
    for i in 0..50 {
        let word = format!("zq{i:03}x");
        // Modified in place, to the same length, with the old mtime put back.
        fs::write(&file, format!("fn {word}() {{\n    call_42(needle2);\n}}\n")).unwrap();
        fs::File::options().write(true).open(&file).unwrap().set_modified(times).unwrap();
        assert_eq!(search(&root, json!({"pattern":word})).await, format!("src/m0/f42.rs:1:fn {word}() {{\n"));
        // Created, renamed over another file, deleted.
        let new = root.join(format!("src/new{i}.rs"));
        fs::write(&new, format!("new {word}\n")).unwrap();
        assert!(search(&root, json!({"pattern":word})).await.contains(&format!("src/new{i}.rs:1:new {word}\n")));
        let other = root.join("src/m1/f1.rs");
        fs::rename(&new, &other).unwrap();
        let out = search(&root, json!({"pattern":format!("new {word}")})).await;
        assert_eq!(out, format!("src/m1/f1.rs:1:new {word}\n"));
        fs::remove_file(&other).unwrap();
        assert_eq!(search(&root, json!({"pattern":format!("new {word}")})).await, "No matches\n");
    }
    assert_eq!(search(&root, json!({"pattern":"item_42"})).await, "No matches\n");
    // By a shell command, in a folder that didn't exist.
    std::process::Command::new("sh").args(["-c", "mkdir -p a/b && echo shellword > a/b/c.txt"]).current_dir(&root).status().unwrap();
    assert_eq!(search(&root, json!({"pattern":"shellword"})).await, "a/b/c.txt:1:shellword\n");
    // A changed .gitignore counts at once too.
    fs::write(root.join(".gitignore"), "a/\n").unwrap();
    assert_eq!(search(&root, json!({"pattern":"shellword"})).await, "No matches\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_index_changes_no_result() {
    let (_d, root) = tree();
    fs::write(root.join("odd.txt"), "\u{212a}elvin and ma\u{17f}t\nÉCOLE école\nTAB\there\n").unwrap();
    fs::write(root.join("crlf.txt"), "alpha needle3\r\nbeta\r\n").unwrap();
    let utf16: Vec<u8> = [0xfeff].into_iter().chain("wide needle3\n".encode_utf16()).flat_map(u16::to_le_bytes).collect();
    fs::write(root.join("utf16.txt"), utf16).unwrap();
    fs::write(root.join("blob"), b"needle3\0needle3").unwrap();
    let queries = [
        json!({"pattern":"needle3"}),
        json!({"pattern":"NEEDLE3","case_insensitive":true}),
        json!({"pattern":"(?i)KELVIN|MAST"}),
        json!({"pattern":"école","case_insensitive":true}),
        json!({"pattern":r"item_(4|5)\d\("}),
        json!({"pattern":r"^\s+call_\d+"}),
        json!({"pattern":"(item|needle)[0-9_]+"}),
        json!({"pattern":"call_9(needle9)","literal":true}),
        json!({"pattern":"x*"}),
        json!({"pattern":"nothing_has_this"}),
        json!({"pattern":"needle3","files_only":true}),
        json!({"pattern":"needle3","context":1}),
    ];
    let mut before = Vec::new();
    for q in &queries {
        let mut q = q.clone();
        q["max_results"] = json!(5000);
        before.push((search(&root, q.clone()).await, q));
    }
    indexed(&root);
    for (expected, q) in before {
        assert_eq!(search(&root, q.clone()).await, expected, "{q}");
    }
    let out = search(&root, json!({"pattern":"needle3"})).await;
    assert!(out.contains("utf16.txt:1:wide needle3\n") && out.contains("crlf.txt:1:alpha needle3\n") && !out.contains("blob"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn work_trees_have_their_own_index() {
    let (_d, root) = tree();
    // As `git worktree add` leaves it, inside the main tree and ignored there.
    let linked = root.join("wt");
    for i in 0..80 {
        fs::create_dir_all(linked.join("src")).unwrap();
        fs::write(linked.join(format!("src/g{i}.rs")), format!("linked_{i}\n")).unwrap();
    }
    fs::write(linked.join(".git"), "gitdir: ../.git/worktrees/wt\n").unwrap();
    fs::write(root.join(".gitignore"), "wt/\n").unwrap();
    indexed(&root);
    indexed(&linked);
    assert_eq!(search(&linked, json!({"pattern":"linked_7$"})).await, "src/g7.rs:1:linked_7\n");
    assert_eq!(search(&root, json!({"pattern":"linked_7$"})).await, "No matches\n");
    assert_eq!(search(&root, json!({"pattern":"linked_7$","path":"wt"})).await, "wt/src/g7.rs:1:linked_7\n");
    assert_eq!(search(&linked, json!({"pattern":"item_7\\b"})).await, "No matches\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_first_search_builds_the_index_and_eviction_drops_it() {
    let (_d, root) = tree();
    settle();
    assert!(index::get(&root).is_none());
    search(&root, json!({"pattern":"needle3"})).await;
    let start = Instant::now();
    let index = loop {
        if let Some(index) = index::get(&root) {
            break std::sync::Arc::downgrade(&index);
        }
        assert!(start.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    // Nothing (no thread, no watcher) holds on to it.
    index::forget(&root);
    assert!(index.upgrade().is_none());
    assert_eq!(search(&root, json!({"pattern":"item_42"})).await, "src/m0/f42.rs:1:fn item_42() {\n");
}

#[tokio::test]
async fn a_cancelled_search_ends() {
    let (_d, root) = tree();
    let cx = ToolCx::new("t", &root);
    cx.cancel.cancel();
    let error = Search::default().call(json!({"pattern":"needle3"}), cx).await.unwrap_err();
    assert_eq!(error.kind, ToolErrorKind::Cancelled);
}
