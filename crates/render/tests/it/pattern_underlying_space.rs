//! An uncoloured tiling pattern takes its colour from the space the page paints in
//! (ISO 32000-2 8.7.3.2). A `/Pattern` colour space names that space as its underlying space:
//! `[/Pattern /DeviceCMYK]` paints the pattern's components as CMYK. The family name used to be
//! read twice, which took the underlying space when it was a name or a reference, and the
//! components were then read as RGB: a cyan came out red (hayro-interpret patch 72).

use std::sync::Arc;

use pdfcraft_render::{PageRenderer, RenderConfig, RenderRequest, RequestKind};

/// One 100 × 100 point page filled edge to edge with the uncoloured pattern `/P1`: `space` names
/// the underlying space the `components` in `scn` are given in.
fn page_pdf(space: &str, components: &str) -> Vec<u8> {
    let content = format!("/Cs1 cs {components} /P1 scn 0 0 100 100 re f");
    let cell = "0 0 100 100 re f";
    format!(
        "%PDF-1.7
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Resources << /ColorSpace << /Cs1 {space} >> /Pattern << /P1 5 0 R >> >> >> endobj
4 0 obj << /Length {} >> stream
{content}
endstream endobj
5 0 obj << /Type /Pattern /PatternType 1 /PaintType 2 /TilingType 1 /BBox [0 0 100 100] /XStep 100 /YStep 100 /Resources << >> /Length {} >> stream
{cell}
endstream endobj
6 0 obj /DeviceCMYK endobj
trailer << /Root 1 0 R >>
%%EOF",
        content.len(),
        cell.len()
    )
    .into_bytes()
}

/// The centre pixel of the rendered page.
fn centre_rgba(space: &str, components: &str) -> [u8; 4] {
    let mut r = PageRenderer::new(Arc::new(page_pdf(space, components)), RenderConfig::default());
    let page = r.render(RenderRequest { page: 0, kind: RequestKind::Pixels, tile: None, scale: 1.0, tag: 0, ..Default::default() });
    assert!(page.error.is_none(), "{:?}", page.error);
    let (w, h) = (page.width as usize, page.height as usize);
    let i = ((h / 2) * w + w / 2) * 4;
    [page.rgba[i], page.rgba[i + 1], page.rgba[i + 2], page.rgba[i + 3]]
}

#[test]
fn an_uncoloured_pattern_takes_its_colour_from_the_underlying_space() {
    // The same components in a DeviceRGB pattern space are the control: device RGB paints them
    // unchanged, and a lost underlying space painted every component list as RGB.
    let as_rgb = centre_rgba("[/Pattern /DeviceRGB]", "1 0 0");
    assert!(as_rgb[0] > 225 && as_rgb[1] < 30 && as_rgb[2] < 30, "an RGB red comes out red: {as_rgb:?}");
    // CMYK cyan (1, 0, 0, 0) converts through the display profile, which keeps no red in it. Read
    // as RGB, its first component made it the red above — the direct name case.
    let cyan = centre_rgba("[/Pattern /DeviceCMYK]", "1 0 0 0");
    assert!(cyan[0] < 30 && cyan[2] > 150, "a cyan comes out cyan: {cyan:?}");
    // The same loss with the underlying space given by reference.
    let cyan = centre_rgba("[/Pattern 6 0 R]", "1 0 0 0");
    assert!(cyan[0] < 30 && cyan[2] > 150, "a referenced space paints the same: {cyan:?}");
    // CMYK red (0, 1, 1, 0) is the reverse case: read as RGB it drew as the cyan it spells there.
    let red = centre_rgba("[/Pattern /DeviceCMYK]", "0 1 1 0");
    assert!(red[0] > 150 && red[1] < 80 && red[2] < 80, "a red comes out red: {red:?}");
}
