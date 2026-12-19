//! Redaction (architecture §11.2, execution plan M8.5–M8.7). Layer L4.
//!
//! Content is marked for redaction with Redact annotations (§12.5.6.23); `pdfcraft-annot`
//! creates them. [`apply`] then removes everything under the marks, for good:
//! - text glyphs (the rest of each line keeps its position), inline images, and paths that the
//!   marks cover; images and vectors partly under a mark lose the covered part;
//! - content inside form XObjects (rewritten as new objects, so pages sharing them keep theirs);
//! - comments, links and form fields whose rectangle overlaps a mark;
//! - the marks themselves, replaced by boxes in their fill colour (with their overlay text)
//!   drawn into the page.
//!
//! A verification pass then re-reads every redacted page; if any glyph or inline image is still
//! under a region the whole operation fails (callers keep the previous document: fail-closed).

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

use std::collections::{HashMap, HashSet};

use pdfcraft_cos::{Dict, Document, ObjRef, Object, Stream};

pub mod codes;
mod image;
mod interp;
mod overlay;
mod pattern_guard;
pub mod patterns;
pub mod sanitize;
mod tags;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_verify;
pub(crate) mod type3;
pub(crate) mod type3_tables;
pub mod verify;

use interp::{Mode, Scope, process};
pub use pattern_guard::PatternProblem;
pub use verify::{Proof, ProofOptions, Snapshot};

pub type Rgb = [f64; 3];

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum RedactError {
    #[error("there are no redaction marks to apply")]
    NothingToApply,
    #[error("page {0} has content that can't be read, so it can't be redacted safely")]
    Unreadable(usize),
    /// Redact annotations with no readable area (neither usable `/QuadPoints` nor a usable `/Rect`).
    /// Skipping them would leave the text under them in the file while the others report success.
    #[error(
        "{0} redaction mark(s) have no readable area (neither usable QuadPoints nor a usable Rect), so the text under them can't be known; nothing was redacted. Remove those marks or mark the text again, then apply again"
    )]
    UnreadableMark(usize),
    #[error("redaction could not be verified: {0} item(s) were still found under the marks, so nothing was changed")]
    Residue(usize),
    /// A mark's overlay text has a character Helvetica can't draw; nothing was redacted.
    #[error("page {page} cannot be redacted safely: {reason}; nothing was changed")]
    Pattern { page: usize, reason: PatternProblem },
    #[error("{0}")]
    Undrawable(String),
    #[error(
        "page {0} has vertical-writing text, and PdfCraft cannot tell whether that text lies under a redaction mark or off the page yet, so the operation was refused"
    )]
    VerticalText(usize),
    #[error(
        "redaction appearance has invalid geometry or exceeds the 8 MiB budget; reduce the marked area, turn off repeated text or apply fewer pages at once (nothing was redacted)"
    )]
    OverlayLimit,
    /// A stream the redaction created to draw the marks' boxes and labels can't be read back, so
    /// the proof can't tell it apart from content that was there before and nothing can be
    /// exempted from the sweep.
    #[error("a stream the redaction created can't be read back, so the result can't be proven")]
    OverlayUnreadable,
    /// The structure tree couldn't be cleaned completely (#3302): an element written in place that
    /// would need changing, an element whose inherited page can't be found, or a tree too large to
    /// walk. Tags that kept the removed text or annotation would undo the redaction.
    #[error(
        "the document's tags can't be cleaned completely (an element written in place, or a structure tree too large or too deep to follow); the operation was refused"
    )]
    Tags,
    /// A content stream the redaction rewrote is still named by an object that does not draw
    /// it (an `/MCR` that could not be repointed, a name tree, a catalog key): the removed text
    /// would reach the saved file through it. Nothing was changed.
    #[error(
        "an object still names a content stream the redaction rewrote without drawing it, so the removed text would stay in the saved file; the operation was refused"
    )]
    ReplacedStreamReachable,
    /// Objects written in place nest deeper than hidden information is followed, so its removal
    /// could not be shown complete.
    #[error("the document's objects nest too deeply to remove hidden information completely; the operation was refused")]
    TooDeep,
    /// Past what one redaction may decode an image can't be cleared, and removing it whole would
    /// take what no mark covers with it, unreported.
    #[error("the images under these marks are more than one redaction can decode, so nothing was changed; redact fewer pages at a time")]
    ImagesPastAllowance,
    /// A JBIG2 image shares its `/JBIG2Globals` with a redacted one and can't be stored again
    /// without them, so the shapes they hold, those of marks under the area included, would stay.
    #[error(
        "{0} JBIG2 image(s) share their symbol data with a redacted image and can't be decoded to be stored without it, so that data, which can show what is under the marks, would stay in the file; nothing was redacted"
    )]
    SharedJbig2Globals(usize),
    #[error(transparent)]
    Edit(#[from] pdfcraft_edit::EditError),
    #[error(transparent)]
    Form(#[from] pdfcraft_forms::FormError),
    #[error(transparent)]
    Cos(#[from] pdfcraft_cos::CosError),
}

/// A redaction mark on a page.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    /// 0-based page index.
    pub page: usize,
    pub obj: ObjRef,
    /// The marked areas in user space (one per quadrilateral).
    pub rects: Vec<[f64; 4]>,
    /// The box colour once applied (`/IC`; none = no box).
    pub fill: Option<Rgb>,
    pub overlay: String,
    /// How the overlay text is drawn (`/DA`, `/Q`, `/Repeat`).
    pub look: pdfcraft_annot::OverlayLook,
}

/// The overlay look of a Redact annotation: font, size and colour from `/DA`, alignment from
/// `/Q`, repetition from `/Repeat`.
fn overlay_look(doc: &Document, d: &Dict) -> pdfcraft_annot::OverlayLook {
    let mut look = pdfcraft_annot::OverlayLook::default();
    if let Some(da) = d.get(b"DA").and_then(|o| doc.resolve(o).as_string().map(|s| String::from_utf8_lossy(&s.bytes).into_owned())) {
        let t: Vec<&str> = da.split_whitespace().collect();
        for (i, w) in t.iter().enumerate() {
            match *w {
                "rg" if i >= 3 => {
                    if let (Ok(r), Ok(g), Ok(b)) = (t[i - 3].parse::<f64>(), t[i - 2].parse::<f64>(), t[i - 1].parse::<f64>()) {
                        look.color = [r, g, b];
                    }
                }
                "g" if i >= 1 => {
                    if let Ok(g) = t[i - 1].parse::<f64>() {
                        look.color = [g; 3];
                    }
                }
                "Tf" if i >= 2 => {
                    look.font = pdfcraft_annot::OverlayFont::from_resource(t[i - 2].trim_start_matches('/'));
                    look.size = t[i - 1].parse::<f64>().unwrap_or(0.0).max(0.0);
                }
                _ => {}
            }
        }
    }
    look.align = d.int(b"Q").unwrap_or(1).clamp(0, 2) as u8;
    look.repeat = matches!(d.get(b"Repeat"), Some(Object::Bool(true)));
    look
}

/// What [`apply`] removed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// Patterns dropped from a page's resources because nothing painted with them any more.
    pub patterns_removed: usize,
    pub marks: usize,
    pub pages: usize,
    pub glyphs: usize,
    pub images_removed: usize,
    pub images_cleared: usize,
    /// JBIG2 images, anywhere in the document, stored again (as a cleared copy is) without the
    /// `/JBIG2Globals` they shared with a redacted image, so those globals leave the file.
    pub images_restored: usize,
    pub paths_removed: usize,
    pub paths_clipped: usize,
    /// Shadings (`sh`) whose clip could reach a mark.
    pub shadings_removed: usize,
    pub forms_rewritten: usize,
    pub forms_removed: usize,
    pub annotations: usize,
    pub fields: usize,
    pub replacement_text: usize,
    /// Structure elements that lost alternate/actual text or emptied marked content, and
    /// structure references to removed annotations.
    pub tags: usize,
    /// The form was an AcroForm+XFA form and its `/XFA` packets (which still held redacted field
    /// values, and from which a relayout could rebuild them) were removed.
    pub xfa_removed: bool,
    /// The content streams this apply added to draw the marks' boxes and labels. They are the
    /// only streams a check for text left under the marks may skip: an input stream labelled
    /// like an overlay (`/PCMark /Redaction`) is checked like any other.
    pub overlays: Vec<ObjRef>,
}

pub(crate) fn rect_of(doc: &Document, o: Option<&Object>) -> Option<[f64; 4]> {
    let v: Vec<f64> = doc.resolve(o?).as_array()?.iter().filter_map(|x| doc.resolve(x).as_f64()).collect();
    (v.len() == 4 && v.iter().all(|x| x.is_finite())).then(|| [v[0].min(v[2]), v[1].min(v[3]), v[0].max(v[2]), v[1].max(v[3])])
}

fn color(doc: &Document, d: &Dict, key: &[u8]) -> Option<Rgb> {
    let v: Vec<f64> = doc.resolve(d.get(key)?).as_array()?.iter().filter_map(Object::as_f64).collect();
    match v.len() {
        1 => Some([v[0]; 3]),
        3 => Some([v[0], v[1], v[2]]),
        4 => Some([(1.0 - v[0]) * (1.0 - v[3]), (1.0 - v[1]) * (1.0 - v[3]), (1.0 - v[2]) * (1.0 - v[3])]),
        _ => None,
    }
}

pub(crate) fn annots_of(doc: &Document, page: &Dict) -> Vec<Object> {
    page.get(b"Annots").map(|a| doc.resolve(a)).and_then(|a| a.as_array().cloned()).unwrap_or_default()
}

/// An annotation's `/Subtype`, resolved: it may be an indirect reference (ISO 32000-2 §7.3.10),
/// and the audit reads it that way, so a mark it reports must not be one [`apply`] passes over.
pub(crate) fn subtype(doc: &Document, d: &Dict) -> Option<Vec<u8>> {
    d.get(b"Subtype").and_then(|s| doc.resolve(s).as_name().map(<[u8]>::to_vec))
}

/// The pop-up `d` names (`/Popup`), when it is one: it goes with `d`. Anything else it might name
/// (a mark on another page, say) is left alone.
fn named_popup(doc: &Document, d: &Dict) -> Option<ObjRef> {
    let r = d.reference(b"Popup")?;
    doc.get(r).as_dict().is_some_and(|p| subtype(doc, p).as_deref() == Some(b"Popup")).then_some(r)
}

/// Every annotation the pages list. Compared before and after a removal, what is no longer listed
/// leaves the structure tree too ([`tags::drop_object_refs`]).
pub(crate) fn listed_annotations(doc: &Document) -> HashSet<ObjRef> {
    pdfcraft_model::pages(doc).iter().flat_map(|p| annots_of(doc, &p.dict)).filter_map(|a| a.as_ref()).collect()
}

/// Every redaction mark in the document, page by page.
pub fn marks(doc: &Document) -> Vec<Mark> {
    marks_checked(doc).0
}

/// [`marks`], and the 0-based page of each Redact annotation that has no readable area, which
/// [`apply`] refuses rather than skipping.
pub(crate) fn marks_checked(doc: &Document) -> (Vec<Mark>, Vec<usize>) {
    let (mut out, mut unreadable) = (Vec::new(), Vec::new());
    for (pi, p) in pdfcraft_model::pages(doc).iter().enumerate() {
        for a in annots_of(doc, &p.dict) {
            let Some(r) = a.as_ref() else {
                // A mark written in place has no object to find, apply or remove: refuse it
                // rather than apply the others as if it were not there.
                if doc.resolve(&a).as_dict().is_some_and(|d| subtype(doc, d).as_deref() == Some(b"Redact")) {
                    unreadable.push(pi);
                }
                continue;
            };
            let obj = doc.get(r);
            let Some(d) = obj.as_dict() else { continue };
            if subtype(doc, d).as_deref() != Some(b"Redact") {
                continue;
            }
            let quads: Vec<f64> = d
                .get(b"QuadPoints")
                .and_then(|q| doc.resolve(q).as_array().map(|a| a.iter().filter_map(Object::as_f64).collect()))
                .unwrap_or_default();
            let mut rects: Vec<[f64; 4]> = quads
                .as_chunks::<8>()
                .0
                .iter()
                .map(|q| {
                    let xs = [q[0], q[2], q[4], q[6]];
                    let ys = [q[1], q[3], q[5], q[7]];
                    [
                        xs.iter().copied().fold(f64::MAX, f64::min),
                        ys.iter().copied().fold(f64::MAX, f64::min),
                        xs.iter().copied().fold(f64::MIN, f64::max),
                        ys.iter().copied().fold(f64::MIN, f64::max),
                    ]
                })
                .filter(|r| r.iter().all(|v| v.is_finite()))
                .collect();
            if rects.is_empty()
                && let Some(r) = rect_of(doc, d.get(b"Rect"))
            {
                rects.push(r);
            }
            if rects.is_empty() {
                unreadable.push(pi);
                continue;
            }
            let overlay = d.get(b"OverlayText").and_then(|t| doc.resolve(t).as_string().map(|s| s.to_text())).unwrap_or_default();
            out.push(Mark { page: pi, obj: r, rects, fill: color(doc, d, b"IC"), overlay, look: overlay_look(doc, d) });
        }
    }
    (out, unreadable)
}

/// A page's content streams: (the references or inline objects as listed, their decoded data),
/// decoded within one page's [`pdfcraft_cos::DecodeBudget`].
pub(crate) fn page_streams(doc: &Document, page: &Dict, index: usize) -> Result<(Vec<Object>, Vec<Vec<u8>>), RedactError> {
    page_streams_within(doc, page, index, &mut pdfcraft_cos::DecodeBudget::page())
}

/// [`page_streams`], decoded against `budget`, which the walk of the page's forms then goes on
/// spending.
pub(crate) fn page_streams_within(
    doc: &Document,
    page: &Dict,
    index: usize,
    budget: &mut pdfcraft_cos::DecodeBudget,
) -> Result<(Vec<Object>, Vec<Vec<u8>>), RedactError> {
    let list: Vec<Object> = match page.get(b"Contents") {
        None => Vec::new(),
        Some(c) => match &*doc.resolve(c) {
            Object::Array(a) => a.clone(),
            _ => vec![c.clone()],
        },
    };
    let mut data = Vec::new();
    for o in &list {
        match &*doc.resolve(o) {
            // Strict: a tolerant decode keeps what precedes corruption and drops the rest, which
            // still draws in viewers that read further; anything not read can't be cleaned.
            Object::Stream(s) => data.push(budget.decode_strict(s).map_err(|_| RedactError::Unreadable(index + 1))?),
            Object::Null => data.push(Vec::new()),
            _ => return Err(RedactError::Unreadable(index + 1)),
        }
    }
    Ok((list, data))
}

/// The nearest ancestor of `page` that holds `/Resources` (where an inheriting page gets them):
/// `Some(None)` when none does, `None` when the chain can't be followed (a cycle, a broken node or
/// a tree deeper than any real one), so callers can stay conservative.
fn resource_source(doc: &Document, page: ObjRef) -> Option<Option<ObjRef>> {
    let mut seen = HashSet::new();
    let mut parent = doc.get(page).as_dict().and_then(|d| d.get(b"Parent")).and_then(Object::as_ref);
    while let Some(r) = parent {
        if !seen.insert(r) || seen.len() > 4096 {
            return None;
        }
        let node = doc.get(r);
        let d = node.as_dict()?;
        if d.contains(b"Resources") {
            return Some(Some(r));
        }
        parent = d.get(b"Parent").and_then(Object::as_ref);
    }
    Some(None)
}

/// Before rewriting `selected` pages, pin the resources they inherit onto them, and retire the
/// ancestor `/Resources` they came from once no other page still inherits it, so the parent can't
/// keep a removed XObject reachable. Pages that aren't redacted are left untouched; an inherited
/// dictionary that is direct becomes one shared indirect object, never a copy per page.
fn localize_resources(doc: &mut Document, selected: &[usize]) -> Result<(), pdfcraft_cos::CosError> {
    let pages = pdfcraft_model::pages(doc);
    let inherits = |doc: &Document, p: &pdfcraft_model::Page| doc.get(p.obj).as_dict().is_some_and(|d| !d.contains(b"Resources"));
    // Ancestor → the reference its resources are shared through, and whether that reference is new.
    let mut shared: HashMap<ObjRef, (Object, bool)> = HashMap::new();
    for page in selected.iter().filter_map(|&i| pages.get(i)) {
        // What the page tree gives the page; nothing to pin if it gets nothing.
        let Some(effective) = page.dict.get(b"Resources").cloned() else { continue };
        if !inherits(doc, page) {
            continue;
        }
        let source = resource_source(doc, page.obj).flatten();
        let original = source.and_then(|s| doc.get(s).as_dict().and_then(|d| d.get(b"Resources").cloned()));
        let value = match source.filter(|_| original.as_ref() == Some(&effective)) {
            // `/Parent` agrees with the page tree: share one reference per ancestor.
            Some(source) => match shared.get(&source) {
                Some((v, _)) => v.clone(),
                None => {
                    // A direct dictionary is made indirect once, so every pinned page shares it.
                    let (v, new) = match effective {
                        Object::Ref(_) => (effective, false),
                        direct => (Object::Ref(doc.add(direct)), true),
                    };
                    shared.insert(source, (v.clone(), new));
                    v
                }
            },
            // A malformed tree whose `/Parent` disagrees: pin this page alone and retire nothing.
            None => match effective {
                Object::Ref(_) => effective,
                direct => Object::Ref(doc.add(direct)),
            },
        };
        doc.update_dict(page.obj, |d| d.set(b"Resources".to_vec(), value))?;
    }
    if shared.is_empty() {
        return Ok(());
    }
    // Ancestors some page still inherits from keep their resources (that page draws them), through
    // the shared reference; the others are retired. A page that inherits resources through a chain
    // that can't be followed might inherit from any of them, so then none is retired.
    let mut still_used: HashSet<ObjRef> = HashSet::new();
    for page in pages.iter().filter(|p| p.dict.contains(b"Resources") && inherits(doc, p)) {
        match resource_source(doc, page.obj) {
            Some(Some(source)) => {
                if shared.contains_key(&source) {
                    still_used.insert(source);
                }
            }
            _ => still_used.extend(shared.keys().copied()),
        }
    }
    for (source, (value, new)) in shared {
        if still_used.contains(&source) {
            if !new {
                continue;
            }
            doc.update_dict(source, |d| d.set(b"Resources".to_vec(), value))?;
        } else {
            doc.update_dict(source, |d| {
                d.remove(b"Resources");
            })?;
        }
    }
    Ok(())
}

/// Apply every redaction mark (or only those on `pages`, 0-based). Irreversible for the saved
/// file; callers keep the previous document for undo.
///
/// # Errors
///
/// On any error `doc` is left as it was: the redaction runs on a copy (cheap: unchanged objects
/// are shared) that replaces `doc` only on success.
pub fn apply(doc: &mut Document, pages: Option<&[usize]>) -> Result<Report, RedactError> {
    let mut work = doc.clone();
    let report = apply_to(&mut work, pages)?;
    *doc = work;
    Ok(report)
}

// Shared appearance stream references can keep a removed annotation's pattern cell reachable
// from an unselected page. Collect only the appearance map and its state streams, not unrelated
// annotation data such as fonts or metadata.
fn appearance_refs(doc: &Document, annotation: &Dict) -> Option<HashSet<ObjRef>> {
    const MAX_REFERENCES: usize = 16_384;
    let mut references = HashSet::new();
    let Some(ap) = annotation.get(b"AP") else { return Some(references) };
    if let Some(reference) = ap.as_ref() {
        references.insert(reference);
    }
    let resolved_ap = doc.resolve(ap);
    let Some(appearances) = resolved_ap.as_dict() else { return Some(references) };
    for key in [b"N".as_slice(), b"R", b"D"] {
        let Some(value) = appearances.get(key) else { continue };
        if let Some(reference) = value.as_ref() {
            references.insert(reference);
        }
        let resolved = doc.resolve(value);
        if let Object::Dict(states) = &*resolved {
            for (_, state) in states.iter() {
                if let Some(reference) = state.as_ref() {
                    references.insert(reference);
                    if references.len() > MAX_REFERENCES {
                        return None;
                    }
                }
            }
        }
    }
    Some(references)
}

/// A removed annotation's appearance streams can be shared with a kept one on another page, which
/// would keep a pruned pattern's cell reachable: remember them for the pattern guard
/// ([`appearance_refs`]). Past the tracking allowance the guard just inspects every page.
fn track_appearances(doc: &Document, annotation: &Dict, removed_appearances: &mut HashSet<ObjRef>, appearance_scan_limit: &mut bool) {
    if *appearance_scan_limit {
        return;
    }
    match appearance_refs(doc, annotation) {
        Some(references) => {
            removed_appearances.extend(references);
            if removed_appearances.len() > 16_384 {
                *appearance_scan_limit = true;
                removed_appearances.clear();
            }
        }
        None => *appearance_scan_limit = true,
    }
}

/// [`apply`] without the copy: an error can leave `doc` part redacted.
fn apply_to(doc: &mut Document, pages: Option<&[usize]>) -> Result<Report, RedactError> {
    let images = pdfcraft_cos::ImageBudget::new(doc);
    apply_within(doc, pages, images)
}

/// [`apply_to`], its images decoded within `images`.
fn apply_within(doc: &mut Document, pages: Option<&[usize]>, images: pdfcraft_cos::ImageBudget) -> Result<Report, RedactError> {
    let (all_marks, unreadable) = marks_checked(doc);
    // A mark with no readable area is not applied, and applying the others would look complete:
    // refuse before anything changes. Only the pages being applied count.
    let unreadable = unreadable.iter().filter(|page| pages.is_none_or(|p| p.contains(page))).count();
    if unreadable > 0 {
        return Err(RedactError::UnreadableMark(unreadable));
    }
    let chosen: Vec<&Mark> = all_marks.iter().filter(|m| pages.is_none_or(|p| p.contains(&m.page))).collect();
    if chosen.is_empty() {
        return Err(RedactError::NothingToApply);
    }
    // Overlay text is drawn in Helvetica; applying can't be undone in the file, so text it can't
    // draw (a mark another program made) is refused before anything changes, never burnt in as `?`.
    if let Some((m, c)) = chosen.iter().find_map(|m| pdfcraft_fonts::first_undrawable(&m.overlay).map(|c| (m, c))) {
        return Err(RedactError::Undrawable(format!(
            "{}; change or clear that mark's overlay text, then apply again (nothing was redacted)",
            pdfcraft_fonts::undrawable_message(&format!("the overlay text of a redaction mark on page {}", m.page + 1), c)
        )));
    }
    let mut report = Report { marks: chosen.len(), ..Report::default() };
    // `marks` visits pages in order. Keep slices of that order for appearance generation,
    // content rewriting and verification instead of scanning all marks for every page.
    let groups: Vec<_> = chosen.chunk_by(|a, b| a.page == b.page).filter_map(|group| group.first().map(|mark| (mark.page, group))).collect();
    let by_page: Vec<_> = groups.iter().map(|(page, _)| *page).collect();
    // A pattern pruned from a selected page can remain reachable through another page's
    // resources. When a selected page had patterns, inspect every page after the rewrite.
    let source_pages = pdfcraft_model::pages(doc);
    let shared_pattern_possible = by_page.iter().any(|&pi| {
        source_pages
            .get(pi)
            .and_then(|page| page.dict.get(b"Resources"))
            .map(|resources| doc.resolve(resources))
            .is_some_and(|resources| resources.as_dict().is_some_and(|dict| dict.get(b"Pattern").is_some()))
    });
    // Budget failures must leave even a direct library caller's document untouched.
    let mut remaining = overlay::MAX_BYTES;
    let overlays = groups
        .iter()
        .map(|&(pi, page_marks)| overlay::content(page_marks, &mut remaining).map(|content| (pi, content)))
        .collect::<Result<Vec<_>, _>>()?;
    report.pages = by_page.len();
    localize_resources(doc, &by_page)?;
    let fields = pdfcraft_forms::fields(doc);
    let widget_owner: HashMap<ObjRef, ObjRef> = fields.iter().flat_map(|f| f.widgets.iter().map(|w| (w.obj, f.obj))).collect();
    let field_objects: HashSet<ObjRef> = fields.iter().map(|f| f.obj).collect();
    let listed_before = listed_annotations(doc);
    // Page objects only; their dictionaries are read once per page below. Rebuilding the page
    // tree inside the loop made redacting many pages O(P²).
    let page_objects: Vec<ObjRef> = pdfcraft_model::pages(doc).iter().map(|p| p.obj).collect();
    let mut applying = Applying {
        report,
        doomed_fields: Vec::new(),
        doomed_xobjects: Vec::new(),
        retired_properties: Vec::new(),
        widget_owner,
        replaced_content: HashSet::new(),
        removed_everywhere: HashSet::new(),
        inline_removed: HashSet::new(),
        images,
        removed_appearances: HashSet::new(),
        appearance_scan_limit: false,
        pruned_patterns: Vec::new(),
    };
    for &(pi, page_marks) in &groups {
        let page_obj = page_objects.get(pi).copied().ok_or(RedactError::Unreadable(pi + 1))?;
        let page_dict = doc.get(page_obj).as_dict().cloned().ok_or(RedactError::Unreadable(pi + 1))?;
        let page = pdfcraft_model::Page { obj: page_obj, dict: page_dict };
        let rects: Vec<[f64; 4]> = page_marks.iter().flat_map(|m| m.rects.iter().copied()).collect();
        redact_page_content(doc, &mut applying, pi, &page, &rects)?;
        remove_page_annotations(doc, &mut applying, &page, &rects, page_marks)?;
    }
    if applying.images.refused() > 0 {
        return Err(RedactError::ImagesPastAllowance);
    }
    let Applying {
        mut report,
        doomed_fields,
        doomed_xobjects,
        retired_properties,
        replaced_content,
        mut removed_everywhere,
        inline_removed,
        mut images,
        mut removed_appearances,
        mut appearance_scan_limit,
        pruned_patterns,
        ..
    } = applying;

    // 2b. Replies (`/IRT`, ISO 32000-2 §12.5.6.2) to a removed annotation, and pop-ups (or any
    // kid) of one, can be listed on another page than their parent: their `/IRT` or `/Parent`
    // would keep the removed comment — and the QuadPoints of the redacted words — in the file.
    // One index of who answers whom, then a single propagation over it reaches the same set as
    // re-reading every page's `/Annots` until nothing grows. An entry written in place (a
    // dictionary in `/Annots`, not a reference) is judged in that same propagation: it has no
    // reference to remove elsewhere, and the pop-up it names has.
    let mut answers: HashMap<ObjRef, Vec<(ObjRef, bool)>> = HashMap::new();
    let mut listed: Vec<(ObjRef, Vec<Object>)> = Vec::new();
    /// What decides an entry written in place's fate in the propagation, read once.
    struct Inline {
        page: usize,
        at: usize,
        reply: bool,
        irt: Option<ObjRef>,
        parent: Option<ObjRef>,
        popup: Option<ObjRef>,
        gone: bool,
    }
    let mut inline: Vec<Inline> = Vec::new();
    for p in pdfcraft_model::pages(doc) {
        let annots = annots_of(doc, &p.dict);
        let page = listed.len();
        for (at, a) in annots.iter().enumerate() {
            let obj = doc.resolve(a);
            let Some(d) = obj.as_dict() else { continue };
            let reply = subtype(doc, d).as_deref() != Some(b"Widget");
            let irt = d.reference(b"IRT");
            let parent = d.reference(b"Parent");
            match a.as_ref() {
                Some(r) => {
                    if reply && let Some(irt) = irt {
                        answers.entry(irt).or_default().push((r, true));
                    }
                    if let Some(parent) = parent {
                        answers.entry(parent).or_default().push((r, false));
                    }
                }
                None => inline.push(Inline { page, at, reply, irt, parent, popup: named_popup(doc, d), gone: inline_removed.contains(&(p.obj, at)) }),
            }
        }
        listed.push((p.obj, annots));
    }
    let mut queue: Vec<ObjRef> = removed_everywhere.iter().copied().collect();
    // (a reply is counted once, by whichever link reaches it: one with both `/IRT` and `/Parent`
    // is a reply however the walk orders them)
    let (mut reached, mut counted) = (HashSet::new(), HashSet::new());
    loop {
        while let Some(r) = queue.pop() {
            for &(d, reply) in answers.get(&r).into_iter().flatten() {
                if removed_everywhere.insert(d) {
                    reached.insert(d);
                    // A reply or pop-up removed here can share its appearance with an annotation
                    // that stays on an unselected page, like one removed under a mark: the
                    // all-pages pattern check must see it.
                    if let Some(dict) = doc.get(d).as_dict() {
                        track_appearances(doc, dict, &mut removed_appearances, &mut appearance_scan_limit);
                    }
                    queue.push(d);
                }
                // A reply is counted once, by whichever link reaches it: one with both `/IRT` and
                // `/Parent` is a reply however the walk orders them. One the marks took out was
                // counted where it was judged.
                if reply && reached.contains(&d) && counted.insert(d) {
                    report.annotations += 1;
                }
            }
        }
        // An entry written in place is judged when its `/IRT` or `/Parent` is known removed: one
        // the marks took out, or one the propagation just did.
        let mut grew = false;
        for e in &mut inline {
            if e.gone {
                continue;
            }
            let is_reply = e.reply && e.irt.is_some_and(|x| removed_everywhere.contains(&x));
            let is_popup = e.parent.is_some_and(|x| removed_everywhere.contains(&x));
            if !(is_reply || is_popup) {
                continue;
            }
            e.gone = true;
            grew = true;
            if is_reply {
                report.annotations += 1;
            }
            if let Some(d) = listed[e.page].1.get(e.at).map(|o| doc.resolve(o))
                && let Some(dict) = d.as_dict()
            {
                track_appearances(doc, dict, &mut removed_appearances, &mut appearance_scan_limit);
            }
            // It has no reference to remove elsewhere; the pop-up it names has.
            if let Some(p) = e.popup
                && removed_everywhere.insert(p)
            {
                if let Some(dict) = doc.get(p).as_dict() {
                    track_appearances(doc, dict, &mut removed_appearances, &mut appearance_scan_limit);
                }
                queue.push(p);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    let inline_gone: HashSet<(usize, usize)> = inline.iter().filter(|e| e.gone).map(|e| (e.page, e.at)).collect();
    for (pi, (obj, annots)) in listed.into_iter().enumerate() {
        let before = annots.len();
        let kept: Vec<Object> = annots
            .into_iter()
            .enumerate()
            .filter(|(i, a)| match a.as_ref() {
                Some(r) => !removed_everywhere.contains(&r),
                None => !inline_gone.contains(&(pi, *i)),
            })
            .map(|(_, a)| a)
            .collect();
        if kept.len() != before {
            // A page whose marks were all it had loses `/Annots` again, and an indirect array
            // stays the one object the page points to.
            doc.update_dict(obj, |d| {
                if kept.is_empty() {
                    d.remove(b"Annots");
                } else {
                    d.set(b"Annots".to_vec(), Object::Array(kept));
                }
            })?;
        }
    }

    // 3. Form fields with a widget under a mark (all their widgets go).
    for field in &doomed_fields {
        if field_objects.contains(field) {
            pdfcraft_forms::delete_field_object(doc, *field)?;
            report.fields += 1;
        }
    }

    // 3a. A tagged PDF's structure tree still points at the removed comments and widgets
    // (`/OBJR`, #2874): drop those references, or a full rewrite keeps them reachable, the
    // comment text and the field value included. Widgets of a removed field on other pages count.
    let gone: HashSet<ObjRef> = listed_before.difference(&listed_annotations(doc)).copied().collect();
    report.tags += tags::drop_object_refs(doc, &gone)?;

    // 3b. An XFA form mirrors its field values in the /XFA datasets packet, and a relayout
    // rebuilds fields and pages from that packet, so deleting the AcroForm field alone leaves the
    // redacted value in the file and lets a later relayout put it back. Once redactions are
    // applied the form stops being XFA: the packets, /NeedsRendering, the layout mark and the
    // rest go (pdfcraft_xfa::strip), leaving a plain already-laid-out AcroForm that neither the
    // saved file nor a relayout can restore from.
    if pdfcraft_xfa::xfa_shape(doc).is_some() {
        let r = pdfcraft_xfa::strip(doc).map_err(|e| pdfcraft_edit::EditError::Invalid(e.to_string()))?;
        report.xfa_removed = !r.packets.is_empty();
    }

    // 4. The boxes.
    for (pi, content) in overlays {
        if !content.is_empty() {
            report.overlays.push(pdfcraft_edit::stamp(doc, pi, "Redaction", content)?);
        }
    }

    // A removed image or form must not stay reachable through another resource dictionary (an
    // inherited or shared /Resources): a full save keeps whatever is still referenced.
    interp::unlink_doomed(doc, &doomed_xobjects, &retired_properties)?;
    // Nothing else may name a rewritten content stream without drawing it (an `/MCR` the tags
    // could not repoint, a name tree, a catalog key): the removed text is still in its bytes.
    interp::check_replaced_unreachable(doc, &replaced_content)?;
    // Likewise a pruned pattern: a /Pages node above the page can still name its cell.
    interp::unlink_pruned_patterns(doc, &pruned_patterns)?;
    report.images_restored = restore_shared_jbig2(doc, &doomed_xobjects, &mut images)?;

    // 5. Verify: nothing readable may remain under a region.
    let mut residue = 0;
    let verification_pages = pdfcraft_model::pages(doc);
    for &(pi, page_marks) in &groups {
        let page = verification_pages.get(pi).ok_or(RedactError::Unreadable(pi + 1))?;
        let rects: Vec<[f64; 4]> = page_marks.iter().flat_map(|m| m.rects.iter().copied()).collect();
        let mut budget = pdfcraft_cos::DecodeBudget::page();
        let (list, data) = page_streams_within(doc, &page.dict, pi, &mut budget)?;
        // The overlay stream draws text of its own: the overlay label is allowed.
        let original: Vec<Vec<u8>> =
            list.iter().zip(data).filter(|(o, _)| !o.as_ref().is_some_and(|r| report.overlays.contains(&r))).map(|(_, d)| d).collect();
        let resources = page.dict.get(b"Resources").and_then(|r| doc.resolve(r).as_dict().cloned()).unwrap_or_default();
        let mut scratch = Report::default();
        // Verifying doesn't decode images: what clearing left is read as the page draws it.
        let mut images = pdfcraft_cos::ImageBudget::with_work(0);
        let mut scope = Scope::new(&rects, Mode::Verify, &mut scratch, budget, &mut images);
        residue += process(doc, &mut scope, &original, &resources, pdfcraft_content::Matrix::IDENTITY).residue;
    }
    if residue > 0 {
        return Err(RedactError::Residue(residue));
    }
    // The interpreter can remove a pattern's paint while another use keeps the cell reachable.
    // Inspect the finished selected pages, including rewritten Forms, and all pages if a removed
    // pattern or appearance may still be shared. Retained unsafe cells refuse the redaction;
    // `apply` runs on a copy, so the refusal leaves the caller's document as it was.
    let shared_appearance_possible = appearance_scan_limit
        || !removed_appearances.is_empty()
            && pdfcraft_model::pages(doc).iter().enumerate().any(|(index, page)| {
                !by_page.contains(&index)
                    && annots_of(doc, &page.dict).iter().any(|annotation| {
                        doc.resolve(annotation).as_dict().is_some_and(|dict| {
                            appearance_refs(doc, dict).is_none_or(|refs| refs.iter().any(|reference| removed_appearances.contains(reference)))
                        })
                    })
            });
    let first_page = by_page.first().map_or(1, |p| p + 1);
    let check_pages =
        if shared_pattern_possible || shared_appearance_possible { (0..pdfcraft_model::pages(doc).len()).collect::<Vec<_>>() } else { by_page };
    // A pruned pattern may also stay named by a /Pages node no page inherits from, or by one a
    // page with a broken /Parent link still reaches: then every page-tree node is inspected too.
    pattern_guard::check(doc, &check_pages, shared_pattern_possible || !pruned_patterns.is_empty())?;
    // Whatever reference keeps a pruned pattern in the file -- one no walk above follows -- the
    // full save would write it: prove it safe or refuse.
    pattern_guard::check_pruned_unreachable(doc, &pruned_patterns, first_page)?;
    // The previous revision still holds the removed content: the next save must rewrite, and the
    // rewritten file is a different file from its source, so it gets a new identifier.
    doc.require_full_save_with_new_id();
    Ok(report)
}

/// Most XObjects followed down from the removed and replaced ones to find their JBIG2 images.
const MAX_JBIG2_WALK: usize = 100_000;

/// The `/JBIG2Globals` of a redacted JBIG2 image hold the symbol dictionary of every image that
/// shares them (`jbig2enc -s` and most scanners give one to all the pages of a scan): the bitmaps
/// of marks drawn only under the area too. The image itself is replaced or removed, but the globals
/// would stay for as long as another image uses them. So every image that uses the globals of a
/// removed or replaced image (`doomed`), or of one drawn in a removed or replaced form, is decoded
/// and stored again in place without them, as a cleared copy is, and a full save then leaves them
/// out. An image that can't be stored again refuses the redaction (nothing changes, as `apply`
/// works on a copy), but for a removed or replaced one, which is either unlinked or still drawn
/// whole on another page. They are decoded within what is left of the run's allowance (`images`);
/// past it the redaction is refused as one clearing too many images is. Returns how many images
/// that weren't removed or replaced were stored again.
fn restore_shared_jbig2(doc: &mut Document, doomed: &[ObjRef], images: &mut pdfcraft_cos::ImageBudget) -> Result<usize, RedactError> {
    let mut globals = HashSet::new();
    let mut seen = HashSet::new();
    let mut stack: Vec<ObjRef> = doomed.to_vec();
    while let Some(r) = stack.pop() {
        if !seen.insert(r) || seen.len() > MAX_JBIG2_WALK {
            continue;
        }
        let object = doc.get(r);
        let Object::Stream(s) = &*object else { continue };
        if let Some(g) = doc.jbig2_globals_ref(s) {
            globals.insert(g);
        }
        // A form's images, and its forms' (an image's /SMask is a stream of its own, found below).
        let resources = s.dict.get(b"Resources").map(|r| doc.resolve(r));
        let xobjects = resources.as_deref().and_then(Object::as_dict).and_then(|d| d.get(b"XObject")).map(|x| doc.resolve(x));
        if let Some(x) = xobjects.as_deref().and_then(Object::as_dict) {
            stack.extend(x.iter().filter_map(|(_, v)| v.as_ref()));
        }
        if let Some(m) = s.dict.get(b"SMask").and_then(Object::as_ref) {
            stack.push(m);
        }
    }
    if globals.is_empty() {
        return Ok(0);
    }
    let sharing: Vec<ObjRef> = doc
        .scan_objects()
        .filter(|(_, o)| matches!(&**o, Object::Stream(s) if doc.jbig2_globals_ref(s).is_some_and(|g| globals.contains(&g))))
        .map(|(r, _)| r)
        .collect();
    let doomed: HashSet<ObjRef> = doomed.iter().copied().collect();
    let (mut restored, mut stuck, mut past_allowance) = (0, 0, false);
    for r in sharing {
        let object = doc.get(r);
        let Object::Stream(s) = &*object else { continue };
        let refused = images.refused();
        match image::without_globals(doc, s, images) {
            Some(new) => {
                doc.set(r, Object::Stream(new));
                restored += usize::from(!doomed.contains(&r));
            }
            None if doomed.contains(&r) => {}
            None if images.refused() > refused => past_allowance = true,
            None => stuck += 1,
        }
    }
    if past_allowance {
        return Err(RedactError::ImagesPastAllowance);
    }
    if stuck > 0 {
        return Err(RedactError::SharedJbig2Globals(stuck));
    }
    Ok(restored)
}

/// What applying the marks collects across pages.
struct Applying {
    report: Report,
    doomed_fields: Vec<ObjRef>,
    /// The original image and form XObjects the rewrite drops or replaces, on any page.
    doomed_xobjects: Vec<ObjRef>,
    retired_properties: Vec<Object>,
    widget_owner: HashMap<ObjRef, ObjRef>,
    /// The content streams the rewrite replaced, on any page: nothing may keep one reachable.
    replaced_content: HashSet<ObjRef>,
    removed_everywhere: HashSet<ObjRef>,
    /// Entries written in place (a dictionary in `/Annots`, not a reference) that a page's marks
    /// took out, by position in that page's `/Annots`: they have no reference for the propagation
    /// to hold, and step 2b's rewrite drops them by position.
    inline_removed: HashSet<(ObjRef, usize)>,
    /// What clearing images may spend, across the run's pages.
    images: pdfcraft_cos::ImageBudget,
    /// Appearance streams of the annotations removed, on any page: one shared with a kept
    /// annotation keeps a pruned pattern's cell reachable (see `pattern_guard`).
    removed_appearances: HashSet<ObjRef>,
    /// Too many appearance references to track: the pattern guard inspects every page.
    appearance_scan_limit: bool,
    /// Pattern objects pruned from a page's resources, which page-tree nodes may still name.
    pruned_patterns: Vec<ObjRef>,
}

/// Step 1 for one page: rewrites its content so nothing readable stays under a mark, and cleans the tags it no longer shows.
fn redact_page_content(
    doc: &mut Document,
    applying: &mut Applying,
    pi: usize,
    page: &pdfcraft_model::Page,
    rects: &[[f64; 4]],
) -> Result<(), RedactError> {
    let Applying { report, doomed_xobjects, retired_properties, replaced_content, images, pruned_patterns, .. } = applying;
    // 1. Content.
    let mut budget = pdfcraft_cos::DecodeBudget::page();
    let (list, mut data) = page_streams_within(doc, &page.dict, pi, &mut budget)?;
    let resources = page.dict.get(b"Resources").and_then(|r| doc.resolve(r).as_dict().cloned()).unwrap_or_default();
    let out = {
        let mut scope = Scope::new(rects, Mode::Apply, report, budget, images);
        process(doc, &mut scope, &data, &resources, pdfcraft_content::Matrix::IDENTITY)
    };
    // Fail closed: the interpreter lays vertical-writing text out horizontally, so it cannot
    // tell whether those glyphs lie under a mark. Rather than report success and possibly
    // leave the text in place, refuse the whole operation (the caller keeps the previous
    // document). The error does not claim the text was under the mark. Full vertical-text
    // removal is a future enhancement.
    if let Some(error) = out.error {
        return Err(error.into());
    }
    if out.vertical {
        return Err(RedactError::VerticalText(pi + 1));
    }
    // An inline image the renderer reads no image for (no `EI` it accepts, or parameters it
    // can't read): where the page's operators resume after it is a guess, so neither removal
    // nor the verify pass can be trusted on this page.
    if out.ambiguous {
        return Err(RedactError::Unreadable(pi + 1));
    }
    doomed_xobjects.extend_from_slice(&out.doomed);
    retired_properties.extend(out.retired_properties);
    // The rewritten content of each stream — never re-decoded, it was just written — and the
    // old streams it replaces. Those are swept like a replaced form's stream: nothing else
    // may keep one reachable, its bytes still hold what was removed. The old content is joined
    // once here, before the unchanged streams' bytes move into `new_content`.
    let old_content = pdfcraft_content::Pieces::join(&data);
    let mut new_content: Vec<Vec<u8>> = Vec::with_capacity(list.len());
    let mut replaced_streams: Vec<(ObjRef, ObjRef)> = Vec::new();
    let mut new_list = list.clone();
    let mut changed = false;
    for (i, new) in out.streams.into_iter().enumerate() {
        let Some(bytes) = new else {
            new_content.push(std::mem::take(&mut data[i]));
            continue;
        };
        let mut dict = match &*doc.resolve(&list[i]) {
            Object::Stream(s) => s.dict.clone(),
            _ => Dict::new(),
        };
        dict.remove(b"Length");
        // Edit ▸ Add content keeps an added item's source text in `/PCAdded`; once its glyphs
        // are redacted, keeping it would leave the redacted text in the file. The item stays
        // as plain drawn content but is no longer editable.
        dict.remove(b"PCAdded");
        // A new object: the original may be shared with other pages. The replaced original is
        // swept like a replaced form's stream, and nothing may name it without drawing it.
        let replacement = doc.add(Object::Stream(Stream::flate(dict, &bytes)));
        if let Some(original) = list[i].as_ref() {
            doomed_xobjects.push(original);
            replaced_content.insert(original);
            replaced_streams.push((original, replacement));
        }
        new_list[i] = Object::Ref(replacement);
        new_content.push(bytes);
        changed = true;
    }
    if changed || !out.xobjects.is_empty() || !out.replaced.is_empty() {
        let mut res = resources.clone();
        if !out.xobjects.is_empty() || !out.replaced.is_empty() {
            let mut xo = res.get(b"XObject").and_then(|x| doc.resolve(x).as_dict().cloned()).unwrap_or_default();
            // A full save keeps whatever is still referenced: unlink the originals this page no
            // longer draws so the removed image or form bytes cannot survive in the saved file.
            interp::prune(&mut xo, &out.replaced, &new_content);
            for (n, r) in &out.xobjects {
                xo.set(n.clone(), Object::Ref(*r));
            }
            res.set(b"XObject".to_vec(), Object::Dict(xo));
        }
        // A pattern this page selected but no surviving paint draws leaves its resources, so
        // its cell -- a content stream this pass does not enter -- cannot stay in the file.
        // A Type 3 glyph without resources paints with patterns nobody tracked: keep them all.
        let painted = if out.keeps_all_patterns { &out.patterns_seen } else { &out.patterns_painted };
        report.patterns_removed += interp::prune_patterns(doc, &mut res, &out.patterns_seen, painted, pruned_patterns);
        retired_properties.extend(interp::prune_properties(doc, &mut res, &new_content)?);
        type3::prune_type3_from_resources(doc, &mut res, &new_content)?;
        doc.update_dict(page.obj, |d| {
            d.set(b"Contents".to_vec(), Object::Array(new_list));
            d.set(b"Resources".to_vec(), Object::Dict(res));
        })?;
        // Tags must not keep what the page no longer shows, and their marked-content
        // references follow the rewritten streams (as a form's do).
        let (changed_ids, empty_ids) = tags::touched(doc, &resources, old_content.data(), pdfcraft_content::Pieces::join(&new_content).data());
        report.tags += tags::clean(doc, page.obj, tags::Streams::Page(&replaced_streams), &changed_ids, &empty_ids)?;
    }

    for (old, new, changed, empty) in out.tag_changes {
        report.tags += tags::clean(doc, page.obj, tags::Streams::Form(old, new), &changed, &empty)?;
    }
    Ok(())
}

/// Step 2 for one page: the marks, and whatever lies under them (with their pop-ups).
fn remove_page_annotations(
    doc: &mut Document,
    applying: &mut Applying,
    page: &pdfcraft_model::Page,
    rects: &[[f64; 4]],
    page_marks: &[&Mark],
) -> Result<(), RedactError> {
    let Applying { report, doomed_fields, widget_owner, removed_everywhere, inline_removed, removed_appearances, appearance_scan_limit, .. } =
        applying;
    // 2. Annotations: the marks, and whatever lies under them (with their pop-ups). An entry
    // written in place (a dictionary in `/Annots`, not a reference) is judged like any other: its
    // `/Contents` and `/IRT` stay in the file for as long as the page lists it.
    let annots = annots_of(doc, &doc.get(page.obj).as_dict().cloned().unwrap_or_default());
    let mut removed: HashSet<ObjRef> = HashSet::new();
    for (i, a) in annots.iter().enumerate() {
        let obj = doc.resolve(a);
        let Some(d) = obj.as_dict() else { continue };
        let kind = subtype(doc, d).unwrap_or_default();
        if kind == b"Redact" {
            // A mark written in place was refused before anything changed.
            if let Some(r) = a.as_ref()
                && page_marks.iter().any(|m| m.obj == r)
            {
                removed.insert(r);
            }
            continue;
        }
        if kind == b"Popup" {
            continue;
        }
        if rect_of(doc, d.get(b"Rect")).is_some_and(|b| rects.iter().any(|x| pdfcraft_content::overlaps(*x, b, 0.0))) {
            match a.as_ref() {
                Some(r) => {
                    removed.insert(r);
                }
                // It has no reference to remove elsewhere; step 2b drops it by position.
                None => {
                    inline_removed.insert((page.obj, i));
                    track_appearances(doc, d, removed_appearances, appearance_scan_limit);
                }
            }
            // Pop-ups go with their annotation: the one it names (`/Popup`) is the only link an
            // entry written in place can have to its pop-up.
            if let Some(p) = named_popup(doc, d) {
                removed.insert(p);
            }
            if kind == b"Widget" {
                // A widget written in place has no reference of its own; its `/Parent` is the
                // field, even one no referenced widget belongs to (it then has no entry in
                // `widget_owner`). Step 3 deletes only what the form lists as a field, so any
                // `/Parent` is safe here.
                let owner = a.as_ref().and_then(|r| widget_owner.get(&r).copied()).or_else(|| d.reference(b"Parent"));
                if let Some(field) = owner
                    && !doomed_fields.contains(&field)
                {
                    doomed_fields.push(field);
                }
            } else {
                report.annotations += 1;
            }
        }
    }
    // A removed annotation's appearance streams can be shared with a kept one on another page,
    // which would keep a pruned pattern's cell reachable: remember them for the pattern guard.
    for reference in &removed {
        if let Some(annotation) = doc.get(*reference).as_dict() {
            track_appearances(doc, annotation, removed_appearances, appearance_scan_limit);
        }
    }
    // Replies and pop-ups of these go too, wherever they are listed (step 2b below, one
    // propagation over every page): a reply left behind would keep its parent in the file.
    // The `/Annots` lists are rewritten there once, after the propagation.
    removed_everywhere.extend(removed.iter().copied());
    Ok(())
}

/// Remove redaction marks without applying them (`None` = all), with their replies and pop-ups as
/// deleting a comment does: a reply left behind would keep its mark in the file through `/IRT`.
/// Returns how many marks went.
pub fn clear_marks(doc: &mut Document, pages: Option<&[usize]>) -> Result<usize, RedactError> {
    let targets: HashSet<ObjRef> = marks(doc).iter().filter(|m| pages.is_none_or(|p| p.contains(&m.page))).map(|m| m.obj).collect();
    if targets.is_empty() {
        return Err(RedactError::NothingToApply);
    }
    let listed: Vec<Object> = pdfcraft_model::pages(doc).iter().flat_map(|p| annots_of(doc, &p.dict)).collect();
    let doomed = pdfcraft_annot::with_replies_and_popups(doc, &listed, targets.iter().copied());
    for p in pdfcraft_model::pages(doc) {
        let annots = annots_of(doc, &p.dict);
        let kept: Vec<Object> = annots.iter().filter(|a| !pdfcraft_annot::goes_with(a, &doomed)).cloned().collect();
        // As deleting a comment does: a page whose marks were all it had loses `/Annots` again,
        // and an indirect array stays the one object the page points to.
        if kept.len() != annots.len() {
            pdfcraft_annot::set_annots(doc, p.obj, kept)?;
        }
    }
    Ok(targets.len())
}

/// `o` with a chain of references followed, as a viewer follows it, to at most 16 links (so a
/// reference cycle ends): hidden-layer state must not escape classification through one.
pub(crate) fn resolve_chain(doc: &pdfcraft_cos::Document, o: &pdfcraft_cos::Object) -> std::sync::Arc<pdfcraft_cos::Object> {
    let mut o = doc.resolve(o);
    for _ in 0..16 {
        if !matches!(*o, pdfcraft_cos::Object::Ref(_)) {
            break;
        }
        o = doc.resolve(&o);
    }
    o
}
