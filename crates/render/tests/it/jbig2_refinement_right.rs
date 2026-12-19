//! A refinement whose reference is offset right of it (GRREFERENCEDX above 0, as a refined text
//! instance has from a wider bitmap, ISO/IEC 14492 Table 12, and a refined symbol from an RDX
//! above 0, Table 18) reads the reference from its first column. Left of the reference the
//! decoder emptied what it had read of it, and at its first column didn't read it again, so its
//! first 32 columns read as 0: such a refinement decoded to other pixels than were coded, or
//! failed. Each stream is a refinement coded by the standard's procedures on a page of its own
//! size, and decodes to its picture, `#` for black. Vendored hayro-jbig2 patch.

use std::sync::Arc;

use pdfcraft_render::{PageRenderer, RenderConfig, RenderRequest, RequestKind};

fn hex(text: &str) -> Vec<u8> {
    (0..text.len() / 2).map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap()).collect()
}

/// The stream as one image of `w` × `h`, drawn 20 pixels to the image pixel; page 1 as
/// premultiplied RGBA at 1:1.
fn render(jbig2: &[u8], w: u32, h: u32) -> Vec<u8> {
    let content = format!("q {} 0 0 {} 5 5 cm /Im1 Do Q", 20 * w, 20 * h);
    let mut pdf = format!("%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] /Contents 4 0 R /Resources << /XObject << /Im1 5 0 R >> >> >> endobj\n", 20 * w + 10, 20 * h + 10).into_bytes();
    pdf.extend_from_slice(format!("4 0 obj << /Length {} >> stream\n", content.len()).as_bytes());
    pdf.extend_from_slice(content.as_bytes());
    pdf.extend_from_slice(b"\nendstream endobj\n");
    pdf.extend_from_slice(
        format!("5 0 obj << /Type /XObject /Subtype /Image /Width {w} /Height {h} /BitsPerComponent 1 /ColorSpace /DeviceGray /Filter /JBIG2Decode /Length {} >> stream\n", jbig2.len())
            .as_bytes(),
    );
    pdf.extend_from_slice(jbig2);
    pdf.extend_from_slice(b"\nendstream endobj\ntrailer << /Root 1 0 R >>\n%%EOF\n");
    let mut r = PageRenderer::new(Arc::new(pdf), RenderConfig::default());
    let page = r.render(RenderRequest { page: 0, kind: RequestKind::Pixels, tile: None, scale: 1.0, tag: 0, preview: false });
    assert!(page.error.is_none(), "{:?}", page.error);
    page.rgba.to_vec()
}

/// What the image decoded to: each image pixel's middle, `#` for black and `.` for white.
fn as_picture(rendered: &[u8], w: u32, h: u32) -> Vec<String> {
    let stride = 20 * w + 10;
    (0..h)
        .map(|y| {
            (0..w)
                .map(|x| {
                    let at = (((20 * y + 15) * stride + 20 * x + 15) as usize) * 4;
                    if rendered[at] < 128 { '#' } else { '.' }
                })
                .collect()
        })
        .collect()
}

#[test]
fn a_refinement_reads_a_reference_right_of_it_from_its_first_column() {
    let cases: [(&str, &str, &[&str]); 4] = [
        (
            "a text instance of an 8 × 6 symbol refined 6 wider: 3 right, template 0",
            "00000000300001000000130000000e000000060000000000000000420000000000010000010000001d000003fffdff02fefefe00000001000000014fdd3dba48bdddde35ffac00000002062001010000002c0000000e000000060000000000000000040012ffffffff00000001a96b4a6b78b7fc094fadde1b3e881fffac",
            &[".#.#.#....#...", "##.###....##.#", ".###...###..#.", "#.......#...#.", "#.####.#...#..", "#.##...###.#.."],
        ),
        (
            "refined 2 wider and 2 taller, RDX and RDY 1: 2 right, 2 down, template 1",
            "00000000300001000000130000000a000000080000000000000000420000000000010000010000001d000003fffdff02fefefe00000001000000014fdd9c52d3ea827a43ffac0000000206200101000000280000000a00000008000000000000000004801200000001a96c00cdac6dd5f6f848ce872411cfffac",
            &["####.##...", "####..####", "####..##..", "...##...#.", "#......#..", "..#.....#.", "##....####", ".#........"],
        ),
        (
            "a symbol refined in a symbol dictionary, RDX 5, RDY −1, template 0 with its AT pixels moved",
            "00000000300001000000130000000c000000060000000000000000420000000000010000010000001e000003fffdff02fefefe00000001000000014fdda13efc4029efc95fffac000000020020010100000027000203fffdff02fefefefeff010100000001000000014fc98c352dd84a906f120ffb49793fffac00000003062002010000001b0000000c00000006000000000000000004001000000001a943ffac",
            &["#.#.##.#.###", "..#.#.....##", "##..#...#...", "..##....##..", "##.#.##.####", ".#..#####..#"],
        ),
        (
            "a text instance of a 40 × 5 symbol refined 2 wider, RDX 1: 2 right, across a word, template 0",
            "00000000300001000000130000002a0000000500000000000000004200000000000100000100000031000003fffdff02fefefe00000001000000015240f590d953ae3f4069dede672090d4d61b377906d3f41aafa4f77107ffac00000002062001010000003c0000002a000000050000000000000000040012ffffffff00000001a96c0b9386d4b140486bdc3673dbd031490e468c7f7813d19068ab04a79cbfffac",
            &[
                "##.#.#..##.##.#####.#....#.#.#..#..######.",
                ".#.#..###....#..##.#..#.####.#..#.###...##",
                ".#.#......#....#####....#...###...#####...",
                "#...##.##.......#...###.###...##..##.###.#",
                "..#..###..###..#...#.......##.#........##.",
            ],
        ),
    ];
    for (form, stream, expected) in cases {
        let (w, h) = (expected[0].len() as u32, expected.len() as u32);
        assert_eq!(as_picture(&render(&hex(stream), w, h), w, h), expected, "{form}");
    }
}
