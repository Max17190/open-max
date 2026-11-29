//! The wrapper as it was before it split ASCII without the segmenter and
//! cut rows from the source spans: the reference the randomized comparison
//! in `tests` holds the wrapper to, output for output. It was extended once
//! on purpose, when a row gained a break between two wide characters (see
//! `WideBreak`); a table's rows, which only the markdown renderer marks,
//! are not in it.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;

use super::{is_rail_line, CachedLineMap};
use crate::ui::text::{cell_width, WideBreak, TAB_WIDTH};

/// Cells the measurement at push counted for one line before the change.
pub(super) fn line_cells(line: &Line<'_>) -> usize {
    if line.spans.iter().all(|span| span.content.is_ascii()) {
        return line
            .spans
            .iter()
            .flat_map(|span| span.content.chars())
            .map(|ch| {
                if ch == '\t' {
                    TAB_WIDTH
                } else {
                    ch.width().unwrap_or(0)
                }
            })
            .sum();
    }
    let plain: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    plain
        .graphemes(true)
        .map(|grapheme| cell_width(grapheme).min(TAB_WIDTH))
        .sum()
}

pub(super) fn wrap_lines_mapped(
    lines: &[Line<'static>],
    width: u16,
) -> (Vec<Line<'static>>, Vec<Option<CachedLineMap>>) {
    let width = width.max(8) as usize;
    let mut out = Vec::new();
    let mut maps = Vec::new();
    // Where this line starts in the joined plain text, in chars and bytes.
    let mut logical_start = 0usize;
    let mut logical_byte = 0usize;
    for line in lines {
        let chars: Vec<(char, Style)> = line
            .spans
            .iter()
            .flat_map(|s| s.content.chars().map(move |c| (c, s.style)))
            .collect();
        let line_bytes: usize = line.spans.iter().map(|s| s.content.len()).sum();
        if chars.is_empty() {
            out.push(Line::default());
            maps.push(Some(CachedLineMap {
                start: logical_start,
                end: logical_start,
                byte_start: logical_byte,
                byte_end: logical_byte,
                x_offset: 0,
            }));
            logical_start += 1;
            logical_byte += 1;
            continue;
        }
        let indent = hanging_indent(&chars, width);
        // A fence line's continuation keeps the rail glyph itself, in the
        // rail's own style, so a wrapped code block still reads as one block
        // at narrow widths instead of dissolving into prose. Rail detection
        // is structural (the renderer's dedicated gutter span), the same
        // rule the copy paths use: literal content that merely begins with
        // the rail characters arrives as a single span and gets the plain
        // space indent like any other line. The rail is non-ASCII, so only
        // the Unicode path below ever sees one.
        let rail = is_rail_line(line);
        if chars.iter().all(|(ch, _)| ch.is_ascii()) {
            // Coding-agent transcripts are overwhelmingly ASCII. Preserve the
            // original scalar loop here so Unicode safety has no tax on the
            // common resize and streaming paths.
            let mut start = 0usize;
            let mut first_row = true;
            while start < chars.len() {
                let avail = if first_row { width } else { width - indent };
                let mut used = 0usize;
                let mut end = start;
                let mut last_space: Option<usize> = None;
                while end < chars.len() {
                    let ch = chars[end].0;
                    let width_here = if ch == '\t' {
                        TAB_WIDTH
                    } else {
                        ch.width().unwrap_or(0)
                    };
                    if used + width_here > avail {
                        break;
                    }
                    if ch == ' ' || ch == '\t' {
                        last_space = Some(end);
                    }
                    used += width_here;
                    end += 1;
                }
                let cut = if end == chars.len() {
                    end
                } else {
                    match last_space {
                        Some(space) if space > start => space + 1,
                        _ => end.max(start + 1),
                    }
                };
                let mut row = rebuild(&chars[start..cut]);
                if !first_row && indent > 0 {
                    row.spans.insert(0, Span::raw(" ".repeat(indent)));
                }
                out.push(row);
                // ASCII: a char is a byte.
                maps.push(Some(CachedLineMap {
                    start: logical_start + start,
                    end: logical_start + cut,
                    byte_start: logical_byte + start,
                    byte_end: logical_byte + cut,
                    x_offset: if first_row { 0 } else { indent },
                }));
                start = cut;
                first_row = false;
            }
        } else {
            let plain: String = chars.iter().map(|(ch, _)| ch).collect();
            let mut graphemes = Vec::new();
            let mut char_start = 0usize;
            for (byte_start, grapheme) in plain.grapheme_indices(true) {
                let char_end = char_start + grapheme.chars().count();
                graphemes.push((
                    char_start,
                    cell_width(grapheme),
                    grapheme.chars().all(char::is_whitespace),
                    byte_start,
                    WideBreak::of(grapheme, cell_width(grapheme)),
                ));
                char_start = char_end;
            }

            let mut start = 0usize;
            let mut first_row = true;
            while start < graphemes.len() {
                let avail = if first_row { width } else { width - indent };
                let mut used = 0usize;
                let mut end = start;
                let mut last_space: Option<usize> = None;
                // Extended on purpose when wide characters gained breaks:
                // the last place two wide characters may part, as the row
                // before them.
                let mut last_wide: Option<usize> = None;
                while end < graphemes.len() {
                    let (_, width_here, is_space, _, class) = graphemes[end];
                    if used + width_here > avail {
                        break;
                    }
                    if is_space {
                        last_space = Some(end);
                    }
                    if graphemes.get(end + 1).is_some_and(|next| class.between(next.4)) {
                        last_wide = Some(end + 1);
                    }
                    used += width_here;
                    end += 1;
                }
                let after_space = last_space.filter(|&space| space > start).map(|space| space + 1);
                let cut = if end == graphemes.len() {
                    end
                } else {
                    match after_space.max(last_wide) {
                        Some(cut) => cut,
                        None => end.max(start + 1),
                    }
                };
                let (from_char, from_byte) = (graphemes[start].0, graphemes[start].3);
                let (to_char, to_byte) = if cut == graphemes.len() {
                    (chars.len(), plain.len())
                } else {
                    (graphemes[cut].0, graphemes[cut].3)
                };
                let mut row = rebuild(&chars[from_char..to_char]);
                if !first_row && indent > 0 {
                    if rail && indent >= 2 {
                        row.spans.insert(0, Span::raw(" ".repeat(indent - 2)));
                        row.spans.insert(0, Span::styled("│ ", line.spans[0].style));
                    } else {
                        row.spans.insert(0, Span::raw(" ".repeat(indent)));
                    }
                }
                out.push(row);
                maps.push(Some(CachedLineMap {
                    start: logical_start + from_char,
                    end: logical_start + to_char,
                    byte_start: logical_byte + from_byte,
                    byte_end: logical_byte + to_byte,
                    x_offset: if first_row { 0 } else { indent },
                }));
                start = cut;
                first_row = false;
            }
        }
        logical_start += chars.len() + 1;
        logical_byte += line_bytes + 1;
    }
    (out, maps)
}

/// Continuation indent for a wrapped line: its leading whitespace plus any
/// list marker. Without it the second row of a long bullet starts in the
/// marker column and reads as a separate item. Measured in cells, so a
/// tab-indented line hangs as deep as it is drawn.
fn hanging_indent(chars: &[(char, Style)], width: usize) -> usize {
    let mut i = 0;
    let mut leading = 0;
    while i < chars.len() && matches!(chars[i].0, ' ' | '\t') {
        leading += if chars[i].0 == '\t' { TAB_WIDTH } else { 1 };
        i += 1;
    }
    let marker = match chars.get(i).map(|c| c.0) {
        Some('•' | '-' | '*') if chars.get(i + 1).map(|c| c.0) == Some(' ') => 2,
        // The code-fence rail: continuations stay inside the fence column,
        // under the code's own indent, or just inside the rail when that
        // indent would swallow half the line.
        Some('│') if chars.get(i + 1).map(|c| c.0) == Some(' ') => {
            let code: usize = chars[i + 2..]
                .iter()
                .take_while(|(ch, _)| matches!(ch, ' ' | '\t'))
                .map(|(ch, _)| if *ch == '\t' { TAB_WIDTH } else { 1 })
                .sum();
            let indent = leading + 2 + code;
            return if indent < width / 2 {
                indent
            } else if leading + 2 < width / 2 {
                leading + 2
            } else {
                0
            };
        }
        Some(d) if d.is_ascii_digit() => {
            let mut j = i;
            while j < chars.len() && chars[j].0.is_ascii_digit() {
                j += 1;
            }
            match (chars.get(j).map(|c| c.0), chars.get(j + 1).map(|c| c.0)) {
                (Some('.' | ')'), Some(' ')) => j + 2 - i,
                _ => 0,
            }
        }
        _ => 0,
    };
    let indent = leading + marker;
    // An indent that swallows half the line would wrap worse than none.
    if indent >= width / 2 {
        0
    } else {
        indent
    }
}

fn rebuild(chars: &[(char, Style)]) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut style: Option<Style> = None;
    // A tab becomes the spaces it occupies; the renderer would drop it.
    let push = |buf: &mut String, c: char| {
        if c == '\t' {
            buf.extend(std::iter::repeat_n(' ', TAB_WIDTH));
        } else {
            buf.push(c);
        }
    };
    for (c, s) in chars {
        match style {
            Some(current) if current == *s => push(&mut buf, *c),
            Some(current) => {
                spans.push(Span::styled(std::mem::take(&mut buf), current));
                push(&mut buf, *c);
                style = Some(*s);
            }
            None => {
                push(&mut buf, *c);
                style = Some(*s);
            }
        }
    }
    if let Some(current) = style.filter(|_| !buf.is_empty()) {
        spans.push(Span::styled(buf, current));
    }
    Line::from(spans)
}

