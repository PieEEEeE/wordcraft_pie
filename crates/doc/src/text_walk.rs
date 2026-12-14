use std::collections::HashMap;
use std::sync::{Arc, Weak};

use super::block::{Block, Blocks};
use super::parts::PartKind;
use super::position::Path;
use super::{InlineObject, Numbering, Paragraph, numbering, para, section, styles};

/// Word and character counts for a piece of text or a document story.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextCounts {
    pub words: usize,
    pub chars: usize,
    pub chars_no_spaces: usize,
}

impl TextCounts {
    pub fn add(self, other: Self) -> Self {
        Self {
            words: self.words.saturating_add(other.words),
            chars: self.chars.saturating_add(other.chars),
            chars_no_spaces: self.chars_no_spaces.saturating_add(other.chars_no_spaces),
        }
    }
}

/// Streaming single-pass counter matching [`count_words`], [`count_chars`] and
/// [`count_chars_no_spaces`] without allocating intermediate plain-text buffers.
#[derive(Default)]
struct TextCounter {
    counts: TextCounts,
    in_word: bool,
}

impl TextCounter {
    fn push_str(&mut self, s: &str) {
        for c in s.chars() {
            if c != '\n' && c != '\r' {
                self.counts.chars = self.counts.chars.saturating_add(1);
            }
            if !c.is_whitespace() {
                self.counts.chars_no_spaces = self.counts.chars_no_spaces.saturating_add(1);
            }
            if is_cjk_word(c) {
                if self.in_word {
                    self.counts.words = self.counts.words.saturating_add(1);
                    self.in_word = false;
                }
                self.counts.words = self.counts.words.saturating_add(1);
            } else if c.is_whitespace() || c == para::OBJ {
                if self.in_word {
                    self.counts.words = self.counts.words.saturating_add(1);
                    self.in_word = false;
                }
            } else if !self.in_word && c.is_alphanumeric() && !matches!(c, '\u{FF9E}' | '\u{FF9F}') {
                self.in_word = true;
            }
        }
    }

    fn push_para(&mut self, p: &Paragraph) {
        for (idx, chunk) in p.text.split(para::OBJ).enumerate() {
            if idx > 0
                && let Some(o) = p.objects.get(idx - 1)
            {
                self.push_str(o.plain_text());
            }
            self.push_str(chunk);
        }
    }

    fn finish(mut self) -> TextCounts {
        if self.in_word {
            self.counts.words = self.counts.words.saturating_add(1);
        }
        self.counts
    }
}

/// Words in `s`, as Word counts them: tokens separated by whitespace that contain at least one
/// alphanumeric char, plus each Han ideograph and kana as a word of its own (Chinese and Japanese
/// are written without spaces, #4547; Korean is spaced, so Hangul counts by tokens).
pub fn count_words(s: &str) -> usize {
    let mut words = 0usize;
    let mut in_word = false;
    for c in s.chars() {
        if is_cjk_word(c) {
            if in_word {
                words = words.saturating_add(1);
                in_word = false;
            }
            words = words.saturating_add(1);
        } else if c.is_whitespace() || c == para::OBJ {
            if in_word {
                words = words.saturating_add(1);
                in_word = false;
            }
        } else if !in_word && c.is_alphanumeric() && !matches!(c, '\u{FF9E}' | '\u{FF9F}') {
            // The half-width voiced sound marks belong to the kana before them, not a word of their own.
            in_word = true;
        }
    }
    if in_word {
        words = words.saturating_add(1);
    }
    words
}

/// Words in a generated list label: whitespace-separated tokens holding a letter or digit, so a
/// CJK label such as 第十二章 stays one word (how Word counts those is unverified).
fn count_label_words(s: &str) -> usize {
    s.split(char::is_whitespace).filter(|w| w.chars().any(char::is_alphanumeric)).count()
}

/// A Han ideograph or kana letter (not CJK punctuation), which Word counts as one word.
fn is_cjk_word(c: char) -> bool {
    c >= '\u{3005}'
        && matches!(c,
            '\u{3005}'..='\u{3007}' // 々 〆 〇
            | '\u{3031}'..='\u{3035}' | '\u{303B}' // vertical kana repeat marks, 〻
            | '\u{3040}'..='\u{30FF}' // hiragana, katakana
            | '\u{31F0}'..='\u{31FF}' // katakana phonetic extensions
            | '\u{3400}'..='\u{4DBF}' // extension A
            | '\u{4E00}'..='\u{9FFF}' // unified ideographs
            | '\u{F900}'..='\u{FAFF}' // compatibility ideographs
            | '\u{FF66}'..='\u{FF9D}' // half-width katakana
            | '\u{1B000}'..='\u{1B16F}' // kana supplement and extended
            | '\u{20000}'..='\u{3FFFF}' // extensions B and later
        )
        && c.is_alphanumeric()
}

/// Characters in `s`, as the Word Count dialog counts them ("Characters (with spaces)"):
/// paragraph breaks aren't characters (#2797).
pub fn count_chars(s: &str) -> usize {
    s.chars().filter(|c| *c != '\n' && *c != '\r').count()
}

/// Characters in `s` ignoring every whitespace character, as the Word Count dialog counts them
/// ("Characters (no spaces)"; #2797).
pub fn count_chars_no_spaces(s: &str) -> usize {
    s.chars().filter(|c| !c.is_whitespace()).count()
}

/// Counts for a single paragraph's plain text without allocating.
pub(crate) fn para_text_counts(p: &Paragraph) -> TextCounts {
    let mut counter = TextCounter::default();
    counter.push_para(p);
    counter.finish()
}

/// Cached per-block text counts keyed by `Arc<Block>` identity, so typing in one paragraph
/// re-counts only the edited block instead of scanning every paragraph in the document.
#[derive(Default)]
pub struct BlockCountCache {
    styles: Weak<styles::StyleSheet>,
    entries: HashMap<usize, (Weak<Block>, CachedBlockCounts)>,
    misses_since_prune: usize,
}

#[derive(Clone, Copy)]
struct CachedBlockCounts {
    text: TextCounts,
    has_list_or_section: bool,
}

impl BlockCountCache {
    fn sync_styles(&mut self, styles: &Arc<styles::StyleSheet>) {
        if !self.styles.upgrade().is_some_and(|s| Arc::ptr_eq(&s, styles)) {
            self.styles = Arc::downgrade(styles);
            self.entries.clear();
            self.misses_since_prune = 0;
        }
    }

    fn get(&self, block: &Arc<Block>) -> Option<CachedBlockCounts> {
        let key = Arc::as_ptr(block) as usize;
        let (weak, counts) = self.entries.get(&key)?;
        weak.upgrade().is_some_and(|live| Arc::ptr_eq(&live, block)).then_some(*counts)
    }

    fn insert(&mut self, block: &Arc<Block>, counts: CachedBlockCounts) {
        self.misses_since_prune = self.misses_since_prune.saturating_add(1);
        if self.entries.len() > 16_384 {
            self.entries.clear();
            self.misses_since_prune = 0;
        } else if self.entries.len() > 2048 && self.misses_since_prune >= 512 {
            self.entries.retain(|_, (w, _)| w.strong_count() > 0);
            self.misses_since_prune = 0;
        }
        self.entries.insert(Arc::as_ptr(block) as usize, (Arc::downgrade(block), counts));
    }
}

/// How deep in nested tables [`Document::para_paths`] goes: cells below this are skipped.
pub const PARA_WALK_DEPTH: usize = 16;

/// The note and text box stories an object shows, for `Document::reachable`.
pub(crate) fn notes_and_boxes(o: &InlineObject) -> Vec<(u32, &'static [PartKind])> {
    match o {
        InlineObject::NoteRef { id, .. } => vec![(*id, &[PartKind::Footnote, PartKind::Endnote][..])],
        o => o.text_boxes().into_iter().map(|id| (id, &[PartKind::TextBox][..])).collect(),
    }
}

pub(crate) fn walk(bl: &Blocks, prefix: &mut Vec<u32>, out: &mut Vec<Path>, depth: usize) {
    if depth > PARA_WALK_DEPTH {
        return;
    }
    for (i, b) in bl.iter().enumerate() {
        crate::work::steps(1);
        prefix.push(i as u32);
        match &**b {
            Block::Para(_) => out.push(Path(prefix.clone())),
            Block::Table(t) => {
                for (r, row) in t.rows.iter().enumerate() {
                    for (c, cell) in row.cells.iter().enumerate() {
                        prefix.push(r as u32);
                        prefix.push(c as u32);
                        walk(&cell.blocks, prefix, out, depth + 1);
                        prefix.pop();
                        prefix.pop();
                    }
                }
            }
        }
        prefix.pop();
    }
}

/// [`walk`] for the paragraphs from path `a` to `b` inclusive, skipping the blocks outside.
pub(crate) fn walk_between(bl: &Blocks, prefix: &mut Vec<u32>, out: &mut Vec<Path>, depth: usize, (a, b): (&[u32], &[u32])) {
    use std::cmp::Ordering::{Greater, Less};
    if depth > PARA_WALK_DEPTH {
        return;
    }
    // Where the paths starting with `q` lie against `x`: all before, all after, or either.
    let side = |q: &[u32], x: &[u32]| {
        let m = q.len().min(x.len());
        q[..m].cmp(&x[..m])
    };
    for (i, blk) in bl.iter().enumerate() {
        prefix.push(i as u32);
        if side(prefix, b) == Greater {
            prefix.pop();
            break;
        }
        if side(prefix, a) != Less {
            match &**blk {
                Block::Para(_) => {
                    if prefix.as_slice() >= a && prefix.as_slice() <= b {
                        out.push(Path(prefix.clone()));
                    }
                }
                Block::Table(t) => {
                    for (r, row) in t.rows.iter().enumerate() {
                        for (c, cell) in row.cells.iter().enumerate() {
                            prefix.push(r as u32);
                            prefix.push(c as u32);
                            if side(prefix, a) != Less && side(prefix, b) != Greater {
                                walk_between(&cell.blocks, prefix, out, depth + 1, (a, b));
                            }
                            prefix.pop();
                            prefix.pop();
                        }
                    }
                }
            }
        }
        prefix.pop();
    }
}

/// Which text of a paragraph [`text_of`] collects.
#[derive(Clone, Copy)]
pub(crate) enum TextMode {
    /// Every run, tracked deletions included ([`Paragraph::plain_text`]).
    Plain,
    /// As shown on screen ([`Paragraph::shown_text`]).
    Shown,
    /// Without tracked deletions ([`Paragraph::final_text`]).
    Final,
}

pub(crate) fn text_of(bl: &[Arc<Block>], out: &mut String, depth: usize, mode: TextMode) {
    if depth > 16 {
        return;
    }
    for b in bl {
        match &**b {
            Block::Para(p) => {
                out.push_str(&match mode {
                    TextMode::Plain => p.plain_text(),
                    TextMode::Shown => p.shown_text(),
                    TextMode::Final => p.final_text(),
                });
                out.push('\n');
            }
            Block::Table(t) => {
                for row in &t.rows {
                    let mut cells = Vec::new();
                    for c in &row.cells {
                        let mut s = String::new();
                        text_of(&c.blocks, &mut s, depth + 1, mode);
                        cells.push(s.trim_end_matches('\n').replace('\n', " "));
                    }
                    out.push_str(&cells.join("\t"));
                    out.push('\n');
                }
            }
        }
    }
}

fn para_label_words(p: &Paragraph, numbering: &Numbering, styles: &styles::StyleSheet, counters: &mut numbering::Counters) -> usize {
    let mut words = 0usize;
    if let Some(n) = styles.para_numbering(&p.props)
        && let Some((label, def)) = counters.next_label(numbering, n.num, n.level)
        && !matches!(def.format, section::NumFormat::Bullet | section::NumFormat::None)
    {
        words = count_label_words(&label);
    }
    if p.section.is_some() {
        counters.section_break(numbering);
    }
    words
}

fn block_label_words(b: &Block, numbering: &Numbering, styles: &styles::StyleSheet, counters: &mut numbering::Counters, depth: usize) -> usize {
    if depth > 16 {
        return 0;
    }
    match b {
        Block::Para(p) => para_label_words(p, numbering, styles, counters),
        Block::Table(t) => {
            let mut total = 0usize;
            for row in &t.rows {
                for c in &row.cells {
                    for child in &c.blocks {
                        total = total.saturating_add(block_label_words(child, numbering, styles, counters, depth + 1));
                    }
                }
            }
            total
        }
    }
}

fn table_text_words_and_flags(bl: &[Arc<Block>], styles: &styles::StyleSheet, depth: usize) -> (usize, bool) {
    if depth > 16 {
        return (0, false);
    }
    let mut words = 0usize;
    let mut has_list_or_section = false;
    for b in bl {
        match &**b {
            Block::Para(p) => {
                words = words.saturating_add(para_text_counts(p).words);
                has_list_or_section |= p.section.is_some() || styles.para_numbering(&p.props).is_some();
            }
            Block::Table(t) => {
                for row in &t.rows {
                    for c in &row.cells {
                        let (w, f) = table_text_words_and_flags(&c.blocks, styles, depth + 1);
                        words = words.saturating_add(w);
                        has_list_or_section |= f;
                    }
                }
            }
        }
    }
    (words, has_list_or_section)
}

fn compute_block_counts(block: &Arc<Block>, styles: &styles::StyleSheet) -> CachedBlockCounts {
    match &**block {
        Block::Para(p) => {
            CachedBlockCounts { text: para_text_counts(p), has_list_or_section: p.section.is_some() || styles.para_numbering(&p.props).is_some() }
        }
        Block::Table(_) => {
            let (words, has_list_or_section) = table_text_words_and_flags(std::slice::from_ref(block), styles, 0);
            let mut s = String::new();
            text_of(std::slice::from_ref(block), &mut s, 0, TextMode::Plain);
            CachedBlockCounts { text: TextCounts { words, chars: count_chars(&s), chars_no_spaces: count_chars_no_spaces(&s) }, has_list_or_section }
        }
    }
}

pub(crate) fn story_text_counts_cached(
    bl: &Blocks,
    numbering: &Numbering,
    styles: &Arc<styles::StyleSheet>,
    counters: &mut numbering::Counters,
    cache: &mut BlockCountCache,
) -> TextCounts {
    cache.sync_styles(styles);
    let mut total = TextCounts::default();
    for b in bl {
        let cached = match cache.get(b) {
            Some(c) => c,
            None => {
                let c = compute_block_counts(b, styles);
                cache.insert(b, c);
                c
            }
        };
        total = total.add(cached.text);
        if cached.has_list_or_section {
            total.words = total.words.saturating_add(block_label_words(b, numbering, styles, counters, 0));
        }
    }
    total
}

pub(crate) fn story_word_count_of(
    bl: &Blocks,
    numbering: &Numbering,
    styles: &styles::StyleSheet,
    counters: &mut numbering::Counters,
    depth: usize,
) -> usize {
    if depth > 16 {
        return 0;
    }
    let mut total = 0usize;
    for b in bl {
        match &**b {
            Block::Para(p) => {
                total = total.saturating_add(para_label_words(p, numbering, styles, counters));
                total = total.saturating_add(para_text_counts(p).words);
            }
            Block::Table(t) => {
                for row in &t.rows {
                    for c in &row.cells {
                        total = total.saturating_add(story_word_count_of(&c.blocks, numbering, styles, counters, depth + 1));
                    }
                }
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::{Block, BlockCountCache, Paragraph, count_chars, count_chars_no_spaces};
    use crate::{Document, Pos, StoryRef, Table};

    #[test]
    fn cached_story_counts_match_plain_text_and_word_count_across_edits() {
        let mut doc = Document::from_text("Hello world\n日本語テスト ｶﾞ\n---");
        let mut table = Table::new(1, 2, 200.0);
        table.rows[0].cells[0].blocks = vec![Block::Para(Paragraph::with_text("cell one\ntwo", Default::default())).into()];
        table.rows[0].cells[1].blocks = vec![Block::Para(Paragraph::with_text("right", Default::default())).into()];
        doc.body.push(Block::Table(table).into());

        let mut cache = BlockCountCache::default();
        let check = |doc: &Document, cache: &mut BlockCountCache| {
            let text = doc.plain_text(StoryRef::Body);
            let got = doc.story_text_counts_cached(StoryRef::Body, cache);
            assert_eq!(got.words, doc.story_word_count(StoryRef::Body));
            assert_eq!(got.chars, count_chars(&text));
            assert_eq!(got.chars_no_spaces, count_chars_no_spaces(&text));
        };

        check(&doc, &mut cache);
        let _ = doc.insert_text(&Pos::body(0, 5), " fast", &Default::default());
        check(&doc, &mut cache);
        check(&doc, &mut cache);
    }
}
