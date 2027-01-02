//! One row window for immutable tool records (from the top) and live task
//! output (from the tail). The browser keeps its position across task updates.
use crate::render::{
    left_frame,
    styled_text::StyledText,
    text_layout::{display_width, truncate_to_width, wrap_line},
    theme, TextRole, RESET,
};
use iocraft::KeyCode;
use std::{fmt::Write as _, ops::Range};

// Keep an inline window rather than filling a tall terminal. The host
// can reflow visible frame rows into history before it delivers a resize.
const MAX_BODY_ROWS: usize = 18;

/// A desired-height probe has no budget yet. Only an allocated projection
/// may change the current scroll position or page size.
pub(super) fn remaining(max_rows: usize, overhead: usize) -> usize {
    if max_rows == usize::MAX {
        max_rows
    } else {
        max_rows.saturating_sub(overhead)
    }
}

#[derive(Debug, Default)]
pub(super) struct Scroll {
    offset: usize,
    page: usize,
    // End on a saved call (or Home on live output) keeps the opposite
    // edge in view even if wrapping changes the number of physical rows.
    at_far_edge: bool,
}

#[derive(Clone, Copy)]
pub(super) enum Origin {
    Start,
    Tail,
}

impl Scroll {
    /// Return true when the user wants to go back to the list.
    pub fn navigate(&mut self, key: KeyCode, origin: Origin) -> bool {
        use KeyCode::{Down, End, Esc, Home, Left, PageDown, PageUp, Up};
        let from_start = matches!(origin, Origin::Start);
        match key {
            Esc | Left => return true,
            Home | End => {
                self.at_far_edge = (key == End) == from_start;
                self.offset = 0;
            }
            Up | Down | PageUp | PageDown => {
                self.at_far_edge = false;
                let step = if matches!(key, Up | Down) {
                    1
                } else {
                    self.page.max(1)
                };
                self.offset = if matches!(key, Down | PageDown) == from_start {
                    self.offset.saturating_add(step)
                } else {
                    self.offset.saturating_sub(step)
                };
            }
            _ => {}
        }
        false
    }

    fn window(&mut self, len: usize, rows: usize, origin: Origin, measure: bool) -> Range<usize> {
        let limit = len.saturating_sub(rows);
        let offset = if self.at_far_edge {
            limit
        } else {
            self.offset.min(limit)
        };
        // The initial desired-height projection is not the actual viewport.
        if !measure {
            self.offset = offset;
            self.page = rows;
        }
        let start = match origin {
            Origin::Start => offset,
            Origin::Tail => limit - offset,
        };
        start..(start + rows).min(len)
    }
}

/// Ordinary rows borrow their bytes and styles from the decoded document.
/// Tabs need the cell expansion produced by the shared terminal wrapper.
#[derive(Debug)]
enum Row {
    Source(Range<usize>),
    Expanded(Box<StyledText>),
}

#[derive(Debug)]
pub(super) struct Body {
    text: StyledText,
    width: usize,
    rows: Vec<Row>,
}

impl Body {
    pub fn new(text: &str) -> Self {
        Self {
            text: StyledText::from_ansi(text),
            width: 0,
            rows: Vec::new(),
        }
    }

    fn reflow(&mut self, width: usize, origin: Origin) {
        let width = match origin {
            Origin::Tail if width >= 12 => width - 6,
            _ => left_frame::body_width(width),
        };
        if self.width == width {
            return;
        }
        self.width = width;
        self.rows.clear();
        let mut offset = 0;
        // A final newline terminates a record; internal blank lines count.
        for line in self
            .text
            .text
            .strip_suffix('\n')
            .unwrap_or(&self.text.text)
            .split('\n')
        {
            let end = offset + line.len();
            let tabs = line.contains('\t');
            if !tabs && display_width(line) <= width {
                self.rows.push(Row::Source(offset..end));
            } else {
                for (row, _) in wrap_line(&self.text, offset..end, width, 0) {
                    self.rows.push(if tabs {
                        Row::Expanded(Box::new(row))
                    } else {
                        let start = offset;
                        offset += row.text.len();
                        Row::Source(start..offset)
                    });
                }
            }
            offset = end + 1;
        }
    }

    fn write_row(&self, row: &Row, line: &mut String) -> usize {
        let (text, range) = match row {
            Row::Source(range) => (&self.text, range.clone()),
            Row::Expanded(row) => (row.as_ref(), 0..row.text.len()),
        };
        text.write_ansi(range.clone(), line);
        line.push_str(RESET);
        display_width(&text.text[range])
    }

    pub fn render(
        &mut self,
        width: usize,
        max_rows: usize,
        scroll: &mut Scroll,
        origin: Origin,
        empty: &str,
    ) -> Vec<String> {
        let muted = theme().fg_seq(TextRole::Secondary);
        let border = theme().fg_seq(TextRole::Border);
        let framed = width >= 12 && max_rows >= 3;
        let captioned = max_rows >= 2;
        self.reflow(width, origin);
        let content_width = self.width;
        let rows = max_rows
            .saturating_sub(if framed { 2 } else { usize::from(captioned) })
            .clamp(1, MAX_BODY_ROWS);
        let visible = scroll.window(self.rows.len(), rows, origin, max_rows == usize::MAX);
        let title = match origin {
            Origin::Start => "Tool details",
            Origin::Tail if self.text.text.is_empty() => "Output",
            Origin::Tail => "Output tail",
        };
        let label = if self.text.text.is_empty() {
            title.to_owned()
        } else {
            format!(
                "{title} · rows {}–{}/{}",
                visible.start + 1,
                visible.end,
                self.rows.len()
            )
        };
        // A saved tool card has no padded right edge. On a width change
        // even otherwise empty padded rows would reflow into scrollback.
        if framed && matches!(origin, Origin::Start) {
            let rows = self.rows[visible].iter().map(|row| {
                let mut line = String::new();
                self.write_row(row, &mut line);
                line
            });
            let card = left_frame::render(
                &format!("{muted}{label}{RESET}"),
                left_frame::HeaderLayout::Clip,
                rows,
                width,
                theme().color(TextRole::Border),
                left_frame::Tail::Closed,
            );
            return card.lines().map(str::to_owned).collect();
        }
        let mut lines = Vec::new();
        if framed {
            let label = truncate_to_width(&label, width.saturating_sub(5));
            lines.push(format!(
                "{RESET}{border}╭─ {label} {}╮{RESET}",
                "─".repeat(width.saturating_sub(display_width(&label) + 5)),
            ));
        } else if captioned {
            lines.push(format!(
                "{muted}{}{RESET}",
                truncate_to_width(&label, width)
            ));
        }
        for row in &self.rows[visible] {
            let mut line = if framed {
                format!("{RESET}{border}│{RESET}  ")
            } else {
                String::from("  ")
            };
            let cells = if self.text.text.is_empty() {
                let _ = write!(
                    line,
                    "{muted}{}{RESET}",
                    truncate_to_width(empty, content_width)
                );
                display_width(empty)
            } else {
                self.write_row(row, &mut line)
            };
            if framed {
                line.push_str(&" ".repeat(content_width.saturating_sub(cells)));
                let _ = write!(line, "  {border}│{RESET}");
            }
            lines.push(line);
        }
        if framed {
            lines.push(format!("{RESET}{border}╰{}╯{RESET}", "─".repeat(width - 2)));
        }
        lines
    }
}

#[derive(Debug)]
pub(super) struct ToolDetails {
    body: Body,
    scroll: Scroll,
}

impl ToolDetails {
    pub fn new(text: &str) -> Self {
        Self {
            body: Body::new(text),
            scroll: Scroll::default(),
        }
    }

    pub fn navigate(&mut self, key: KeyCode) -> bool {
        self.scroll.navigate(key, Origin::Start)
    }

    pub fn desired_rows(&mut self, width: usize) -> usize {
        self.body.reflow(width, Origin::Start);
        // Two frame edges and the navigation hint. Smaller allocations
        // remove this decoration before hiding any scrollable content.
        self.body.rows.len().min(MAX_BODY_ROWS) + 3
    }

    pub fn panel(&mut self, width: usize, max_rows: usize) -> String {
        let available = max_rows.saturating_sub(1);
        let mut lines = self
            .body
            .render(width, available, &mut self.scroll, Origin::Start, "");
        if max_rows > 1 {
            lines.push(format!(
                "{}{}{RESET}",
                theme().fg_seq(TextRole::Secondary),
                truncate_to_width("Esc/← back · ↑/↓ scroll · PgUp/PgDn · Home/End", width)
            ));
        }
        lines.join("\n")
    }
}
