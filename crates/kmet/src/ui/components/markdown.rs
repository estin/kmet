//! Width-aware Markdown rendering for assistant messages.

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::Style;
use ratatui::text::{Line, Span, Text};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::ui::styles::Styles;
use crate::ui::symbols::Symbols;

const GUTTER_WIDTH: usize = 2;
const LIST_INDENT: usize = 2;
const CODE_INDENT: &str = "  ";

#[derive(Clone, Debug)]
struct StyledRun {
    text: String,
    style: Style,
}

#[derive(Clone, Copy, Debug)]
struct Glyph {
    ch: char,
    width: usize,
    style: Style,
}

#[derive(Clone, Debug)]
enum Block {
    Paragraph(Vec<StyledRun>),
    Heading {
        spans: Vec<StyledRun>,
    },
    ListItem {
        depth: usize,
        marker: String,
        spans: Vec<StyledRun>,
    },
    Code {
        language: Option<String>,
        text: String,
    },
    Table {
        align: Vec<Alignment>,
        header_rows: usize,
        rows: Vec<Vec<Vec<StyledRun>>>,
    },
    Rule,
}

struct TableBuilder {
    align: Vec<Alignment>,
    header_rows: usize,
    rows: Vec<Vec<Vec<StyledRun>>>,
    row: Vec<Vec<StyledRun>>,
    in_head: bool,
}

struct Renderer {
    width: usize,
    content_width: usize,
    styles: Styles,
    symbols: Symbols,
    streaming: bool,
    lines: Vec<Vec<StyledRun>>,
}

pub(crate) fn text(
    source: &str,
    width: u16,
    symbols: &Symbols,
    styles: Styles,
    streaming: bool,
) -> Text<'static> {
    let width = usize::from(width);
    let content_width = width.saturating_sub(GUTTER_WIDTH);
    let events: Vec<Event<'_>> = Parser::new_ext(source, Options::ENABLE_TABLES).collect();
    let blocks = parse_blocks(&events, styles, symbols);
    let mut renderer = Renderer {
        width,
        content_width,
        styles,
        symbols: symbols.clone(),
        streaming,
        lines: Vec::new(),
    };
    renderer.render_blocks(&blocks);
    renderer.finish()
}

#[allow(clippy::too_many_lines)]
fn parse_blocks(events: &[Event<'_>], styles: Styles, symbols: &Symbols) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut index = 0usize;
    while index < events.len() {
        match &events[index] {
            Event::Start(Tag::Paragraph) => {
                index += 1;
                let mut spans = Vec::new();
                collect_inlines(
                    events,
                    &mut index,
                    TagEnd::Paragraph,
                    styles.assistant_text(),
                    styles,
                    &mut spans,
                );
                blocks.push(Block::Paragraph(spans));
            }
            Event::Start(Tag::Heading { level, .. }) => {
                let level = heading_level(*level);
                let base = styles.markdown_heading(level);
                let end = TagEnd::Heading(match level {
                    1 => HeadingLevel::H1,
                    2 => HeadingLevel::H2,
                    3 => HeadingLevel::H3,
                    4 => HeadingLevel::H4,
                    5 => HeadingLevel::H5,
                    _ => HeadingLevel::H6,
                });
                index += 1;
                let mut spans = Vec::new();
                collect_inlines(events, &mut index, end, base, styles, &mut spans);
                blocks.push(Block::Heading { spans });
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let language = code_language(kind);
                index += 1;
                let mut text = String::new();
                while index < events.len() {
                    match &events[index] {
                        Event::End(TagEnd::CodeBlock) => {
                            index += 1;
                            break;
                        }
                        Event::Text(part) => {
                            text.push_str(part);
                            index += 1;
                        }
                        Event::SoftBreak | Event::HardBreak => {
                            text.push('\n');
                            index += 1;
                        }
                        _ => index += 1,
                    }
                }
                if let Some(stripped) = text.strip_suffix('\n') {
                    text = stripped.to_string();
                }
                blocks.push(Block::Code { language, text });
            }
            Event::Start(Tag::List(start)) => {
                index += 1;
                parse_list(events, &mut index, *start, 0, styles, symbols, &mut blocks);
            }
            Event::Start(Tag::Table(align)) => {
                let align = align.clone();
                index += 1;
                parse_table(events, &mut index, align, styles, &mut blocks);
            }
            Event::Start(Tag::HtmlBlock) => {
                index += 1;
                let mut spans = Vec::new();
                while index < events.len() {
                    match &events[index] {
                        Event::End(TagEnd::HtmlBlock) => {
                            index += 1;
                            break;
                        }
                        Event::Html(part) | Event::Text(part) => {
                            push_run(&mut spans, part.as_ref(), styles.assistant_text());
                            index += 1;
                        }
                        Event::SoftBreak | Event::HardBreak => {
                            push_run(&mut spans, "\n", styles.assistant_text());
                            index += 1;
                        }
                        _ => index += 1,
                    }
                }
                if !spans.is_empty() {
                    blocks.push(Block::Paragraph(spans));
                }
            }
            Event::Rule => {
                blocks.push(Block::Rule);
                index += 1;
            }
            Event::Start(Tag::BlockQuote(_) | Tag::Item)
            | Event::End(TagEnd::BlockQuote(_) | TagEnd::Item | TagEnd::List(_)) => {
                index += 1;
            }
            _ => index += 1,
        }
    }
    blocks
}

#[allow(clippy::too_many_arguments)]
fn parse_list(
    events: &[Event<'_>],
    index: &mut usize,
    start: Option<u64>,
    depth: usize,
    styles: Styles,
    symbols: &Symbols,
    blocks: &mut Vec<Block>,
) {
    let mut number = start.unwrap_or(1);
    while *index < events.len() {
        match &events[*index] {
            Event::End(TagEnd::List(_)) => {
                *index += 1;
                break;
            }
            Event::Start(Tag::Item) => {
                *index += 1;
                let marker = if start.is_some() {
                    let marker = format!("{number}. ");
                    number = number.saturating_add(1);
                    marker
                } else {
                    format!("{} ", symbols.list_bullet)
                };
                parse_list_item(events, index, depth, marker, styles, symbols, blocks);
            }
            _ => *index += 1,
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn parse_list_item(
    events: &[Event<'_>],
    index: &mut usize,
    depth: usize,
    marker: String,
    styles: Styles,
    symbols: &Symbols,
    blocks: &mut Vec<Block>,
) {
    let mut spans = Vec::new();
    let mut bold = 0usize;
    let mut italic = 0usize;
    let marker_width = marker.width();
    let mut emitted = false;
    let base = styles.assistant_text();

    while *index < events.len() {
        match &events[*index] {
            Event::End(TagEnd::Item) => {
                *index += 1;
                break;
            }
            Event::Start(Tag::Paragraph) => {
                if !spans.is_empty() {
                    push_run(&mut spans, "\n", base);
                }
                *index += 1;
            }
            Event::End(TagEnd::Paragraph | TagEnd::Link | TagEnd::Image)
            | Event::Start(Tag::Link { .. } | Tag::Image { .. }) => {
                *index += 1;
            }
            Event::Start(Tag::List(nested)) => {
                *index += 1;
                if !spans.is_empty() {
                    blocks.push(Block::ListItem {
                        depth,
                        marker: if emitted {
                            " ".repeat(marker_width)
                        } else {
                            marker.clone()
                        },
                        spans: std::mem::take(&mut spans),
                    });
                    emitted = true;
                }
                parse_list(events, index, *nested, depth + 1, styles, symbols, blocks);
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let language = code_language(kind);
                *index += 1;
                if !spans.is_empty() {
                    blocks.push(Block::ListItem {
                        depth,
                        marker: if emitted {
                            " ".repeat(marker_width)
                        } else {
                            marker.clone()
                        },
                        spans: std::mem::take(&mut spans),
                    });
                    emitted = true;
                }
                let code = collect_code_block(events, index);
                blocks.push(Block::Code {
                    language,
                    text: code,
                });
            }
            Event::Start(Tag::Strong) => {
                bold = bold.saturating_add(1);
                *index += 1;
            }
            Event::End(TagEnd::Strong) => {
                bold = bold.saturating_sub(1);
                *index += 1;
            }
            Event::Start(Tag::Emphasis) => {
                italic = italic.saturating_add(1);
                *index += 1;
            }
            Event::End(TagEnd::Emphasis) => {
                italic = italic.saturating_sub(1);
                *index += 1;
            }
            Event::Text(part) => {
                push_run(
                    &mut spans,
                    part.as_ref(),
                    inline_style(base, bold, italic, false, styles),
                );
                *index += 1;
            }
            Event::Code(code) => {
                push_run(
                    &mut spans,
                    code.as_ref(),
                    inline_style(base, bold, italic, true, styles),
                );
                *index += 1;
            }
            Event::SoftBreak | Event::HardBreak => {
                push_run(&mut spans, "\n", base);
                *index += 1;
            }
            Event::TaskListMarker(checked) => {
                push_run(&mut spans, if *checked { "[x] " } else { "[ ] " }, base);
                *index += 1;
            }
            _ => *index += 1,
        }
    }

    if !spans.is_empty() || !emitted {
        blocks.push(Block::ListItem {
            depth,
            marker: if emitted {
                " ".repeat(marker_width)
            } else {
                marker
            },
            spans,
        });
    }
}

fn collect_code_block(events: &[Event<'_>], index: &mut usize) -> String {
    let mut text = String::new();
    while *index < events.len() {
        match &events[*index] {
            Event::End(TagEnd::CodeBlock) => {
                *index += 1;
                break;
            }
            Event::Text(part) => {
                text.push_str(part);
                *index += 1;
            }
            Event::SoftBreak | Event::HardBreak => {
                text.push('\n');
                *index += 1;
            }
            _ => *index += 1,
        }
    }
    if let Some(stripped) = text.strip_suffix('\n') {
        stripped.to_string()
    } else {
        text
    }
}

fn parse_table(
    events: &[Event<'_>],
    index: &mut usize,
    align: Vec<Alignment>,
    styles: Styles,
    blocks: &mut Vec<Block>,
) {
    let mut table = TableBuilder {
        align,
        header_rows: 0,
        rows: Vec::new(),
        row: Vec::new(),
        in_head: false,
    };
    while *index < events.len() {
        match &events[*index] {
            Event::End(TagEnd::Table) => {
                *index += 1;
                flush_table_row(&mut table);
                break;
            }
            Event::Start(Tag::TableHead) => {
                table.in_head = true;
                table.row.clear();
                *index += 1;
            }
            Event::End(TagEnd::TableHead) => {
                flush_table_row(&mut table);
                table.in_head = false;
                *index += 1;
            }
            Event::Start(Tag::TableRow) => {
                table.row.clear();
                *index += 1;
            }
            Event::End(TagEnd::TableRow) => {
                flush_table_row(&mut table);
                *index += 1;
            }
            Event::Start(Tag::TableCell) => {
                *index += 1;
                let base = if table.in_head {
                    styles.markdown_table_header()
                } else {
                    styles.assistant_text()
                };
                let mut cell = Vec::new();
                collect_inlines(events, index, TagEnd::TableCell, base, styles, &mut cell);
                for run in &mut cell {
                    run.text = run.text.replace('\n', " ");
                }
                table.row.push(cell);
            }
            _ => *index += 1,
        }
    }
    if !table.rows.is_empty() {
        blocks.push(Block::Table {
            align: table.align,
            header_rows: table.header_rows,
            rows: table.rows,
        });
    }
}

fn flush_table_row(table: &mut TableBuilder) {
    if table.row.is_empty() {
        return;
    }
    if table.in_head {
        table.header_rows = table.header_rows.saturating_add(1);
    }
    table.rows.push(std::mem::take(&mut table.row));
}

fn collect_inlines(
    events: &[Event<'_>],
    index: &mut usize,
    stop: TagEnd,
    base: Style,
    styles: Styles,
    out: &mut Vec<StyledRun>,
) {
    let mut bold = 0usize;
    let mut italic = 0usize;
    while *index < events.len() {
        let event = &events[*index];
        *index += 1;
        match event {
            Event::End(end) if *end == stop => break,
            Event::Start(Tag::Strong) => bold = bold.saturating_add(1),
            Event::End(TagEnd::Strong) => bold = bold.saturating_sub(1),
            Event::Start(Tag::Emphasis) => italic = italic.saturating_add(1),
            Event::End(TagEnd::Emphasis) => italic = italic.saturating_sub(1),
            Event::Text(part) => push_run(
                out,
                part.as_ref(),
                inline_style(base, bold, italic, false, styles),
            ),
            Event::Code(code) => push_run(
                out,
                code.as_ref(),
                inline_style(base, bold, italic, true, styles),
            ),
            Event::SoftBreak | Event::HardBreak => {
                push_run(out, "\n", inline_style(base, bold, italic, false, styles));
            }
            Event::Html(part) | Event::InlineHtml(part) => {
                push_run(out, part.as_ref(), base);
            }
            Event::TaskListMarker(checked) => {
                push_run(out, if *checked { "[x] " } else { "[ ] " }, base);
            }
            Event::Rule => push_run(out, "\n", base),
            _ => {}
        }
    }
}

fn code_language(kind: &CodeBlockKind<'_>) -> Option<String> {
    let CodeBlockKind::Fenced(info) = kind else {
        return None;
    };
    info.split_whitespace().next().map(str::to_string)
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn inline_style(base: Style, bold: usize, italic: usize, code: bool, styles: Styles) -> Style {
    let mut style = if code { styles.code_inline() } else { base };
    if bold > 0 {
        style = styles.markdown_bold(style);
    }
    if italic > 0 {
        style = styles.markdown_italic(style);
    }
    style
}

fn push_run(out: &mut Vec<StyledRun>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.style == style
    {
        last.text.push_str(text);
        return;
    }
    out.push(StyledRun {
        text: text.to_string(),
        style,
    });
}

impl Renderer {
    fn render_blocks(&mut self, blocks: &[Block]) {
        for (index, block) in blocks.iter().enumerate() {
            let joins_list_item = matches!(block, Block::ListItem { .. })
                && matches!(
                    blocks.get(index.wrapping_sub(1)),
                    Some(Block::ListItem { .. })
                );
            if index > 0 && !joins_list_item {
                self.push_line(&[]);
            }
            self.render_block(block);
        }
    }

    fn render_block(&mut self, block: &Block) {
        match block {
            Block::Paragraph(spans) | Block::Heading { spans } => {
                for line in wrap_runs(spans, self.content_width) {
                    self.push_line(&line);
                }
            }
            Block::ListItem {
                depth,
                marker,
                spans,
            } => self.render_list_item(*depth, marker, spans),
            Block::Code { language, text } => {
                self.render_code_block(language.as_deref(), text);
            }
            Block::Table {
                align,
                header_rows,
                rows,
            } => self.render_table(align, *header_rows, rows),
            Block::Rule => {
                let rule = self
                    .symbols
                    .table_horizontal
                    .repeat(self.content_width.max(1));
                self.push_line(&[StyledRun {
                    text: rule,
                    style: self.styles.markdown_table_border(),
                }]);
            }
        }
    }

    fn render_list_item(&mut self, depth: usize, marker: &str, spans: &[StyledRun]) {
        let indent = " ".repeat(depth.saturating_mul(LIST_INDENT));
        let indent_width = indent.width();
        let marker_width = marker.width();
        let prefix_width = indent_width.saturating_add(marker_width);
        let available = self.content_width.saturating_sub(prefix_width);
        for (index, line) in wrap_runs(spans, available).into_iter().enumerate() {
            let mut out = Vec::new();
            if index == 0 {
                if !indent.is_empty() {
                    out.push(StyledRun {
                        text: indent.clone(),
                        style: self.styles.assistant_text(),
                    });
                }
                out.push(StyledRun {
                    text: marker.to_string(),
                    style: self.styles.markdown_list_marker(),
                });
            } else if prefix_width > 0 {
                out.push(StyledRun {
                    text: " ".repeat(prefix_width),
                    style: self.styles.assistant_text(),
                });
            }
            out.extend(line);
            self.push_line(&out);
        }
    }

    fn render_code_block(&mut self, language: Option<&str>, code: &str) {
        if let Some(language) = language.filter(|language| !language.is_empty()) {
            self.push_line(&[StyledRun {
                text: format!("{CODE_INDENT}{language}"),
                style: self.styles.markdown_code_language(),
            }]);
        }
        if code.is_empty() {
            return;
        }
        let available = self
            .content_width
            .saturating_sub(CODE_INDENT.width())
            .max(1);
        for raw in code.split('\n') {
            for part in wrap_plain_line(raw, available) {
                let mut line = vec![StyledRun {
                    text: CODE_INDENT.to_string(),
                    style: self.styles.code_block(),
                }];
                if !part.is_empty() {
                    line.push(StyledRun {
                        text: part,
                        style: self.styles.code_block(),
                    });
                }
                self.push_line(&line);
            }
        }
    }

    fn render_table(
        &mut self,
        align: &[Alignment],
        header_rows: usize,
        rows: &[Vec<Vec<StyledRun>>],
    ) {
        let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        if cols == 0 {
            return;
        }
        let border_style = self.styles.markdown_table_border();
        let overhead = cols.saturating_mul(3).saturating_add(1);
        if self.content_width < overhead.saturating_add(cols) {
            self.render_plain_table(rows, border_style);
            return;
        }
        let available = self.content_width.saturating_sub(overhead);
        let mut widths = vec![1usize; cols];
        for row in rows {
            for (col, cell) in row.iter().enumerate() {
                let natural = cell_natural_width(cell).max(1);
                if let Some(width) = widths.get_mut(col) {
                    *width = (*width).max(natural);
                }
            }
        }
        while widths.iter().sum::<usize>() > available {
            let Some((index, _)) = widths
                .iter()
                .enumerate()
                .filter(|(_, width)| **width > 1)
                .max_by_key(|(_, width)| **width)
            else {
                break;
            };
            widths[index] = widths[index].saturating_sub(1);
        }

        self.push_table_border(
            &[
                self.symbols.table_top_left,
                self.symbols.table_top_join,
                self.symbols.table_top_right,
            ],
            &widths,
            border_style,
        );
        for (row_index, row) in rows.iter().enumerate() {
            let wrapped: Vec<Vec<Vec<StyledRun>>> = (0..cols)
                .map(|col| {
                    let cell = row.get(col).map_or(&[][..], Vec::as_slice);
                    wrap_runs(cell, widths[col].max(1))
                })
                .collect();
            let row_height = wrapped.iter().map(Vec::len).max().unwrap_or(1).max(1);
            for visual_row in 0..row_height {
                let mut line = vec![StyledRun {
                    text: self.symbols.table_vertical.to_string(),
                    style: border_style,
                }];
                for col in 0..cols {
                    let width = widths[col];
                    let cell_line = wrapped[col].get(visual_row).map_or(&[][..], Vec::as_slice);
                    let used = runs_width(cell_line);
                    let (left_pad, right_pad) =
                        table_padding(width.saturating_sub(used), align.get(col));
                    line.push(StyledRun {
                        text: format!(" {}", " ".repeat(left_pad)),
                        style: self.styles.assistant_text(),
                    });
                    line.extend(cell_line.iter().cloned());
                    line.push(StyledRun {
                        text: format!("{} ", " ".repeat(right_pad)),
                        style: self.styles.assistant_text(),
                    });
                    line.push(StyledRun {
                        text: self.symbols.table_vertical.to_string(),
                        style: border_style,
                    });
                }
                self.push_line(&line);
            }
            if header_rows > 0 && row_index + 1 == header_rows && row_index + 1 < rows.len() {
                self.push_table_border(
                    &[
                        self.symbols.table_mid_left,
                        self.symbols.table_mid_join,
                        self.symbols.table_mid_right,
                    ],
                    &widths,
                    border_style,
                );
            }
        }
        self.push_table_border(
            &[
                self.symbols.table_bottom_left,
                self.symbols.table_bottom_join,
                self.symbols.table_bottom_right,
            ],
            &widths,
            border_style,
        );
    }

    fn push_table_border(&mut self, parts: &[&str; 3], widths: &[usize], style: Style) {
        let mut text = parts[0].to_string();
        for (index, width) in widths.iter().enumerate() {
            if index > 0 {
                text.push_str(parts[1]);
            }
            text.push_str(
                &self
                    .symbols
                    .table_horizontal
                    .repeat(width.saturating_add(2)),
            );
        }
        text.push_str(parts[2]);
        self.push_line(&[StyledRun { text, style }]);
    }

    fn render_plain_table(&mut self, rows: &[Vec<Vec<StyledRun>>], border_style: Style) {
        for row in rows {
            let mut spans = Vec::new();
            for (index, cell) in row.iter().enumerate() {
                if index > 0 {
                    push_run(
                        &mut spans,
                        &format!(" {} ", self.symbols.table_vertical),
                        border_style,
                    );
                }
                spans.extend(cell.iter().cloned());
            }
            for line in wrap_runs(&spans, self.content_width) {
                self.push_line(&line);
            }
        }
    }

    fn push_line(&mut self, runs: &[StyledRun]) {
        self.lines.push(clip_runs(runs, self.content_width));
    }

    fn finish(self) -> Text<'static> {
        let prefix_style = if self.streaming {
            self.styles.assistant_prefix_streaming()
        } else {
            self.styles.assistant_prefix()
        };
        let continuation_style = self.styles.assistant_text();
        let mut lines = Vec::with_capacity(self.lines.len());
        for (index, runs) in self.lines.into_iter().enumerate() {
            let prefix = if index == 0 {
                format!("{} ", self.symbols.assistant)
            } else {
                "  ".to_string()
            };
            let prefix = clip_plain(&prefix, self.width);
            let mut spans = vec![Span::styled(
                prefix,
                if index == 0 {
                    prefix_style
                } else {
                    continuation_style
                },
            )];
            spans.extend(
                runs.into_iter()
                    .map(|run| Span::styled(run.text, run.style)),
            );
            lines.push(Line::from(spans));
        }
        Text::from(lines)
    }
}

fn table_padding(available: usize, align: Option<&Alignment>) -> (usize, usize) {
    match align {
        Some(Alignment::Right) => (available, 0),
        Some(Alignment::Center) => (available / 2, available - available / 2),
        _ => (0, available),
    }
}

fn cell_natural_width(cell: &[StyledRun]) -> usize {
    runs_width(cell)
}

fn runs_width(runs: &[StyledRun]) -> usize {
    runs.iter().map(|run| run.text.width()).sum()
}

fn wrap_plain_line(line: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if line.is_empty() {
        return vec![String::new()];
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut used = 0usize;
    for ch in line.chars() {
        let char_width = ch.width().unwrap_or(0);
        if !current.is_empty() && used.saturating_add(char_width) > width {
            lines.push(std::mem::take(&mut current));
            used = 0;
        }
        if char_width > width {
            continue;
        }
        current.push(ch);
        used = used.saturating_add(char_width);
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

fn wrap_runs(runs: &[StyledRun], max_width: usize) -> Vec<Vec<StyledRun>> {
    let width = max_width.max(1);
    let mut lines = Vec::new();
    let mut segment = Vec::new();
    for run in runs {
        for ch in run.text.chars() {
            if ch == '\n' {
                wrap_glyph_segment(&segment, width, &mut lines);
                segment.clear();
            } else {
                segment.push(Glyph {
                    ch,
                    width: ch.width().unwrap_or(0),
                    style: run.style,
                });
            }
        }
    }
    wrap_glyph_segment(&segment, width, &mut lines);
    if lines.is_empty() {
        lines.push(Vec::new());
    }
    lines
}

fn wrap_glyph_segment(glyphs: &[Glyph], width: usize, lines: &mut Vec<Vec<StyledRun>>) {
    if glyphs.is_empty() {
        lines.push(Vec::new());
        return;
    }
    let mut line = Vec::new();
    let mut used = 0usize;
    let mut pending = Vec::new();
    let mut pending_width = 0usize;
    let mut index = 0usize;
    while index < glyphs.len() {
        if glyphs[index].ch.is_whitespace() {
            let glyph = glyphs[index];
            pending.push(glyph);
            pending_width = pending_width.saturating_add(glyph.width);
            index += 1;
            continue;
        }
        let start = index;
        let mut word_width = 0usize;
        while index < glyphs.len() && !glyphs[index].ch.is_whitespace() {
            word_width = word_width.saturating_add(glyphs[index].width);
            index += 1;
        }
        let word = &glyphs[start..index];
        if !line.is_empty()
            && used
                .saturating_add(pending_width)
                .saturating_add(word_width)
                > width
        {
            lines.push(glyph_to_runs(&line));
            line.clear();
            used = 0;
            pending.clear();
            pending_width = 0;
        }
        if line.is_empty() {
            pending.clear();
            pending_width = 0;
        } else if !pending.is_empty() {
            line.append(&mut pending);
            used = used.saturating_add(pending_width);
            pending_width = 0;
        }
        for glyph in word {
            if glyph.width > width {
                continue;
            }
            if !line.is_empty() && used.saturating_add(glyph.width) > width {
                lines.push(glyph_to_runs(&line));
                line.clear();
                used = 0;
            }
            line.push(*glyph);
            used = used.saturating_add(glyph.width);
        }
    }
    if !line.is_empty() {
        lines.push(glyph_to_runs(&line));
    } else if lines.is_empty() {
        lines.push(Vec::new());
    }
}

fn glyph_to_runs(glyphs: &[Glyph]) -> Vec<StyledRun> {
    let mut runs: Vec<StyledRun> = Vec::new();
    for glyph in glyphs {
        if let Some(last) = runs.last_mut()
            && last.style == glyph.style
        {
            let last: &mut StyledRun = last;
            last.text.push(glyph.ch);
            continue;
        }
        runs.push(StyledRun {
            text: glyph.ch.to_string(),
            style: glyph.style,
        });
    }
    runs
}

fn clip_runs(runs: &[StyledRun], max_width: usize) -> Vec<StyledRun> {
    if max_width == 0 {
        return Vec::new();
    }
    let mut used = 0usize;
    let mut out = Vec::new();
    for run in runs {
        let mut text = String::new();
        for ch in run.text.chars() {
            let width = ch.width().unwrap_or(0);
            if used.saturating_add(width) > max_width {
                actual_push(&mut out, &text, run.style);
                return out;
            }
            used = used.saturating_add(width);
            text.push(ch);
        }
        actual_push(&mut out, &text, run.style);
    }
    out
}

fn actual_push(out: &mut Vec<StyledRun>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.style == style
    {
        last.text.push_str(text);
    } else {
        out.push(StyledRun {
            text: text.to_string(),
            style,
        });
    }
}

fn clip_plain(text: &str, max_width: usize) -> String {
    let mut used = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let width = ch.width().unwrap_or(0);
        if used.saturating_add(width) > max_width {
            break;
        }
        used = used.saturating_add(width);
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::theme::Theme;
    use ratatui::style::Modifier;
    use unicode_width::UnicodeWidthStr;

    fn styles() -> Styles {
        Styles::new(Theme::dark().palette)
    }

    fn symbols() -> Symbols {
        Symbols::unicode("❯".into())
    }

    fn render(source: &str, width: u16) -> Text<'static> {
        text(source, width, &symbols(), styles(), false)
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn rendered_text(text: &Text<'_>) -> String {
        text.lines
            .iter()
            .map(line_text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn assert_fits(text: &Text<'_>, width: u16) {
        for line in &text.lines {
            let used: usize = line.spans.iter().map(|span| span.content.width()).sum();
            assert!(
                used <= usize::from(width),
                "line width {used} exceeds {width}: {:?}",
                line_text(line)
            );
        }
    }

    fn span_style(text: &Text<'_>, needle: &str) -> Style {
        text.lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.contains(needle))
            .map_or_else(Style::new, |span| span.style)
    }

    #[test]
    fn renders_bold_italic_nested_emphasis_and_inline_code() {
        let rendered = render("**bold** *italic* ***both*** `code` plain", 80);
        let plain = rendered_text(&rendered);
        assert!(plain.contains("bold italic both code plain"));
        assert!(!plain.contains('*'));
        assert!(!plain.contains('`'));

        assert!(
            span_style(&rendered, "bold")
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            span_style(&rendered, "italic")
                .add_modifier
                .contains(Modifier::ITALIC)
        );
        let both = span_style(&rendered, "both").add_modifier;
        assert!(both.contains(Modifier::BOLD));
        assert!(both.contains(Modifier::ITALIC));
        let code = span_style(&rendered, "code");
        assert_eq!(code.fg, Some(Theme::dark().palette.info));
        assert_fits(&rendered, 80);
    }

    #[test]
    fn renders_headings_ordered_unordered_and_nested_lists() {
        let source = "# Title\n\n- first\n  - nested\n- second\n\n1. one\n2. two";
        let rendered = render(source, 60);
        let plain = rendered_text(&rendered);
        assert!(plain.contains("Title"));
        assert!(!plain.contains("# Title"));
        assert!(plain.contains("• first"));
        assert!(plain.contains("  • nested"));
        assert!(plain.contains("• second"));
        assert!(plain.contains("1. one"));
        assert!(plain.contains("2. two"));
        assert!(!plain.contains("- first"));

        let wrapped = render("- a long list item that wraps across lines", 20);
        let wrapped_plain = rendered_text(&wrapped);
        let wrapped_lines: Vec<&str> = wrapped_plain.lines().collect();
        assert!(wrapped_lines[0].contains("• a long list"));
        assert!(
            wrapped_lines
                .iter()
                .skip(1)
                .any(|line| line.starts_with("    "))
        );
        assert!(wrapped_lines.iter().skip(1).all(|line| !line.contains('•')));
        assert_fits(&wrapped, 20);
    }

    #[test]
    fn renders_tables_with_inline_markdown_and_narrow_wrapping() {
        let source = "| Name | Info |\n| --- | --- |\n| **Alice** | has `code` and a longer description |\n| Bob | x |";
        let rendered = render(source, 34);
        let plain = rendered_text(&rendered);
        assert!(plain.contains("┌"));
        assert!(plain.contains("│ Name"));
        assert!(plain.contains("Alice"));
        assert!(plain.contains("code"));
        assert!(plain.contains("description"));
        assert!(!plain.contains("**"));
        assert!(!plain.contains('`'));
        assert!(!plain.contains("| --- |"));
        assert_fits(&rendered, 34);

        let narrow = render(source, 22);
        let narrow_plain = rendered_text(&narrow);
        assert!(narrow_plain.contains("Alice"));
        assert!(narrow_plain.contains("code"));
        assert_fits(&narrow, 22);
    }

    #[test]
    fn renders_fenced_code_blocks_with_a_language_label() {
        let rendered = render("```rust\nlet x = 1;\n```", 40);
        let plain = rendered_text(&rendered);
        assert!(plain.contains("rust"));
        assert!(plain.contains("  let x = 1;"));
        assert!(!plain.contains("```"));
        assert_eq!(
            span_style(&rendered, "rust").fg,
            Some(Theme::dark().palette.muted)
        );
        assert_eq!(
            span_style(&rendered, "let x").fg,
            Some(Theme::dark().palette.secondary)
        );

        let wrapped = render("```\na_very_long_code_identifier = value\n```", 16);
        assert!(rendered_text(&wrapped).contains("a_very_long"));
        assert_fits(&wrapped, 16);
    }

    #[test]
    fn streaming_unclosed_markup_renders_safely() {
        let bold = render("**unfinished", 40);
        assert!(rendered_text(&bold).contains("unfinished"));
        assert_fits(&bold, 40);

        let fence = render("```rust\nlet x = 1;\n", 40);
        let plain = rendered_text(&fence);
        assert!(plain.contains("rust"));
        assert!(plain.contains("let x = 1;"));
        assert!(!plain.contains("```"));
        assert_fits(&fence, 40);

        let inline = render("`unclosed", 40);
        assert!(rendered_text(&inline).contains("unclosed"));
        assert_fits(&inline, 40);
    }

    #[test]
    fn ascii_symbols_use_ascii_list_and_table_borders() {
        let ascii = Symbols::ascii(">".into());
        let rendered = text(
            "- item\n\n| A | B |\n| --- | --- |\n| x | y |",
            50,
            &ascii,
            styles(),
            false,
        );
        let plain = rendered_text(&rendered);
        assert!(plain.contains("- item"));
        assert!(plain.contains('+'));
        assert!(plain.contains("| A"));
        assert!(!plain.contains('•'));
        assert!(!plain.contains('┌'));
        assert_fits(&rendered, 50);
    }

    #[test]
    fn markdown_markers_do_not_inflate_wrapped_line_counts() {
        let plain_source =
            "bold words with italic words and code words that wrap across several lines";
        let markdown_source =
            "**bold words** with *italic words* and `code words` that wrap across several lines";
        let width = 24;
        let plain = render(plain_source, width);
        let markdown = render(markdown_source, width);
        assert_eq!(plain.lines.len(), markdown.lines.len());
        assert_eq!(
            rendered_text(&markdown).replace(['•', ' '], ""),
            rendered_text(&plain).replace(['•', ' '], "")
        );
        assert_fits(&markdown, width);
    }

    #[test]
    fn rendered_lines_never_exceed_width() {
        let source = "# Heading here\n\nA paragraph with **bold text**, a `long_inline_code_name`, and more words to wrap.\n\n1. ordered item with a long tail\n2. second\n\n- nested\n  - deeper\n\n| Column one | Column two |\n| --- | --- |\n| cell **one** | cell `two` with extra words |\n\n```rust\nlet answer = 42;\n```";
        for width in [8u16, 12, 20, 32, 48, 80] {
            let rendered = render(source, width);
            assert_fits(&rendered, width);
            assert_ne!(rendered.lines.len(), 0);
        }
    }
}
