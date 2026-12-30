//! A command for display, as an outline that shows words by their shape:
//! programs, the first words of known ones, and the names of options. All else
//! is `…`. Nothing here looks for secrets, so one that has the shape of such a
//! word still shows (spec 04 §5).

use std::sync::LazyLock;

use regex::Regex;

use super::{compile, text};

/// The most bytes of a word, and of an outline before its last word.
const WORD_BYTES: usize = 64;
const ENOUGH: usize = 1024;

/// Programs whose first two words say what they do. One that is missing only
/// shows less. The words of others, such as `echo`, can be a secret.
static KNOWN: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"^(?:[^=]*/)?(bash|bazel|brew|bun|bundle|cargo|cmake|composer|deno|docker|dotnet|flutter|gh|git|go|gradlew?|helm|jj|just|kubectl|make|mix|mvn|ninja|nix|node|npm|npx|nx|php|pip|pnpm|podman|poetry|pytest|python3?|rake|ruby|rustup|sbt|sh|swift|terraform|turbo|uv|vitest|xcodebuild|yarn|zig)$",
    )
});
static PROGRAM: LazyLock<Regex> =
    LazyLock::new(|| compile(r"^(?:[^=]*/)?([A-Za-z0-9_.+][A-Za-z0-9_.+-]*)$"));
static ASSIGNMENT: LazyLock<Regex> =
    LazyLock::new(|| compile(r"^([A-Za-z_][A-Za-z0-9_]*)(?:\[[^=]*\])?\+?="));
/// What starts the program that follows it.
static WRAPPER: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"^(?:[^=]*/)?(!|do|elif|else|env|exec|if|nice|nohup|sudo|then|time|timeout|until|while)$",
    )
});
/// What may stand between the two: a number, as in `timeout 60`, or a variable.
static BETWEEN: LazyLock<Regex> =
    LazyLock::new(|| compile(r"^(?:[0-9.]+[smhd]?$|[A-Za-z_][A-Za-z0-9_]*=)"));
/// Such as `nextest` or `build:web`. Few keys or tokens look like that.
static PLAIN: LazyLock<Regex> = LazyLock::new(|| compile(r"^([a-z][a-z:-]*)$"));
static OPTION: LazyLock<Regex> = LazyLock::new(|| compile(r"^(--[a-z][a-z_-]*(?:=|$)|-[A-Za-z])"));
/// A shell word, or what separates commands. Only a shell could tell how the
/// command goes on after an escape, a substitution or a quoted script.
static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"^(?:(?:[;|&]|\r?\n)(?:[;|&\t ]|\r?\n)*|(?:[^\s;|&<>()\\`{#'"]|'[^\s'\\`$]*'|"[^\s"\\`$]*")+)"#,
    )
});

/// A word after which `;`, `|`, `&` and line ends may separate no commands: the
/// patterns of a `case`, and whatever an open bracket holds, as in `[[ a && b ]]`,
/// `$[ a | b ]` and `A[ a | b ]=c`. The program `[` opens nothing.
static OPEN: LazyLock<Regex> =
    LazyLock::new(|| compile(r#"^case$|^.+\[[^\[\]'"]*$|\[[^\[\]'"]*[\['"]"#));

/// A shell command as it was written, up to its first redirection, script,
/// substitution, comment or open bracket, or the start of a `case`. A line end
/// separates commands as `;` does.
#[must_use]
pub fn command(input: &str) -> String {
    let (mut rest, mut open) = (input.trim(), false);
    let tokens = std::iter::from_fn(|| {
        let token = TOKEN.find(rest).filter(|_| !open);
        let end = token.map_or(0, |token| token.end());
        open = OPEN.is_match(&rest[..end]);
        // A word that goes on unread is not a plain one.
        let cut = rest[end..].starts_with(['\\', '`', '{', '\'', '"', '#']);
        let token = (!rest.is_empty()).then(|| &rest[..end + usize::from(cut && end > 0)]);
        rest = if end > 0 {
            rest[end..].trim_start_matches([' ', '\t'])
        } else {
            ""
        };
        token
    });
    show(tokens, true)
}

/// A program and its arguments that no shell reads.
#[must_use]
pub fn arguments<'a>(words: impl IntoIterator<Item = &'a str>) -> String {
    show(words.into_iter(), false)
}

/// What the next word can be.
#[derive(Clone, Copy)]
enum Next {
    Program,
    /// A known program, after a wrapper. Once an option was read, the next word
    /// may be its value.
    Wrapped {
        option: bool,
    },
    /// One of so many words of a known program.
    Words(u8),
    Value,
}

fn show<'a>(words: impl Iterator<Item = &'a str>, shell: bool) -> String {
    let wrapped = Next::Wrapped { option: false };
    let (mut shown, mut next) = (String::new(), Next::Program);
    for word in words {
        let part = |rule: &Regex| {
            let part = rule.captures(word)?.get(1)?.as_str();
            (part.len() <= WORD_BYTES).then(|| part.to_owned())
        };
        // The name of an option, with `…` for the value that is attached to it.
        let option = || {
            let name = part(&OPTION)?;
            let value = name.ends_with('=') || name.len() < word.len();
            Some(name + if value { "…" } else { "" })
        };
        let piece;
        (piece, next) = match next {
            _ if shell && word.starts_with([';', '|', '&', '\r', '\n']) => {
                let signs = word.chars().filter(|ch| ";|&".contains(*ch));
                let signs: String = signs.take(3).collect();
                let line_end = signs.is_empty().then(|| ";".into());
                (line_end.or(Some(signs)), Next::Program)
            }
            Next::Program if shell && ASSIGNMENT.is_match(word) => {
                (part(&ASSIGNMENT).map(|name| name + "=…"), next)
            }
            Next::Program | Next::Wrapped { option: false } if WRAPPER.is_match(word) => {
                (part(&WRAPPER), wrapped)
            }
            Next::Program | Next::Wrapped { option: false } if KNOWN.is_match(word) => {
                (part(&KNOWN), Next::Words(2))
            }
            Next::Program => (part(&PROGRAM).map(|name| text(&name)), Next::Value),
            Next::Wrapped { .. } if BETWEEN.is_match(word) => (None, wrapped),
            Next::Wrapped { .. } if word.starts_with('-') => {
                (option(), Next::Wrapped { option: true })
            }
            Next::Words(left @ 1..) if PLAIN.is_match(word) => {
                (part(&PLAIN).map(|word| text(&word)), Next::Words(left - 1))
            }
            _ => (option(), Next::Value),
        };
        if piece.is_some() || !(shown == "…" || shown.ends_with(" …")) {
            let space = if shown.is_empty() { "" } else { " " };
            shown = shown + space + piece.as_deref().unwrap_or("…");
        }
        if shown.len() >= ENOUGH {
            break;
        }
    }
    shown
}
