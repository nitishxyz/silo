//! The `search` and `glob` tools' inputs and output. Freshness and the index: `src/builtin/search/tests.rs`.
use otto_tools::{Tool, ToolCx, builtin::*, policy::*};
use serde_json::{Value, json};
use std::path::Path;

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}
async fn search(dir: &Path, input: Value) -> String {
    search::Search::default().call(input, ToolCx::new("t", dir)).await.unwrap().joined_text()
}
async fn glob(dir: &Path, input: Value) -> String {
    glob::Glob::default().call(input, ToolCx::new("t", dir)).await.unwrap().joined_text()
}
fn sample() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    write(
        d.path(),
        &[
            ("a/one.rs", "1\n2\nhit a.b\n4\nhit axb\n6\n7\n8\nhit\n"),
            ("a/tests/two.rs", "hit\n"),
            ("b/three.ts", "hit\n"),
            ("b/Cargo.toml", "hit\n"),
            ("c/four.rs", "hit\n"),
        ],
    );
    d
}

#[tokio::test]
async fn paths_and_globs_choose_the_files() {
    let d = sample();
    let files = |more: Value| {
        let mut input = json!({"pattern":"hit","files_only":true});
        input.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        search(d.path(), input)
    };
    assert_eq!(files(json!({})).await, "a/one.rs\na/tests/two.rs\nb/Cargo.toml\nb/three.ts\nc/four.rs\n");
    assert_eq!(files(json!({"paths":["c","a/one.rs","a"]})).await, "a/one.rs\na/tests/two.rs\nc/four.rs\n");
    assert_eq!(files(json!({"path":"c","paths":["b"]})).await, "b/Cargo.toml\nb/three.ts\nc/four.rs\n");
    assert_eq!(files(json!({"globs":["*.rs","!tests/"]})).await, "a/one.rs\nc/four.rs\n");
    assert_eq!(files(json!({"globs":["*.rs","!**/tests/**"]})).await, "a/one.rs\nc/four.rs\n");
    assert_eq!(files(json!({"glob":"*.{ts,toml}"})).await, "b/Cargo.toml\nb/three.ts\n");
    assert_eq!(files(json!({"glob":"Cargo.toml"})).await, "b/Cargo.toml\n");
    assert_eq!(files(json!({"glob":"!*.rs"})).await, "b/Cargo.toml\nb/three.ts\n");
    // Relative to the searched folder or to the working directory.
    assert_eq!(files(json!({"path":"a","glob":"tests/*.rs"})).await, "a/tests/two.rs\n");
    assert_eq!(files(json!({"path":"a","glob":"a/tests/*.rs","ignore":["*.ts"]})).await, "a/tests/two.rs\n");
    assert_eq!(files(json!({"path":"a","globs":["!a/tests/**"]})).await, "a/one.rs\n");
    assert_eq!(files(json!({"glob":"*.zz"})).await, "No matches\n[no file to search: check path and globs]\n");
    let missing = search::Search::default().call(json!({"pattern":"hit","paths":["a","nope"]}), ToolCx::new("t", d.path())).await;
    assert!(missing.unwrap_err().message.contains("nope"));
    // Outside the working directory paths stay absolute.
    let out = search(&d.path().join("a"), json!({"pattern":"hit","path":"../c"})).await;
    assert_eq!(out, format!("{}:1:hit\n", d.path().canonicalize().unwrap().join("c/four.rs").display()));
}

#[tokio::test]
async fn context_literal_and_limits() {
    let d = sample();
    let one = |more: Value| {
        let mut input = json!({"pattern":"hit","path":"a/one.rs"});
        input.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        search(d.path(), input)
    };
    assert_eq!(
        one(json!({"context":1})).await,
        "a/one.rs-2-2\na/one.rs:3:hit a.b\na/one.rs-4-4\na/one.rs:5:hit axb\na/one.rs-6-6\n--\na/one.rs-8-8\na/one.rs:9:hit\n"
    );
    assert_eq!(one(json!({"pattern":"a.b","literal":true})).await, "a/one.rs:3:hit a.b\n");
    assert_eq!(one(json!({"pattern":"a.b"})).await, "a/one.rs:3:hit a.b\na/one.rs:5:hit axb\n");
    let cut = "[stopped at 2 matches, there are more: narrow the search or raise max_results]\n";
    assert_eq!(one(json!({"max_results":2})).await, format!("a/one.rs:3:hit a.b\na/one.rs:5:hit axb\n{cut}"));
    assert!(!one(json!({"max_results":3})).await.contains("stopped"));
    let out = search(d.path(), json!({"pattern":"hit","files_only":true,"max_results":2})).await;
    assert!(out.starts_with("a/one.rs\na/tests/two.rs\n[stopped at 2 files"), "{out}");
    assert!(search(d.path(), json!({"pattern":r"one\|hit"})).await.contains("alternation is a|b"));
    for bad in ["[", "a\nb", ""] {
        assert!(search::Search::default().call(json!({"pattern":bad}), ToolCx::new("t", d.path())).await.is_err(), "{bad:?}");
    }
    let long = format!("{}needle{}\n", "é".repeat(5000), "x".repeat(5000));
    write(d.path(), &[("min.js", &long)]);
    let out = search(d.path(), json!({"pattern":"needle"})).await;
    assert!(out.contains("needle") && out.len() < 1200, "{out}");
    // Larger than what is read at once.
    write(d.path(), &[("big.log", &format!("{}the end\n", "line\n".repeat(1_000_000)))]);
    assert_eq!(search(d.path(), json!({"pattern":"the end"})).await, "big.log:1000001:the end\n");
}

#[tokio::test]
async fn definitions_come_first() {
    let d = tempfile::tempdir().unwrap();
    write(
        d.path(),
        &[("a.rs", "use Thing;\nfn f(x: Thing) {}\n"), ("b.rs", "// Thing\npub(crate) struct Thing;\n"), ("c.ts", "export class Thing {}\n")],
    );
    let out = search(d.path(), json!({"pattern":r"\bThing\b","definitions_first":true})).await;
    assert_eq!(out, "b.rs:2:pub(crate) struct Thing;\nc.ts:1:export class Thing {}\na.rs:1:use Thing;\na.rs:2:fn f(x: Thing) {}\nb.rs:1:// Thing\n");
    let out = search(d.path(), json!({"pattern":"Thing","definitions_first":true,"max_results":1})).await;
    assert!(out.starts_with("b.rs:2:") && out.contains("stopped at 1"), "{out}");
}

#[tokio::test]
async fn gitignored_files_are_searched_when_named() {
    let d = tempfile::tempdir().unwrap();
    write(
        d.path(),
        &[
            (".git/HEAD", "hit\n"),
            (".gitignore", "target/\n*.log\n/out/*\n"),
            ("src/a.rs", "hit\n"),
            ("target/debug/x.log", "hit\n"),
            ("target/debug/y.d", "hit\n"),
            ("out/gen.rs", "hit\n"),
            ("only.log", "hit\n"),
        ],
    );
    let at = |path: &'static str| search(d.path(), json!({"pattern":"hit","path":path,"files_only":true}));
    assert_eq!(at(".").await, "src/a.rs\n");
    assert_eq!(at("target/debug").await, "target/debug/x.log\ntarget/debug/y.d\n");
    assert_eq!(at("out").await, "out/gen.rs\n");
    assert_eq!(at("only.log").await, "only.log\n");
    assert_eq!(glob(d.path(), json!({"pattern":"*.log","path":"target"})).await, "target/debug/x.log\n");
}

#[tokio::test]
async fn glob_finds_names_and_says_when_it_was_cut() {
    let d = sample();
    assert_eq!(glob(d.path(), json!({"pattern":"Cargo.toml"})).await, "b/Cargo.toml\n");
    assert_eq!(glob(d.path(), json!({"pattern":"a/**/*.rs","ignore":["tests/"]})).await, "a/one.rs\n");
    let out = glob(d.path(), json!({"pattern":"*.rs","max_results":1})).await;
    assert!(out.ends_with("[1 of 3 files: narrow the pattern or raise max_results]\n"), "{out}");
}

#[tokio::test]
async fn policy_covers_every_path() {
    let d = sample();
    let cx = ToolCx::new("t", d.path());
    let tool = search::Search::default();
    let rule = Rule { tool: "search".into(), pattern: Some("**/b".into()), decision: RuleDecision::Deny };
    let policy = Policy { mode: ApprovalMode::Auto, rules: vec![rule] };
    let prepare = |input: Value| policy.prepare(tool.spec(), &input, &cx).unwrap();
    assert!(matches!(prepare(json!({"pattern":"hit","paths":["a","b"]})).decision, Decision::Deny { .. }));
    assert!(matches!(prepare(json!({"pattern":"hit","path":"a","paths":["b"]})).decision, Decision::Deny { .. }));
    let prepared = prepare(json!({"pattern":"hit","paths":["a","c"],"files_only":true}));
    assert_eq!((prepared.decision, prepared.resolved.len()), (Decision::Allow, 2));
    // The prepared input searches the same: no path was added.
    let out = tool.call(prepared.input, cx.clone()).await.unwrap().joined_text();
    assert_eq!(out, "a/one.rs\na/tests/two.rs\nc/four.rs\n");
    let out = tool.call(prepare(json!({"pattern":"hit","glob":"*.ts"})).input, cx.clone()).await.unwrap().joined_text();
    assert_eq!(out, "b/three.ts:1:hit\n");
}
