//! Text formatting in messages: IRC formatting codes, ANSI colour
//! sequences, and the decoding of lines that are not UTF-8.
//!
//! Codes understood: bold (0x02), italic (0x1D), underline (0x1F),
//! strikethrough (0x1E), monospace (0x11, no visible effect), reverse (0x16),
//! reset (0x0F), colour (0x03, 0-99), hex colour (0x04) and ANSI SGR
//! (`ESC [ ... m`). Every other control character and escape sequence is
//! dropped, so text from the network never reaches the terminal as a command.

use std::borrow::Cow;

/// Formatting of a piece of text. Colours are xterm 256-colour indexes;
/// `None` is the default colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Attrs {
    pub fg: Option<u8>,
    pub bg: Option<u8>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub reverse: bool,
}

/// IRC colours 0-98 as xterm indexes (99 is "default"). 0-15 use the
/// terminal's own 16 colours, 16-98 are the extended mIRC palette.
const IRC_COLORS: [u8; 99] = [
    15, 0, 4, 2, 9, 1, 5, 3, 11, 10, 6, 14, 12, 13, 8, 7,
    52, 94, 100, 58, 22, 29, 23, 24, 17, 54, 53, 89,
    88, 130, 142, 64, 28, 35, 30, 25, 18, 91, 90, 125,
    124, 166, 184, 106, 34, 49, 37, 33, 19, 129, 127, 161,
    196, 208, 226, 154, 46, 86, 51, 75, 21, 171, 201, 198,
    203, 215, 227, 191, 83, 122, 87, 111, 63, 177, 207, 205,
    217, 223, 229, 193, 157, 158, 159, 153, 147, 183, 219, 212,
    16, 233, 235, 237, 239, 241, 244, 247, 250, 254, 231,
];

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
fn hex_color(c: &[char], i: &mut usize) -> Option<u8> {
    let mut v = 0u32;
    for ch in c.get(*i..*i + 6)? {
        v = v * 16 + ch.to_digit(16)?;
    }
    *i += 6;
    Some(rgb_index((v >> 16) as u8, (v >> 8) as u8, v as u8))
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
            n @ 30..=37 => a.fg = Some((n - 30) as u8),
            n @ 40..=47 => a.bg = Some((n - 40) as u8),
            n @ 90..=97 => a.fg = Some((n - 90 + 8) as u8),
            n @ 100..=107 => a.bg = Some((n - 100 + 8) as u8),
            39 => a.fg = None,
            49 => a.bg = None,
            n @ (38 | 48) => {
                let byte = |k: usize| p.get(k).map_or(0, |v| (*v).min(255) as u8);
                let color = match p.get(i + 1) {
                    Some(5) => { let v = byte(i + 2); i += 2; Some(v) }
                    Some(2) => { let v = rgb_index(byte(i + 2), byte(i + 3), byte(i + 4)); i += 4; Some(v) }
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
                    a.fg = IRC_COLORS.get(fg as usize).copied();
                    if let Some(bg) = bg { a.bg = IRC_COLORS.get(bg as usize).copied(); }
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
        assert_eq!(one("\x034hi"), ("hi".into(), Attrs { fg: Some(9), ..Default::default() }));
        assert_eq!(one("\x0304,01hi"), ("hi".into(), Attrs { fg: Some(9), bg: Some(0), ..Default::default() }));
        // Only two digits belong to the colour.
        assert_eq!(one("\x030412").0, "12");
        // A comma without a colour after it is text.
        assert_eq!(one("\x034, ok").0, ", ok");
        assert_eq!(one("\x0398x").1.fg, Some(231));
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
        assert_eq!(parse("\x030,4a\x031b")[1].1, Attrs { fg: Some(0), bg: Some(9), ..Default::default() });
    }

    #[test]
    fn hex_colors() {
        assert_eq!(one("\x04FF0000x").1.fg, Some(196));
        assert_eq!(one("\x04ff0000,0000FFx").1.bg, Some(21));
        assert_eq!(one("\x04zz").0, "zz");
        assert_eq!(one("\x04808080x").1.fg, Some(244));
    }

    #[test]
    fn ansi_sequences() {
        assert_eq!(one("\x1b[1;31;44mx").1, Attrs { fg: Some(1), bg: Some(4), bold: true, ..Default::default() });
        assert_eq!(one("\x1b[38;5;208mx").1.fg, Some(208));
        assert_eq!(one("\x1b[38;2;255;0;0mx").1.fg, Some(196));
        assert_eq!(one("\x1b[91mx\x1b[0m").1.fg, Some(9));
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
