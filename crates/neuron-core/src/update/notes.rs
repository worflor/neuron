// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Release notes from `CHANGELOG.md`. One `## <version>[ · <date>]` section per release: a
//! headline paragraph, optional `![alt](repo/path)` media lines, `### <group>` subsections of
//! `- **Title.** body` items, and an optional `### Thanks` block. `## Unreleased` and any heading
//! that is not a version are skipped. Rendering is plain text: markdown emphasis is stripped,
//! never interpreted as markup.
//!
//! An item may carry directives in HTML comments, which GitHub does not show:
//! `<!-- show: settings.typeface -->` gives it a "show me" that walks to a place in the app, and
//! `<!-- control: typeface -->` puts a live control beside it. They are for the copy of the notes
//! bundled in the build that has the feature; [`strip_directives`] takes them out of the copies
//! that go anywhere else.

use super::version::Version;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Media {
    pub alt: String,
    /// Repo-relative path, validated by [`media_path_ok`].
    pub path: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Item {
    /// The bold lead (`**Title.**`), without its markers; empty for an item that has none.
    pub title: String,
    pub body: String,
    /// An indented bullet: a part of the item above it.
    pub sub: bool,
    /// A `show:` directive's place in the app, or empty.
    pub show: String,
    /// A `control:` directive's control, or empty.
    pub control: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub title: String,
    /// Prose between the heading and its first bullet.
    pub intro: String,
    pub items: Vec<Item>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    pub date: Option<String>,
    pub headline: String,
    pub media: Vec<Media>,
    pub sections: Vec<Section>,
    pub thanks: Vec<String>,
    /// The section's own markdown, from its `##` line to the next one, trimmed.
    pub raw: String,
}

impl Release {
    /// The release's tagline: its headline up to the first full stop or colon. The GitHub release
    /// is titled `neuron vX.Y.Z — <tagline>`.
    #[must_use]
    pub fn tagline(&self) -> &str {
        let h = self.headline.trim();
        let end = [". ", ": "].iter().filter_map(|stop| h.find(stop)).min().unwrap_or(h.len());
        h[..end].trim_end_matches('.').trim()
    }

    /// The section as a GitHub release body: everything under its `##` line, with each image's
    /// repo path pointed at `tag`'s copy of the file so it shows on the release page.
    #[must_use]
    pub fn body(&self, repo: &str, tag: &str) -> String {
        let mut out = String::new();
        for line in strip_directives(&self.raw).lines().skip(1) {
            let t = line.trim();
            match media_line(t) {
                Some(m) => out.push_str(&format!("![{}](https://raw.githubusercontent.com/{repo}/{tag}/{})", m.alt, m.path)),
                None => out.push_str(line),
            }
            out.push('\n');
        }
        out.trim().to_string()
    }
}

/// Every versioned release section in `md`, in file order.
pub fn parse(md: &str) -> Vec<Release> {
    split_sections(md).into_iter().filter_map(|raw| parse_section(&raw)).collect()
}

/// The section for `version`, if the changelog has one.
pub fn find(md: &str, version: &Version) -> Option<Release> {
    parse(md).into_iter().find(|r| &r.version == version)
}

fn split_sections(md: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur: Option<String> = None;
    for line in md.lines() {
        if is_h2(line) {
            if let Some(done) = cur.take() {
                out.push(done.trim().to_string());
            }
            cur = Some(String::new());
        }
        if let Some(buf) = cur.as_mut() {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    if let Some(done) = cur {
        out.push(done.trim().to_string());
    }
    out
}

fn is_h2(line: &str) -> bool {
    line.starts_with("## ")
}

/// The `##` label split into version and optional date: `0.1.8 · 2026-11-20`, `v0.1.7`,
/// `0.1.8 - 2026-11-20` and `[0.1.8] 2026-11-20` all read.
fn heading(line: &str) -> Option<(Version, Option<String>)> {
    let label = line.strip_prefix("## ")?.trim();
    let mut words = label.split(|c: char| c.is_whitespace() || c == '\u{b7}').filter(|w| !w.is_empty() && *w != "-" && *w != "\u{2014}");
    let first = words.next()?.trim_matches(|c| c == '[' || c == ']');
    let version = Version::parse(first)?;
    let date = words.next().map(str::to_string).filter(|d| d.len() == 10 && d.bytes().all(|b| b.is_ascii_digit() || b == b'-'));
    Some((version, date))
}

/// One section's markdown (as carried in a signed manifest) parsed into a [`Release`].
pub fn parse_section(raw: &str) -> Option<Release> {
    let text = without_multiline_comments(raw);
    let mut lines = text.lines();
    let (version, date) = heading(lines.next()?)?;
    let mut rel = Release {
        version,
        date,
        headline: String::new(),
        media: Vec::new(),
        sections: Vec::new(),
        thanks: Vec::new(),
        raw: raw.trim().to_string(),
    };
    enum At {
        Head,
        Group,
        Thanks,
    }
    let mut at = At::Head;
    for line in lines {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(h) = t.strip_prefix("### ") {
            let h = h.trim();
            if h.eq_ignore_ascii_case("thanks") {
                at = At::Thanks;
            } else {
                rel.sections.push(Section { title: h.to_string(), intro: String::new(), items: Vec::new() });
                at = At::Group;
            }
            continue;
        }
        if t.starts_with('#') {
            continue;
        }
        if t.starts_with("![") {
            // an image that is not a confined repo path is dropped, never shown as text
            if let (Some(m), At::Head) = (media_line(without_comments(t).trim()), &at) {
                rel.media.push(m);
            }
            continue;
        }
        match at {
            At::Thanks => {
                let entry = plain(t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")).unwrap_or(t));
                if !entry.is_empty() {
                    rel.thanks.push(entry);
                }
            }
            At::Head | At::Group => {
                if let Some(item) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
                    if rel.sections.is_empty() {
                        rel.sections.push(Section { title: String::new(), intro: String::new(), items: Vec::new() });
                    }
                    at = At::Group;
                    if let Some(sec) = rel.sections.last_mut() {
                        let mut item = split_item(item);
                        take_directives(&mut item, t);
                        // indented under an item, it is a part of that item
                        item.sub = line.starts_with([' ', '\t']) && !sec.items.is_empty();
                        sec.items.push(item);
                    }
                } else if let Some(last) = rel.sections.last_mut().and_then(|s| s.items.last_mut()) {
                    take_directives(last, t);
                    last.body = join(&last.body, &plain(t));
                } else if let (At::Group, Some(sec)) = (&at, rel.sections.last_mut()) {
                    sec.intro = join(&sec.intro, &plain(t));
                } else if matches!(at, At::Head) {
                    rel.headline = join(&rel.headline, &plain(t));
                }
            }
        }
    }
    rel.sections.retain(|s| !s.items.is_empty());
    Some(rel)
}

/// The directives in `s`, as `(key, value)` pairs in order: each `<!-- key: value -->` whose key
/// is a lowercase word.
pub fn directives(s: &str) -> Vec<(String, String)> {
    comments(s)
        .filter_map(|c| {
            let (key, value) = c.split_once(':')?;
            let key = key.trim();
            let value = value.trim();
            let word = !key.is_empty() && key.bytes().all(|b| b.is_ascii_lowercase());
            let token = !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
            (word && token).then(|| (key.to_string(), value.to_string()))
        })
        .collect()
}

/// `md` without its HTML comments: the notes as a build that lacks the features they point at
/// shows them (a signed manifest's offer) and as GitHub's release page carries them.
#[must_use]
pub fn strip_directives(md: &str) -> String {
    let md = without_multiline_comments(md);
    let mut out = String::with_capacity(md.len());
    for line in md.lines() {
        let kept = without_comments(line);
        // a line that held only directives goes with them
        if kept.trim().is_empty() && !line.trim().is_empty() {
            continue;
        }
        out.push_str(kept.trim_end());
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// The bodies of the complete `<!-- … -->` comments in `s`.
fn comments(s: &str) -> impl Iterator<Item = &str> {
    let mut rest = s;
    std::iter::from_fn(move || {
        let open = rest.find("<!--")?;
        let after = &rest[open + 4..];
        let close = after.find("-->")?;
        rest = &after[close + 3..];
        Some(after[..close].trim())
    })
}

/// `s` without the comments that span lines. Directives are read one line at a time, so a comment
/// across lines carries none and is dropped whole rather than shown line by line.
fn without_multiline_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find("<!--") {
        let Some(close) = rest[open + 4..].find("-->") else { break };
        let end = open + 4 + close + 3;
        out.push_str(if rest[open..end].contains('\n') { &rest[..open] } else { &rest[..end] });
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn without_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find("<!--") {
        let Some(close) = rest[open + 4..].find("-->") else { break };
        out.push_str(&rest[..open]);
        rest = &rest[open + 4 + close + 3..];
    }
    out.push_str(rest);
    out
}

/// Fold `t`'s directives into `item`; a later one of a key replaces an earlier.
fn take_directives(item: &mut Item, t: &str) {
    for (key, value) in directives(t) {
        match key.as_str() {
            "show" => item.show = value,
            "control" => item.control = value,
            _ => {}
        }
    }
}

fn join(a: &str, b: &str) -> String {
    if b.is_empty() {
        a.to_string()
    } else if a.is_empty() {
        b.to_string()
    } else {
        format!("{a} {b}")
    }
}

fn split_item(item: &str) -> Item {
    let item = item.trim();
    if let Some(rest) = item.strip_prefix("**") {
        if let Some(end) = rest.find("**") {
            return Item { title: plain(&rest[..end]), body: plain(rest[end + 2..].trim()), ..Item::default() };
        }
    }
    Item { body: plain(item), ..Item::default() }
}

fn media_line(t: &str) -> Option<Media> {
    let rest = t.strip_prefix("![")?;
    let (alt, rest) = rest.split_once("](")?;
    let path = rest.strip_suffix(')')?.trim();
    media_path_ok(path).then(|| Media { alt: plain(alt), path: path.to_string() })
}

/// A media path a release may reference: repo-relative, no traversal, no scheme, an image
/// extension Neuron decodes.
pub fn media_path_ok(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    !path.is_empty()
        && path.len() <= 200
        && !path.starts_with('/')
        && path.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
        && path.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && [".webp", ".png", ".gif", ".jpg", ".jpeg"].iter().any(|ext| lower.ends_with(ext))
}

/// Markdown inline text as plain text: emphasis and code markers and HTML comments dropped,
/// `[text](url)` kept as its text.
pub fn plain(s: &str) -> String {
    let s = without_comments(s);
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('[') {
            if let Some((text, tail)) = after.split_once("](") {
                if let Some(close) = tail.find(')') {
                    if !text.contains(']') {
                        out.push_str(text);
                        rest = &tail[close + 1..];
                        continue;
                    }
                }
            }
        }
        let mut chars = rest.chars();
        let Some(c) = chars.next() else { break };
        let next = chars.as_str();
        if c == '`' || ((c == '*' || c == '_') && next.starts_with(c)) {
            rest = if c == '`' { next } else { &next[1..] };
            continue;
        }
        out.push(c);
        rest = next;
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_release_page_is_its_changelog_section() {
        let md = "## 0.1.9 · 2026-11-20\nthe colour picker grew a brain: a model. plus fixes.\n![a roll](docs/media/roll.webp)\n\n### new\n- **Luma.** it edits with you.\n";
        let rel = parse(md).remove(0);
        assert_eq!(rel.tagline(), "the colour picker grew a brain");
        let body = rel.body("worflor/neuron", "v0.1.9");
        assert!(body.starts_with("the colour picker grew a brain: a model."), "{body}");
        assert!(body.contains("![a roll](https://raw.githubusercontent.com/worflor/neuron/v0.1.9/docs/media/roll.webp)"), "{body}");
        assert!(body.contains("### new\n- **Luma.** it edits with you."), "{body}");
        let short = parse("## 0.1.7\na hardening pass. i went through it.\n").remove(0);
        assert_eq!(short.tagline(), "a hardening pass");
        let whole = parse("## 0.1.0\nbeta mk1.\n").remove(0);
        assert_eq!(whole.tagline(), "beta mk1");
    }

    use super::*;

    const SAMPLE: &str = "# Changelog

## Unreleased

- **Not yet.** Work in progress.

## 0.1.8 · 2026-11-20
The in-app updater.
![The update pill](docs/media/update-pill.webp)
![bad](../../etc/passwd.png)
![remote](https://example.com/x.png)
### New
- **Updates.** Neuron checks for releases and
  installs them in one click. (thanks @someone, #123)
- **Patch notes.** Shown inline.
### Fixed
- A plain item with `code` and [a link](https://x.y).
### Thanks
@someone, @another

## v0.1.7

### Security
- BOUND macros run behind a wall.
";

    #[test]
    fn parses_sections_media_items_and_thanks() {
        let all = parse(SAMPLE);
        assert_eq!(all.len(), 2, "Unreleased is skipped");
        let r = &all[0];
        assert_eq!(r.version.to_string(), "0.1.8");
        assert_eq!(r.date.as_deref(), Some("2026-11-20"));
        assert_eq!(r.headline, "The in-app updater.");
        assert_eq!(r.media, vec![Media { alt: "The update pill".into(), path: "docs/media/update-pill.webp".into() }]);
        assert_eq!(r.sections.len(), 2);
        assert_eq!(r.sections[0].title, "New");
        assert_eq!(r.sections[0].items[0].title, "Updates.");
        assert_eq!(r.sections[0].items[0].body, "Neuron checks for releases and installs them in one click. (thanks @someone, #123)");
        assert_eq!(r.sections[1].items[0], Item { body: "A plain item with code and a link.".into(), ..Item::default() });
        assert_eq!(r.thanks, vec!["@someone, @another".to_string()]);
        assert!(r.raw.starts_with("## 0.1.8") && r.raw.ends_with("@someone, @another"));
        assert_eq!(all[1].version.to_string(), "0.1.7");
        assert_eq!(all[1].sections[0].title, "Security");
    }

    #[test]
    fn an_indented_bullet_is_a_part_of_the_item_above() {
        let r = parse_section("## 0.1.8\nhead.\n### new\n- **luma-t.** a model.\n  - **ask.** more ideas\n    that wrap.\n- **tidepool.** water.").unwrap();
        let items: Vec<_> = r.sections[0].items.iter().map(|i| (i.title.as_str(), i.body.as_str(), i.sub)).collect();
        assert_eq!(items, vec![("luma-t.", "a model.", false), ("ask.", "more ideas that wrap.", true), ("tidepool.", "water.", false)]);
        let first = parse_section("## 0.1.8\n### new\n  - **alone.** an indented first item").unwrap();
        assert!(!first.sections[0].items[0].sub, "an indented first item has nothing to belong to");
        let intro = parse_section("## 0.1.8\nhead.\n### fixed\nmostly input.\n- **binds** fire.").unwrap();
        assert_eq!((intro.headline.as_str(), intro.sections[0].intro.as_str()), ("head.", "mostly input."));
    }

    #[test]
    fn lowercase_headings_and_other_group_names_read_as_written() {
        let md = "## unreleased
- **soon.** x

## 0.1.8 · 2026-11-20
short, dry.
### better
- **luma-t.** learns your taste.
### odds and ends
- **misc.** y
### THANKS
- @a
- @b
";
        let all = parse(md);
        assert_eq!(all.len(), 1);
        let r = &all[0];
        assert_eq!(r.sections.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), vec!["better", "odds and ends"]);
        assert_eq!(r.sections[0].items[0].title, "luma-t.");
        assert_eq!(r.thanks, vec!["@a".to_string(), "@b".to_string()]);
    }

    #[test]
    fn a_section_round_trips_through_its_raw_text() {
        let r = find(SAMPLE, &Version::parse("0.1.8").unwrap()).unwrap();
        assert_eq!(parse_section(&r.raw), Some(r));
        assert!(find(SAMPLE, &Version::parse("9.9.9").unwrap()).is_none());
    }

    #[test]
    fn malformed_input_degrades_without_panicking() {
        for junk in ["", "##", "## \n", "## not-a-version\n- x", "### orphan\n- y", "## 1.2.3\n![](", "## 1.2.3\n- **unclosed", "## 1.2.3\n[[[](", "\u{0}\u{ffff}"] {
            let _ = parse(junk);
            let _ = parse_section(junk);
        }
        let r = parse_section("## 1.2.3\n- **unclosed bold").unwrap();
        assert_eq!(r.sections[0].items[0].body, "unclosed bold");
        assert!(parse_section("## Unreleased\n- x").is_none());
    }

    #[test]
    fn the_shipped_changelog_parses() {
        let md = include_str!("../../../../CHANGELOG.md");
        let all = parse(md);
        assert!(!all.is_empty(), "CHANGELOG.md has at least one versioned release");
        for r in &all {
            assert!(r.media.iter().all(|m| media_path_ok(&m.path)));
        }
    }

    #[test]
    fn directives_ride_on_items_and_leave_every_other_copy() {
        let md = "## 0.3.0\nhead. <!-- show: nowhere -->\n### new\n- **type.** a new face. <!-- control: typeface -->\n  more words. <!-- show: settings.typeface -->\n- **plain.** none here. <!-- a note to self -->\n<!-- show: lighting.picker -->\n";
        let r = parse_section(md).unwrap();
        let items = &r.sections[0].items;
        assert_eq!((items[0].control.as_str(), items[0].show.as_str()), ("typeface", "settings.typeface"));
        assert_eq!(items[0].body, "a new face. more words.");
        assert_eq!(r.headline, "head.", "a comment never shows as text");
        assert_eq!((items[1].body.as_str(), items[1].show.as_str()), ("none here.", "lighting.picker"));
        let stripped = strip_directives(md);
        assert!(!stripped.contains("<!--"), "{stripped}");
        assert!(stripped.contains("- **type.** a new face.\n  more words.\n- **plain.**"), "{stripped}");
        let offered = parse_section(&stripped).unwrap();
        assert!(offered.sections[0].items.iter().all(|i| i.show.is_empty() && i.control.is_empty()));
        assert!(!r.body("o/r", "v0.3.0").contains("<!--"));
        assert_eq!(directives("<!-- show: a.b --> <!-- Show: x --> <!-- show: two words --> <!-- show: c"), vec![("show".to_string(), "a.b".to_string())]);
    }

    #[test]
    fn comments_never_show_as_text_or_cost_an_image() {
        let md = "## 0.3.0\nhead.\n![a board](docs/media/a.webp) <!-- note -->\n<!--\nshow: x\n-->\n### new\n- **one.** body.\n### thanks\n<!-- tooling marker -->\n- someone for something.\n";
        let r = parse_section(md).unwrap();
        assert_eq!(r.headline, "head.", "a comment across lines is dropped whole");
        assert_eq!(r.media.len(), 1, "a trailing comment keeps its image");
        assert_eq!(r.thanks, vec!["someone for something.".to_string()], "a comment-only line adds no thanks");
        let stripped = strip_directives(md);
        assert!(!stripped.contains("<!--") && !stripped.contains("show: x"), "{stripped}");
    }

    #[test]
    fn media_paths_are_confined_to_the_repo() {
        assert!(media_path_ok("docs/media/a-b_c.webp"));
        for bad in ["/abs.png", "a/../b.png", "./a.png", "a//b.png", "docs/x.svg", "https://x/y.png", "a\\b.png", ""] {
            assert!(!media_path_ok(bad), "{bad}");
        }
    }
}
