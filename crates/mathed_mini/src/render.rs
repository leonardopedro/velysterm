//! The Bevy-free render pipeline: mathed document → Typst markup →
//! laid-out [`Frame`] → CPU-rasterized RGBA8 image.

use std::sync::atomic::{AtomicU64, Ordering};

use imaging::RgbaImage;
use imaging::peniko::kurbo::Affine;
use imaging::record::Scene;
use imaging_vello_cpu::VelloCpuRenderer;
use mathed_core::figures::FigureRect;
use mathed_core::glyphs::{GlyphIndex, build_glyph_index};
use mathed_core::markers::{resolve_segments, scan};
use mathed_core::transform::{OffsetMap, RenderOutput, TransformOptions, to_render_text};
use typst::layout::{Abs, Axes, Frame, Region, Size};

use crate::world::MiniWorld;

/// F5: total number of Typst compile passes issued since startup,
/// bumped at the two compile choke points ([`layout_world`] and
/// [`render_paged`]). Every render this crate issues funnels through
/// one of them, so this is an honest global count — the HUD reports
/// per-frame deltas (how many compiles a given interaction really
/// cost) and per-tick rates from it. Relaxed ordering is enough: it
/// only feeds diagnostics/counters.
static COMPILE_PASSES: AtomicU64 = AtomicU64::new(0);

/// The current global compile-pass count (see [`COMPILE_PASSES`]).
///
/// Only the `gui` frontend has a HUD to report it, and the headless
/// build (which emthin uses as a document engine) has no use for it.
#[cfg(feature = "gui")]
pub(crate) fn compile_passes() -> u64 {
    COMPILE_PASSES.load(Ordering::Relaxed)
}

/// Default page width in points for the minimal editor.
pub const DEFAULT_WIDTH_PT: f64 = 600.0;

/// A generous upper bound for the auto-grown page height (points).
const MAX_HEIGHT_PT: f64 = 100_000.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    /// The document failed to evaluate (Typst eval error).
    Eval,
    /// Layout failed.
    Layout,
    /// The rasterizer reported an error.
    Raster,
    /// The laid-out page exceeds the rasterizer's 16-bit size limit.
    TooLarge,
}

/// Convert a mathed document into renderable Typst markup via the
/// editor's marker/transform pipeline.
pub fn doc_to_markup(doc_text: &str) -> String {
    doc_to_render(doc_text).text
}

/// Run the marker/transform pipeline, keeping the full
/// [`RenderOutput`] so the caller retains the doc↔render
/// [`OffsetMap`](mathed_core::transform::OffsetMap) needed to map
/// glyph positions back to document byte offsets.
pub fn doc_to_render(doc_text: &str) -> RenderOutput {
    doc_to_render_with(doc_text, &TransformOptions::default())
}

/// Like [`doc_to_render`] but with explicit [`TransformOptions`] —
/// e.g. a caret position so the translator panel (P3 #10) it falls
/// inside expands.
pub fn doc_to_render_with(doc_text: &str, opts: &TransformOptions) -> RenderOutput {
    let scan = scan(doc_text);
    let segments = resolve_segments(&scan);
    to_render_text(doc_text, &scan, &segments, opts)
}

/// The doc byte range of the special-rendered part (translator panel,
/// `\prob`/`\model` annotation, `\cite` label, ...) that `pos` sits
/// in, if any — from the opening marker (or the statement itself, for
/// statements with no marker-delimited body, e.g. a bib-key `\cite`)
/// through the end of the defining statement. A frontend uses this
/// both to relayout only when the caret crosses a boundary (entering/
/// exiting changes what's rendered) and to pass as
/// [`TransformOptions::reveal`](mathed_core::transform::TransformOptions)
/// so the caret being anywhere over a special-rendered part shows its
/// original source instead. The boundary is inclusive, matching the
/// transform's expansion rule. Kind-agnostic (generalizes the old
/// translator-only `active_translator_span`).
pub fn active_reveal_span(doc_text: &str, pos: usize) -> Option<std::ops::Range<usize>> {
    let scan = scan(doc_text);
    let segments = resolve_segments(&scan);
    reveal_span_in(&scan, &segments, pos)
}

/// [`active_reveal_span`] over an already-computed scan pipeline —
/// the editor's hot path reuses its memoized front-end instead of
/// re-scanning the whole document per frame (the scan/segments are
/// pure functions of the text, and the cached parse is fresh exactly
/// when the doc's revision is unchanged).
pub fn reveal_span_in(
    scan: &mathed_core::markers::MarkerScan,
    segments: &[mathed_core::markers::Segment],
    pos: usize,
) -> Option<std::ops::Range<usize>> {
    scan.stmts.iter().enumerate().find_map(|(idx, stmt)| {
        let start = segments
            .iter()
            .find(|seg| seg.stmt == idx)
            .and_then(|seg| scan.markers.iter().find(|m| m.id == seg.start_id))
            .map_or(stmt.range.start, |m| m.range.start);
        let full = start..stmt.range.end;
        (full.start <= pos && pos <= full.end).then_some(full)
    })
}

/// A laid-out document: the rasterized page plus the glyph index that
/// maps document byte offsets to caret geometry. Cached by the
/// frontend and only rebuilt on edit/resize — cursor motion reuses it
/// (foot-style: separate the expensive content render from the cheap
/// caret overlay).
pub struct DocLayout {
    /// The rasterized page (1px == 1pt).
    pub image: RgbaImage,
    /// Glyph geometry for caret/selection queries.
    pub glyphs: GlyphIndex,
    /// App-figure placeholders (`\app`) found in this layout, with
    /// their rects in raster pixels. Empty for documents with no
    /// figures.
    pub figures: Vec<FigureRect>,
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
}

/// One page of a paged document layout — the PDF-viewer unit a
/// frontend shows one of at a time.
///
/// Paging is Typst's own page model (default A4 + margins) rather than
/// pixel slicing, so a figure that doesn't fit a page moves to the next
/// one exactly like a PDF figure would.
pub struct PageLayout {
    /// The rasterized page (1px == 1pt).
    pub image: RgbaImage,
    /// Glyph geometry for caret/selection queries on this page.
    pub glyphs: GlyphIndex,
    /// App-figure placeholders on this page, rects in raster pixels.
    pub figures: Vec<FigureRect>,
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
}

impl PageLayout {
    /// Drop the raster while keeping page size, glyphs and figures. Used by a
    /// frontend that retains a compiled document but bounds how many pages
    /// have pixels resident.
    pub fn release_raster(&mut self) {
        self.image = RgbaImage {
            width: 1,
            height: 1,
            data: vec![0; 4],
        };
    }
}

/// A compiled paged document retained for lazy materialization.
///
/// Compilation and glyph/figure extraction happen once. A frontend can then
/// rasterize only the page it displays; page metadata and source mapping for
/// every page stay available without offscreen pixels.
pub struct RetainedPaged {
    world: MiniWorld,
    document: typst_layout::PagedDocument,
    map: OffsetMap,
    theme_len: usize,
}

impl RetainedPaged {
    /// Compile the document once and retain its Typst frames.
    pub fn compile(
        doc_text: &str,
        opts: &TransformOptions,
        text_size_pt: f32,
    ) -> Result<Self, RenderError> {
        if !text_size_pt.is_finite() || text_size_pt <= 0.0 {
            return Err(RenderError::Layout);
        }
        COMPILE_PASSES.fetch_add(1, Ordering::Relaxed);
        let render = doc_to_render_with(doc_text, opts);
        let prelude = theme_prelude(text_size_pt);
        let world = MiniWorld::new(format!("{prelude}{}", render.text));
        let warned = typst::compile::<typst_layout::PagedDocument>(&world);
        let document = warned.output.map_err(|_| RenderError::Eval)?;
        Ok(Self {
            world,
            document,
            map: render.map,
            theme_len: prelude.len(),
        })
    }

    pub fn page_count(&self) -> usize {
        self.document.pages().len()
    }

    /// Every page's size, glyphs and figures, with no page rasterized.
    pub fn skeleton(&self) -> Vec<PageLayout> {
        self.document
            .pages()
            .iter()
            .map(|page| {
                let glyphs = build_glyph_index(
                    &page.frame,
                    self.world.main_source(),
                    &self.map,
                    self.theme_len,
                );
                let figures = mathed_core::figures::figures_in_frame(&page.frame);
                let size = page.frame.size();
                PageLayout {
                    image: RgbaImage {
                        width: 1,
                        height: 1,
                        data: vec![0; 4],
                    },
                    glyphs,
                    figures,
                    width: size.x.to_pt().ceil().max(1.0) as u32,
                    height: size.y.to_pt().ceil().max(1.0) as u32,
                }
            })
            .collect()
    }

    /// Materialize one page from the retained frames.
    pub fn page(&self, page: usize, scale: f32) -> Result<PageLayout, RenderError> {
        let frame = &self
            .document
            .pages()
            .get(page)
            .ok_or(RenderError::Layout)?
            .frame;
        let glyphs = build_glyph_index(frame, self.world.main_source(), &self.map, self.theme_len);
        let figures = mathed_core::figures::figures_in_frame(frame);
        let image = rasterize_at(frame, scale)?;
        let (width, height) = (image.width, image.height);
        Ok(PageLayout {
            image,
            glyphs,
            figures,
            width,
            height,
        })
    }
}

/// Lay out the world's current document into a Typst [`Frame`] at
/// `width_pt`.
fn layout_world(world: &MiniWorld, width_pt: f64) -> Result<Frame, RenderError> {
    COMPILE_PASSES.fetch_add(1, Ordering::Relaxed);
    let content = world.eval_main().ok_or(RenderError::Eval)?;
    let region = Region::new(
        Size::new(Abs::pt(width_pt), Abs::pt(MAX_HEIGHT_PT)),
        Axes::splat(false),
    );
    world.layout(&content, region).ok_or(RenderError::Layout)
}

/// Rasterize a laid-out [`Frame`] to an RGBA8 image on the CPU, at the
/// workspace's uniform scale (1 px per point).
fn rasterize(frame: &Frame) -> Result<RgbaImage, RenderError> {
    rasterize_at(frame, 1.0)
}

/// Rasterize a laid-out [`Frame`] at `scale` pixels per point.
///
/// At `1.0` this is the direct path: the frame's own point coordinates are the
/// target's pixel coordinates. Above `1.0` the frame is recorded into an
/// [`imaging::record::Scene`] and the scale is baked into that command stream before
/// rasterizing, so glyphs are **drawn** at the higher resolution rather than
/// the finished raster being resampled afterwards. That distinction is the
/// whole point on a dense display: a resampled 1× raster is a blur no amount
/// of interpolation removes, while a 2× draw is a genuinely larger outline.
///
/// Geometry is deliberately unaffected: [`GlyphIndex`],
/// [`FigureRect`] and
/// [`PageLayout::width`]/[`height`](PageLayout) stay in points — the space
/// every caller already works in. Only the returned raster is bigger, so a
/// frontend that needs to map a caret or a figure rect *into* the image (to
/// draw an overlay, or to hit-test a tap) multiplies by the scale it asked
/// for. `mathed_android`'s engine does exactly that.
///
/// A non-finite or non-positive `scale` is treated as `1.0`: a bad device
/// density should not take the layout down with it.
pub fn rasterize_at(frame: &Frame, scale: f32) -> Result<RgbaImage, RenderError> {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let size = frame.size();
    let w = (size.x.to_pt() * f64::from(scale)).ceil().max(1.0);
    let h = (size.y.to_pt() * f64::from(scale)).ceil().max(1.0);
    if w > f64::from(u16::MAX) || h > f64::from(u16::MAX) {
        return Err(RenderError::TooLarge);
    }
    let (w, h) = (w as u16, h as u16);

    // CPU (software) rasterizer — no GPU, runs on constrained
    // hardware.
    let mut renderer = VelloCpuRenderer::new(w, h);
    if scale == 1.0 {
        typst_imaging::render_frame(frame, &mut renderer);
        return renderer.finish().map_err(|_| RenderError::Raster);
    }
    let mut recorded = Scene::new();
    typst_imaging::render_frame(frame, &mut recorded);
    let mut scaled = Scene::new();
    scaled.append_transformed(&recorded, Affine::scale(f64::from(scale)));
    renderer
        .render_scene(&scaled, w, h)
        .map_err(|_| RenderError::Raster)
}

/// Lay out and rasterize the world's current document to an RGBA8
/// image.
pub fn render_world(world: &MiniWorld, width_pt: f64) -> Result<RgbaImage, RenderError> {
    let frame = layout_world(world, width_pt)?;
    rasterize(&frame)
}

/// Rasterize an already-laid-out [`Frame`] — the shared rasterizer,
/// exposed so the paged export can rasterize each paginated page
/// frame individually (1 px/pt, the workspace's uniform scale).
///
/// [`rasterize_at`] is the same rasterizer at an explicit device scale.
pub fn rasterize_frame(frame: &Frame) -> Result<RgbaImage, RenderError> {
    rasterize(frame)
}

/// Compile the world's source through **Typst's own pagination**
/// (`typst::compile::<PagedDocument>`, the same paged layout the
/// Typst binary runs: default `page` flow, introspection
/// stabilization, comemo-memoized re-layout passes) and rasterize
/// each finished page frame. This is the typst-native multi-page
/// path behind `export::doc_pages_image` / `--pages-image`: page
/// breaks come from Typst's page model, never from slicing pixels.
pub fn render_paged(world: &MiniWorld) -> Result<Vec<RgbaImage>, RenderError> {
    COMPILE_PASSES.fetch_add(1, Ordering::Relaxed);
    let warned = typst::compile::<typst_layout::PagedDocument>(world);
    let doc = warned.output.map_err(|_| RenderError::Eval)?;
    doc.pages()
        .iter()
        .map(|page| rasterize(&page.frame))
        .collect()
}

/// Like [`render_paged`], but keeps each page's glyph index and app-
/// figure rects alongside its raster.
///
/// This is the entry point a document-viewer frontend (emthin's docui)
/// lays out with: it needs the *same* per-page data the continuous
/// [`layout_doc_with`] produces — caret geometry and the rects its
/// `\app` figures landed at — but with real page breaks between
/// pages. Glyph indexing is per-page and needs no rebasing: the frame
/// walk already filters glyphs by the main source's id, and
/// [`OffsetMap`](mathed_core::transform::OffsetMap) is absolute over
/// the whole document, so a page's caret geometry maps back to
/// document bytes exactly as it does on the continuous path.
pub fn layout_doc_paged(
    doc_text: &str,
    opts: &TransformOptions,
) -> Result<Vec<PageLayout>, RenderError> {
    layout_doc_paged_scaled(doc_text, opts, 1.0)
}

/// Like [`layout_doc_paged`], but rasterize every page at `scale` pixels per
/// point — the device-density knob a frontend on a dense display needs.
///
/// The layout itself does not change with the scale (Typst lays the page out
/// in points; paging, glyph positions and figure rects are identical), so this
/// is free of surprises for anything that consumed [`layout_doc_paged`]
/// geometry: only [`PageLayout::image`] is bigger. Multiply the scale in when
/// mapping point-space geometry into that image.
///
/// Cost scales with area, and every page is rasterized, so a frontend that
/// follows a device density should pass what it actually displays: 2× on a
/// 600×840 pt page is 4× the pixels of 1×.
pub fn layout_doc_paged_scaled(
    doc_text: &str,
    opts: &TransformOptions,
    scale: f32,
) -> Result<Vec<PageLayout>, RenderError> {
    layout_doc_paged_inner(doc_text, opts, scale, DEFAULT_TEXT_SIZE_PT)
}

/// Like [`layout_doc_paged`], but lay the document out at
/// `text_size_pt` instead of [`DEFAULT_TEXT_SIZE_PT`].
///
/// This is a reading-size control, not a raster zoom. Typst reflows the
/// text at the requested size, so bigger text uses more lines and can
/// push later content onto new pages; the page itself keeps its size.
/// A frontend that wants a magnified *view* of unchanged pagination
/// should use [`layout_doc_paged_scaled`] instead.
///
/// Non-finite or non-positive sizes return [`RenderError::Layout`]
/// rather than silently laying out at a size the caller did not ask
/// for.
pub fn layout_doc_paged_with_text_size(
    doc_text: &str,
    opts: &TransformOptions,
    text_size_pt: f32,
) -> Result<Vec<PageLayout>, RenderError> {
    if !text_size_pt.is_finite() || text_size_pt <= 0.0 {
        return Err(RenderError::Layout);
    }
    layout_doc_paged_inner(doc_text, opts, 1.0, text_size_pt)
}

/// The paged pipeline, with the raster scale and text size threaded
/// through.
fn layout_doc_paged_inner(
    doc_text: &str,
    opts: &TransformOptions,
    scale: f32,
    text_size_pt: f32,
) -> Result<Vec<PageLayout>, RenderError> {
    COMPILE_PASSES.fetch_add(1, Ordering::Relaxed);
    let render = doc_to_render_with(doc_text, opts);
    let prelude = theme_prelude(text_size_pt);
    let markup = format!("{prelude}{}", render.text);
    let world = MiniWorld::new(markup);
    let warned = typst::compile::<typst_layout::PagedDocument>(&world);
    let doc = warned.output.map_err(|_| RenderError::Eval)?;
    doc.pages()
        .iter()
        .map(|page| {
            let glyphs =
                build_glyph_index(&page.frame, world.main_source(), &render.map, prelude.len());
            let figures = mathed_core::figures::figures_in_frame(&page.frame);
            let image = rasterize_at(&page.frame, scale)?;
            let (width, height) = (image.width, image.height);
            Ok(PageLayout {
                image,
                glyphs,
                figures,
                width,
                height,
            })
        })
        .collect()
}

/// Rasterize a one-line snippet and hand back raw RGBA8.
///
/// For callers that need pixels and should not have to take on the `imaging`
/// dependency just to read the buffer — emthin's dormant-figure label, which
/// uploads the result straight to a texture. Returns `None` if the snippet does
/// not compile, which is the caller's cue to draw nothing rather than to guess.
pub fn rasterize_snippet_raw(doc_text: &str, width_pt: f64) -> Option<(u32, u32, Vec<u8>)> {
    let layout = layout_doc(doc_text, width_pt).ok()?;
    Some((
        layout.image.width,
        layout.image.height,
        layout.image.data.clone(),
    ))
}

/// Lay out a mathed document into a cached [`DocLayout`]: the
/// rasterized page plus the glyph index for caret positioning. This
/// is the entry point a frontend rebuilds on edit/resize and then
/// reuses for cursor motion.
pub fn layout_doc(doc_text: &str, width_pt: f64) -> Result<DocLayout, RenderError> {
    layout_doc_with(doc_text, width_pt, &TransformOptions::default())
}

/// Like [`layout_doc`] but with explicit [`TransformOptions`] (e.g. a
/// caret so the translator panel it sits in expands to show the
/// code).
pub fn layout_doc_with(
    doc_text: &str,
    width_pt: f64,
    opts: &TransformOptions,
) -> Result<DocLayout, RenderError> {
    layout_doc_inner(doc_text, width_pt, opts)
}

/// Prepended to every laid-out document so glyphs rasterize white by
/// default (the editor's page is composited on a black background —
/// see `blit_over_bg` in `app.rs`) at a comfortably readable size.
/// Explicit colors elsewhere in the markup (e.g. the green/red
/// kernel-result annotations) still win.
///
/// `bottom-edge: "descender"` matters more than it looks: Typst's
/// default (`"baseline"`) measures every line's box with *zero*
/// reserved descender space (see `typst-library`'s
/// `text::BottomEdgeMetric::Baseline`) — glyphs still draw their
/// descenders, but nothing accounts for the room they take up. For
/// every line but the last, that overflow harmlessly bleeds into the
/// frame space still occupied by the next line's leading. The last
/// line has no frame below it to bleed into, and this crate sizes its
/// raster canvas exactly to the frame's own reported height with no
/// margin (`rasterize`, below) — so only the last line visibly clips
/// descenders (reported: the leg of a `g` or an underscore on the
/// final line not appearing). Reserving real descender space in every
/// line's box fixes it at the source instead of padding the canvas.
///
/// `ligatures: false` matters for the same "one entry per glyph, not
/// per source byte" reason `glyphs::build_glyph_index` always has:
/// Typst's default text style merges standard ligature sequences
/// (`ff`, `fi`, `fl`, `ffi`, `ffl`, ...) into a *single* shaped glyph
/// spanning all their source bytes, which becomes a single
/// `GlyphEntry` credited to the first byte of the run — there is no
/// entry at all for the second `f` in `ff` (or the `i` in `ffi`).
/// `caret_for_byte`/hit-testing then fall back to that one entry for
/// *any* byte in the run, so the caret at any position within a
/// ligature renders with the whole ligature's width (reported: the
/// caret doubling in width and covering both `f`s of "ff"). Disabling
/// ligatures makes Typst shape each letter as its own glyph — one
/// `GlyphEntry` per source byte again, same as ordinary (non-kerned)
/// text — trading the ligature's typographic polish for a caret that
/// always matches one character's width.
///
/// `kerning: false`: the terminal-style block caret
/// (`glyphs::CaretGeom::width`, `app::draw_caret`) is sized to a
/// single glyph's own `advance` on the assumption that a letter's
/// rendered ink stays inside its own advance-width cell. Kerning
/// breaks that assumption on purpose — it's a per-*pair* adjustment,
/// so the same letter's advance shifts with whatever follows it
/// (confirmed: `T`'s advance is 9.078pt before `o` but 9.316pt before
/// `a`) — and visually lets neighboring glyphs' ink overlap past
/// their nominal cell boundary. So a kerned letter's ink can extend
/// outside the block caret drawn for it (or the caret can extend into
/// the next letter), making the letter look visually
/// split/non-uniform while the caret sits there; moving the caret
/// away just stops overlaying that region, so the (never actually
/// altered) glyph looks "recovered". Disabling kerning keeps every
/// glyph's ink inside its own advance, so the block caret's width
/// reliably matches what it's drawn over.
///
/// `font: "DejaVu Sans Mono"` (bundled in `typst-assets`, so no
/// system font lookup): disabling ligatures/kerning above only makes
/// a *single* glyph's own cell internally consistent — in a
/// proportional font, "i" and "W" still have very different advances,
/// so the block caret's width (and the character-grid alignment
/// between lines) still visibly varies letter to letter. Requested:
/// caret and its neighboring letters should occupy uniform space
/// "like in a terminal" — this editor's whole
/// caret/selection/line-band model is explicitly built foot-style
/// (see module docs across `app.rs`/`glyphs.rs`), so a true monospace
/// font is the fix that actually matches that design, not just a
/// per-glyph patch: every character (not just same-glyph pairs) gets
/// the same advance.
/// The document's default text size, in points. Every layout entry
/// point that does not name a size uses this.
pub const DEFAULT_TEXT_SIZE_PT: f32 = 17.0;

/// The theme prologue for a document laid out at `text_size_pt`.
///
/// The size is part of the prologue (not a later `#set` rule) because
/// it must also scale the page's leading and paragraph spacing; a
/// frontend that wants a larger reading size re-runs layout with a
/// bigger value rather than magnifying an already-rasterized page.
pub fn theme_prelude(text_size_pt: f32) -> String {
    format!(
        "#set text(fill: white, size: {text_size_pt}pt, \
         font: \"DejaVu Sans Mono\", kerning: false, \
         bottom-edge: \"descender\", ligatures: false)\n"
    )
}

fn layout_doc_inner(
    doc_text: &str,
    width_pt: f64,
    opts: &TransformOptions,
) -> Result<DocLayout, RenderError> {
    let render = doc_to_render_with(doc_text, opts);
    let prelude = theme_prelude(DEFAULT_TEXT_SIZE_PT);
    let markup = format!("{prelude}{}", render.text);
    let world = MiniWorld::new(markup);
    let frame = layout_world(&world, width_pt)?;
    let glyphs = build_glyph_index(&frame, world.main_source(), &render.map, prelude.len());
    let figures = mathed_core::figures::figures_in_frame(&frame);
    let image = rasterize(&frame)?;
    let (width, height) = (image.width, image.height);
    Ok(DocLayout {
        image,
        glyphs,
        figures,
        width,
        height,
    })
}

/// Render Typst markup directly (builds a fresh [`MiniWorld`]).
pub fn render_markup(markup: &str, width_pt: f64) -> Result<RgbaImage, RenderError> {
    render_world(&MiniWorld::new(markup), width_pt)
}

/// Lay out a single block's range into its own cached [`DocLayout`] —
/// the per-block counterpart to `layout_doc_inner`. No footer (the
/// footer is a separate, always-last virtual block; see
/// [`layout_footer`]).
pub fn layout_block(
    doc_text: &str,
    scan: &mathed_core::markers::MarkerScan,
    segments: &[mathed_core::markers::Segment],
    block: &mathed_core::blocks::Block,
    width_pt: f64,
    opts: &TransformOptions,
) -> Result<DocLayout, RenderError> {
    let render = mathed_core::transform::to_render_text_range(
        doc_text,
        scan,
        segments,
        block.range.clone(),
        opts,
    );
    let prelude = theme_prelude(DEFAULT_TEXT_SIZE_PT);
    let markup = format!("{prelude}{}", render.text);
    let world = MiniWorld::new(markup);
    let frame = layout_world(&world, width_pt)?;
    let glyphs = build_glyph_index(&frame, world.main_source(), &render.map, prelude.len());
    let figures = mathed_core::figures::figures_in_frame(&frame);
    let image = rasterize(&frame)?;
    let (width, height) = (image.width, image.height);
    Ok(DocLayout {
        image,
        glyphs,
        figures,
        width,
        height,
    })
}

/// Lay out the results-panel footer markup as its own `DocLayout` (no
/// glyph-index caret mapping needed — the footer is display-only).
pub fn layout_footer(footer_markup: &str, width_pt: f64) -> Result<DocLayout, RenderError> {
    let markup = format!("{}{footer_markup}", theme_prelude(DEFAULT_TEXT_SIZE_PT));
    let world = MiniWorld::new(markup);
    let frame = layout_world(&world, width_pt)?;
    let image = rasterize(&frame)?;
    let (width, height) = (image.width, image.height);
    Ok(DocLayout {
        image,
        glyphs: GlyphIndex::default(),
        figures: Vec::new(),
        width,
        height,
    })
}

/// Intersect each reveal range with `block_range`, dropping ranges
/// that don't overlap at all. Mirrors the Bevy frontend's per-block
/// `block_reveal` computation in
/// `crates/mathed/src/main.rs::sync_blocks`.
pub fn clamp_reveal_to_block(
    reveal: &[std::ops::Range<usize>],
    block_range: &std::ops::Range<usize>,
) -> Vec<std::ops::Range<usize>> {
    reveal
        .iter()
        .filter_map(|r| {
            let start = r.start.max(block_range.start);
            let end = r.end.min(block_range.end);
            (start <= end).then_some(start..end)
        })
        .collect()
}

/// Render an in-progress IME composition string (CJK/composed input)
/// as underlined text, themed the same as the document (white on the
/// black page). `text` is escaped so IME input can never be
/// interpreted as Typst markup.
pub fn render_preedit(text: &str, width_pt: f64) -> Result<RgbaImage, RenderError> {
    let escaped = escape_for_typst_text(text);
    render_markup(
        &format!(
            "{}#underline[{escaped}]",
            theme_prelude(DEFAULT_TEXT_SIZE_PT)
        ),
        width_pt,
    )
}

/// Escape the handful of characters Typst markup treats specially so
/// arbitrary text (e.g. IME preedit input) renders as literal text.
fn escape_for_typst_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '#' | '$') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Convenience: a mathed document's text → RGBA8 image.
pub fn render_doc(doc_text: &str, width_pt: f64) -> Result<RgbaImage, RenderError> {
    render_markup(&doc_to_markup(doc_text), width_pt)
}

/// Rasterize one block's transformed text (with its inline kernel
/// annotations) to an image — the block-text half of the
/// whole-document raster composition behind
/// `export::doc_screenshot` / the editor's Ctrl+R preview. It is
/// [`layout_block`] minus the glyph index: the caller only needs
/// pixels, so no caret/hit-test machinery is built. The annotations
/// map is the bridge's `result_annotations()` (spliced after each
/// statement body exactly as the editor splices them).
pub fn render_block_range(
    doc_text: &str,
    scan: &mathed_core::markers::MarkerScan,
    segments: &[mathed_core::markers::Segment],
    range: std::ops::Range<usize>,
    annotations: &std::collections::HashMap<usize, String>,
    width_pt: f64,
) -> Result<RgbaImage, RenderError> {
    let opts = TransformOptions {
        annotations: annotations.clone(),
        ..Default::default()
    };
    let render =
        mathed_core::transform::to_render_text_range(doc_text, scan, segments, range, &opts);
    render_markup(
        &format!("{}{}", theme_prelude(DEFAULT_TEXT_SIZE_PT), render.text),
        width_pt,
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::single_range_in_vec_init)]
    use super::*;

    // ── device scale ─────────────────────────────────────────────────────

    /// Pixels something was drawn into. The page is white text on
    /// transparent, so any non-zero alpha is ink.
    fn ink(image: &RgbaImage) -> usize {
        image
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 0)
            .count()
    }

    #[test]
    fn a_scaled_raster_draws_the_page_bigger_instead_of_blowing_up_pixels() {
        // The claim the whole device-density path rests on: at 2×, Typst's
        // glyphs are *drawn* larger, not resampled afterwards. Ink coverage is
        // how that is visible from outside — a 1× raster in a 2× buffer would
        // leave the count unchanged, and a blur would leave it at ~1× too.
        let doc = "= Scale\n\nSome text with $ x^2 $ and enough words to make ink.\n";
        let one = layout_doc_paged(doc, &TransformOptions::default()).expect("1x lays out");
        let two =
            layout_doc_paged_scaled(doc, &TransformOptions::default(), 2.0).expect("2x lays out");

        assert_eq!(one.len(), two.len(), "paging does not depend on the scale");
        let (a, b) = (&one[0], &two[0]);
        assert!(
            (b.width as f32 - 2.0 * a.width as f32).abs() <= 2.0,
            "the 2x raster is twice as wide: {} vs {}",
            a.width,
            b.width
        );
        // Geometry stays in points — the contract every caller relies on.
        assert_eq!(a.glyphs.entries.len(), b.glyphs.entries.len());
        assert_eq!(a.figures.len(), b.figures.len());

        let (ink1, ink2) = (ink(&a.image), ink(&b.image));
        assert!(ink1 > 0, "the 1x page has ink to compare against");
        let ratio = ink2 as f32 / ink1 as f32;
        assert!(
            (3.0..=5.0).contains(&ratio),
            "2x should cover ~4x the pixels: {ink1} → {ink2} ({ratio:.2}x)"
        );
    }

    #[test]
    fn a_nonsense_scale_falls_back_to_one_rather_than_failing_the_layout() {
        let nominal = layout_doc_paged("hi", &TransformOptions::default()).expect("1x");
        for bad in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let pages = layout_doc_paged_scaled("hi", &TransformOptions::default(), bad)
                .unwrap_or_else(|e| panic!("scale {bad} must fall back, got {e:?}"));
            assert_eq!(
                pages[0].width, nominal[0].width,
                "scale {bad} means 1.0, not a broken page"
            );
        }
    }

    // ── text size ────────────────────────────────────────────────────

    #[test]
    fn the_default_text_size_is_the_existing_layout() {
        let doc = "= Text\n\nSome prose with $ x^2 $.\n";
        let plain = layout_doc_paged(doc, &TransformOptions::default()).expect("plain");
        let sized = layout_doc_paged_with_text_size(
            doc,
            &TransformOptions::default(),
            DEFAULT_TEXT_SIZE_PT,
        )
        .expect("sized");
        assert_eq!(plain.len(), sized.len());
        assert_eq!(plain[0].glyphs.entries.len(), sized[0].glyphs.entries.len());
        assert_eq!(plain[0].width, sized[0].width);
    }

    #[test]
    fn a_larger_text_size_makes_a_taller_line_and_can_add_pages() {
        let doc = "reading size changes the flow of every line and page here\n".repeat(30);
        let small =
            layout_doc_paged_with_text_size(doc.as_str(), &TransformOptions::default(), 12.0)
                .expect("12pt");
        let large =
            layout_doc_paged_with_text_size(doc.as_str(), &TransformOptions::default(), 24.0)
                .expect("24pt");
        let line_height = |pages: &[PageLayout]| {
            let band = pages[0].glyphs.bands.first().expect("a line band");
            band.bottom - band.top
        };
        assert!(
            line_height(&large) > line_height(&small) * 1.5,
            "24pt lines must be substantially taller than 12pt: {} vs {}",
            line_height(&large),
            line_height(&small)
        );
        assert!(
            large.len() >= small.len(),
            "larger text must not paginate shorter: {} pages at 12pt, {} at 24pt",
            small.len(),
            large.len()
        );
    }

    #[test]
    fn a_nonsense_text_size_is_an_error_not_a_silent_default() {
        for bad in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert!(matches!(
                layout_doc_paged_with_text_size("hi", &TransformOptions::default(), bad),
                Err(RenderError::Layout)
            ));
        }
    }

    // ── app figures ───────────────────────────────────────────────────

    const FIGURE_DOC: &str = "#1 Terminal demo #2 \\app(#1, #2, 300, 120)\n\
                              #3 Chat #4 \\app(#3, #4, 200, 80, \"chat\")";

    #[test]
    fn continuous_layout_reports_figure_rects() {
        let layout = layout_doc(FIGURE_DOC, 600.0).expect("layout");
        let keys: Vec<_> = layout.figures.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(keys, ["f0", "f1"], "both figures found");
        for f in &layout.figures {
            // The declared size survives layout: the placeholder is
            // laid out at exactly the figure's logical px.
            let expected = if f.key == "f0" {
                (300.0, 120.0)
            } else {
                (200.0, 80.0)
            };
            let w = f.rect.x1 - f.rect.x0;
            let h = f.rect.y1 - f.rect.y0;
            assert!(
                (w - expected.0).abs() < 0.5 && (h - expected.1).abs() < 0.5,
                "figure {} laid out at {w}x{h}, declared {}x{}",
                f.key,
                expected.0,
                expected.1
            );
            assert!(
                f.rect.x0 >= 0.0 && f.rect.y0 >= 0.0 && f.rect.x1 <= layout.width as f32,
                "figure {} rect {:?} inside the page",
                f.key,
                f.rect
            );
            assert!(
                f.rect.y1 <= layout.height as f32,
                "figure {} rect {:?} inside the page height",
                f.key,
                f.rect
            );
        }
        // Document order: the first figure sits above the second.
        assert!(
            layout.figures[0].rect.y0 < layout.figures[1].rect.y0,
            "figures keep document order: {:?}",
            layout.figures
        );
    }

    #[test]
    fn figure_rects_are_inside_the_rasterized_page() {
        let layout = layout_doc(FIGURE_DOC, 600.0).expect("layout");
        assert!(layout.width > 0 && layout.height > 0);
        assert!(!layout.figures.is_empty());
        for f in &layout.figures {
            assert!(f.rect.x1 as u32 <= layout.width, "{}", f.key);
            assert!(f.rect.y1 as u32 <= layout.height, "{}", f.key);
        }
    }

    /// The `\app` slot rasterises as its reserved-space fill — the
    /// same tint `mathed_android`'s engine paints over a bound slot —
    /// so an unbound figure reads as a slot on every consumer's canvas.
    /// Sampling the *raster* (not the placeholder bytes) pins the whole
    /// chain; this is what caught the placeholder being opaque red while
    /// its doc comment said "transparent" (2026-10-19 visual loop).
    #[test]
    fn figure_placeholder_fill_is_the_documented_tint() {
        let layout = layout_doc(FIGURE_DOC, 600.0).expect("layout");
        let f = &layout.figures[0];
        let cx = ((f.rect.x0 + f.rect.x1) / 2.0) as u32;
        let cy = ((f.rect.y0 + f.rect.y1) / 2.0) as u32;
        let idx = ((cy * layout.width + cx) as usize) * 4;
        let px = &layout.image.data[idx..idx + 4];
        assert_eq!(
            px,
            &[0x1e, 0x2a, 0x38, 0xff],
            "figure {} must fill with the reserved-space tint",
            f.key
        );
    }

    #[test]
    fn documents_without_figures_report_none() {
        let layout = layout_doc("just some prose\n", 600.0).expect("layout");
        assert!(layout.figures.is_empty());
    }

    #[test]
    fn dangling_figure_statement_renders_no_placeholder() {
        // No `#3`, so the second `\app` never resolves to a segment.
        let layout = layout_doc(
            "#1 A #2 \\app(#1, #2, 100, 50)\nB #4 \\app(#3, #4, 100, 50)",
            600.0,
        )
        .expect("layout");
        let keys: Vec<_> = layout.figures.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(keys, ["f0"]);
    }

    /// A figure's caption must not be orphaned onto the next page.
    ///
    /// Typst breaks between blocks by default, and the caption is ordinary
    /// prose after the figure block. On a page with room for the figure but
    /// not the caption, that split the two (seen in emthin's pad preview on
    /// page 2). The figure block is `sticky`, which is Typst's mechanism for
    /// keeping a block with the content that follows it.
    #[test]
    fn a_figure_stays_with_its_caption_across_a_page_break() {
        let spec = mathed_core::figures::FigureSpec {
            w: 280,
            h: 80,
            id: None,
            launch: None,
            dx: None,
            dy: None,
            inline: false,
            inline_align: mathed_core::figures::InlineAlign::Bottom,
            terminal: None,
            binding_error: None,
        };
        let figure = mathed_core::figures::figure_markup(&spec, "f0");
        let caption = "CAPTIONSTAYSWITHFIGURE";
        // 180pt of content: leave 75pt above the figure, then an 80pt figure
        // (plus its default block spacing) fits, but the caption line does not.
        // Without stickiness the figure stays and the caption starts page 2.
        let markup = format!(
            "{}#set page(width: 320pt, height: 200pt, margin: 10pt)\n\
             #v(75pt, weak: false)\n{figure}\n{caption}\n",
            theme_prelude(DEFAULT_TEXT_SIZE_PT)
        );
        let world = MiniWorld::new(markup);
        let doc = typst::compile::<typst_layout::PagedDocument>(&world)
            .output
            .expect("lay out");
        let pages = doc.pages();
        let figure_page = pages
            .iter()
            .position(|p| !mathed_core::figures::figures_in_frame(&p.frame).is_empty())
            .expect("the figure is somewhere");
        let caption_page = pages
            .iter()
            .position(|p| frame_contains_text(&p.frame, caption))
            .expect("the caption is somewhere");
        assert_eq!(
            figure_page, caption_page,
            "figure on page {figure_page}, caption on page {caption_page}"
        );
    }

    #[test]
    fn an_offset_figure_reports_a_rect_shifted_by_its_dx_dy() {
        let base = mathed_core::figures::FigureSpec {
            w: 80,
            h: 40,
            id: None,
            launch: None,
            dx: None,
            dy: None,
            inline: false,
            inline_align: mathed_core::figures::InlineAlign::Bottom,
            terminal: None,
            binding_error: None,
        };
        let markup = |spec: &mathed_core::figures::FigureSpec| {
            format!(
                "{}#set page(width: 320pt, height: 200pt, margin: 10pt)\n{}\n",
                theme_prelude(DEFAULT_TEXT_SIZE_PT),
                mathed_core::figures::figure_markup(spec, "f0")
            )
        };
        let rect_of = |markup: String| {
            let world = MiniWorld::new(markup);
            let doc = typst::compile::<typst_layout::PagedDocument>(&world)
                .output
                .expect("lay out");
            mathed_core::figures::figures_in_frame(&doc.pages().first().expect("a page").frame)
                .into_iter()
                .next()
                .expect("one figure")
                .rect
        };
        let at_flow = rect_of(markup(&base));
        let shifted = mathed_core::figures::FigureSpec {
            dx: Some(25.0),
            dy: Some(16.0),
            ..base.clone()
        };
        let at_offset = rect_of(markup(&shifted));
        // The offset is baked into the recovered frame rect, so the
        // compositor composites the app over the right place without ever
        // storing a position in its own state.
        assert_eq!((at_offset.x1 - at_offset.x0), (at_flow.x1 - at_flow.x0));
        assert_eq!((at_offset.y1 - at_offset.y0), (at_flow.y1 - at_flow.y0));
        assert!(
            (at_offset.x0 - at_flow.x0 - 25.0).abs() < 0.01,
            "dx not applied: flow {} vs offset {}",
            at_flow.x0,
            at_offset.x0
        );
        assert!(
            (at_offset.y0 - at_flow.y0 - 16.0).abs() < 0.01,
            "dy not applied: flow {} vs offset {}",
            at_flow.y0,
            at_offset.y0
        );
    }

    fn text_runs_in_frame(
        frame: &Frame,
        offset: mathed_core::V2,
        out: &mut Vec<(String, mathed_core::V2)>,
    ) {
        for (p, item) in frame.items() {
            let pos = offset + mathed_core::V2::new(p.x.to_pt() as f32, p.y.to_pt() as f32);
            match item {
                typst::layout::FrameItem::Text(text) => out.push((text.text.to_string(), pos)),
                typst::layout::FrameItem::Group(group) => {
                    text_runs_in_frame(&group.frame, pos, out)
                }
                _ => {}
            }
        }
    }

    fn layout_transformed(
        doc_text: &str,
        page_width_pt: f32,
    ) -> (
        Frame,
        Vec<mathed_core::FigureRect>,
        Vec<(String, mathed_core::V2)>,
    ) {
        let scan = mathed_core::markers::scan(doc_text);
        let segs = mathed_core::markers::resolve_segments(&scan);
        let transformed = mathed_core::transform::to_render_text(
            doc_text,
            &scan,
            &segs,
            &mathed_core::TransformOptions::default(),
        );
        let markup = format!(
            "{}#set page(width: {page_width_pt}pt, height: 400pt, margin: 16pt)\n{}",
            theme_prelude(DEFAULT_TEXT_SIZE_PT),
            transformed.text
        );
        let world = MiniWorld::new(markup);
        let doc = typst::compile::<typst_layout::PagedDocument>(&world)
            .output
            .expect("compile inline document");
        let frame = doc.pages().first().expect("first page").frame.clone();
        let figs = mathed_core::figures::figures_in_frame(&frame);
        let mut runs = Vec::new();
        text_runs_in_frame(&frame, mathed_core::V2::ZERO, &mut runs);
        (frame, figs, runs)
    }

    #[test]
    fn inline_figure_flows_mid_paragraph_without_line_break() {
        let doc = r#"Prefix #1#2 \app(#1, #2, 60, 20, "pill", inline: true) suffix"#;
        let (_frame, figs, runs) = layout_transformed(doc, 360.0);
        assert_eq!(figs.len(), 1);
        let fig = &figs[0].rect;
        assert!((fig.x1 - fig.x0 - 60.0).abs() < 0.1);
        assert!((fig.y1 - fig.y0 - 20.0).abs() < 0.1);
        let prefix = runs
            .iter()
            .find(|(t, _)| t.contains("Prefix"))
            .expect("Prefix run");
        let suffix = runs
            .iter()
            .find(|(t, _)| t.contains("suffix"))
            .expect("suffix run");
        assert!(
            fig.x0 > prefix.1.x + 10.0,
            "inline figure {fig:?} should follow Prefix {:?}",
            prefix.1
        );
        assert!(
            suffix.1.x > fig.x1 - 1.0,
            "suffix {:?} should sit to the right of figure {fig:?}",
            suffix.1
        );
        assert!(
            (prefix.1.y - suffix.1.y).abs() < 1.0,
            "Prefix and suffix share a line"
        );
    }

    #[test]
    fn inline_figure_wraps_automatically_and_expands_line_height() {
        let short_doc = r#"Word #1#2 \app(#1, #2, 60, 44, "pill", inline: true) next
SECONDLINE"#;
        let long_doc = r#"Word word word word word word word #1#2 \app(#1, #2, 60, 44, "pill", inline: true) next
SECONDLINE"#;
        let (_f1, figs1, runs1) = layout_transformed(short_doc, 180.0);
        let (_f2, figs2, _runs2) = layout_transformed(long_doc, 180.0);
        assert!(
            figs2[0].rect.y0 > figs1[0].rect.y0 + 10.0,
            "wrapped onto next line: {} vs {}",
            figs2[0].rect.y0,
            figs1[0].rect.y0
        );
        let second_line = runs1
            .iter()
            .find(|(t, _)| t.contains("SECONDLINE"))
            .expect("second line");
        assert!(
            second_line.1.y >= figs1[0].rect.y1,
            "line height expands to clear tall inline figure: {} vs {}",
            second_line.1.y,
            figs1[0].rect.y1
        );
    }

    #[test]
    fn inline_figure_alignment_shifts_vertical_position() {
        let bottom_doc =
            r#"Line #1#2 \app(#1, #2, 60, 24, "a", inline: true, align: "bottom") end"#;
        let middle_doc =
            r#"Line #1#2 \app(#1, #2, 60, 24, "a", inline: true, align: "middle") end"#;
        let top_doc = r#"Line #1#2 \app(#1, #2, 60, 24, "a", inline: true, align: "top") end"#;
        let (_, fb, rb) = layout_transformed(bottom_doc, 320.0);
        let (_, fm, rm) = layout_transformed(middle_doc, 320.0);
        let (_, ft, rt) = layout_transformed(top_doc, 320.0);
        let text_y = |runs: &[(String, mathed_core::V2)]| {
            runs.iter()
                .find(|(t, _)| t.contains("Line"))
                .expect("Line text run")
                .1
                .y
        };
        // Surrounding text baseline shifts relative to the 24pt inline window box:
        // bottom puts text baseline at the box bottom (highest y), middle centers it,
        // and top puts the text near the box top (lowest y).
        assert!(
            text_y(&rb) > text_y(&rm),
            "bottom vs middle text baseline: {} vs {} (boxes {:?} / {:?})",
            text_y(&rb),
            text_y(&rm),
            fb[0].rect,
            fm[0].rect
        );
        assert!(
            text_y(&rm) > text_y(&rt),
            "middle vs top text baseline: {} vs {} (boxes {:?} / {:?})",
            text_y(&rm),
            text_y(&rt),
            fm[0].rect,
            ft[0].rect
        );
    }

    fn frame_contains_text(frame: &Frame, needle: &str) -> bool {
        frame.items().any(|(_, item)| match item {
            typst::layout::FrameItem::Text(text) => text.text.contains(needle),
            typst::layout::FrameItem::Group(group) => frame_contains_text(&group.frame, needle),
            _ => false,
        })
    }

    #[test]
    fn paged_layout_reports_figures_per_page() {
        let pages = layout_doc_paged(FIGURE_DOC, &TransformOptions::default()).expect("pages");
        assert!(!pages.is_empty(), "at least one page");
        let keys: Vec<_> = pages
            .iter()
            .flat_map(|p| p.figures.iter().map(|f| f.key.as_str()))
            .collect();
        assert_eq!(keys, ["f0", "f1"], "every figure appears exactly once");
        for page in &pages {
            for f in &page.figures {
                assert!(f.rect.x1 as u32 <= page.width, "{} fits width", f.key);
                assert!(f.rect.y1 as u32 <= page.height, "{} fits height", f.key);
            }
        }
    }

    #[test]
    fn paged_layout_splits_a_long_document_into_pages() {
        // Typst's page model, not pixel slicing: enough prose to
        // overflow A4 several times over.
        let long = "lorem ipsum dolor sit amet consectetur adipiscing elit\n".repeat(200);
        let pages = layout_doc_paged(&long, &TransformOptions::default()).expect("pages");
        assert!(
            pages.len() > 1,
            "expected several pages, got {}",
            pages.len()
        );
        // All pages share Typst's A4-ish page box.
        let first = &pages[0];
        assert!(
            first.width > 500 && first.width < 700,
            "width {}",
            first.width
        );
        assert_eq!(first.height, pages[1].height, "uniform page height");
    }

    #[test]
    fn paged_layout_builds_glyph_indexes_for_caret_mapping() {
        let pages = layout_doc_paged("hello world", &TransformOptions::default()).expect("pages");
        let glyphs = &pages[0].glyphs;
        assert!(!glyphs.entries.is_empty(), "page carries glyph geometry");
        // A caret in the middle of the text resolves.
        let caret = glyphs.caret_for_byte(3).expect("caret at byte 3");
        assert!(caret.height > 0.0);
    }

    #[test]
    fn paged_layout_of_a_document_without_figures_is_unaffected() {
        let pages = layout_doc_paged("plain prose\n", &TransformOptions::default()).expect("pages");
        assert!(pages.iter().all(|p| p.figures.is_empty()));
    }

    fn peak_rss_kib() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status.lines().find_map(|line| {
                    line.strip_prefix("VmHWM:")
                        .and_then(|rest| rest.split_whitespace().next())
                        .and_then(|value| value.parse().ok())
                })
            })
            .unwrap_or(0)
    }

    #[test]
    #[ignore = "performance measurement; run explicitly on the pinned host"]
    fn measure_all_pages_peak_rss() {
        let long = "lorem ipsum dolor sit amet consectetur adipiscing elit\n".repeat(1200);
        let opts = TransformOptions::default();
        let mut last = None;
        for _ in 0..4 {
            last = Some(
                layout_doc_paged_with_text_size(&long, &opts, DEFAULT_TEXT_SIZE_PT)
                    .expect("all pages"),
            );
        }
        println!(
            "all_pages peak_rss_kib={} pages={}",
            peak_rss_kib(),
            last.as_ref().unwrap().len()
        );
    }

    #[test]
    #[ignore = "performance measurement; run explicitly on the pinned host"]
    fn measure_retained_peak_rss() {
        let long = "lorem ipsum dolor sit amet consectetur adipiscing elit\n".repeat(1200);
        let opts = TransformOptions::default();
        let mut last = None;
        for _ in 0..4 {
            let doc = RetainedPaged::compile(&long, &opts, DEFAULT_TEXT_SIZE_PT).expect("compile");
            let _ = doc.skeleton();
            let _ = doc.page(0, 1.0).expect("visible page");
            last = Some(doc.page_count());
        }
        println!(
            "retained peak_rss_kib={} pages={}",
            peak_rss_kib(),
            last.unwrap()
        );
    }

    #[test]
    #[ignore = "performance measurement; run explicitly on the pinned host"]
    fn measure_paged_work_all_pages_vs_visible_page() {
        use std::time::Instant;
        let long = "lorem ipsum dolor sit amet consectetur adipiscing elit\n".repeat(1200);
        let opts = TransformOptions::default();
        let mut all = Vec::new();
        let mut retained_total = Vec::new();
        let mut compile = Vec::new();
        let mut glyphs = Vec::new();
        let mut raster = Vec::new();
        for _ in 0..12 {
            let started = Instant::now();
            let pages = layout_doc_paged_with_text_size(&long, &opts, DEFAULT_TEXT_SIZE_PT)
                .expect("all pages");
            all.push(started.elapsed().as_secs_f64() * 1000.0);
            assert!(pages.len() > 1);

            let started = Instant::now();
            let doc = RetainedPaged::compile(&long, &opts, DEFAULT_TEXT_SIZE_PT).expect("compile");
            compile.push(started.elapsed().as_secs_f64() * 1000.0);
            let started = Instant::now();
            let skeleton = doc.skeleton();
            glyphs.push(started.elapsed().as_secs_f64() * 1000.0);
            let started = Instant::now();
            let _ = doc.page(0, 1.0).expect("visible page");
            raster.push(started.elapsed().as_secs_f64() * 1000.0);
            retained_total
                .push(compile.last().unwrap() + glyphs.last().unwrap() + raster.last().unwrap());
            assert_eq!(skeleton.len(), doc.page_count());
        }
        fn stats(mut values: Vec<f64>) -> (f64, f64) {
            values.sort_by(|a, b| a.total_cmp(b));
            let p50 = values[values.len() / 2];
            let p95 = values[(values.len() * 95 / 100).min(values.len() - 1)];
            (p50, p95)
        }
        let (all50, all95) = stats(all);
        let (total50, total95) = stats(retained_total);
        let (compile50, compile95) = stats(compile);
        let (glyph50, glyph95) = stats(glyphs);
        let (raster50, raster95) = stats(raster);
        println!(
            "paged_ms all_pages p50={all50:.1} p95={all95:.1} | retained_total p50={total50:.1} p95={total95:.1} | compile p50={compile50:.1} p95={compile95:.1} | glyphs p50={glyph50:.1} p95={glyph95:.1} | visible_raster p50={raster50:.1} p95={raster95:.1}"
        );
    }

    #[test]
    fn retained_pages_materialize_one_raster_at_a_time() {
        let long = "lorem ipsum dolor sit amet consectetur adipiscing elit\n".repeat(200);
        let retained =
            RetainedPaged::compile(&long, &TransformOptions::default(), DEFAULT_TEXT_SIZE_PT)
                .expect("compile");
        assert!(retained.page_count() > 1);
        let pages = retained.skeleton();
        assert_eq!(pages.len(), retained.page_count());
        assert_eq!(pages[0].image.width, 1, "skeleton has no full raster");
        assert!(pages[0].width > 500, "page size is still reported");

        let first = retained.page(0, 1.0).expect("page 0");
        assert!(first.image.width > 500);
        assert_eq!(first.image.height, first.height);
        let second = retained.page(1, 1.0).expect("page 1");
        assert!(second.image.width > 500);
    }
}
