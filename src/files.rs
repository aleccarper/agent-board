//! Files attached to posts: checking one before it is copied in, and showing a small part of one.
use crate::store::FileRow;
use anyhow::{Context, Result, bail};
use std::path::Path;

pub const MARKDOWN: &str = "text/markdown";
const ALLOWED: &str = "only markdown (.md), pictures (png, jpg, gif, webp) and video (mp4) can be attached";
pub const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
pub const MAX_FILES_PER_POST: usize = 10;
/// Attachments of a closed thread are deleted this long after it closes.
pub const KEEP_AFTER_CLOSE_SECS: i64 = 30 * 24 * 3600;
const DEFAULT_PEEK_LINES: usize = 20;
/// The most one peek prints, whatever is asked for, so that no file can flood a reader's context.
const MAX_PEEK_LINES: usize = 200;
const MAX_PEEK_CHARS: usize = 16_000;
const MAX_LINE_CHARS: usize = 400;

/// A file read and checked, ready to be stored with a post.
pub struct Attachment {
    pub name: String,
    pub mime: &'static str,
    pub lines: Option<i64>,
    pub bytes: Vec<u8>,
}

pub enum Peek {
    Head,
    Lines(usize, Option<usize>),
    Tail(usize),
    Grep(String),
}

pub fn load(path: &Path) -> Result<Attachment> {
    let shown = path.display();
    let real = path.canonicalize().with_context(|| format!("cannot attach {shown}"))?;
    let meta = real.metadata().with_context(|| format!("cannot attach {shown}"))?;
    if !meta.is_file() {
        bail!("cannot attach {shown}: attach files one by one, not a folder");
    }
    if meta.len() > MAX_FILE_BYTES {
        bail!(
            "cannot attach {shown}: it is {} and the limit is {}; give its path in the post instead",
            human_size(meta.len() as i64),
            human_size(MAX_FILE_BYTES as i64)
        );
    }
    let name = clean_name(path);
    let bytes = std::fs::read(&real).with_context(|| format!("cannot attach {shown}"))?;
    from_bytes(&name, bytes).with_context(|| format!("cannot attach {shown}"))
}

/// Validates an attachment from in-memory bytes using the same type, size, and magic-byte rules as `load`.
pub fn from_bytes(raw_name: &str, bytes: Vec<u8>) -> Result<Attachment> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        bail!(
            "it is {} and the limit is {}; give its path in the post instead",
            human_size(bytes.len() as i64),
            human_size(MAX_FILE_BYTES as i64)
        );
    }
    let name = clean_name(Path::new(raw_name));
    if name.is_empty() {
        bail!("missing file name");
    }
    let Some(mime) = allowed_type(&name) else {
        bail!("{ALLOWED}; save the useful part as a .md file, or take a picture of it");
    };
    if !matches_type(&bytes, mime) {
        bail!("its content is not what its name says; {ALLOWED}");
    }
    let lines = (mime == MARKDOWN).then(|| String::from_utf8_lossy(&bytes).lines().count() as i64);
    Ok(Attachment { name, mime, lines, bytes })
}

fn clean_name(path: &Path) -> String {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    name.chars().map(|c| if c.is_control() || c == '/' || c == '\\' { '_' } else { c }).collect()
}

/// The type of a file by its extension, for the types a post may carry.
fn allowed_type(name: &str) -> Option<&'static str> {
    // SVG is left out on purpose: it is a picture that can carry scripts.
    match name.rsplit_once('.')?.1.to_lowercase().as_str() {
        "md" => Some(MARKDOWN),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "mp4" => Some("video/mp4"),
        _ => None,
    }
}

/// Whether the content is what the extension claims, so a renamed file is not let through.
fn matches_type(bytes: &[u8], mime: &str) -> bool {
    match mime {
        MARKDOWN => !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok(),
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        // ISO BMFF containers (MP4/M4V) place the `ftyp` box type at offset 4.
        "video/mp4" => bytes.get(4..8) == Some(b"ftyp"),
        _ => false,
    }
}

pub fn kind(mime: &str) -> &'static str {
    if mime.starts_with("video/") { "a video" } else { "a picture" }
}

pub fn human_size(bytes: i64) -> String {
    let b = bytes as f64;
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.0} KB", b / 1024.0),
        _ => format!("{:.1} MB", b / 1_048_576.0),
    }
}

/// The one line that stands for a file in a thread.
pub fn label(f: &FileRow) -> String {
    let mut out = format!("[file {}] {} · {}", f.id, f.name, human_size(f.size));
    if let Some(lines) = f.lines {
        out.push_str(&format!(" · {lines} line{}", if lines == 1 { "" } else { "s" }));
    }
    if f.gone {
        out.push_str(" · no longer kept");
    }
    out
}

/// `400-450`, `400-` or `400`, counted from 1.
pub fn parse_range(raw: &str) -> Result<Peek> {
    let number = |s: &str| {
        s.trim().parse::<usize>().ok().filter(|n| *n > 0)
            .with_context(|| format!("--lines takes a range such as 400-450, not {raw}"))
    };
    match raw.split_once('-') {
        Some((from, "")) => Ok(Peek::Lines(number(from)?, None)),
        Some((from, to)) => Ok(Peek::Lines(number(from)?, Some(number(to)?))),
        None => {
            let line = number(raw)?;
            Ok(Peek::Lines(line, Some(line)))
        }
    }
}

/// Part of a text file with line numbers, never more than the caps above.
pub fn peek(text: &str, want: &Peek) -> String {
    let total = text.lines().count();
    let numbered = text.lines().enumerate().map(|(i, l)| (i + 1, l));
    let (picked, matched): (Vec<(usize, &str)>, usize) = match want {
        Peek::Head => (numbered.take(DEFAULT_PEEK_LINES).collect(), 0),
        Peek::Lines(from, to) => {
            let to = to.unwrap_or(usize::MAX);
            // One past the cap, so the loop below can tell that there was more.
            (numbered.filter(|(n, _)| n >= from && *n <= to).take(MAX_PEEK_LINES + 1).collect(), 0)
        }
        Peek::Tail(n) => (numbered.skip(total.saturating_sub((*n).min(MAX_PEEK_LINES))).collect(), 0),
        Peek::Grep(needle) => {
            let needle = needle.to_lowercase();
            let hits: Vec<_> = numbered.filter(|(_, l)| l.to_lowercase().contains(&needle)).collect();
            let count = hits.len();
            (hits, count)
        }
    };
    let mut out = String::new();
    let mut last = 0;
    let mut stopped_at = None;
    for (shown, (n, line)) in picked.iter().enumerate() {
        if shown == MAX_PEEK_LINES || out.len() > MAX_PEEK_CHARS {
            stopped_at = Some((*n, shown));
            break;
        }
        let mut short: String =
            line.chars().filter(|c| !c.is_control() || *c == '\t').take(MAX_LINE_CHARS).collect();
        let rest = line.chars().count().saturating_sub(MAX_LINE_CHARS);
        if rest > 0 {
            short.push_str(&format!(" ... (+{rest} characters)"));
        }
        out.push_str(&format!("{n:>6}  {short}\n"));
        last = *n;
    }
    match (want, stopped_at) {
        (Peek::Grep(_), Some((_, shown))) => {
            out.push_str(&format!("({matched} lines match; showing the first {shown})\n"));
        }
        (Peek::Grep(_), None) => {
            let noun = if matched == 1 { "line matches" } else { "lines match" };
            out.push_str(&format!("({matched} {noun})\n"));
        }
        (_, Some((next, _))) => {
            out.push_str(&format!("(stopped there to keep this short; continue with --lines {next}-)\n"));
        }
        (_, None) if last == 0 => out.push_str(&format!("(nothing there; the file has {total} lines)\n")),
        (Peek::Head, None) if last < total => {
            out.push_str(&format!("({} more lines; --lines {}-, --tail N or --grep \"text\")\n", total - last, last + 1));
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peek_shows_the_part_asked_for_and_never_floods() {
        let text: String = (1..=1000).map(|n| format!("row {n}\n")).collect();
        let head = peek(&text, &Peek::Head);
        assert!(head.contains("    20  row 20\n") && !head.contains("row 21"));
        assert!(head.contains("980 more lines"));
        let some = peek(&text, &parse_range("400-402").unwrap());
        assert_eq!(some, "   400  row 400\n   401  row 401\n   402  row 402\n");
        assert_eq!(peek(&text, &Peek::Tail(1)), "  1000  row 1000\n");
        assert!(peek(&text, &Peek::Grep("ROW 77".into())).ends_with("(11 lines match)\n"));

        let all = peek(&text, &parse_range("1-").unwrap());
        assert!(all.ends_with("continue with --lines 201-)\n"));
        assert_eq!(all.lines().count(), MAX_PEEK_LINES + 1);
        let wide = "x".repeat(2_000_000);
        assert!(peek(&wide, &Peek::Head).len() < 600);
        let many_wide = format!("{}\n", "y".repeat(5000)).repeat(500);
        assert!(peek(&many_wide, &parse_range("1-").unwrap()).len() < MAX_PEEK_CHARS + 1000);
        assert!(parse_range("0-3").is_err() && parse_range("abc").is_err());
    }

    #[test]
    fn only_markdown_and_real_pictures_are_allowed() {
        for name in [".env", "id_rsa", "page.html", "logo.svg", "data.csv", "run.log", "md", "a.md.exe"] {
            assert!(allowed_type(name).is_none(), "{name}");
        }
        assert_eq!(allowed_type("Proposal.MD"), Some(MARKDOWN));
        assert_eq!(allowed_type("shot.JPG"), Some("image/jpeg"));
        assert_eq!(allowed_type("clip.MP4"), Some("video/mp4"));
        assert!(matches_type(b"# plan\n", MARKDOWN) && !matches_type(b"\x89PNG\0", MARKDOWN));
        assert!(matches_type(b"\x89PNG\r\n\x1a\n...", "image/png"));
        assert!(matches_type(b"\x00\x00\x00\x18ftypmp42", "video/mp4"));
        assert!(!matches_type(b"not a video", "video/mp4"));
        assert!(!matches_type(b"API_KEY=1", "image/png") && !matches_type(b"RIFF", "image/webp"));
    }
}
