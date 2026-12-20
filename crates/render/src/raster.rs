//! Background page rasterization.
//!
//! A `RenderPool` parses lazily once and shares that immutable parser between workers. Render
//! caches stay worker-local. Requests carry a caller tag that is echoed back.
//!
//! **Robustness:** every page render runs under `catch_unwind`. A panic inside the renderer on a
//! malformed page yields an error and permanently retires the pool's shared parser generation.
//! Workers discard its caches/results and fall back to private parsers. There is no shared
//! rebuild loop, and a timed-out shared initialization is never started again in that pool.

use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc::{Receiver, sync_channel};

#[cfg(test)]
mod radial_softmask_tests;
mod work_queue;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use work_queue::{ResultReceiver, WorkQueue};

use craft_pdf::interpret::font::{FontData, FontQuery};
use craft_pdf::interpret::hayro_cmap::CidFamily;
use craft_pdf::interpret::{ExtendedWarning, InterpreterSettings, InterpreterWarning};
use craft_pdf::raster::{self as shared_raster, Options as RasterOptions, RenderCache};
use craft_pdf::syntax::Pdf;
#[cfg(test)]
use hayro::vello_cpu::color::palette::css::WHITE;
#[cfg(test)]
use hayro::{RenderSettings, render_into};

use crate::{Pixels, ReadingColors};

mod pool;

use pool::lock;
#[cfg(test)]
use pool::{BusyPublishGate, ParseGate, ParserState, PoolParser, RenderGate, Shared, same_request, worker, worker_settings};
pub use pool::{RenderPool, Retiring};

/// Monotonic-ish timer that is safe on wasm32 (where `std::time::Instant` panics).
#[derive(Clone, Copy)]
struct Stopwatch(#[cfg(not(target_arch = "wasm32"))] std::time::Instant);

impl Stopwatch {
    fn start() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        return Self(std::time::Instant::now());
        #[cfg(target_arch = "wasm32")]
        return Self();
    }
    fn millis(self) -> u32 {
        #[cfg(not(target_arch = "wasm32"))]
        return self.0.elapsed().as_millis() as u32;
        #[cfg(target_arch = "wasm32")]
        return 0;
    }
}

/// Per-document rendering configuration.
#[derive(Clone, Debug, Default)]
pub struct RenderConfig {
    /// User or owner password for encrypted documents.
    pub password: Option<Arc<str>>,
    /// Layer (optional content group) visibility overrides: (object number, generation, visible).
    pub layers: Arc<Vec<(i32, i32, bool)>>,
    /// View ▸ Hide all comments: markup annotations aren't drawn (fields and links still are).
    pub hide_comments: bool,
    /// Annotations shown or hidden for viewing in place of their Hidden and NoView flags (object
    /// number, generation, shown): fields a document's page actions and timers showed or hid
    /// (an animation's frames). Display only; the document never changes.
    pub annotations: Arc<Vec<(i32, i32, bool)>>,
    /// Annotations drawn with a form XObject as their normal appearance (object number and
    /// generation of the annotation, then of the form): push buttons a document's page actions
    /// and timers gave another icon (`buttonSetIcon`, an animation's frames). Display only; the
    /// document never changes.
    pub appearances: Arc<Vec<(i32, i32, i32, i32)>>,
    /// Refuse a whole-page raster that would be reduced by the renderer's hard size caps.
    /// Tiled requests remain available for pages that exceed those caps. Both modes refuse
    /// a raster whose rounded integer dimensions exceed the final pixel-allocation budget.
    pub reject_oversize: bool,
    /// View ▸ Reading colours: solid text and line-art paints are remapped for readability and
    /// the page clears to the setting's background. Display only; the document never changes.
    pub reading_colors: ReadingColors,
    /// The page clears to transparent instead of white (or the reading background): for a page
    /// holding only what is laid over another raster, such as a comment while it is dragged.
    pub transparent: bool,
    /// Draw a CID font of an Adobe CJK collection that the PDF does not embed with one face already
    /// installed on this machine (see `system_font`). Off by default and on only for on-screen
    /// viewer and preview rasters: exports, printing and OCR render without it, so nothing drawn with an
    /// installed font is saved or printed (licences.md; docs/development.md "Fonts and attribution").
    pub system_fonts: bool,
    /// The render is output for printing (print as image): the configuration's auto state for
    /// the View event (ISO 32000-2 §8.11.4.4) is not applied, since printing is not viewing.
    pub for_print: bool,
    /// Steps of JBIG2 decoding a render may take across the page's images, instead of the usual
    /// `hayro_syntax::MAX_PAGE_JBIG2_WORK`. Those past it aren't drawn, like an image that can't
    /// be decoded.
    pub jbig2_work: Option<u64>,
    /// Layer visibility overrides for print-preview rasters ([`PRINT_TAG`]), when the document
    /// prints its layers differently from how they are shown (the Print event's auto state, ISO
    /// 32000-2 §8.11.4.4): the preview shows the page as it prints. `None`: previews use `layers`.
    pub print_layers: Option<Arc<Vec<(i32, i32, bool)>>>,
}

impl RenderConfig {
    /// This configuration for a raster that is only shown on screen (the viewer, Combine
    /// thumbnails, figure previews): installed CJK faces may draw fonts the PDF doesn't embed.
    /// Never use it for anything that can be saved, printed, recognised or returned to an agent
    /// (licences.md; docs/development.md "Fonts and attribution").
    #[must_use]
    pub fn on_screen(self) -> Self {
        Self { system_fonts: true, ..self }
    }

    /// Build interpreter settings with layer and comment preferences and a font resolver: an
    /// opt-in installed CJK face for the other collections (Windows SimSun and the like keep
    /// their glyphs), a bundled craft-fonts face for Adobe-Japan1 first and then for anything
    /// the installed faces couldn't take, then the standard substitutes. Passwords belong to
    /// parser construction; request-specific preview overrides are applied by `render_page`,
    /// which also preserves the caller's warning and cancellation hooks.
    fn settings(&self) -> InterpreterSettings {
        let defaults = InterpreterSettings::default();
        let standard = defaults.font_resolver.clone();
        let system_fonts = self.system_fonts;
        InterpreterSettings {
            ocg_overrides: self.layers.clone(),
            view_auto_state: !self.for_print,
            hide_comments: self.hide_comments,
            annotation_overrides: self.annotations.clone(),
            appearance_overrides: self.appearances.clone(),
            font_resolver: Arc::new(move |query| {
                let craft = || cjk_fallback(query);
                let installed = || system_fonts.then(|| system_fallback(query)).flatten();
                let japanese = matches!(
                    query,
                    FontQuery::Fallback(f) if matches!(f.character_collection.as_ref().map(|c| &c.family), Some(CidFamily::AdobeJapan1))
                );
                let chosen = if japanese { craft().or_else(installed) } else { installed().or_else(craft) };
                chosen.or_else(|| standard(query))
            }),
            jbig2_work: self.jbig2_work.unwrap_or(defaults.jbig2_work),
            ..defaults
        }
    }
}

/// A face from craft-fonts for a CID font the PDF doesn't embed and whose collection Namespace
/// maps to a script craft-fonts has a face for (Adobe-Japan1, GB1, CNS1, Korea1). hayro's own
/// substitutes for fonts that aren't embedded are the Latin standard 14, so such text drew
/// nothing. `None` for every other font, and when PdfCraft was built without craft-fonts.
fn cjk_fallback(query: &FontQuery) -> Option<(FontData, u32)> {
    let FontQuery::Fallback(f) = query else { return None };
    let face = match f.character_collection.as_ref()?.family {
        CidFamily::AdobeJapan1 => {
            match japanese_face(f.post_script_name.as_deref().unwrap_or_default(), f.is_serif, f.is_bold || f.font_weight >= 600) {
                // BIZ UDMincho before the document face (Shippori Mincho): it covers half-width katakana
                // (U+FF61–U+FF9F), which Shippori Mincho lacks, and a character the substitute lacks is
                // drawn as .notdef.
                JapaneseFace::Mincho => pdfcraft_fonts::ui_japanese_fonts()
                    .into_iter()
                    .find(|c| c.family == "BIZ UDMincho" && c.style == "Regular")
                    .or_else(pdfcraft_fonts::document_japanese_font)?,
                JapaneseFace::Gothic { bold } => {
                    let faces = pdfcraft_fonts::ui_japanese_fonts();
                    let style = if bold { "Bold" } else { "Regular" };
                    *faces.iter().find(|c| c.family == "BIZ UDPGothic" && c.style == style).or(faces.first())?
                }
            }
        }
        CidFamily::AdobeGB1 => pdfcraft_fonts::document_chinese_font()?,
        // Traditional Chinese falls back to the Simplified face when the build input has no Hant
        // face: the shared ideographs still draw, in Simplified forms, rather than nothing.
        CidFamily::AdobeCNS1 => pdfcraft_fonts::document_traditional_chinese_font().or_else(pdfcraft_fonts::document_chinese_font)?,
        CidFamily::AdobeKorea1 => pdfcraft_fonts::document_korean_font()?,
        _ => return None,
    };
    Some((Arc::new(face.bytes), 0))
}

/// An installed face for a CID font of an Adobe CJK collection that the PDF doesn't embed.
/// Preferred for Chinese and Korean (so a Windows SimSun keeps its glyphs) and used for
/// Japanese when the build has no craft-fonts face. `None` for every other font.
fn system_fallback(query: &FontQuery) -> Option<(FontData, u32)> {
    let FontQuery::Fallback(f) = query else { return None };
    crate::system_font::fallback(f)
}

#[derive(Debug, PartialEq)]
enum JapaneseFace {
    Mincho,
    Gothic { bold: bool },
}

/// Which kind of Japanese face stands in for the font named `name`: Mincho names (`HeiseiMin`,
/// `KozMin`, `Ryumin`, `MS-Mincho`) a serif Mincho; Gothic names (`…Gothic…`, `HeiseiKakuGo`,
/// `KozGo`, `…Maru…`) a sans Gothic; any other name by the font descriptor's serif flag.
fn japanese_face(name: &str, serif: bool, bold: bool) -> JapaneseFace {
    let name = name.to_ascii_lowercase();
    if name.contains("min") {
        JapaneseFace::Mincho
    } else if ["goth", "kakugo", "kozgo", "kaku", "maru"].iter().any(|k| name.contains(k)) || !serif {
        JapaneseFace::Gothic { bold }
    } else {
        JapaneseFace::Mincho
    }
}

/// Hard cap on a rendered side, to bound memory at extreme zoom levels (tiling arrives in M3.3).
pub const MAX_SIDE: f32 = 8192.0;
/// Hard cap on rendered pixels per page (~64 MP ≈ 256 MB RGBA).
pub const MAX_PIXELS: f32 = 64.0e6;

/// What a request asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum RequestKind {
    /// A raster of the page.
    #[default]
    Pixels,
    /// The page's text layer (glyphs with Unicode and boxes); `scale` is ignored.
    Text,
}

/// A region of a scaled page, in device pixels (for tiled rendering of large pages).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Tile {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct RenderRequest {
    pub page: usize,
    pub kind: RequestKind,
    /// Render only this region (device pixels at `scale`). `None` renders the whole page.
    pub tile: Option<Tile>,
    /// Device pixels per PDF point.
    pub scale: f32,
    /// Caller-defined tag, echoed back (used for zoom generations / thumbnail vs page).
    pub tag: u64,
    /// Low-detail render for previews (page backdrops, thumbnails): images covering only a
    /// few device pixels are skipped. Never set it for a final render (tiles, whole pages,
    /// print, export): previews may differ by those pixels.
    pub preview: bool,
}

/// The tag bit of a print-preview raster. Such requests always render the document's true
/// colours, ignoring `RenderConfig::reading_colors`: a preview's job is fidelity to the
/// printout, and the print itself — imposed from the document — is never recoloured.
/// Installed-font fallback is also disabled, matching the output's font policy.
pub const PRINT_TAG: u64 = 1 << 60;

/// The reading colours a request renders with: print previews ([`PRINT_TAG`]) ignore the
/// document's setting and render with reading colours off.
fn request_reading(config: &RenderConfig, req: &RenderRequest) -> ReadingColors {
    if req.tag & PRINT_TAG != 0 { ReadingColors::default() } else { config.reading_colors }
}

/// What a render that panicked or overran the watchdog is remembered by: its page and kind. Not
/// its scale, tile or tag: the canvas tags every zoom level and tile anew, so a wider key would
/// let one pathological page tie up a worker for the full watchdog limit per zoom and per tile
/// (exhausting worker replacements) and re-parse the document for every new request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RequestFailureKey {
    page: usize,
    kind: RequestKind,
}

impl From<RenderRequest> for RequestFailureKey {
    fn from(req: RenderRequest) -> Self {
        Self { page: req.page, kind: req.kind }
    }
}

#[derive(Debug)]
pub struct RenderedPage {
    pub request: RenderRequest,
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA8, row-major. Empty when `error` is set.
    pub rgba: Pixels,
    /// Why the page could not be rendered (renderer panic, empty page box, …).
    pub error: Option<String>,
    /// For `RequestKind::Text`.
    pub text: Option<Arc<crate::text::PageText>>,
    /// Non-fatal conditions that made the result partial or otherwise noteworthy.
    pub warnings: Vec<RenderWarning>,
    pub millis: u32,
}

/// A non-fatal condition reported while interpreting a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderWarning {
    /// Content was left out at one of the renderer's limits: content past the page's
    /// decoded-content budget or its JBIG2 allowance, or a picture whose JBIG2 mask is past a
    /// decoder limit.
    ContentTruncated,
    /// A colour could not be computed (a colour space that cannot be read, or a Separation or
    /// DeviceN tint transform that cannot be evaluated) and was painted in a fallback colour.
    ColourFallback,
    /// An image's `/Indexed` colour space is malformed (ISO 32000-2 §8.6.6.3), so the image may be
    /// drawn wrongly or not at all. It is drawn recovered when it can be: indices past a lookup
    /// table shorter than m × (hival + 1) bytes in black, a `hival` past 255 taken as 255, a real
    /// one truncated, or (a `hival` below zero or not a number) the image in DeviceGray. With no
    /// lookup table at all (missing, not a string or a stream, or a stream that does not decode)
    /// it is not drawn. Reported once per page however many images it affects.
    MalformedIndexedImage,
    /// A Type 3 font without the `/Widths` it requires (ISO 32000-2 Table 110) was used; its
    /// glyphs were spaced by the widths their glyph procedures give.
    Type3WidthsMissing,
}

/// Counters for work performed by a renderer or render pool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderStats {
    /// Number of parser construction attempts.
    pub parser_builds: u64,
    /// Number of pixel page interpretations, including tiled requests.
    pub page_interpretations: u64,
    /// Number of render requests accepted for processing.
    pub render_requests: u64,
    /// Number of requests that render only a tile.
    pub tile_requests: u64,
    /// Number of text-layer interpretations.
    pub text_interpretations: u64,
    /// Number of pixel rasterizations.
    pub rasterizations: u64,
}

#[derive(Default)]
struct AtomicRenderStats {
    parser_builds: AtomicU64,
    page_interpretations: AtomicU64,
    render_requests: AtomicU64,
    tile_requests: AtomicU64,
    text_interpretations: AtomicU64,
    rasterizations: AtomicU64,
}

impl AtomicRenderStats {
    fn record_request(&self, req: RenderRequest) {
        self.render_requests.fetch_add(1, Ordering::Relaxed);
        if req.tile.is_some() {
            self.tile_requests.fetch_add(1, Ordering::Relaxed);
        }
        match req.kind {
            RequestKind::Pixels => {
                self.page_interpretations.fetch_add(1, Ordering::Relaxed);
                self.rasterizations.fetch_add(1, Ordering::Relaxed);
            }
            RequestKind::Text => {
                self.text_interpretations.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn snapshot(&self) -> RenderStats {
        RenderStats {
            parser_builds: self.parser_builds.load(Ordering::Relaxed),
            page_interpretations: self.page_interpretations.load(Ordering::Relaxed),
            render_requests: self.render_requests.load(Ordering::Relaxed),
            tile_requests: self.tile_requests.load(Ordering::Relaxed),
            text_interpretations: self.text_interpretations.load(Ordering::Relaxed),
            rasterizations: self.rasterizations.load(Ordering::Relaxed),
        }
    }
}

/// Clamp a requested scale so the output respects `MAX_SIDE` and `MAX_PIXELS`.
pub fn effective_scale(width_pt: f32, height_pt: f32, scale: f32) -> f32 {
    let (w, h) = (width_pt.max(1.0), height_pt.max(1.0));
    let by_side = MAX_SIDE / w.max(h);
    let by_area = (MAX_PIXELS / (w * h)).sqrt();
    // The caps always win: a floor here once let a 934-million-point-wide page (a fuzzed file)
    // render 9 million pixels wide. Only guard against a zero or non-finite scale.
    let capped = scale.min(by_side).min(by_area);
    if capped.is_finite() && capped > 0.0 { capped } else { by_side.min(by_area).max(f32::MIN_POSITIVE) }
}

/// Device pixels that cover `pt` points at `scale`: rounded up, as poppler's `pdftoppm` does, so
/// the last partial row or column of a page is drawn (anti-aliased against the background) rather
/// than cut off. Float noise up to 1/100 px is not rounded up, so 612 pt at 150 dpi stays 1275 px.
/// At least 1; saturates instead of overflowing.
pub fn device_pixels(pt: f32, scale: f32) -> u32 {
    let px = pt * scale - 0.01;
    if px.is_finite() { px.ceil().max(1.0) as u32 } else { 1 }
}

/// The scale a tile request renders at: clamped to what a tile accepts (`0.01..=400`), or 1.0
/// for a NaN scale. The surface cache key, the fit probe, the whole-page surface and the tiles
/// all use this one value, so a cached surface is always the scale its tiles are cut from.
fn tile_scale(scale: f32) -> f32 {
    let clamped = scale.clamp(0.01, 400.0);
    if clamped.is_nan() { 1.0 } else { clamped }
}

/// Render one page with a caller-owned parser and cache. Panics inside the renderer are caught
/// and reported as `Err((message, panicked))`.
type Output = (u32, u32, Pixels, Option<Arc<crate::text::PageText>>);

fn render_page<'a>(
    pdf: &'a Pdf,
    cache: &RenderCache<'a>,
    settings: &InterpreterSettings,
    config: &RenderConfig,
    req: RenderRequest,
) -> Result<Output, (String, bool)> {
    // Print previews share the viewer pool, but must use the output font policy and the layers
    // as they print (`print_layers`). Keep the caller's cancellation/warning hooks and annotation
    // settings, except what a document's scripts show while it is read (`annotations`,
    // `appearances`), which never prints. A fresh cache is essential: hayro keys cached fonts by PDF dictionary, not by the
    // font resolver, so the viewer cache could supply an installed face even after changing the
    // resolver (and a cached missing font from print preview could blank the viewer on switching
    // back); nothing drawn with the viewer's layers is reused either.
    let print_settings;
    let print_cache;
    let print = req.tag & PRINT_TAG != 0;
    let print_layers = config.print_layers.as_ref().filter(|_| print);
    let live = !settings.annotation_overrides.is_empty() || !settings.appearance_overrides.is_empty();
    let (settings, cache) = if print && (config.system_fonts || print_layers.is_some() || live) {
        print_settings = InterpreterSettings {
            font_resolver: RenderConfig { system_fonts: false, ..config.clone() }.settings().font_resolver,
            ocg_overrides: print_layers.cloned().unwrap_or_else(|| settings.ocg_overrides.clone()),
            annotation_overrides: Arc::default(),
            appearance_overrides: Arc::default(),
            ..settings.clone()
        };
        print_cache = RenderCache::new();
        (&print_settings, &print_cache)
    } else {
        (settings, cache)
    };
    let reading = request_reading(config, &req);
    if req.kind == RequestKind::Text {
        return match catch_unwind(AssertUnwindSafe(|| {
            crate::text::extract_page_filtered(pdf, req.page, settings, crate::text::TextFilter::default())
        })) {
            Ok(Ok(t)) => Ok((0, 0, Pixels::default(), Some(Arc::new(t)))),
            // A page the extractor refused (too many glyphs, mixed replacement text) reports its
            // own reason instead of reading as a page that doesn't exist.
            Ok(Err(e)) => Err((e, false)),
            Err(panic) => Err((format!("text extraction crashed on page {}: {}", req.page.saturating_add(1), panic_message(&panic)), true)),
        };
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let pages = pdf.pages();
        let page = pages.get(req.page).ok_or_else(|| (format!("page {} does not exist", req.page.saturating_add(1)), false))?;
        let (w, h) = page.render_dimensions();
        if !(w.is_finite() && h.is_finite()) || w < 0.5 || h < 0.5 {
            return Err((format!("page {} has an empty or invalid page box ({w}×{h} pt)", req.page.saturating_add(1)), false));
        }
        // Reading colours: the page clears to the setting's background, and solid text and
        // line-art paints are remapped (images and patterns never are). Off renders as before.
        let (background, color_replacement) = match reading.params {
            Some(p) => ([p.background[0], p.background[1], p.background[2], 255], Some(shared_raster::ColorReplacement::from(p))),
            None => ([255; 4], None),
        };
        let background = if config.transparent { [0; 4] } else { background };
        let options = match req.tile {
            // Tiles are bounded by construction, so the page itself may be arbitrarily large.
            Some(t) => {
                let scale = tile_scale(req.scale);
                let (tw, th) = (t.w.clamp(1, 4096), t.h.clamp(1, 4096));
                RasterOptions {
                    scale: [scale, scale],
                    size: Some([tw, th]),
                    offset: [t.x as f32, t.y as f32],
                    background,
                    color_replacement,
                    ..Default::default()
                }
            }
            None => {
                let scale = effective_scale(w, h, req.scale);
                if config.reject_oversize && (!(req.scale.is_finite() && req.scale > 0.0) || req.scale > scale) {
                    return Err((
                        format!(
                            "requested page {} raster scale {req_scale} exceeds renderer limits (maximum scale {scale})",
                            req.page.saturating_add(1),
                            req_scale = req.scale
                        ),
                        false,
                    ));
                }
                // hayro floors the size when none is given, losing the partial edge pixels. The
                // scale keeps each side within MAX_SIDE (give or take float noise), so it fits u32.
                let side = |pt: f32| device_pixels(pt, scale).min(MAX_SIDE as u32);
                RasterOptions {
                    scale: [scale, scale],
                    size: Some([side(w), side(h)]),
                    offset: [0.0, 0.0],
                    background,
                    color_replacement,
                    ..Default::default()
                }
            }
        };
        // Rendered straight into a buffer of whole pixels, which the GUI takes over as is.
        let [w, h] = shared_raster::dimensions(page, &options).map_err(|error| match error {
            shared_raster::Error::OutputLimit => {
                let [rw, rh] = options.size.unwrap_or([0, 0]);
                (format!("page {} raster size {rw}x{rh} exceeds renderer pixel limit", req.page.saturating_add(1)), false)
            }
            other => (other.to_string(), false),
        })?;
        let (pw, ph) = (
            usize::try_from(w).map_err(|_| (format!("page {} is too large to render", req.page.saturating_add(1)), false))?,
            usize::try_from(h).map_err(|_| (format!("page {} is too large to render", req.page.saturating_add(1)), false))?,
        );
        let mut pixels = Pixels::zeroed(pw, ph).ok_or_else(|| (format!("page {} is too large to render", req.page.saturating_add(1)), false))?;
        // Previews render at low detail (tiny images are skipped); finals always draw all.
        let mut preview_settings = settings.clone();
        preview_settings.preview = req.preview;
        // A print preview shows what prints, and printing is not the View event.
        preview_settings.view_auto_state &= req.tag & PRINT_TAG == 0;
        shared_raster::render_into(page, cache, &preview_settings, &options, pixels.bytes_mut()).map_err(|error| match error {
            shared_raster::Error::BackendPanic => (format!("renderer crashed on page {}", req.page.saturating_add(1)), true),
            other => (other.to_string(), false),
        })?;
        Ok((w, h, pixels, None))
    }));
    match result {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e),
        Err(panic) => Err((format!("renderer crashed on page {}: {}", req.page.saturating_add(1), panic_message(&panic)), true)),
    }
}

/// A whole page rendered at one scale, kept by a worker so the next tile of that page copies
/// pixels instead of interpreting the page again. Small enough to be worth its memory.
struct Surface {
    key: SurfaceKey,
    width: u32,
    height: u32,
    pixels: Pixels,
}

/// What a surface is kept by: its page, and the kind of rendering it holds. Not the request's
/// tag beyond its print bit: two tags rendering the same page the same way share pixels.
type SurfaceKey = (usize, u32, bool, bool);

/// Largest whole-page surface cached per worker (16 MB). A tiled page is usually much larger;
/// those keep the ordinary per-tile path.
const MAX_SURFACE_PIXELS: u64 = 4_000_000;
/// Whole-page surfaces kept per worker (or by [`PageRenderer`]): the canvas alternates between
/// a few pages and scales, and one slot re-rendered the whole page on every alternation. The
/// pixel budget still bounds the cache, whatever arrives.
const MAX_SURFACES: usize = 2;
/// How many keys a [`SurfaceCache`] remembers tile requests for. A forgotten count only delays
/// building a surface.
const MAX_TILE_KEYS: usize = 32;

/// Tile requests of one page and scale before its whole-page surface is rendered. Each tile
/// render interprets the page again, so one surface answers every later tile as a copy; but a
/// single tiny tile of a large page must never cost a full-page render — the render would cost
/// far more than the tile. [`SurfaceCache::worth_building`] builds at once for a tile covering
/// a quarter of the page: the full render then costs about what four such tiles cost anyway.
const SURFACE_PAYBACK_TILES: u32 = 2;

/// Whole-page surfaces kept by one worker (or by [`PageRenderer`]), most recently used first,
/// and the tile requests seen for pages no surface is kept for yet.
struct SurfaceCache {
    surfaces: Vec<Surface>,
    tile_hits: Vec<(SurfaceKey, u32)>,
}

impl SurfaceCache {
    fn new() -> Self {
        Self { surfaces: Vec::new(), tile_hits: Vec::new() }
    }

    /// The tile copied out of the cached surface for `key`, when one holds it. The surface
    /// becomes the most recently used.
    fn copy(&mut self, key: SurfaceKey, tile: Tile) -> Option<Output> {
        let at = self.surfaces.iter().position(|s| s.key == key)?;
        let out = tile_from_surface(&self.surfaces[at], tile)?;
        let used = self.surfaces.remove(at);
        self.surfaces.insert(0, used);
        Some(out)
    }

    /// Whether this tile should be answered by rendering the whole page once for `key` rather
    /// than as its own render: when the tile already covers a quarter of the page (the full
    /// render costs about what four such tiles cost), or from the second tile request of the
    /// same page and scale (one surface answers that page's tiles from then on).
    fn worth_building(&mut self, key: SurfaceKey, tile: Tile, page_pixels: u64) -> bool {
        if self.surfaces.iter().any(|s| s.key == key) {
            // Already built: the copy above failed for want of memory, and rendering the page
            // again would fail the same way.
            return false;
        }
        let hits = match self.tile_hits.iter_mut().find(|(k, _)| *k == key) {
            Some((_, n)) => {
                *n = n.saturating_add(1);
                *n
            }
            None => {
                if self.tile_hits.len() >= MAX_TILE_KEYS {
                    self.tile_hits.remove(0);
                }
                self.tile_hits.push((key, 1));
                1
            }
        };
        let tile_pixels = u64::from(tile.w.clamp(1, 4096)) * u64::from(tile.h.clamp(1, 4096));
        tile_pixels * 4 >= page_pixels || hits >= SURFACE_PAYBACK_TILES
    }

    /// Keep the whole page rendered for `key`, most recently used first, within [`MAX_SURFACES`]
    /// surfaces and [`MAX_SURFACE_PIXELS`] pixels together.
    fn insert(&mut self, key: SurfaceKey, width: u32, height: u32, pixels: Pixels) {
        self.surfaces.retain(|s| s.key != key);
        self.surfaces.insert(0, Surface { key, width, height, pixels });
        while self.surfaces.len() > 1
            && (self.surfaces.len() > MAX_SURFACES
                || self.surfaces.iter().map(|s| u64::from(s.width) * u64::from(s.height)).sum::<u64>() > MAX_SURFACE_PIXELS)
        {
            self.surfaces.pop();
        }
    }
}

fn tile_from_surface(surface: &Surface, tile: Tile) -> Option<Output> {
    let (tw, th) = (tile.w.clamp(1, 4096), tile.h.clamp(1, 4096));
    let mut pixels = Pixels::zeroed(tw as usize, th as usize)?;
    let src = &*surface.pixels;
    let dst = pixels.bytes_mut();
    let (src_w, src_h) = (surface.width as usize, surface.height as usize);
    let (tx, ty) = (tile.x as usize, tile.y as usize);
    // Row-wise contiguous copies, one per row rather than one per pixel. Columns the tile
    // hangs past the page's right edge stay zeroed, as do rows past its bottom.
    let cols = src_w.saturating_sub(tx).min(tw as usize);
    for row in 0..th as usize {
        // Checked: a hostile tile origin can be any u32, and `* 4` overflowed a 32-bit usize.
        let Some(sy) = ty.checked_add(row).filter(|sy| *sy < src_h) else { break };
        let Some(si) = sy.checked_mul(src_w).and_then(|v| v.checked_add(tx)).and_then(|v| v.checked_mul(4)) else { break };
        let Some(end) = si.checked_add(cols * 4) else { break };
        let di = row * tw as usize * 4;
        if let (Some(s), Some(d)) = (src.get(si..end), dst.get_mut(di..di + cols * 4)) {
            d.copy_from_slice(s);
        }
    }
    Some((tw, th, pixels, None))
}

/// Render a tile, reusing a whole-page surface when one is already cached (or is worth
/// rendering once for the tiles to come). Falls back to the ordinary tile path for pages
/// beyond [`MAX_SURFACE_PIXELS`].
fn render_with_surface<'a>(
    pdf: &'a Pdf,
    cache: &RenderCache<'a>,
    settings: &InterpreterSettings,
    config: &RenderConfig,
    req: RenderRequest,
    surfaces: &mut SurfaceCache,
) -> Result<Output, (String, bool)> {
    let Some(tile) = req.tile.filter(|_| req.kind == RequestKind::Pixels) else {
        return render_page(pdf, cache, settings, config, req);
    };
    // One normalized scale for the key, the probe, the surface and the tiles.
    let scale = tile_scale(req.scale);
    let req = RenderRequest { scale, ..req };
    let key = (req.page, scale.to_bits(), req.preview, req.tag & PRINT_TAG != 0);
    if let Some(out) = surfaces.copy(key, tile) {
        return Ok(out);
    }
    // Tiles are bounded by construction, so the page itself may be arbitrarily large; only one
    // within `MAX_SURFACE_PIXELS` (and the renderer's side caps) becomes a surface. The page
    // model is read inside `catch_unwind`, as in `render_page`: a hostile file must not panic here.
    let probe = catch_unwind(AssertUnwindSafe(|| {
        pdf.pages().get(req.page).map_or((false, 0), |page| {
            let (w, h) = page.render_dimensions();
            let fw = device_pixels(w, scale);
            let fh = device_pixels(h, scale);
            let pixels = u64::from(fw) * u64::from(fh);
            // The full-page render scales by `effective_scale`; the surface is only usable for
            // the tiles when that is exactly the tiles' scale.
            let fits = effective_scale(w, h, scale) == scale && fw <= MAX_SIDE as u32 && fh <= MAX_SIDE as u32 && pixels <= MAX_SURFACE_PIXELS;
            (fits, pixels)
        })
    }));
    let (fits, page_pixels) = probe.unwrap_or((false, 0));
    if fits && surfaces.worth_building(key, tile, page_pixels) {
        let full = RenderRequest { tile: None, ..req };
        if let Ok((w, h, pixels, None)) = render_page(pdf, cache, settings, config, full) {
            surfaces.insert(key, w, h, pixels);
            if let Some(out) = surfaces.copy(key, tile) {
                return Ok(out);
            }
        }
    }
    render_page(pdf, cache, settings, config, req)
}

fn finish(req: RenderRequest, start: Stopwatch, r: Result<Output, (String, bool)>, warnings: Vec<RenderWarning>) -> RenderedPage {
    let millis = start.millis();
    match r {
        Ok((width, height, rgba, text)) => RenderedPage { request: req, width, height, rgba, error: None, text, warnings, millis },
        Err((e, _)) => RenderedPage { request: req, width: 0, height: 0, rgba: Pixels::default(), error: Some(e), text: None, warnings, millis },
    }
}

fn warning_settings(settings: &InterpreterSettings, warnings: Arc<Mutex<Vec<RenderWarning>>>) -> InterpreterSettings {
    let target = warnings.clone();
    let extended_target = warnings;
    InterpreterSettings {
        warning_sink: Arc::new(move |warning| {
            // Nested forms, Type 3 glyphs and patterns are interpreted again and each reports the
            // exhausted budget: each warning is recorded once per page.
            let warning = match warning {
                InterpreterWarning::ContentTruncated => RenderWarning::ContentTruncated,
                InterpreterWarning::UnsupportedFont | InterpreterWarning::ImageDecodeFailure => return,
            };
            let mut warnings = lock(&target);
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }),
        extended_warning_sink: Arc::new(move |warning| {
            // Colours that fell back, malformed indexed colour spaces, and Type 3 fonts without
            // `/Widths`: each warning is recorded once per page.
            let warning = match warning {
                ExtendedWarning::ColorFallback => RenderWarning::ColourFallback,
                ExtendedWarning::MalformedIndexedImage => RenderWarning::MalformedIndexedImage,
                ExtendedWarning::Type3WidthsMissing => RenderWarning::Type3WidthsMissing,
            };
            let mut warnings = lock(&extended_target);
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }),
        ..settings.clone()
    }
}

fn take_warnings(warnings: &Mutex<Vec<RenderWarning>>) -> Vec<RenderWarning> {
    std::mem::take(&mut *lock(warnings))
}

/// A single-threaded renderer over one parsed document (used by the CLI and tests).
pub struct PageRenderer {
    bytes: Arc<Vec<u8>>,
    config: RenderConfig,
    pdf: Option<Pdf>,
    settings: InterpreterSettings,
    stats: RenderStats,
    surfaces: SurfaceCache,
}

impl PageRenderer {
    pub fn new(bytes: Arc<Vec<u8>>, config: RenderConfig) -> Self {
        let pdf = parse(&bytes, config.password.as_deref());
        let settings = config.settings();
        Self { bytes, config, pdf, settings, stats: RenderStats { parser_builds: 1, ..RenderStats::default() }, surfaces: SurfaceCache::new() }
    }

    pub fn page_count(&self) -> usize {
        self.pdf.as_ref().map(|p| p.pages().len()).unwrap_or(0)
    }

    /// Snapshot the work counters collected by this renderer.
    pub fn stats(&self) -> RenderStats {
        self.stats
    }

    /// Extract one page for statistics, with semantic exclusions. Never rasterizes or panics.
    pub fn filtered_text(&mut self, page: usize, filter: crate::text::TextFilter) -> Result<crate::PageText, String> {
        let pdf = self.pdf.as_ref().ok_or("the document could not be parsed")?;
        self.stats.text_interpretations = self.stats.text_interpretations.saturating_add(1);
        catch_unwind(AssertUnwindSafe(|| crate::text::extract_page_filtered(pdf, page, &self.settings, filter)))
            .map_err(|e| format!("text extraction failed: {}", panic_message(&e)))?
    }

    /// Render one page. Never panics.
    pub fn render(&mut self, req: RenderRequest) -> RenderedPage {
        let start = Stopwatch::start();
        if self.pdf.is_some() {
            self.stats.render_requests += 1;
            if req.tile.is_some() {
                self.stats.tile_requests += 1;
            }
            match req.kind {
                RequestKind::Pixels => {
                    self.stats.page_interpretations += 1;
                    self.stats.rasterizations += 1;
                }
                RequestKind::Text => self.stats.text_interpretations += 1,
            }
        }
        let Some(pdf) = self.pdf.as_ref() else {
            return finish(req, start, Err(("the document could not be parsed".into(), false)), Vec::new());
        };
        let cache = RenderCache::new();
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let settings = warning_settings(&self.settings, warnings.clone());
        let r = render_with_surface(pdf, &cache, &settings, &self.config, req, &mut self.surfaces);
        let warnings = take_warnings(&warnings);
        if matches!(r, Err((_, true))) {
            self.pdf = parse(&self.bytes, self.config.password.as_deref());
            self.surfaces = SurfaceCache::new();
            self.stats.parser_builds += 1;
        }
        finish(req, start, r, warnings)
    }
}

fn parse(bytes: &Arc<Vec<u8>>, password: Option<&str>) -> Option<Pdf> {
    crate::backend::open(bytes.clone(), password).ok()
}

pub(crate) fn panic_message(p: &Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<&str>().map(ToString::to_string).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "unknown panic".into())
}

#[cfg(test)]
mod tests;

/// The fork's own hardening, whose checks ran in this file's former inline `mod tests`
/// (their names unchanged): whole-page surfaces answer the tiles of a tiled page, capped at two
/// surfaces and [`MAX_SURFACE_PIXELS`] pixels together; and
/// [`RenderPool::replace_bytes`] swaps a pool's document under its running workers. Upstream's
/// tests moved to [`tests`]; these cover only what this fork keeps.
#[cfg(test)]
mod hardening_tests {
    use super::*;

    const ONE_PAGE: &[u8] = b"%PDF-1.4
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 100 50] /Contents 4 0 R >> endobj
4 0 obj << /Length 35 >> stream
0 0 1 rg 10 10 30 20 re f
endstream endobj
trailer << /Root 1 0 R >>
%%EOF";

    const ONE_PAGE_TWICE: &[u8] = b"%PDF-1.4
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >> endobj
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 100 50] /Contents 4 0 R >> endobj
4 0 obj << /Length 35 >> stream
0 0 1 rg 10 10 30 20 re f
endstream endobj
5 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 100 50] /Contents 4 0 R >> endobj
trailer << /Root 1 0 R >>
%%EOF";

    /// One tiny tile of a page is rendered on its own: rendering the whole page for it would
    /// cost far more than the tile. But tiles a page is actually read in (the second of the
    /// same page and scale) buy one whole-page surface, which the rest copy out of. Every tile
    /// is exactly its part of the full render either way.
    #[test]
    fn repeated_tiles_share_one_surface_but_one_tiny_tile_does_not_buy_one() {
        let mut r = PageRenderer::new(Arc::new(ONE_PAGE.to_vec()), RenderConfig::default());
        let full = r.render(RenderRequest { page: 0, kind: RequestKind::Pixels, tile: None, scale: 2.0, tag: 0, ..Default::default() });
        assert!(full.error.is_none(), "{:?}", full.error);
        let tiles = [Tile { x: 30, y: 40, w: 50, h: 30 }, Tile { x: 0, y: 0, w: 40, h: 20 }, Tile { x: 120, y: 60, w: 40, h: 30 }];
        let mut outs = Vec::new();
        for (i, tile) in tiles.iter().enumerate() {
            let part = r.render(RenderRequest { page: 0, kind: RequestKind::Pixels, tile: Some(*tile), scale: 2.0, tag: 0, ..Default::default() });
            assert!(part.error.is_none(), "{:?}", part.error);
            if i == 0 {
                assert!(r.surfaces.surfaces.is_empty(), "one tiny tile never renders the whole page for it");
            } else {
                assert_eq!(r.surfaces.surfaces.len(), 1, "one surface serves the page's tiles");
            }
            outs.push(part);
        }
        for (tile, part) in tiles.iter().zip(&outs) {
            assert_eq!((part.width, part.height), (tile.w, tile.h));
            for y in 0..tile.h {
                for x in 0..tile.w {
                    let a = &full.rgba[((((tile.y + y) * full.width) + tile.x + x) * 4) as usize..][..4];
                    let b = &part.rgba[((y * tile.w + x) * 4) as usize..][..4];
                    assert_eq!(a, b, "pixel {x},{y} of {tile:?}");
                }
            }
        }
    }

    /// The surface cache keeps the pages being read in (two at most, 16 MB together) and drops
    /// the one least recently used: alternating tiles of two pages never re-render for the
    /// other one's sake.
    #[test]
    fn the_surface_cache_keeps_two_pages_and_drops_the_least_recently_used() {
        let mut r = PageRenderer::new(Arc::new(ONE_PAGE_TWICE.to_vec()), RenderConfig::default());
        let tile = Tile { x: 0, y: 0, w: 40, h: 20 };
        let req = |page: usize, scale: f32| RenderRequest { page, kind: RequestKind::Pixels, tile: Some(tile), scale, tag: 0, ..Default::default() };
        for _ in 0..2 {
            for (page, scale) in [(0, 2.0), (1, 2.0)] {
                let out = r.render(req(page, scale));
                assert!(out.error.is_none(), "{:?}", out.error);
            }
        }
        assert_eq!(r.surfaces.surfaces.len(), 2, "both pages' surfaces are kept");
        // A third key (page 0 at another scale) builds its surface too and drops the least
        // recently used: page 0's at scale 2.0, which page 1's look pushed back.
        for _ in 0..2 {
            let out = r.render(req(0, 1.5));
            assert!(out.error.is_none(), "{:?}", out.error);
        }
        let keys: Vec<SurfaceKey> = r.surfaces.surfaces.iter().map(|s| s.key).collect();
        assert_eq!(keys.len(), 2, "the cache stays at two surfaces");
        assert!(keys.contains(&(0, 1.5f32.to_bits(), false, false)), "{keys:?}");
        assert!(keys.contains(&(1, 2.0f32.to_bits(), false, false)), "{keys:?}");
        assert!(!keys.contains(&(0, 2.0f32.to_bits(), false, false)), "{keys:?}");
        let pixels: u64 = r.surfaces.surfaces.iter().map(|s| u64::from(s.width) * u64::from(s.height)).sum();
        assert!(pixels <= MAX_SURFACE_PIXELS, "{pixels} pixels of surfaces");
    }

    /// `tile_from_surface` copies whole rows with one `copy_from_slice` each: a tile inside the
    /// page matches a per-pixel copy, and columns hanging past the page's right edge and rows
    /// past its bottom stay zeroed — as does a tile entirely outside. The row slices are still
    /// bounds-checked (`get`/`get_mut`), so a hostile page's dimensions cannot panic here.
    #[test]
    fn tile_from_surface_copies_rows_and_zeroes_off_page_edges() {
        // A 4×3 page whose pixel (x, y) holds the bytes (x+1, y+1, 7, 255): every pixel unique.
        let page_bytes: Vec<u8> = (0..3usize).flat_map(|y| (0..4usize).flat_map(move |x| [x as u8 + 1, y as u8 + 1, 7, 255])).collect();
        let words: Vec<u32> = page_bytes.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
        let surface = Surface { key: (0, 0, false, false), width: 4, height: 3, pixels: Pixels::from(words) };
        fn pixel(bytes: &[u8], x: usize, y: usize) -> &[u8] {
            &bytes[(y * 4 + x) * 4..][..4]
        }

        // Fully inside the page: an exact copy, pixel for pixel, of the tile's source rows.
        let tile = Tile { x: 1, y: 1, w: 2, h: 2 };
        let (tw, th, out, text) = tile_from_surface(&surface, tile).expect("a 2×2 tile always fits");
        assert_eq!((tw, th), (2, 2));
        assert!(text.is_none());
        for y in 0..2usize {
            for x in 0..2usize {
                assert_eq!(&out[(y * 2 + x) * 4..][..4], pixel(&page_bytes, x + 1, y + 1), "pixel {x},{y}");
            }
        }

        // Hanging past the page's right and bottom edges: only the on-page part is copied.
        let tile = Tile { x: 3, y: 2, w: 4, h: 4 };
        let (_, _, out, _) = tile_from_surface(&surface, tile).expect("a bounded tile always fits");
        for y in 0..4usize {
            for x in 0..4usize {
                if x == 0 && y == 0 {
                    assert_eq!(&out[(y * 4 + x) * 4..][..4], pixel(&page_bytes, 3, 2), "the on-page pixel is copied");
                } else {
                    assert_eq!(&out[(y * 4 + x) * 4..][..4], &[0, 0, 0, 0], "pixel {x},{y} is off the page");
                }
            }
        }

        // Entirely outside the page: nothing to copy.
        let tile = Tile { x: 9, y: 9, w: 2, h: 2 };
        let (_, _, out, _) = tile_from_surface(&surface, tile).expect("a bounded tile always fits");
        assert!(out.iter().all(|&b| b == 0), "a tile past the page's bottom right corner is all zeroes");
    }

    /// Poll one pool until it answers (a loaded CI machine runs many render tests at once).
    #[cfg(not(target_arch = "wasm32"))]
    fn receive_before_deadline(pool: &RenderPool) -> RenderedPage {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if let Some(page) = pool.try_recv() {
                return page;
            }
            assert!(std::time::Instant::now() < deadline, "no worker result");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// [`RenderPool::replace_bytes`] swaps the document under a running pool: the next request
    /// parses the new source on the pool's existing workers instead of a fresh pool.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn replacing_pool_bytes_reuses_its_workers() {
        let make = |word: &str| {
            let body = format!("BT /F1 12 Tf 20 70 Td ({word}) Tj ET\n");
            let pdf = format!(
                "%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >> endobj\n4 0 obj << /Length {} >> stream\n{body}endstream endobj\n5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\ntrailer << /Root 1 0 R >>\n%%EOF",
                body.len()
            );
            Arc::new(pdf.into_bytes())
        };
        let req = |tag| RenderRequest { page: 0, kind: RequestKind::Text, tile: None, scale: 1.0, tag, ..Default::default() };
        let pool = RenderPool::new(make("Hello"), 1, RenderConfig::default());
        pool.set_queue(vec![req(1)]);
        let first = receive_before_deadline(&pool);
        assert!(first.text.as_ref().is_some_and(|t| t.plain_text().contains("Hello")));
        let workers = lock(&pool.shared.busy).len();
        pool.replace_bytes(make("World"), RenderConfig::default());
        pool.set_queue(vec![req(2)]);
        let second = receive_before_deadline(&pool);
        assert!(second.text.as_ref().is_some_and(|t| t.plain_text().contains("World")), "new source was parsed");
        assert_eq!(lock(&pool.shared.busy).len(), workers, "the pool kept its worker");
    }
}
