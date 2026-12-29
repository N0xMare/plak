//! A shell command for display, without the secrets it names.
//!
//! The command is read word by word, as a shell reads it, so a secret is
//! hidden with its whole argument, however that is quoted. An argument that
//! holds a script or a document shows only up to its first secret. So does
//! all that follows a comment or the start of a here-document, where quotes
//! no longer pair up.

use std::sync::LazyLock;

use regex::Regex;

use super::{MARKER, compile, text};

/// Text past this is not read. No view shows as much of a command.
const ENOUGH: usize = 8 * 1024;

/// A variable, flag or parameter name that says its value is a secret.
const NAME: &str = r"(?:[A-Za-z0-9_.-]*(?:secrets?|token|passwords?|passwd|passphrase|bearer|api[_-]?keys?|(?:secret|private|access|signing|encryption)[_-]?key)|\b(?:[A-Za-z0-9_.-]*[_.-])?pass(?:in|out)?|[A-Za-z0-9_.-]*[_.-]pwd)";

/// `--password`, whose value is the next word.
static FLAG: LazyLock<Regex> = LazyLock::new(|| compile(&format!("(?i)^--?{NAME}$")));
/// The name alone, as in `config set token …`.
static BARE: LazyLock<Regex> = LazyLock::new(|| compile(&format!("(?i)^{NAME}$")));
/// Where a value follows its name: `NAME=value`, where the name may go on, as
/// `API_KEY_PROD` does; a quoted key; and a header or a line of a document.
static NAMED: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    [
        format!(
            r#"(?i)({NAME}(?:[_-][A-Za-z0-9_.-]*)?|[?&]auth)["'\])]*\s*(?:\+?=>?|:=)\s*([^\s=>])"#
        ),
        format!(r#"(?i)({NAME})\\*["']\s*:\s*(\S)"#),
        format!(
            r"(?im)^[ \t]*(?:- |-H[ \t]*|--header[= \t])?([A-Za-z0-9_-]*(?:authorization|cookie)|{NAME})[ \t]*:[ \t]*(\S)"
        ),
    ]
    .map(|rule| compile(&rule))
});
/// The same words within a script, read without its quotes: an option or `set`
/// before a name and its value, and what `curl` takes with a name before it.
static OPTION: LazyLock<Regex> = LazyLock::new(|| {
    compile(&format!(
        r"(?i)(?:(?:^|[\s(`{{;|&=])--?|\bset\s+)({NAME})\s+(\S)"
    ))
});
static CURL: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    [
        r"(?:^|[\s(`{;|&])(?:-[A-Za-z#]*[uUE]|--(?:proxy-)?(?:user|cert)\b)[\s=]*([^:\n]*):(\S?)",
        r"(?:^|[\s(`{;|&])(?:-b|--cookie)[\s=]+([^=\n]*)=(\S?)",
    ]
    .map(compile)
});
/// Names that go on to say the value is something about the secret.
const ABOUT_A_SECRET: [&str; 13] = [
    "file", "path", "dir", "url", "uri", "name", "type", "ttl", "limit", "count", "length", "size",
    "budget",
];
/// A word that is only a reference to a variable, after its opening quote.
static VARIABLE: LazyLock<Regex> = LazyLock::new(|| compile(r#"^\$(?:\w+|\{\w+\})"?$"#));
/// The same within a script, where more may follow.
static VARIABLE_IN_SCRIPT: LazyLock<Regex> =
    LazyLock::new(|| compile(r#"^\$(?:\w+|\{\w+\})"?(?:$|[\s;&|)])"#));
/// What `docker build --secret` takes: where a secret is, never its value.
static DOCKER_SECRET: LazyLock<Regex> = LazyLock::new(|| {
    let field = "(?:id|type|src|source|env|target|dst|required|mode|uid|gid)=[^,]*";
    compile(&format!("^{field}(?:,{field})*$"))
});

/// [`text`] for a shell command as it was written, before its line ends are
/// escaped. A command names secrets in shapes that are ordinary words in
/// prose, so these rules stay out of [`text`] and no stored transcript
/// changes with them.
#[must_use]
pub fn command(input: &str) -> String {
    let mut shown = String::new();
    let mut state = State::default();
    let (mut copied, mut at) = (0, 0);
    while shown.len() + (at - copied) < ENOUGH {
        match next(input, at) {
            Token::End => {
                at = input.len();
                break;
            }
            Token::Unpaired(start) => {
                at = input.len();
                if let Some(secret) = in_script(&input[start..]) {
                    shown.push_str(&input[copied..start + secret]);
                    shown.push_str(MARKER);
                    copied = at;
                }
                break;
            }
            Token::Operator { end, separates } => {
                state.operator(input.as_bytes()[end - 1], separates);
                at = end;
            }
            Token::Word(word) => {
                at = word.end;
                if let Some(secret) = state.secret(input, &word) {
                    shown.push_str(&input[copied..secret]);
                    shown.push_str(MARKER);
                    shown.push_str(&closing(input, word.start, secret));
                    copied = at;
                }
            }
        }
    }
    shown.push_str(&input[copied..at]);
    text(&shown)
}

/// [`command`] for a program and its arguments that no shell reads. Each one
/// is quoted where a shell would need it, so its bounds stay visible.
#[must_use]
pub fn arguments<'a>(words: impl IntoIterator<Item = &'a str>) -> String {
    let plain = |ch: char| ch.is_alphanumeric() || "@%+=:,./_-".contains(ch);
    let quoted: Vec<String> = words
        .into_iter()
        .map(|word| {
            if !word.is_empty() && word.chars().all(plain) {
                word.to_owned()
            } else {
                format!("'{}'", word.replace('\'', r"'\''"))
            }
        })
        .collect();
    command(&quoted.join(" "))
}

/// What the simple command read so far says about its next word.
#[derive(Default)]
struct State {
    program: Program,
    /// The next word is a redirection's file.
    file: bool,
    value: Option<Value>,
}

/// The program that takes the options, where it matters.
#[derive(Default, PartialEq)]
enum Program {
    #[default]
    Other,
    Curl,
    Docker,
    DockerBuild,
}

/// How the next word holds a secret.
#[derive(Clone, Copy)]
enum Value {
    Whole,
    /// `docker build --secret`.
    DockerSecret,
    /// Not itself: after `set`, it may name one.
    Setting,
    /// After the first of this character, as in `name:password`.
    After(char),
}

impl State {
    fn operator(&mut self, operator: u8, separates: bool) {
        if separates {
            *self = Self::default();
        } else {
            self.file = matches!(operator, b'<' | b'>') || self.file;
        }
    }

    /// Where the secret in `word` starts in `source`, if it holds one.
    fn secret(&mut self, source: &str, word: &Word) -> Option<usize> {
        let value = word.value.as_str();
        let live = |at: &usize| {
            let start = word.at[*at];
            VARIABLE.is_match(&source[start..word.end])
                && !closing(source, word.start, start).contains('\'')
        };
        let redirects = matches!(source.as_bytes().get(word.end), Some(b'<' | b'>'));
        let descriptor = redirects && value.bytes().all(|byte| byte.is_ascii_digit());
        if value.is_empty() || descriptor {
            return None;
        }
        let known = if std::mem::take(&mut self.file) {
            None
        } else {
            let expected = self.value.take();
            let setting = matches!(expected, Some(Value::Setting));
            let attached = self.option(value, setting);
            match expected {
                Some(Value::DockerSecret) if DOCKER_SECRET.is_match(value) => return None,
                Some(Value::Whole | Value::DockerSecret) => {
                    return (!live(&0)).then_some(word.at[0]);
                }
                Some(Value::After(mark)) => after_mark(value, 0, mark),
                Some(Value::Setting) | None => attached,
            }
        };
        let quoted = value.len() != word.end - word.start;
        let spaced = value.contains(|ch: char| ch.is_whitespace() || is_operator(ch));
        let found = known
            .into_iter()
            .chain(NAMED.iter().filter_map(|rule| named(rule, value, &live)))
            .filter(|at| !live(at))
            // The shared rules read a plain word right by themselves.
            .chain((quoted || spaced).then(|| shared(value)).flatten())
            .chain(spaced.then(|| in_script(value)).flatten())
            .min();
        found.map(|at| word.at[at])
    }

    /// Reads a word as a program or an option. It answers where the secret of
    /// an option starts that holds its own value.
    fn option(&mut self, word: &str, setting: bool) -> Option<usize> {
        match word.rsplit('/').next() {
            Some("curl") => self.program = Program::Curl,
            Some("docker" | "podman" | "buildah" | "nerdctl") if self.program == Program::Other => {
                self.program = Program::Docker;
            }
            Some("build" | "bud") if self.program == Program::Docker => {
                self.program = Program::DockerBuild;
            }
            Some("set") => self.value = Some(Value::Setting),
            _ => {}
        }
        if self.program == Program::DockerBuild && word == "--secret" {
            self.value = Some(Value::DockerSecret);
        } else if (FLAG.is_match(word) && !word.starts_with("--no-"))
            || (setting && BARE.is_match(word))
        {
            self.value = Some(Value::Whole);
        } else if self.program == Program::Curl {
            return self.curl_option(word);
        }
        None
    }

    fn curl_option(&mut self, word: &str) -> Option<usize> {
        let name = word.split('=').next().unwrap_or(word);
        self.value = match name {
            "--user" | "--proxy-user" | "--cert" | "--proxy-cert" | "-E" => Some(Value::After(':')),
            "--cookie" | "-b" => Some(Value::After('=')),
            "--oauth2-bearer" => Some(Value::Whole),
            _ => None,
        };
        if self.value.is_some() {
            if name.len() == word.len() {
                return None;
            }
            self.value = None;
            return after_mark(word, name.len() + 1, ':');
        }
        // `-u` may end a row of short options, and its value may follow it.
        let short = word.starts_with('-') && !word.starts_with("--");
        let user = word.find(['u', 'U']).filter(|_| short)? + 1;
        if user == word.len() {
            self.value = Some(Value::After(':'));
            return None;
        }
        after_mark(word, user, ':')
    }
}

/// Where the secret starts after `mark`. Without one there, the name before it
/// is the secret, as in `curl -u key:`.
fn after_mark(value: &str, start: usize, mark: char) -> Option<usize> {
    let at = start + value[start..].find(mark)? + mark.len_utf8();
    Some(if at < value.len() { at } else { start })
}

/// Where the value starts that `rule` finds after the name of a secret.
fn named(rule: &Regex, value: &str, live: &dyn Fn(&usize) -> bool) -> Option<usize> {
    rule.captures_iter(value).find_map(|caps| {
        let (name, secret) = (caps.get(1)?.as_str(), caps.get(2)?.start());
        let last = name.rsplit(['_', '-']).next()?;
        let about = ABOUT_A_SECRET
            .iter()
            .any(|word| last.eq_ignore_ascii_case(word));
        (!about && !live(&secret)).then_some(secret)
    })
}

/// Where the shared rules first change `value`.
fn shared(value: &str) -> Option<usize> {
    let shown = text(value);
    let changed = value
        .char_indices()
        .zip(shown.chars())
        .find(|((_, left), right)| left != right);
    (shown != value).then(|| changed.map_or(0, |((at, _), _)| at))
}

/// Where the first secret in a script or a document starts. Its own quotes
/// may not pair up, so the text is read without any.
fn in_script(value: &str) -> Option<usize> {
    let (mut bare, mut at) = (String::with_capacity(value.len()), Vec::new());
    for (start, ch) in value.char_indices() {
        if !matches!(ch, '\'' | '"' | '\\') {
            bare.push(ch);
            at.extend(std::iter::repeat_n(start, ch.len_utf8()));
        }
    }
    // Between single quotes a `$` is only a character.
    let literal = value.contains('\'');
    let live = |bare: &usize| {
        let start = at[*bare];
        !literal && !value[..start].ends_with('\\') && VARIABLE_IN_SCRIPT.is_match(&value[start..])
    };
    let curl = |rule: &Regex| {
        rule.captures_iter(&bare).find_map(|caps| {
            let (name, secret) = (caps.get(1)?, caps.get(2)?);
            // `-u name https://…` gives no password.
            let address = name.as_str().ends_with("http") || name.as_str().ends_with("https");
            let secret = if secret.is_empty() { name } else { secret };
            (!address && !secret.is_empty() && !live(&secret.start())).then(|| secret.start())
        })
    };
    let curls = CURL.iter().filter(|_| bare.contains("curl"));
    let quoted_key = named(&NAMED[1], value, &|_| false);
    NAMED
        .iter()
        .chain([&*OPTION])
        .filter_map(|rule| named(rule, &bare, &live))
        .chain(curls.filter_map(curl))
        .map(|bare| at[bare])
        .chain(quoted_key)
        .chain(shared(value))
        .min()
}

/// One word: what the program gets, and where each of its bytes is written.
struct Word {
    start: usize,
    end: usize,
    value: String,
    at: Vec<usize>,
    /// The quotes and substitutions still open at the end.
    open: Vec<Open>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Open {
    Single,
    Ansi,
    Double,
    Parenthesis,
    Brace,
    Backtick,
}

enum Token {
    Word(Word),
    /// One byte of an operator, and whether another command starts after it.
    Operator {
        end: usize,
        separates: bool,
    },
    /// A comment or a here-document starts here. Its quotes need not pair up.
    Unpaired(usize),
    End,
}

fn is_operator(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | ';' | '|' | '&' | '(' | ')' | '<' | '>')
}

/// The token at `at` or after it.
fn next(source: &str, mut at: usize) -> Token {
    let bytes = source.as_bytes();
    loop {
        let rest = &source[at..];
        if let Some(line) = ["\\\n", "\\\r\n"]
            .iter()
            .find(|end| rest.starts_with(**end))
        {
            at += line.len();
        } else if rest.starts_with([' ', '\t']) {
            at += 1;
        } else {
            break;
        }
    }
    let rest = &source[at..];
    let Some(first) = rest.chars().next() else {
        return Token::End;
    };
    let document = rest.starts_with("<<") && !rest.starts_with("<<<");
    if first == '#' || document {
        return Token::Unpaired(at);
    }
    if rest.starts_with("<<<") {
        return Token::Operator {
            end: at + 3,
            separates: false,
        };
    }
    if is_operator(first) {
        // `2>&1` and `&>file` go on with their command.
        let redirects = |byte: Option<&u8>| matches!(byte, Some(b'<' | b'>'));
        let joined =
            first == '&' && (redirects(bytes.get(at + 1)) || redirects(bytes[..at].last()));
        return Token::Operator {
            end: at + 1,
            separates: !joined && !matches!(first, '<' | '>'),
        };
    }
    Token::Word(word(source, at))
}

fn word(source: &str, start: usize) -> Word {
    let mut word = Word {
        start,
        end: source.len(),
        value: String::new(),
        at: Vec::new(),
        open: Vec::new(),
    };
    // Within a substitution the text stays as it is, for its own reading.
    let mut raw = 0_usize;
    let mut chars = source[start..]
        .char_indices()
        .map(|(at, ch)| (start + at, ch))
        .peekable();
    while let Some((at, ch)) = chars.next() {
        let top = word.open.last().copied();
        let following = chars.peek().map(|(_, ch)| *ch);
        let mut push = |ch: char, at: usize| {
            word.value.push(ch);
            word.at.extend(std::iter::repeat_n(at, ch.len_utf8()));
        };
        if top.is_none() {
            let array = ch == '(' && source[start..at].ends_with('=');
            let ends = ch == ' ' || ch == '\t' || is_operator(ch);
            if ends && !array {
                word.end = at;
                break;
            }
        }
        // What this character opens, with how many characters.
        let substitution = match (ch, following) {
            ('$', Some('(')) => Some((Open::Parenthesis, 2)),
            ('$', Some('{')) => Some((Open::Brace, 2)),
            ('`', _) if top != Some(Open::Backtick) => Some((Open::Backtick, 1)),
            _ => None,
        };
        let (opens, closes, escapes) = match top {
            Some(Open::Single) => (None, ch == '\'', false),
            Some(Open::Ansi) => (None, ch == '\'', ch == '\\'),
            Some(Open::Double) => {
                let special = matches!(following, Some('"' | '\\' | '$' | '`' | '\n'));
                (substitution, ch == '"', ch == '\\' && special)
            }
            _ => {
                let quote = match (ch, following) {
                    ('\'', _) => Some((Open::Single, 1)),
                    ('"', _) => Some((Open::Double, 1)),
                    ('$', Some('\'')) => Some((Open::Ansi, 2)),
                    ('(', _) if top.is_none() || top == Some(Open::Parenthesis) => {
                        Some((Open::Parenthesis, 1))
                    }
                    _ => None,
                };
                let closes = match top {
                    Some(Open::Parenthesis) => ch == ')',
                    Some(Open::Brace) => ch == '}',
                    Some(Open::Backtick) => ch == '`',
                    _ => false,
                };
                (quote.or(substitution), closes, ch == '\\')
            }
        };
        let group = |open| matches!(open, Open::Parenthesis | Open::Brace | Open::Backtick);
        if escapes {
            if raw > 0 {
                push(ch, at);
            }
            match chars.next() {
                Some((next, ch)) if raw > 0 => push(ch, next),
                Some((_, '\n')) => {}
                Some((_, ch)) => push(ch, at),
                None if raw == 0 => push(ch, at),
                None => {}
            }
        } else if closes {
            if raw > 0 {
                push(ch, at);
            }
            if word.open.pop().is_some_and(group) {
                raw -= 1;
            }
        } else if let Some((open, length)) = opens {
            raw += usize::from(group(open));
            if raw > 0 {
                push(ch, at);
            }
            if length == 2
                && let Some((at, ch)) = chars.next()
                && raw > 0
            {
                push(ch, at);
            }
            word.open.push(open);
        } else {
            push(ch, at);
        }
    }
    word
}

/// What closes the quotes and substitutions a word has open at `end`.
fn closing(source: &str, start: usize, end: usize) -> String {
    word(&source[..end], start)
        .open
        .iter()
        .rev()
        .map(|open| match open {
            Open::Single | Open::Ansi => '\'',
            Open::Double => '"',
            Open::Parenthesis => ')',
            Open::Brace => '}',
            Open::Backtick => '`',
        })
        .collect()
}
