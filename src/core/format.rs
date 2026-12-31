//! Text formatting in messages: IRC formatting codes, ANSI colour
//! sequences, and the decoding of lines that are not UTF-8.
//!
//! Codes understood: bold (0x02), italic (0x1D), underline (0x1F),
//! strikethrough (0x1E), monospace (0x11, no visible effect), reverse (0x16),
//! reset (0x0F), colour (0x03, 0-99), hex colour (0x04) and ANSI SGR
//! (`ESC [ ... m`). Every other control character and escape sequence is
//! dropped, so text from the network never reaches the terminal as a command.

use std::borrow::Cow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    /// One of the 16 basic IRC colours.
    Irc(u8),
    /// An entry of the terminal's 256 colours.
    Index(u8),
    /// 0xRRGGBB
    Rgb(u32),
}

/// Formatting of a piece of text; `None` is the default colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Attrs {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub reverse: bool,
}

/// IRC colours 0-15 as indexes of the terminal's own 16 colours.
const IRC_TERMINAL: [u8; 16] = [15, 0, 4, 2, 9, 1, 5, 3, 11, 10, 6, 14, 12, 13, 8, 7];

/// IRC colours 0-98 as mIRC draws them (99 is "default").
const IRC_RGB: [u32; 99] = [
    0xFFFFFF, 0x000000, 0x00007F, 0x009300, 0xFF0000, 0x7F0000, 0x9C009C, 0xFC7F00,
    0xFFFF00, 0x00FC00, 0x009393, 0x00FFFF, 0x0000FC, 0xFF00FF, 0x7F7F7F, 0xD2D2D2,
    0x470000, 0x472100, 0x474700, 0x324700, 0x004700, 0x00472C,
    0x004747, 0x002747, 0x000047, 0x2E0047, 0x470047, 0x47002A,
    0x740000, 0x743A00, 0x747400, 0x517400, 0x007400, 0x007449,
    0x007474, 0x004074, 0x000074, 0x4B0074, 0x740074, 0x740045,
    0xB50000, 0xB56300, 0xB5B500, 0x7DB500, 0x00B500, 0x00B571,
    0x00B5B5, 0x0063B5, 0x0000B5, 0x7500B5, 0xB500B5, 0xB5006B,
    0xFF0000, 0xFF8C00, 0xFFFF00, 0xB2FF00, 0x00FF00, 0x00FFA0,
    0x00FFFF, 0x008CFF, 0x0000FF, 0xA500FF, 0xFF00FF, 0xFF0098,
    0xFF5959, 0xFFB459, 0xFFFF71, 0xCFFF60, 0x6FFF6F, 0x65FFC9,
    0x6DFFFF, 0x59B4FF, 0x5959FF, 0xC459FF, 0xFF66FF, 0xFF59BC,
    0xFF9C9C, 0xFFD39C, 0xFFFF9C, 0xE2FF9C, 0x9CFF9C, 0x9CFFDB,
    0x9CFFFF, 0x9CD3FF, 0x9C9CFF, 0xDC9CFF, 0xFF9CFF, 0xFF94D3,
    0x000000, 0x131313, 0x282828, 0x363636, 0x4D4D4D, 0x656565,
    0x818181, 0x9F9F9F, 0xBCBCBC, 0xE2E2E2, 0xFFFFFF,
];

/// How colours are written to the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ColorMode {
    /// The terminal takes 24-bit colours; otherwise the nearest of its 256.
    pub exact: bool,
    /// IRC colours 0-15 as in mIRC (`true`) or in the terminal's own 16.
    /// `None`: as in mIRC in drawings, see [`ColorMode::for_message`].
    pub mirc: Option<bool>,
}

impl ColorMode {
    /// Settle `mirc` for one message. A drawing needs one set of colours: red
    /// 4 and red 52 are the same red, and in the terminal's own shade the
    /// first would stand out from the second. Text that only has a text
    /// colour keeps the terminal's, which are chosen to be readable.
    pub fn for_message(mut self, pieces: &[(String, Attrs)]) -> Self {
        self.mirc.get_or_insert_with(|| {
            pieces.iter().any(|(text, a)| {
                a.bg.is_some() || matches!(a.fg, Some(Color::Rgb(_))) || text.chars().any(is_block)
            })
        });
        self
    }
}

/// Characters that drawings are filled with: blocks, shades, and the sixths
/// and eighths of newer art.
pub fn is_block(c: char) -> bool {
    matches!(c, '\u{2580}'..='\u{259f}' | '\u{1fb00}'..='\u{1fb9f}' | '\u{1cd00}'..='\u{1cde5}' | '\u{25e2}'..='\u{25e5}')
}

impl Color {
    pub fn to_terminal(self, mode: ColorMode) -> ratatui::style::Color {
        use ratatui::style::Color as Out;
        let rgb = match self {
            Self::Irc(n) if mode.mirc != Some(true) => return Out::Indexed(IRC_TERMINAL[n as usize % 16]),
            Self::Irc(n) => IRC_RGB[n as usize % 16],
            // 16-255 are the same everywhere; written like the other exact
            // colours, they cannot differ from them.
            Self::Index(n) if n < 16 || !mode.exact => return Out::Indexed(n),
            Self::Index(n) => index_rgb(n),
            Self::Rgb(v) => v,
        };
        let [_, r, g, b] = rgb.to_be_bytes();
        if mode.exact { Out::Rgb(r, g, b) } else { Out::Indexed(rgb_index(r, g, b)) }
    }

    fn irc(n: u8) -> Option<Self> {
        if n < 16 { Some(Self::Irc(n)) } else { IRC_RGB.get(n as usize).map(|v| Self::Rgb(*v)) }
    }
}

/// Entry 16-255 of the xterm colours: the 6x6x6 cube, then the grey ramp.
fn index_rgb(n: u8) -> u32 {
    let [r, g, b] = if n >= 232 {
        [8 + (n - 232) * 10; 3]
    } else {
        let n = n.saturating_sub(16);
        [n / 36, n / 6 % 6, n % 6].map(|v| if v == 0 { 0 } else { 55 + v * 40 })
    };
    u32::from_be_bytes([0, r, g, b])
}

/// Nearest entry of the xterm colour cube or grey ramp.
fn rgb_index(r: u8, g: u8, b: u8) -> u8 {
    const STEPS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let near = |v: u8| (0..6).min_by_key(|&i| (STEPS[i] - v as i32).abs()).unwrap_or(0);
    let dist = |x: i32, y: i32, z: i32| {
        (x - r as i32).pow(2) + (y - g as i32).pow(2) + (z - b as i32).pow(2)
    };
    let (ri, gi, bi) = (near(r), near(g), near(b));
    let cube = dist(STEPS[ri], STEPS[gi], STEPS[bi]);
    let avg = (r as i32 + g as i32 + b as i32) / 3;
    let step = ((avg - 8 + 5) / 10).clamp(0, 23);
    let level = 8 + step * 10;
    if dist(level, level, level) < cube {
        232 + step as u8
    } else {
        (16 + 36 * ri + 6 * gi + bi) as u8
    }
}

/// Up to two digits at `*i`; advances past them.
fn two_digits(c: &[char], i: &mut usize) -> Option<u8> {
    let mut v = None;
    for _ in 0..2 {
        match c.get(*i).and_then(|ch| ch.to_digit(10)) {
            Some(d) => { v = Some(v.unwrap_or(0) * 10 + d as u8); *i += 1; }
            None => break,
        }
    }
    v
}

/// Exactly six hex digits at `*i`; advances past them.
fn hex_color(c: &[char], i: &mut usize) -> Option<Color> {
    let mut v = 0u32;
    for ch in c.get(*i..*i + 6)? {
        v = v * 16 + ch.to_digit(16)?;
    }
    *i += 6;
    Some(Color::Rgb(v))
}

/// Foreground and optional `,background` in either colour notation. `None`
/// when no colour follows the code (which resets both).
fn color_pair<T>(c: &[char], i: &mut usize, read: fn(&[char], &mut usize) -> Option<T>) -> Option<(T, Option<T>)> {
    let fg = read(c, i)?;
    let mut bg = None;
    if c.get(*i) == Some(&',') {
        let mut j = *i + 1;
        if let Some(v) = read(c, &mut j) { bg = Some(v); *i = j; }
    }
    Some((fg, bg))
}

/// Apply the parameters of one ANSI SGR sequence.
fn sgr(params: &str, a: &mut Attrs) {
    let p: Vec<u32> = params.split([';', ':']).map(|s| s.parse().unwrap_or(0)).collect();
    let mut i = 0;
    while i < p.len() {
        match p[i] {
            0 => *a = Attrs::default(),
            1 => a.bold = true,
            3 => a.italic = true,
            4 => a.underline = true,
            7 => a.reverse = true,
            9 => a.strike = true,
            22 => a.bold = false,
            23 => a.italic = false,
            24 => a.underline = false,
            27 => a.reverse = false,
            29 => a.strike = false,
            n @ 30..=37 => a.fg = Some(Color::Index((n - 30) as u8)),
            n @ 40..=47 => a.bg = Some(Color::Index((n - 40) as u8)),
            n @ 90..=97 => a.fg = Some(Color::Index((n - 90 + 8) as u8)),
            n @ 100..=107 => a.bg = Some(Color::Index((n - 100 + 8) as u8)),
            39 => a.fg = None,
            49 => a.bg = None,
            n @ (38 | 48) => {
                let byte = |k: usize| p.get(k).map_or(0, |v| (*v).min(255) as u8);
                let color = match p.get(i + 1) {
                    Some(5) => { let v = byte(i + 2); i += 2; Some(Color::Index(v)) }
                    Some(2) => { let v = u32::from_be_bytes([0, byte(i + 2), byte(i + 3), byte(i + 4)]); i += 4; Some(Color::Rgb(v)) }
                    _ => None,
                };
                if color.is_some() {
                    if n == 38 { a.fg = color } else { a.bg = color }
                }
            }
            _ => {}
        }
        i += 1;
    }
}

/// Skip an escape sequence whose ESC is at `i - 1`; colours are applied.
fn escape(c: &[char], i: &mut usize, a: &mut Attrs) {
    match c.get(*i) {
        Some('[') => {
            let start = *i + 1;
            let mut j = start;
            while c.get(j).is_some_and(|ch| ('\x20'..='\x3f').contains(ch)) { j += 1; }
            if c.get(j) == Some(&'m') {
                let params: String = c[start..j].iter().collect();
                sgr(&params, a);
            }
            // The final byte belongs to the sequence.
            *i = if c.get(j).is_some_and(|ch| ('\x40'..='\x7e').contains(ch)) { j + 1 } else { j };
        }
        // OSC, DCS, SOS, PM, APC: text up to BEL or ESC \.
        Some(']' | 'P' | 'X' | '^' | '_') => {
            let mut j = *i + 1;
            while let Some(ch) = c.get(j) {
                if *ch == '\x07' { j += 1; break; }
                if *ch == '\x1b' { j += if c.get(j + 1) == Some(&'\\') { 2 } else { 0 }; break; }
                j += 1;
            }
            *i = j;
        }
        _ => {}
    }
}

/// Split `input` into pieces of equally formatted plain text. Newlines are
/// kept, tabs become four spaces.
pub fn parse(input: &str) -> Vec<(String, Attrs)> {
    if !input.chars().any(|c| c.is_control()) {
        return if input.is_empty() { Vec::new() } else { vec![(input.to_owned(), Attrs::default())] };
    }
    let c: Vec<char> = input.chars().collect();
    let mut out: Vec<(String, Attrs)> = Vec::new();
    let mut push = |s: &str, a: Attrs| match out.last_mut() {
        Some((t, last)) if *last == a => t.push_str(s),
        _ => out.push((s.to_owned(), a)),
    };
    let mut a = Attrs::default();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        i += 1;
        match ch {
            '\x02' => a.bold = !a.bold,
            '\x1d' => a.italic = !a.italic,
            '\x1f' => a.underline = !a.underline,
            '\x1e' => a.strike = !a.strike,
            '\x16' => a.reverse = !a.reverse,
            '\x0f' => a = Attrs::default(),
            '\x03' => match color_pair(&c, &mut i, two_digits) {
                Some((fg, bg)) => {
                    a.fg = Color::irc(fg);
                    if let Some(bg) = bg { a.bg = Color::irc(bg); }
                }
                None => { a.fg = None; a.bg = None; }
            },
            '\x04' => match color_pair(&c, &mut i, hex_color) {
                Some((fg, bg)) => { a.fg = Some(fg); if bg.is_some() { a.bg = bg; } }
                None => { a.fg = None; a.bg = None; }
            },
            '\x1b' => escape(&c, &mut i, &mut a),
            '\t' => push("    ", a),
            '\n' => push("\n", a),
            _ if ch.is_control() => {}
            _ => push(ch.encode_utf8(&mut [0; 4]), a),
        }
    }
    out
}

/// `input` without any formatting code or control character: what logs,
/// notifications and nick matching use.
pub fn strip(input: &str) -> Cow<'_, str> {
    if input.chars().any(|c| c.is_control()) {
        Cow::Owned(parse(input).into_iter().map(|(t, _)| t).collect())
    } else {
        Cow::Borrowed(input)
    }
}

/// Whether `text` mentions `word` as a word of its own, in any case. Both
/// ends must not continue a name, so "al" is not in "shall", while names
/// with punctuation such as "a-b" or "[x]" are found.
pub fn mentions(text: &str, word: &str) -> bool {
    if word.is_empty() { return false; }
    let (text, word) = (strip(text).to_lowercase(), word.to_lowercase());
    let inside = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    text.match_indices(&word).any(|(i, m)| {
        !inside(text[..i].chars().next_back()) && !inside(text[i + m.len()..].chars().next())
    })
}

/// Bytes 0x80-0xFF of code page 437, the DOS character set ANSI art uses.
const CP437: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";
/// Bytes 0x80-0x9F of Windows-1252; the rest equals Latin-1.
const CP1252: &str = "€\u{81}‚ƒ„…†‡ˆ‰Š‹Œ\u{8d}Ž\u{8f}\u{90}‘’“”•–—˜™š›œ\u{9d}žŸ";

/// Decode a line from the network. UTF-8 is used as it is. A line that is
/// mostly UTF-8 but was cut inside a character loses only that character.
/// Anything else is code page 437 when it has a run of box or block
/// characters, and Windows-1252 otherwise.
pub fn decode_line(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    let (mut good, mut bad) = (0usize, 0usize);
    for chunk in bytes.utf8_chunks() {
        good += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        bad += usize::from(!chunk.invalid().is_empty());
    }
    // A single broken character at the very end is a cut, not a code page.
    let body = bytes.iter().rposition(|b| !matches!(b, b'\r' | b'\n' | b'\x01')).map_or(0, |p| p + 1);
    let cut = matches!(std::str::from_utf8(&bytes[..body]), Err(e) if e.error_len().is_none() && body - e.valid_up_to() > 1);
    if good > bad || cut {
        return bytes.utf8_chunks().map(|c| c.valid()).collect();
    }
    let art = bytes.windows(3).any(|w| w.iter().all(|b| (0xb0..=0xdf).contains(b)));
    let table: Vec<char> = if art { CP437.chars().collect() } else { CP1252.chars().collect() };
    bytes.iter().map(|&b| match b {
        0x80.. => table.get(b as usize - 0x80).copied().unwrap_or(b as char),
        _ => b as char,
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(s: &str) -> (String, Attrs) {
        let v = parse(s);
        assert_eq!(v.len(), 1, "{v:?}");
        v.into_iter().next().unwrap()
    }

    #[test]
    fn colors_with_one_and_two_digits() {
        assert_eq!(one("\x034hi"), ("hi".into(), Attrs { fg: Some(Color::Irc(4)), ..Default::default() }));
        assert_eq!(one("\x0304,01hi"), ("hi".into(), Attrs { fg: Some(Color::Irc(4)), bg: Some(Color::Irc(1)), ..Default::default() }));
        // Only two digits belong to the colour.
        assert_eq!(one("\x030412").0, "12");
        // A comma without a colour after it is text.
        assert_eq!(one("\x034, ok").0, ", ok");
        assert_eq!(one("\x0398x").1.fg, Some(Color::Rgb(0xFFFFFF)));
        assert_eq!(one("\x0399x").1.fg, None);
    }

    #[test]
    fn bare_color_code_and_reset() {
        let v = parse("\x02\x034,2a\x03b\x0fc");
        assert_eq!(v[1], ("b".into(), Attrs { bold: true, ..Default::default() }));
        assert_eq!(v[2], ("c".into(), Attrs::default()));
    }

    #[test]
    fn foreground_only_keeps_background() {
        assert_eq!(parse("\x030,4a\x031b")[1].1, Attrs { fg: Some(Color::Irc(1)), bg: Some(Color::Irc(4)), ..Default::default() });
    }

    #[test]
    fn hex_colors() {
        assert_eq!(one("\x04FF0000x").1.fg, Some(Color::Rgb(0xFF0000)));
        assert_eq!(one("\x04ff0000,0000FFx").1.bg, Some(Color::Rgb(0xFF)));
        assert_eq!(one("\x04zz").0, "zz");
        assert_eq!(one("\x04808080x").1.fg, Some(Color::Rgb(0x808080)));
    }

    #[test]
    fn every_pair_of_text_and_background() {
        for f in 0..99u8 {
            for b in 0..99u8 {
                let a = one(&format!("\x03{f:02},{b:02}\u{2580}")).1;
                assert_eq!((a.fg, a.bg), (Color::irc(f), Color::irc(b)));
                assert!(a.fg.is_some() && a.bg.is_some());
            }
        }
    }

    #[test]
    fn colors_for_each_kind_of_terminal() {
        use ratatui::style::Color as Out;
        let sky = one("\x0335x").1.fg.unwrap();
        let mode = |exact, mirc| ColorMode { exact, mirc: Some(mirc) };
        assert_eq!(sky.to_terminal(mode(true, false)), Out::Rgb(0, 0x40, 0x74));
        assert_eq!(sky.to_terminal(mode(false, false)), Out::Indexed(24), "nearest of 256");
        assert_eq!(Color::Rgb(0x808080).to_terminal(mode(false, false)), Out::Indexed(244));
        assert_eq!(Color::Irc(12).to_terminal(mode(true, false)), Out::Indexed(12), "follows the theme");
        assert_eq!(Color::Irc(12).to_terminal(mode(true, true)), Out::Rgb(0, 0, 0xFC));
        assert_eq!(Color::Irc(12).to_terminal(mode(false, true)), Out::Indexed(21));
        assert_eq!(Color::Index(208).to_terminal(mode(false, true)), Out::Indexed(208));
        assert_eq!(Color::Index(208).to_terminal(mode(true, true)), Out::Rgb(255, 135, 0));
        assert_eq!(Color::Index(9).to_terminal(mode(true, true)), Out::Indexed(9));
        for n in 16..=255u8 {
            let [_, r, g, b] = index_rgb(n).to_be_bytes();
            assert_eq!(index_rgb(rgb_index(r, g, b)), index_rgb(n), "{n}");
        }
    }

    #[test]
    fn drawings_use_one_set_of_colors() {
        let mirc = |s: &str| ColorMode::default().for_message(&parse(s)).mirc.unwrap();
        assert!(!mirc("hello") && !mirc("\x034red text\x03 and \x0312blue"));
        assert!(mirc("\x034,1on black") && mirc("\x034\u{2588}") && mirc("\x0352x") && mirc("\x034\u{1fb00}"));
        let off = ColorMode { mirc: Some(false), ..Default::default() };
        assert_eq!(off.for_message(&parse("\x034\u{2588}")).mirc, Some(false));
        // Every pair of equal colours is sent the same way.
        for exact in [true, false] {
            let mode = ColorMode { exact, mirc: Some(true) };
            for (a, b) in [(4, 52), (1, 88), (0, 98), (8, 54), (11, 58), (13, 62)] {
                assert_eq!(Color::irc(a).unwrap().to_terminal(mode), Color::irc(b).unwrap().to_terminal(mode), "{a} {b}");
            }
        }
    }

    #[test]
    fn ansi_sequences() {
        assert_eq!(one("\x1b[1;31;44mx").1, Attrs { fg: Some(Color::Index(1)), bg: Some(Color::Index(4)), bold: true, ..Default::default() });
        assert_eq!(one("\x1b[38;5;208mx").1.fg, Some(Color::Index(208)));
        assert_eq!(one("\x1b[38;2;255;0;0mx").1.fg, Some(Color::Rgb(0xFF0000)));
        assert_eq!(one("\x1b[91mx\x1b[0m").1.fg, Some(Color::Index(9)));
    }

    #[test]
    fn terminal_commands_are_dropped() {
        assert_eq!(strip("a\x1b[2J\x1b[10;5Hb\x1b]0;title\x07c\x1b]52;c;eA==\x1b\\d\x07\u{9b}e"), "abcde");
        for s in ["\x1b", "\x1b[", "\x1b[3", "\x1b]", "\x03", "\x04", "\x04ff", "\x1b[38;5m", "\x1b[38;2;1m", "\x1b[99999999999m"] {
            assert_eq!(strip(s).replace("ff", ""), "", "{s:?}");
        }
    }

    #[test]
    fn mentions_whole_names_only() {
        for t in ["al", "hey AL!", "al: hi", "\x034al\x03 \u{e9}", "shall we, al?", "<al>"] { assert!(mentions(t, "al"), "{t}"); }
        for t in ["shall", "al_", "also", "\u{e9}al", ""] { assert!(!mentions(t, "al"), "{t}"); }
        assert!(mentions("ping a-b[x]", "A-B[x]") && mentions("so [x], hi", "[x]") && !mentions("x", ""));
    }

    #[test]
    fn plain_text_is_borrowed() {
        assert!(matches!(strip("no codes, 100% <plain>"), Cow::Borrowed(_)));
        assert!(parse("").is_empty());
    }

    #[test]
    fn decodes_code_pages() {
        assert_eq!(CP437.chars().count(), 128);
        assert_eq!(CP1252.chars().count(), 32);
        assert_eq!(decode_line("häß ░▒▓".as_bytes()), "häß ░▒▓");
        assert_eq!(decode_line(b"\xb0\xb1\xb2\xdb\xdc\xdf"), "░▒▓█▄▀");
        assert_eq!(decode_line(b"caf\xe9 \x80 5"), "café € 5");
        assert_eq!(decode_line(b"na\xefve\r\n"), "naïve\r\n");
        // The server cut a UTF-8 line inside a character.
        assert_eq!(decode_line(b"ab \xe2\x96\r\n"), "ab \r\n");
        assert_eq!(decode_line(b"\xe2\x96\x88\xe2\x96\x88\xe2\x96"), "██");
    }
}
