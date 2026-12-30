use super::*;
use crate::search::{
    Stop,
    engine::{self, Found, Hit},
    index::{self, Skip},
    query::Query,
    walk::{self, File, Filter},
};
use crate::{ToolErrorKind, ToolOutput};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
tool!(
    Search,
    spec(
        "search",
        "Search file contents. Use this instead of grep, rg or find -exec grep in the shell: it is faster, skips .gitignore'd and binary files, and always searches the files as they are now. Prints path:line:text like grep -rn. Example: {\"pattern\":\"fn (run|call)\\\\b\",\"paths\":[\"crates\",\"docs\"],\"globs\":[\"*.rs\",\"!**/tests/**\"],\"context\":3}. Naming a file or a gitignored folder in path searches it too.",
        json!({
            "pattern":{"type":"string","description":"Regex (Rust syntax: a|b, \\bword\\b), matched within one line"},
            "literal":{"type":"boolean","description":"Match pattern as plain text (grep -F)"},
            "case_insensitive":{"type":"boolean"},
            "path":{"type":"string","description":"File or folder; default: the working directory"},
            "paths":{"type":"array","items":{"type":"string"},"description":"Several files or folders"},
            "glob":{"type":"string","description":"Only these files, e.g. *.{ts,tsx} or src/**/*.rs"},
            "globs":{"type":"array","items":{"type":"string"},"description":"Several globs; ! excludes"},
            "ignore":{"type":"array","items":{"type":"string"},"description":"Globs to exclude"},
            "context":{"type":"integer","minimum":0,"description":"Lines to show around each match (grep -C)"},
            "files_only":{"type":"boolean","description":"Only the paths of matching files (grep -l)"},
            "definitions_first":{"type":"boolean","description":"List lines defining the match (fn, struct, class, type…) before its uses"},
            "max_results":{"type":"integer","minimum":1,"description":"Default 100, at most 10000; the output says when there are more"}
        }),
        &["pattern"],
        Effects::READ
    ),
    run
);
/// A search over more than it can read says what it reached.
const TIME: Duration = Duration::from_secs(30);
const MAX_RESULTS: usize = 10_000;
/// Matches looked through for definitions.
const MAX_RANKED: usize = 20_000;

fn strings<'a>(input: &'a Value, key: &str) -> Result<Vec<&'a str>, ToolError> {
    let Some(values) = input.get(key).and_then(Value::as_array) else { return Ok(vec![]) };
    values.iter().map(|v| v.as_str().ok_or_else(|| ToolError::invalid(format!("{key} must contain strings")))).collect()
}

/// What `search` and `glob` have in common: where to look and how to print it.
pub(super) struct Scope {
    pub roots: Vec<PathBuf>,
    cwd: PathBuf,
}
impl Scope {
    pub fn new(input: &Value, cx: &ToolCx) -> Result<Self, ToolError> {
        let resolve = |raw: &str| crate::policy::resolve_path(&cx.cwd, &cx.project_root, raw).map(|r| r.path);
        let mut roots: Vec<_> = input.get("path").and_then(Value::as_str).into_iter().chain(strings(input, "paths")?).collect();
        if roots.is_empty() {
            roots.push(".");
        }
        let roots = roots
            .into_iter()
            .map(|raw| {
                let path = resolve(raw)?;
                std::fs::metadata(&path).map_err(|e| ToolError::failed(format!("{}: {e}", path.display())))?;
                Ok(path)
            })
            .collect::<Result<_, ToolError>>()?;
        Ok(Self { roots, cwd: resolve(".")? })
    }
    pub fn filter(&self, globs: &[&str], ignore: &[&str]) -> Result<Filter, ToolError> {
        Filter::new(&self.cwd, &self.roots, globs, ignore).map_err(ToolError::invalid)
    }
    /// Relative to the working directory when inside it.
    pub fn shown<'a>(&self, path: &'a Path) -> std::path::Display<'a> {
        path.strip_prefix(&self.cwd).ok().filter(|p| !p.as_os_str().is_empty()).unwrap_or(path).display()
    }
}

/// Runs blocking work that ends when the call is cancelled or dropped.
pub(super) async fn blocking<T: Send + 'static>(cx: &ToolCx, work: impl FnOnce(&Stop) -> T + Send + 'static) -> Result<T, ToolError> {
    let cancel = cx.cancel.child_token();
    let _dropped = cancel.clone().drop_guard();
    let stop = Stop { cancel, deadline: Some(Instant::now() + TIME) };
    let out = tokio::task::spawn_blocking(move || work(&stop)).await.map_err(|e| ToolError::failed(e.to_string()))?;
    if cx.cancel.is_cancelled() { Err(ToolError::new(ToolErrorKind::Cancelled, "Cancelled")) } else { Ok(out) }
}
/// Notes under the results, one per line, in brackets.
pub(super) fn notes(errors: &[String], cut: bool) -> String {
    let mut text = String::new();
    if let Some(first) = errors.first() {
        let _ = writeln!(text, "[{} not searched, unreadable: {first}]", errors.len());
    }
    if cut {
        let _ = writeln!(text, "[incomplete: stopped after {} s; search a narrower path or glob]", TIME.as_secs());
    }
    text
}

async fn run(input: Value, cx: ToolCx) -> Result<ToolOutput, ToolError> {
    let flag = |key: &str| input.get(key).and_then(Value::as_bool).unwrap_or(false);
    let number = |key: &str| input.get(key).and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok());
    let raw = string(&input, "pattern")?.to_owned();
    if raw.is_empty() {
        return Err(ToolError::invalid("pattern is empty"));
    }
    let literal = flag("literal");
    let pattern = if literal { regex::escape(&raw) } else { raw.clone() };
    let insensitive = flag("case_insensitive");
    let matcher = grep_regex::RegexMatcherBuilder::new()
        .case_insensitive(insensitive)
        .multi_line(true)
        .line_terminator(Some(b'\n'))
        .build(&pattern)
        .map_err(|e| ToolError::invalid(format!("{e}\nMatches are within one line; literal: true searches for plain text.")))?;
    let mut globs = strings(&input, "globs")?;
    globs.extend(input.get("glob").and_then(Value::as_str));
    let scope = Scope::new(&input, &cx)?;
    let filter = scope.filter(&globs, &strings(&input, "ignore")?)?;
    let max = number("max_results").unwrap_or(100).clamp(1, MAX_RESULTS);
    let (files_only, definitions) = (flag("files_only"), flag("definitions_first") && !flag("files_only"));
    let options =
        engine::Options { max: if definitions { MAX_RANKED } else { max }, context: number("context").unwrap_or(0).min(50), files_only, definitions };
    let query = Query::new(&pattern, insensitive);
    let (text, matches) = blocking(&cx, move |stop| {
        let (files, found) = find(&scope.roots, filter, &query, &matcher, &options, stop);
        let (mut text, matches, more) = render(&scope, &files.files, &found, &options, max);
        if text.is_empty() {
            text.push_str("No matches\n");
            if files.files.is_empty() && !files.cut {
                text.push_str("[no file to search: check path and globs]\n");
            } else if !literal && raw.contains(r"\|") {
                text.push_str("[\\| is a literal | here; alternation is a|b]\n");
            }
        }
        if more {
            let what = if options.files_only { "files" } else { "matches" };
            let _ = writeln!(text, "[stopped at {max} {what}, there are more: narrow the search or raise max_results]");
        }
        if definitions && matches_seen(&found) > MAX_RANKED {
            let _ = writeln!(text, "[definitions looked for in the first {MAX_RANKED} matches only]");
        }
        text.push_str(&notes(&[files.errors, found.errors].concat(), files.cut || found.cut));
        (text, matches)
    })
    .await?;
    tokio::spawn(async {
        tokio::time::sleep(index::IDLE + Duration::from_secs(1)).await;
        index::evict(index::IDLE);
    });
    let mut output = crate::output::limit(text, &cx)?;
    output.metadata = json!({"matches": matches});
    Ok(output)
}

/// Lists the files and searches those the index can't rule out.
fn find(
    roots: &[PathBuf],
    mut filter: Filter,
    query: &Query,
    matcher: &grep_regex::RegexMatcher,
    options: &engine::Options,
    stop: &Stop,
) -> (walk::Listing, Found) {
    // Searching single files needs no index.
    let mut trees: Vec<PathBuf> = roots.iter().filter(|r| r.is_dir()).filter_map(|r| index::root_for(r)).collect();
    trees.sort_unstable();
    trees.dedup();
    let skips: BTreeMap<&PathBuf, Skip> = trees.iter().filter_map(|t| Some((t, Skip::new(index::get(t)?, query)))).collect();
    filter.stat = !skips.is_empty();
    let listing = walk::list(roots, &filter, usize::MAX, stop);
    // Of each tree: files listed, and those its index doesn't know.
    let mut counts: BTreeMap<&PathBuf, (usize, usize)> = BTreeMap::new();
    let files: Vec<(usize, &File)> = listing
        .files
        .iter()
        .enumerate()
        .filter(|(_, file)| {
            // The innermost tree: a work tree can hold others.
            let Some(tree) = trees.iter().rev().find(|t| walk::below(t, &file.path).is_some()) else { return true };
            let skip = skips.get(tree).and_then(|s| s.skips(file));
            let count = counts.entry(tree).or_default();
            count.0 += 1;
            count.1 += usize::from(skip.is_none());
            skip != Some(true)
        })
        .collect();
    let (at, files): (Vec<usize>, Vec<&File>) = files.into_iter().unzip();
    let mut found = engine::search(&files, matcher, options, stop);
    found.hits.iter_mut().for_each(|(i, _)| *i = at[*i]);
    if !stop.now() {
        for (tree, (total, unknown)) in counts {
            index::refresh(tree, total, unknown);
        }
    }
    (listing, found)
}

fn matches_seen(found: &Found) -> usize {
    found.hits.iter().map(|(_, hits)| hits.len()).sum()
}

/// The text, how many matches (or files) it has, and whether there are more.
fn render(scope: &Scope, files: &[File], found: &Found, options: &engine::Options, max: usize) -> (String, usize, bool) {
    let mut text = String::new();
    if options.files_only {
        for (i, _) in found.hits.iter().take(max) {
            let _ = writeln!(text, "{}", scope.shown(&files[*i].path));
        }
        return (text, found.hits.len().min(max), found.hits.len() > max);
    }
    let total = matches_seen(found);
    let mut left = max;
    for definitions in [true, false] {
        for (i, hits) in &found.hits {
            let hits: Vec<&Hit> = hits.iter().filter(|h| h.definition == definitions).take(left).collect();
            left -= hits.len();
            if hits.is_empty() {
                continue;
            }
            let path = scope.shown(&files[*i].path);
            // Lines of overlapping contexts once each; `true` marks a match.
            let mut lines: BTreeMap<u64, (bool, &str)> = BTreeMap::new();
            for hit in &hits {
                for (line, text) in &hit.around {
                    lines.entry(*line).or_insert((false, text));
                }
                lines.insert(hit.line, (true, &hit.text));
            }
            let mut last = None;
            for (line, (matched, content)) in lines {
                if options.context > 0 && !text.is_empty() && last != Some(line - 1) {
                    text.push_str("--\n");
                }
                last = Some(line);
                let _ = if matched { writeln!(text, "{path}:{line}:{content}") } else { writeln!(text, "{path}-{line}-{content}") };
            }
        }
    }
    (text, total.min(max), total > max)
}

#[cfg(test)]
mod tests;
