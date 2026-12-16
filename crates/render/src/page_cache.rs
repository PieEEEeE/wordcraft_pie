//! Incremental dirty-band page raster cache and per-render glyph-outline caches.
//!
//! While typing on a page, most placed items keep the same `Arc<ParaLayout>` and coordinates.
//! [`PageCache`] keeps the last few rendered page buffers (bounded by entry count and bytes),
//! diffs the old and new page items, and when only a vertical slice changed rasterizes just
//! that tile-aligned strip and blits it into the cached buffer. Every `Arc`-backed item is
//! guarded with a [`Weak`] pointer so a freed address can never alias a new allocation.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use vello_cpu::kurbo::{Affine, BezPath};
use wordcraft_doc::Document;
use wordcraft_doc::StoryRef;
use wordcraft_doc::effects::ShapeEffects;
use wordcraft_doc::freeform::Freeform;
use wordcraft_doc::graphic::Graphic;
use wordcraft_doc::props::{Border, BorderStyle};
use wordcraft_fonts::{FaceRef, FontDb};
use wordcraft_layout::display::DisplayOptions;
use wordcraft_layout::{Page, ParaLayout, Placed};

use crate::media::lock;
use crate::{LcdOrder, RenderOptions, is_upright, widened};

/// Maximum cached pages held across renders.
const MAX_CACHED_PAGES: usize = 4;
/// Maximum total pixel bytes kept in the page raster cache (96 MB).
const MAX_CACHE_BYTES: usize = 96 * 1024 * 1024;
/// Maximum single-page pixel bytes eligible for caching (48 MB, ~12 Mpx).
const MAX_ENTRY_BYTES: usize = 48 * 1024 * 1024;
/// Maximum widened-outline entries kept globally for macOS stem darkening.
const MAX_WIDENED_CACHE: usize = 8_192;

/// Global bounded cache of stem-darkened glyph outlines keyed by
/// `(face_id, gid, hint_ppem_bits, widen_delta_bits)`.
fn widened_cache() -> &'static Mutex<HashMap<(u32, u32, u32, u64), Arc<BezPath>>> {
    static CACHE: OnceLock<Mutex<HashMap<(u32, u32, u32, u64), Arc<BezPath>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Per-render local glyph-outline cache shared across the 1 or 3 passes of a page render,
/// avoiding thousands of global `FontDb` mutex locks and repeated stem-darkening rebuilds.
#[derive(Default)]
pub(crate) struct GlyphOutlines {
    plain: HashMap<(u32, u32), Arc<BezPath>>,
    hinted: HashMap<(u32, u32, u32), Option<Arc<BezPath>>>,
    widened: HashMap<(u32, u32, u32, u64), Arc<BezPath>>,
}

impl GlyphOutlines {
    pub(crate) fn outline(&mut self, db: &FontDb, face: &FaceRef, gid: u32) -> Arc<BezPath> {
        let key = (face.id(), gid);
        if let Some(p) = self.plain.get(&key) {
            return Arc::clone(p);
        }
        let p = db.outline(face, gid);
        self.plain.insert(key, Arc::clone(&p));
        p
    }

    pub(crate) fn hinted_outline(&mut self, db: &FontDb, face: &FaceRef, gid: u32, ppem: f32) -> Option<Arc<BezPath>> {
        let key = (face.id(), gid, ppem.to_bits());
        if let Some(p) = self.hinted.get(&key) {
            return p.clone();
        }
        let p = db.hinted_outline(face, gid, ppem);
        self.hinted.insert(key, p.clone());
        p
    }

    pub(crate) fn widened_outline(&mut self, face_id: u32, gid: u32, hint_ppem_bits: u32, d: f64, base: &BezPath) -> Arc<BezPath> {
        let key = (face_id, gid, hint_ppem_bits, d.to_bits());
        if let Some(p) = self.widened.get(&key) {
            return Arc::clone(p);
        }
        let cached = {
            let cache = lock(widened_cache());
            cache.get(&key).cloned()
        };
        let p = match cached {
            Some(p) => p,
            None => {
                let built = Arc::new(widened(base, d));
                let mut cache = lock(widened_cache());
                if cache.len() >= MAX_WIDENED_CACHE {
                    cache.clear();
                }
                cache.insert(key, Arc::clone(&built));
                built
            }
        };
        self.widened.insert(key, Arc::clone(&p));
        p
    }

    pub(crate) fn outline_cached(&self, db: &FontDb, face: &FaceRef, gid: u32) -> Arc<BezPath> {
        if let Some(p) = self.plain.get(&(face.id(), gid)) {
            return Arc::clone(p);
        }
        db.outline(face, gid)
    }

    pub(crate) fn hinted_outline_cached(&self, db: &FontDb, face: &FaceRef, gid: u32, ppem: f32) -> Option<Arc<BezPath>> {
        if let Some(p) = self.hinted.get(&(face.id(), gid, ppem.to_bits())) {
            return p.clone();
        }
        db.hinted_outline(face, gid, ppem)
    }

    pub(crate) fn widened_outline_cached(&self, face_id: u32, gid: u32, hint_ppem_bits: u32, d: f64, base: &BezPath) -> Arc<BezPath> {
        let key = (face_id, gid, hint_ppem_bits, d.to_bits());
        if let Some(p) = self.widened.get(&key) {
            return Arc::clone(p);
        }
        if let Some(p) = lock(widened_cache()).get(&key).cloned() {
            return p;
        }
        Arc::new(widened(base, d))
    }
}

/// Streams `Debug` formatting directly into a [`Hasher`] without allocating.
struct HashFmt<'a>(&'a mut DefaultHasher);

impl std::fmt::Write for HashFmt<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.write(s.as_bytes());
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PageEnvKey {
    page_number: u32,
    page_w_bits: u32,
    page_h_bits: u32,
    body_bits: [u32; 4],
    markup_bits: u32,
    w: u16,
    h: u16,
    view_bits: [u64; 6],
    paper: [u8; 3],
    mark_color: [u8; 3],
    text_darkening_bits: u32,
    baseline_snap: bool,
    hinting: bool,
    lcd: Option<LcdOrder>,
    dark: bool,
    dark_paper: u8,
    read_paper: Option<[u8; 3]>,
    display_hash: u64,
    doc_env_hash: u64,
    font_gen: u64,
}

fn hash_display_options(d: &DisplayOptions) -> u64 {
    let mut h = DefaultHasher::new();
    (d.marks, d.always, d.dim_header, d.dim_body, d.markup, d.placeholders, d.hide_ink).hash(&mut h);
    d.revisions.hash(&mut h);
    d.hide_object.hash(&mut h);
    h.finish()
}

fn hash_doc_env(doc: &Document, opts: &RenderOptions) -> u64 {
    let mut h = DefaultHasher::new();
    doc.settings.page_color.map(|c| [c.0, c.1, c.2]).hash(&mut h);
    doc.settings.mirror_margins.hash(&mut h);
    for c in &doc.settings.theme_colors {
        [c.0, c.1, c.2].hash(&mut h);
    }
    doc.media.len().hash(&mut h);
    for (k, v) in &doc.media {
        (k.as_str(), Arc::as_ptr(v) as usize, v.len()).hash(&mut h);
    }
    doc.revisions.len().hash(&mut h);
    for rev in &doc.revisions {
        rev.author.hash(&mut h);
        rev.move_name.hash(&mut h);
    }
    doc.parts.len().hash(&mut h);
    for (id, part) in &doc.parts {
        id.hash(&mut h);
        part.body.auto_color.map(|c| [c.0, c.1, c.2]).hash(&mut h);
    }
    if opts.display.marks || opts.display.always.paragraphs {
        for (end, sec) in doc.sections() {
            (end, sec.start).hash(&mut h);
        }
    }
    h.finish()
}

fn env_key(doc: &Document, page: &Page, (w, h): (u16, u16), view: Affine, opts: &RenderOptions) -> PageEnvKey {
    let coeffs = view.as_coeffs();
    PageEnvKey {
        page_number: page.number,
        page_w_bits: page.w.to_bits(),
        page_h_bits: page.h.to_bits(),
        body_bits: [page.body.x.to_bits(), page.body.y.to_bits(), page.body.w.to_bits(), page.body.h.to_bits()],
        markup_bits: page.markup.to_bits(),
        w,
        h,
        view_bits: coeffs.map(f64::to_bits),
        paper: [opts.paper.0, opts.paper.1, opts.paper.2],
        mark_color: [opts.mark_color.0, opts.mark_color.1, opts.mark_color.2],
        text_darkening_bits: if opts.text_darkening.is_nan() { 0 } else { opts.text_darkening.to_bits() },
        baseline_snap: opts.baseline_snap,
        hinting: opts.hinting,
        lcd: opts.lcd,
        dark: opts.dark,
        dark_paper: opts.dark_paper,
        read_paper: opts.read_paper.map(|c| [c.0, c.1, c.2]),
        display_hash: hash_display_options(&opts.display),
        doc_env_hash: hash_doc_env(doc, opts),
        font_gen: FontDb::global().generation(),
    }
}

enum ItemGuard {
    None,
    Para(Weak<ParaLayout>),
    Graphic(Weak<Graphic>),
    Freeform(Weak<Freeform>),
}

impl ItemGuard {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::None, Self::None) => true,
            (Self::Para(a), Self::Para(b)) => a.upgrade().is_some_and(|pa| b.upgrade().is_some_and(|pb| Arc::ptr_eq(&pa, &pb))),
            (Self::Graphic(a), Self::Graphic(b)) => a.upgrade().is_some_and(|pa| b.upgrade().is_some_and(|pb| Arc::ptr_eq(&pa, &pb))),
            (Self::Freeform(a), Self::Freeform(b)) => a.upgrade().is_some_and(|pa| b.upgrade().is_some_and(|pb| Arc::ptr_eq(&pa, &pb))),
            _ => false,
        }
    }
}

struct ItemStamp {
    hash: u64,
    guard: ItemGuard,
    /// Conservative visual vertical span `(top, bottom)` in page points; `None` forces a full render
    /// whenever this item is added, removed or modified.
    vis_y: Option<(f32, f32)>,
}

pub(crate) struct PageStamps {
    header: Vec<ItemStamp>,
    footer: Vec<ItemStamp>,
    items: Vec<ItemStamp>,
}

fn rule_width(b: &Border) -> f32 {
    if b.style == BorderStyle::Thick { b.width.max(1.5) } else { b.width.max(0.25) }
}

fn para_visual_pad(pl: &ParaLayout) -> f32 {
    pl.styles
        .iter()
        .map(|s| {
            let sz = if s.rc.size.is_finite() { s.rc.size.max(0.0) } else { 12.0 };
            let sh = if s.shift.is_finite() { s.shift.abs() } else { 0.0 };
            let bd = s.rc.border.as_ref().map_or(0.0, |b| b.space + rule_width(b));
            sz * 2.0 + sh + bd
        })
        .fold(32.0f32, f32::max)
        .max(32.0)
}

fn finite_span(top: f32, bot: f32) -> Option<(f32, f32)> {
    (top.is_finite() && bot.is_finite()).then(|| (top.min(bot), top.max(bot)))
}

fn stamp_item(doc: &Document, it: &Placed, has_text_box_objects: bool) -> ItemStamp {
    let mut h = DefaultHasher::new();
    std::mem::discriminant(it).hash(&mut h);
    match it {
        Placed::Lines { story, path, para, l0, l1, x, y, turn } => {
            let p_doc = doc.para(*story, path);
            let para_rev = p_doc.map(|p| p.rev);
            (story, path, Arc::as_ptr(para) as usize, para_rev, l0, l1, x.to_bits(), y.to_bits(), turn).hash(&mut h);
            let safe = !turn.is_turned()
                && !(has_text_box_objects && matches!(story, StoryRef::Part(_)))
                && p_doc.is_none_or(|p| p.objects.is_empty())
                && !para.styles.iter().any(|s| s.rc.text_effects.is_some());
            let vis_y = if safe {
                let (top, bot) = it.vertical_span();
                let pad = para_visual_pad(para);
                finite_span(top - pad, bot + pad)
            } else {
                None
            };
            ItemStamp { hash: h.finish(), guard: ItemGuard::Para(Arc::downgrade(para)), vis_y }
        }
        Placed::Fill { rect, color } => {
            (rect.x.to_bits(), rect.y.to_bits(), rect.w.to_bits(), rect.h.to_bits(), color.0, color.1, color.2).hash(&mut h);
            ItemStamp { hash: h.finish(), guard: ItemGuard::None, vis_y: finite_span(rect.y - 4.0, rect.bottom() + 4.0) }
        }
        Placed::Rule { x0, y0, x1, y1, border } => {
            (x0.to_bits(), y0.to_bits(), x1.to_bits(), y1.to_bits()).hash(&mut h);
            let _ = write!(HashFmt(&mut h), "{border:?}");
            let pad = rule_width(border) * 3.0 + 4.0;
            ItemStamp { hash: h.finish(), guard: ItemGuard::None, vis_y: finite_span(y0.min(*y1) - pad, y0.max(*y1) + pad) }
        }
        Placed::Image { rect, media, crop, spin, fx, .. } => {
            (rect.x.to_bits(), rect.y.to_bits(), rect.w.to_bits(), rect.h.to_bits()).hash(&mut h);
            media.hash(&mut h);
            for c in crop {
                c.to_bits().hash(&mut h);
            }
            let _ = write!(HashFmt(&mut h), "{spin:?}|{fx:?}");
            let vis_y = spin.is_identity().then(|| finite_span(rect.y - 8.0, rect.bottom() + 8.0)).flatten();
            ItemStamp { hash: h.finish(), guard: ItemGuard::None, vis_y }
        }
        Placed::Shape { rect, kind, fill, stroke, stroke_width, effects, freeform, spin, extra, .. } => {
            (rect.x.to_bits(), rect.y.to_bits(), rect.w.to_bits(), rect.h.to_bits(), stroke_width.to_bits()).hash(&mut h);
            freeform.as_ref().map(|f| Arc::as_ptr(f) as usize).hash(&mut h);
            let _ = write!(HashFmt(&mut h), "{kind:?}|{fill:?}|{stroke:?}|{effects:?}|{spin:?}|{extra:?}");
            let guard = freeform.as_ref().map_or(ItemGuard::None, |f| ItemGuard::Freeform(Arc::downgrade(f)));
            let vis_y = if spin.is_identity() && *effects == ShapeEffects::default() {
                let pad = stroke_width.max(0.0) * 4.0 + 36.0;
                finite_span(rect.y - pad, rect.bottom() + pad)
            } else {
                None
            };
            ItemStamp { hash: h.finish(), guard, vis_y }
        }
        Placed::Graphic { rect, graphic, spin, .. } => {
            (Arc::as_ptr(graphic) as usize, rect.x.to_bits(), rect.y.to_bits(), rect.w.to_bits(), rect.h.to_bits()).hash(&mut h);
            let _ = write!(HashFmt(&mut h), "{spin:?}");
            let vis_y = spin.is_identity().then(|| finite_span(rect.y - 8.0, rect.bottom() + 8.0)).flatten();
            ItemStamp { hash: h.finish(), guard: ItemGuard::Graphic(Arc::downgrade(graphic)), vis_y }
        }
        Placed::Clip { rect, spin, items } => {
            (rect.x.to_bits(), rect.y.to_bits(), rect.w.to_bits(), rect.h.to_bits()).hash(&mut h);
            let _ = write!(HashFmt(&mut h), "{spin:?}|{items:?}");
            ItemStamp { hash: h.finish(), guard: ItemGuard::None, vis_y: None }
        }
        Placed::Cell { rect, table, row, cell, story, clip, .. } => {
            if *clip {
                (rect.x.to_bits(), rect.y.to_bits(), rect.w.to_bits(), rect.h.to_bits(), table, row, cell, story, clip).hash(&mut h);
            }
            ItemStamp { hash: h.finish(), guard: ItemGuard::None, vis_y: None }
        }
        Placed::Object { rect, spin, story, path, off, text_box, .. } => {
            (rect.x.to_bits(), rect.y.to_bits(), rect.w.to_bits(), rect.h.to_bits(), story, path, off, text_box).hash(&mut h);
            let _ = write!(HashFmt(&mut h), "{spin:?}");
            ItemStamp { hash: h.finish(), guard: ItemGuard::None, vis_y: None }
        }
    }
}

fn stamp_list(doc: &Document, items: &[Placed]) -> Vec<ItemStamp> {
    let has_text_box_objects = items.iter().any(|it| matches!(it, Placed::Object { text_box: Some(_), .. }));
    items.iter().map(|it| stamp_item(doc, it, has_text_box_objects)).collect()
}

fn stamp_page(doc: &Document, page: &Page) -> PageStamps {
    PageStamps { header: stamp_list(doc, &page.header), footer: stamp_list(doc, &page.footer), items: stamp_list(doc, &page.items) }
}

fn same_stamp(a: &ItemStamp, b: &ItemStamp) -> bool {
    a.hash == b.hash && a.guard.same(&b.guard)
}

#[derive(Clone, Copy, Debug)]
enum Diff {
    Identical,
    Band(f32, f32),
    Full,
}

impl Diff {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Full, _) | (_, Self::Full) => Self::Full,
            (Self::Identical, x) | (x, Self::Identical) => x,
            (Self::Band(a0, a1), Self::Band(b0, b1)) => Self::Band(a0.min(b0), a1.max(b1)),
        }
    }
}

fn diff_list(old: &[ItemStamp], new: &[ItemStamp]) -> Diff {
    let mut prefix = 0usize;
    while let (Some(a), Some(b)) = (old.get(prefix), new.get(prefix)) {
        if !same_stamp(a, b) {
            break;
        }
        prefix += 1;
    }
    if prefix == old.len() && prefix == new.len() {
        return Diff::Identical;
    }
    let old_rem = old.len() - prefix;
    let new_rem = new.len() - prefix;
    let max_suffix = old_rem.min(new_rem);
    let mut suffix = 0usize;
    while suffix < max_suffix {
        let (Some(a), Some(b)) = (old.get(old.len() - 1 - suffix), new.get(new.len() - 1 - suffix)) else {
            break;
        };
        if !same_stamp(a, b) {
            break;
        }
        suffix += 1;
    }
    let old_mid = old.get(prefix..old.len() - suffix).unwrap_or_default();
    let new_mid = new.get(prefix..new.len() - suffix).unwrap_or_default();
    let mut band: Option<(f32, f32)> = None;
    for s in old_mid.iter().chain(new_mid.iter()) {
        let Some((y0, y1)) = s.vis_y else { return Diff::Full };
        band = Some(match band {
            Some((a0, a1)) => (a0.min(y0), a1.max(y1)),
            None => (y0, y1),
        });
    }
    match band {
        Some((y0, y1)) => Diff::Band(y0, y1),
        None => Diff::Identical,
    }
}

fn diff_page(old: &PageStamps, new: &PageStamps) -> Diff {
    diff_list(&old.header, &new.header).merge(diff_list(&old.footer, &new.footer)).merge(diff_list(&old.items, &new.items))
}

struct CachedPage {
    key: PageEnvKey,
    stamps: PageStamps,
    pixels: Vec<u8>,
    generation: u64,
    last_used: u64,
}

#[derive(Default)]
struct PageCache {
    entries: Vec<CachedPage>,
    bytes: usize,
    clock: u64,
    next_gen: u64,
}

impl PageCache {
    fn touch(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    fn next_generation(&mut self) -> u64 {
        self.next_gen = self.next_gen.wrapping_add(1);
        self.next_gen
    }

    fn evict_for(&mut self, incoming: usize) {
        while self.entries.len() >= MAX_CACHED_PAGES || self.bytes.saturating_add(incoming) > MAX_CACHE_BYTES {
            let Some((idx, _)) = self.entries.iter().enumerate().min_by_key(|(_, e)| e.last_used) else {
                break;
            };
            let removed = self.entries.swap_remove(idx);
            self.bytes = self.bytes.saturating_sub(removed.pixels.len());
        }
    }

    fn store(&mut self, key: PageEnvKey, stamps: PageStamps, pixels: Vec<u8>) -> Option<u64> {
        let size = pixels.len();
        if size > MAX_ENTRY_BYTES {
            return None;
        }
        if let Some(pos) = self.entries.iter().position(|e| e.key == key) {
            let old = self.entries.swap_remove(pos);
            self.bytes = self.bytes.saturating_sub(old.pixels.len());
        }
        self.evict_for(size);
        let last_used = self.touch();
        let generation = self.next_generation();
        self.bytes = self.bytes.saturating_add(size);
        self.entries.push(CachedPage { key, stamps, pixels, generation, last_used });
        Some(generation)
    }
}

fn page_cache() -> &'static Mutex<PageCache> {
    static CACHE: OnceLock<Mutex<PageCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PageCache::default()))
}

pub(crate) enum RenderPlan {
    Uncached,
    Hit { pixels: Vec<u8>, generation: u64 },
    Strip { key: PageEnvKey, base_gen: u64, stamps: PageStamps, py0: u16, py1: u16 },
    Full { key: PageEnvKey, stamps: PageStamps },
}

pub(crate) enum PatchPlan {
    Uncached,
    Hit(u64),
    Strip { key: PageEnvKey, base_gen: u64, stamps: PageStamps, py0: u16, py1: u16 },
    Full { key: PageEnvKey, stamps: PageStamps },
}

fn eligible(doc: &Document, (w, h): (u16, u16), view: Affine, opts: &RenderOptions) -> bool {
    let bytes = usize::from(w).saturating_mul(usize::from(h)).saturating_mul(4);
    bytes > 0
        && bytes <= MAX_ENTRY_BYTES
        && is_upright(view)
        && opts.display.hide_object.is_none()
        && doc.settings.watermark.is_none()
        && (opts.read_paper.is_some() || doc.settings.page_picture.is_none())
}

fn band_rows(y0_pt: f32, y1_pt: f32, h: u16, view: Affine) -> Option<(u16, u16)> {
    let [_, _, _, d, _, ty] = view.as_coeffs();
    let raw0 = ((f64::from(y0_pt) * d + ty).floor() as i64).clamp(0, i64::from(h)) as u16;
    let raw1 = ((f64::from(y1_pt) * d + ty).ceil() as i64).clamp(0, i64::from(h)) as u16;
    let py0 = raw0 & !3;
    let py1 = raw1.saturating_add(3).min(h);
    let py1 = if py1 == h { h } else { py1 & !3 };
    if py1 <= py0 {
        return Some((0, 0));
    }
    let strip_h = py1 - py0;
    // If more than 75% of the page is dirty, a full render avoids strip blit overhead.
    if u32::from(strip_h) * 4 > u32::from(h) * 3 { None } else { Some((py0, py1)) }
}

/// Inspect the cache for this page render and return whether it can be served from cache,
/// incrementally updated via a vertical strip, or needs a full rasterization.
pub(crate) fn plan(doc: &Document, page: &Page, (w, h): (u16, u16), view: Affine, opts: &RenderOptions) -> RenderPlan {
    if !eligible(doc, (w, h), view, opts) {
        return RenderPlan::Uncached;
    }
    let key = env_key(doc, page, (w, h), view, opts);
    let stamps = stamp_page(doc, page);
    let mut cache = lock(page_cache());
    let Some(idx) = cache.entries.iter().position(|e| e.key == key) else {
        return RenderPlan::Full { key, stamps };
    };
    let diff = match cache.entries.get(idx) {
        Some(entry) => diff_page(&entry.stamps, &stamps),
        None => return RenderPlan::Full { key, stamps },
    };
    match diff {
        Diff::Identical => {
            let now = cache.touch();
            if let Some(entry) = cache.entries.get_mut(idx) {
                entry.last_used = now;
                return RenderPlan::Hit { pixels: entry.pixels.clone(), generation: entry.generation };
            }
            RenderPlan::Full { key, stamps }
        }
        Diff::Band(y0_pt, y1_pt) => match band_rows(y0_pt, y1_pt, h, view) {
            Some((0, 0)) => {
                let now = cache.touch();
                if let Some(entry) = cache.entries.get_mut(idx) {
                    entry.last_used = now;
                    return RenderPlan::Hit { pixels: entry.pixels.clone(), generation: entry.generation };
                }
                RenderPlan::Full { key, stamps }
            }
            Some((py0, py1)) => {
                let base_gen = cache.entries.get(idx).map_or(0, |e| e.generation);
                RenderPlan::Strip { key, base_gen, stamps, py0, py1 }
            }
            None => RenderPlan::Full { key, stamps },
        },
        Diff::Full => RenderPlan::Full { key, stamps },
    }
}

/// Like [`plan`], but avoids cloning full-page pixels on a hit and only permits a strip patch
/// when the cached base entry matches `expected_base_gen` (guaranteeing the caller's GPU texture
/// holds the exact same base pixels).
pub(crate) fn plan_patch(doc: &Document, page: &Page, (w, h): (u16, u16), view: Affine, opts: &RenderOptions, expected_base_gen: u64) -> PatchPlan {
    if !eligible(doc, (w, h), view, opts) {
        return PatchPlan::Uncached;
    }
    let key = env_key(doc, page, (w, h), view, opts);
    let stamps = stamp_page(doc, page);
    let mut cache = lock(page_cache());
    let Some(idx) = cache.entries.iter().position(|e| e.key == key && e.generation == expected_base_gen) else {
        return PatchPlan::Full { key, stamps };
    };
    let diff = match cache.entries.get(idx) {
        Some(entry) => diff_page(&entry.stamps, &stamps),
        None => return PatchPlan::Full { key, stamps },
    };
    match diff {
        Diff::Identical => {
            let now = cache.touch();
            if let Some(entry) = cache.entries.get_mut(idx) {
                entry.last_used = now;
                return PatchPlan::Hit(entry.generation);
            }
            PatchPlan::Full { key, stamps }
        }
        Diff::Band(y0_pt, y1_pt) => match band_rows(y0_pt, y1_pt, h, view) {
            Some((0, 0)) => {
                let now = cache.touch();
                if let Some(entry) = cache.entries.get_mut(idx) {
                    entry.last_used = now;
                    return PatchPlan::Hit(entry.generation);
                }
                PatchPlan::Full { key, stamps }
            }
            Some((py0, py1)) => PatchPlan::Strip { key, base_gen: expected_base_gen, stamps, py0, py1 },
            None => PatchPlan::Full { key, stamps },
        },
        Diff::Full => PatchPlan::Full { key, stamps },
    }
}

/// Blit a freshly rendered vertical strip `py0..py1` into the matching cached page buffer,
/// returning `(full_pixels, new_generation)` for callers that need the whole image.
pub(crate) fn apply_strip(
    key: &PageEnvKey,
    base_gen: u64,
    stamps: PageStamps,
    py0: u16,
    py1: u16,
    strip: &[u8],
) -> Result<(Vec<u8>, u64), PageStamps> {
    let mut cache = lock(page_cache());
    let Some(idx) = cache.entries.iter().position(|e| e.key == *key && e.generation == base_gen) else {
        return Err(stamps);
    };
    let row_bytes = usize::from(key.w).saturating_mul(4);
    let start = usize::from(py0).saturating_mul(row_bytes);
    let end = usize::from(py1).saturating_mul(row_bytes);
    let now = cache.touch();
    let next_gen = cache.next_generation();
    let Some(entry) = cache.entries.get_mut(idx) else {
        return Err(stamps);
    };
    let Some(dst) = entry.pixels.get_mut(start..end) else {
        return Err(stamps);
    };
    if dst.len() != strip.len() {
        return Err(stamps);
    }
    dst.copy_from_slice(strip);
    entry.stamps = stamps;
    entry.generation = next_gen;
    entry.last_used = now;
    Ok((entry.pixels.clone(), next_gen))
}

/// Blit a freshly rendered vertical strip `py0..py1` into the matching cached page buffer in place
/// without cloning the full-page pixel buffer. Returns the updated generation on success.
pub(crate) fn apply_strip_in_place(key: &PageEnvKey, base_gen: u64, stamps: PageStamps, py0: u16, py1: u16, strip: &[u8]) -> Result<u64, PageStamps> {
    let mut cache = lock(page_cache());
    let Some(idx) = cache.entries.iter().position(|e| e.key == *key && e.generation == base_gen) else {
        return Err(stamps);
    };
    let row_bytes = usize::from(key.w).saturating_mul(4);
    let start = usize::from(py0).saturating_mul(row_bytes);
    let end = usize::from(py1).saturating_mul(row_bytes);
    let now = cache.touch();
    let next_gen = cache.next_generation();
    let Some(entry) = cache.entries.get_mut(idx) else {
        return Err(stamps);
    };
    let Some(dst) = entry.pixels.get_mut(start..end) else {
        return Err(stamps);
    };
    if dst.len() != strip.len() {
        return Err(stamps);
    }
    dst.copy_from_slice(strip);
    entry.stamps = stamps;
    entry.generation = next_gen;
    entry.last_used = now;
    Ok(next_gen)
}

/// Store a freshly completed full-page raster in the cache, returning its generation if cached.
pub(crate) fn store_full(key: PageEnvKey, stamps: PageStamps, pixels: Vec<u8>) -> Option<u64> {
    lock(page_cache()).store(key, stamps, pixels)
}

#[cfg(test)]
pub(crate) fn clear() {
    let mut cache = lock(page_cache());
    cache.entries.clear();
    cache.bytes = 0;
}
