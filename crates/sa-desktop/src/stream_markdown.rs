//! Incremental cache for one live reply. A closed prefix is immutable until
//! the journal replaces or truncates the text (e.g. the 60 KB delta window).
//!
//! A segment is closed by a fenced code block that has been closed, or by a
//! blank line outside a fence. A blank line only closes the segment once the
//! next line has started and cannot continue an earlier block: it begins in
//! the first column and is not a list item, so a loose list, an indented code
//! block or a list item's continuation is never split.
use super::Block;
use pulldown_cmark::Event;
use std::ops::Range;
use std::sync::Arc;

pub type Blocks = Arc<Vec<Arc<Block>>>;

#[derive(Default)]
#[cfg_attr(test, derive(Clone))]
pub struct Stream {
    source: String,
    boundary: usize,
    closed: Vec<Arc<Block>>,
    // At EOF, a closer may still become literal code on the next delta.
    pending_closer: bool,
    rendered: Blocks,
    #[cfg(test)]
    parsed_segments: Vec<String>,
}

impl Stream {
    pub fn update(&mut self, raw: &str) -> Blocks {
        let src = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        if self.source == src {
            return self.rendered.clone();
        }
        if self.pending_closer
            && src.strip_prefix(&self.source).is_some_and(|next| {
                // Reuse the parser's EOF decision only if that exact line
                // ends here. If its contents change, let the parser decide.
                next.starts_with('\n') || next.starts_with("\r\n")
            })
        {
            // The closing fence at the old end is complete: everything
            // rendered so far ends with that fence.
            self.closed.clone_from(self.rendered.as_ref());
            self.boundary = self.source.len();
        } else if !src.starts_with(&self.source) {
            // Replacement can change the first line after a former boundary
            // into a list continuation. Re-evaluate the entire replacement.
            self.closed.clear();
            self.boundary = 0;
        }
        let tail = &src[self.boundary..];
        let events: Vec<_> = super::parser(tail).into_offset_iter().collect();
        let (cut, pending_closer) = boundary(tail, &events);
        // A seal always lies between complete top-level blocks. Consume the
        // same events for rendering, including reference resolution in this tail.
        let before = events.partition_point(|(_, range)| range.start < cut);
        let mut events = events.into_iter().map(|(event, _)| event);
        self.pending_closer = pending_closer;
        if cut > 0 {
            let blocks = self.render_segment(&tail[..cut], events.by_ref().take(before));
            self.closed.extend(blocks);
            self.boundary += cut;
        }
        let mut rendered = self.closed.clone();
        rendered.extend(self.render_segment(&tail[cut..], events));
        self.source.clear();
        self.source.push_str(src);
        self.rendered = Arc::new(rendered);
        self.rendered.clone()
    }

    fn render_segment<'a>(
        &mut self,
        segment: &str,
        events: impl Iterator<Item = Event<'a>>,
    ) -> Vec<Arc<Block>> {
        if segment
            .bytes()
            .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            return Vec::new();
        }
        #[cfg(test)]
        self.parsed_segments.push(segment.to_owned());
        super::render_events(events)
            .into_iter()
            .map(Arc::new)
            .collect()
    }
}

/// Only the parser knows whether a fence/blank line belongs to a nested
/// container. Inspect the offsets of top-level blocks in the still-open tail.
/// A possible reference use or definition keeps the rest together: later
/// definitions can change the rendering of text *before* the definition.
fn boundary(src: &str, events: &[(Event<'_>, Range<usize>)]) -> (usize, bool) {
    use pulldown_cmark::{CodeBlockKind, Event, Tag};
    if !src.contains('\n') {
        return (0, false);
    }
    let mut checked = 0;
    let mut cut = 0;
    let mut depth = 0;
    for (event, range) in events {
        let top = depth == 0;
        match event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth -= 1,
            _ => {}
        }
        if !top {
            continue;
        }
        let start = range.start;
        if start < checked {
            continue;
        }
        // A definition may emit no events. Check source gaps as well
        // as ordinary blocks, but brackets inside fenced code are literal.
        if src[checked..start].contains('[') {
            break;
        }
        checked = start;
        // A partial next line can still turn into an ordered or unordered
        // list marker. Leave those prefixes open as well.
        let column_zero = src[..start].strip_suffix('\n');
        if column_zero.is_some_and(|s| {
            s.rsplit('\n')
                .next()
                .is_some_and(|l| l.trim_matches([' ', '\t', '\r']).is_empty())
        }) && !matches!(
            event,
            Event::Start(
                Tag::List(_) | Tag::BlockQuote(_) | Tag::CodeBlock(CodeBlockKind::Indented)
            )
        ) && src[start..].chars().next().is_some_and(|c| {
            !c.is_whitespace()
                && !c.is_ascii_digit()
                && !matches!(c, '-' | '+' | '*' | '>' | '\u{feff}')
        }) {
            cut = start;
        }
        if !matches!(
            event,
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_)))
        ) {
            continue;
        }
        // The offset starts at the opener's marker. An unclosed block also
        // produces an End event, hence check the actual last source line.
        let raw = &src[range.clone()];
        let Some((_, last)) = raw.rsplit_once('\n') else {
            continue;
        };
        let marker = raw.as_bytes()[0];
        let width = raw.bytes().take_while(|b| *b == marker).count();
        let line = last.trim_start_matches(' ');
        let n = line.bytes().take_while(|b| *b == marker).count();
        if last.len() - line.len() > 3
            || n < width
            || !line[n..].trim_matches([' ', '\r']).is_empty()
        {
            continue;
        }
        let rest = &src[range.end..];
        if let Some(after) = rest
            .strip_prefix("\r\n")
            .or_else(|| rest.strip_prefix('\n'))
        {
            cut = src.len() - after.len();
            checked = cut;
        } else if rest.is_empty() || rest == "\r" {
            return (cut, true);
        }
    }
    (cut, false)
}
#[cfg(test)]
mod tests {
    use super::*;

    fn closed_prefix(src: &str) -> (usize, bool) {
        boundary(
            src,
            &super::super::parser(src)
                .into_offset_iter()
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn unclosed_fence_parses_once_per_update() {
        let mut stream = Stream::default();
        let mut text = "```rust\n".to_owned();
        for _ in 0..8 {
            text.push_str("let n = 1;\n");
            let before = super::super::PARSE_CALLS.with(|n| n.get());
            let rendered = stream.update(&text);
            assert_eq!(super::super::PARSE_CALLS.with(|n| n.get()), before + 1);
            assert_eq!(blocks(&rendered), full(&text));
        }
    }

    fn full(src: &str) -> Vec<Block> {
        super::super::parse(src)
    }

    fn blocks(b: &Blocks) -> Vec<Block> {
        b.iter().map(|b| b.as_ref().clone()).collect()
    }

    #[test]
    fn parses_only_the_tail_after_blank_lines_and_matching_fences() {
        let mut stream = Stream::default();
        let head = "\u{feff}## 标题\r\n\r\n";
        let code = "~~~~rust\r\nlet a = 1;\r\n\r\n~~~\r\n~~~~\r\n";
        let blocks = stream.update(&format!("{head}{code}尾"));
        assert!(matches!(blocks[0].as_ref(), Block::Heading(2, _)));
        assert!(matches!(blocks[1].as_ref(), Block::Code {text, ..} if text.contains("~~~")));
        let calls = stream.parsed_segments.len();
        let extended = stream.update(&format!("{head}{code}尾部"));
        assert_eq!(&stream.parsed_segments[calls..], &["尾部"]);
        assert!(Arc::ptr_eq(&blocks[0], &extended[0]));
        assert!(Arc::ptr_eq(&blocks[1], &extended[1]));
        stream.update(&format!("{head}{code}尾部"));
        assert_eq!(stream.parsed_segments.len(), calls + 1);
        let reset = stream.update("换了正文");
        assert_eq!(reset.len(), 1);
        assert!(matches!(reset[0].as_ref(), Block::Para(_)));
    }

    #[test]
    fn a_closing_fence_at_a_chunk_boundary_can_be_reused_or_extended() {
        let mut s = Stream::default();
        let prefix = "```text\na\n```";
        let first = s.update(prefix);
        let calls = s.parsed_segments.len();
        let next = s.update(&format!("{prefix}\nmore"));
        assert!(Arc::ptr_eq(&first[0], &next[0]));
        assert_eq!(&s.parsed_segments[calls..], &["more"]);
        let mut s = Stream::default();
        s.update(prefix);
        let changed = s.update(&format!("{prefix}literal\n"));
        assert!(
            matches!(changed[0].as_ref(), Block::Code {text,..} if text.contains("```literal"))
        );
    }

    #[test]
    fn tab_appended_to_a_pending_tilde_closer_keeps_the_tail_in_code() {
        let mut stream = Stream::default();
        let prefix = "~~~rust\nfirst\n~~~";
        stream.update(prefix);
        let tail = format!("{prefix}\t\nsecond\n");
        let actual = blocks(&stream.update(&tail));
        assert_eq!(actual, full(&tail));
        assert!(matches!(actual.as_slice(), [Block::Code { text, .. }] if text.contains("second")));
        let finished = format!("{tail}~~~\nafter");
        assert_eq!(blocks(&stream.update(&finished)), full(&finished));
    }

    #[test]
    fn keeps_blank_lines_and_shorter_closers_inside_an_open_fence() {
        let mut stream = Stream::default();
        stream.update("一\n\n````\na\n\n```\n");
        assert_eq!(stream.boundary, "一\n\n".len());
        stream.update("一\n\n````\na\n\n```\n````\n二");
        assert_eq!(&stream.source[stream.boundary..], "二");
        assert_eq!(
            stream
                .parsed_segments
                .iter()
                .filter(|s| s.starts_with('一'))
                .count(),
            1
        );
    }

    #[test]
    fn a_blank_line_waits_for_a_line_that_cannot_continue_the_block_before() {
        // Each text is streamed byte range by byte range; the incremental
        // result must equal a full parse at every step.
        let texts = [
            "1. 第一项\n\n2. 第二项\n\n段落\n",
            "- 项目\n\n  续段\n\n    缩进代码\n\n结尾\n",
            "    代码一\n\n    代码二\n\n正文\n",
            "- 列表\n  ```rust\n  let a = 1;\n\n  let b = 2;\n  ```\n\n结束\n",
            "> 引用\n\n正文 **粗体**\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n---\n\n尾\n",
        ];
        for text in texts {
            let mut stream = Stream::default();
            let mut at = 0;
            while at < text.len() {
                at = (at + 3).min(text.len());
                while !text.is_char_boundary(at) {
                    at += 1;
                }
                let got = blocks(&stream.update(&text[..at]));
                assert_eq!(got, full(&text[..at]), "{:?}", &text[..at]);
            }
        }
        // A blank line followed by a list item or indented text stays open.
        assert_eq!(closed_prefix("1. a\n\n2"), (0, false));
        assert_eq!(closed_prefix("- a\n\n  b"), (0, false));
        assert_eq!(closed_prefix("a\n\n"), (0, false));
        assert_eq!(closed_prefix("a\n\nb"), ("a\n\n".len(), false));
        // An indented fence inside a list item does not close a segment.
        assert_eq!(closed_prefix("- x\n  ```\n  y\n  ```\n"), (0, false));
    }

    #[test]
    fn every_chunking_agrees_with_a_full_parse_at_every_character_boundary() {
        // Explore the DAG of all chunkings. At a given source prefix, two
        // histories with equal closed blocks, boundary and pending closer
        // have exactly the same possible next transitions.
        for nested in [
            "> quote\n> ~~~\n> x\n> ~~~\n",
            "    ```\n    code\n    ```\n",
            "[ref]: /url\n\nuses [ref]\n\nlast",
        ] {
            assert_eq!(closed_prefix(nested), (0, false), "{nested:?}");
        }
        let samples = [
            "头\n\n1. a\n\n2. b\n   - c\n\n     续段\n\n尾",
            "a\n\n    one\n\n    two\n\n正文",
            "- 列表\n  ```rs\n  a\n\n  b\n  ```\n\n  后续\n\n尾",
            "> 引用\n> ~~~\n> a\n>\n> b\n> ~~~\n> 尾\n\n后",
            "   ~~~~rs\r\na\r\n~~~\r\n  ~~~~\r\n尾",
            "~~~rust\nfirst\n~~~\t\nsecond\n~~~\nafter",
            "\u{feff}## 标题\r\n\r\n正文\r\n\r\n表\n---\n",
            "甲\n\n```rs\na[i]\n```\n\n未完\n\n尾",
            "见 [甲][k]。\n\n```\nx\n```\n\n[k]: /one\n\n尾",
            "[k]: /one\n\n[甲][k]\n\n[k]: /two\n",
            "段落\n\n<!-- a\n\nb -->\n\n|a|b|\n|-|-|\n|1|2|",
        ];
        for src in samples {
            let ends: Vec<_> = src
                .char_indices()
                .map(|(i, _)| i)
                .chain([src.len()])
                .collect();
            let expected: Vec<_> = ends.iter().map(|&end| full(&src[..end])).collect();
            let mut states = vec![Vec::new(); ends.len()];
            states[0].push(Stream::default());
            for i in 0..ends.len() - 1 {
                for prev in std::mem::take(&mut states[i]) {
                    for j in i + 1..ends.len() {
                        let mut next = prev.clone();
                        let text = &src[..ends[j]];
                        assert_eq!(
                            blocks(&next.update(text)),
                            expected[j],
                            "from {} to {text:?}",
                            ends[i]
                        );
                        if !states[j].iter().any(|s| {
                            s.boundary == next.boundary
                                && s.pending_closer == next.pending_closer
                                && s.closed == next.closed
                        }) {
                            states[j].push(next);
                        }
                    }
                }
            }
        }
    }
}
