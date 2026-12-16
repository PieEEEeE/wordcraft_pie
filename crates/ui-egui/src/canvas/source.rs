//! The document's pages as the page view's source: sizes from the layout, pictures rendered by the raster
//! renderer and versioned by what the pages show.

use std::cell::{Cell, RefCell};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use craft::behavior::kurbo::Size;
use craft::pages::ui::PageSource;
use craft::ui::primitives::textures::{
    LoadedPicture, MAX_TEXTURE, Revision, TextureState, TextureStoreOptions, ThumbRender, ThumbRequest, ThumbSource, ThumbnailOptions, Thumbnails,
    texture_side,
};
use wordcraft_doc::{Document, Pos};
use wordcraft_layout::DocLayout;
use wordcraft_render::RenderPatch;

use super::WordApp;
use super::pages::{PageKeys, lcd_for, page_render_options, page_shows, picture_pixels, raster_scale, view_key};

/// A page dimension (points) safe to lay out: finite, at least 1 pt, at most `cap`.
fn dim(v: f32, cap: f32) -> f64 {
    f64::from(if v.is_finite() { v.clamp(1.0, cap) } else { 72.0 })
}

/// The salt `PageView` stores its page pictures under for canvas `owner` (`out.canvas.response.id`).
pub(super) fn page_pictures_salt(owner: egui::Id) -> egui::Id {
    craft::ui::runtime::memory::sub(owner, "body").with("pictures")
}

/// Synchronized state between `PageView`'s texture store and `wordcraft_render`'s page cache for
/// the caret page, capturing the exact `side`, `ppp` and `view_scale` that `PageView` requested.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PageCacheSync {
    page: usize,
    side: u32,
    ppp_bits: u32,
    view_scale_bits: u32,
    revision: Revision,
    cache_gen: u64,
}

/// The pages of one pass's layout. It owns what it reads (the page view holds it while the body edits the app), so
/// the document is a copy taken for the pass: its blocks, styles and numbering are shared, not duplicated.
pub(super) struct WordPages {
    doc: Arc<Document>,
    layout: Arc<DocLayout>,
    keys: RefCell<PageKeys>,
    view: u64,
    options: wordcraft_render::RenderOptions,
    /// The page a drag took an object off, and the object: rendered without it.
    hidden: Option<(usize, Pos)>,
    /// Screen points per document point in the view these pages show in, when it is one whose pages are drawn at
    /// that scale (the page view); `None` where the view sizes its pages itself (Read Mode's columns). With the
    /// screen's density it gives the scale at which a picture is the screen's own ([`raster_scale`]).
    view_scale: Option<f32>,
    /// Where the page view put each page (page, its place in screen points) the last time the view was at rest;
    /// empty for a view that sizes its pages itself. A picture is made exactly as many pixels each way as its
    /// place is ([`picture_pixels`]).
    placed: Vec<(usize, egui::Rect)>,
    /// File › Options › General › Screen text smoothing, and what the system says of the screen's text.
    smoothing: wordcraft_engine::cmd::view::TextSmoothing,
    screen_text: crate::screen_text::ScreenText,
    /// The page that holds the caret. Its pictures (the whole page and the part in view) are rendered in the pass that
    /// asks for them, so a typed letter shows in the frame of its key, up to `SYNC_PIXELS`; every other page renders on a worker.
    caret_page: Option<usize>,
    /// Sync record updated when the caret's page renders synchronously in this pass, so the next
    /// keystroke can patch its GPU texture in place.
    rendered_sync: Cell<Option<PageCacheSync>>,
}

/// The page view asks for pictures whose longest side is a multiple of this many pixels
/// (`ThumbRequest::side`).
const SIDE_STEP: u32 = 16;

/// The most pixels a caret-page picture may have and still render synchronously in the pass.
/// Raised to 8 Mpx so HiDPI displays and zoomed views (e.g. 150% DPI + Page Width) still paint
/// typed text in the keystroke's own frame instead of deferring to a background worker.
const SYNC_PIXELS: f32 = 8.0e6;

impl WordPages {
    /// The source of `layout` for this pass. The page fingerprints move out of the app for the pass; give them back
    /// with [`WordPages::into_keys`]. `caret_page` (the caret's page in `layout`) is rendered in the pass when its
    /// picture has at most `SYNC_PIXELS` pixels, and on a worker otherwise.
    /// `view_scale` is the view's screen points per document point where its pages are drawn at exactly that scale,
    /// so that their pictures can be rasterised one pixel per device pixel.
    pub(super) fn new(
        app: &mut WordApp,
        layout: &Arc<DocLayout>,
        dim_body: bool,
        hidden: Option<(usize, Pos)>,
        view_scale: Option<f32>,
        caret_page: Option<usize>,
    ) -> Self {
        let view_scale = view_scale.filter(|scale| scale.is_finite() && *scale > 0.0);
        let placed = if view_scale.is_some() { app.canvas.settled_pages.clone() } else { Vec::new() };
        let view = {
            // A picture rasterised for another zoom is not this zoom's, even where the side asked for is the same.
            let mut h = DefaultHasher::new();
            (view_key(app, dim_body, hidden.as_ref().map(|(_, p)| p)), view_scale.map(f32::to_bits)).hash(&mut h);
            h.finish()
        };
        let (smoothing, screen_text) = (app.session.prefs.text_smoothing, crate::screen_text::current());
        let options = page_render_options(app, dim_body);
        let doc = if let Some((_, preview, _, _)) = &app.canvas.table_preview_layout {
            Arc::new(preview.clone())
        } else {
            let key = (app.session.document_id(), app.session.rev());
            match &app.canvas.doc_snapshot {
                Some((k, snap)) if *k == key => Arc::clone(snap),
                _ => {
                    let snap = Arc::new(app.session.doc.clone());
                    app.canvas.doc_snapshot = Some((key, Arc::clone(&snap)));
                    snap
                }
            }
        };
        let keys = RefCell::new(std::mem::take(&mut app.canvas.page_keys));
        WordPages {
            doc,
            layout: layout.clone(),
            keys,
            view,
            options,
            hidden,
            view_scale,
            placed,
            smoothing,
            screen_text,
            caret_page,
            rendered_sync: Cell::new(None),
        }
    }

    /// The pass's document snapshot, shared with the accessibility describer so the pass holds one copy.
    pub(super) fn doc(&self) -> Arc<Document> {
        Arc::clone(&self.doc)
    }

    /// The page fingerprints, to put back into the canvas state.
    pub(super) fn into_keys(self) -> PageKeys {
        self.keys.into_inner()
    }

    /// The page fingerprints and any synchronous caret-page cache generation recorded this pass.
    pub(super) fn into_keys_and_sync(self) -> (PageKeys, Option<PageCacheSync>) {
        (self.keys.into_inner(), self.rendered_sync.into_inner())
    }

    /// The composite revision `Thumbnails::resolve` computes for a whole-page request.
    fn store_revision(&self, index: usize, request: &ThumbRequest) -> Revision {
        let region: Option<[u32; 4]> = request.region.map(|r| [r.min.x.to_bits(), r.min.y.to_bits(), r.max.x.to_bits(), r.max.y.to_bits()]);
        Revision::of(&(self.revision(&index, request), request.side, region))
    }

    /// Updates the caret page's existing GPU texture in place with only the dirty horizontal strip
    /// when `synced` matches both the texture store and `wordcraft_render`'s page cache. Returns
    /// the updated [`PageCacheSync`] when a patch or full upload was applied.
    pub(super) fn try_patch_caret_page(&self, ctx: &egui::Context, owner: egui::Id, synced: Option<PageCacheSync>) -> Option<PageCacheSync> {
        let index = self.caret_page?;
        let view_scale = self.view_scale?;
        let sync = synced?;
        let ppp = ctx.pixels_per_point();
        if sync.page != index || sync.ppp_bits != ppp.to_bits() || sync.view_scale_bits != view_scale.to_bits() {
            return None;
        }
        let page = self.layout.pages.get(index)?;
        let max_side = texture_side(ctx);
        let mut request = ThumbRequest::exact(1.0, ppp);
        request.side = sync.side.min((max_side / SIDE_STEP * SIDE_STEP).max(SIDE_STEP));
        let new_rev = self.store_revision(index, &request);
        if new_rev == sync.revision {
            return None;
        }
        let options = ThumbnailOptions::new().max_side(max_side).store(TextureStoreOptions::pages());
        let thumbs = Thumbnails::<usize>::in_context(ctx, page_pictures_salt(owner), options);
        let TextureState::Ready(existing) = thumbs.cache().state(ctx, &index, sync.revision) else {
            return None;
        };
        let RasterPlan { whole, area, scale, pixels, options } = self.plan(index, &request)?;
        let (target_w, target_h) = if let Some((w, h)) = pixels {
            (w, h)
        } else if whole {
            (
                ((page.w * scale).ceil() as u32).clamp(1, wordcraft_render::MAX_SIDE),
                ((page.h.min(1e6) * scale).ceil() as u32).clamp(1, wordcraft_render::MAX_SIDE),
            )
        } else {
            (
                ((area.w * scale).ceil() as u32).clamp(1, wordcraft_render::MAX_SIDE),
                ((area.h * scale).ceil() as u32).clamp(1, wordcraft_render::MAX_SIDE),
            )
        };
        if existing.size.width != target_w || existing.size.height != target_h {
            return None;
        }
        let patch = if let Some((w, h)) = pixels {
            wordcraft_render::render_area_to_patch(&self.doc, page, area, (w, h), &options, sync.cache_gen)
        } else if whole {
            wordcraft_render::render_page_patch(&self.doc, page, scale, &options, sync.cache_gen)
        } else {
            wordcraft_render::render_area_patch(&self.doc, page, area, scale, &options, sync.cache_gen)
        };
        match patch {
            RenderPatch::Strip { y, rendered, generation } => {
                let img = egui::ColorImage::from_rgba_premultiplied([rendered.width as usize, rendered.height as usize], &rendered.pixels);
                thumbs.cache().put_region(ctx, &index, new_rev, [0, y], img)?;
                Some(PageCacheSync { revision: new_rev, cache_gen: generation, ..sync })
            }
            RenderPatch::Full { rendered, generation } if (rendered.width as f32) * (rendered.height as f32) <= SYNC_PIXELS => {
                let img = egui::ColorImage::from_rgba_premultiplied([rendered.width as usize, rendered.height as usize], &rendered.pixels);
                thumbs.cache().put(ctx, index, new_rev, img);
                generation.map(|cache_gen| PageCacheSync { revision: new_rev, cache_gen, ..sync })
            }
            RenderPatch::Hit { .. } | RenderPatch::Full { .. } => None,
        }
    }
}

/// What a request for a page's picture is rasterised as.
pub(super) struct RasterPlan {
    /// The whole page, or only `area` of it.
    pub(super) whole: bool,
    /// The part of the page to rasterise, in document points.
    pub(super) area: wordcraft_geom::Rect,
    /// Pixels per document point.
    pub(super) scale: f32,
    /// The picture's size in pixels where it is made to fill its place on screen exactly; `None` for one made at
    /// `scale`, a whole pixel up each way.
    pub(super) pixels: Option<(u32, u32)>,
    pub(super) options: wordcraft_render::RenderOptions,
}

impl WordPages {
    /// What of page `index` a picture for `request` shows and how large it is made: whether it is the whole page,
    /// the area in document points, the pixels per point, whether that is the screen's own scale, and the picture's
    /// size in pixels where it is made to fill its place exactly. `None` for a page the layout doesn't have.
    fn geometry(&self, index: usize, request: &ThumbRequest) -> Option<(bool, wordcraft_geom::Rect, f32, bool, Option<(u32, u32)>)> {
        let p = self.layout.pages.get(index)?;
        let (pw, ph) = (dim(p.w, 1e5) as f32, dim(p.h, 1e6) as f32);
        let whole = request.region.is_none();
        let (x0, y0, x1, y1) = match request.region {
            Some(r) => (r.min.x.clamp(0.0, 1.0), r.min.y.clamp(0.0, 1.0), r.max.x.clamp(0.0, 1.0), r.max.y.clamp(0.0, 1.0)),
            None => (0.0, 0.0, 1.0, 1.0),
        };
        let area = wordcraft_geom::Rect::new(x0 * pw, y0 * ph, ((x1 - x0) * pw).max(0.01), ((y1 - y0) * ph).max(0.01));
        let longest = area.w.max(area.h);
        let cap = wordcraft_render::MAX_SIDE as f32 / longest;
        // At the screen's own scale where the view's zoom accounts for the side asked for, so no glyph is resampled
        // on its way to the screen; else at the side asked for.
        let (scale, own) = raster_scale(request.side, SIDE_STEP, longest, self.view_scale.map(|s| s * request.pixels_per_point));
        let own = own && scale <= cap;
        let scale = if scale.is_finite() { scale.clamp(0.01, cap.max(0.01)) } else { 1.0 };
        // Exactly as many pixels each way as the picture's place on screen has, where that is known and is this
        // scale's: a pixel more and the page view scales the picture into its place.
        let place = self.placed.iter().find(|(page, _)| *page == index).map(|(_, rect)| *rect);
        let pixels = place
            .filter(|_| own)
            .and_then(|place| picture_pixels(place, request.region, request.pixels_per_point, (area.w * scale, area.h * scale)))
            // A place can round to a pixel more than the largest texture, and a larger picture is halved.
            .filter(|(w, h)| *w.max(h) <= MAX_TEXTURE);
        Some((whole, area, scale, own, pixels))
    }

    /// How page `index` is rasterised for `request`; `None` for a page the layout doesn't have.
    pub(super) fn plan(&self, index: usize, request: &ThumbRequest) -> Option<RasterPlan> {
        let (whole, area, scale, own, pixels) = self.geometry(index, request)?;
        let mut options = self.options.clone();
        options.display.hide_object = self.hidden.as_ref().filter(|(hidden, _)| *hidden == index).map(|(_, pos)| pos.clone());
        // Subpixel text only on a picture that is the screen's own: scaled, each colour's edge would miss its stripe.
        options.lcd = lcd_for(self.smoothing, self.screen_text.subpixel, self.screen_text.stripes, request.pixels_per_point).filter(|_| own);
        Some(RasterPlan { whole, area, scale, pixels, options })
    }
}

impl ThumbSource<usize> for WordPages {
    fn revision(&self, page: &usize, request: &ThumbRequest) -> Revision {
        let mut h = DefaultHasher::new();
        page_shows(&mut self.keys.borrow_mut(), &self.layout, *page, self.view).hash(&mut h);
        // A picture made for another place's pixel size is not this place's.
        self.geometry(*page, request).and_then(|(.., pixels)| pixels).hash(&mut h);
        Revision::new(h.finish())
    }

    fn render(&self, page: &usize, request: &ThumbRequest) -> ThumbRender {
        let index = *page;
        let Some(RasterPlan { whole, area, scale, pixels, options }) = self.plan(index, request) else { return ThumbRender::Blank };
        let (doc, layout) = (Arc::clone(&self.doc), Arc::clone(&self.layout));
        let (w, h) = pixels.map_or((area.w * scale, area.h * scale), |(w, h)| (w as f32, h as f32));
        if self.caret_page == Some(index) && w * h <= SYNC_PIXELS {
            let Some(page_data) = layout.pages.get(index) else { return ThumbRender::Blank };
            let (img, generation) = if let Some((w, h)) = pixels {
                wordcraft_render::render_area_to_with_gen(&doc, page_data, area, w, h, &options)
            } else if whole {
                wordcraft_render::render_page_with_gen(&doc, page_data, scale, &options)
            } else {
                wordcraft_render::render_area_with_gen(&doc, page_data, area, scale, &options)
            };
            if whole
                && let Some(cache_gen) = generation
                && let Some(view_scale) = self.view_scale
            {
                self.rendered_sync.set(Some(PageCacheSync {
                    page: index,
                    side: request.side,
                    ppp_bits: request.pixels_per_point.to_bits(),
                    view_scale_bits: view_scale.to_bits(),
                    revision: self.store_revision(index, request),
                    cache_gen,
                }));
            }
            // Both are premultiplied RGBA8, so the pixels go across as they are.
            let color_img = egui::ColorImage::from_rgba_premultiplied([img.width as usize, img.height as usize], &img.pixels);
            return ThumbRender::Ready(color_img);
        }
        let draw = move || -> Option<egui::ColorImage> {
            let page = layout.pages.get(index)?;
            let img = if let Some((w, h)) = pixels {
                wordcraft_render::render_area_to(&doc, page, area, w, h, &options)
            } else if whole {
                wordcraft_render::render_page(&doc, page, scale, &options)
            } else {
                wordcraft_render::render_area(&doc, page, area, scale, &options)
            };
            // Both are premultiplied RGBA8, so the pixels go across as they are.
            Some(egui::ColorImage::from_rgba_premultiplied([img.width as usize, img.height as usize], &img.pixels))
        };
        ThumbRender::Later(Box::new(move |_cancel| Ok(draw().map_or(LoadedPicture::Blank, LoadedPicture::Image))))
    }
}

impl PageSource for WordPages {
    fn page_count(&self) -> usize {
        self.layout.pages.len()
    }

    fn page_size(&self, page: usize) -> Size {
        match self.layout.pages.get(page) {
            Some(p) => Size::new(dim(p.w, 1e5), dim(p.h, 1e6)),
            None => Size::new(72.0, 72.0),
        }
    }
}
