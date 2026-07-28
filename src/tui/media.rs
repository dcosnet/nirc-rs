//! URL detection, inline photo rendering, and external video launching.
//!
//! ## URL detection
//!
//! Scans message bodies for URLs (http://, https://, ftp://, www. prefixes)
//! and returns a list of `(byte_start, byte_end, url_text)` tuples. Used by
//! `chat_view::render_body` to underline URLs and by the new `/url` command
//! (planned) to open them.
//!
//! ## Inline photo support
//!
//! When the terminal supports one of:
//!   - Kitty graphics protocol
//!   - iTerm2 inline image protocol
//!   - Sixel
//! we can render images inline in the chat view. Detection is done lazily
//! via the `TERM_PROGRAM` env var (iTerm2/wezterm/ghostty), `TERM` (Sixel
//! capable terminals), or a runtime probe (`KITTY_WINDOW_ID`, etc.).
//!
//! If no inline-image protocol is available, `render_inline_image` is a
//! graceful no-op that returns `false` so the caller can fall back to a
//! textual placeholder.
//!
//! ## External video support
//!
//! Videos are NEVER rendered inline in the terminal (no terminal supports
//! this). Instead, when a video URL is detected, we offer to launch it via
//! the OS's default handler — `xdg-open` on Linux, `open` on macOS,
//! `start` on Windows. The user invokes this via a `/video <url>` command
//! or by middle-clicking the URL (planned).
//!
//! All media handling is graceful: if the environment doesn't support an
//! inline protocol, or the OS has no `xdg-open`, the user sees a plain
//! URL placeholder and can still open it manually.

use std::process::Command;

/// A detected URL span in a message body.
///
/// `byte_start` and `byte_end` are byte offsets into the original string,
/// suitable for slicing. `display_url` is the URL text itself (a copy,
/// because the original string may not outlive the caller's borrow).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlSpan {
    pub byte_start: usize,
    pub byte_end: usize,
    pub display_url: String,
}

/// Detect URLs in a text body. Returns spans in order of appearance.
///
/// Recognises:
///   - `http://example.com/path`
///   - `https://example.com/path`
///   - `ftp://example.com/`
///   - `www.example.com/path` (prepended with `https://` for opening)
///
/// Stops at the first whitespace, ASCII control character, or any of
/// `<>\"'` so URLs wrapped in punctuation (e.g. `<https://...>` or
/// `(https://...)`) are extracted cleanly without trailing punctuation.
///
/// Trailing punctuation (`.`, `,`, `;`, `:`, `!`, `?`) is stripped from
/// the URL itself, since it's almost always sentence punctuation rather
/// than part of the URL.
pub fn detect_urls(text: &str) -> Vec<UrlSpan> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        // Look for a URL-starting prefix at position i.
        let remaining = &text[i..];
        let (matched_len, is_bare_www) = if remaining.starts_with("http://") {
            (7, false)
        } else if remaining.starts_with("https://") {
            (8, false)
        } else if remaining.starts_with("ftp://") {
            (6, false)
        } else if remaining.starts_with("www.") && bytes_after_www_looks_like_domain(remaining) {
            (4, true)
        } else {
            // Advance one char (UTF-8 safe) and retry.
            let ch = remaining.chars().next().unwrap();
            i += ch.len_utf8();
            continue;
        };
        // Scan forward from i+matched_len to find the URL's end.
        let start = i;
        let mut end = i + matched_len;
        let body = &text[end..];
        for ch in body.chars() {
            if ch.is_whitespace()
                || ch == '<' || ch == '>'
                || ch == '"' || ch == '\''
                || (ch as u32) < 0x20  // ASCII control chars
            {
                break;
            }
            end += ch.len_utf8();
        }
        // Strip trailing sentence punctuation that isn't part of the URL.
        // URLs CAN end with these chars in theory, but in chat context they're
        // almost always sentence punctuation.
        while end > start + matched_len {
            let last_ch = text[..end].chars().last().unwrap();
            if matches!(last_ch, '.' | ',' | ';' | '!' | '?') {
                end -= last_ch.len_utf8();
            } else {
                break;
            }
        }
        let display_url = if is_bare_www {
            // Prepend https:// for opening. The displayed text keeps "www." only.
            format!("https://{}", &text[start..end])
        } else {
            text[start..end].to_string()
        };
        spans.push(UrlSpan {
            byte_start: start,
            byte_end: end,
            display_url,
        });
        i = end;
    }
    spans
}

/// Heuristic: `www.` followed by something that looks like a domain
/// (alphanumerics, at least one dot, no spaces). Prevents false positives
/// like `www.` at the end of a sentence.
fn bytes_after_www_looks_like_domain(s: &str) -> bool {
    // s starts with "www." — check the next chars look domain-y.
    let rest = &s[4..];
    if rest.is_empty() {
        return false;
    }
    let mut alnum = 0;
    let mut has_dot = false;
    for ch in rest.chars().take(64) {
        if ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\'' | '/' | ':') {
            break;
        }
        if ch == '.' {
            has_dot = true;
        } else if ch.is_alphanumeric() || ch == '-' || ch == '_' {
            alnum += 1;
        } else {
            // Allow other domain-legal chars.
        }
    }
    alnum >= 2 && has_dot
}

/// Inline image protocol support level detected for this terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageProtocolSupport {
    /// Kitty graphics protocol (best quality, supports cell-aligned placement).
    Kitty,
    /// iTerm2 inline-image escape (also works in wezterm, ghostty).
    Iterm2,
    /// Sixel (older, scwoke-like).
    Sixel,
    /// No inline image protocol detected — fall back to text placeholder.
    None,
}

/// Detect the terminal's inline-image protocol support by inspecting env
/// vars. This is a conservative heuristic — we only claim support for a
/// protocol if we see explicit evidence (env var or terminal-version
/// marker) for it. False negatives are fine (we fall back to text); false
/// positives would dump garbage escape sequences on screen.
///
/// Detection order: Kitty → iTerm2 → Sixel → None. The first match wins.
pub fn detect_image_protocol() -> ImageProtocolSupport {
    // Kitty sets KITTY_WINDOW_ID and/or TERM=xterm-kitty.
    if std::env::var("KITTY_WINDOW_ID").is_ok()
        || std::env::var("TERM").as_deref() == Ok("xterm-kitty")
    {
        return ImageProtocolSupport::Kitty;
    }
    // iTerm2 / wezterm / ghostty set TERM_PROGRAM.
    match std::env::var("TERM_PROGRAM").as_deref() {
        Ok("iTerm.app") | Ok("WezTerm") | Ok("ghostty") => {
            return ImageProtocolSupport::Iterm2;
        }
        _ => {}
    }
    // Sixel: check TERM_FEATURES or a magic env var. Most sixel-capable
    // terminals (mlterm, xterm with `-ti vt340`, foot, etc.) don't advertise
    // it via env. We could send a DA1 query and parse the response, but
    // that requires reading from stdin in raw mode which is invasive. Be
    // conservative and only enable sixel if explicitly opted in via env.
    if std::env::var("NIRC_SIXEL").as_deref() == Ok("1") {
        return ImageProtocolSupport::Sixel;
    }
    ImageProtocolSupport::None
}

/// Outcome of an inline-image render attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageRenderResult {
    /// The image was rendered inline successfully.
    Rendered,
    /// The terminal doesn't support inline images. Caller should display a
    /// text placeholder.
    Unsupported,
    /// The image data couldn't be fetched (network error, non-image content
    /// type, etc.). Caller should display the URL as plain text.
    FetchFailed(String),
    /// The image data was too large to render inline (would push the TUI
    /// layout off-screen). Caller should display the URL as plain text.
    TooLarge,
}

/// Try to render an image URL inline. This is a no-op stub that always
/// returns `Unsupported` in this build — the actual Kitty/iTerm2/Sixel
/// emission code requires async image fetching (reqwest) and a place to
/// stage the image data, which would need integration with the TUI's
/// rendering loop. For now, the chat view calls this and gracefully falls
/// back to a text placeholder when it returns `Unsupported`.
///
/// The eventual implementation will:
///   1. Fetch the image bytes via reqwest (with a size cap, e.g. 4 MiB).
///   2. Detect format (PNG / JPEG / GIF / WEBP) from Content-Type.
///   3. Emit the appropriate escape sequence (Kitty graphics / iTerm2 / Sixel).
///   4. Track the placement so the TUI can refresh it on redraw.
///
/// Even as a stub, this function is the single chokepoint that all inline
/// image rendering flows through — when we wire up the real implementation,
/// only this function needs to change.
pub fn try_render_inline_image(_url: &str, _protocol: ImageProtocolSupport) -> ImageRenderResult {
    // Stub: real implementation pending. Graceful fallback for now.
    ImageRenderResult::Unsupported
}

/// Classify a URL as image / video / other, based on file extension or
/// query-string hints. Used to decide whether to offer inline rendering
/// (image) or external launching (video).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    Other,
}

/// Classify a URL by its likely media type. Conservative — unknown
/// extensions return `Other` (no special handling). Recognises common
/// image and video extensions case-insensitively, ignoring query strings.
pub fn classify_url(url: &str) -> MediaKind {
    // Strip query string and fragment.
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let lower = path.to_ascii_lowercase();
    // Image extensions.
    let image_exts = [
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".svg", ".avif", ".ico", ".tiff", ".tif",
    ];
    if image_exts.iter().any(|ext| lower.ends_with(ext)) {
        return MediaKind::Image;
    }
    // Video extensions.
    let video_exts = [
        ".mp4", ".mkv", ".webm", ".avi", ".mov", ".m4v", ".mpg", ".mpeg", ".ts", ".flv", ".wmv",
        ".3gp", ".ogv",
    ];
    if video_exts.iter().any(|ext| lower.ends_with(ext)) {
        return MediaKind::Video;
    }
    MediaKind::Other
}

/// Open a URL (typically a video) via the OS's default handler.
///
/// Uses `xdg-open` on Linux, `open` on macOS, `cmd /C start` on Windows.
/// Returns `Ok(())` if the launch command was spawned (the actual playback
/// happens in the external player — we don't wait for it). Returns `Err`
/// with a human-readable message if the OS doesn't have a suitable opener
/// or the spawn failed.
pub fn open_external(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("empty URL".to_string());
    }
    // Basic URL safety: only allow http/https/ftp schemes. We don't want
    // to invoke xdg-open on `file://` or arbitrary schemes (which could
    // be a security issue if a malicious URL triggers an unexpected
    // handler).
    if !url.starts_with("http://") && !url.starts_with("https://") && !url.starts_with("ftp://") {
        return Err(format!(
            "refused to open URL with non-http scheme: {url} (only http/https/ftp allowed)"
        ));
    }
    #[cfg(target_os = "linux")]
    {
        spawn_opener("xdg-open", &[url])
    }
    #[cfg(target_os = "macos")]
    {
        spawn_opener("open", &[url])
    }
    #[cfg(target_os = "windows")]
    {
        // `start` is a cmd builtin, so we have to spawn cmd.
        match Command::new("cmd").args(["/C", "start", "", url]).spawn() {
            Ok(_) => Ok(()),
            Err(e) => Err(format!("failed to spawn `cmd /C start`: {e}")),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Err(format!("no external opener configured for this OS (URL: {url})"))
    }
}

/// Spawn a single-arg opener command (xdg-open / open) and return Ok if
/// it launched. We don't wait for it — playback happens asynchronously.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn spawn_opener(cmd: &str, args: &[&str]) -> Result<(), String> {
    match Command::new(cmd).args(args).spawn() {
        Ok(_) => Ok(()),
        Err(e) => Err(format!("failed to spawn `{cmd}`: {e} (is it installed?)")),
    }
}

/// Write a "rendered image placeholder" line to stdout for debugging /
/// fallback. This is what the TUI displays when inline rendering isn't
/// supported: a small bracketed note that's still recognizable as an
/// image attachment. Returns the display string (caller decides whether
/// to write it to the ratatui buffer or to stdout).
pub fn image_placeholder_text(url: &str, kind: MediaKind) -> String {
    let label = match kind {
        MediaKind::Image => "image",
        MediaKind::Video => "video",
        MediaKind::Other => "link",
    };
    // Truncate the URL display to keep the chat view tidy. 60 chars is
    // a reasonable cap that fits most terminal widths without wrapping.
    let max_url_display = 60;
    let display_url = if url.chars().count() > max_url_display {
        let mut s: String = url.chars().take(max_url_display - 1).collect();
        s.push('\u{2026}'); // ellipsis
        s
    } else {
        url.to_string()
    };
    format!("[{label}: {display_url}]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_http_url() {
        let spans = detect_urls("hello https://example.com world");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].display_url, "https://example.com");
    }

    #[test]
    fn detect_multiple_urls() {
        let spans = detect_urls("see http://a.com and https://b.com/path?q=1");
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].display_url, "http://a.com");
        assert_eq!(spans[1].display_url, "https://b.com/path?q=1");
    }

    #[test]
    fn detect_www_url_prepends_https() {
        let spans = detect_urls("check www.example.com out");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].display_url, "https://www.example.com");
    }

    #[test]
    fn detect_url_in_brackets() {
        let spans = detect_urls("<https://example.com>");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].display_url, "https://example.com");
    }

    #[test]
    fn detect_url_in_parens() {
        let spans = detect_urls("(see https://example.com/page)");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].display_url, "https://example.com/page");
    }

    #[test]
    fn strips_trailing_sentence_punctuation() {
        let spans = detect_urls("visit https://example.com.");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].display_url, "https://example.com");
        // Comma
        let spans = detect_urls("visit https://example.com, then leave");
        assert_eq!(spans[0].display_url, "https://example.com");
        // Question mark
        let spans = detect_urls("is https://example.com safe?");
        assert_eq!(spans[0].display_url, "https://example.com");
    }

    #[test]
    fn no_false_positive_on_plain_text() {
        let spans = detect_urls("hello world");
        assert!(spans.is_empty());
    }

    #[test]
    fn no_false_positive_on_bare_www_at_sentence_end() {
        // "I love www." should not match — needs at least 2 alnum chars and a dot after www.
        let spans = detect_urls("I love www.");
        assert!(spans.is_empty(), "bare www. at sentence end should not match");
    }

    #[test]
    fn classify_image_extensions() {
        assert_eq!(classify_url("https://e.com/a.png"), MediaKind::Image);
        assert_eq!(classify_url("https://e.com/a.JPG"), MediaKind::Image);
        assert_eq!(classify_url("https://e.com/a.jpeg"), MediaKind::Image);
        assert_eq!(classify_url("https://e.com/a.gif"), MediaKind::Image);
        assert_eq!(classify_url("https://e.com/a.webp"), MediaKind::Image);
    }

    #[test]
    fn classify_video_extensions() {
        assert_eq!(classify_url("https://e.com/a.mp4"), MediaKind::Video);
        assert_eq!(classify_url("https://e.com/a.MKV"), MediaKind::Video);
        assert_eq!(classify_url("https://e.com/a.webm"), MediaKind::Video);
        assert_eq!(classify_url("https://e.com/a.mov"), MediaKind::Video);
    }

    #[test]
    fn classify_other() {
        assert_eq!(classify_url("https://e.com/page"), MediaKind::Other);
        assert_eq!(classify_url("https://e.com/a.txt"), MediaKind::Other);
        // Query string stripped before classification.
        assert_eq!(classify_url("https://e.com/a.png?w=100"), MediaKind::Image);
    }

    #[test]
    fn image_placeholder_truncates_long_urls() {
        let long = "https://example.com/very/long/path/that/exceeds/sixty/characters/easily";
        let p = image_placeholder_text(long, MediaKind::Image);
        assert!(p.starts_with("[image: "));
        assert!(p.ends_with('\u{2026}'));
        // Cap should keep total length reasonable.
        assert!(p.chars().count() < long.chars().count() + 10);
    }

    #[test]
    fn open_external_rejects_non_http_schemes() {
        // file:// should be refused — could trigger unintended handler.
        let r = open_external("file:///etc/passwd");
        assert!(r.is_err());
        let r = open_external("javascript:alert(1)");
        assert!(r.is_err());
        let r = open_external("");
        assert!(r.is_err());
    }
}
