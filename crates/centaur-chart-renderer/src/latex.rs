//! Validation and SVG rendering for LaTeX math expressions using `latex-rust`.

use std::sync::OnceLock;

use latex_rust::{
    BoxContent, Color, Dim, MathBox, MathFont, MathStyle, SvgOptions, layout_with_em_size_pt,
    parse, render_svg,
};

pub const MAX_LATEX_BYTES: usize = 16 * 1024;
pub const MAX_LAYOUT_BOXES: usize = 20_000;
pub const MIN_FONT_SIZE_PT: f64 = 6.0;
pub const MAX_FONT_SIZE_PT: f64 = 144.0;
pub const DEFAULT_FONT_SIZE_PT: f64 = 24.0;
pub const MIN_PADDING_PT: f64 = 0.0;
pub const MAX_PADDING_PT: f64 = 128.0;
pub const DEFAULT_PADDING_PT: f64 = 16.0;
pub const MAX_OUTPUT_DIMENSION_PT: f64 = 2_000.0;
pub const MAX_PNG_PIXELS: f64 = 16_000_000.0;
pub const MAX_SVG_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_COLOR: &str = "#111827";
pub const DEFAULT_BACKGROUND: &str = "#F8F9FA";

const PT_TO_PX: f64 = 96.0 / 72.0;

static MATH_FONT: OnceLock<Result<MathFont, String>> = OnceLock::new();

fn math_font() -> Result<&'static MathFont, String> {
    MATH_FONT
        .get_or_init(|| MathFont::stix_two_math().map_err(|err| err.to_string()))
        .as_ref()
        .map_err(Clone::clone)
}

#[derive(Debug)]
pub enum LatexError {
    InvalidInput(String),
    CompileFailed(String),
    Internal(String),
}

#[derive(Clone, Debug)]
pub struct PreparedLatex {
    pub source: String,
    pub display: bool,
    pub font_size_pt: f64,
    pub color: Color,
    pub background: Option<String>,
    pub padding_pt: f64,
}

pub fn prepare_latex(
    raw: &str,
    display: bool,
    font_size_pt: f64,
    color: &str,
    background: &str,
    padding_pt: f64,
) -> Result<PreparedLatex, LatexError> {
    if raw.len() > MAX_LATEX_BYTES {
        return Err(LatexError::InvalidInput(format!(
            "latex exceeds the {MAX_LATEX_BYTES}-byte limit"
        )));
    }

    let source = strip_outer_math_delimiters(raw.trim()).trim();
    if source.is_empty() {
        return Err(LatexError::InvalidInput(
            "latex expression must not be empty".to_owned(),
        ));
    }

    if !font_size_pt.is_finite() || !(MIN_FONT_SIZE_PT..=MAX_FONT_SIZE_PT).contains(&font_size_pt) {
        return Err(LatexError::InvalidInput(format!(
            "font_size must be between {MIN_FONT_SIZE_PT} and {MAX_FONT_SIZE_PT}"
        )));
    }

    if !padding_pt.is_finite() || !(MIN_PADDING_PT..=MAX_PADDING_PT).contains(&padding_pt) {
        return Err(LatexError::InvalidInput(format!(
            "padding must be between {MIN_PADDING_PT} and {MAX_PADDING_PT}"
        )));
    }

    let color = parse_hex_color(color).ok_or_else(|| {
        LatexError::InvalidInput("color must be a hex color like #111827 or #000".to_owned())
    })?;

    let bg_trimmed = background.trim();
    let background = if bg_trimmed.eq_ignore_ascii_case("transparent") {
        None
    } else {
        let bg_color = parse_hex_color(bg_trimmed).ok_or_else(|| {
            LatexError::InvalidInput(
                "background must be \"transparent\" or a hex color like #F8F9FA".to_owned(),
            )
        })?;
        Some(bg_color.css_hex())
    };

    Ok(PreparedLatex {
        source: source.to_owned(),
        display,
        font_size_pt,
        color,
        background,
        padding_pt,
    })
}

pub fn render_latex_svg(
    prepared: &PreparedLatex,
    png_scale: Option<f32>,
) -> Result<String, LatexError> {
    let font = math_font().map_err(LatexError::Internal)?;

    let mut options = SvgOptions::new();
    options.font_size_pt = Dim::ratio((prepared.font_size_pt * 100.0).round() as i64, 100);
    options.color = prepared.color;
    options.display = prepared.display;

    let ast = parse(&prepared.source).map_err(|err| LatexError::CompileFailed(err.to_string()))?;
    let style = if options.display {
        MathStyle::Display
    } else {
        MathStyle::Text
    };
    let tree = layout_with_em_size_pt(&ast, font, style, &options.font_size_pt)
        .map_err(|err| LatexError::CompileFailed(err.to_string()))?;

    check_layout_limits(&tree, prepared.font_size_pt, prepared.padding_pt, png_scale)?;

    let raw_svg = render_svg(&tree, font, &options)
        .map_err(|err| LatexError::CompileFailed(err.to_string()))?;

    apply_canvas(
        &raw_svg,
        prepared.padding_pt,
        prepared.background.as_deref(),
        png_scale,
    )
}

fn dim_to_f64(dim: &Dim) -> Option<f64> {
    let (num, den) = dim.as_ratio()?;
    if den == 0 {
        return None;
    }
    let val = (num as f64) / (den as f64);
    val.is_finite().then_some(val)
}

fn check_layout_limits(
    tree: &MathBox,
    font_size_pt: f64,
    padding_pt: f64,
    png_scale: Option<f32>,
) -> Result<(), LatexError> {
    let mut stack = vec![tree];
    let mut boxes = 0usize;
    while let Some(bx) = stack.pop() {
        boxes += 1;
        if boxes > MAX_LAYOUT_BOXES {
            return Err(LatexError::InvalidInput(format!(
                "expression exceeds maximum layout complexity of {MAX_LAYOUT_BOXES} elements"
            )));
        }
        match &bx.content {
            BoxContent::HList(items) | BoxContent::VList(items) | BoxContent::Overlap(items) => {
                stack.extend(items.iter());
            }
            BoxContent::Color(_, inner) | BoxContent::BackColor(_, inner) => {
                stack.push(inner);
            }
            BoxContent::Frame { inner, .. } => {
                stack.push(inner);
            }
            BoxContent::Empty
            | BoxContent::Rule
            | BoxContent::Glyph { .. }
            | BoxContent::Kern(_)
            | BoxContent::Line { .. } => {}
        }
    }

    let width_pt = dim_to_f64(&tree.width)
        .map(|w| w * font_size_pt + 2.0 * padding_pt)
        .ok_or_else(|| LatexError::Internal("non-finite layout width".to_owned()))?;
    let height_pt = dim_to_f64(&(&tree.height + &tree.depth))
        .map(|h| h * font_size_pt + 2.0 * padding_pt)
        .ok_or_else(|| LatexError::Internal("non-finite layout height".to_owned()))?;

    check_output_bounds(width_pt, height_pt, png_scale)
}

fn check_output_bounds(
    width_pt: f64,
    height_pt: f64,
    png_scale: Option<f32>,
) -> Result<(), LatexError> {
    if !width_pt.is_finite()
        || !height_pt.is_finite()
        || width_pt > MAX_OUTPUT_DIMENSION_PT
        || height_pt > MAX_OUTPUT_DIMENSION_PT
    {
        return Err(LatexError::InvalidInput(format!(
            "rendered expression exceeds maximum dimension of {}pt",
            MAX_OUTPUT_DIMENSION_PT as u64
        )));
    }
    if let Some(scale) = png_scale {
        let px_w = (width_pt * PT_TO_PX * f64::from(scale)).ceil();
        let px_h = (height_pt * PT_TO_PX * f64::from(scale)).ceil();
        if !px_w.is_finite() || !px_h.is_finite() || px_w * px_h > MAX_PNG_PIXELS {
            return Err(LatexError::InvalidInput(format!(
                "rendered PNG exceeds maximum pixel area of {} pixels",
                MAX_PNG_PIXELS as u64
            )));
        }
    }
    Ok(())
}

fn strip_outer_math_delimiters(s: &str) -> &str {
    if let Some(inner) = s
        .strip_prefix("$$")
        .and_then(|rest| rest.strip_suffix("$$"))
    {
        return inner;
    }
    if let Some(inner) = s
        .strip_prefix(r"\[")
        .and_then(|rest| rest.strip_suffix(r"\]"))
    {
        return inner;
    }
    if let Some(inner) = s
        .strip_prefix(r"\(")
        .and_then(|rest| rest.strip_suffix(r"\)"))
    {
        return inner;
    }
    if let Some(inner) = s.strip_prefix('$').and_then(|rest| rest.strip_suffix('$'))
        && !inner.contains('$')
    {
        return inner;
    }
    s
}

fn parse_hex_color(input: &str) -> Option<Color> {
    let hex = input.trim().strip_prefix('#')?;
    if !hex.is_ascii() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()?;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()?;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()?;
            Some(Color::rgb(r * 17, g * 17, b * 17))
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some(Color::rgb(r, g, b))
        }
        _ => None,
    }
}

fn apply_canvas(
    raw_svg: &str,
    padding_pt: f64,
    background: Option<&str>,
    png_scale: Option<f32>,
) -> Result<String, LatexError> {
    let svg_start = raw_svg.find("<svg ").ok_or_else(|| {
        LatexError::Internal("unexpected SVG output from latex renderer".to_owned())
    })?;
    let svg_tag_end = raw_svg[svg_start..]
        .find('>')
        .map(|offset| svg_start + offset)
        .ok_or_else(|| LatexError::Internal("unterminated <svg> tag".to_owned()))?;
    let svg_tag = &raw_svg[svg_start..=svg_tag_end];
    let body = &raw_svg[svg_tag_end + 1..];

    let view_box = extract_attr(svg_tag, "viewBox")
        .ok_or_else(|| LatexError::Internal("missing viewBox in rendered SVG".to_owned()))?;
    let parts: Vec<f64> = view_box
        .split_whitespace()
        .map(str::parse::<f64>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| LatexError::Internal("invalid viewBox in rendered SVG".to_owned()))?;
    if parts.len() != 4 || parts.iter().any(|v| !v.is_finite()) {
        return Err(LatexError::Internal(
            "invalid viewBox dimensions in rendered SVG".to_owned(),
        ));
    }

    let min_x = parts[0] - padding_pt;
    let min_y = parts[1] - padding_pt;
    let width = parts[2] + 2.0 * padding_pt;
    let height = parts[3] + 2.0 * padding_pt;

    check_output_bounds(width, height, png_scale)?;

    let mut out = String::with_capacity(raw_svg.len() + 256);
    out.push_str(r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    out.push('\n');
    out.push_str(&format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width:.4}pt" height="{height:.4}pt" viewBox="{min_x:.4} {min_y:.4} {width:.4} {height:.4}">"#,
    ));
    out.push('\n');
    if let Some(bg) = background {
        out.push_str(&format!(
            r#"<rect x="{min_x:.4}" y="{min_y:.4}" width="{width:.4}" height="{height:.4}" fill="{bg}"/>"#,
        ));
        out.push('\n');
    }
    out.push_str(body.trim_start_matches('\n'));

    if out.len() > MAX_SVG_BYTES {
        return Err(LatexError::InvalidInput(format!(
            "rendered SVG exceeds maximum size of {MAX_SVG_BYTES} bytes"
        )));
    }

    Ok(out)
}

fn extract_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!(r#"{name}=""#);
    let start = tag.find(&needle)? + needle.len();
    let end = tag[start..].find('"')? + start;
    Some(&tag[start..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_integral_to_svg_with_background() {
        let prepared = prepare_latex(
            r"\int_0^\infty e^{-x^2}\,dx = \frac{\sqrt{\pi}}{2}",
            true,
            DEFAULT_FONT_SIZE_PT,
            DEFAULT_COLOR,
            DEFAULT_BACKGROUND,
            DEFAULT_PADDING_PT,
        )
        .unwrap();
        let svg = render_latex_svg(&prepared, None).unwrap();
        assert!(svg.contains("<svg "));
        assert!(svg.contains("<path"));
        assert!(svg.contains(r##"fill="#f8f9fa""##));
        assert!(svg.contains(r##"fill="#111827""##));
    }

    #[test]
    fn renders_transparent_background_without_rect() {
        let prepared = prepare_latex(r"E = mc^2", false, 20.0, "#000", "transparent", 8.0).unwrap();
        let svg = render_latex_svg(&prepared, None).unwrap();
        assert!(!svg.contains("<rect "));
    }

    #[test]
    fn strips_outer_math_delimiters() {
        assert_eq!(strip_outer_math_delimiters(r"$$x^2$$"), "x^2");
        assert_eq!(strip_outer_math_delimiters(r"\[x^2\]"), "x^2");
        assert_eq!(strip_outer_math_delimiters(r"\(x^2\)"), "x^2");
        assert_eq!(strip_outer_math_delimiters(r"$x^2$"), "x^2");
        assert_eq!(strip_outer_math_delimiters(r"x^2"), "x^2");
    }

    #[test]
    fn rejects_empty_latex() {
        let err = prepare_latex(
            "  $$  $$ ",
            true,
            DEFAULT_FONT_SIZE_PT,
            DEFAULT_COLOR,
            DEFAULT_BACKGROUND,
            DEFAULT_PADDING_PT,
        )
        .unwrap_err();
        assert!(matches!(err, LatexError::InvalidInput(_)));
    }

    #[test]
    fn rejects_invalid_options() {
        assert!(matches!(
            prepare_latex("x", true, 2.0, DEFAULT_COLOR, DEFAULT_BACKGROUND, 8.0),
            Err(LatexError::InvalidInput(_))
        ));
        assert!(matches!(
            prepare_latex("x", true, 24.0, "red", DEFAULT_BACKGROUND, 8.0),
            Err(LatexError::InvalidInput(_))
        ));
        assert!(matches!(
            prepare_latex("x", true, 24.0, DEFAULT_COLOR, "not-a-color", 8.0),
            Err(LatexError::InvalidInput(_))
        ));
        assert!(matches!(
            prepare_latex("x", true, 24.0, DEFAULT_COLOR, DEFAULT_BACKGROUND, -1.0),
            Err(LatexError::InvalidInput(_))
        ));
    }

    #[test]
    fn rejects_invalid_latex_syntax() {
        let prepared = prepare_latex(
            r"\frac{1}",
            true,
            DEFAULT_FONT_SIZE_PT,
            DEFAULT_COLOR,
            DEFAULT_BACKGROUND,
            DEFAULT_PADDING_PT,
        )
        .unwrap();
        assert!(matches!(
            render_latex_svg(&prepared, None),
            Err(LatexError::CompileFailed(_))
        ));
    }

    #[test]
    fn rejects_non_ascii_hex_colors_without_panicking() {
        for bad in ["#éx", "#ééé", "#12é45", "#🚀"] {
            assert!(matches!(
                prepare_latex("x", true, 24.0, bad, DEFAULT_BACKGROUND, 8.0),
                Err(LatexError::InvalidInput(_))
            ));
            assert!(matches!(
                prepare_latex("x", true, 24.0, DEFAULT_COLOR, bad, 8.0),
                Err(LatexError::InvalidInput(_))
            ));
        }
    }

    #[test]
    fn rejects_oversized_png_pixel_area() {
        // 1500pt x 1500pt is within MAX_OUTPUT_DIMENSION_PT (2000pt),
        // but at scale=3.0 it is 6000x6000 = 36M pixels (> 16M limit).
        assert!(matches!(
            check_output_bounds(1500.0, 1500.0, Some(3.0)),
            Err(LatexError::InvalidInput(_))
        ));
        assert!(check_output_bounds(1500.0, 1500.0, None).is_ok());
    }
}
