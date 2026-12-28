//! LaTeX math rendering, entirely in Rust.
//!
//! A formula is translated from LaTeX to Typst math markup, laid out by the
//! Typst compiler with its bundled New Computer Modern Math font, and
//! exported as SVG. Nothing here touches the file system or the network: the
//! compiler runs in a sealed world that only knows the formula's own source.

use std::borrow::Cow;
use std::collections::BTreeSet;

use typst::layout::{Abs, Frame, FrameItem};
use typst_layout::Page;

use crate::typst_world::{self, VirtualFiles};

/// A rendered formula. Sizes are in the pixels the formula was laid out for.
#[derive(Debug, Clone)]
pub struct MathSvg {
    pub svg: String,
    pub width: f32,
    pub height: f32,
    /// Distance from the top to the text baseline, for aligning inline math.
    pub baseline: f32,
}

/// How a formula sits in the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MathStyle {
    /// Inside a line of text (`$…$`).
    Inline,
    /// On its own, centered and in display style (`$$…$$`).
    Display,
}

/// A formula rasterized as PNG, for formats that can't embed SVG.
pub struct MathPng {
    pub png: Vec<u8>,
    /// Size and baseline in points, as laid out (not in image pixels).
    pub width: f32,
    pub height: f32,
    pub baseline: f32,
}

/// Render the LaTeX formula `tex` at `font_size` pixels in `color`
/// (`#rrggbbaa`). Returns a message suitable for the user on failure.
pub fn render(tex: &str, style: MathStyle, font_size: f32, color: &str) -> Result<MathSvg, String> {
    let page = layout(tex, style, font_size, color)?;
    let size = page.frame.size();
    Ok(MathSvg {
        svg: typst_svg::svg(&page, &typst_svg::SvgOptions::default()),
        width: size.x.to_pt() as f32,
        height: size.y.to_pt() as f32,
        baseline: baseline(&page.frame).to_pt() as f32,
    })
}

/// Render `tex` as a PNG with `pixels_per_point` pixels for every point of
/// its laid-out size, so it stays sharp when printed.
pub fn render_png(
    tex: &str,
    style: MathStyle,
    font_size: f32,
    color: &str,
    pixels_per_point: f32,
) -> Result<MathPng, String> {
    let page = layout(tex, style, font_size, color)?;
    let size = page.frame.size();
    let png = typst_world::rasterize(&page, pixels_per_point)?;
    Ok(MathPng {
        png,
        width: size.x.to_pt() as f32,
        height: size.y.to_pt() as f32,
        baseline: baseline(&page.frame).to_pt() as f32,
    })
}

/// Translate the LaTeX formula `tex` to Typst math markup (without the
/// surrounding dollars).
pub fn to_typst(tex: &str) -> Result<String, String> {
    let tex = tex.trim();
    // The converter closes whatever is left open; say so instead of
    // quietly drawing something else.
    if let Some(problem) = unbalanced(tex) {
        return Err(format!("Couldn’t read the formula: {problem}."));
    }
    let tex = preprocess_latex(tex);
    // The converter is written for well-formed input; formulas are converted
    // as they are typed, so never let a half-written one take down a thread.
    let math = std::panic::catch_unwind(|| tylax::latex_to_typst(tex.as_ref()))
        .map_err(|_| "Couldn’t read the formula.".to_string())?;
    // It reports what it can't match as a comment and carries on.
    if math.contains("/* LaTeX Error") {
        return Err("Couldn’t read the formula: a brace or environment isn’t closed.".into());
    }
    let math = math.trim();
    // Environments such as `align` come back as a whole equation.
    let math = math
        .strip_prefix('$')
        .and_then(|math| math.strip_suffix('$'))
        .unwrap_or(math)
        .trim();
    let math = fix_math_underline(math);
    Ok(space_cases(math.as_ref()))
}

/// Work around `tylax` 0.3.8 LaTeX-to-Typst bugs before conversion:
/// - `\bigl`/`\bigr`/`\Bigl`/`\Bigr`/`\biggl`/`\biggr`/`\Biggl`/`\Biggr` hit
///   an empty match arm in `tylax` and silently drop their delimiters, whereas
///   `\big`/`\Big`/`\bigg`/`\Bigg` pass the delimiter through.
/// - `\left`/`\right`/`\middle` do not map `\lbrack`/`\rbrack`/`\lparen`/
///   `\rparen` in `tylax`'s `convert_delimiter`, leaking raw commands.
/// - `gathered` is omitted from `tylax`'s environment dispatch and leaks
///   `/* Begin gathered */` / `/* End gathered */`; map it to `split`.
/// - Simple `\frac`/`\tfrac` emit `num/den` without a trailing space, gluing
///   into a following token (e.g. `\frac{T}{H}\rho` -> `T/Hrho`).
fn preprocess_latex(tex: &str) -> Cow<'_, str> {
    if !tex.contains('\\') {
        return Cow::Borrowed(tex);
    }
    let bytes = tex.as_bytes();
    let mut out: Option<String> = None;
    let mut pending_spaces: BTreeSet<usize> = BTreeSet::new();
    let mut copied = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if let Some(&pos) = pending_spaces.first()
            && pos == i
        {
            pending_spaces.pop_first();
            let buf = out.get_or_insert_with(|| {
                let mut s = String::with_capacity(tex.len() + 8);
                s.push_str(&tex[..copied]);
                s
            });
            buf.push_str(&tex[copied..i]);
            buf.push(' ');
            copied = i;
        }

        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }

        let cmd_start = i;
        i += 1;
        if i >= bytes.len() {
            break;
        }
        if !bytes[i].is_ascii_alphabetic() {
            // Skip escaped single character (e.g. `\\`, `\{`, `\}`, `\%`).
            let ch_len = tex[i..].chars().next().map_or(1, char::len_utf8);
            i += ch_len;
            continue;
        }

        let name_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let name = &tex[name_start..i];

        if let Some(replacement) = big_delimiter_replacement(name) {
            let buf = out.get_or_insert_with(|| {
                let mut s = String::with_capacity(tex.len() + 8);
                s.push_str(&tex[..copied]);
                s
            });
            buf.push_str(&tex[copied..cmd_start]);
            buf.push_str(replacement);
            copied = i;
        } else if matches!(name, "left" | "right" | "middle") {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'\\' {
                let d_start = j;
                let mut k = j + 1;
                while k < bytes.len() && bytes[k].is_ascii_alphabetic() {
                    k += 1;
                }
                if let Some(delim) = lr_delimiter_alias_replacement(&tex[j + 1..k]) {
                    let buf = out.get_or_insert_with(|| {
                        let mut s = String::with_capacity(tex.len() + 8);
                        s.push_str(&tex[..copied]);
                        s
                    });
                    buf.push_str(&tex[copied..d_start]);
                    buf.push_str(delim);
                    copied = k;
                    i = k;
                }
            }
        } else if matches!(name, "begin" | "end")
            && let Some(arg_end) = skip_tex_arg(tex, i)
        {
            let mut ws = i;
            while ws < arg_end && bytes[ws].is_ascii_whitespace() {
                ws += 1;
            }
            if let Some(env_raw) = tex
                .get(ws..arg_end)
                .and_then(|s| s.strip_prefix('{'))
                .and_then(|s| s.strip_suffix('}'))
                && env_raw.trim() == "gathered"
            {
                let buf = out.get_or_insert_with(|| {
                    let mut s = String::with_capacity(tex.len() + 8);
                    s.push_str(&tex[..copied]);
                    s
                });
                buf.push_str(&tex[copied..ws]);
                buf.push_str("{split}");
                copied = arg_end;
                i = arg_end;
            }
        } else if matches!(name, "frac" | "tfrac") {
            if let Some(arg1_end) = skip_tex_arg(tex, i)
                && let Some(arg2_end) = skip_tex_arg(tex, arg1_end)
                && needs_space_after_frac(&tex[arg2_end..])
            {
                pending_spaces.insert(arg2_end);
            }
        } else if matches!(
            name,
            "text"
                | "textrm"
                | "textup"
                | "textnormal"
                | "texttt"
                | "textbf"
                | "textit"
                | "textsf"
                | "textsc"
                | "mbox"
                | "hbox"
        ) && let Some(arg_end) = skip_tex_arg(tex, i)
        {
            i = arg_end;
        }
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&tex[copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(tex),
    }
}

fn big_delimiter_replacement(name: &str) -> Option<&'static str> {
    match name {
        "bigl" | "bigr" => Some(r"\big"),
        "Bigl" | "Bigr" => Some(r"\Big"),
        "biggl" | "biggr" => Some(r"\bigg"),
        "Biggl" | "Biggr" => Some(r"\Bigg"),
        _ => None,
    }
}

fn lr_delimiter_alias_replacement(name: &str) -> Option<&'static str> {
    match name {
        "lbrack" => Some("["),
        "rbrack" => Some("]"),
        "lparen" => Some("("),
        "rparen" => Some(")"),
        _ => None,
    }
}

fn skip_tex_arg(tex: &str, mut pos: usize) -> Option<usize> {
    let bytes = tex.as_bytes();
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    let ch = tex[pos..].chars().next()?;
    match ch {
        '{' => {
            let mut depth = 1usize;
            pos += 1;
            while pos < bytes.len() {
                match bytes[pos] {
                    b'\\' => {
                        pos += 1;
                        if pos < bytes.len() {
                            pos += tex[pos..].chars().next().map_or(1, char::len_utf8);
                        }
                    }
                    b'{' => {
                        depth += 1;
                        pos += 1;
                    }
                    b'}' => {
                        depth -= 1;
                        pos += 1;
                        if depth == 0 {
                            return Some(pos);
                        }
                    }
                    _ => {
                        pos += 1;
                    }
                }
            }
            None
        }
        '\\' => {
            pos += 1;
            let next = tex[pos..].chars().next()?;
            if next.is_ascii_alphabetic() {
                while pos < bytes.len() && bytes[pos].is_ascii_alphabetic() {
                    pos += 1;
                }
            } else {
                pos += next.len_utf8();
            }
            Some(pos)
        }
        _ => Some(pos + ch.len_utf8()),
    }
}

fn needs_space_after_frac(after: &str) -> bool {
    let Some(next) = after.chars().next() else {
        return false;
    };
    if next.is_ascii_alphanumeric() || matches!(next, '(' | '[') {
        return true;
    }
    if next == '\\' {
        let Some(cmd_first) = after[1..].chars().next() else {
            return false;
        };
        return cmd_first.is_ascii_alphabetic() || matches!(cmd_first, '{' | '}' | '|');
    }
    false
}

/// Replace `tylax`'s markup-mode `#underline[...]` with Typst's math-mode
/// `underline(...)`. In math, `[...]` drops back to markup mode, breaking
/// subscripts/superscripts like `\underline{r_i}` and setting `\underline{H}`
/// upright instead of math italic.
fn fix_math_underline(math: &str) -> Cow<'_, str> {
    const PREFIX: &str = "#underline[";
    if !math.contains(PREFIX) {
        return Cow::Borrowed(math);
    }

    let mut out = String::with_capacity(math.len());
    let mut bracket_stack: Vec<bool> = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0usize;

    while i < math.len() {
        let rest = &math[i..];
        let ch = rest.chars().next().unwrap();

        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += ch.len_utf8();
            continue;
        }

        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += 1;
            continue;
        }

        if ch == '\\' {
            out.push(ch);
            i += 1;
            if let Some(next) = math[i..].chars().next() {
                out.push(next);
                i += next.len_utf8();
            }
            continue;
        }

        if rest.starts_with(PREFIX) && find_matching_bracket(&rest[PREFIX.len()..]).is_some() {
            if out
                .chars()
                .next_back()
                .is_some_and(|prev| prev.is_ascii_alphanumeric())
            {
                out.push(' ');
            }
            out.push_str("underline(");
            bracket_stack.push(true);
            i += PREFIX.len();
            continue;
        }

        if ch == '[' {
            bracket_stack.push(false);
            out.push(ch);
        } else if ch == ']' {
            if bracket_stack.pop() == Some(true) {
                out.push(')');
            } else {
                out.push(ch);
            }
        } else {
            out.push(ch);
        }
        i += ch.len_utf8();
    }

    Cow::Owned(out)
}

fn find_matching_bracket(after_open: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut chars = after_open.char_indices();
    while let Some((idx, ch)) = chars.next() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '\\' => {
                chars.next();
            }
            '[' => depth += 1,
            ']' if depth == 0 => return Some(idx),
            ']' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Put a quad between each case and its condition, as LaTeX's `cases` does;
/// Typst's aligns them with no gap.
fn space_cases(math: &str) -> String {
    const OPEN: &str = "cases(";
    let mut out = String::with_capacity(math.len());
    let mut rest = math;
    while let Some(start) = rest.find(OPEN) {
        let (before, after) = rest.split_at(start + OPEN.len());
        out.push_str(before);
        // Walk the arguments, spacing alignment points at their own level.
        let mut depth = 0usize;
        let mut in_string = false;
        let mut end = after.len();
        let mut chars = after.char_indices().peekable();
        while let Some((index, ch)) = chars.next() {
            match ch {
                '"' => in_string = !in_string,
                '\\' if in_string => {
                    chars.next();
                }
                _ if in_string => {}
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' if depth == 0 => {
                    end = index;
                    break;
                }
                ')' | ']' | '}' => depth -= 1,
                '&' if depth == 0 => {
                    out.push_str("& quad");
                    continue;
                }
                _ => {}
            }
            out.push(ch);
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// What is left open (or closed without being opened) in `tex`, if anything.
fn unbalanced(tex: &str) -> Option<&'static str> {
    let (mut braces, mut environments, mut delimiters) = (0i32, 0i32, 0i32);
    let mut chars = tex.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                let mut name = String::new();
                while let Some(&next) = chars.peek() {
                    if !next.is_ascii_alphabetic() {
                        break;
                    }
                    name.push(next);
                    chars.next();
                }
                match name.as_str() {
                    // An escaped character such as `\{` or `\\`.
                    "" => {
                        chars.next();
                    }
                    "begin" => environments += 1,
                    "end" => environments -= 1,
                    "left" => delimiters += 1,
                    "right" => delimiters -= 1,
                    _ => {}
                }
            }
            '{' => braces += 1,
            '}' => braces -= 1,
            _ => {}
        }
        if braces < 0 {
            return Some("a closing brace has no opening one");
        }
        if environments < 0 {
            return Some("an \\end has no \\begin");
        }
        if delimiters < 0 {
            return Some("a \\right has no \\left");
        }
    }
    if braces > 0 {
        Some("a brace isn’t closed")
    } else if environments > 0 {
        Some("a \\begin has no \\end")
    } else if delimiters > 0 {
        Some("a \\left has no \\right")
    } else {
        None
    }
}

/// Typst markup for the Typst math `math` as an equation in `style`.
pub fn equation(math: &str, style: MathStyle) -> String {
    match style {
        // Spaces inside the dollars make Typst lay out a display equation.
        MathStyle::Display => format!("$ {math} $"),
        // A box keeps the formula's baseline in the page frame, which
        // Typst otherwise flattens away for single-term formulas.
        MathStyle::Inline => format!("#box[${math}$]"),
    }
}

/// The Typst math for `tex` once it is known to typeset, for documents
/// where one bad formula would otherwise stop the whole document.
pub fn checked_typst(tex: &str, style: MathStyle) -> Result<String, String> {
    let math = to_typst(tex)?;
    typeset(&equation(&math, style), 11., "#000000ff")?;
    Ok(math)
}

fn layout(tex: &str, style: MathStyle, font_size: f32, color: &str) -> Result<Page, String> {
    typeset(&equation(&to_typst(tex)?, style), font_size, color)
}

fn typeset(body: &str, font_size: f32, color: &str) -> Result<Page, String> {
    let source = format!(
        "#set page(width: auto, height: auto, margin: 0pt, fill: none)\n\
         #set text(size: {font_size}pt, fill: rgb(\"{color}\"), top-edge: \"bounds\", bottom-edge: \"bounds\")\n\
         #set math.equation(numbering: none)\n\
         {body}\n"
    );

    let document = typst_world::compile(source, VirtualFiles::new(), &typst_world::BUNDLED_FONTS)
        .map_err(|error| format!("Couldn’t typeset the formula: {error}."))?;
    document
        .pages()
        .first()
        .cloned()
        .ok_or_else(|| "The formula is empty.".to_string())
}

/// The baseline of the first line of `frame`: the page holds a paragraph
/// whose line frames carry their baseline.
fn baseline(frame: &Frame) -> Abs {
    for (position, item) in frame.items() {
        if let FrameItem::Group(group) = item {
            if group.frame.has_baseline() {
                return position.y + group.frame.baseline();
            }
            let inner = baseline(&group.frame);
            if inner < group.frame.height() {
                return position.y + inner;
            }
        }
    }
    frame.baseline()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_inline_and_display_math() {
        let inline = render("x^2 + y_1", MathStyle::Inline, 16., "#000000ff").unwrap();
        assert!(inline.svg.starts_with("<svg"));
        assert!(inline.width > 10. && inline.height > 5.);
        assert!(inline.baseline > 0. && inline.baseline < inline.height);

        // Single terms too: the subscript hangs below the baseline.
        let term = render("y_1", MathStyle::Inline, 16., "#000000ff").unwrap();
        assert!(term.baseline < term.height * 0.8);

        let display = render(
            r"\sum_{i=1}^{n} \frac{1}{i^2}",
            MathStyle::Display,
            16.,
            "#000000ff",
        )
        .unwrap();
        // Display style stacks the limits and the fraction.
        assert!(display.height > inline.height * 1.5);
    }

    #[test]
    fn rasterizes_for_documents() {
        let png = render_png(r"\frac{a}{b}", MathStyle::Display, 16., "#000000ff", 4.).unwrap();
        assert!(png.png.starts_with(b"\x89PNG"));
        assert!(png.height > png.width * 0.5);
    }

    #[test]
    fn scales_with_font_size() {
        let small = render(r"\alpha", MathStyle::Inline, 12., "#000000ff").unwrap();
        let large = render(r"\alpha", MathStyle::Inline, 24., "#000000ff").unwrap();
        assert!((large.width / small.width - 2.).abs() < 0.1);
    }

    #[test]
    fn reports_unsupported_input() {
        for tex in [
            r"\frac{1}{",
            r"\frac{a}",
            "}",
            r"\end{cases}",
            r"\foo{x}",
            r"\sqrt",
            r"x^{2",
            r"\left( x",
            r"\begin{matrix} a",
        ] {
            assert!(
                render(tex, MathStyle::Inline, 16., "#000000ff").is_err(),
                "{tex}"
            );
            assert!(checked_typst(tex, MathStyle::Inline).is_err(), "{tex}");
        }
    }

    #[test]
    fn finds_what_is_left_open() {
        assert_eq!(unbalanced(r"\frac{1}{"), Some("a brace isn’t closed"));
        assert_eq!(unbalanced("a}"), Some("a closing brace has no opening one"));
        assert_eq!(
            unbalanced(r"\begin{cases} x"),
            Some("a \\begin has no \\end")
        );
        assert_eq!(unbalanced(r"\left( x"), Some("a \\left has no \\right"));
        // Escaped braces and line breaks aren't groups.
        assert_eq!(unbalanced(r"\{ a \} \\ {b}"), None);
        assert_eq!(unbalanced(r"\left\{ x \right."), None);
        assert_eq!(unbalanced(r"\begin{cases} 1 \end{cases}"), None);
    }

    #[test]
    fn spaces_cases_like_latex() {
        assert_eq!(
            space_cases(r#"f(x) = cases(1 & x > 0, 0 & #text[otherwise])"#),
            r#"f(x) = cases(1 & quad x > 0, 0 & quad #text[otherwise])"#
        );
        // Only the alignment points of the cases themselves.
        assert_eq!(
            space_cases(r#"cases(mat(a & b) & "&", x) & y"#),
            r#"cases(mat(a & b) & quad "&", x) & y"#
        );
    }

    #[test]
    fn translates_common_latex() {
        let cases = [
            (r"\frac{a}{b}", "a/b"),
            (r"\sqrt[3]{x}", "root(3, x)"),
            (r"\alpha \le \beta", "alpha <= beta"),
            (r"\mathbb{R}^n", "RR^(n)"),
            (
                r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}",
                r#"mat(delim: "(", a, b ; c, d)"#,
            ),
            (
                r"\begin{align} a &= b \\ c &= d \end{align}",
                r"a & = b \ c & = d",
            ),
        ];
        for (tex, typst) in cases {
            assert_eq!(to_typst(tex).unwrap(), typst, "{tex}");
        }
    }

    #[test]
    fn typesets_the_usual_constructs() {
        for tex in [
            r"\sum_{i=1}^{n} i = \frac{n(n+1)}{2}",
            r"\int_0^\infty e^{-x^2}\,dx = \frac{\sqrt{\pi}}{2}",
            r"f(x) = \begin{cases} 1 & x > 0 \\ 0 & \text{otherwise} \end{cases}",
            r"\begin{aligned} x &= 1 \\ y &= 2 \end{aligned}",
            r"\begin{align} a &= b \\ c &= d \end{align}",
            r"\left( \frac{1}{2} \right) \langle x, y \rangle \| v \|",
            r"\mathbf{v} \cdot \hat{x} \vec{v} \overline{AB} \operatorname{sin} x",
            r"\lim_{x \to 0} \frac{\sin x}{x} \neq \infty",
            r"\binom{n}{k} \color{red}{x} \mathrm{d}x",
        ] {
            assert!(checked_typst(tex, MathStyle::Display).is_ok(), "{tex}");
        }
    }
    #[test]
    fn fixes_underline_in_math_mode() {
        let cases = [
            (r"\underline{r_i}", "underline(r_(i))"),
            (r"\underline{H}", "underline(H)"),
            (r"\underline{\alpha}", "underline(alpha)"),
            (r"a\underline{b}", "a underline(b)"),
            (r"\underline{\underline{x}}", "underline(underline(x))"),
            (r"\underline{r_i}^2", "underline(r_(i))^(2)"),
            (r"x_{\underline{i}}", "x_(underline(i))"),
            (r"\frac{\underline{r_i}}{2}", "frac(underline(r_(i)), 2)"),
            (
                r"\underline{a} \le b \le \bar{a}",
                "underline(a) <= b <= overline(a)",
            ),
        ];
        for (tex, expected) in cases {
            let typst = to_typst(tex).unwrap();
            assert_eq!(typst, expected, "{tex}");
            assert!(checked_typst(tex, MathStyle::Inline).is_ok(), "{tex}");
        }
        // `\underline{H}` must render in math italic, not upright `#underline[H]`.
        let math_h = render(r"\underline{H}", MathStyle::Inline, 16., "#000000ff").unwrap();
        let text_h = render(r"\underline{\text{H}}", MathStyle::Inline, 16., "#000000ff").unwrap();
        assert_ne!(math_h.svg, text_h.svg);
        // Nested `#text[...]` brackets inside `\underline{...}` stay balanced.
        assert_eq!(
            fix_math_underline(r"#underline[#text[time]]").as_ref(),
            r"underline(#text[time])"
        );
        // String literals and escaped hashes are left alone.
        assert_eq!(
            fix_math_underline(r##""#underline[x]" \#underline[y]"##).as_ref(),
            r##""#underline[x]" \#underline[y]"##
        );
    }

    #[test]
    fn separates_slash_fraction_from_following_token() {
        let cases = [
            (r"\frac{T}{H}\rho V", "T/H rho V"),
            (r"\frac{a}{b}c", "a/b c"),
            (r"\frac{1}{2}x", "1/2 x"),
            (r"\frac{1}{2}(x+1)", "1/2 (x + 1)"),
            (r"\tfrac{T}{H}\rho", "T/H rho"),
            (r"\frac{a}{b}\frac{c}{d}e", "a/b c/d e"),
            (r"\frac{\frac{a}{b}c}{d}e", "frac(a/b c, d) e"),
            (r"\frac{a}{b}", "a/b"),
        ];
        for (tex, expected) in cases {
            let typst = to_typst(tex).unwrap();
            assert_eq!(typst, expected, "{tex}");
            assert!(checked_typst(tex, MathStyle::Display).is_ok(), "{tex}");
        }
    }

    #[test]
    fn preserves_big_left_right_delimiters() {
        let eq3 = to_typst(r"Q_i(r_i, H) = q_0^i\bigl(1 - e_p^i P_g^i\bigr)").unwrap();
        assert!(eq3.contains('(') && eq3.contains(')'), "{eq3}");
        assert!(
            checked_typst(
                r"Q_i(r_i, H) = q_0^i\bigl(1 - e_p^i P_g^i\bigr)",
                MathStyle::Display
            )
            .is_ok()
        );

        let eq12 = to_typst(r"\frac{q_0^i}{2 e_p^i}\bigl(1 - e_p^i P_g^i\bigr)^2").unwrap();
        assert!(eq12.contains('(') && eq12.contains(')'), "{eq12}");
        assert!(
            checked_typst(
                r"\frac{q_0^i}{2 e_p^i}\bigl(1 - e_p^i P_g^i\bigr)^2",
                MathStyle::Display
            )
            .is_ok()
        );

        let eq13_term = to_typst(
            r"\Bigl(1 - e_p^i\bigl(P_0(1 - r_i) + \lambda_i(\alpha H + I_{\text{time}})\bigr)\Bigr)^2",
        )
        .unwrap();
        assert_eq!(
            eq13_term.matches('(').count(),
            eq13_term.matches(')').count(),
            "{eq13_term}"
        );
        assert!(eq13_term.matches('(').count() >= 4, "{eq13_term}");
        assert!(checked_typst(
            r"\Bigl(1 - e_p^i\bigl(P_0(1 - r_i) + \lambda_i(\alpha H + I_{\text{time}})\bigr)\Bigr)^2",
            MathStyle::Display
        ).is_ok());

        // Also cover other delimiter pairs and sizes.
        for tex in [
            r"\bigl[ a + b \bigr]",
            r"\Bigl\{ a, b \Bigr\}",
            r"\biggl\langle x, y \biggr\rangle",
            r"\Biggl\| v \Biggr\|",
            r"\Bigl\lvert x \Bigr\rvert",
            r"\Bigl| x \Bigr|",
            r"\Bigl. \frac{df}{dx} \Bigr|_{x=0}",
            r"\text{\bigl(keep\bigr)}",
        ] {
            let typst = to_typst(tex).unwrap();
            assert!(
                checked_typst(tex, MathStyle::Display).is_ok(),
                "{tex} -> {typst}"
            );
        }
    }

    #[test]
    fn typesets_yuan2023_model_formulas() {
        let formulas = [
            (
                MathStyle::Display,
                r"\begin{aligned}
\max_{\mathbf{r},\, H} \quad & \Psi(r_i, H) = \sum_{i=1}^{4} Q_i(r_i, H)\,P_0(1 - \theta r_i) - C(r_i, H) + \sum_{i=1}^{4}\frac{q_0^i}{2 e_p^i}\Bigl(1 - e_p^i P_g^i(r_i, H)\Bigr)^2 \\[6pt]
\text{s.t.} \quad
& \underline{H} \le H \le \min\left\{\frac{T\rho V}{\sum_{i=1}^{4} Q_i(r_i, H)},\ \bar{H}\right\} && \text{(容量与发车间隔边界)} \\[4pt]
& \sum_{i=1}^{4} Q_i(r_i, H)\,P_0 r_i \le \bar{S} && \text{(政府总补贴上限)} \\[4pt]
& R(r_i, H) - C(r_i, H) + S(r_i, H) \ge 0 && \text{(运营方非负利润/盈亏平衡)} \\[4pt]
& r_1 \equiv 0,\quad \underline{r_i} \le r_i \le \bar{r_i},\quad i \in \{2,3,4\} && \text{(各群体折扣率边界)}
\end{aligned}",
            ),
            (MathStyle::Inline, r"\underline{r_i},\ \bar{r_i}"),
            (MathStyle::Inline, r"\underline{H},\ \bar{H}"),
            (
                MathStyle::Display,
                r"\frac{T}{H}\rho V \ge \sum_{i=1}^{4} Q_i(r_i, H)",
            ),
            (
                MathStyle::Display,
                r"\begin{cases} r_1 \equiv 0 & \text{（一般群体）} \\ \underline{r_i} \le r_i \le \bar{r_i} & \text{（特殊群体 } i = 2, 3, 4\text{）} \end{cases}",
            ),
            (
                MathStyle::Display,
                r"\begin{aligned}
\max_{r_i, H} \quad \Psi(r_i, H)
&= \sum_{i=1}^{4} Q_i(r_i, H)\,P_0(1 - \theta r_i) \\
&\quad - \left(\mu_0 + \frac{t_Z}{H}\mu_1 + \gamma_0 + \frac{\gamma_1}{H} + \Lambda_0 + \Lambda_1\sum_{i=1}^{4} Q_i(r_i, H)\right) \\
&\quad + \sum_{i=1}^{4}\frac{q_0^i}{2 e_p^i}\Bigl(1 - e_p^i\bigl(P_0(1 - r_i) + \lambda_i(\alpha H + I_{\text{time}})\bigr)\Bigr)^2
\end{aligned}",
            ),
        ];
        for (style, tex) in formulas {
            let typst = to_typst(tex).unwrap();
            assert!(!typst.contains("#underline["), "{typst}");
            assert!(
                checked_typst(tex, style).is_ok(),
                "failed to typeset:\n{tex}\n->\n{typst}"
            );
        }
    }

    #[test]
    fn fixes_left_right_alias_delimiters_and_gathered() {
        let eq12 = to_typst(
            r"F(x_1, x_2,\ldots , x_K,\lambda) = U(x_1, x_2,\ldots , x_K) - \lambda \left\lbrack \mathop{\sum}\limits_{r = 1}^K x_r R_i - \mathop{\sum}\limits_{i = 1}^{n - 1} t_i R_i\right\rbrack\tag{12}",
        )
        .unwrap();
        assert!(
            !eq12.contains(r"\lbrack") && !eq12.contains(r"\rbrack"),
            "{eq12}"
        );
        assert!(
            checked_typst(
                r"F = U - \lambda \left\lbrack \sum_{r=1}^K x_r R_i - \sum_{i=1}^{n-1} t_i R_i \right\rbrack\tag{12}",
                MathStyle::Display
            )
            .is_ok()
        );
        assert!(checked_typst(r"\left\lparen a + b \right\rparen", MathStyle::Display).is_ok());
        assert!(
            checked_typst(
                r"\left\lbrack a \middle\lbrack b \right\rbrack",
                MathStyle::Display
            )
            .is_ok()
        );
        let lparen = to_typst(r"\left\lparen a + b \right\rparen").unwrap();
        assert!(
            !lparen.contains(r"\lparen") && !lparen.contains(r"\rparen"),
            "{lparen}"
        );

        // Standalone `\lbrack` outside `\left`/`\right`/`\middle` stays valid.
        assert!(checked_typst(r"\lbrack x \rbrack", MathStyle::Inline).is_ok());

        // `\begin{gathered}...\end{gathered}` must not leak `/* Begin gathered */`.
        let gathered = to_typst(r"\begin{gathered} a = b \\ c = d \end{gathered}\tag{18}").unwrap();
        assert!(!gathered.contains("/*"), "{gathered}");
        assert!(
            checked_typst(
                r"\begin{gathered} \sum_{i=1}^n x_i = a \\ b = c \end{gathered}\tag{18}",
                MathStyle::Display
            )
            .is_ok()
        );

        // Do not rewrite inside `\text{...}`.
        assert!(
            preprocess_latex(r"\text{\left\lbrack \begin{gathered}}")
                == r"\text{\left\lbrack \begin{gathered}}"
        );
    }
}
