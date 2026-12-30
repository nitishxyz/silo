use super::search::{Scope, blocking, notes};
use super::*;
use crate::{ToolOutput, search::walk};
use std::fmt::Write;
tool!(
    Glob,
    spec(
        "glob",
        "Find files by name; use this instead of find or ls -R in the shell. A pattern without a slash matches file names at any depth (*.rs, Cargo.toml), one with a slash the path relative to path or the working directory (src/**/*.ts). Respects .gitignore unless path names an ignored folder. Newest-modified first.",
        json!({"path":{"type":"string"},"pattern":{"type":"string"},"max_results":{"type":"integer","minimum":1,"description":"Default 1000; the output says when there are more"},"ignore":{"type":"array","items":{"type":"string"},"description":"Globs to exclude"}}),
        &["pattern"],
        Effects::READ
    ),
    run
);
async fn run(input: Value, cx: ToolCx) -> Result<ToolOutput, ToolError> {
    let ignore: Vec<&str> = input.get("ignore").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let scope = Scope::new(&input, &cx)?;
    let mut filter = scope.filter(&[string(&input, "pattern")?], &ignore)?;
    filter.stat = true;
    let max = input.get("max_results").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).unwrap_or(1000);
    let text = blocking(&cx, move |stop| {
        let mut listing = walk::list(&scope.roots, &filter, usize::MAX, stop);
        listing.files.sort_by_key(|f| std::cmp::Reverse(f.modified));
        let mut text = String::new();
        for file in listing.files.iter().take(max) {
            let _ = writeln!(text, "{}", scope.shown(&file.path));
        }
        if text.is_empty() {
            text.push_str("No matches\n");
        }
        if listing.files.len() > max {
            let _ = writeln!(text, "[{max} of {} files: narrow the pattern or raise max_results]", listing.files.len());
        }
        text.push_str(&notes(&listing.errors, listing.cut));
        text
    })
    .await?;
    crate::output::limit(text, &cx)
}
