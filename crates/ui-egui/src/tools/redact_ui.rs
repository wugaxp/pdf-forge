//! Redact a PDF (execution plan M8.5–M8.6): mark text and areas with the Redact tool (drag across
//! text to mark it, drag elsewhere to mark a box), mark whole pages, find text or patterns and
//! mark every match, set the default box colour and overlay text, and apply all marks (with a
//! confirmation, as Acrobat asks) or clear them.

use pdfcraft_engine::{Edit, NewAnnotation, REDACTION_CODE_SETS, RedactPattern, RedactionCodeSet, Rgb, Shape, Style, rect_quad};

use crate::PdfCraftApp;

pub(crate) mod dialogs;
pub(crate) mod tool;

/// At most this many pages a redaction search may read on the UI thread (tests and wasm run
/// inline whatever the count). Counting pages, not bytes: a tiny file can hold hundreds of them.
const INLINE_SCAN_PAGES: usize = 8;
/// How long an inline scan may hold the frame before it hands the search to a worker thread.
/// A page count is only an estimate; this is what actually keeps the window responsive.
const INLINE_SCAN_BUDGET: std::time::Duration = std::time::Duration::from_millis(50);
/// Most marks one search adds: a broad word or pattern on a large document is held to a bounded
/// edit, and the rest of the matches are left unmarked and said to be.
const MAX_SEARCH_MARKS: usize = 5_000;

/// What one redaction search found: the marks to add, whether the scan finished within its
/// frame budget, and whether it stopped at [`MAX_SEARCH_MARKS`] with matches left unmarked.
struct SearchHits {
    edits: Vec<Edit>,
    finished: bool,
    truncated: bool,
}

/// A redaction search scanning a large document off the UI thread.
pub(crate) struct RedactSearchJob {
    rx: std::sync::mpsc::Receiver<Result<SearchHits, String>>,
    doc: pdfcraft_engine::DocId,
    bytes: std::sync::Arc<Vec<u8>>,
    /// The document's edit generation when the scan started: marks read from an older document
    /// would land on text that has moved.
    generation: u64,
}

/// Whether a finished scan still describes `doc` as it is now (see [`RedactSearchJob`]).
fn scan_is_current(job: &RedactSearchJob, doc: &pdfcraft_engine::Document) -> bool {
    doc.edit_generation() == job.generation && std::sync::Arc::ptr_eq(&doc.bytes, &job.bytes)
}

/// Everything a redaction search needs, captured so a large document can scan on a thread.
struct RedactScan {
    bytes: std::sync::Arc<Vec<u8>>,
    password: Option<String>,
    pages: Vec<pdfcraft_render::PageInfo>,
    needles: Vec<String>,
    mode: SearchMode,
    pattern: RedactPattern,
    case_sensitive: bool,
    whole_words: bool,
    prefs: RedactPrefs,
    author: String,
}

/// Read every page's text and build the marks for the search draft. An inline scan passes its
/// frame `deadline`: when it runs out, the scan stops with `finished: false` and the partial
/// marks are dropped, so slow pages cannot hold the UI thread (the caller then scans on a worker
/// thread). Past [`MAX_SEARCH_MARKS`] matches the scan stops and says it was cut short.
fn find_redact_edits(scan: &RedactScan, deadline: Option<std::time::Instant>) -> SearchHits {
    let RedactScan { bytes, password, pages, needles, mode, pattern, case_sensitive, whole_words, prefs, author } = scan;
    let config = pdfcraft_render::RenderConfig { password: password.as_deref().map(std::sync::Arc::from), ..Default::default() };
    let mut r = pdfcraft_render::PageRenderer::new(bytes.clone(), config);
    let mut edits = Vec::new();
    let mut truncated = false;
    for (page, page_info) in pages.iter().enumerate() {
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            return SearchHits { edits: Vec::new(), finished: false, truncated: false };
        }
        let remaining = MAX_SEARCH_MARKS.saturating_sub(edits.len());
        if remaining == 0 {
            truncated = true;
            break;
        }
        let out = r.render(pdfcraft_render::RenderRequest { page, kind: pdfcraft_render::RequestKind::Text, scale: 1.0, ..Default::default() });
        let Some(text) = out.text else { continue };
        // One match past the room left tells whether the search was cut short.
        let mut hits: Vec<std::ops::Range<usize>> = match mode {
            SearchMode::Patterns => text.find_with(|c| pdfcraft_engine::find_pattern(*pattern, c)),
            _ => {
                let mut found = Vec::new();
                for w in needles {
                    if found.len() > remaining {
                        break;
                    }
                    let left = remaining.saturating_sub(found.len()).saturating_add(1);
                    found.extend(text.find_opts_limited(w, *case_sensitive, *whole_words, left));
                }
                found
            }
        };
        if hits.len() > remaining {
            hits.truncate(remaining);
            truncated = true;
        }
        for h in hits {
            let quads: Vec<[f64; 8]> = text.line_rects(h).into_iter().map(|r| page_info.view_rect_to_quad(r)).collect();
            if !quads.is_empty() {
                edits.push(prefs.mark(page, quads, author));
            }
        }
        if truncated {
            break;
        }
    }
    SearchHits { edits, finished: true, truncated }
}

/// Redaction Tool Properties: what new marks look like once applied.
#[derive(Clone, Debug, PartialEq)]
pub struct RedactPrefs {
    /// Box colour (`None` = no box, the content just disappears).
    pub fill: Option<Rgb>,
    pub use_overlay: bool,
    pub overlay: String,
    /// The overlay text is the picked redaction codes instead of `overlay`.
    pub use_code: bool,
    pub code_set: RedactionCodeSet,
    pub codes: Vec<&'static str>,
    /// Overlay text font, size (0 = auto), colour, alignment and repetition.
    pub look: pdfcraft_engine::OverlayLook,
    /// How an unapplied mark looks on the page: its outline colour (`/C`), the fill shown while
    /// the pointer is over it (a preference, not written to the file) and its opacity (`/CA`).
    pub outline: Rgb,
    pub hover_fill: Rgb,
    pub opacity: f64,
    /// "Make properties default": OK also keeps these values for the next run. Off, they last
    /// for this run only and the saved defaults stay what they were.
    pub remember: bool,
}

impl Default for RedactPrefs {
    fn default() -> Self {
        Self {
            fill: Some([0.0, 0.0, 0.0]),
            use_overlay: false,
            overlay: String::new(),
            use_code: false,
            // Infallible: a non-empty constant array.
            code_set: REDACTION_CODE_SETS[0],
            codes: Vec::new(),
            look: Default::default(),
            outline: [0.89, 0.13, 0.13],
            hover_fill: [0.89, 0.13, 0.13],
            opacity: 1.0,
            remember: true,
        }
    }
}

impl RedactPrefs {
    pub fn overlay_text(&self) -> String {
        match (self.use_overlay, self.use_code) {
            (false, _) => String::new(),
            (true, false) => self.overlay.clone(),
            // `codes` only ever holds codes of `code_set`, so this can't fail.
            (true, true) => self.code_set.overlay(&self.codes).unwrap_or_default(),
        }
    }

    pub fn mark(&self, page: usize, quads: Vec<[f64; 8]>, author: &str) -> Edit {
        let shape = Shape::Redact { quads, overlay: self.overlay_text(), look: self.look };
        let mut style = Style::default_for(&shape);
        style.fill = self.fill;
        style.color = self.outline;
        style.opacity = self.opacity.clamp(0.0, 1.0);
        Edit::AddAnnotation(NewAnnotation { page, shape, style, contents: String::new(), author: author.to_string() })
    }

    /// The settings as saved between runs (`"redact_prefs"` in the settings file): the values
    /// the dialog's last OK with "Make properties default" ticked left.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "fill": self.fill,
            "use_overlay": self.use_overlay,
            "overlay": self.overlay,
            "use_code": self.use_code,
            "code_set": self.code_set.id,
            "codes": self.codes,
            "font": self.look.font.resource(),
            "size": self.look.size,
            "color": self.look.color,
            "align": self.look.align,
            "repeat": self.look.repeat,
            "outline": self.outline,
            "hover_fill": self.hover_fill,
            "opacity": self.opacity,
        })
    }

    /// Settings are untrusted: each value is taken only when it reads as what it should be;
    /// anything else keeps the default. `None` when nothing was saved.
    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        if !v.is_object() {
            return None;
        }
        let rgb = |x: &serde_json::Value| -> Option<Rgb> {
            let a = x.as_array()?;
            if a.len() != 3 {
                return None;
            }
            let mut out = [0.0f64; 3];
            for (slot, n) in out.iter_mut().zip(a) {
                *slot = n.as_f64().filter(|n| (0.0..=1.0).contains(n))?;
            }
            Some(out)
        };
        let mut d = Self::default();
        // `"fill": null` is a saved "no colour"; a missing or malformed fill keeps the default.
        match v.get("fill") {
            Some(serde_json::Value::Null) => d.fill = None,
            Some(x) => {
                if let Some(c) = rgb(x) {
                    d.fill = Some(c);
                }
            }
            None => {}
        }
        if let Some(b) = v["use_overlay"].as_bool() {
            d.use_overlay = b;
        }
        if let Some(t) = v["overlay"].as_str() {
            d.overlay = t.chars().take(1000).collect();
        }
        if let Some(b) = v["use_code"].as_bool() {
            d.use_code = b;
        }
        if let Some(set) = v["code_set"].as_str().and_then(RedactionCodeSet::from_id) {
            d.code_set = set;
        }
        if let Some(codes) = v["codes"].as_array() {
            // Only codes of the saved set, each once, in the set's order.
            d.codes = d.code_set.codes.iter().copied().filter(|c| codes.iter().any(|x| x.as_str() == Some(c))).collect();
        }
        if let Some(f) = v["font"].as_str() {
            d.look.font = pdfcraft_engine::OverlayFont::from_resource(f);
        }
        if let Some(n) = v["size"].as_f64().filter(|n| (0.0..=400.0).contains(n)) {
            d.look.size = n;
        }
        if let Some(c) = rgb(&v["color"]) {
            d.look.color = c;
        }
        if let Some(a) = v["align"].as_u64().filter(|a| *a <= 2) {
            d.look.align = a as u8;
        }
        if let Some(b) = v["repeat"].as_bool() {
            d.look.repeat = b;
        }
        if let Some(c) = rgb(&v["outline"]) {
            d.outline = c;
        }
        if let Some(c) = rgb(&v["hover_fill"]) {
            d.hover_fill = c;
        }
        if let Some(o) = v["opacity"].as_f64().filter(|o| (0.0..=1.0).contains(o)) {
            d.opacity = o;
        }
        Some(d)
    }
}

/// What Find text and redact looks for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchMode {
    #[default]
    Phrase,
    /// Every word or phrase of a list, one per line.
    Words,
    Patterns,
}

/// What the last Find text and redact did, shown in the dialog. A search whose marks were
/// dropped says so: "0 matches" would claim the document was searched and had none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchOutcome {
    /// `n` matches were marked for redaction.
    Marked(usize),
    /// `n` matches were marked for redaction and the search stopped at its mark limit, leaving
    /// later matches unmarked.
    Truncated(usize),
    /// The document changed while the search ran, so its marks were dropped.
    DocumentChanged,
    /// The matches could not be marked (a read-only or certified document, or an edit that failed).
    Failed,
}

/// Find text and redact.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchDraft {
    pub mode: SearchMode,
    pub text: String,
    /// The word list, one word or phrase per line.
    pub words: String,
    pub case_sensitive: bool,
    pub whole_words: bool,
    pub pattern: RedactPattern,
    /// The result of the last search, shown in the dialog.
    pub outcome: Option<SearchOutcome>,
}

impl Default for SearchDraft {
    fn default() -> Self {
        Self {
            mode: SearchMode::Phrase,
            text: String::new(),
            words: String::new(),
            case_sensitive: false,
            whole_words: false,
            pattern: RedactPattern::Phone,
            outcome: None,
        }
    }
}

/// The largest word list file Import list accepts.
pub(crate) const MAX_WORD_LIST_BYTES: usize = 1 << 20;

impl PdfCraftApp {
    /// Mark every match of the search draft on every page. The result is in
    /// [`SearchDraft::outcome`]. A large document scans on a worker thread;
    /// [`Self::poll_redact_search`] adds its marks when they are ready.
    pub fn redact_search(&mut self) {
        // One scan at a time: a second one would drop the first's result while its worker kept
        // reading the whole document.
        if self.redact_search_job.is_some() {
            self.notify_tr("A search is already running");
            return;
        }
        let Some((_, id)) = self.active_ids() else { return };
        let Some(doc) = self.session.get(id) else { return };
        let d = self.redact_search.clone();
        let needles = match d.mode {
            SearchMode::Phrase if !d.text.trim().is_empty() => vec![d.text.clone()],
            SearchMode::Words => pdfcraft_engine::redact_word_list(&d.words),
            SearchMode::Phrase | SearchMode::Patterns => Vec::new(),
        };
        if d.mode != SearchMode::Patterns && needles.is_empty() {
            return;
        }
        let generation = doc.edit_generation();
        let bytes = doc.bytes.clone();
        let scan = RedactScan {
            bytes: bytes.clone(),
            password: doc.password.clone(),
            pages: doc.info.pages.clone(),
            needles,
            mode: d.mode,
            pattern: d.pattern,
            case_sensitive: d.case_sensitive,
            whole_words: d.whole_words,
            prefs: self.redact_prefs.clone(),
            author: self.comment_prefs.author.clone(),
        };
        self.redact_search.outcome = None;
        let job = |rx: std::sync::mpsc::Receiver<Result<SearchHits, String>>| RedactSearchJob { rx, doc: id, bytes: bytes.clone(), generation };
        // The scan reads every page's text. Tests and wasm (no threads) run it now; otherwise only
        // a document of few pages may, and only while the frame's time budget lasts. File size is
        // no guide: a small file can hold hundreds of slow pages, which froze the window.
        let inline = self.run_inline || cfg!(target_arch = "wasm32") || scan.pages.len() <= INLINE_SCAN_PAGES;
        if inline {
            let budget = (!self.run_inline && !cfg!(target_arch = "wasm32")).then_some(std::time::Instant::now() + INLINE_SCAN_BUDGET);
            let hits = find_redact_edits(&scan, budget);
            if hits.finished {
                let (tx, rx) = std::sync::mpsc::channel();
                let _ = tx.send(Ok(hits));
                self.redact_search_job = Some(job(rx));
                self.poll_redact_search();
                return;
            }
            // The pages took longer than the budget: the whole scan goes on off the UI thread.
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let work = move || {
            let hits = find_redact_edits(&scan, None);
            let _ = tx.send(Ok(hits));
        };
        #[cfg(not(target_arch = "wasm32"))]
        if std::thread::Builder::new().name("pdfcraft-redact-search".into()).spawn(work).is_err() {
            self.notify_tr("Could not start the redaction search");
            return;
        }
        #[cfg(target_arch = "wasm32")]
        work();
        self.redact_search_job = Some(job(rx));
        self.notify_tr("Searching for redaction matches…");
    }

    /// Add the marks of a finished redaction search.
    pub(crate) fn poll_redact_search(&mut self) {
        let Some(job) = self.redact_search_job.as_ref() else { return };
        let result = match job.rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                self.wake.wake();
                return;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("the redaction search stopped".to_string()),
        };
        let Some(job) = self.redact_search_job.take() else { return };
        // The marks were read from the document as it was: they are dropped, and said to be,
        // rather than counted as "no matches", once it is not that document any more.
        if !self.session.get(job.doc).is_some_and(|d| scan_is_current(&job, d)) {
            self.redact_search.outcome = Some(SearchOutcome::DocumentChanged);
            return;
        }
        match result {
            Ok(hits) => {
                let n = hits.edits.len();
                let marked = n == 0 || self.apply_edit_in(job.doc, Edit::Batch { label: "Mark for redaction".into(), edits: hits.edits });
                self.redact_search.outcome = Some(match (marked, hits.truncated) {
                    (false, _) => SearchOutcome::Failed,
                    (true, true) => SearchOutcome::Truncated(n),
                    (true, false) => SearchOutcome::Marked(n),
                });
            }
            Err(e) => {
                self.redact_search.outcome = None;
                self.notify(e);
            }
        }
    }

    /// Mark whole `pages` (0-based) with the current redaction properties.
    pub fn redact_pages(&mut self, ctx: &egui::Context, pages: &[usize]) {
        let Some((_, id)) = self.active_ids() else { return };
        let Some(doc) = self.session.get(id) else { return };
        let author = self.comment_prefs.author.clone();
        let edits: Vec<Edit> = pages
            .iter()
            .filter_map(|&p| {
                let c = doc.info.pages.get(p)?.crop;
                Some(self.redact_prefs.mark(p, vec![rect_quad([c[0] as f64, c[1] as f64, c[2] as f64, c[3] as f64])], &author))
            })
            .collect();
        match <[Edit; 1]>::try_from(edits) {
            Ok([one]) => {
                self.apply_edit(ctx, one);
            }
            Err(edits) if edits.is_empty() => {}
            Err(edits) => {
                self.apply_edit(ctx, Edit::Batch { label: "Mark pages for redaction".into(), edits });
            }
        }
    }
}

/// Remove Hidden Information: each category with what was found, checked by default when
/// something was.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HiddenDraft {
    pub found: Vec<(pdfcraft_engine::Hidden, usize, bool)>,
}

impl PdfCraftApp {
    pub fn open_remove_hidden(&mut self) {
        let Some((_, id)) = self.active_ids() else { return };
        let Some(doc) = self.session.get(id) else { return };
        self.hidden_draft = Some(HiddenDraft { found: doc.hidden_info().into_iter().map(|(h, n)| (h, n, n > 0)).collect() });
    }
}

/// The Apply redactions prompt was confirmed: apply every mark, count the step for the
/// `_Redacted` save rules, and say what the removed text left behind.
pub(crate) fn finish_apply(ctx: &egui::Context, app: &mut PdfCraftApp) {
    let marks = app.active_ids().and_then(|(_, id)| app.session.get(id)).map_or(0, |d| d.redaction_marks());
    if !app.apply_edit(ctx, Edit::ApplyRedactions { pages: None }) {
        return;
    }
    if let Some(view) = app.active.and_then(|i| app.views.get_mut(i)) {
        let delivered_undone = view.redactions_applied < view.redactions_downloaded;
        view.redactions_applied = view.redactions_applied.saturating_add(1);
        // A new step clears the redo history, so the undone saved steps can't come back.
        if view.redactions_undone_after_save > 0 || delivered_undone {
            view.redactions_undone_after_save = 0;
            view.saved_redactions_cut_off = true;
        }
    }
    if let Some((_, id)) = app.active_ids() {
        app.renew_recovery(id);
    }
    let applied = if marks == 1 {
        tl!("Applied 1 redaction mark. Save to remove the content from the file.").to_string()
    } else {
        crate::i18n::fmt(tl!("Applied {n} redaction marks. Save to remove the content from the file."), &[("n", &marks.to_string())])
    };
    // Where the removed text is still held that applying leaves as it is, and what
    // became of a PDF/A or PDF/UA claim in the document XMP it removed: said in the
    // same notification, so neither can replace the first sentence.
    let doc = app.active_ids().and_then(|(_, id)| app.session.get(id));
    let left = doc.and_then(|d| d.redaction_elsewhere()).and_then(|e| still_holding_note(&e));
    let id = doc.and_then(|d| d.redaction_identification()).and_then(|id| identification_note(&id));
    let message = [Some(applied), left, id].into_iter().flatten().collect::<Vec<_>>().join(" ");
    app.notify(message);
}

/// The Sanitize prompt was confirmed: remove every kind of hidden information.
pub(crate) fn finish_sanitize(ctx: &egui::Context, app: &mut PdfCraftApp) {
    if app.apply_edit(ctx, Edit::Sanitize) {
        if let Some((_, id)) = app.active_ids() {
            app.renew_recovery(id);
        }
        app.notify_tr("Document sanitized. Save to finish: saving rewrites the whole file.");
    }
}

/// The sentence telling the user where the removed text is still held that applying redactions
/// leaves as it is, or `None` when it is nowhere else. When the text couldn't be searched for,
/// the places are those holding any text, and the sentence says they may hold it.
pub(crate) fn still_holding_note(e: &pdfcraft_engine::RedactionElsewhere) -> Option<String> {
    let count = |n: usize, one: &str, many: &str| match n {
        0 => None,
        1 => Some(tl!(one).to_string()),
        n => Some(crate::i18n::fmt(tl!(many), &[("n", &n.to_string())])),
    };
    let places: Vec<String> = [
        count(e.bookmarks, "1 bookmark title", "{n} bookmark titles"),
        count(e.attachments, "1 attachment", "{n} attachments"),
        count(e.comments, "1 comment", "{n} comments"),
        count(e.xmp, "1 other metadata stream", "{n} other metadata streams"),
    ]
    .into_iter()
    .flatten()
    .collect();
    let (last, rest) = places.split_last()?;
    let list = if rest.is_empty() { last.clone() } else { crate::i18n::fmt(tl!("{list} and {last}"), &[("list", &rest.join(", ")), ("last", last)]) };
    let template = if e.unsearched {
        "The redacted text couldn't be searched for, so {places} may still hold it. Remove hidden information removes them."
    } else {
        "The redacted text also appears in {places}, which redaction doesn't change. Remove hidden information removes them."
    };
    Some(crate::i18n::fmt(tl!(template), &[("places", &list)]))
}

/// The sentence telling the user what became of the document's PDF/A or PDF/UA identification
/// when applying redactions removed the XMP packet that held it (and the redacted text), or
/// `None` when no such packet was removed.
pub(crate) fn identification_note(id: &pdfcraft_engine::RedactionIdentification) -> Option<String> {
    use pdfcraft_engine::RedactionClaim as Claim;
    let named = |claim: Claim| -> Option<String> {
        match (id.pdfa == claim, id.pdfua == claim) {
            (true, true) => Some(tl!("PDF/A and PDF/UA").to_string()),
            (true, false) => Some("PDF/A".to_string()),
            (false, true) => Some("PDF/UA".to_string()),
            (false, false) => None,
        }
    };
    let kept = named(Claim::Kept).map(|s| crate::i18n::fmt(tl!("Its {standard} identification was written back on its own."), &[("standard", &s)]));
    let lost = named(Claim::Lost).map(|s| {
        crate::i18n::fmt(
            tl!("Its {standard} identification couldn't be kept, so the file no longer says it conforms to {standard}."),
            &[("standard", &s)],
        )
    });
    if kept.is_none() && lost.is_none() {
        return None;
    }
    let head = tl!("The document's XMP metadata held the redacted text and was removed.").to_string();
    Some([Some(head), kept, lost].into_iter().flatten().collect::<Vec<_>>().join(" "))
}
