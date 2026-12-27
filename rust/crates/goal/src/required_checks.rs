//! Find the commands in a verification text, which a model or a person wrote as
//! Markdown. A fenced block holds one command per line. Elsewhere a code span is
//! one command.

/// Every command once, in order.
pub(crate) fn parse(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut paragraph = String::new();
    let mut lines = text.lines().map(|line| match line.trim() {
        ">" => "",
        line => line.strip_prefix("> ").map_or(line, str::trim_start),
    });
    while let Some(line) = lines.next() {
        let item = list_item(line);
        if line.is_empty() || item.is_some() {
            spans(&std::mem::take(&mut paragraph), &mut found);
        }
        let line = item.unwrap_or(line);
        let fence = opening_fence(line).filter(|(before, fence, info)| {
            // It can also end a span that an earlier line started.
            let ends_span = !before.is_empty() || info.is_empty();
            !(ends_span && spans(&format!("{paragraph}{before}"), &mut Vec::new()) == Some(*fence))
        });
        let Some((before, fence, info)) = fence else {
            paragraph.push_str(line);
            paragraph.push(' ');
            continue;
        };
        paragraph.push_str(before);
        spans(&std::mem::take(&mut paragraph), &mut found);
        let mut block = Vec::new();
        // One word names the language. More is a command on the same line.
        if info.contains(char::is_whitespace) {
            block.push(info);
        }
        for line in lines.by_ref() {
            let code = line.trim_end_matches('`');
            if line.len() - code.len() >= fence {
                block.push(code);
                break;
            }
            block.push(line);
        }
        commands(&block, &mut found);
    }
    spans(&paragraph, &mut found);
    let mut checks: Vec<String> = Vec::new();
    for command in found.iter().map(|command| command.trim()) {
        if !command.is_empty() && !checks.iter().any(|check| check == command) {
            checks.push(command.to_owned());
        }
    }
    checks
}

/// What follows the marker of a list item.
fn list_item(line: &str) -> Option<&str> {
    let number = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let marker: &[&str] = if number.len() < line.len() {
        &[". ", ") "]
    } else {
        &["- ", "* ", "+ "]
    };
    marker
        .iter()
        .find_map(|marker| number.strip_prefix(marker))
        .map(str::trim_start)
}

/// The text before a fence, its length and what follows it. A fence can end a
/// sentence. Otherwise backticks inside a line belong to a code span.
fn opening_fence(line: &str) -> Option<(&str, usize, &str)> {
    let (before, mark) = line.split_at(line.find("```")?);
    let info = mark.trim_start_matches('`');
    let opens = !info.contains('`') && (before.is_empty() || !info.contains(char::is_whitespace));
    opens.then(|| (before, mark.len() - info.len(), info))
}

/// A code span ends at a run of exactly as many backticks as it started with.
/// Any other run is text. Returns the length of the last run that nothing ended.
fn spans(mut text: &str, found: &mut Vec<String>) -> Option<usize> {
    let mut unended = None;
    while let Some(start) = text.find('`') {
        let body = text[start..].trim_start_matches('`');
        let fence = text.len() - start - body.len();
        text = body;
        unended = Some(fence);
        let mut at = 0;
        while let Some(next) = body[at..].find('`') {
            let end = at + next;
            let tail = body[end..].trim_start_matches('`');
            at = body.len() - tail.len();
            if at - end == fence {
                found.push(body[..end].to_owned());
                text = tail;
                unended = None;
                break;
            }
        }
    }
    unended
}

/// A trailing backslash continues a command, and a line that starts with `#` is
/// a comment. If a line starts with a `$` prompt, the lines without one are
/// output.
fn commands(lines: &[&str], found: &mut Vec<String>) {
    let prompts = lines.iter().any(|line| line.starts_with("$ "));
    let mut open = String::new();
    for line in lines {
        let mut line = *line;
        if open.is_empty() {
            match line.strip_prefix("$ ") {
                Some(command) => line = command,
                None if prompts || line.starts_with('#') => continue,
                None => {}
            }
        }
        if let Some(part) = line.strip_suffix('\\') {
            open.push_str(part.trim_end());
            open.push(' ');
        } else {
            open.push_str(line);
            found.push(std::mem::take(&mut open));
        }
    }
    found.push(open);
}
