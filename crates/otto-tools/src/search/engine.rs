//! Searches a list of files in parallel, in order.

use super::{
    Stop,
    index::{HEAD, Kind, kind},
    walk::File,
};
use grep_matcher::Matcher;
use grep_regex::RegexMatcher;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkContextKind, SinkMatch};
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Longer lines (minified code) are cut around the match.
const MAX_LINE: usize = 1000;
/// Files up to this size are read whole, larger ones as a stream.
const WHOLE: usize = 4 * 1024 * 1024;

#[derive(Debug, Default)]
pub(crate) struct Hit {
    pub line: u64,
    pub text: String,
    pub definition: bool,
    /// Context lines, with their numbers.
    pub around: Vec<(u64, String)>,
}

pub(crate) struct Options {
    /// Matches to find; the search ends once it has more.
    pub max: usize,
    pub context: usize,
    pub files_only: bool,
    pub definitions: bool,
}

#[derive(Default)]
pub(crate) struct Found {
    /// By index into the files, in order.
    pub hits: Vec<(usize, Vec<Hit>)>,
    /// Files that exist but couldn't be read.
    pub errors: Vec<String>,
    /// Stopped by [`Stop`] before every file was searched.
    pub cut: bool,
}

/// Complete for the files it reached: those form a prefix of `files`, which is all of them unless there were more
/// than `max` matches or `stop` ended it.
pub(crate) fn search(files: &[&File], matcher: &RegexMatcher, options: &Options, stop: &Stop) -> Found {
    let (next, count, cut) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicBool::new(false));
    let found = Mutex::new(Found::default());
    let work = || {
        let mut searcher = SearcherBuilder::new()
            .line_number(true)
            .binary_detection(BinaryDetection::none())
            .before_context(if options.files_only { 0 } else { options.context })
            .after_context(if options.files_only { 0 } else { options.context })
            .build();
        let (mut buffer, mut hits, mut errors) = (Vec::new(), Vec::new(), Vec::new());
        while count.load(Ordering::Relaxed) <= options.max {
            // Taken in order, so what was searched when the count is reached has no gaps.
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(file) = files.get(i) else { break };
            if stop.now() {
                cut.store(true, Ordering::Relaxed);
                break;
            }
            let mut sink = Collect { matcher, options, stop, hits: Vec::new() };
            match search_file(&mut searcher, matcher, &file.path, &mut buffer, &mut sink) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => errors.push(format!("{}: {e}", file.path.display())),
            }
            if stop.now() {
                cut.store(true, Ordering::Relaxed);
            }
            if !sink.hits.is_empty() {
                count.fetch_add(if options.files_only { 1 } else { sink.hits.len() }, Ordering::Relaxed);
                hits.push((i, sink.hits));
            }
        }
        let mut found = found.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        found.hits.append(&mut hits);
        found.errors.append(&mut errors);
    };
    let threads = super::threads().min(files.len().div_ceil(16));
    if threads <= 1 {
        work();
    } else {
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(work);
            }
        });
    }
    let mut found = found.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    found.hits.sort_unstable_by_key(|(i, _)| *i);
    found.cut = cut.into_inner();
    found
}

fn search_file(searcher: &mut Searcher, matcher: &RegexMatcher, path: &Path, buffer: &mut Vec<u8>, sink: &mut Collect<'_>) -> std::io::Result<()> {
    let mut file = crate::builtin::regular_open(path)?;
    buffer.clear();
    file.by_ref().take(HEAD as u64).read_to_end(buffer)?;
    if kind(buffer) == Kind::Binary {
        return Ok(());
    }
    if buffer.len() == HEAD {
        file.by_ref().take((WHOLE - HEAD) as u64).read_to_end(buffer)?;
    }
    if buffer.len() < WHOLE {
        searcher.search_slice(matcher, buffer, sink)
    } else {
        searcher.search_reader(matcher, Cursor::new(&buffer[..]).chain(Stoppable(file, sink.stop)), sink)
    }
}

/// Ends when the search has to.
struct Stoppable<'a>(std::fs::File, &'a Stop);
impl Read for Stoppable<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.1.now() { Ok(0) } else { self.0.read(buf) }
    }
}

struct Collect<'a> {
    matcher: &'a RegexMatcher,
    options: &'a Options,
    stop: &'a Stop,
    hits: Vec<Hit>,
}
impl Sink for Collect<'_> {
    type Error = std::io::Error;
    fn matched(&mut self, _: &Searcher, found: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        let line = trim(found.bytes());
        let at = self.matcher.find(line).ok().flatten().map_or(0, |m| m.start());
        // Before-context arrives ahead of its match, held by an entry without a line number.
        if self.hits.last().is_none_or(|h| h.line != 0) {
            self.hits.push(Hit::default());
        }
        if let Some(hit) = self.hits.last_mut() {
            hit.line = found.line_number().unwrap_or(0);
            hit.definition = self.options.definitions && defines(line, at);
            if !self.options.files_only {
                hit.text = clip(line, at);
            }
        }
        Ok(!self.options.files_only && self.hits.len() <= self.options.max && !self.stop.now())
    }
    fn context(&mut self, _: &Searcher, context: &SinkContext<'_>) -> Result<bool, Self::Error> {
        if *context.kind() == SinkContextKind::Before && self.hits.last().is_none_or(|h| h.line != 0) {
            self.hits.push(Hit::default());
        }
        if let Some(hit) = self.hits.last_mut() {
            hit.around.push((context.line_number().unwrap_or(0), clip(trim(context.bytes()), 0)));
        }
        Ok(true)
    }
}

fn trim(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn clip(line: &[u8], at: usize) -> String {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace('\0', "\u{fffd}");
    if line.len() <= MAX_LINE {
        return text(line);
    }
    let boundary = |mut i: usize| {
        while i > 0 && i < line.len() && line[i] & 0xc0 == 0x80 {
            i -= 1;
        }
        i
    };
    let start = boundary(at.saturating_sub(MAX_LINE / 4).min(line.len() - MAX_LINE));
    let end = boundary(start + MAX_LINE);
    format!(
        "{}{}{} [line cut: {} bytes]",
        if start > 0 { "…" } else { "" },
        text(&line[start..end]),
        if end < line.len() { "…" } else { "" },
        line.len()
    )
}

/// The line is a definition (fff's keywords) and the match, at `at`, is in its name rather than its arguments.
fn defines(line: &[u8], at: usize) -> bool {
    let (Ok(line), Ok(before)) = (std::str::from_utf8(line), std::str::from_utf8(&line[..at])) else { return false };
    let before = match before.split_once("pub(") {
        Some((_, rest)) => rest.split_once(')').map_or("", |(_, rest)| rest),
        None => before,
    };
    fff_search::is_definition_line(line) && before.chars().all(|c| c.is_alphanumeric() || c == '_' || c.is_whitespace())
}
