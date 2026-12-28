//! Markdown and Org sources as one flat list of blocks.

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd, TextMergeStream};
use serde::Deserialize;

pub const MAX_BLOCKS: usize = 2048;
pub const MAX_LINKS: usize = 512;
pub const MAX_COLUMNS: usize = 32;
const MAX_NESTING: u8 = 16;
const MAX_TARGET: usize = 2048;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    #[default]
    Markdown,
    /// Markdown as desktop notifications write it: line breaks count, indentation does not
    /// make code, and a few HTML block tags are honoured.
    Notification,
    Org,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
    pub underline: bool,
    pub muted: bool,
    pub accent: bool,
    /// Smaller than the text around it, as a heading's tags are.
    pub small: bool,
    /// Index into [`Document::links`].
    pub link: Option<u16>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub text: String,
    pub style: Style,
}

pub type Runs = Vec<Run>;

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Heading(u8),
    Paragraph,
    Code,
    Rule,
    /// Rows of cells; the first row is a header when `header` is set.
    Table {
        rows: Vec<Vec<Runs>>,
        header: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    pub kind: Kind,
    pub runs: Runs,
    /// How many quotes enclose the block.
    pub quote: u8,
    /// How many lists enclose the block.
    pub depth: u8,
    /// Bullet, number or checkbox of the list item this block opens.
    pub marker: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Document {
    pub blocks: Vec<Block>,
    pub links: Vec<String>,
    pub format: Format,
    /// Size of the source.
    pub bytes: usize,
}

pub fn parse(format: Format, source: &str) -> Document {
    let mut builder = Builder {
        document: Document {
            format,
            bytes: source.len(),
            ..Document::default()
        },
        ..Builder::default()
    };
    match format {
        Format::Markdown => markdown(&mut builder, source),
        Format::Notification => markdown(&mut builder, &notification_source(source)),
        Format::Org => {
            let lines: Vec<&str> = source.lines().collect();
            org(&mut builder, &lines, 0);
        }
    }
    builder.finish()
}

#[derive(Default)]
struct Builder {
    document: Document,
    runs: Runs,
    style: Style,
    quote: u8,
    depth: u8,
    marker: Option<String>,
    full: bool,
}

impl Builder {
    fn text(&mut self, text: &str) {
        if self.style.link.is_some() || self.style.code {
            return self.push(text);
        }
        let mut rest = text;
        while let Some((start, end)) = bare_url(rest) {
            self.push(&rest[..start]);
            let target = &rest[start..end];
            let saved = self.style;
            self.style.link = self.link(target);
            self.push(target);
            self.style = saved;
            rest = &rest[end..];
        }
        self.push(rest);
    }
    fn push(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        // Controls other than line breaks and tabs have no glyph.
        let text: String = text
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect();
        match self.runs.last_mut() {
            Some(run) if run.style == self.style => run.text.push_str(&text),
            _ => self.runs.push(Run {
                text,
                style: self.style,
            }),
        }
    }
    fn styled(&mut self, text: &str, change: impl FnOnce(&mut Style)) {
        let saved = self.style;
        change(&mut self.style);
        self.push(text);
        self.style = saved;
    }
    fn link(&mut self, target: &str) -> Option<u16> {
        let links = &mut self.document.links;
        if target.is_empty() || target.len() > MAX_TARGET || links.len() >= MAX_LINKS {
            return None;
        }
        links.push(target.to_owned());
        u16::try_from(links.len() - 1).ok()
    }
    fn block(&mut self, kind: Kind, runs: Runs) {
        if self.full {
            return;
        }
        if self.document.blocks.len() + 1 >= MAX_BLOCKS {
            self.full = true;
            return self.document.blocks.push(ellipsis());
        }
        self.document.blocks.push(Block {
            kind,
            runs,
            quote: self.quote.min(MAX_NESTING),
            depth: self.depth.min(MAX_NESTING),
            marker: self.marker.take(),
        });
    }
    /// Ends the text collected so far as a block of `kind`.
    fn flush(&mut self, kind: Kind) {
        let mut runs = std::mem::take(&mut self.runs);
        if let Some(first) = runs.first_mut() {
            first.text = first.text.trim_start_matches([' ', '\n']).to_owned();
        }
        if let Some(last) = runs.last_mut() {
            last.text.truncate(last.text.trim_end().len());
        }
        runs.retain(|run| !run.text.is_empty());
        if !runs.is_empty() || self.marker.is_some() {
            self.block(kind, runs);
        }
    }
    fn finish(mut self) -> Document {
        self.flush(Kind::Paragraph);
        self.document
    }
}

fn ellipsis() -> Block {
    Block {
        kind: Kind::Paragraph,
        runs: vec![Run {
            text: "…".into(),
            style: Style::default(),
        }],
        quote: 0,
        depth: 0,
        marker: None,
    }
}

/// The first URL written out in `text`, without the punctuation that ends its sentence.
fn bare_url(text: &str) -> Option<(usize, usize)> {
    let mut from = 0;
    loop {
        let start = ["https://", "http://", "mailto:"]
            .iter()
            .filter_map(|scheme| text[from..].find(scheme).map(|at| at + from))
            .min()?;
        let url = &text[start..];
        let end = url
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"'))
            .unwrap_or(url.len());
        let mut url = &url[..end];
        loop {
            let unopened =
                url.ends_with(')') && url.matches(')').count() > url.matches('(').count();
            if !unopened && !url.ends_with(['.', ',', ';', ':', '!', '?', ']', '*', '\'']) {
                break;
            }
            url = &url[..url.len() - 1];
        }
        let inside_word = text[..start]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        let scheme = url.find(':').map_or(0, |at| at + 1);
        if !inside_word && !url[scheme..].trim_matches('/').is_empty() {
            return Some((start, start + url.len()));
        }
        from = start + 1;
    }
}

// Markdown

struct TableState {
    rows: Vec<Vec<Runs>>,
}

fn markdown(out: &mut Builder, source: &str) {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    // Next number of each open list; `None` for bullets.
    let mut lists: Vec<Option<u64>> = Vec::new();
    let mut styles: Vec<Style> = Vec::new();
    let mut table: Option<TableState> = None;
    let mut code = false;
    for event in TextMergeStream::new(Parser::new_ext(source, options)) {
        match event {
            Event::Start(tag) => match tag {
                Tag::BlockQuote(_) => {
                    out.flush(Kind::Paragraph);
                    out.quote = out.quote.saturating_add(1);
                }
                Tag::CodeBlock(_) => {
                    out.flush(Kind::Paragraph);
                    code = true;
                }
                Tag::List(start) => {
                    out.flush(Kind::Paragraph);
                    lists.push(start);
                    out.depth = out.depth.saturating_add(1);
                }
                Tag::Item => {
                    out.flush(Kind::Paragraph);
                    out.marker = Some(match lists.last_mut() {
                        Some(Some(number)) => {
                            let marker = format!("{number}.");
                            *number += 1;
                            marker
                        }
                        _ => bullet(lists.len()),
                    });
                }
                Tag::Table(_) => {
                    out.flush(Kind::Paragraph);
                    table = Some(TableState { rows: Vec::new() });
                }
                Tag::TableHead | Tag::TableRow => {
                    if let Some(table) = &mut table {
                        table.rows.push(Vec::new());
                    }
                }
                Tag::Emphasis => {
                    styles.push(out.style);
                    out.style.italic = true;
                }
                Tag::Strong => {
                    styles.push(out.style);
                    out.style.bold = true;
                }
                Tag::Strikethrough => {
                    styles.push(out.style);
                    out.style.strike = true;
                }
                Tag::Link { dest_url, .. } => {
                    styles.push(out.style);
                    out.style.link = out.link(&dest_url);
                }
                Tag::Image { .. } => {
                    styles.push(out.style);
                    out.style.muted = true;
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph | TagEnd::HtmlBlock => out.flush(Kind::Paragraph),
                TagEnd::Heading(level) => out.flush(Kind::Heading(rank(level))),
                TagEnd::BlockQuote(_) => {
                    out.flush(Kind::Paragraph);
                    out.quote = out.quote.saturating_sub(1);
                }
                TagEnd::CodeBlock => {
                    code = false;
                    code_block(out);
                }
                TagEnd::List(_) => {
                    out.flush(Kind::Paragraph);
                    lists.pop();
                    out.depth = out.depth.saturating_sub(1);
                }
                TagEnd::Item => out.flush(Kind::Paragraph),
                TagEnd::TableCell => {
                    let cell = std::mem::take(&mut out.runs);
                    if let Some(row) = table.as_mut().and_then(|table| table.rows.last_mut())
                        && row.len() < MAX_COLUMNS
                    {
                        row.push(cell);
                    }
                }
                TagEnd::Table => {
                    if let Some(table) = table.take() {
                        let rows = bounded_rows(table.rows);
                        out.block(Kind::Table { rows, header: true }, Vec::new());
                    }
                }
                TagEnd::Emphasis
                | TagEnd::Strong
                | TagEnd::Strikethrough
                | TagEnd::Link
                | TagEnd::Image => out.style = styles.pop().unwrap_or_default(),
                _ => {}
            },
            Event::Text(text) if code => out.push(&text),
            Event::Text(text) => out.text(&text),
            Event::Code(text) => out.styled(&text, |style| style.code = true),
            Event::Html(html) | Event::InlineHtml(html) => tags(out, &html),
            Event::SoftBreak => out.push(" "),
            Event::HardBreak => out.push("\n"),
            Event::Rule => {
                out.flush(Kind::Paragraph);
                out.block(Kind::Rule, Vec::new());
            }
            Event::TaskListMarker(done) => {
                out.marker = Some(if done { "☑" } else { "☐" }.into());
            }
            _ => {}
        }
    }
}

fn bullet(depth: usize) -> String {
    if depth.is_multiple_of(2) {
        "◦"
    } else {
        "•"
    }
    .into()
}

fn rank(level: HeadingLevel) -> u8 {
    level as u8
}

fn bounded_rows(mut rows: Vec<Vec<Runs>>) -> Vec<Vec<Runs>> {
    if rows.len() > MAX_BLOCKS {
        rows.truncate(MAX_BLOCKS);
        rows.push(vec![ellipsis().runs]);
    }
    rows
}

/// Ends the collected text as a code block, keeping its own indentation.
fn code_block(out: &mut Builder) {
    let text: String = std::mem::take(&mut out.runs)
        .into_iter()
        .map(|run| run.text)
        .collect();
    let text = text.trim_end_matches('\n').replace('\t', "    ");
    out.block(
        Kind::Code,
        vec![Run {
            text,
            style: Style {
                code: true,
                ..Style::default()
            },
        }],
    );
}

/// Applies the inline HTML tags that have a style here, and drops every other tag.
fn tags(out: &mut Builder, html: &str) {
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        out.text(&unescape(&rest[..open]));
        rest = &rest[open..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.split_once("-->").map_or("", |(_, after)| after);
            continue;
        }
        let Some(close) = rest.find('>') else {
            return out.text(&unescape(rest));
        };
        let inside = &rest[1..close];
        rest = &rest[close + 1..];
        let on = !inside.starts_with('/');
        let inside = inside.trim_start_matches('/');
        let name = inside
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        match name.as_str() {
            "b" | "strong" => out.style.bold = on,
            "i" | "em" => out.style.italic = on,
            "u" => out.style.underline = on,
            "s" | "del" => out.style.strike = on,
            "code" | "tt" | "kbd" => out.style.code = on,
            "a" => {
                out.style.link = attribute(inside, "href")
                    .filter(|_| on)
                    .and_then(|target| out.link(&target));
            }
            "br" => out.push("\n"),
            "img" => {
                if let Some(alt) = attribute(inside, "alt") {
                    out.styled(&alt, |style| style.muted = true);
                }
            }
            _ => {}
        }
    }
    out.text(&unescape(rest));
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    // ASCII case folding keeps byte offsets.
    let at = tag.to_ascii_lowercase().find(&format!("{name}="))? + name.len() + 1;
    let value = &tag[at..];
    let value = match value.chars().next()? {
        quote @ ('"' | '\'') => value[1..].split(quote).next()?,
        _ => value.split_whitespace().next()?,
    };
    Some(unescape(value))
}

fn unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

/// Rewrites a notification body so CommonMark reads it the way its sender meant it.
fn notification_source(body: &str) -> String {
    let mut text = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(open) = rest.find('<') {
        text.push_str(&rest[..open]);
        rest = &rest[open..];
        let Some(close) = rest.find('>') else { break };
        let name = rest[1..close].trim().to_ascii_lowercase();
        let name = name.split_whitespace().next().unwrap_or_default();
        let replacement = match name {
            "p" | "div" | "ul" | "ol" => "",
            "br" | "br/" | "/p" | "/div" | "/li" | "/ul" | "/ol" => "\n",
            "li" => "- ",
            "pre" => "<code>",
            "/pre" => "</code>",
            _ => &rest[..=close],
        };
        text.push_str(replacement);
        rest = &rest[close + 1..];
    }
    text.push_str(rest);
    let mut fenced = false;
    let mut lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            fenced = !fenced;
            lines.push(trimmed.to_owned());
        } else if fenced {
            lines.push(line.to_owned());
        } else {
            let indent = line.len() - trimmed.len();
            // Two trailing spaces are a hard break, and "===" or "---" under a line of
            // text would otherwise turn it into a heading.
            let underline = !trimmed.is_empty()
                && (trimmed.trim_end().chars().all(|c| c == '=')
                    || trimmed.trim_end().chars().all(|c| c == '-'));
            let escape = if underline { "\\" } else { "" };
            lines.push(format!("{}{escape}{trimmed}  ", " ".repeat(indent.min(3))));
        }
    }
    lines.join("\n")
}

// Org

const TODO: [&str; 9] = [
    "TODO", "NEXT", "ACTIVE", "WAITING", "WAIT", "HOLD", "PROJ", "STARTED", "REVIEW",
];
const DONE: [&str; 5] = ["DONE", "CANCELLED", "CANCELED", "KILL", "KILLED"];

fn prefix_ci(line: &str, prefix: &str) -> bool {
    line.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

struct Item {
    indent: usize,
    ordered: bool,
}

/// `(indent, marker, content)` when `line` opens a list item.
fn org_item(line: &str) -> Option<(usize, Option<&str>, &str)> {
    let rest = line.trim_start();
    let indent = line.len() - rest.len();
    let (marker, content) = rest.split_once(' ').unwrap_or((rest, ""));
    let bullet = marker == "-" || marker == "+" || (marker == "*" && indent > 0);
    let number = marker
        .strip_suffix(['.', ')'])
        .is_some_and(|n| !n.is_empty() && n.len() < 10 && n.bytes().all(|b| b.is_ascii_digit()));
    (bullet || number).then(|| (indent, number.then_some(marker), content.trim_start()))
}

fn org(out: &mut Builder, lines: &[&str], nesting: u8) {
    let mut items: Vec<Item> = Vec::new();
    let base = out.depth;
    let mut at = 0;
    while at < lines.len() && !out.full {
        let line = lines[at].trim_end();
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        at += 1;
        if trimmed.is_empty() {
            out.flush(Kind::Paragraph);
            continue;
        }
        let stars = line.bytes().take_while(|b| *b == b'*').count();
        if stars > 0 && line.as_bytes().get(stars) == Some(&b' ') {
            out.flush(Kind::Paragraph);
            items.clear();
            out.depth = base;
            org_heading(out, line[stars..].trim(), stars);
            continue;
        }
        if let Some((item_indent, number, content)) = org_item(line) {
            out.flush(Kind::Paragraph);
            while items.last().is_some_and(|item| item.indent > item_indent) {
                items.pop();
            }
            let ordered = number.is_some();
            match items.last_mut() {
                Some(item) if item.indent == item_indent => item.ordered = ordered,
                _ => items.push(Item {
                    indent: item_indent,
                    ordered,
                }),
            }
            out.depth = base.saturating_add(u8::try_from(items.len()).unwrap_or(u8::MAX));
            let checkbox = [("[ ]", "☐"), ("[X]", "☑"), ("[x]", "☑"), ("[-]", "◪")]
                .into_iter()
                .find_map(|(mark, shown)| {
                    let rest = content.strip_prefix(mark)?;
                    (rest.is_empty() || rest.starts_with(' ')).then_some((shown, rest.trim_start()))
                });
            let (marker, content) = match (checkbox, number) {
                (Some((shown, rest)), _) => (shown.to_owned(), rest),
                (None, Some(number)) => (number.to_owned(), content),
                (None, None) => (bullet(items.len()), content),
            };
            out.marker = Some(marker);
            match content.split_once(" :: ") {
                Some((term, description)) if !ordered => {
                    let saved = out.style;
                    out.style.bold = true;
                    org_inline(out, term, 0);
                    out.style = saved;
                    out.push("  ");
                    org_inline(out, description, 0);
                }
                _ => org_inline(out, content, 0),
            }
            continue;
        }
        // Text at or left of an item's bullet ends that item.
        if items.last().is_some_and(|item| indent <= item.indent) {
            out.flush(Kind::Paragraph);
            while items.last().is_some_and(|item| indent <= item.indent) {
                items.pop();
            }
            out.depth = base.saturating_add(u8::try_from(items.len()).unwrap_or(u8::MAX));
        }
        if let Some(keyword) = trimmed.strip_prefix("#+") {
            out.flush(Kind::Paragraph);
            if prefix_ci(keyword, "begin_") {
                let name = keyword[6..].split_whitespace().next().unwrap_or_default();
                let end = lines[at..].iter().position(|line| {
                    let line = line.trim_start();
                    prefix_ci(line, "#+end_") && line[6..].trim_end().eq_ignore_ascii_case(name)
                });
                let Some(end) = end.map(|end| at + end) else {
                    // An unclosed block is ordinary text.
                    out.push(trimmed);
                    continue;
                };
                org_block(out, name, &lines[at..end], nesting);
                at = end + 1;
            } else if prefix_ci(keyword, "title:") {
                org_inline(out, keyword[6..].trim(), 0);
                out.flush(Kind::Heading(1));
            }
            continue;
        }
        if trimmed == "#" || trimmed.starts_with("# ") {
            continue;
        }
        if trimmed.len() > 2 && trimmed.starts_with(':') && trimmed.ends_with(':') {
            let name = &trimmed[1..trimmed.len() - 1];
            let end = lines[at..]
                .iter()
                .take_while(|line| !line.starts_with("* "))
                .position(|line| line.trim().eq_ignore_ascii_case(":end:"));
            if let Some(end) = end
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
            {
                out.flush(Kind::Paragraph);
                at += end + 1;
                continue;
            }
        }
        if trimmed.starts_with("CLOCK: ") {
            continue;
        }
        if ["SCHEDULED:", "DEADLINE:", "CLOSED:"]
            .iter()
            .any(|word| trimmed.starts_with(word))
        {
            out.flush(Kind::Paragraph);
            out.styled(trimmed, |style| style.muted = true);
            out.flush(Kind::Paragraph);
            continue;
        }
        if trimmed.len() >= 5 && trimmed.bytes().all(|b| b == b'-') {
            out.flush(Kind::Paragraph);
            out.block(Kind::Rule, Vec::new());
            continue;
        }
        if trimmed.starts_with('|') {
            out.flush(Kind::Paragraph);
            let count = lines[at..]
                .iter()
                .take_while(|line| line.trim_start().starts_with('|'))
                .count();
            org_table(out, &lines[at - 1..at + count]);
            at += count;
            continue;
        }
        if trimmed == ":" || trimmed.starts_with(": ") {
            out.flush(Kind::Paragraph);
            let count = lines[at..]
                .iter()
                .map(|line| line.trim_start())
                .take_while(|line| *line == ":" || line.starts_with(": "))
                .count();
            for line in &lines[at - 1..at + count] {
                let line = line.trim_start();
                out.push(line.get(2..).unwrap_or_default());
                out.push("\n");
            }
            at += count;
            code_block(out);
            continue;
        }
        if out.runs.last().is_some_and(|run| !run.text.ends_with('\n')) {
            out.push(" ");
        }
        match trimmed.strip_suffix("\\\\") {
            Some(text) => {
                org_inline(out, text, 0);
                out.push("\n");
            }
            None => org_inline(out, trimmed, 0),
        }
    }
    out.flush(Kind::Paragraph);
    out.depth = base;
}

fn org_heading(out: &mut Builder, text: &str, stars: usize) {
    let (first, rest) = text.split_once(' ').unwrap_or((text, ""));
    let mut text = text;
    let done = DONE.contains(&first);
    if done || TODO.contains(&first) {
        out.styled(first, |style| {
            style.accent = !done;
            style.muted = done;
        });
        out.push(" ");
        text = rest.trim_start();
    }
    if let Some((priority, rest)) = text
        .strip_prefix("[#")
        .and_then(|rest| rest.split_once(']'))
        .filter(|(priority, _)| priority.len() == 1)
    {
        out.styled(priority, |style| style.accent = true);
        out.push(" ");
        text = rest.trim_start();
    }
    let tags = text
        .rsplit_once(char::is_whitespace)
        .filter(|(_, tags)| tags.len() > 2 && tags.starts_with(':') && tags.ends_with(':'));
    let (title, tags) = tags.unwrap_or((text, ""));
    org_inline(out, title.trim_end(), 0);
    let tags = tags.trim_matches(':').replace(':', " · ");
    if !tags.is_empty() {
        out.styled(&format!("  {tags}"), |style| {
            style.muted = true;
            style.small = true;
        });
    }
    out.flush(Kind::Heading(u8::try_from(stars.min(6)).unwrap_or(6)));
}

fn org_block(out: &mut Builder, name: &str, lines: &[&str], nesting: u8) {
    let quote = name.eq_ignore_ascii_case("quote") || name.eq_ignore_ascii_case("verse");
    if name.eq_ignore_ascii_case("export") || name.eq_ignore_ascii_case("comment") {
        return;
    }
    let code = name.eq_ignore_ascii_case("src") || name.eq_ignore_ascii_case("example");
    if code || nesting >= MAX_NESTING {
        let indent = lines
            .iter()
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.len() - line.trim_start_matches(' ').len())
            .min()
            .unwrap_or(0);
        for line in lines {
            let line = line.get(indent..).unwrap_or_default();
            // Org writes a comma before lines it would otherwise read as syntax.
            let line = match line.strip_prefix(',') {
                Some(rest) if rest.starts_with(['*', '#', ',']) => rest,
                _ => line,
            };
            out.push(line);
            out.push("\n");
        }
        return code_block(out);
    }
    if name.eq_ignore_ascii_case("verse") {
        out.quote = out.quote.saturating_add(1);
        for line in lines {
            org_inline(out, line.trim_end(), 0);
            out.push("\n");
        }
        out.flush(Kind::Paragraph);
        out.quote -= 1;
        return;
    }
    let quoted = u8::from(quote);
    out.quote = out.quote.saturating_add(quoted);
    org(out, lines, nesting + 1);
    out.quote = out.quote.saturating_sub(quoted);
}

fn org_table(out: &mut Builder, lines: &[&str]) {
    let mut rows = Vec::new();
    let mut header = false;
    for line in lines {
        let line = line.trim();
        if line.starts_with("|-") {
            header |= rows.len() == 1;
            continue;
        }
        let inner = line.trim_start_matches('|');
        let inner = inner.strip_suffix('|').unwrap_or(inner);
        let cells: Vec<&str> = inner.split('|').map(str::trim).collect();
        // Rows of "<l5>" cookies only set column widths.
        if cells
            .iter()
            .all(|cell| cell.is_empty() || (cell.starts_with('<') && cell.ends_with('>')))
            && cells.iter().any(|cell| !cell.is_empty() && cell.len() < 6)
        {
            continue;
        }
        let row = cells
            .into_iter()
            .take(MAX_COLUMNS)
            .map(|cell| {
                org_inline(out, cell, 0);
                std::mem::take(&mut out.runs)
            })
            .collect();
        rows.push(row);
    }
    if !rows.is_empty() {
        let rows = bounded_rows(rows);
        out.block(Kind::Table { rows, header }, Vec::new());
    }
}

/// Text with Org's emphasis, links and timestamps applied.
fn org_inline(out: &mut Builder, text: &str, nesting: u8) {
    let mut plain = 0;
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        let Some(first) = rest.chars().next() else {
            break;
        };
        let before = text[..at].chars().next_back();
        let used = match first {
            '[' if rest.starts_with("[[") => org_link(rest),
            '<' | '[' => org_timestamp(rest).map(|end| (end, Inline::Time)),
            '*' | '/' | '_' | '+' | '=' | '~'
                if before.is_none_or(|c| c.is_whitespace() || "-–—({'\"".contains(c)) =>
            {
                org_emphasis(rest, first).map(|end| (end, Inline::Emphasis(first)))
            }
            _ => None,
        };
        let Some((end, inline)) = used else {
            at += first.len_utf8();
            continue;
        };
        out.text(&text[plain..at]);
        let saved = out.style;
        match inline {
            Inline::Link(target, shown) => {
                out.style.link = out.link(target);
                if nesting < MAX_NESTING && shown != target {
                    org_inline(out, shown, nesting + 1);
                } else {
                    out.push(shown);
                }
            }
            Inline::Time => out.styled(&rest[..end], |style| style.muted = true),
            Inline::Emphasis(mark) => {
                let inside = &rest[1..end - 1];
                match mark {
                    '*' => out.style.bold = true,
                    '/' => out.style.italic = true,
                    '_' => out.style.underline = true,
                    '+' => out.style.strike = true,
                    _ => out.style.code = true,
                }
                if matches!(mark, '=' | '~') || nesting >= MAX_NESTING {
                    out.push(inside);
                } else {
                    org_inline(out, inside, nesting + 1);
                }
            }
        }
        out.style = saved;
        at += end;
        plain = at;
    }
    out.text(&text[plain..]);
}

enum Inline<'a> {
    Link(&'a str, &'a str),
    Time,
    Emphasis(char),
}

fn org_link(text: &str) -> Option<(usize, Inline<'_>)> {
    let end = text.find("]]")?;
    let inside = &text[2..end];
    let (target, shown) = inside.split_once("][").unwrap_or((inside, inside));
    (!target.is_empty() && !inside.contains('\n')).then_some((end + 2, Inline::Link(target, shown)))
}

fn org_timestamp(text: &str) -> Option<usize> {
    let close = if text.starts_with('<') { '>' } else { ']' };
    let end = text.find(close)?;
    let date = text.as_bytes().get(1..11)?;
    let dated = date.iter().enumerate().all(|(index, byte)| match index {
        4 | 7 => *byte == b'-',
        _ => byte.is_ascii_digit(),
    });
    (dated && end < 64).then_some(end + 1)
}

/// Length of the emphasis that opens `text` with `mark`, or `None` when it never closes.
fn org_emphasis(text: &str, mark: char) -> Option<usize> {
    if text[1..].chars().next().is_none_or(char::is_whitespace) {
        return None;
    }
    let mut from = 2;
    while let Some(at) = text.get(from..)?.find(mark).map(|at| at + from) {
        let before = text[..at].chars().next_back();
        let after = text[at + 1..].chars().next();
        if before.is_some_and(|c| !c.is_whitespace())
            && after.is_none_or(|c| c.is_whitespace() || "-–—.,:;!?'\")}[\\".contains(c))
        {
            return Some(at + 1);
        }
        from = at + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One line per block: nesting, marker, kind and marked-up text.
    fn outline(format: Format, source: &str) -> Vec<String> {
        let runs = |runs: &Runs| -> String {
            runs.iter()
                .map(|run| {
                    let s = run.style;
                    let marks: String = [
                        (s.bold, 'b'),
                        (s.italic, 'i'),
                        (s.code, 'c'),
                        (s.strike, 's'),
                        (s.underline, 'u'),
                        (s.muted, 'm'),
                        (s.accent, 'a'),
                        (s.link.is_some(), 'l'),
                    ]
                    .into_iter()
                    .filter_map(|(on, mark)| on.then_some(mark))
                    .collect();
                    if marks.is_empty() {
                        run.text.clone()
                    } else {
                        format!("{marks}({})", run.text)
                    }
                })
                .collect()
        };
        parse(format, source)
            .blocks
            .iter()
            .map(|block| {
                let body = match &block.kind {
                    Kind::Heading(level) => format!("h{level} {}", runs(&block.runs)),
                    Kind::Paragraph => runs(&block.runs),
                    Kind::Code => format!("code {:?}", block.runs[0].text),
                    Kind::Rule => "rule".into(),
                    Kind::Table { rows, header } => rows
                        .iter()
                        .map(|row| row.iter().map(&runs).collect::<Vec<_>>().join("|"))
                        .collect::<Vec<_>>()
                        .join(if *header { "/" } else { ";" }),
                };
                let marker = block
                    .marker
                    .as_ref()
                    .map_or(String::new(), |marker| format!("{marker} "));
                format!(
                    "{}{}{marker}{body}",
                    ">".repeat(block.quote.into()),
                    "  ".repeat(block.depth.into())
                )
            })
            .collect()
    }

    #[test]
    fn markdown_and_org_give_the_same_blocks() {
        let markdown = "# Title\n\nSome **bold *both*** and `code`, [site](https://a.b).\n\n\
            - one\n  - two\n- [x] done\n\n1. first\n\n> quoted\n\n```sh\nls\n  -l\n```\n\n\
            | A | B |\n|---|---|\n| 1 | ~~2~~ |\n\n---\n";
        let org = "* Title\nSome *bold /both/* and ~code~, [[https://a.b][site]].\n\n\
            - one\n  - two\n- [X] done\n\n1. first\n\n#+begin_quote\nquoted\n#+end_quote\n\n\
            #+begin_src sh\nls\n  -l\n#+end_src\n\n| A | B |\n|---+---|\n| 1 | +2+ |\n\n-----\n";
        let expected = [
            "h1 Title",
            "Some b(bold )bi(both) and c(code), l(site).",
            "  • one",
            "    ◦ two",
            "  ☑ done",
            "  1. first",
            ">quoted",
            "code \"ls\\n  -l\"",
            "A|B/1|s(2)",
            "rule",
        ];
        assert_eq!(outline(Format::Markdown, markdown), expected);
        assert_eq!(outline(Format::Org, org), expected);
    }

    #[test]
    fn org_hides_metadata_and_keeps_unknown_syntax() {
        let source = "#+title: Notes\n:PROPERTIES:\n:ID: x\n:END:\n\
            ** TODO [#A] Fix it :ui:bug:\nSCHEDULED: <2026-12-28 Mon>\n\
            See [[id:7afd][the node]], a/b/c and 2 * 3 * 4.\n#+begin_open\nleft open\n";
        assert_eq!(
            outline(Format::Org, source),
            [
                "h1 Notes",
                "h2 a(TODO) a(A) Fix itm(  ui · bug)",
                "m(SCHEDULED: <2026-12-28 Mon>)",
                "See l(the node), a/b/c and 2 * 3 * 4.",
                "#+begin_open left open",
            ]
        );
    }

    #[test]
    fn notifications_keep_line_breaks_and_their_html() {
        let body = "<b>Ana</b> wrote:\n    see https://a.b/x_y_z.\n<a href=\"https://c.d\">open</a>\
            <br/>a &lt; b<script>";
        assert_eq!(
            outline(Format::Notification, body),
            ["b(Ana) wrote:\nsee l(https://a.b/x_y_z).\nl(open)\na < b"]
        );
        assert_eq!(
            outline(
                Format::Notification,
                "Total\n-----\n<ul><li>x</li><li>y</li></ul>"
            )[0],
            "Total\n-----"
        );
    }

    #[test]
    fn oversized_sources_end_in_an_ellipsis() {
        let document = parse(Format::Markdown, &"a\n\n".repeat(MAX_BLOCKS + 10));
        assert_eq!(document.blocks.len(), MAX_BLOCKS);
        assert_eq!(document.blocks.last(), Some(&ellipsis()));
        let deep = format!("{}x", "> ".repeat(400));
        assert_eq!(parse(Format::Markdown, &deep).blocks[0].quote, MAX_NESTING);
    }
}
