//! Incremental cache for one live reply. A closed prefix is immutable until
//! the journal replaces or truncates the text (e.g. the 60 KB delta window).
use super::{Block, parse};
use std::sync::Arc;

pub type Blocks = Arc<Vec<Arc<Block>>>;

#[derive(Default)]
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
                let next = next.trim_start_matches([' ', '\t']);
                next.starts_with('\n') || next.starts_with("\r\n")
            })
        {
            self.closed.clone_from(self.rendered.as_ref());
            self.boundary = self.source.len();
        } else if !src.starts_with(&self.source[..self.boundary]) {
            self.closed.clear();
            self.boundary = 0;
        }
        let tail = &src[self.boundary..];
        let (cut, pending_closer) = closed_prefix(tail);
        self.pending_closer = pending_closer;
        if cut > 0 {
            let blocks = self.parse_segment(&tail[..cut]);
            self.closed.extend(blocks);
            self.boundary += cut;
        }
        let mut rendered = self.closed.clone();
        rendered.extend(self.parse_segment(&tail[cut..]));
        self.source.clear();
        self.source.push_str(src);
        self.rendered = Arc::new(rendered);
        self.rendered.clone()
    }

    fn parse_segment(&mut self, segment: &str) -> Vec<Arc<Block>> {
        if segment.trim().is_empty() {
            return Vec::new();
        }
        #[cfg(test)]
        self.parsed_segments.push(segment.to_owned());
        parse(segment).into_iter().map(Arc::new).collect()
    }
}

/// Only complete lines can seal a segment: another delta could still append
/// text to a fence-looking line. A closer must match the opener's marker and
/// length and may only be followed by whitespace.
fn closed_prefix(src: &str) -> (usize, bool) {
    let mut fence: Option<(u8, usize)> = None;
    let mut cut = 0;
    let mut end = 0;
    for line in src.split_inclusive('\n') {
        let complete = line.ends_with('\n');
        end += line.len();
        let line = line.trim_end_matches(['\n', '\r']);
        let trimmed = line.trim_start_matches(' ');
        if complete && fence.is_none() && trimmed.trim().is_empty() {
            cut = end;
            continue;
        }
        if line.len() - trimmed.len() > 3 {
            continue;
        }
        let Some(&marker @ (b'`' | b'~')) = trimmed.as_bytes().first() else {
            continue;
        };
        let n = trimmed.bytes().take_while(|c| *c == marker).count();
        if n < 3 {
            continue;
        }
        let rest = &trimmed[n..];
        match fence {
            Some((m, len)) if m == marker && n >= len && rest.trim().is_empty() => {
                if !complete {
                    return (cut, true);
                }
                fence = None;
                cut = end;
            }
            None if marker == b'~' || !rest.contains('`') => fence = Some((marker, n)),
            _ => {}
        }
    }
    (cut, false)
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
