use crate::app::{App, ViewTab};
use crate::ui;
use crate::width::display_width;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};
use ratatui::Terminal;
use std::fmt::Write as _;

const DEFAULT_FG: &str = "#e6edf3";
const DEFAULT_BG: &str = "#0d1117";

/// Parse `<COLS>x<ROWS>` (case-insensitive `x`) into `(cols, rows)`.
pub fn parse_dimensions(spec: &str) -> Result<(u16, u16), String> {
    let trimmed = spec.trim();
    let (w_str, h_str) = trimmed
        .split_once('x')
        .or_else(|| trimmed.split_once('X'))
        .ok_or_else(|| format!("invalid --dump-html size `{spec}` (expected <COLS>x<ROWS>, e.g. 120x38)"))?;
    let cols: u16 = w_str
        .trim()
        .parse()
        .map_err(|_| format!("invalid columns in --dump-html size `{spec}`"))?;
    let rows: u16 = h_str
        .trim()
        .parse()
        .map_err(|_| format!("invalid rows in --dump-html size `{spec}`"))?;
    if cols == 0 || rows == 0 || cols > 600 || rows > 300 {
        return Err(format!(
            "out-of-range --dump-html size `{spec}` (cols must be 1..=600, rows 1..=300)"
        ));
    }
    Ok((cols, rows))
}

/// Parse `--tab` value (`work|overview|quota|events`, or `1|2|3|4`).
pub fn parse_tab(spec: &str) -> Result<ViewTab, String> {
    match spec.trim().to_ascii_lowercase().as_str() {
        "work" | "1" => Ok(ViewTab::Work),
        "overview" | "2" => Ok(ViewTab::Overview),
        "quota" | "accounts" | "3" => Ok(ViewTab::Quota),
        "events" | "4" => Ok(ViewTab::Events),
        other => Err(format!(
            "invalid --tab `{other}` (expected work|overview|quota|events)"
        )),
    }
}

/// Render `app` into a `TestBackend` of size `cols x rows` and export as a self-contained dark HTML document.
pub fn render_app_to_html(app: &mut App, cols: u16, rows: u16) -> Result<String, String> {
    let backend = TestBackend::new(cols, rows);
    let mut terminal = Terminal::new(backend).map_err(|e| format!("TestBackend init failed: {e}"))?;
    terminal
        .draw(|frame| ui::render(frame, app))
        .map_err(|e| format!("TUI render failed: {e}"))?;
    Ok(buffer_to_html(terminal.backend().buffer(), cols, rows))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ResolvedStyle {
    fg: ResolvedColor,
    bg: ResolvedColor,
    bold: bool,
    dim: bool,
    italic: bool,
    underlined: bool,
    crossed_out: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResolvedColor {
    DefaultFg,
    DefaultBg,
    Static(&'static str),
    Rgb(u8, u8, u8),
}

impl ResolvedColor {
    fn write_css(self, out: &mut String) {
        match self {
            ResolvedColor::DefaultFg => out.push_str(DEFAULT_FG),
            ResolvedColor::DefaultBg => out.push_str(DEFAULT_BG),
            ResolvedColor::Static(s) => out.push_str(s),
            ResolvedColor::Rgb(r, g, b) => {
                let _ = write!(out, "#{r:02x}{g:02x}{b:02x}");
            }
        }
    }
}

fn color_from_ratatui(c: Color, is_fg: bool) -> ResolvedColor {
    match c {
        Color::Reset => {
            if is_fg {
                ResolvedColor::DefaultFg
            } else {
                ResolvedColor::DefaultBg
            }
        }
        Color::Black => ResolvedColor::Static("#161b22"),
        Color::Red => ResolvedColor::Static("#f85149"),
        Color::Green => ResolvedColor::Static("#3fb950"),
        Color::Yellow => ResolvedColor::Static("#e3b341"),
        Color::Blue => ResolvedColor::Static("#58a6ff"),
        Color::Magenta => ResolvedColor::Static("#bc8cff"),
        Color::Cyan => ResolvedColor::Static("#39c5cf"),
        Color::Gray => ResolvedColor::Static("#b1bac4"),
        Color::DarkGray => ResolvedColor::Static("#8b949e"),
        Color::LightRed => ResolvedColor::Static("#ff7b72"),
        Color::LightGreen => ResolvedColor::Static("#56d364"),
        Color::LightYellow => ResolvedColor::Static("#f2cc60"),
        Color::LightBlue => ResolvedColor::Static("#79c0ff"),
        Color::LightMagenta => ResolvedColor::Static("#d2a8ff"),
        Color::LightCyan => ResolvedColor::Static("#76e3ea"),
        Color::White => ResolvedColor::Static("#f0f6fc"),
        Color::Rgb(r, g, b) => ResolvedColor::Rgb(r, g, b),
        Color::Indexed(idx) => xterm_256_color(idx),
    }
}

fn xterm_256_color(idx: u8) -> ResolvedColor {
    match idx {
        0 => ResolvedColor::Static("#161b22"),
        1 => ResolvedColor::Static("#f85149"),
        2 => ResolvedColor::Static("#3fb950"),
        3 => ResolvedColor::Static("#e3b341"),
        4 => ResolvedColor::Static("#58a6ff"),
        5 => ResolvedColor::Static("#bc8cff"),
        6 => ResolvedColor::Static("#39c5cf"),
        7 => ResolvedColor::Static("#b1bac4"),
        8 => ResolvedColor::Static("#8b949e"),
        9 => ResolvedColor::Static("#ff7b72"),
        10 => ResolvedColor::Static("#56d364"),
        11 => ResolvedColor::Static("#f2cc60"),
        12 => ResolvedColor::Static("#79c0ff"),
        13 => ResolvedColor::Static("#d2a8ff"),
        14 => ResolvedColor::Static("#76e3ea"),
        15 => ResolvedColor::Static("#f0f6fc"),
        16..=231 => {
            let n = idx - 16;
            let r = n / 36;
            let g = (n % 36) / 6;
            let b = n % 6;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            ResolvedColor::Rgb(level(r), level(g), level(b))
        }
        232..=255 => {
            let v = 8 + (idx - 232) * 10;
            ResolvedColor::Rgb(v, v, v)
        }
    }
}

fn resolve_cell_style(fg: Color, bg: Color, modifier: Modifier) -> ResolvedStyle {
    let mut rfg = color_from_ratatui(fg, true);
    let mut rbg = color_from_ratatui(bg, false);
    if modifier.contains(Modifier::REVERSED) {
        std::mem::swap(&mut rfg, &mut rbg);
    }
    ResolvedStyle {
        fg: rfg,
        bg: rbg,
        bold: modifier.contains(Modifier::BOLD),
        dim: modifier.contains(Modifier::DIM),
        italic: modifier.contains(Modifier::ITALIC),
        underlined: modifier.contains(Modifier::UNDERLINED),
        crossed_out: modifier.contains(Modifier::CROSSED_OUT),
    }
}

fn escape_html_into(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
}

fn push_span_open(out: &mut String, extra_class: Option<&str>, style: ResolvedStyle) {
    out.push_str("<span");
    let mut has_class = false;
    let add_cls = |cls: &str, out: &mut String, has_class: &mut bool| {
        if !*has_class {
            out.push_str(" class=\"");
            *has_class = true;
        } else {
            out.push(' ');
        }
        out.push_str(cls);
    };
    if let Some(c) = extra_class {
        add_cls(c, out, &mut has_class);
    }
    if style.bold {
        add_cls("b", out, &mut has_class);
    }
    if style.dim {
        add_cls("d", out, &mut has_class);
    }
    if style.italic {
        add_cls("i", out, &mut has_class);
    }
    if style.underlined {
        add_cls("u", out, &mut has_class);
    }
    if style.crossed_out {
        add_cls("x", out, &mut has_class);
    }
    if has_class {
        out.push('"');
    }

    let need_fg = style.fg != ResolvedColor::DefaultFg;
    let need_bg = style.bg != ResolvedColor::DefaultBg;
    if need_fg || need_bg {
        out.push_str(" style=\"");
        if need_fg {
            out.push_str("color:");
            style.fg.write_css(out);
            out.push(';');
        }
        if need_bg {
            out.push_str("background:");
            style.bg.write_css(out);
            out.push(';');
        }
        out.push('"');
    }
    out.push('>');
}

fn is_plain_ascii_cell(sym: &str) -> bool {
    let bytes = sym.as_bytes();
    bytes.len() == 1 && (0x20..=0x7E).contains(&bytes[0])
}

/// Export a rendered `ratatui::buffer::Buffer` to a self-contained dark-theme `<pre>` HTML page.
///
/// Pure ASCII runs share contiguous `<span>` elements for compactness; non-ASCII symbols (`1ch`)
/// and CJK double-width glyphs (`2ch`) are emitted inside fixed-column `inline-block` cells so
/// column borders and alignment remain pixel-accurate in headless Chromium regardless of CJK/ASCII
/// font advance ratio.
pub fn buffer_to_html(buf: &Buffer, cols: u16, rows: u16) -> String {
    let mut out = String::with_capacity((cols as usize) * (rows as usize) * 8 + 2048);
    let _ = write!(
        out,
        "<!DOCTYPE html>\n\
<html lang=\"zh-CN\">\n\
<head>\n\
<meta charset=\"utf-8\">\n\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
<title>delegate-tui {cols}x{rows}</title>\n\
<style>\n\
:root {{ color-scheme: dark; }}\n\
* {{ box-sizing: border-box; }}\n\
html, body {{ margin: 0; padding: 0; background: {DEFAULT_BG}; color: {DEFAULT_FG}; }}\n\
body {{ display: inline-block; }}\n\
pre.tui-screen {{\n\
  margin: 0;\n\
  padding: 12px 14px;\n\
  background: {DEFAULT_BG};\n\
  color: {DEFAULT_FG};\n\
  font-family: \"DejaVu Sans Mono\", \"Noto Sans Mono CJK SC\", \"Noto Sans Mono CJK TC\", \"Noto Sans Mono CJK JP\", \"JetBrains Mono\", \"Liberation Mono\", monospace;\n\
  font-size: 14px;\n\
  line-height: 20px;\n\
  font-variant-ligatures: none;\n\
  -webkit-font-smoothing: antialiased;\n\
  white-space: pre;\n\
  width: {cols}ch;\n\
  box-sizing: content-box;\n\
  overflow: hidden;\n\
}}\n\
pre.tui-screen span {{ display: inline-block; height: 20px; line-height: 20px; vertical-align: top; }}\n\
.c1 {{ width: 1ch; text-align: center; }}\n\
.c2 {{ width: 2ch; text-align: center; }}\n\
.b {{ font-weight: 700; }}\n\
.d {{ opacity: 0.65; }}\n\
.i {{ font-style: italic; }}\n\
.u {{ text-decoration: underline; }}\n\
.x {{ text-decoration: line-through; }}\n\
</style>\n\
</head>\n\
<body>\n\
<pre class=\"tui-screen\" data-cols=\"{cols}\" data-rows=\"{rows}\">"
    );

    let area = buf.area;
    let max_rows = rows.min(area.height);
    let max_cols = cols.min(area.width);

    for y in 0..max_rows {
        let mut x: u16 = 0;
        let mut ascii_buf = String::new();
        let mut ascii_style: Option<ResolvedStyle> = None;

        let flush_ascii = |out: &mut String, buf_str: &mut String, st_opt: &mut Option<ResolvedStyle>| {
            if buf_str.is_empty() {
                return;
            }
            if let Some(st) = st_opt.take() {
                push_span_open(out, None, st);
                escape_html_into(out, buf_str);
                out.push_str("</span>");
            }
            buf_str.clear();
        };

        while x < max_cols {
            let cell = &buf[(area.x + x, area.y + y)];
            let sym = cell.symbol();
            let sym_text = if sym.is_empty() { " " } else { sym };
            let raw_w = display_width(sym_text).clamp(1, 2);
            let remaining = (max_cols - x) as usize;
            let cell_w = raw_w.min(remaining);
            let st = resolve_cell_style(cell.fg, cell.bg, cell.modifier);

            if cell_w == 1 && is_plain_ascii_cell(sym_text) {
                if ascii_style != Some(st) {
                    flush_ascii(&mut out, &mut ascii_buf, &mut ascii_style);
                    ascii_style = Some(st);
                }
                ascii_buf.push_str(sym_text);
            } else {
                flush_ascii(&mut out, &mut ascii_buf, &mut ascii_style);
                let width_cls = if cell_w == 2 { "c2" } else { "c1" };
                push_span_open(&mut out, Some(width_cls), st);
                escape_html_into(&mut out, sym_text);
                out.push_str("</span>");
            }

            x = x.saturating_add(cell_w as u16);
        }
        flush_ascii(&mut out, &mut ascii_buf, &mut ascii_style);

        if y + 1 < max_rows {
            out.push('\n');
        }
    }

    out.push_str("</pre>\n</body>\n</html>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    #[test]
    fn parse_dimensions_valid_and_invalid() {
        assert_eq!(parse_dimensions("120x38").unwrap(), (120, 38));
        assert_eq!(parse_dimensions("80X24").unwrap(), (80, 24));
        assert!(parse_dimensions("120").is_err());
        assert!(parse_dimensions("0x24").is_err());
        assert!(parse_dimensions("120x0").is_err());
        assert!(parse_dimensions("999x24").is_err());
    }

    #[test]
    fn parse_tab_valid_and_invalid() {
        assert_eq!(parse_tab("work").unwrap(), ViewTab::Work);
        assert_eq!(parse_tab("OVERVIEW").unwrap(), ViewTab::Overview);
        assert_eq!(parse_tab("quota").unwrap(), ViewTab::Quota);
        assert_eq!(parse_tab("events").unwrap(), ViewTab::Events);
        assert!(parse_tab("unknown").is_err());
    }

    #[test]
    fn buffer_to_html_handles_colors_bold_reversed_and_cjk_width() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 14, 2));
        buf.set_string(
            0,
            0,
            "工作<OK>",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        );
        buf.set_string(
            0,
            1,
            "反显",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::REVERSED),
        );

        let html = buffer_to_html(&buf, 14, 2);
        assert!(html.contains("<!DOCTYPE html>"));
        assert!(html.contains("<pre class=\"tui-screen\" data-cols=\"14\" data-rows=\"2\">"));
        // CJK double-width spans use `.c2` and do not double-emit continuation spaces
        assert!(html.contains("<span class=\"c2 b\" style=\"color:#e3b341;\">工</span>"));
        assert!(html.contains("<span class=\"c2 b\" style=\"color:#e3b341;\">作</span>"));
        // HTML entities escaped properly
        assert!(html.contains("&lt;OK&gt;"));
        // Reversed video swaps fg and bg: Green becomes background, default bg becomes fg
        assert!(html.contains("color:#0d1117;background:#3fb950;"));
    }
}
