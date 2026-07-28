// search — the blocking engine behind workspace.v1's search()/glob():
// ripgrep's own crates (`ignore` for the gitignore-respecting walk and
// glob overrides, `grep-searcher`/`grep-regex` for line matching), so
// results carry exactly `rg` semantics — hidden files and .git skipped,
// .gitignore honored, binary files quit on first NUL. Pure functions
// over a root directory; the capnp marshaling lives in workspace.rs,
// which calls these on spawn_blocking so a big tree never stalls the
// grain's single-threaded executor.

use std::path::Path;

/// search() result ceiling when the caller passes maxResults = 0, and
/// the server-side cap (one response lands in a caller's context).
pub const SEARCH_DEFAULT_MAX: usize = 200;
pub const SEARCH_MAX_MAX: usize = 1000;

/// Per-line clip for match text — a minified bundle's 100k-char "line"
/// must not blow up the response.
const SEARCH_LINE_CLIP: usize = 500;

/// glob() ceilings, same shape as search's.
pub const GLOB_DEFAULT_MAX: usize = 1000;
pub const GLOB_MAX_MAX: usize = 10_000;

/// Bound on how many paths a glob walk will collect before sorting —
/// a memory backstop, not a result ceiling.
const GLOB_COLLECT_CAP: usize = 100_000;

pub struct SearchSpec {
    pub pattern: String,
    /// Optional gitignore-style file filter ("*.rs" matches at any
    /// depth); empty = no filter.
    pub glob: String,
    pub max_results: usize,
    pub case_insensitive: bool,
    /// Treat `pattern` as a literal string, not a regex.
    pub fixed_string: bool,
}

pub struct SearchMatch {
    /// Path relative to the searched root.
    pub path: String,
    /// 1-based line number.
    pub line: u64,
    /// Byte offset of the matching line's first byte in the file —
    /// what readFile(offset)/output(offset) seek to.
    pub byte_offset: u64,
    /// The matching line, trailing whitespace stripped, clipped.
    pub text: String,
}

/// A match in a process's output spool (no path — the spool is one
/// file; the byte offset addresses Process.output the way
/// SearchMatch.byte_offset addresses readFile).
pub struct OutputMatch {
    /// 1-based line number within the spool.
    pub line: u64,
    /// Byte offset of the matching line's first byte in the spool.
    pub byte_offset: u64,
    /// The matching line, lossy-UTF-8, trailing whitespace stripped, clipped.
    pub text: String,
}

/// Sink collecting (line, byteOffset, text) triples — shared by the
/// tree search and the spool search so every match carries the byte
/// offset a ranged reader can seek to. Lossy decode: matching is on
/// bytes, so a stray invalid sequence mangles the display text without
/// hiding the match.
struct Collect<'a> {
    out: &'a mut Vec<(u64, u64, String)>,
    cap: usize,
}

impl grep_searcher::Sink for Collect<'_> {
    type Error = std::io::Error;
    fn matched(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        mat: &grep_searcher::SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        let text = String::from_utf8_lossy(mat.bytes());
        self.out.push((
            mat.line_number().unwrap_or(0),
            mat.absolute_byte_offset(),
            clip_line(&text),
        ));
        Ok(self.out.len() < self.cap)
    }
}

fn build_matcher(spec: &SearchSpec) -> Result<grep_regex::RegexMatcher, String> {
    use grep_regex::RegexMatcherBuilder;
    let pattern = if spec.fixed_string {
        escape_literal(&spec.pattern)
    } else {
        spec.pattern.clone()
    };
    RegexMatcherBuilder::new()
        .case_insensitive(spec.case_insensitive)
        .build(&pattern)
        .map_err(|e| format!("bad pattern `{}`: {e}", spec.pattern))
}

/// Search `root`, returning (matches, truncated). `truncated` is exact:
/// it flips only when a match beyond `max_results` actually existed.
pub fn run_search(root: &Path, spec: &SearchSpec) -> Result<(Vec<SearchMatch>, bool), String> {
    use grep_searcher::{BinaryDetection, SearcherBuilder};

    let matcher = build_matcher(spec)?;
    let mut searcher = SearcherBuilder::new()
        .line_number(true)
        .binary_detection(BinaryDetection::quit(0))
        .build();

    // Collect one past the cap so `truncated` reports a real overflow,
    // not a walk that happened to end exactly at the ceiling.
    let cap = spec.max_results + 1;
    let mut matches: Vec<SearchMatch> = Vec::new();
    for entry in build_walk(root, &spec.glob)? {
        // Unreadable entries (races, permissions) are skipped, as rg does.
        let Ok(entry) = entry else { continue };
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy().into_owned();
        let mut trips = Vec::new();
        let _ = searcher.search_path(
            &matcher,
            path,
            Collect { out: &mut trips, cap: cap - matches.len() },
        );
        for (line, byte_offset, text) in trips {
            matches.push(SearchMatch { path: rel.clone(), line, byte_offset, text });
        }
        if matches.len() >= cap {
            break;
        }
    }
    let truncated = matches.len() >= cap;
    matches.truncate(spec.max_results);
    Ok((matches, truncated))
}

/// Search the first `len` bytes of a process's output spool file —
/// the engine behind Process.searchOutput. Two deliberate differences
/// from the tree walk: NO binary bail-out (output legitimately
/// carries NULs and terminal escapes, and a log must stay searchable
/// past them), and the scan is bounded at `len` — the manager's
/// acknowledged byte count — so a concurrent append can't surface a
/// half-written last line. `spec.glob` is unused (one file, no walk).
pub fn run_search_output(
    path: &Path,
    len: u64,
    spec: &SearchSpec,
) -> Result<(Vec<OutputMatch>, bool), String> {
    use grep_searcher::{BinaryDetection, SearcherBuilder};
    use std::io::Read;

    // Nothing spooled (including "spool file never got created"):
    // nothing to search, not an error.
    if len == 0 {
        return Ok((Vec::new(), false));
    }
    let matcher = build_matcher(spec)?;
    let mut searcher = SearcherBuilder::new()
        .line_number(true)
        .binary_detection(BinaryDetection::none())
        .build();
    let cap = spec.max_results + 1;
    let mut trips = Vec::new();
    let f = std::fs::File::open(path).map_err(|e| format!("open spool: {e}"))?;
    searcher
        .search_reader(&matcher, f.take(len), Collect { out: &mut trips, cap })
        .map_err(|e| format!("search spool: {e}"))?;
    let truncated = trips.len() >= cap;
    trips.truncate(spec.max_results);
    let matches = trips
        .into_iter()
        .map(|(line, byte_offset, text)| OutputMatch { line, byte_offset, text })
        .collect();
    Ok((matches, truncated))
}

/// List files under `root` matching a gitignore-style glob, sorted,
/// capped at `max`. Returns (paths, truncated).
pub fn run_glob(root: &Path, pattern: &str, max: usize) -> Result<(Vec<String>, bool), String> {
    let mut paths: Vec<String> = Vec::new();
    let mut overflowed = false;
    for entry in build_walk(root, pattern)? {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let p = entry.path();
        paths.push(p.strip_prefix(root).unwrap_or(p).to_string_lossy().into_owned());
        if paths.len() >= GLOB_COLLECT_CAP {
            overflowed = true;
            break;
        }
    }
    paths.sort();
    let truncated = overflowed || paths.len() > max;
    paths.truncate(max);
    Ok((paths, truncated))
}

/// A gitignore-respecting walk of `root`, optionally narrowed by a
/// gitignore-style glob override (ripgrep's `-g`): "*.rs" matches at
/// any depth, "src/**" a subtree. Standard filters apply — hidden
/// entries (including .git) skipped, .gitignore/.ignore honored.
fn build_walk(root: &Path, glob: &str) -> Result<ignore::Walk, String> {
    let mut b = ignore::WalkBuilder::new(root);
    if !glob.is_empty() {
        let mut ov = ignore::overrides::OverrideBuilder::new(root);
        ov.add(glob).map_err(|e| format!("bad glob `{glob}`: {e}"))?;
        b.overrides(ov.build().map_err(|e| format!("bad glob `{glob}`: {e}"))?);
    }
    Ok(b.build())
}

/// Escape a literal for the regex engine (the fixedString flag).
/// `\<punct>` is identity for every ASCII punctuation char in the
/// regex syntax grep-regex uses, and metacharacters are all ASCII
/// punctuation — so escaping exactly that set is both safe and enough.
fn escape_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if c.is_ascii_punctuation() {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Trailing-whitespace-strip + char-boundary clip for a match line.
fn clip_line(line: &str) -> String {
    let line = line.trim_end();
    if line.len() <= SEARCH_LINE_CLIP {
        return line.to_string();
    }
    let mut end = SEARCH_LINE_CLIP;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &line[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    /// A throwaway tree with a .git marker (so .gitignore is honored),
    /// a .gitignore, matching + ignored + binary + filtered files.
    fn fixture(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ws-search-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        fs::create_dir_all(dir.join("target")).unwrap();
        fs::write(dir.join("target/gen.rs"), "fn needle() {}\n").unwrap();
        fs::write(dir.join("src/lib.rs"), "fn needle() {}\nfn other() {}\n").unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() { needle(); }\n").unwrap();
        fs::write(dir.join("notes.md"), "the Needle word\n").unwrap();
        fs::write(dir.join("blob.bin"), [0u8, 159, 146, 150, b'n', b'e', b'e', b'd', b'l', b'e'])
            .unwrap();
        dir
    }

    #[test]
    fn search_matches_with_lines_skips_ignored_and_binary() {
        let root = fixture("basic");
        let spec = SearchSpec {
            pattern: "needle".into(),
            glob: String::new(),
            max_results: SEARCH_DEFAULT_MAX,
            case_insensitive: false,
            fixed_string: false,
        };
        let (matches, truncated) = run_search(&root, &spec).unwrap();
        assert!(!truncated);
        let mut hits: Vec<(String, u64)> =
            matches.iter().map(|m| (m.path.clone(), m.line)).collect();
        hits.sort();
        // gitignored target/gen.rs and the NUL-carrying blob.bin are
        // absent; notes.md's "Needle" misses the case-sensitive pattern.
        assert_eq!(hits, vec![("src/lib.rs".into(), 1), ("src/main.rs".into(), 1)]);
        assert!(matches.iter().all(|m| m.text.contains("needle")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn search_glob_filter_case_fold_and_truncation() {
        let root = fixture("opts");
        // Case-insensitive with no glob picks up notes.md's "Needle".
        let ci = SearchSpec {
            pattern: "needle".into(),
            glob: String::new(),
            max_results: SEARCH_DEFAULT_MAX,
            case_insensitive: true,
            fixed_string: false,
        };
        let (matches, _) = run_search(&root, &ci).unwrap();
        assert!(matches.iter().any(|m| m.path == "notes.md"));

        // "*.rs" narrows to the two source files (any-depth semantics).
        let rs = SearchSpec { glob: "*.rs".into(), case_insensitive: false, ..ci };
        let (matches, _) = run_search(&root, &rs).unwrap();
        assert_eq!(matches.len(), 2);
        assert!(matches.iter().all(|m| m.path.ends_with(".rs")));

        // A cap below the match count reports truncated — and exactly
        // at the count does not.
        let capped = SearchSpec {
            pattern: "needle".into(),
            glob: "*.rs".into(),
            max_results: 1,
            case_insensitive: false,
            fixed_string: false,
        };
        let (matches, truncated) = run_search(&root, &capped).unwrap();
        assert_eq!(matches.len(), 1);
        assert!(truncated);
        let exact = SearchSpec { max_results: 2, glob: "*.rs".into(), ..capped };
        let (matches, truncated) = run_search(&root, &exact).unwrap();
        assert_eq!(matches.len(), 2);
        assert!(!truncated, "a walk ending exactly at the cap is not truncated");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn search_fixed_string_treats_metachars_verbatim() {
        let root = fixture("fixed");
        fs::write(root.join("src/re.rs"), "let re = \"a.b(c)*\";\n").unwrap();
        let spec = SearchSpec {
            pattern: "a.b(c)*".into(),
            glob: String::new(),
            max_results: SEARCH_DEFAULT_MAX,
            case_insensitive: false,
            fixed_string: true,
        };
        let (matches, _) = run_search(&root, &spec).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].path, "src/re.rs");
        // Without the flag the same string must parse as a regex — so a
        // malformed one errors in-band instead of matching nothing.
        let bad = SearchSpec { pattern: "a(b".into(), fixed_string: false, ..spec };
        assert!(run_search(&root, &bad).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn glob_lists_sorted_capped_and_ignores() {
        let root = fixture("glob");
        let (paths, truncated) = run_glob(&root, "**/*.rs", GLOB_DEFAULT_MAX).unwrap();
        assert!(!truncated);
        // Sorted, relative, gitignored target/ absent.
        assert_eq!(paths, vec!["src/lib.rs".to_string(), "src/main.rs".to_string()]);

        let (paths, truncated) = run_glob(&root, "**/*.rs", 1).unwrap();
        assert_eq!(paths, vec!["src/lib.rs".to_string()], "cap keeps the sorted head");
        assert!(truncated);

        assert!(run_glob(&root, "src/{", 10).is_err(), "bad glob errors in-band");
        let _ = fs::remove_dir_all(&root);
    }

    // Every match's byte_offset addresses the matching line's first
    // byte — seekable directly by readFile(offset)/output(offset).
    #[test]
    fn search_matches_carry_line_start_byte_offsets() {
        let root = fixture("offsets");
        let body = "fn needle() {}\nfn other() {}\nlet x = needle;\n";
        fs::write(root.join("src/lib.rs"), body).unwrap();
        let spec = SearchSpec {
            pattern: "needle".into(),
            glob: "src/lib.rs".into(),
            max_results: SEARCH_DEFAULT_MAX,
            case_insensitive: false,
            fixed_string: false,
        };
        let (matches, _) = run_search(&root, &spec).unwrap();
        let hits: Vec<(u64, u64)> = matches.iter().map(|m| (m.line, m.byte_offset)).collect();
        // Line 3 starts after "fn needle() {}\n" (15) + "fn other() {}\n" (14).
        assert_eq!(hits, vec![(1, 0), (3, 29)]);
        // The offset really addresses the line: slicing the file there
        // yields the match text.
        let m = &matches[1];
        assert!(body[m.byte_offset as usize..].starts_with(&m.text));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn output_search_matches_past_nuls_and_bounds_at_len() {
        let dir = std::env::temp_dir()
            .join(format!("ws-outsearch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let spool = dir.join("p1.out");
        // NUL-carrying "binary" chunk first — the tree search would quit
        // here; the spool search must keep going. Then an unacknowledged
        // tail past `len` that must stay invisible.
        let mut body = Vec::new();
        body.extend_from_slice(b"\x00\x01 boot noise\n");
        body.extend_from_slice(b"error: it broke\n");
        let len = body.len() as u64;
        body.extend_from_slice(b"error: not yet acknowledged\n");
        fs::write(&spool, &body).unwrap();

        let spec = SearchSpec {
            pattern: "error:".into(),
            glob: String::new(),
            max_results: SEARCH_DEFAULT_MAX,
            case_insensitive: false,
            fixed_string: false,
        };
        let (matches, truncated) = run_search_output(&spool, len, &spec).unwrap();
        assert!(!truncated);
        assert_eq!(matches.len(), 1, "the tail past len is invisible");
        assert_eq!(matches[0].line, 2);
        assert_eq!(matches[0].byte_offset, 14, "line 2 starts after the 14-byte NUL line");
        assert_eq!(matches[0].text, "error: it broke");

        // len = 0 (nothing spooled / spool never created) is empty, not
        // an error — even for a missing file.
        let (matches, truncated) =
            run_search_output(&dir.join("nope.out"), 0, &spec).unwrap();
        assert!(matches.is_empty() && !truncated);

        // The result cap reports overflow the same way the tree search
        // does.
        let capped = SearchSpec { pattern: "boot|error".into(), max_results: 1, ..spec };
        let (matches, truncated) = run_search_output(&spool, len, &capped).unwrap();
        assert_eq!(matches.len(), 1);
        assert!(truncated);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clip_line_respects_char_boundaries() {
        let long = "é".repeat(600);
        let clipped = clip_line(&long);
        assert!(clipped.ends_with('…'));
        assert!(clipped.len() <= SEARCH_LINE_CLIP + '…'.len_utf8());
        assert_eq!(clip_line("short  \n"), "short");
    }
}
