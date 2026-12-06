use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;

use super::{is_rail_line, CachedLineMap};
use crate::ui::text::{cell_width, TAB_WIDTH};

pub(super) fn line_cells(line: &Line<'_>) -> usize {
    if line.spans.iter().all(|s| s.content.is_ascii()) {
        return line
            .spans
            .iter()
            .flat_map(|s| s.content.chars())
            .map(|c| if c == '\t' { TAB_WIDTH } else { c.width().unwrap_or(0) })
            .sum();
    }
    let plain: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    plain.graphemes(true).map(|g| cell_width(g).min(TAB_WIDTH)).sum()
}

pub(super) fn wrap_lines_mapped(
    lines: &[Line<'static>],
    width: u16,
) -> (Vec<Line<'static>>, Vec<Option<CachedLineMap>>) {
    let width = width.max(8) as usize;
    let (mut out, mut maps, mut l_char, mut l_byte) = (Vec::new(), Vec::new(), 0usize, 0usize);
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
                start: l_char,
                end: l_char,
                byte_start: l_byte,
                byte_end: l_byte,
                x_offset: 0,
            }));
            (l_char, l_byte) = (l_char + 1, l_byte + 1);
            continue;
        }
        let indent = hanging_indent(&chars, width);
        let rail = is_rail_line(line);
        let units: Vec<(usize, usize, bool, usize)> = if chars.iter().all(|(c, _)| c.is_ascii()) {
            chars
                .iter()
                .enumerate()
                .map(|(i, &(c, _))| {
                    let w = if c == '\t' { TAB_WIDTH } else { c.width().unwrap_or(0) };
                    (i, w, c == ' ' || c == '\t', i)
                })
                .collect()
        } else {
            let plain: String = chars.iter().map(|(c, _)| c).collect();
            let mut cs = 0usize;
            plain
                .grapheme_indices(true)
                .map(|(bs, g)| {
                    let entry = (cs, cell_width(g), g.chars().all(char::is_whitespace), bs);
                    cs += g.chars().count();
                    entry
                })
                .collect()
        };
        let (mut start, mut first) = (0usize, true);
        while start < units.len() {
            let avail = if first { width } else { width - indent };
            let (mut used, mut end, mut last_sp) = (0usize, start, None);
            while end < units.len() {
                let (_, w, sp, _) = units[end];
                if used + w > avail { break; }
                if sp { last_sp = Some(end); }
                used += w;
                end += 1;
            }
            let cut = if end == units.len() {
                end
            } else if let Some(sp) = last_sp.filter(|&s| s > start) {
                sp + 1
            } else {
                end.max(start + 1)
            };
            let (fc, fb) = (units[start].0, units[start].3);
            let (tc, tb) = if cut == units.len() { (chars.len(), line_bytes) } else { (units[cut].0, units[cut].3) };
            let mut row = rebuild(&chars[fc..tc]);
            if !first && indent > 0 {
                if rail && indent >= 2 {
                    row.spans.insert(0, Span::raw(" ".repeat(indent - 2)));
                    row.spans.insert(0, Span::styled("│ ", line.spans[0].style));
                } else if line.spans.len() >= 2 && line.spans[0].content == "▎" {
                    row.spans.insert(0, Span::raw(" ".repeat(indent - 1)));
                    row.spans.insert(0, Span::styled("▎", line.spans[0].style));
                } else {
                    row.spans.insert(0, Span::raw(" ".repeat(indent)));
                }
            }
            out.push(row);
            maps.push(Some(CachedLineMap {
                start: l_char + fc,
                end: l_char + tc,
                byte_start: l_byte + fb,
                byte_end: l_byte + tb,
                x_offset: if first { 0 } else { indent },
            }));
            (start, first) = (cut, false);
        }
        (l_char, l_byte) = (l_char + chars.len() + 1, l_byte + line_bytes + 1);
    }
    (out, maps)
}

fn hanging_indent(chars: &[(char, Style)], width: usize) -> usize {
    let (mut i, mut leading) = (0, 0);
    while i < chars.len() && matches!(chars[i].0, ' ' | '\t') {
        leading += if chars[i].0 == '\t' { TAB_WIDTH } else { 1 };
        i += 1;
    }
    let next = |k: usize| chars.get(k).map(|c| c.0);
    let marker = match next(i) {
        Some('•' | '-' | '*') if next(i + 1) == Some(' ') => 2,
        Some('▎') => 1,
        Some('│') if next(i + 1) == Some(' ') => {
            let code: usize = chars[i + 2..]
                .iter()
                .take_while(|(c, _)| matches!(c, ' ' | '\t'))
                .map(|(c, _)| if *c == '\t' { TAB_WIDTH } else { 1 })
                .sum();
            let ind = leading + 2 + code;
            return if ind < width / 2 { ind } else if leading + 2 < width / 2 { leading + 2 } else { 0 };
        }
        Some(d) if d.is_ascii_digit() => {
            let mut j = i;
            while j < chars.len() && chars[j].0.is_ascii_digit() { j += 1; }
            if matches!(next(j), Some('.' | ')')) && next(j + 1) == Some(' ') { j + 2 - i } else { 0 }
        }
        _ => 0,
    };
    let ind = leading + marker;
    if ind >= width / 2 { 0 } else { ind }
}

fn rebuild(chars: &[(char, Style)]) -> Line<'static> {
    let (mut spans, mut buf, mut style) = (Vec::new(), String::new(), None);
    for &(c, s) in chars {
        if style.is_some_and(|cur| cur != s) {
            spans.push(Span::styled(std::mem::take(&mut buf), style.unwrap()));
        }
        style = Some(s);
        if c == '\t' { buf.extend(std::iter::repeat_n(' ', TAB_WIDTH)); } else { buf.push(c); }
    }
    if let Some(cur) = style.filter(|_| !buf.is_empty()) {
        spans.push(Span::styled(buf, cur));
    }
    Line::from(spans)
}
