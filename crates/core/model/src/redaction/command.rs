//! A command for display that shows only what is safe by its shape: programs,
//! the first words of known ones, and the names of options. All else is `…`.
//! Nothing here looks for secrets.

use std::sync::LazyLock;

use regex::Regex;

use super::{compile, text};

/// Programs whose first two words say what they do. One that is missing only
/// shows less. The words of others, such as `echo`, can be a secret.
static KNOWN: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"^(?:.*/)?(bash|bazel|brew|bun|bundle|cargo|cmake|composer|deno|docker|dotnet|flutter|gh|git|go|gradlew?|helm|jj|just|kubectl|make|mix|mvn|ninja|nix|node|npm|npx|nx|php|pip|pnpm|podman|poetry|pytest|python3?|rake|ruby|rustup|sbt|sh|swift|terraform|turbo|uv|vitest|xcodebuild|yarn|zig)$",
    )
});
static PROGRAM: LazyLock<Regex> = LazyLock::new(|| compile(r"^(?:.*/)?([A-Za-z0-9_.+-]+)$"));
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| compile(r"^([A-Za-z_][A-Za-z0-9_]*=)"));
/// Lower-case letters: no key or token looks like that.
static PLAIN: LazyLock<Regex> = LazyLock::new(|| compile(r"^([a-z][a-z_./:-]*)$"));
static OPTION: LazyLock<Regex> = LazyLock::new(|| compile(r"^(--[a-z][a-z_-]*(?:=|$)|-[A-Za-z])"));
/// A shell word, or what separates commands. Only a shell could tell how the
/// command goes on after an escape, a substitution or a quoted script.
static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"^(?:(?:[;|&]|\r?\n)(?:[;|&\t ]|\r?\n)*|(?:[^\s;|&<>()\\`{#'"]|'[^\s'\\`$]*'|"[^\s"\\`$]*")+)"#,
    )
});

/// A shell command as it was written, up to its first redirection, script,
/// substitution or comment. A line end separates commands as `;` does.
#[must_use]
pub fn command(input: &str) -> String {
    let mut rest = input.trim();
    let tokens = std::iter::from_fn(|| {
        let end = TOKEN.find(rest).map_or(0, |token| token.end());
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
    /// A known program that the last one starts, as `timeout` does.
    Started,
    /// One of so many words of a known program.
    Words(u8),
    Value,
}

fn show<'a>(words: impl Iterator<Item = &'a str>, shell: bool) -> String {
    let (mut shown, mut next) = (Vec::<String>::new(), Next::Program);
    for word in words {
        let part = |rule: &Regex| Some(rule.captures(word)?[1].to_owned());
        // A name with `…` for the value that is attached to it.
        let named = |rule| {
            let name = part(rule)?;
            let value = name.ends_with('=') || name.len() < word.len();
            Some(name + if value { "…" } else { "" })
        };
        let piece;
        (piece, next) = match next {
            _ if shell && word.starts_with([';', '|', '&', '\r', '\n']) => {
                let signs: String = word.chars().filter(|ch| ";|&".contains(*ch)).collect();
                let line_end = signs.is_empty().then(|| ";".into());
                (line_end.or(Some(signs)), Next::Program)
            }
            Next::Program | Next::Started if KNOWN.is_match(word) => (part(&KNOWN), Next::Words(2)),
            Next::Program if shell && ASSIGNMENT.is_match(word) => (named(&ASSIGNMENT), next),
            Next::Program => (part(&PROGRAM).map(|name| text(&name)), Next::Started),
            Next::Started if !word.starts_with('-') => (None, next),
            Next::Words(left @ 1..) if PLAIN.is_match(word) => {
                (Some(text(word)), Next::Words(left - 1))
            }
            _ => (named(&OPTION), Next::Value),
        };
        let hidden = shown.last().is_some_and(|last| last == "…");
        if piece.is_some() || !hidden {
            shown.push(piece.unwrap_or_else(|| "…".into()));
        }
    }
    shown.join(" ")
}
