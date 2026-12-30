//! A short label for a shell command, for the one-line rows clients draw:
//! `cd app; cat > /tmp/x.py <<'E' … E` then checks and tests reads
//! `write x.py, python3 x.py, biome check, typecheck, bun test`.
//!
//! Display only, and a sketch of shell syntax rather than a parser: whatever it
//! does not follow falls back to the command's first meaningful line.

/// One-line commands up to this many characters are shown as they are.
const PLAIN: usize = 80;
/// Longer commands are not analysed.
const MAX: usize = 64 * 1024;
/// Nested `$(…)`, quotes and groups followed.
const DEPTH: usize = 32;

/// Setup before the work: never what a command is about.
const SETUP: &[&str] = &["cd", "pushd", "popd", "export", "unset", "set", "setopt", "shopt", "source", ".", "ulimit", "umask", "trap", "exit"];
/// Steps not worth listing beside others.
const NOISE: &[&str] = &[
    "echo", "printf", "true", "false", ":", "pwd", "wait", "read", "local", "declare", "[", "[[", "test", "break", "continue", "return", "for",
    "done", "fi", "}", "]]",
];
/// Words before a command that are not the command.
const LEAD: &[&str] = &["do", "then", "else", "if", "elif", "while", "until", "!", "{", "time", "nohup", "env", "exec", "command"];
/// What output is piped through to shorten it.
const FILTERS: &[&str] = &["tail", "head", "grep", "rg", "sed", "awk", "cut", "sort", "uniq", "wc", "tr", "tee", "cat", "less", "jq"];
/// Options whose value is the next word, before a subcommand.
const VALUED: &[&str] = &["-C", "--cwd", "--dir", "--prefix", "--filter", "-F"];

/// What `command` does, on one line (not clipped). Simple commands keep their text.
#[must_use]
pub fn label(command: &str) -> String {
    let command = command.trim();
    (command.len() <= MAX).then(|| compact(command)).flatten().filter(|l| !l.contains('\n')).unwrap_or_else(|| first_line(command))
}

/// The last line of `output` with text in it, without escape sequences; of a
/// line redrawn with carriage returns, what it shows now.
#[must_use]
pub fn last_line(output: &str) -> Option<String> {
    output.lines().rev().flat_map(|l| l.rsplit('\r')).map(strip_escapes).find(|l| !l.is_empty())
}

fn strip_escapes(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\t' {
            out.push(' ');
        } else if c != '\u{1b}' {
            out.extend((!c.is_control()).then_some(c));
        } else {
            match chars.next() {
                // CSI: up to its final byte.
                Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
                // OSC: up to BEL or ESC \.
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                // A charset: one more character.
                Some('(' | ')') => _ = chars.next(),
                _ => {}
            }
        }
    }
    out.trim().to_owned()
}

/// The first line that is not blank, a comment or setup, without the setup before its command.
fn first_line(command: &str) -> String {
    let lines = || command.lines().map(str::trim).filter(|l| !l.is_empty());
    for line in lines().filter(|l| !l.starts_with('#')) {
        let mut rest = line;
        while !rest.is_empty() && SETUP.contains(&rest.split_whitespace().next().unwrap_or("")) {
            let end = [rest.find(';'), rest.find("&&")].into_iter().flatten().min().unwrap_or(rest.len());
            // A separator inside quotes is not one.
            if rest[..end].contains(['"', '\'', '`', '(']) && end < rest.len() {
                break;
            }
            rest = rest[end..].trim_start_matches([';', '&']).trim_start();
        }
        if !rest.is_empty() {
            return rest.to_owned();
        }
    }
    lines().next().unwrap_or("").to_owned()
}

/// `None` when the command is not understood.
fn compact(command: &str) -> Option<String> {
    let steps = steps(command)?;
    let parsed: Vec<(Step<'_>, Vec<Token>)> = steps.into_iter().map(|s| (s, tokens(s.text))).collect();
    // Function definitions and `case` are beyond this.
    if parsed.iter().any(|(s, t)| s.text.contains("()") || matches!(t.first(), Some(Token::Word(w, false)) if w == "case" || w == "function")) {
        return None;
    }
    let setup =
        |(s, t): &(Step<'_>, Vec<Token>)| !s.text.starts_with('(') && matches!(t.first(), Some(Token::Word(w, _)) if SETUP.contains(&w.as_str()));
    let first = parsed.iter().find(|p| !setup(p))?.0;
    let rest = command.get(first.at..)?.trim_end();
    if !rest.contains('\n') && rest.chars().count() <= PLAIN {
        return Some(rest.to_owned());
    }
    let mut shown: Vec<(String, Step<'_>, bool)> = Vec::new();
    for (step, tokens) in &parsed {
        if let Some((short, whole)) = describe(tokens, step.heredoc)
            && !shown.iter().any(|(s, ..)| *s == short)
        {
            shown.push((short, *step, whole));
        }
    }
    match shown.as_slice() {
        [] => None,
        // The only step: its own text when that is one line.
        [(short, step, whole)] => {
            let text = step.text.trim_start_matches(['(', ' ']).replace("\\\n", " ");
            Some(if *whole && !text.contains('\n') && text.chars().count() <= PLAIN { text.trim().to_owned() } else { short.clone() })
        }
        many => Some(many.iter().map(|(s, ..)| s.as_str()).collect::<Vec<_>>().join(", ")),
    }
}

/// One command of a script: a pipeline, without a heredoc's body.
#[derive(Clone, Copy)]
struct Step<'a> {
    text: &'a str,
    /// Where it starts in the script.
    at: usize,
    heredoc: bool,
}

/// Split at `;`, `&&`, `||`, `&` and line ends outside quotes, `$(…)` and heredocs. `None` when one is not closed.
fn steps(command: &str) -> Option<Vec<Step<'_>>> {
    let mut scan = Scan { s: command.as_bytes(), i: 0, heredocs: Vec::new() };
    let mut out = Vec::new();
    // Where the step starts, and where its command does (after `do (`).
    let (mut start, mut heredoc) = (None::<(usize, usize)>, false);
    while let Some(c) = scan.at(0) {
        let i = scan.i;
        let redirect = c == b'&' && (scan.at(1) == Some(b'>') || (i > 0 && matches!(scan.s[i - 1], b'>' | b'<' | b'|')));
        let separator = matches!(c, b'\n' | b';' | b')') || (c == b'&' && !redirect) || (c == b'|' && scan.at(1) == Some(b'|'));
        if separator || scan.comment() {
            if let Some((at, from)) = start.take() {
                out.push(Step { text: command.get(from..i)?.trim(), at, heredoc });
            }
            heredoc = false;
            if c == b'|' {
                scan.i += 2;
            } else if c == b')' {
                scan.i += 1;
            } else {
                scan.step(0)?;
            }
        } else if c == b'(' && scan.at(1) != Some(b'(') && start.is_none_or(|(_, from)| command.get(from..i).is_some_and(opens_group)) {
            // A subshell: its commands are steps too.
            start = Some((start.map_or(i, |(at, _)| at), i));
            scan.i += 1;
        } else {
            if start.is_none() && !c.is_ascii_whitespace() {
                start = Some((i, i));
            }
            heredoc |= scan.heredoc();
            scan.step(0)?;
        }
    }
    if !scan.heredocs.is_empty() {
        return None;
    }
    if let Some((at, from)) = start {
        out.push(Step { text: command.get(from..)?.trim(), at, heredoc });
    }
    Some(out)
}

/// Whether a `(` after this much of a step opens a subshell.
fn opens_group(before: &str) -> bool {
    before.ends_with([' ', '\t']) && LEAD.contains(&before.trim())
}

/// Moves over shell text a construct at a time. It stops only before or after
/// ASCII bytes where text is cut, so cuts are character boundaries.
struct Scan<'a> {
    s: &'a [u8],
    i: usize,
    /// Heredocs whose bodies start at the next line: the word that ends each, and whether tabs before it are dropped.
    heredocs: Vec<(Vec<u8>, bool)>,
}

impl Scan<'_> {
    fn at(&self, ahead: usize) -> Option<u8> {
        self.s.get(self.i + ahead).copied()
    }

    fn comment(&self) -> bool {
        self.at(0) == Some(b'#') && (self.i == 0 || matches!(self.s[self.i - 1], b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'('))
    }

    fn heredoc(&self) -> bool {
        self.s[self.i..].starts_with(b"<<") && self.at(2) != Some(b'<')
    }

    /// Over the next character, or the whole quote, group, comment or (from a line end) heredoc bodies. `None`: not closed.
    fn step(&mut self, depth: usize) -> Option<()> {
        if depth > DEPTH {
            return None;
        }
        if self.comment() {
            while self.at(0).is_some_and(|c| c != b'\n') {
                self.i += 1;
            }
            return Some(());
        }
        if self.s[self.i..].starts_with(b"<<") {
            if self.heredoc() {
                return self.open_heredoc();
            }
            self.i += 3;
            return Some(());
        }
        let c = self.at(0)?;
        self.i += 1;
        match c {
            b'\\' => self.i += usize::from(self.at(0).is_some()),
            b'\'' => {
                while self.at(0)? != b'\'' {
                    self.i += 1;
                }
                self.i += 1;
            }
            b'"' | b'`' => {
                while self.at(0)? != c {
                    match self.at(0)? {
                        b'\\' => self.i += 2,
                        b'$' if self.at(1) == Some(b'(') => {
                            self.i += 1;
                            self.step(depth + 1)?;
                        }
                        _ => self.i += 1,
                    }
                }
                self.i += 1;
            }
            // Arithmetic: `<<` is a shift in it.
            b'(' if self.at(0) == Some(b'(') => {
                while !(self.at(0)? == b')' && self.at(1)? == b')') {
                    self.i += 1;
                }
                self.i += 2;
            }
            b'(' => {
                while self.at(0)? != b')' {
                    self.step(depth + 1)?;
                }
                self.i += 1;
            }
            b'\n' => self.skip_bodies()?,
            _ => {}
        }
        Some(())
    }

    fn open_heredoc(&mut self) -> Option<()> {
        self.i += 2;
        let tabs = self.at(0) == Some(b'-');
        self.i += usize::from(tabs);
        while matches!(self.at(0), Some(b' ' | b'\t')) {
            self.i += 1;
        }
        let mut end = Vec::new();
        while let Some(c) = self.at(0).filter(|c| !c.is_ascii_whitespace() && !b";&|<>()".contains(c)) {
            end.extend((!matches!(c, b'\'' | b'"' | b'\\')).then_some(c));
            self.i += 1;
        }
        if end.is_empty() {
            return None;
        }
        self.heredocs.push((end, tabs));
        Some(())
    }

    fn skip_bodies(&mut self) -> Option<()> {
        for (end, tabs) in std::mem::take(&mut self.heredocs) {
            loop {
                let rest = self.s.get(self.i..).filter(|r| !r.is_empty())?;
                let len = rest.iter().position(|c| *c == b'\n').unwrap_or(rest.len());
                let mut line = &rest[..len];
                while tabs && line.first() == Some(&b'\t') {
                    line = &line[1..];
                }
                self.i += len;
                if line.strip_suffix(b"\r").unwrap_or(line) == end {
                    break;
                }
                self.i += 1;
            }
            // Before the next body, over this one's last line end; after the last, it separates steps.
            self.i += usize::from(self.at(0).is_some());
        }
        Some(())
    }
}

#[derive(Debug, PartialEq)]
enum Token {
    /// Its text without quotes, and whether it had any.
    Word(String, bool),
    /// `>`, `2>`, `<<`…: the next word is its file.
    Redirect(String),
    Pipe,
}

fn tokens(step: &str) -> Vec<Token> {
    fn flush(word: &mut Option<(String, bool)>, out: &mut Vec<Token>) {
        out.extend(word.take().map(|(text, quoted)| Token::Word(text, quoted)));
    }
    let mut out = Vec::new();
    let mut word: Option<(String, bool)> = None;
    let (mut quote, mut depth) = (None, 0usize);
    let mut chars = step.trim_start_matches(['(', ' ']).chars().peekable();
    while let Some(c) = chars.next() {
        if quote == Some(c) {
            quote = None;
        } else if quote.is_some() {
            word.get_or_insert_default().0.push(c);
        } else if matches!(c, '\'' | '"' | '`') {
            quote = Some(c);
            word.get_or_insert_default().1 = true;
        } else if c == '\\' {
            if let Some(c) = chars.next().filter(|c| *c != '\n') {
                word.get_or_insert_default().0.push(c);
            }
        } else if depth > 0 || c == '(' {
            depth = if c == '(' { depth + 1 } else { depth - usize::from(c == ')') };
            word.get_or_insert_default().0.push(c);
        } else if c.is_whitespace() {
            flush(&mut word, &mut out);
        } else if c == '|' {
            flush(&mut word, &mut out);
            chars.next_if_eq(&'&');
            out.push(Token::Pipe);
        } else if matches!(c, '<' | '>') {
            // `2>`, `&>`: what is redirected belongs to the redirection.
            let mut op = word.take_if(|(w, _)| w == "&" || w.chars().all(|c| c.is_ascii_digit())).map_or(String::new(), |(w, _)| w);
            flush(&mut word, &mut out);
            op.push(c);
            while let Some(c) = chars.next_if(|c| matches!(c, '<' | '>' | '&' | '-' | '|')) {
                op.push(c);
            }
            out.push(Token::Redirect(op));
        } else {
            word.get_or_insert_default().0.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

fn base(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().filter(|b| !b.is_empty()).unwrap_or(path)
}

/// A plain word: a subcommand, a file, a package.
fn plain(word: &str) -> bool {
    !word.is_empty() && !word.starts_with('-') && word.len() <= 60 && word.chars().all(|c| c.is_alphanumeric() || "._-/:@~".contains(c))
}

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// A step in a few words, and whether its own text says it as well (it needs no rewriting).
fn describe(tokens: &[Token], heredoc: bool) -> Option<(String, bool)> {
    let mut stages: Vec<&[Token]> = tokens.split(|t| *t == Token::Pipe).collect();
    let program = |stage: &[Token]| if let Some(Token::Word(w, _)) = stage.first() { base(w).to_owned() } else { String::new() };
    while stages.len() > 1 && stages.last().is_some_and(|s| FILTERS.contains(&program(s).as_str())) {
        stages.pop();
    }
    if stages.len() > 1 && matches!(program(stages[0]).as_str(), "cat" | "echo" | "printf") {
        stages.remove(0);
    }
    // Its words, and the file its output goes to.
    let (mut words, mut target) = (Vec::new(), None);
    let mut stage = stages.first()?.iter();
    while let Some(token) = stage.next() {
        match token {
            Token::Word(w, quoted) => words.push((w.as_str(), *quoted)),
            Token::Redirect(op) => {
                if let Some(Token::Word(file, _)) = stage.next()
                    && matches!(op.as_str(), ">" | ">>" | ">|" | "1>")
                    && !file.starts_with("/dev/")
                {
                    target = Some(file.as_str());
                }
            }
            Token::Pipe => {}
        }
    }
    let mut lead = false;
    loop {
        let skip = match words.first()? {
            (w, false) if LEAD.contains(w) || assignment(w) => 1,
            ("timeout", _) if words.len() > 2 => 2,
            (w, _) if assignment(w) => 1,
            _ => break,
        };
        lead |= !assignment(words[0].0);
        words.drain(..skip);
    }
    let mut program = base(words[0].0);
    if program == "tee" && heredoc {
        target = target.or(words.iter().skip(1).map(|w| w.0).find(|w| plain(w)));
    }
    if let Some(file) = target.filter(|_| matches!(program, "echo" | "printf") || (heredoc && matches!(program, "cat" | "tee"))) {
        return Some((if plain(file) { format!("write {}", base(file)) } else { "write file".into() }, false));
    }
    if SETUP.contains(&program) || NOISE.contains(&program) || program.starts_with("((") {
        return None;
    }
    let inline = match program {
        "python" | "python3" | "bash" | "sh" | "zsh" => Some('c'),
        "node" | "bun" | "deno" | "ruby" | "perl" | "osascript" => Some('e'),
        _ => None,
    };
    let flag = |c: char| words.iter().skip(1).any(|(w, q)| !q && w.starts_with('-') && !w.starts_with("--") && w.len() <= 4 && w.ends_with(c));
    if inline.is_some_and(|c| heredoc || flag(c)) {
        return Some((format!("{program} script"), false));
    }
    let mut args = Vec::new();
    let mut rest = words.iter().skip(1);
    while let Some((w, quoted)) = rest.next() {
        if VALUED.contains(w) {
            rest.next();
        } else if !quoted && plain(w) {
            args.push(base(w));
        }
    }
    // Through a package manager: what it runs.
    let script = matches!((program, args.first()), ("bun" | "npm" | "pnpm" | "yarn", Some(&"run")));
    let runner = match (program, args.first()) {
        ("bunx" | "npx" | "pnpx" | "uvx", _) => 0,
        ("bun", Some(&"x")) | ("pnpm" | "npm" | "yarn", Some(&("exec" | "dlx"))) | ("uv" | "poetry", Some(&"run")) => 1,
        _ if script => 1,
        _ => usize::MAX,
    };
    if let Some(run) = args.get(runner).copied() {
        program = run;
        args.drain(..=runner);
        if script {
            args.clear();
        }
    }
    if matches!(program, "tsc" | "tsgo" | "vue-tsc") || args.first() == Some(&"typecheck") {
        return Some(("typecheck".into(), !lead));
    }
    let take = if program == "gh" { 2 } else { 1 };
    let short = std::iter::once(program).chain(args.into_iter().take(take)).collect::<Vec<_>>().join(" ");
    Some((short, !lead && !heredoc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_says_its_steps() {
        let command = "cd ../pager-wt/github-app; cat > /tmp/gh6.py <<'E'\nimport re\ns = open('a.ts').read()  # it's; a && b\nE\n\
            python3 /tmp/gh6.py && bunx biome check --write src 2>&1 | tail -5\n\
            for p in api web; do (cd ../$p && bunx tsc --noEmit | head -20); done\nbun run typecheck\necho done\nbun test 2>&1 | tail -20";
        assert_eq!(label(command), "write gh6.py, python3 gh6.py, biome check, typecheck, bun test");
        assert_eq!(
            label("set -e\nexport CEF_PATH=\"$(scripts/fetch-cef.sh)\"\n# lint\ncargo clippy -p a --all-targets\ncargo test -p a\ncargo test -p b"),
            "cargo clippy, cargo test"
        );
        assert_eq!(
            label("git -C ../x status --short; pnpm --filter web build && ./node_modules/.bin/eslint src; gh pr view 12 --json title | jq .title"),
            "git status, pnpm build, eslint src, gh pr view"
        );
    }

    #[test]
    fn simple_commands_keep_their_text() {
        for command in [
            "ls",
            "cargo test -p app",
            "cargo te",
            "a && b; c",
            "FOO=1 make -j8 2>&1 | tail -5",
            "for f in *.rs; do wc -l $f; done",
            "(cd x && make)",
            "cd x",
            "echo hi",
            "rg 'a;b' \"c && d\"",
            "grep -n \"it's\" a.txt",
            "",
        ] {
            assert_eq!(label(command), command);
        }
    }

    #[test]
    fn setup_before_a_command_goes() {
        assert_eq!(label("cd ../app && cargo test -p app --lib"), "cargo test -p app --lib");
        assert_eq!(label("set -euo pipefail\n\n# build it\nexport A=B\ncd x\nmake -j8 all # now"), "make -j8 all # now");
        assert_eq!(label("cd x || exit 1; make"), "make");
        assert_eq!(label("(cd x\nmake -j8 all)"), "make -j8 all");
        assert_eq!(label("cd x\nexport A=1"), "cd x");
        assert_eq!(label("cargo build \\\n  --release"), "cargo build    --release");
    }

    #[test]
    fn heredocs_collapse() {
        assert_eq!(label("python3 - <<'E'\nprint(1); x && y\nE"), "python3 script");
        assert_eq!(label("cat > src/a.rs <<'E'\nfn main() {}\nE"), "write a.rs");
        assert_eq!(label("cat <<-\"END\" >> b.txt\n\tx\n\tEND\n"), "write b.txt");
        assert_eq!(label("tee c.txt <<E >/dev/null\nx\nE\n"), "write c.txt");
        assert_eq!(label("cat <<A > a <<B\n1\nA\n2\nB\nmake"), "write a, make");
        assert_eq!(label("git add -A\ngit commit -m \"$(cat <<'E'\nsay \"hi\"; don't && stop\nE\n)\"\ngit push"), "git add, git commit, git push");
        assert_eq!(label("python3 -c '\nimport os\n'"), "python3 script");
        assert_eq!(label("cat <<< 'x' | wc -c"), "cat <<< 'x' | wc -c");
        assert_eq!(label("echo $((1<<2))\nmake"), "make");
    }

    #[test]
    fn odd_input_falls_back_to_its_first_meaningful_line() {
        assert_eq!(label("cd x; cat > /tmp/a.py <<'E'\nimport os"), "cat > /tmp/a.py <<'E'");
        assert_eq!(label("# go\ncd x\necho 'open\nmake"), "echo 'open");
        assert_eq!(label("cd 'a;b' && echo \"x\nmake"), "cd 'a;b' && echo \"x");
        assert_eq!(label("f() {\n  make\n}\nf"), "f() {");
        assert_eq!(label("case $1 in\n a) make;;\nesac"), "case $1 in");
        assert_eq!(label(&format!("make\n{}", "x".repeat(MAX))), "make");
        assert_eq!(label(&"$(".repeat(5_000)), "$(".repeat(5_000));
    }

    #[test]
    fn it_never_panics() {
        let pieces = [
            "'", "\"", "`", "\\", "$(", "(", ")", "((", "))", "<<", "<<-", "<<<", "E", "\n", "é", "日本", "🦀", " ", ";", "&", "&&", "|", "||", ">",
            "#", "cat", "cd", "=", "\t", "-c", "python3", "timeout", "bunx", "run", "tee", "\u{1b}[", "\r",
        ];
        let mut seed = 7u64;
        for _ in 0..50_000 {
            let mut text = String::new();
            for _ in 0..12 {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                text.push_str(pieces[usize::try_from(seed >> 33).unwrap() % pieces.len()]);
            }
            let shown = label(&text);
            assert!(!shown.contains('\n'), "{text:?} -> {shown:?}");
            assert!(text.trim().is_empty() || !shown.is_empty(), "{text:?}");
            let _ = last_line(&text);
        }
    }

    #[test]
    fn the_last_output_line() {
        assert_eq!(last_line("a\n  Checked 5 files \n\n  \n").as_deref(), Some("Checked 5 files"));
        assert_eq!(last_line("\u{1b}[32m✓\u{1b}[0m done\u{1b}]0;title\u{7}\n\u{1b}[2K\n").as_deref(), Some("✓ done"));
        assert_eq!(last_line("10%\r50%\r").as_deref(), Some("50%"));
        assert_eq!(last_line(" \n\n"), None);
    }
}
