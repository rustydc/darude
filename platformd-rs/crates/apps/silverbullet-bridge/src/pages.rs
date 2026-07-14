// Page parsing for queryPages: YAML frontmatter + inline #tags,
// extracted bridge-side. SilverBullet's real object index lives in
// connected clients (server-side it needs the Chromium runtime API),
// so this is a deliberately smaller, dependency-light re-read of the
// same conventions: enough for "pages tagged X where attr = Y", not a
// reimplementation of Space Lua queries.

use std::collections::BTreeSet;

/// What queryPages extracts from one page's markdown source.
#[derive(Default, Debug)]
pub struct ParsedPage {
    /// Frontmatter `tags` + inline #tags, deduplicated, no leading '#'.
    pub tags: BTreeSet<String>,
    /// Frontmatter scalars, stringified. Nested maps flatten to dotted
    /// keys; a list contributes one entry per scalar element (same
    /// key), which gives AttrMatch contains-semantics on lists.
    pub attrs: Vec<(String, String)>,
}

pub fn parse_page(text: &str) -> ParsedPage {
    let mut page = ParsedPage::default();
    let body = match split_frontmatter(text) {
        Some((fm, body)) => {
            parse_frontmatter(fm, &mut page);
            body
        }
        None => text,
    };
    collect_inline_tags(body, &mut page.tags);
    page
}

/// Whether a parsed page satisfies a query: carries `tag` (empty = any)
/// and every `(key, value)` filter matches some attribute entry.
pub fn matches(page: &ParsedPage, tag: &str, wheres: &[(String, String)]) -> bool {
    if !tag.is_empty() && !page.tags.contains(tag) {
        return false;
    }
    wheres
        .iter()
        .all(|(k, v)| page.attrs.iter().any(|(ak, av)| ak == k && av == v))
}

/// Split a leading `---\n...\n---` frontmatter block from the body.
/// The opening fence must be line 1; the closing fence a line of its
/// own (`---` or `...`). No fence -> the whole text is body.
fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("---")?;
    let rest = rest.strip_prefix("\r\n").or_else(|| rest.strip_prefix('\n'))?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "---" || trimmed == "..." {
            return Some((&rest[..offset], &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

fn parse_frontmatter(fm: &str, page: &mut ParsedPage) {
    let Ok(value) = serde_yaml::from_str::<serde_yaml::Value>(fm) else {
        // Malformed frontmatter: treat as body-only rather than failing
        // the whole query — SilverBullet's editor is similarly lenient.
        return;
    };
    if let serde_yaml::Value::Mapping(map) = value {
        for (k, v) in &map {
            let Some(key) = k.as_str() else { continue };
            flatten_value(key, v, page);
        }
    }
}

/// Flatten one frontmatter value into attrs (dotted keys for nested
/// maps, one entry per list element). The `tags` top-level key also
/// feeds the tag set — both `tags: [a, b]` and `tags: a, b` forms.
fn flatten_value(key: &str, value: &serde_yaml::Value, page: &mut ParsedPage) {
    use serde_yaml::Value::*;
    match value {
        Null => page.attrs.push((key.to_string(), "null".into())),
        Bool(b) => page.attrs.push((key.to_string(), b.to_string())),
        Number(n) => page.attrs.push((key.to_string(), n.to_string())),
        String(s) => {
            if key == "tags" {
                for t in s.split([',', ' ']).filter(|t| !t.is_empty()) {
                    page.tags.insert(t.trim_start_matches('#').to_string());
                }
            }
            page.attrs.push((key.to_string(), s.clone()));
        }
        Sequence(seq) => {
            for item in seq {
                flatten_value(key, item, page);
            }
        }
        Mapping(map) => {
            for (k, v) in map {
                let Some(sub) = k.as_str() else { continue };
                flatten_value(&format!("{key}.{sub}"), v, page);
            }
        }
        Tagged(t) => flatten_value(key, &t.value, page),
    }
}

/// One content-regex hit for queryPages: 1-based line number + the
/// (possibly truncated) line text.
pub struct LineMatch {
    pub line: u32,
    pub text: String,
}

/// Cap on returned line text — a match inside a giant single-line page
/// must not balloon the capnp response.
const LINE_TEXT_CAP: usize = 500;

/// Grep the raw file text: lines matching `re`, 1-based, up to `max`
/// hits. A page returning exactly `max` may have more.
pub fn collect_line_matches(text: &str, re: &regex::Regex, max: usize) -> Vec<LineMatch> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if out.len() >= max {
            break;
        }
        if re.is_match(line) {
            out.push(LineMatch {
                line: (i + 1) as u32,
                text: truncate_chars(line, LINE_TEXT_CAP),
            });
        }
    }
    out
}

fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_string(),
    }
}

/// Collect inline #tags: a '#' at start-of-text or after whitespace/'(',
/// immediately followed by a tag character. Tag chars are SilverBullet's
/// [letters, digits, '/', '_', '-']. Headings ("# Title", "##…") don't
/// match (space / '#' follows the '#'); URL anchors don't match (the '#'
/// follows a path character). Approximation: tags inside code fences are
/// counted too — acceptable for query recall.
fn collect_inline_tags(body: &str, tags: &mut BTreeSet<String>) {
    let bytes = body.as_bytes();
    let is_tag_char =
        |b: u8| b.is_ascii_alphanumeric() || b == b'/' || b == b'_' || b == b'-';
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#'
            && (i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'(')
        {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && is_tag_char(bytes[end]) {
                end += 1;
            }
            // Require at least one char and a letter/digit lead — "#-"
            // or a bare "#" is punctuation, not a tag.
            if end > start && bytes[start].is_ascii_alphanumeric() {
                tags.insert(body[start..end].to_string());
            }
            i = end;
        } else {
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs_of<'a>(p: &'a ParsedPage, key: &str) -> Vec<&'a str> {
        p.attrs
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    #[test]
    fn frontmatter_scalars_flatten_with_dotted_paths() {
        let p = parse_page(
            "---\nauthor: alice\ncount: 42\ndraft: true\nmeta:\n  project: darude\n---\nBody.\n",
        );
        assert_eq!(attrs_of(&p, "author"), ["alice"]);
        assert_eq!(attrs_of(&p, "count"), ["42"]);
        assert_eq!(attrs_of(&p, "draft"), ["true"]);
        assert_eq!(attrs_of(&p, "meta.project"), ["darude"]);
    }

    #[test]
    fn tags_come_from_frontmatter_lists_strings_and_inline() {
        let list = parse_page("---\ntags: [alpha, beta]\n---\nAnd #gamma inline.\n");
        assert!(list.tags.contains("alpha"));
        assert!(list.tags.contains("beta"));
        assert!(list.tags.contains("gamma"));
        // Comma/space string form; quoted '#' prefixes tolerated (an
        // UNquoted `tags: #one` is a YAML comment — parses as null).
        let s = parse_page("---\ntags: \"#one, two\"\n---\n");
        assert!(s.tags.contains("one"));
        assert!(s.tags.contains("two"));
    }

    #[test]
    fn inline_tag_scanner_skips_headings_urls_and_punctuation() {
        let p = parse_page(
            "# Heading\n## Sub\nA #real-tag and (#parens) and https://x.io/p#anchor and # alone and #- no.\n",
        );
        let tags: Vec<&str> = p.tags.iter().map(|s| s.as_str()).collect();
        assert_eq!(tags, ["parens", "real-tag"]);
    }

    #[test]
    fn list_attrs_get_contains_semantics_and_wheres_are_anded() {
        let p = parse_page("---\nauthor: [alice, bob]\nstatus: open\n---\n#todo\n");
        let w = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert!(matches(&p, "todo", &[w("author", "bob"), w("status", "open")]));
        assert!(matches(&p, "", &[w("author", "alice")]));
        assert!(!matches(&p, "todo", &[w("author", "carol")]));
        assert!(!matches(&p, "done", &[]));
        // Empty query matches everything.
        assert!(matches(&p, "", &[]));
    }

    #[test]
    fn line_matches_are_one_based_capped_and_truncated() {
        let re = regex::RegexBuilder::new("postgres")
            .case_insensitive(true)
            .build()
            .unwrap();
        let text = "intro\nPostgres migration\nnothing\npostgres again\npostgres third\n";
        let hits = collect_line_matches(text, &re, 2);
        // 1-based lines, capped at 2 (the third hit is dropped).
        assert_eq!(
            hits.iter().map(|m| m.line).collect::<Vec<_>>(),
            [2, 4]
        );
        assert_eq!(hits[0].text, "Postgres migration");
        // Giant single-line pages come back truncated, not verbatim —
        // and cut on a char boundary, not mid-UTF-8.
        let long = format!("postgres {}", "é".repeat(1000));
        let hits = collect_line_matches(&long, &re, 5);
        assert!(hits[0].text.chars().count() <= 501); // cap + ellipsis
        assert!(hits[0].text.ends_with('…'));
    }

    #[test]
    fn frontmatter_edges_do_not_leak_or_panic() {
        // No closing fence: the whole text is body (the '---' opener is
        // not a heading, so nothing indexes).
        let p = parse_page("---\ntags: [x]\nno closing fence\n");
        assert!(p.tags.is_empty());
        // Malformed YAML: skipped, body tags still collected.
        let p = parse_page("---\n: : :\n---\n#ok\n");
        assert!(p.tags.contains("ok"));
        // '...' closes too; CRLF tolerated.
        let p = parse_page("---\r\nauthor: a\r\n...\r\nbody #t\r\n");
        assert_eq!(attrs_of(&p, "author"), ["a"]);
        assert!(p.tags.contains("t"));
        // Empty page.
        let p = parse_page("");
        assert!(p.tags.is_empty() && p.attrs.is_empty());
    }
}
