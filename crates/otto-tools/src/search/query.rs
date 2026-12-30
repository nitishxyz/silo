//! What a file must contain for a regex to match in it, as a question for fff's bigram filter.

use fff_search::bigram_filter::BigramFilter;
use regex_syntax::hir::{Class, Hir, HirKind};

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Query {
    /// Nothing certain: every file may match.
    Any,
    /// These bytes in a row, ASCII case ignored (the filter ignores it too).
    Text(Vec<u8>),
    All(Vec<Query>),
    One(Vec<Query>),
}

/// The Kelvin sign and the long s: the only characters outside ASCII that Unicode case folding matches with ASCII
/// ones. Files containing them are never skipped, so folding can be treated as ASCII's.
pub(crate) const FOLDED: [char; 2] = ['\u{212a}', '\u{17f}'];

impl Query {
    pub fn new(pattern: &str, case_insensitive: bool) -> Self {
        match regex_syntax::ParserBuilder::new().case_insensitive(case_insensitive).utf8(false).build().parse(pattern) {
            Ok(hir) => {
                let mut run = Run::default();
                run.add(&hir);
                run.finish()
            }
            Err(_) => Self::Any,
        }
    }
    /// One bit per indexed file that may match, `None` when it can't tell.
    pub fn candidates(&self, filter: &BigramFilter) -> Option<Vec<u64>> {
        match self {
            Self::Any => None,
            Self::Text(text) => filter.query(text),
            Self::All(parts) => parts.iter().filter_map(|q| q.candidates(filter)).reduce(|mut a, b| {
                a.iter_mut().zip(b).for_each(|(a, b)| *a &= b);
                a
            }),
            Self::One(parts) => {
                let mut bits = parts.iter().map(|q| q.candidates(filter));
                let first = bits.next()??;
                bits.try_fold(first, |mut a, b| {
                    a.iter_mut().zip(b?).for_each(|(a, b)| *a |= b);
                    Some(a)
                })
            }
        }
    }
}

/// Collects the parts of a sequence, joining adjacent characters.
#[derive(Default)]
struct Run {
    text: Vec<u8>,
    parts: Vec<Query>,
}
impl Run {
    fn flush(&mut self) {
        let text = std::mem::take(&mut self.text);
        if text.len() > 1 {
            self.parts.push(Query::Text(text));
        }
    }
    fn finish(mut self) -> Query {
        self.flush();
        match self.parts.len() {
            0 => Query::Any,
            1 => self.parts.remove(0),
            _ => Query::All(self.parts),
        }
    }
    fn add(&mut self, hir: &Hir) {
        match hir.kind() {
            HirKind::Empty | HirKind::Look(_) => {}
            HirKind::Literal(lit) => self.text.extend_from_slice(&lit.0),
            HirKind::Class(class) => match one_letter(class) {
                Some(byte) => self.text.push(byte),
                None => self.flush(),
            },
            HirKind::Capture(group) => self.add(&group.sub),
            HirKind::Concat(parts) => parts.iter().for_each(|p| self.add(p)),
            HirKind::Repetition(rep) => {
                self.flush();
                if rep.min > 0 {
                    self.add(&rep.sub);
                    self.flush();
                }
            }
            HirKind::Alternation(options) => {
                self.flush();
                let options: Vec<Query> = options
                    .iter()
                    .map(|o| {
                        let mut run = Self::default();
                        run.add(o);
                        run.finish()
                    })
                    .collect();
                if !options.contains(&Query::Any) {
                    self.parts.push(Query::One(options));
                }
            }
        }
    }
}

/// The letter a class like `[Kk\u{212a}]` stands for.
fn one_letter(class: &Class) -> Option<u8> {
    let Class::Unicode(class) = class else { return None };
    let mut letter = None;
    for range in class.ranges() {
        if range.len() > 2 {
            return None;
        }
        for c in range.start()..=range.end() {
            let c = match c {
                '\u{212a}' => b'k',
                '\u{17f}' => b's',
                c if c.is_ascii() => c.to_ascii_lowercase() as u8,
                _ => return None,
            };
            if *letter.get_or_insert(c) != c {
                return None;
            }
        }
    }
    letter
}

#[cfg(test)]
mod tests {
    use super::*;
    fn text(s: &str) -> Query {
        Query::Text(s.into())
    }
    #[test]
    fn only_certain_text_is_required() {
        assert_eq!(Query::new("foo_bar", false), text("foo_bar"));
        assert_eq!(Query::new(r"\bfoo(bar)\b", false), text("foobar"));
        assert_eq!(Query::new("Task", true), text("task"));
        assert_eq!(Query::new("(?i)Task", false), text("task"));
        assert_eq!(Query::new(r"fn\s+run", false), Query::All(vec![text("fn"), text("run")]));
        assert_eq!(Query::new("ab(cd)?ef", false), Query::All(vec![text("ab"), text("ef")]));
        assert_eq!(Query::new("ab(cd)+ef", false), Query::All(vec![text("ab"), text("cd"), text("ef")]));
        assert_eq!(Query::new("abc|xyz", false), Query::One(vec![text("abc"), text("xyz")]));
        for any in ["abc|x", "a.b", "(abc)*", "[ab]c", "("] {
            assert_eq!(Query::new(any, false), Query::Any, "{any}");
        }
    }
}
