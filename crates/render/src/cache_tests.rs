//! Decoded-media cache: hits need the same allocation, and the byte budget bounds what is kept.

use std::sync::Arc;

use wordcraft_doc::Document;
use wordcraft_doc::props::Rgb;
use wordcraft_layout::display::{Draw, Stroke};

use super::{CACHE_BYTES, MediaCache, RenderOptions, render_items, wave_path};

#[test]
fn media_cache_only_hits_the_same_allocation() {
    let mut c: MediaCache<u32> = MediaCache::default();
    let a = Arc::new(vec![1u8, 2, 3]);
    let b = Arc::new(vec![1u8, 2, 3]);
    c.insert("pic", &a, 7, 3);
    assert_eq!(c.get("pic", &a), Some(7));
    assert_eq!(c.get("pic", &b), None, "equal bytes in another allocation are another picture");
    drop(a);
    assert_eq!(c.get("pic", &Arc::new(vec![1u8, 2, 3])), None, "a freed source's address isn't reused");
}

#[test]
fn media_cache_is_bounded_by_bytes_and_evicts_lru() {
    let mut c: MediaCache<u32> = MediaCache::default();
    let src = Arc::new(vec![0u8]);
    let third = CACHE_BYTES / 3;
    c.insert("a", &src, 1, third);
    c.insert("b", &src, 2, third);
    // Touch "a" so "b" becomes the least recently used entry.
    assert_eq!(c.get("a", &src), Some(1));
    c.insert("c", &src, 3, CACHE_BYTES / 2);
    assert_eq!(c.get("a", &src), Some(1), "recently used entry stays cached");
    assert_eq!(c.get("b", &src), None, "least recently used entry is evicted to make room");
    assert_eq!(c.get("c", &src), Some(3));
    assert!(c.bytes <= CACHE_BYTES);
    c.insert("huge", &src, 4, CACHE_BYTES + 1);
    assert_eq!(c.get("huge", &src), None, "a value over the whole budget is not kept");
}

#[test]
fn media_cache_prunes_dropped_sources_and_lets_sources_go() {
    let mut c: MediaCache<Option<u32>> = MediaCache::default();
    let src = Arc::new(vec![0u8; 1000]);
    c.insert("broken", &src, None, 0);
    c.insert("pic", &src, Some(1), 24);
    assert_eq!(c.bytes, 24, "an entry counts what it decoded to");
    assert_eq!(Arc::strong_count(&src), 1, "and doesn't keep its source alive");
    // A source over the whole budget is cached by what it decoded to (calloc'd, so cheap), so a
    // broken one isn't decoded again on every render either.
    let huge = Arc::new(vec![0u8; CACHE_BYTES + 1]);
    c.insert("huge", &huge, None, 0);
    assert_eq!(c.get("huge", &huge), Some(None));
    assert_eq!(CACHE_BYTES * 2, 256 * 1024 * 1024, "the image and vector caches share about 256 MB");

    let live = Arc::new(vec![1u8]);
    let dead = Arc::new(vec![2u8]);
    let half = CACHE_BYTES / 2 + 1;
    c.insert("live", &live, Some(2), half);
    c.insert("dead", &dead, Some(3), half / 2);
    drop(dead);
    // Inserting another half-budget entry prunes the dropped source without evicting "live".
    c.insert("live2", &live, Some(4), half / 2);
    assert_eq!(c.get("live", &live), Some(Some(2)), "live entry kept when dropped source is reclaimed");
    assert_eq!(c.get("live2", &live), Some(Some(4)));
}

/// A wave stroke starting around 1e20 never advanced (`x + step == x`), pushing curves until memory ran out.
#[test]
fn wave_stroke_at_a_huge_coordinate_ends() {
    assert!(wave_path(1e20, 0.0, 2e20, 0.0, 1.0).elements().len() < 3);
    assert!(wave_path(0.0, 0.0, 1e20, 0.0, 1.0).elements().len() < 20_100);
    assert!(wave_path(0.0, 0.0, 100.0, 0.0, 1.0).elements().len() > 10);
    assert!(wave_path(0.0, 0.0, 0.0, 100.0, 1.0).elements().len() > 10, "vertical wave strokes produce elements");
}

/// #1740: a triple stroke is three lines across its direction, horizontal or vertical.
#[test]
fn triple_strokes_draw_three_lines() {
    let line = |x0: f32, y0: f32, x1: f32, y1: f32, stroke: Stroke| Draw::Line {
        x0,
        y0,
        x1,
        y1,
        width: 1.0,
        color: Rgb::BLACK,
        stroke,
        alpha: 1.0,
        text_bg: None,
    };
    // Dark runs met walking across the line at its middle.
    let runs = |it: Draw, vertical: bool| {
        let r = render_items(&Document::new(), &[it], wordcraft_geom::Rect::new(0.0, 0.0, 20.0, 20.0), 8.0, &RenderOptions::default());
        let mut n = 0;
        let mut inside = false;
        for i in 0..r.width.min(r.height) {
            let px = if vertical { r.pixel(i, 80) } else { r.pixel(80, i) };
            let dark = px[3] > 128;
            n += usize::from(dark && !inside);
            inside = dark;
        }
        n
    };
    assert_eq!(runs(line(2.0, 10.0, 18.0, 10.0, Stroke::Triple), false), 3, "horizontal triple");
    assert_eq!(runs(line(10.0, 2.0, 10.0, 18.0, Stroke::Triple), true), 3, "vertical triple");
    assert_eq!(runs(line(2.0, 10.0, 18.0, 10.0, Stroke::Double), false), 2, "horizontal double");
}

static PAGE_CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn incremental_dirty_band_matches_fresh_full_render() {
    use super::{LcdOrder, page_cache, render_page};
    use wordcraft_doc::Pos;
    use wordcraft_layout::{LayoutCache, LayoutOptions, layout};

    let _guard = PAGE_CACHE_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let base_text = (0..18).map(|i| format!("Paragraph {i} with enough words to fill a full body line.")).collect::<Vec<_>>().join("\n");
    let cases = [
        RenderOptions::default(),
        RenderOptions { lcd: Some(LcdOrder::Rgb), baseline_snap: true, ..RenderOptions::default() },
        RenderOptions { dark: true, text_darkening: 1.0, baseline_snap: true, ..RenderOptions::default() },
    ];
    for opts in cases {
        page_cache::clear();
        let mut doc = Document::from_text(&base_text);
        let mut lcache = LayoutCache::new();
        let l1 = layout(&doc, &mut lcache, &LayoutOptions::default());
        let first = render_page(&doc, &l1.pages[0], 1.5, &opts);
        // Edit one paragraph in the middle of the page without moving paragraphs above or below.
        doc.insert_text(&Pos::body(8, 11), " typed", &Default::default()).unwrap();
        let l2 = layout(&doc, &mut lcache, &LayoutOptions::default());
        let incremental = render_page(&doc, &l2.pages[0], 1.5, &opts);
        assert_ne!(first.pixels, incremental.pixels, "edited paragraph pixels must update");
        page_cache::clear();
        let fresh = render_page(&doc, &l2.pages[0], 1.5, &opts);
        assert_eq!((incremental.width, incremental.height), (fresh.width, fresh.height));
        // Strip rendering shifts y into `0..strip_h`, so vello_cpu's f32 flattener can differ by at
        // most 1/255 on a widened curve right at a half-coverage edge; every pixel must match within 1.
        let max_diff = incremental.pixels.iter().zip(&fresh.pixels).map(|(&a, &b)| a.abs_diff(b)).max().unwrap_or(0);
        assert!(max_diff <= 1, "dirty-band render differed from fresh full render by {max_diff}/255");
    }
}

#[test]
fn render_patch_returns_only_dirty_strip_and_guards_generation() {
    use super::{LcdOrder, RenderPatch, page_cache, render_page, render_page_patch, render_page_with_gen};
    use wordcraft_doc::Pos;
    use wordcraft_layout::{LayoutCache, LayoutOptions, layout};

    let _guard = PAGE_CACHE_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let base_text = (0..18).map(|i| format!("Paragraph {i} with enough words to fill a full body line.")).collect::<Vec<_>>().join("\n");
    let opts = RenderOptions { lcd: Some(LcdOrder::Rgb), baseline_snap: true, ..RenderOptions::default() };
    page_cache::clear();
    let mut doc = Document::from_text(&base_text);
    let mut lcache = LayoutCache::new();
    let l1 = layout(&doc, &mut lcache, &LayoutOptions::default());
    let (_, gen1) = render_page_with_gen(&doc, &l1.pages[0], 1.5, &opts);
    let gen1 = gen1.expect("first full render should populate page cache");

    doc.insert_text(&Pos::body(8, 11), " patch", &Default::default()).unwrap();
    let l2 = layout(&doc, &mut lcache, &LayoutOptions::default());

    // Wrong generation must never hand back a strip.
    let mismatch = render_page_patch(&doc, &l2.pages[0], 1.5, &opts, gen1.wrapping_add(999));
    assert!(matches!(mismatch, RenderPatch::Full { .. }), "mismatched base generation must fall back to Full");

    // Re-prime base at l1, then patch to l2 with the matching generation.
    page_cache::clear();
    let (mut base, gen_base) = render_page_with_gen(&doc, &l1.pages[0], 1.5, &opts);
    let gen_base = gen_base.expect("primed render should cache");
    let patch = render_page_patch(&doc, &l2.pages[0], 1.5, &opts, gen_base);
    let RenderPatch::Strip { y, rendered, generation: gen2 } = patch else {
        panic!("single-paragraph edit with matching generation should return Strip");
    };
    assert!(rendered.height < base.height / 2, "strip height {} should be smaller than half page {}", rendered.height, base.height);
    assert_ne!(gen2, gen_base);
    let row_bytes = base.width as usize * 4;
    let start = y as usize * row_bytes;
    base.pixels[start..start + rendered.pixels.len()].copy_from_slice(&rendered.pixels);

    page_cache::clear();
    let fresh = render_page(&doc, &l2.pages[0], 1.5, &opts);
    let max_diff = base.pixels.iter().zip(&fresh.pixels).map(|(&a, &b)| a.abs_diff(b)).max().unwrap_or(0);
    assert!(max_diff <= 1, "patched strip blitted onto base differed from fresh full render by {max_diff}/255");
}
