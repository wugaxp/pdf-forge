//! Regression tests for objects that hold only a reference: they stand for what that names, and a
//! reference that only leads back to itself holds no number, so the read ends there and the
//! affected value falls back (hayro-syntax (33); M2 "a reference to a reference is what it
//! names", "a reference in /Decode, /W or a palette that leads back to itself ends").

use std::sync::Arc;

use pdfcraft_render::{PageRenderer, RenderConfig, RenderRequest, RequestKind};

/// An object that holds only a reference stands for what that names, stored on its own or in an
/// object stream. Read as a number it was the reference's own object number: here 8 names 7, 7
/// names 6 and 6 holds 1, and that read as 7, which drew white. A chain past the limit, and so a
/// cycle, reads as a missing object does.
#[test]
fn a_reference_to_a_reference_is_what_it_names() {
    let file = |decode: &str, objects: &str| -> Vec<u8> {
        let content = "1 0 0 rg 0 0 200 200 re f q 200 0 0 200 0 0 cm /Im Do Q";
        format!(
            "%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
                 2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
                 3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << /XObject << /Im 5 0 R >> >> /Contents 4 0 R >> endobj\n\
                 4 0 obj << /Length {} >> stream\n{content}\nendstream endobj\n\
                 5 0 obj << /Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray /Decode {decode} /Filter /ASCIIHexDecode /Length 3 >> stream\n40>\nendstream endobj\n\
                 {objects}\n\
                 trailer << /Root 1 0 R >>\n%%EOF",
            content.len()
        )
        .into_bytes()
    };
    let draw = |bytes: Vec<u8>| -> [u8; 4] {
        let page = PageRenderer::new(Arc::new(bytes), RenderConfig::default()).render(RenderRequest {
            page: 0,
            kind: RequestKind::Pixels,
            tile: None,
            scale: 1.0,
            tag: 0,
            preview: false,
        });
        assert!(page.error.is_none(), "{:?}", page.error);
        let start = (100 * page.width as usize + 100) * 4;
        let mut pixel = [0; 4];
        pixel.copy_from_slice(page.rgba.get(start..start + 4).expect("centre pixel"));
        pixel
    };
    let grey = draw(file("[1 0]", ""));
    assert_eq!(grey, [191, 191, 191, 255]);

    let chain = "6 0 obj 1 endobj 7 0 obj 6 0 R endobj 8 0 obj 7 0 R endobj";
    assert_eq!(draw(file("[8 0 R 0]", chain)), grey, "stored on their own");
    let doc = pdfcraft_cos::Document::open(Arc::new(file("[8 0 R 0]", chain))).unwrap();
    let packed = pdfcraft_cos::write_full(&doc, &pdfcraft_cos::SaveOptions::default()).unwrap();
    assert!(packed.windows(7).any(|w| w == b"/ObjStm"), "the save packs them");
    assert_eq!(draw(packed), grey, "stored in an object stream");
    assert_eq!(draw(file("9 0 R", "9 0 obj 10 0 R endobj 10 0 obj [1 0] endobj")), grey, "not only numbers");
    let commented = "6 0 obj 1 endobj 7 0 obj 6 %c\n0 R endobj 8 0 obj 7 0 %c\nR endobj";
    assert_eq!(draw(file("[8 %c\n0 R 0]", commented)), grey, "a comment counts as white space");

    let links = |n: usize| -> String {
        let links: String = (0..n).map(|i| format!("{} 0 obj {} 0 R endobj\n", 10 + i, 11 + i)).collect();
        format!("{links}{} 0 obj 1 endobj", 10 + n)
    };
    let missing = draw(file("[99 0 R 0]", ""));
    assert_ne!(missing, grey);
    assert_eq!(draw(file("[10 0 R 0]", &links(32))), grey, "32 references are followed");
    assert_eq!(draw(file("[10 0 R 0]", &links(33))), missing, "33 aren't");
    assert_eq!(draw(file("[6 0 R 0]", "6 0 obj 6 0 R endobj")), missing, "nor is a cycle");
}

/// An image's `/Decode` pairs can have a reference at the start of a pair. Its read took that for
/// the whole pair, found no pair there, and ended the array, so the image didn't draw at all.
/// A reference that only leads back to itself holds no number, and reads as one that names
/// nothing does.
#[test]
fn a_decode_array_with_references_in_it_is_read() {
    let render = |width_of: &str, decode: &str, space: &str, data: &str| -> [u8; 4] {
        let content = "1 0 0 rg 0 0 200 200 re f q 200 0 0 200 0 0 cm /Im Do Q";
        let bytes = format!(
            "%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
                 2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
                 3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << /XObject << /Im 5 0 R >> >> /Contents 4 0 R >> endobj\n\
                 4 0 obj << /Length {} >> stream\n{content}\nendstream endobj\n\
                 5 0 obj << /Type /XObject /Subtype /Image /Width {width_of} /Height 1 /BitsPerComponent 8 /ColorSpace {space} /Decode {decode} /Filter /ASCIIHexDecode /Length {} >> stream\n{data}\nendstream endobj\n\
                 6 0 obj 1 endobj\n\
                 7 0 obj 0 endobj\n\
                 8 0 obj 8 0 R endobj\n\
                 9 0 obj 10 0 R endobj\n\
                 10 0 obj 9 0 R endobj\n\
                 trailer << /Root 1 0 R >>\n%%EOF",
            content.len(),
            data.len()
        )
        .into_bytes();
        let page = PageRenderer::new(Arc::new(bytes), RenderConfig::default()).render(RenderRequest {
            page: 0,
            kind: RequestKind::Pixels,
            tile: None,
            scale: 1.0,
            tag: 0,
            preview: false,
        });
        assert!(page.error.is_none(), "{decode}: {:?}", page.error);
        let start = (100 * page.width as usize + 100) * 4;
        let mut pixel = [0; 4];
        pixel.copy_from_slice(page.rgba.get(start..start + 4).expect("centre pixel"));
        pixel
    };
    let grey = render("1", "[1 0]", "/DeviceGray", "40>");
    assert_eq!(grey, [191, 191, 191, 255], "the direct form inverts the sample");
    for decode in ["[6 0 R 0]", "[1 7 0 R]", "[6 0 R 7 0 R]"] {
        assert_eq!(render("1", decode, "/DeviceGray", "40>"), grey, "{decode}");
    }
    let rgb = render("1", "[1 0 1 0 1 0]", "/DeviceRGB", "204060>");
    for decode in ["[6 0 R 0 1 0 1 0]", "[1 0 6 0 R 0 1 0]", "[1 0 1 0 6 0 R 0]", "[6 0 R 7 0 R 6 0 R 7 0 R 6 0 R 7 0 R]"] {
        assert_eq!(render("1", decode, "/DeviceRGB", "204060>"), rgb, "{decode}");
    }
    // A reference that only leads back to itself holds no number, and reads as one that names
    // nothing does.
    let missing = render("1", "[99 0 R 0]", "/DeviceGray", "40>");
    for decode in ["[8 0 R 0]", "[1 8 0 R]", "[9 0 R 0]", "[1 9 0 R]", "[8 0 R 9 0 R]"] {
        assert_eq!(render("1", decode, "/DeviceGray", "40>"), missing, "{decode}");
    }
}

/// The lookup table of an `/Indexed` space is a string or a stream, and any part of the space can
/// be indirect (ISO 32000-2 §8.6.6.3, §7.3.10). A table in an indirect string was lost: reading it
/// as a stream used up the reference, so the space couldn't be read and drew in grey.
#[test]
fn an_indexed_lookup_table_is_read_in_every_legal_form() {
    let render = |space: &str, content: &str, extra: &str| -> [u8; 4] {
        let bytes = format!(
            "%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
                 2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
                 3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << /ColorSpace << /I {space} >> /XObject << /Im 9 0 R >> >> /Contents 4 0 R >> endobj\n\
                 4 0 obj << /Length {} >> stream\n{content}\nendstream endobj\n\
                 5 0 obj <000000FF0000> endobj\n\
                 6 0 obj << /Filter /ASCIIHexDecode /Length 13 >> stream\n000000FF0000>\nendstream endobj\n\
                 7 0 obj /DeviceRGB endobj\n\
                 8 0 obj 1 endobj\n\
                 {extra}\n\
                 trailer << /Root 1 0 R >>\n%%EOF",
            content.len()
        )
        .into_bytes();
        let page = PageRenderer::new(Arc::new(bytes), RenderConfig::default()).render(RenderRequest {
            page: 0,
            kind: RequestKind::Pixels,
            tile: None,
            scale: 1.0,
            tag: 0,
            preview: false,
        });
        assert!(page.error.is_none(), "{space}: {:?}", page.error);
        let start = (100 * page.width as usize + 100) * 4;
        let mut pixel = [0; 4];
        pixel.copy_from_slice(page.rgba.get(start..start + 4).expect("centre pixel"));
        pixel
    };
    let paint = "/I cs 1 sc 0 0 200 200 re f";
    // One byte of index 1, as an image in the same space: the image path reads it too.
    let image = "9 0 obj << /Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace [/Indexed /DeviceRGB 1 5 0 R] /Filter /ASCIIHexDecode /Length 3 >> stream\n01>\nendstream endobj";
    for space in [
        "[/Indexed /DeviceRGB 1 <000000FF0000>]",
        "[/Indexed /DeviceRGB 1 5 0 R]",
        "[/Indexed /DeviceRGB 1 6 0 R]",
        "[/Indexed 7 0 R 8 0 R 5 0 R]",
        "[/I /DeviceRGB 1 5 0 R]",
    ] {
        assert_eq!(render(space, paint, ""), [255, 0, 0, 255], "{space}");
    }
    let indirect = "10 0 obj [/Indexed /DeviceRGB 1 5 0 R] endobj";
    assert_eq!(render("10 0 R", paint, indirect), [255, 0, 0, 255], "the whole space by reference");
    assert_eq!(render("/DeviceRGB", "q 200 0 0 200 0 0 cm /Im Do Q", image), [255, 0, 0, 255], "an image's table by reference");
    // What's neither table form leaves the space unreadable, as a missing table does.
    for space in ["[/Indexed /DeviceRGB 1 8 0 R]", "[/Indexed /DeviceRGB 1 99 0 R]", "[/Indexed /DeviceRGB 1]"] {
        let _ = render(space, paint, "");
    }
    // So does a table that only leads back to itself, and the read of it ends.
    let cycle = "11 0 obj 11 0 R endobj 12 0 obj 13 0 R endobj 13 0 obj 12 0 R endobj";
    for space in ["[/Indexed /DeviceRGB 1 11 0 R]", "[/Indexed /DeviceRGB 1 12 0 R]"] {
        let _ = render(space, paint, cycle);
    }
}

/// The `crates/create` twin (`a_stencil_masks_decode_array_can_hold_references` there) is about
/// what an exported mask looks like; this is its render-side form. A reference in a stencil
/// mask's `/Decode` that only leads back to itself holds no number: the read ends, and the mask
/// comes out one way round or the other, never garbled and never endless.
#[test]
fn a_stencil_masks_decode_array_that_only_refers_to_itself_draws_one_way_round() {
    let render = |decode: &str| -> [u8; 4] {
        // Red page, and the mask painted in white over it: the sample row `F0` has its first four
        // samples 1 and its last four 0, so the centre of the stretched image is a 0 sample.
        let content = "1 0 0 rg 0 0 100 100 re f q 1 1 1 rg 100 0 0 100 0 0 cm /Im Do Q";
        let bytes = format!(
            "%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
                 2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
                 3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 10 0 R /Resources << /XObject << /Im 4 0 R >> >> >> endobj\n\
                 4 0 obj << /Subtype /Image /ImageMask true /Width 8 /Height 1 /BitsPerComponent 1 /Decode {decode} /Filter /ASCIIHexDecode /Length 3 >> stream\nF0>\nendstream endobj\n\
                 5 0 obj 1 endobj\n6 0 obj 0 endobj\n7 0 obj 7 0 R endobj\n8 0 obj 9 0 R endobj\n9 0 obj 8 0 R endobj\n\
                 10 0 obj << /Length {} >> stream\n{content}\nendstream endobj\n\
                 trailer << /Root 1 0 R >>\n%%EOF",
            content.len()
        )
        .into_bytes();
        let page = PageRenderer::new(Arc::new(bytes), RenderConfig::default()).render(RenderRequest {
            page: 0,
            kind: RequestKind::Pixels,
            tile: None,
            scale: 1.0,
            tag: 0,
            preview: false,
        });
        assert!(page.error.is_none(), "{decode}: {:?}", page.error);
        let start = (50 * page.width as usize + 50) * 4;
        let mut pixel = [0; 4];
        pixel.copy_from_slice(page.rgba.get(start..start + 4).expect("centre pixel"));
        pixel
    };
    // A reference that only leads back to itself holds no number. The read ends, and the image
    // comes out one way round or the other: the mask paints (white at the 0 sample) or it does
    // not (the red under it shows).
    let (painted, unpainted) = ([255, 255, 255, 255], [255, 0, 0, 255]);
    for decode in ["[7 0 R 0]", "[1 7 0 R]", "[8 0 R 0]", "[1 8 0 R]", "[7 0 R 8 0 R]"] {
        let pixel = render(decode);
        assert!(pixel == painted || pixel == unpainted, "{decode}: garbled mask: {pixel:?}");
    }
    // With the numbers readable the mask paints, as the direct form does.
    assert_eq!(render("[0 5 0 R]"), painted, "the decode pairs read");
}
