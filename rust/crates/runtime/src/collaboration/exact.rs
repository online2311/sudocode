//! Show a task exactly as it is, because the user decides by what they see.
use regex::{Captures, Regex};
use std::sync::LazyLock;

/// The flags of England, Scotland and Wales, the only emoji made of tag
/// characters.
const FLAG: &str = r"\x{1F3F4}\x{E0067}\x{E0062}(?:\x{E0065}\x{E006E}\x{E0067}|\x{E0073}\x{E0063}\x{E0074}|\x{E0077}\x{E006C}\x{E0073})\x{E007F}";

/// Characters that a terminal or a Markdown renderer hides, or that reorder the
/// text around them. A joiner or an emoji selector directly after a visible
/// character stays, because scripts and emoji need it.
static HIDDEN: LazyLock<Regex> = LazyLock::new(|| {
    const SET: &str = r"\p{DI}\p{Zl}\p{Zp}\x{FFF9}-\x{FFFB}\x{2800}\x{13430}-\x{1343F}";
    Regex::new(&format!(
        r"(?P<visible>{FLAG}|[^\p{{ASCII}}\p{{Cc}}{SET}](?:\x{{FE0F}}?\x{{200D}}|[\x{{FE0F}}\x{{200C}}]))|[{SET}]|[\p{{Cc}}--[\n\t]]"
    ))
    .expect("constant hidden character regex")
});

/// Unicode tag characters, which can spell out text that nobody sees.
static TAGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?P<visible>{FLAG})|[\x{{E0000}}-\x{{E007F}}]"))
        .expect("constant tag character regex")
});

fn replace(pattern: &Regex, text: &str, replacement: impl Fn(&str) -> String) -> String {
    let replace = |found: &Captures| match found.name("visible") {
        Some(visible) => visible.as_str().to_owned(),
        None => replacement(&found[0]),
    };
    pattern.replace_all(text, replace).into_owned()
}

/// `text` as it is taken in from the user or a peer. The members read it as it
/// is, and tag characters would tell them what the user cannot see.
pub(super) fn without_tags(text: &str) -> String {
    replace(&TAGS, text, |_| String::new())
}

/// `text` without hidden characters.
pub(super) fn without_hidden(text: &str) -> String {
    replace(&HIDDEN, text, |_| String::new())
}

/// `text` with every hidden character written out, such as `\u{202e}`.
pub(crate) fn reveal(text: &str) -> String {
    replace(&HIDDEN, text, |hidden| hidden.escape_unicode().to_string())
}

/// `text` on one line, so that it cannot start a list, a comment or anything
/// else that Markdown finds at the start of a line.
pub(crate) fn line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A name for a sentence or a status field, on one line and with nothing hidden.
#[must_use]
pub fn name(text: &str) -> String {
    reveal(&line(text))
}

/// An indented code block. Nothing in `text` can end it, unlike a fence, and
/// it also reads well where Markdown is not rendered.
pub(super) fn code_block(text: &str) -> String {
    let lines = text.lines().map(|line| match line.trim() {
        "" => String::new(),
        _ => format!("    {line}"),
    });
    lines.collect::<Vec<_>>().join("\n")
}
