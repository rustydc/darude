// fileio — the ranged/line read primitives and mime guess behind
// workspace.v1 readFile/readLines and fs.v1's identical surface.
// Moved verbatim from workspace-init so the two stay one engine.

use std::path::Path;

/// readFile's whole-file ceiling: above this a caller must page with
/// offset/limit (one response lands in a caller's context).
pub const MAX_FILE_BLOB_BYTES: u64 = 16 * 1024 * 1024;

/// readLines page size when the caller passes maxLines = 0, and the
/// per-call ceiling.
pub const READ_LINES_DEFAULT_MAX: usize = 500;
pub const READ_LINES_MAX_MAX: usize = 10_000;

/// Byte bound on one readLines response: a run of enormous lines
/// returns fewer lines, not more bytes.
pub const READ_LINES_BYTE_CAP: usize = 1024 * 1024;

/// One readLines result: the lines' exact content (lossy-decoded), the
/// first returned line's byte offset, how many lines came back, and
/// whether the file continues past them.
pub struct LinesRead {
    pub text: String,
    pub byte_offset: u64,
    pub line_count: u32,
    pub more_lines: bool,
}

/// Sequentially scan `path` to `start_line` (1-based; 0 = 1) and
/// collect up to `max_lines` lines, bounded by `byte_cap` response
/// bytes. Line = through the next `\n` (terminators kept, so the text
/// is the exact file slice). If the very first line alone busts the
/// cap it is clipped (a mid-UTF-8 clip surfaces as a replacement char
/// in the lossy decode) so the call still makes progress; either way
/// `more_lines` reports content past what was returned. A start past
/// EOF returns empty with the offset at EOF.
pub fn read_lines_range(
    path: &Path,
    start_line: u64,
    max_lines: usize,
    byte_cap: usize,
) -> std::io::Result<LinesRead> {
    use std::io::{BufRead, BufReader};
    let mut r = BufReader::new(std::fs::File::open(path)?);
    let start = start_line.max(1);
    let mut byte_offset: u64 = 0;
    let mut buf = Vec::new();
    for _ in 1..start {
        buf.clear();
        let n = r.read_until(b'\n', &mut buf)?;
        if n == 0 {
            return Ok(LinesRead {
                text: String::new(),
                byte_offset,
                line_count: 0,
                more_lines: false,
            });
        }
        byte_offset += n as u64;
    }
    let mut out: Vec<u8> = Vec::new();
    let mut line_count: u32 = 0;
    let mut more_lines = false;
    while (line_count as usize) < max_lines {
        buf.clear();
        let n = r.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if out.len() + n > byte_cap {
            if out.is_empty() {
                out.extend_from_slice(&buf[..byte_cap]);
                line_count = 1;
            }
            more_lines = true;
            break;
        }
        out.extend_from_slice(&buf);
        line_count += 1;
    }
    if !more_lines {
        more_lines = !r.fill_buf()?.is_empty();
    }
    Ok(LinesRead {
        text: String::from_utf8_lossy(&out).into_owned(),
        byte_offset,
        line_count,
        more_lines,
    })
}

/// Byte-range read: up to `want` bytes from `offset` (fewer at EOF,
/// empty past it) — readFile's paging primitive.
pub fn read_range(path: &Path, offset: u64, want: usize) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::new();
    f.take(want as u64).read_to_end(&mut data)?;
    Ok(data)
}

/// Extension-keyed mime guess, with a UTF-8 sniff → text/plain fallback
/// so shell scripts, Makefiles and other extension-less text still read
/// as text; anything else is octet-stream.
pub fn guess_mime(file_name: &str, data: &[u8]) -> &'static str {
    let ext = file_name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "xml" => "application/xml",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "csv" => "text/csv",
        "md" => "text/markdown",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "application/javascript",
        "txt" | "rs" | "py" | "go" | "ts" | "tsx" | "jsx" | "c" | "h" | "cpp" | "hpp" | "java"
        | "rb" | "sh" | "sql" | "capnp" | "lock" | "cfg" | "ini" | "log" => "text/plain",
        _ if std::str::from_utf8(data).is_ok() => "text/plain",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guess_mime_by_extension_then_sniff() {
        assert_eq!(guess_mime("p.PNG", b"\x89bin"), "image/png");
        assert_eq!(guess_mime("r.pdf", b"%PDF"), "application/pdf");
        assert_eq!(guess_mime("d.csv", b"a,b"), "text/csv");
        assert_eq!(guess_mime("main.rs", b"fn main() {}"), "text/plain");
        // Extension-less UTF-8 sniffs as text; binary falls to octet-stream.
        assert_eq!(guess_mime("Makefile", b"all:\n\ttrue"), "text/plain");
        assert_eq!(guess_mime("blob.bin", &[0xff, 0xfe, 0x00]), "application/octet-stream");
    }

    // read_lines_range: the line-addressed scan behind readLines,
    // table-tested pure — paging, byte offsets, EOF, and the byte cap.
    #[test]
    fn read_lines_range_pages_by_line() {
        let dir = std::env::temp_dir().join(format!("fs-lines-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("log.txt");
        std::fs::write(&path, "l1\nl2\nl3\nl4\n").unwrap();

        // A middle page: exact content, offset of its first line, more.
        let r = read_lines_range(&path, 2, 2, READ_LINES_BYTE_CAP).unwrap();
        assert_eq!(r.text, "l2\nl3\n");
        assert_eq!(r.byte_offset, 3);
        assert_eq!(r.line_count, 2);
        assert!(r.more_lines);

        // The last page reports no more; startLine 0 reads from the top.
        let r = read_lines_range(&path, 4, 10, READ_LINES_BYTE_CAP).unwrap();
        assert_eq!((r.text.as_str(), r.more_lines), ("l4\n", false));
        let r = read_lines_range(&path, 0, 1, READ_LINES_BYTE_CAP).unwrap();
        assert_eq!((r.text.as_str(), r.byte_offset), ("l1\n", 0));
        assert!(r.more_lines);

        // Past EOF: empty, offset at EOF, not an error.
        let r = read_lines_range(&path, 9, 5, READ_LINES_BYTE_CAP).unwrap();
        assert_eq!(
            (r.text.as_str(), r.byte_offset, r.line_count, r.more_lines),
            ("", 12, 0, false)
        );

        // The byte cap bounds a page: 5 bytes fits l2\n but not l3\n.
        let r = read_lines_range(&path, 2, 10, 5).unwrap();
        assert_eq!((r.text.as_str(), r.line_count), ("l2\n", 1));
        assert!(r.more_lines);
        // A single line bigger than the cap comes back clipped, so the
        // call still makes progress.
        let r = read_lines_range(&path, 1, 10, 2).unwrap();
        assert_eq!((r.text.as_str(), r.line_count), ("l1", 1));
        assert!(r.more_lines);

        // A final line without a trailing newline still reads.
        std::fs::write(&path, "a\nb").unwrap();
        let r = read_lines_range(&path, 2, 10, READ_LINES_BYTE_CAP).unwrap();
        assert_eq!((r.text.as_str(), r.more_lines), ("b", false));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
