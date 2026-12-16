//! Couleurs de terminal : interpretation des sequences ANSI SGR (`ESC[...m`),
//! et coloration par mots-cles pour les outils qui n'emettent pas de couleur
//! hors terminal (Gradle en console plain, docker buildx en progress plain...).

use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Color {
    #[default]
    Default,
    /// Palette 256 couleurs (0-7 standard, 8-15 vives, 16-255 cube + gris).
    Idx(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

#[derive(Clone, Debug)]
pub struct Span {
    pub range: Range<usize>,
    pub style: Style,
}

pub const RED: u8 = 1;
pub const GREEN: u8 = 2;
pub const YELLOW: u8 = 3;
pub const BLUE: u8 = 4;
pub const CYAN: u8 = 6;
pub const GREY: u8 = 8;

/// Etat SGR conserve d'une ligne a l'autre (un flux = un parser).
#[derive(Default)]
pub struct Parser {
    style: Style,
}

impl Parser {
    /// Analyse une ligne (sans `\r\n`) : texte brut + segments colores.
    /// Les sequences autres que SGR (curseur, effacement, OSC) sont supprimees.
    pub fn parse(&mut self, raw: &str) -> (String, Vec<Span>) {
        let mut text = String::with_capacity(raw.len());
        let mut spans = Vec::new();
        let mut start = 0;
        let mut it = raw.chars().peekable();

        while let Some(c) = it.next() {
            match c {
                '\x1b' => match it.next() {
                    Some('[') => {
                        let mut params = String::new();
                        let mut fin = None;
                        for d in it.by_ref() {
                            if ('\x40'..='\x7e').contains(&d) {
                                fin = Some(d);
                                break;
                            }
                            params.push(d);
                        }
                        if fin == Some('m') {
                            push_span(&mut spans, start..text.len(), self.style);
                            start = text.len();
                            self.apply_sgr(&params);
                        }
                    }
                    Some(']') => {
                        while let Some(d) = it.next() {
                            if d == '\x07' {
                                break;
                            }
                            if d == '\x1b' {
                                it.next();
                                break;
                            }
                        }
                    }
                    _ => {}
                },
                '\t' => text.push_str("    "),
                c if c.is_control() => {}
                c => text.push(c),
            }
        }
        push_span(&mut spans, start..text.len(), self.style);

        if spans.iter().all(|s| s.style == Style::default()) {
            spans = highlight(&text);
        }
        (text, spans)
    }

    fn apply_sgr(&mut self, params: &str) {
        let nums: Vec<u16> = params
            .split([';', ':'])
            .map(|p| p.parse().unwrap_or(0))
            .collect();
        let s = &mut self.style;
        let mut i = 0;
        while i < nums.len() {
            match nums[i] {
                0 => *s = Style::default(),
                1 => s.bold = true,
                2 => s.dim = true,
                3 => s.italic = true,
                4 => s.underline = true,
                7 => s.inverse = true,
                22 => {
                    s.bold = false;
                    s.dim = false;
                }
                23 => s.italic = false,
                24 => s.underline = false,
                27 => s.inverse = false,
                n @ 30..=37 => s.fg = Color::Idx((n - 30) as u8),
                39 => s.fg = Color::Default,
                n @ 40..=47 => s.bg = Color::Idx((n - 40) as u8),
                49 => s.bg = Color::Default,
                n @ 90..=97 => s.fg = Color::Idx((n - 90 + 8) as u8),
                n @ 100..=107 => s.bg = Color::Idx((n - 100 + 8) as u8),
                n @ (38 | 48) => {
                    let (color, used) = extended(&nums[i + 1..]);
                    if let Some(c) = color {
                        if n == 38 {
                            s.fg = c;
                        } else {
                            s.bg = c;
                        }
                    }
                    i += used;
                }
                _ => {}
            }
            i += 1;
        }
    }
}

/// `38;5;n` ou `38;2;r;g;b` -> (couleur, nombre de parametres consommes)
fn extended(rest: &[u16]) -> (Option<Color>, usize) {
    match rest {
        [5, n, ..] => (Some(Color::Idx(*n as u8)), 2),
        [2, r, g, b, ..] => (Some(Color::Rgb(*r as u8, *g as u8, *b as u8)), 4),
        _ => (None, rest.len()),
    }
}

fn push_span(spans: &mut Vec<Span>, range: Range<usize>, style: Style) {
    if !range.is_empty() {
        spans.push(Span { range, style });
    }
}

fn fg(idx: u8) -> Style {
    Style { fg: Color::Idx(idx), ..Default::default() }
}

fn bold(idx: u8) -> Style {
    Style { fg: Color::Idx(idx), bold: true, ..Default::default() }
}

/// Coloration "comme dans un terminal" pour les lignes sans couleur ANSI.
pub fn highlight(text: &str) -> Vec<Span> {
    let t = text.trim_start();
    let off = text.len() - t.len();
    let all = |style: Style| vec![Span { range: 0..text.len(), style }];
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| t.starts_with(p));

    // docker buildx --progress=plain : "#12 [3/5] RUN ...", "#12 DONE 1.8s", "#5 CACHED"
    if let Some(rest) = t.strip_prefix('#') {
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        if digits > 0 && rest[digits..].starts_with(' ') {
            let id_end = off + 1 + digits;
            let body = &rest[digits + 1..];
            let body_style = if body.contains("ERROR") || body.contains("error:") {
                fg(RED)
            } else if body.starts_with("DONE") {
                fg(GREEN)
            } else if body.starts_with("CACHED") {
                fg(CYAN)
            } else if body.starts_with('[') {
                bold(BLUE + 8)
            } else if body.ends_with(" done") {
                fg(GREEN)
            } else {
                Style::default()
            };
            return vec![
                Span { range: 0..id_end, style: fg(GREY) },
                Span { range: id_end..text.len(), style: body_style },
            ];
        }
    }

    // Spring Boot : "2026-11-25T13:14:38.140Z  INFO 1 --- [middara] [main] f.b.m.App : message"
    if let Some((head, _)) = t.split_once(" --- ")
        && let Some((head_style, body_style)) = match head.split_whitespace().nth(1) {
            Some("ERROR") => Some((bold(RED + 8), fg(RED + 8))),
            Some("WARN") => Some((bold(YELLOW + 8), fg(YELLOW + 8))),
            Some("INFO") if t.contains(": Started ") => Some((fg(GREEN), bold(GREEN + 8))),
            Some("INFO") => Some((fg(GREEN), Style::default())),
            Some("DEBUG" | "TRACE") => Some((fg(GREY), fg(GREY))),
            _ => None,
        }
    {
        let end = off + head.len();
        return vec![
            Span { range: 0..end, style: head_style },
            Span { range: end..text.len(), style: body_style },
        ];
    }
    // traces Java
    if t.starts_with("at ") && t.contains('(') {
        return all(fg(GREY));
    }
    if starts(&["Caused by:", "APPLICATION FAILED TO START"]) {
        return all(fg(RED + 8));
    }

    if starts(&["BUILD SUCCESSFUL", "Application bundle generation complete"]) {
        return all(bold(GREEN + 8));
    }
    if starts(&["BUILD FAILED", "FAILURE:", "* What went wrong"]) {
        return all(bold(RED + 8));
    }
    if starts(&["e: ", "error", "ERROR", "Error:", "npm error", "npm ERR!", "✘", "X [ERROR]", "fatal:"])
    {
        return all(fg(RED + 8));
    }
    if starts(&["w: ", "warning", "WARNING", "WARN", "Warning:", "npm warn", "▲"]) {
        return all(fg(YELLOW + 8));
    }
    if starts(&["> Task ", "> Configure "]) {
        return all(fg(GREY));
    }
    if starts(&["Loaded image"]) || t.ends_with(": OK") {
        return all(fg(GREEN));
    }
    // docker compose : " Container middara-backend  Started"
    if starts(&["Container "]) {
        let ok = ["Started", "Running", "Healthy", "Recreated", "Created"];
        if ok.iter().any(|w| t.ends_with(w)) {
            return all(fg(GREEN));
        }
        return all(fg(CYAN));
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sgr_and_strips_cursor_codes() {
        let mut p = Parser::default();
        let (text, spans) = p.parse("\x1b[2K\x1b[32mok\x1b[0m done \x1b[1;31mKO\x1b[39m");
        assert_eq!(text, "ok done KO");
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].style.fg, Color::Idx(2));
        assert_eq!(spans[1].style, Style::default());
        assert!(spans[2].style.bold);
        assert_eq!(spans[2].style.fg, Color::Idx(1));
    }

    #[test]
    fn style_carries_over_lines() {
        let mut p = Parser::default();
        p.parse("\x1b[33mdebut");
        let (_, spans) = p.parse("suite");
        assert_eq!(spans[0].style.fg, Color::Idx(3));
    }

    #[test]
    fn extended_colors() {
        let mut p = Parser::default();
        let (_, s) = p.parse("\x1b[38;5;208ma\x1b[38;2;1;2;3mb");
        assert_eq!(s[0].style.fg, Color::Idx(208));
        assert_eq!(s[1].style.fg, Color::Rgb(1, 2, 3));
    }

    #[test]
    fn spring_highlight() {
        let line = "2026-11-25T13:14:21.640Z  WARN 1 --- [middara] [main] c.Foo : attention";
        let s = highlight(line);
        assert_eq!(s.len(), 2);
        assert_eq!(s[1].range.end, line.len());
        assert_eq!(s[1].style.fg, Color::Idx(YELLOW + 8));
        let started = highlight("2026-11-25T13:14:38.140Z  INFO 1 --- [main] f.App : Started App in 37.0 seconds");
        assert!(started[1].style.bold);
    }

    #[test]
    fn buildx_highlight() {
        let s = highlight("#10 DONE 9.4s");
        assert_eq!(s[0].range, 0..3);
        assert_eq!(s[1].style.fg, Color::Idx(GREEN));
    }
}
