//! A file whose cross-reference table has to be rebuilt keeps an object whose header names a
//! generation the reference does not (upstream #5580).

use crate::{PageRenderer, RenderConfig, RenderRequest, RequestKind};
use std::sync::Arc;

/// The generation-0 stand-in a rebuilt table files an object under must not make the object a
/// second object: enumeration yielded it once per key, so a document recovered without a readable
/// page tree reported the page twice (noted in review of #5580).
///
/// And a later header for the same object number replaces the stand-in, so `N 0 R` cannot be left
/// pointing at a body the exact key no longer names.
#[test]
fn a_rebuilt_tables_generation_0_stand_in_is_not_a_second_object() {
    // No table, no `startxref`, and no readable page tree: the pages are recovered by looking for
    // objects that are pages, which is where a doubled object shows up as a doubled page.
    let pdf = "%PDF-1.4\n\
               1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
               3 99999 obj << /Type /Page /MediaBox [0 0 200 100] /Contents 4 0 R >> endobj\n\
               4 0 obj << /Length 0 >> stream\n\nendstream endobj\n\
               trailer << /Root 1 0 R >>\n\
               %%EOF\n";
    let mut r = PageRenderer::new(Arc::new(pdf.to_string().into_bytes()), RenderConfig::default());
    let first = r.render(RenderRequest { page: 0, kind: RequestKind::Pixels, tile: None, scale: 1.0, tag: 0, ..Default::default() });
    assert!(first.error.is_none(), "the page is recovered: {:?}", first.error);
    let second = r.render(RenderRequest { page: 1, kind: RequestKind::Pixels, tile: None, scale: 1.0, tag: 0, ..Default::default() });
    assert!(second.error.is_some(), "and it is one page, not two: page 2 must not exist");

    // Two headers for object 3, the second the one the exact key names: the stand-in follows it.
    // `(B)` is drawn by the later body, so the page that comes back says which one was read.
    let twice = "%PDF-1.4\n\
                 1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
                 2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
                 3 1 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 5 0 R >> endobj\n\
                 3 1 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 300 150] /Contents 5 0 R >> endobj\n\
                 5 0 obj << /Length 0 >> stream\n\nendstream endobj\n\
                 trailer << /Root 1 0 R >>\n\
                 %%EOF\n";
    let mut r = PageRenderer::new(Arc::new(twice.to_string().into_bytes()), RenderConfig::default());
    let page = r.render(RenderRequest { page: 0, kind: RequestKind::Pixels, tile: None, scale: 1.0, tag: 0, ..Default::default() });
    assert!(page.error.is_none(), "the page is found: {:?}", page.error);
    assert_eq!((page.width, page.height), (300, 150), "`3 0 R` reads the later body, as `3 1` does");
}

/// A file whose cross-reference table has to be rebuilt keeps an object whose header names a
/// generation the reference does not.
///
/// `poppler-85140-0.pdf` is 340 bytes with no table at all, and its one page's header reads
/// `3 18446744073709551616 obj` while the page tree points at `3 0 R`. Before #427 the digits
/// wrapped, and 2^64 wrapped to exactly 0, so the header read as `3 0 obj` and the file opened by
/// accident; once an overflowing integer became a real the object was unreachable and the file
/// stopped opening at all (#5580).
///
/// A rebuilt table has no revision history to tell two generations of an object apart -- the scan
/// already files objects found in object streams under generation 0 -- so the object number is
/// what identifies one. A readable generation that simply is not the one referenced
/// (`3 99999 obj`) was lost the same way, and is covered here too.
#[test]
fn a_rebuilt_table_finds_an_object_whose_header_names_another_generation() {
    for generation in [
        // The generation the reference names, which always worked.
        "0",
        // One that reads as an integer but is not the one referenced.
        "99999",
        // And one no generation may be: 2^64, which is what the reported file carries. A
        // generation number is at most 65,535 (ISO 32000-2 §7.5.4).
        "18446744073709551616",
    ] {
        // No table and no `startxref`, so the objects are recovered by scanning the file.
        let pdf = format!(
            "%PDF-1.4\n\
             1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
             2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
             3 {generation} obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] >> endobj\n\
             trailer << /Root 1 0 R >>\n\
             %%EOF\n"
        );
        let mut r = PageRenderer::new(Arc::new(pdf.into_bytes()), RenderConfig::default());
        let page = r.render(RenderRequest { page: 0, kind: RequestKind::Pixels, tile: None, scale: 1.0, tag: 0, ..Default::default() });
        assert!(page.error.is_none(), "generation {generation}: the page is found: {:?}", page.error);
        assert_eq!((page.width, page.height), (200, 100), "generation {generation}: and it is the page's own size");
    }

    // A stray number before a header (`42 3 0 obj`) is not a header, and must not cost the one
    // after it: the lenient read leaves the scan where it was when it fails (noted in review).
    let pdf = "%PDF-1.4\n\
               1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
               2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
               42 3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] >> endobj\n\
               trailer << /Root 1 0 R >>\n\
               %%EOF\n";
    let mut r = PageRenderer::new(Arc::new(pdf.to_string().into_bytes()), RenderConfig::default());
    let page = r.render(RenderRequest { page: 0, kind: RequestKind::Pixels, tile: None, scale: 1.0, tag: 0, ..Default::default() });
    assert!(page.error.is_none(), "the header after a stray number is found: {:?}", page.error);
    assert_eq!((page.width, page.height), (200, 100));
}
