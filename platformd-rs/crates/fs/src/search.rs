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

/// Server-side cap on contextBefore/contextAfter — context multiplies
/// response size per match, so it stays a peek, not a page (readLines
/// is the paging read).
pub const SEARCH_CONTEXT_MAX: usize = 20;

/// Per-line clip for match text — a minified bundle's 100k-char "line"
/// must not blow up the response.
const SEARCH_LINE_CLIP: usize = 500;

/// glob() ceilings, same shape as search's.
pub const GLOB_DEFAULT_MAX: usize = 1000;
pub const GLOB_MAX_MAX: usize = 10_000;

/// Bound on how many paths a glob walk will collect before sorting —
/// a memory backstop, not a result ceiling.
const GLOB_COLLECT_CAP: usize = 100_000;

#[derive(Default)]
pub struct SearchSpec {
    pub pattern: String,
    /// Optional gitignore-style file filter ("*.rs" matches at any
    /// depth); empty = no filter.
    pub glob: String,
    pub max_results: usize,
    pub case_insensitive: bool,
    /// Treat `pattern` as a literal string, not a regex.
    pub fixed_string: bool,
    /// Context lines around each match (rg -B / -A). 0 = none.
    pub context_before: usize,
    pub context_after: usize,
    /// Walk everything: ignore files off, hidden entries in (`.git`
    /// itself always pruned). False = the standard filtered walk.
    pub include_ignored: bool,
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
    /// Context lines preceding/following the match (context_before /
    /// context_after in the spec), clipped like `text`.
    pub before: Vec<String>,
    pub after: Vec<String>,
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
    /// Context lines, as SearchMatch's.
    pub before: Vec<String>,
    pub after: Vec<String>,
}

/// One collected match plus its context — the shape both searches map
/// into their result types.
struct Collected {
    line: u64,
    byte_offset: u64,
    text: String,
    before: Vec<String>,
    after: Vec<String>,
}

/// Sink collecting matches with optional before/after context —
/// shared by the tree search and the spool search so every match
/// carries the byte offset a ranged reader can seek to. Lossy decode:
/// matching is on bytes, so a stray invalid sequence mangles the
/// display text without hiding the match.
///
/// Context is per-match — structured results have no merged blocks —
/// so nearby matches each carry their own copy and a line can sit in
/// one match's `after` and the next's `before` (or be a match itself
/// and still appear as a neighbor's context). The searcher only
/// delivers lines within context range of some match, so line numbers
/// guard contiguity: a gap between two match blocks clears the rolling
/// window instead of bridging it.
struct Collect {
    cap: usize,
    before_ctx: usize,
    after_ctx: usize,
    out: Vec<Collected>,
    /// Rolling window of the last `before_ctx` + 1 delivered lines
    /// (the current line rides along; see `feed`).
    recent: std::collections::VecDeque<(u64, String)>,
    /// Matches still owed after-lines: (index into out, match line).
    open: Vec<(usize, u64)>,
    /// A match beyond `cap` existed — the caller's truncated flag.
    overflowed: bool,
}

impl Collect {
    fn new(cap: usize, before_ctx: usize, after_ctx: usize) -> Self {
        Self {
            cap,
            before_ctx,
            after_ctx,
            out: Vec::new(),
            recent: std::collections::VecDeque::new(),
            open: Vec::new(),
            overflowed: false,
        }
    }

    /// Feed one delivered line (match or context) through the context
    /// machinery: complete open matches' `after` lists, then remember
    /// it for later matches' `before` lists.
    fn feed(&mut self, line: u64, text: &str) {
        let (out, after_ctx) = (&mut self.out, self.after_ctx as u64);
        self.open.retain(|&(idx, at)| {
            if line > at && line <= at + after_ctx {
                out[idx].after.push(text.to_string());
            }
            line < at + after_ctx
        });
        if self.before_ctx > 0 {
            if self.recent.back().is_some_and(|&(l, _)| l + 1 != line) {
                self.recent.clear();
            }
            // Cap at before_ctx + 1: the window holds the current line
            // too, and a match wants before_ctx lines besides itself.
            self.recent.push_back((line, text.to_string()));
            while self.recent.len() > self.before_ctx + 1 {
                self.recent.pop_front();
            }
        }
    }

    /// Scanning is finished once the cap has overflowed AND no open
    /// match is owed after-lines (stopping at the cap alone would rob
    /// the last kept matches of their trailing context).
    fn done(&self) -> bool {
        self.overflowed && self.open.is_empty()
    }
}

impl grep_searcher::Sink for Collect {
    type Error = std::io::Error;

    fn matched(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        mat: &grep_searcher::SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        let line = mat.line_number().unwrap_or(0);
        let text = clip_line(&String::from_utf8_lossy(mat.bytes()));
        self.feed(line, &text);
        if self.out.len() < self.cap {
            // `recent` already holds this line — earlier lines only.
            let before = self
                .recent
                .iter()
                .filter(|&&(l, _)| l < line)
                .map(|(_, t)| t.clone())
                .collect();
            self.out.push(Collected {
                line,
                byte_offset: mat.absolute_byte_offset(),
                text,
                before,
                after: Vec::new(),
            });
            if self.after_ctx > 0 {
                self.open.push((self.out.len() - 1, line));
            }
        } else {
            self.overflowed = true;
        }
        Ok(!self.done())
    }

    fn context(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        ctx: &grep_searcher::SinkContext<'_>,
    ) -> Result<bool, Self::Error> {
        if let Some(line) = ctx.line_number() {
            self.feed(line, &clip_line(&String::from_utf8_lossy(ctx.bytes())));
        }
        Ok(!self.done())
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
        .before_context(spec.context_before)
        .after_context(spec.context_after)
        .build();

    // Collect one past the cap so `truncated` reports a real overflow,
    // not a walk that happened to end exactly at the ceiling.
    let cap = spec.max_results + 1;
    let mut matches: Vec<SearchMatch> = Vec::new();
    let mut truncated = false;
    for entry in build_walk(root, &spec.glob, spec.include_ignored)? {
        // Unreadable entries (races, permissions) are skipped, as rg does.
        let Ok(entry) = entry else { continue };
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy().into_owned();
        // A fresh sink per file: context never leaks across files.
        let mut sink =
            Collect::new(cap - matches.len(), spec.context_before, spec.context_after);
        let _ = searcher.search_path(&matcher, path, &mut sink);
        truncated |= sink.overflowed;
        for c in sink.out {
            matches.push(SearchMatch {
                path: rel.clone(),
                line: c.line,
                byte_offset: c.byte_offset,
                text: c.text,
                before: c.before,
                after: c.after,
            });
        }
        if matches.len() >= cap {
            break;
        }
    }
    let truncated = truncated || matches.len() >= cap;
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
        .before_context(spec.context_before)
        .after_context(spec.context_after)
        .build();
    let cap = spec.max_results + 1;
    let mut sink = Collect::new(cap, spec.context_before, spec.context_after);
    let f = std::fs::File::open(path).map_err(|e| format!("open spool: {e}"))?;
    searcher
        .search_reader(&matcher, f.take(len), &mut sink)
        .map_err(|e| format!("search spool: {e}"))?;
    let truncated = sink.overflowed || sink.out.len() >= cap;
    let mut matches: Vec<OutputMatch> = sink
        .out
        .into_iter()
        .map(|c| OutputMatch {
            line: c.line,
            byte_offset: c.byte_offset,
            text: c.text,
            before: c.before,
            after: c.after,
        })
        .collect();
    matches.truncate(spec.max_results);
    Ok((matches, truncated))
}

/// List files under `root` matching a gitignore-style glob, sorted,
/// capped at `max`. Returns (paths, truncated). `include_ignored`
/// widens the walk as build_walk documents.
pub fn run_glob(
    root: &Path,
    pattern: &str,
    max: usize,
    include_ignored: bool,
) -> Result<(Vec<String>, bool), String> {
    let mut paths: Vec<String> = Vec::new();
    let mut overflowed = false;
    for entry in build_walk(root, pattern, include_ignored)? {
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

/// A walk of `root`, optionally narrowed by a gitignore-style glob
/// override (ripgrep's `-g`): "*.rs" matches at any depth, "src/**" a
/// subtree. By default the standard filters apply — hidden entries
/// skipped, .gitignore/.ignore honored. `include_ignored` turns all of
/// that off (rg's `-uu`): ignored trees (target/, node_modules/) and
/// hidden entries (.github, dotfiles) walk too. `.git` itself is
/// pruned either way — object-store internals aren't workspace
/// content, and the default walk's hidden filter never reached it, so
/// the flag shouldn't surface it as a side effect.
fn build_walk(root: &Path, glob: &str, include_ignored: bool) -> Result<ignore::Walk, String> {
    let mut b = ignore::WalkBuilder::new(root);
    if include_ignored {
        b.hidden(false)
            .ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .parents(false)
            .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git");
    }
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
        let (paths, truncated) = run_glob(&root, "**/*.rs", GLOB_DEFAULT_MAX, false).unwrap();
        assert!(!truncated);
        // Sorted, relative, gitignored target/ absent.
        assert_eq!(paths, vec!["src/lib.rs".to_string(), "src/main.rs".to_string()]);

        let (paths, truncated) = run_glob(&root, "**/*.rs", 1, false).unwrap();
        assert_eq!(paths, vec!["src/lib.rs".to_string()], "cap keeps the sorted head");
        assert!(truncated);

        assert!(run_glob(&root, "src/{", 10, false).is_err(), "bad glob errors in-band");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn include_ignored_widens_to_hidden_and_ignored_but_not_git() {
        let root = fixture("unfiltered");
        // A hidden tree (.github-style) and a file inside .git: the
        // flag must surface the former and keep pruning the latter.
        fs::create_dir_all(root.join(".ci")).unwrap();
        fs::write(root.join(".ci/lint.rs"), "fn needle() {}\n").unwrap();
        fs::write(root.join(".git/config.rs"), "fn needle() {}\n").unwrap();

        // Default walk: neither ignored target/ nor hidden .ci/.
        let (paths, _) = run_glob(&root, "**/*.rs", GLOB_DEFAULT_MAX, false).unwrap();
        assert_eq!(paths, vec!["src/lib.rs".to_string(), "src/main.rs".to_string()]);

        // Widened: both appear; .git stays pruned.
        let (paths, _) = run_glob(&root, "**/*.rs", GLOB_DEFAULT_MAX, true).unwrap();
        assert_eq!(
            paths,
            vec![
                ".ci/lint.rs".to_string(),
                "src/lib.rs".to_string(),
                "src/main.rs".to_string(),
                "target/gen.rs".to_string(),
            ]
        );

        // Search widens identically (the walk is shared).
        let spec = SearchSpec {
            pattern: "needle".into(),
            max_results: SEARCH_DEFAULT_MAX,
            include_ignored: true,
            ..Default::default()
        };
        let (matches, _) = run_search(&root, &spec).unwrap();
        let paths: Vec<&str> = matches.iter().map(|m| m.path.as_str()).collect();
        assert!(paths.contains(&"target/gen.rs"), "{paths:?}");
        assert!(paths.contains(&".ci/lint.rs"), "{paths:?}");
        assert!(!paths.iter().any(|p| p.starts_with(".git/")), "{paths:?}");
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
            ..Default::default()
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

    // contextBefore/After surround each match, with real file edges
    // and per-match copies for clustered matches.
    #[test]
    fn search_context_surrounds_matches_per_match() {
        let root = fixture("ctx");
        fs::write(root.join("src/lib.rs"), "a\nb\nneedle\nc\nd\n").unwrap();
        let spec = SearchSpec {
            pattern: "needle".into(),
            glob: "src/lib.rs".into(),
            max_results: SEARCH_DEFAULT_MAX,
            context_before: 2,
            context_after: 1,
            ..Default::default()
        };
        let (matches, _) = run_search(&root, &spec).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].before, vec!["a", "b"]);
        assert_eq!(matches[0].after, vec!["c"]);

        // Top-of-file edge: fewer before lines, not padding.
        fs::write(root.join("src/lib.rs"), "needle\nc\n").unwrap();
        let (matches, _) = run_search(&root, &spec).unwrap();
        assert!(matches[0].before.is_empty());
        assert_eq!(matches[0].after, vec!["c"]);

        // Clustered matches: each carries its own context, and a match
        // line appears in its neighbor's context.
        fs::write(root.join("src/lib.rs"), "x\nneedle one\nneedle two\ny\n").unwrap();
        let spec = SearchSpec { context_before: 1, ..spec };
        let (matches, _) = run_search(&root, &spec).unwrap();
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].before, vec!["x"]);
        assert_eq!(matches[0].after, vec!["needle two"]);
        assert_eq!(matches[1].before, vec!["needle one"]);
        assert_eq!(matches[1].after, vec!["y"]);

        // Distant match blocks don't bridge: the second match's before
        // is its own neighbor, not the tail of the first block.
        let far = format!("needle\n{}needle\nz\n", "pad\n".repeat(50));
        fs::write(root.join("src/lib.rs"), far).unwrap();
        let (matches, _) = run_search(&root, &spec).unwrap();
        assert_eq!(matches.len(), 2);
        assert!(matches[0].before.is_empty());
        assert_eq!(matches[0].after, vec!["pad"]);
        assert_eq!(matches[1].before, vec!["pad"]);
        assert_eq!(matches[1].after, vec!["z"]);

        // No context requested (the default) stays empty.
        let plain = SearchSpec {
            pattern: "needle".into(),
            glob: "src/lib.rs".into(),
            max_results: SEARCH_DEFAULT_MAX,
            ..Default::default()
        };
        let (matches, _) = run_search(&root, &plain).unwrap();
        assert!(matches.iter().all(|m| m.before.is_empty() && m.after.is_empty()));
        let _ = fs::remove_dir_all(&root);
    }

    // The result cap must not rob kept matches of trailing context:
    // the scan runs on past the cap until owed after-lines arrive.
    #[test]
    fn search_context_survives_result_cap() {
        let root = fixture("ctx-cap");
        fs::write(root.join("src/lib.rs"), "needle one\nneedle two\ntail\n").unwrap();
        let spec = SearchSpec {
            pattern: "needle".into(),
            glob: "src/lib.rs".into(),
            max_results: 1,
            context_after: 2,
            ..Default::default()
        };
        let (matches, truncated) = run_search(&root, &spec).unwrap();
        assert!(truncated);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].after, vec!["needle two", "tail"]);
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
            ..Default::default()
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

        // Context works over the spool too — including a lossy-decoded
        // binary neighbor line.
        let ctx = SearchSpec { context_before: 1, context_after: 1, ..spec };
        let (matches, _) = run_search_output(&spool, len, &ctx).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].before.len(), 1);
        assert!(matches[0].before[0].contains("boot noise"), "lossy NUL line: {:?}", matches[0].before);
        assert!(matches[0].after.is_empty(), "len bound also bounds context");

        // The result cap reports overflow the same way the tree search
        // does.
        let capped = SearchSpec { pattern: "boot|error".into(), max_results: 1, ..ctx };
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
