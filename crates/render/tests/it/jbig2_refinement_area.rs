//! A refinement of the page refines "the current contents of the page buffer, restricted to the
//! area of the page buffer specified by this segment's region segment information field"
//! (ISO/IEC 14492 7.4.7.4), at an offset of 0 (Table 35), and reads 0 outside that area
//! (6.3.5.2). The decoder read the page around the area too, and refused a refinement wider or
//! taller than the page. A refinement of another region refines that region, not the page. And
//! a reference 32 or more left of a refinement (GRREFERENCEDX below −31, as a symbol refined
//! with an RDX below −31 has, Table 18) is read from where each row starts in it: each row's
//! first context read 0 for the reference column it starts at, and from 33 left for the one
//! before it too. Each stream is coded by the standard's procedures and decodes to its
//! picture, `#` for black. Vendored hayro-jbig2 patch.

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
fn a_refinement_refines_the_page_in_its_area_and_any_reference_where_it_is() {
    let cases: [(&str, &str, &[&str]); 5] = [
        (
            "a 48 × 6 page a generic region has inked, refined at 33: ink on both sides of the area, template 0",
            "000000003000010000001300000030000000060000000000000000420000000000012600010000004100000030000000060000000000000000040003fffdff02fefefe331433558a5c5056cf412003ec9a38164df39bd4463b9331502c4fb1c267ab77b665aa5962ffac000000022a0001000000210000000c0000000600000021000000000400ffffffff9a6c35bbeee221f687ffac",
            &[
                ".#..##.######..#.#..#####.##..#........##.##..##",
                ".#..####.####.#...###.##.##.#.#.....#.#.####.###",
                "##.#......#..#....#..#.###.#..#.#####.###.######",
                "......#....###.#.##..#.##........#.#.#...#####..",
                "#.##..###.#.#.##.....#...#.#..#.##.#..#...#...#.",
                ".###...#..#..#..##..#.#..#####.#.##.......###.##",
            ],
        ),
        (
            "a 24 × 8 inked page refined at 5, 1, template 1",
            "000000003000010000001300000018000000080000000000000000420000000000012600010000003500000018000000080000000000000000040003fffdff02fefefeb1e133cb8bcbb8510e81d219bb880dfb40a311dc5c298819efffac000000022a00010000001b0000000a0000000500000005000000010401e55c0078dcd30fffac",
            &[
                "#.##.##...##....##.##..#",
                "#.##.##...#.####..##..#.",
                "##..##.##...#...###..#.#",
                ".....#.#.##.#...###....#",
                "..#.#...#.#...#.#...##.#",
                "....######...#.####....#",
                "..######..##.#.#..##.#..",
                "...#..##.####.#..##...#.",
            ],
        ),
        (
            "a 16 × 5 inked page refined by a region 4 wider than it, template 0",
            "000000003000010000001300000010000000050000000000000000420000000000012600010000002600000010000000050000000000000000040003fffdff02fefefe22e5e253a429cbf2c701ffac000000022a000100000023000000140000000500000000000000000400ffffffff3afa516532bbe3d481926fffac",
            &[".#.#.#.#..#.#.#.", "##.####..###...#", "..####.#..####.#", ".###.#.....#..#.", "#.###..#########"],
        ),
        (
            "an intermediate region at 4, 1 on an inked 20 × 8 page, refined there (OR): the region, not the page, template 0",
            "000000003000010000001300000014000000080000000000000000420000000000012600010000003000000014000000080000000000000000040003fffdff02fefefeb91e434e1726ca89ed06c2bffb0fe5fa7fccc80fffac00000002240001000000230000000a000000050000000400000001000003fffdff02fefefece7a9826ba81bfffac000000032a2002010000001e0000000a0000000500000004000000010000ffffffffd046ee6f6190ffac",
            &[
                "#.#.#....#.#...#....",
                "##..#.#.#.##.....##.",
                "##.#.#.#.#.###.##...",
                "###.##.####..###.#.#",
                "...#.###..###.#.#..#",
                "#...#######.#...####",
                "..##.##...#..##..#.#",
                "#...##...#.##....#..",
            ],
        ),
        (
            "a symbol refined in a symbol dictionary from a 40 × 6 one, RDX −33: 33 left, template 1",
            "0000000030000100000013000000070000000600000000000000004200000000000100000100000036000003fffdff02fefefe00000001000000014f913296209e2187f37bddb8589c8beb7d70109de7124ebe47d04914ef7e655c3c4cffac00000002002001010000001f100203fffdff02fefefe00000001000000014fe451a27bddf49f7ef7e7ffac00000003062002010000001b0000000700000006000000000000000004001000000001a943ffac",
            &[".####.#", ".##..##", "......#", "...#..#", "#.#.###", "....##."],
        ),
    ];
    for (form, stream, expected) in cases {
        let (w, h) = (expected[0].len() as u32, expected.len() as u32);
        assert_eq!(as_picture(&render(&hex(stream), w, h), w, h), expected, "{form}");
    }
}
