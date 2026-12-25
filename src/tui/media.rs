//! URLs in messages: detection (for underlining and `/url`), image /
//! video / link classification, and opening them with the desktop's
//! default handler (`xdg-open` on Linux, `open` on macOS, `start` on
//! Windows). Only http(s) and www. URLs are handed to the handler.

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
        // almost always sentence punctuation. A closing paren is kept only
        // when the URL opened one, e.g. `.../Rust_(language)`.
        while end > start + matched_len {
            let last_ch = text[..end].chars().last().unwrap();
            let url = &text[start..end];
            let unbalanced = |open: char, close: char| url.matches(close).count() > url.matches(open).count();
            let strip = match last_ch {
                '.' | ',' | ';' | ':' | '!' | '?' => true,
                ')' => unbalanced('(', ')'),
                ']' => unbalanced('[', ']'),
                _ => false,
            };
            if !strip { break; }
            end -= last_ch.len_utf8();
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

/// Classify a URL as image / video / other, based on file extension or
/// query-string hints. Used to label links and the `/image` and
/// `/video` replies.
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
    fn detect_url_keeps_balanced_parens() {
        let spans = detect_urls("see https://en.wikipedia.org/wiki/Rust_(language).");
        assert_eq!(spans[0].display_url, "https://en.wikipedia.org/wiki/Rust_(language)");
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
