//! A region's location is unsigned (ISO/IEC 14492 5.4.4), so one past `i32::MAX` is off the
//! page. The decoder took it for a signed one: a region at 0xFFFFFFFC came back onto the page
//! four pixels left of it, and a refinement anywhere past `i32::MAX` was refused, and the page
//! with it. And "GRREFERENCEDX 0, GRREFERENCEDY 0" (Table 35): a refinement of a region refines
//! it where it is, whatever the two locations say. Each stream is a page of 16 × 12 covered by
//! a generic region, then a region of 8 × 6 of one kind past `i32::MAX`, coded by the standard's
//! procedures, and decodes to that page alone; moved onto the page, the region draws. Vendored
//! hayro-jbig2 patches.

use std::sync::Arc;

use pdfcraft_render::{PageRenderer, RenderConfig, RenderRequest, RequestKind};

const PAGE: &str = "0000000030000100000013000000100000000c00000000000000004200000000000126000100000035000000100000000c0000000000000000040003fffdff02fefefed906aa2cb6ee4ccb4bc975d02669ca7a9c14c20c638f5a5e1bffac";

/// Each stream's segments, after the page of [`PAGE`].
const CASES: [(&str, &str); 6] = [
    // At 0xFFFFFFFC, 1.
    ("generic", "00000002260001000000220000000800000006fffffffc00000001000003fffdff02fefefe17c876ae6f77ffac"),
    // At 1, 0xFFFFFFFE, with its symbol dictionary.
    (
        "text",
        "000000020000010000001e000003fffdff02fefefe00000001000000014fdda14149cec477ed5fffac00000003062002010000001b000000080000000600000001fffffffe00001000000001a943ffac",
    ),
    // At 0xFFFFFFFC, 1, with its pattern dictionary.
    (
        "halftone",
        "000000021000010000000a000101000000011fffac00000003162002010000002e0000000800000006fffffffc0000000100000000000800000006000000000000000001000000d09301774485ffac",
    ),
    // At 0xFFFFFFFC, 1, reading the page there (7.4.7.4): 0s.
    ("refinement of the page", "000000022a00010000001e0000000800000006fffffffc000000010400ffffffff0bd98f188428ffac"),
    // Of an intermediate region at the same place (7.4.7.5), 1, 0xFFFFFFFE.
    (
        "refinement of a region",
        "0000000224000100000023000000080000000600000001fffffffe000003fffdff02fefefe3d81322da16b7fffac000000032a2002010000001e000000080000000600000001fffffffe0000ffffffffe29946b82229ffac",
    ),
    // Of an intermediate refinement of an intermediate region, all at 0xFFFFFFFC, 1.
    (
        "refinement of a refinement",
        "00000002240001000000230000000800000006fffffffc00000001000003fffdff02fefefecdfd921ec8c47fffac00000003282002010000001e0000000800000006fffffffc000000010000ffffffff903cdb447a47ffac000000042a2003010000001e0000000800000006fffffffc000000010000ffffffffdcd6078cab86ffac",
    ),
];

fn hex(text: &str) -> Vec<u8> {
    (0..text.len() / 2).map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap()).collect()
}

/// The segments behind one 16 × 12 page, one image drawn 20 pixels to the image pixel.
fn render(segments: &str) -> Vec<u8> {
    let jbig2 = [hex(PAGE), hex(segments)].concat();
    let content = b"q 320 0 0 240 5 5 cm /Im1 Do Q";
    let mut pdf = b"%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 330 250] /Contents 4 0 R /Resources << /XObject << /Im1 5 0 R >> >> >> endobj\n".to_vec();
    pdf.extend_from_slice(format!("4 0 obj << /Length {} >> stream\n", content.len()).as_bytes());
    pdf.extend_from_slice(content);
    pdf.extend_from_slice(b"\nendstream endobj\n");
    pdf.extend_from_slice(
        format!("5 0 obj << /Type /XObject /Subtype /Image /Width 16 /Height 12 /BitsPerComponent 1 /ColorSpace /DeviceGray /Filter /JBIG2Decode /Length {} >> stream\n", jbig2.len())
            .as_bytes(),
    );
    pdf.extend_from_slice(&jbig2);
    pdf.extend_from_slice(b"\nendstream endobj\ntrailer << /Root 1 0 R >>\n%%EOF\n");
    let mut r = PageRenderer::new(Arc::new(pdf), RenderConfig::default());
    let page = r.render(RenderRequest { page: 0, kind: RequestKind::Pixels, tile: None, scale: 1.0, tag: 0, preview: false });
    assert!(page.error.is_none(), "{:?}", page.error);
    page.rgba.to_vec()
}

#[test]
fn a_region_located_past_i32_max_is_off_the_page() {
    let page = render("");
    assert!(page.as_chunks::<4>().0.iter().any(|p| p[0] < 128), "the page has ink");
    for (kind, segments) in CASES {
        assert_eq!(render(segments), page, "{kind}");
        // Moved onto the page, to 4, 1 or 1, 2, the same regions draw: they decode, and are
        // left out for where they are.
        let (off, on) = [("fffffffc00000001", "0000000400000001"), ("00000001fffffffe", "0000000100000002")]
            .into_iter()
            .find(|(off, _)| segments.contains(off))
            .unwrap();
        assert_ne!(render(&segments.replace(off, on)), page, "{kind} on the page");
    }
}

#[test]
fn a_refinement_of_a_region_refines_it_where_it_is() {
    // A refinement at 2, 0 of an intermediate region at 0x80000000, 0. A refinement of a
    // region refines it where it is, "GRREFERENCEDX 0, GRREFERENCEDY 0" (Table 35), and the two
    // should be at one place (7.4.7.5). Where they aren't, it decodes as it does where they are.
    const ELSEWHERE: &str = "000000022400010000002300000008000000068000000000000000000003fffdff02fefefe1bca3149568cdfffac000000032a2002010000001e000000080000000600000002000000000000ffffffff784a909cc761ffac";
    let refined = render(ELSEWHERE);
    assert_eq!(refined, render(&ELSEWHERE.replace("8000000000000000", "0000000200000000")), "the region at 2, 0 too");
    assert_ne!(refined, render(""), "drawn");
}
