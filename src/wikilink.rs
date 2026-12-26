//! Translate Note IDs into virtual paths and limit short links to their source channel.

use std::cell::LazyCell;
use std::ops::Range;

use camino::Utf8Path;

use crate::error::MuninnError;
use crate::path::{PathResolver, VirtualPath};
use crate::policy::Region;
use crate::storage::{LinkEntry, LinkIndex};

/// Which syntactic form a link target came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkKind {
    /// `[[target]]`, `[[target|alias]]`, `[[target#heading]]`, or `![[target]]`.
    /// The target is a basename; a literal `.md` extension may be present and
    /// is stripped during resolution, Obsidian-style.
    Wikilink,
    /// `[text](path.md)` — the target is a relative path carrying `.md`.
    Markdown,
}

fn physical_target(
    kind: LinkKind,
    entry: &LinkEntry,
    scope: &str,
    resolver: &PathResolver,
) -> Result<String, MuninnError> {
    let vp = VirtualPath::new(&format!("{}.md", entry.clean_path))?;
    let physical = resolver.resolve(scope, &vp)?;
    let rel = physical
        .as_path()
        .strip_prefix(resolver.vault_root())
        .unwrap();
    Ok(match kind {
        LinkKind::Wikilink if entry.region == Region::OutsideAgentsFolder => {
            entry.clean_path.clone()
        }
        LinkKind::Wikilink => rel.file_stem().unwrap().to_string_lossy().into_owned(),
        LinkKind::Markdown => rel.to_string_lossy().into_owned(),
    })
}

/// What a reader sees in place of a link target that is not theirs to read.
pub(crate) fn masked_target(kind: LinkKind, id: &str) -> String {
    let extension = match kind {
        LinkKind::Wikilink => "",
        LinkKind::Markdown => ".md",
    };
    format!("{}{id}{extension}", crate::notes::MASK)
}

pub(crate) fn bind_pending(
    body: &str,
    entry: &LinkEntry,
    scope: &str,
    resolver: &PathResolver,
) -> Result<String, MuninnError> {
    rewrite_links_with_spans(body, true, |kind, target| {
        if target.strip_suffix(".md").unwrap_or(target) == entry.clean_path {
            return physical_target(kind, entry, scope, resolver).map(Some);
        }
        Ok(None)
    })
    .map(|(out, _)| out)
}

fn unified_target(
    index: &LinkIndex,
    kind: LinkKind,
    target: &str,
    from: Region,
    scope: &str,
    resolver: &PathResolver,
) -> Result<Option<String>, MuninnError> {
    if target.is_empty() || crate::notes::masked_id(target).is_some() {
        return Ok(None);
    }
    let clean = target.strip_suffix(".md").unwrap_or(target);
    let path = clean.strip_prefix('/').unwrap_or(clean);
    if VirtualPath::new(path).is_err() {
        // No note can have this path, so keep the text, less the '/' that reading adds.
        let stored = target.strip_prefix('/').filter(|s| {
            from != Region::OutsideAgentsFolder && !path.is_empty() && !s.starts_with('/')
        });
        return Ok(stored.map(Into::into));
    }
    let explicit = clean.starts_with('/') || Utf8Path::new(path).starts_with(resolver.agents_dir());
    let mut candidates = index
        .entries_for_basename(last_segment(path))
        .iter()
        .filter(|entry| {
            if explicit {
                entry.clean_path == path
            } else {
                entry.region == from && path_ends_with_segments(&entry.clean_path, path)
            }
        });
    let Some(entry) = candidates.next() else {
        // The ID finds the file if it returns; a guessed folder would name a note that never existed.
        if resolver.keeps_missing_link(scope, from, clean) {
            return Ok(None);
        }
        if explicit && Utf8Path::new(path).starts_with(resolver.agents_dir()) {
            let vp = VirtualPath::new(path)?;
            if resolver.detect_region(&vp) == from && from != Region::UnconfiguredChannel {
                return Ok(Some(target.into()));
            }
            return Err(MuninnError::PathNotPermitted {
                virtual_path: target.into(),
            });
        }
        if from == Region::OutsideAgentsFolder {
            return Ok(None);
        }
        let dir = match from {
            Region::InsideAgentsFolder => resolver.private_dir(),
            Region::Channel(id) => resolver.channels().path(id).to_owned(),
            _ => return Ok(None),
        };
        let relative = VirtualPath::new(path)?;
        let qualified = if explicit {
            relative.to_string()
        } else {
            dir.join(relative.as_path()).to_string()
        };
        return Ok(Some(match kind {
            LinkKind::Markdown => format!("{qualified}.md"),
            LinkKind::Wikilink => qualified,
        }));
    };
    if candidates.next().is_some() {
        return Err(MuninnError::AmbiguousLink);
    }
    if !resolver.can_link(from, entry.region) {
        return Err(MuninnError::CrossScopeLink {
            target: target.into(),
        });
    }
    Ok(Some(physical_target(kind, entry, scope, resolver)?))
}

/// Resolve short names within the source channel and persist managed targets by ID.
pub fn expand_links(
    content: &str,
    rendered_scope: &str,
    file_region: Region,
    resolver: &PathResolver,
    index: &LinkIndex,
) -> Result<String, MuninnError> {
    rewrite_links_with_spans(content, true, |kind, target| {
        unified_target(index, kind, target, file_region, rendered_scope, resolver)
    })
    .map(|(out, _)| out)
}

/// [`expand_links`] for the caller's text at `written` in `note`, the whole note as it will be.
/// Returns that text only. Links in table rows also get their `|` escaped.
pub(crate) fn expand_written(
    note: &str,
    written: Range<usize>,
    rendered_scope: &str,
    file_region: Region,
    resolver: &PathResolver,
    index: &LinkIndex,
) -> Result<String, MuninnError> {
    let scan = Scan {
        add_alias: true,
        escape: true,
        writing: true,
    };
    scan_links(note, written, scan, |kind, target, in_code| {
        if in_code {
            return Ok(None);
        }
        unified_target(index, kind, target, file_region, rendered_scope, resolver)
    })
    .map(|(out, _)| out)
}

/// Render managed IDs and vault paths in the MCP view.
pub fn strip_links(content: &str, rendered_scope: &str, resolver: &PathResolver) -> String {
    strip_links_with_ids(content, rendered_scope, resolver).0
}

/// Render managed IDs and vault paths while collecting referenced managed note IDs.
pub(crate) fn strip_links_with_ids(
    content: &str,
    rendered_scope: &str,
    resolver: &PathResolver,
) -> (String, Vec<String>) {
    let mut ids = Vec::new();
    // strip_links never errors: an unrecognised target is simply left as-is.
    let stripped = strip_with_spans(content, rendered_scope, resolver, |target| {
        if let Some(id) = crate::notes::link_id(target).or(crate::notes::masked_id(target)) {
            ids.push(id.to_string());
        }
    })
    .map(|(out, _)| out)
    // The closure is infallible, so unwrap is safe.
    .unwrap_or_else(|_| content.to_string());
    ids.sort();
    ids.dedup();
    (stripped, ids)
}

/// The MCP view of `content`. In code only managed IDs, which older versions stored, are replaced.
fn strip_with_spans(
    content: &str,
    rendered_scope: &str,
    resolver: &PathResolver,
    mut seen: impl FnMut(&str),
) -> Result<(String, Vec<LinkSpan>), MuninnError> {
    scan_links(
        content,
        0..content.len(),
        Scan::default(),
        |kind, target, in_code| {
            seen(target);
            if in_code && crate::notes::link_id(target).is_none() {
                return Ok(None);
            }
            Ok(strip_target(kind, target, rendered_scope, resolver))
        },
    )
}

/// Expand every link occurrence in every string leaf of `value` to its on-disk
/// form, recursing into arrays and object values — the [`expand_links`]
/// transform applied to a parsed frontmatter property tree. Object keys and
/// non-string leaves are untouched data. Carries the same cross-scope leak
/// guard: the first offending leaf aborts and propagates the error.
pub fn expand_value_links(
    value: &serde_json::Value,
    rendered_scope: &str,
    file_region: Region,
    resolver: &PathResolver,
    index: &LinkIndex,
) -> Result<serde_json::Value, MuninnError> {
    map_string_leaves(value, &mut |s| {
        expand_links(s, rendered_scope, file_region, resolver, index)
    })
}

/// Apply the same link transform to frontmatter string values.
pub fn strip_value_links(
    value: &serde_json::Value,
    rendered_scope: &str,
    resolver: &PathResolver,
) -> serde_json::Value {
    map_string_leaves(value, &mut |s| {
        Ok::<_, MuninnError>(strip_links(s, rendered_scope, resolver))
    })
    // The closure is infallible, so unwrap is safe.
    .unwrap_or_else(|_| value.clone())
}

/// Rebuild `value` with `f` applied to every string leaf, recursing into arrays
/// and object values. Object keys and non-string leaves are copied verbatim.
/// The first `Err` aborts and propagates.
fn map_string_leaves<F>(
    value: &serde_json::Value,
    f: &mut F,
) -> Result<serde_json::Value, MuninnError>
where
    F: FnMut(&str) -> Result<String, MuninnError>,
{
    use serde_json::Value;
    Ok(match value {
        Value::String(s) => Value::String(f(s)?),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| map_string_leaves(v, f))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), map_string_leaves(v, f)?);
            }
            Value::Object(out)
        }
        other => other.clone(),
    })
}

/// An unqualified stored target without a managed ID belongs to the personal vault.
pub(crate) fn strip_target(
    kind: LinkKind,
    target: &str,
    rendered_scope: &str,
    resolver: &PathResolver,
) -> Option<String> {
    if crate::notes::masked_id(target).is_some() {
        return None;
    }
    let Some(id) = crate::notes::link_id(target) else {
        let clean = target.strip_suffix(".md").unwrap_or(target);
        let path = Utf8Path::new(clean);
        if !path.starts_with(resolver.agents_dir()) && !clean.is_empty() && !clean.starts_with('/')
        {
            return Some(format!("/{target}"));
        }
        return None;
    };
    let path = resolver.link_path(rendered_scope, id)?;
    Some(match kind {
        LinkKind::Wikilink => path.strip_suffix(".md")?.into(),
        LinkKind::Markdown => path,
    })
}

/// Whether `content` (in its stored, on-disk form) contains at least one link
/// that forward-resolves to the note at `target_clean_path` (its clean,
/// vault-root-relative path with the `.md` extension stripped). Each collected
/// target is resolved by ID or by its personal vault path against `index` with
/// the same rules as the forward transform, so backlinks are the exact inverse
/// of link navigation: a dangling link counts toward nothing, and an ambiguous
/// basename counts only toward the entry forward resolution selects.
///
/// Retained as the correctness oracle for the backlink index's tests (the query
/// paths read the maintained reverse index instead of scanning).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn references_to(
    content: &str,
    target_clean_path: &str,
    rendered_scope: &str,
    from: Region,
    resolver: &PathResolver,
    index: &LinkIndex,
) -> bool {
    let mut found = false;
    // Collector mode: the callback never rewrites and never errors.
    let _ = rewrite_links(content, |kind, target| {
        if !found {
            let stripped = strip_target(kind, target, rendered_scope, resolver);
            let clean = stripped.as_deref().unwrap_or(target);
            found = resolve_target_from(index, kind, clean, from)
                .is_some_and(|entry| entry.clean_path == target_clean_path);
        }
        Ok::<_, MuninnError>(None)
    });
    found
}

/// The visible set as it will look after a rename: every entry of `index` with
/// the note at `source_clean_path` replaced by `destination`. Link-target
/// derivation (shortest names, ambiguity) for rename rewrites runs against this
/// index so the output is identical to what the forward transform would produce
/// against the post-rename vault.
pub(crate) fn post_rename_index(
    index: &LinkIndex,
    source_clean_path: &str,
    destination: &LinkEntry,
) -> LinkIndex {
    let mut post = LinkIndex::default();
    for entry in index.all_entries() {
        if entry.clean_path == source_clean_path {
            post.insert(&destination.clean_path, destination.region);
        } else if entry.clean_path != destination.clean_path {
            // A killed rename may have left a copy there; it must not make links ambiguous.
            post.insert(&entry.clean_path, entry.region);
        }
    }
    post.sort();
    post
}

/// The visible set extended with pending notes that do not exist yet: every
/// entry of `index` plus one entry per `pending` item whose clean path is not
/// already indexed. Link-target derivation for a batch write runs against this
/// index, so a link whose target is created by another entry of the same batch
/// resolves — and participates in shortest-name disambiguation — exactly as it
/// would after the batch lands. (Generalizes the [`post_rename_index`] pattern.)
pub(crate) fn seed_index(index: &LinkIndex, pending: &[LinkEntry]) -> LinkIndex {
    let mut seeded = LinkIndex::default();
    for entry in index.all_entries() {
        seeded.insert(&entry.clean_path, entry.region);
    }
    for entry in pending {
        let already_indexed = index
            .entries_for_basename(last_segment(&entry.clean_path))
            .iter()
            .any(|e| e.clean_path == entry.clean_path);
        if !already_indexed {
            seeded.insert(&entry.clean_path, entry.region);
        }
    }
    seeded.sort();
    seeded
}

/// Rewrite links to the moved note, preserving aliases, headings and embeds.
pub(crate) fn retarget_links(
    content: &str,
    source_clean_path: &str,
    destination: &LinkEntry,
    rendered_scope: &str,
    file_region: Region,
    resolver: &PathResolver,
) -> Result<(String, usize), MuninnError> {
    let mut count = 0usize;
    let rewritten = rewrite_links(content, |kind, target| {
        let stripped = strip_target(kind, target, rendered_scope, resolver);
        let clean = stripped
            .as_deref()
            .unwrap_or(target)
            .trim_start_matches('/');
        let selects_source = clean.strip_suffix(".md").unwrap_or(clean) == source_clean_path;
        if !selects_source {
            return Ok(None); // resolves elsewhere or dangles — leave verbatim
        }
        if !resolver.can_link(file_region, destination.region) {
            return Err(MuninnError::CrossScopeLink {
                target: target.to_string(),
            });
        }
        count += 1;
        if target == source_clean_path || target == format!("{source_clean_path}.md") {
            return Ok(Some(match kind {
                LinkKind::Wikilink => destination.clean_path.clone(),
                LinkKind::Markdown => format!("{}.md", destination.clean_path),
            }));
        }
        physical_target(kind, destination, rendered_scope, resolver).map(Some)
    })?;
    Ok((rewritten, count))
}

/// Stored personal links cannot select a managed note, even when the names match.
pub(crate) fn resolve_target_from<'a>(
    index: &'a LinkIndex,
    _kind: LinkKind,
    target: &str,
    from: Region,
) -> Option<&'a LinkEntry> {
    let clean = target.strip_suffix(".md").unwrap_or(target);
    let path = clean.trim_start_matches('/');
    let personal = clean.starts_with('/') || from == Region::OutsideAgentsFolder;
    let mut candidates = index
        .entries_for_basename(last_segment(path))
        .iter()
        .filter(|e| {
            if personal {
                e.region == Region::OutsideAgentsFolder
                    && path_ends_with_segments(&e.clean_path, path)
            } else {
                e.clean_path == path
            }
        });
    let first = candidates.next()?;
    if first.clean_path == path {
        return Some(first);
    }
    if let Some(second) = candidates.next() {
        return std::iter::once(second)
            .chain(candidates)
            .find(|e| e.clean_path == path);
    }
    Some(first)
}

/// The final path segment of a `/`-separated clean path.
fn last_segment(path: &str) -> &str {
    path.rsplit_once('/').map(|(_, name)| name).unwrap_or(path)
}

/// Whether `haystack` ends with `needle`'s `/`-separated segments, segment-aligned.
fn path_ends_with_segments(haystack: &str, needle: &str) -> bool {
    let h: Vec<&str> = haystack.split('/').collect();
    let n: Vec<&str> = needle.split('/').collect();
    if n.len() > h.len() {
        return false;
    }
    h[h.len() - n.len()..] == n[..]
}

/// Scan `content` for `[[wikilinks]]`, `![[embeds]]`, and `[text](markdown.md)`
/// links, calling `f(kind, target)` for each. When `f` returns `Ok(Some(new))`,
/// the target portion is replaced with `new` (alias, heading, embed prefix, and
/// link text are preserved); `Ok(None)` leaves the link unchanged. The first
/// `Err` aborts and propagates.
pub(crate) fn rewrite_links<F>(content: &str, f: F) -> Result<String, MuninnError>
where
    F: FnMut(LinkKind, &str) -> Result<Option<String>, MuninnError>,
{
    rewrite_links_with_spans(content, false, f).map(|(out, _)| out)
}

/// One link whose bytes [`rewrite_links_with_spans`] rewrote: its byte range in
/// the input and in the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LinkSpan {
    input: (usize, usize),
    output: (usize, usize),
}

/// [`rewrite_links`], also returning the span of every rewritten link in input
/// order. Bytes outside these spans are copied verbatim.
pub(crate) fn rewrite_links_with_spans<F>(
    content: &str,
    add_alias: bool,
    mut f: F,
) -> Result<(String, Vec<LinkSpan>), MuninnError>
where
    F: FnMut(LinkKind, &str) -> Result<Option<String>, MuninnError>,
{
    let scan = Scan {
        add_alias,
        escape: false,
        writing: true,
    };
    scan_links(content, 0..content.len(), scan, |kind, target, in_code| {
        if in_code { Ok(None) } else { f(kind, target) }
    })
}

/// [`rewrite_links`] that also visits code, for access checks: an ID there names a note too.
pub(crate) fn rewrite_links_and_code<F>(content: &str, mut f: F) -> Result<String, MuninnError>
where
    F: FnMut(LinkKind, &str) -> Result<Option<String>, MuninnError>,
{
    scan_links(
        content,
        0..content.len(),
        Scan::default(),
        |kind, target, _| f(kind, target),
    )
    .map(|(out, _)| out)
}

#[derive(Clone, Copy, Default)]
struct Scan {
    /// Give a rewritten wikilink without an alias the note's name.
    add_alias: bool,
    /// Escape `|` in every wikilink of a table row.
    escape: bool,
    /// Reject paths that cannot be stored in an angle destination before writing.
    writing: bool,
}

/// Rewrite the links that start in `range` and return that part of `content`. `f` also learns
/// whether the link is in code. The rest of `content` only tells what is code or a table.
fn scan_links<F>(
    content: &str,
    range: Range<usize>,
    scan: Scan,
    mut f: F,
) -> Result<(String, Vec<LinkSpan>), MuninnError>
where
    F: FnMut(LinkKind, &str, bool) -> Result<Option<String>, MuninnError>,
{
    let code = LazyCell::new(|| code_ranges(content));
    let rows = LazyCell::new(|| table_rows(content));
    let code_end = |at: usize| range_end(&code, at);
    let whole = content;
    let content = &whole[..range.end];
    let bytes = content.as_bytes();
    let mut out = String::with_capacity(range.len());
    let mut spans = Vec::new();
    let mut i = range.start;
    while i < bytes.len() {
        // Wikilink or embed: optional leading '!' then "[[".
        let embed = bytes[i] == b'!' && bytes[i + 1..].starts_with(b"[[");
        if bytes[i..].starts_with(b"[[") || embed {
            let open = if embed { i + 1 } else { i };
            let code_end = code_end(i);
            let limit = code_end.unwrap_or(bytes.len()).min(bytes.len());
            let inner = bytes
                .get(open + 2..limit)
                .and_then(|rest| find(rest, b"]]"))
                .map(|len| &content[open + 2..open + 2 + len])
                // No note name has these, so the brackets belong to other text.
                .filter(|inner| !split_wikilink_inner(inner).0.contains(['\n', '[']));
            if let Some(inner) = inner {
                let link_end = open + 2 + inner.len() + 2;
                let (target, rest) = split_wikilink_inner(inner);
                let new = f(LinkKind::Wikilink, target, code_end.is_some())?;
                let in_table =
                    || code_end.is_none() && scan.escape && range_end(&rows, i).is_some();
                let rest = if rest.contains('|') && in_table() {
                    escape_pipes(rest)
                } else {
                    rest.into()
                };
                out.push_str(&content[i..open + 2]);
                let out_start = out.len() - (open + 2 - i);
                out.push_str(new.as_deref().unwrap_or(target));
                out.push_str(&rest);
                if let Some(new) = new {
                    if scan.add_alias
                        && !rest.contains('|')
                        && let Some((name, _)) = crate::notes::split(&format!("{new}.md"))
                    {
                        let row = in_table_row(content, i) || in_table();
                        out.push_str(if row { "\\|" } else { "|" });
                        out.push_str(last_segment(name));
                    }
                    spans.push(LinkSpan {
                        input: (i, link_end),
                        output: (out_start, out.len() + 2),
                    });
                }
                out.push_str("]]");
                i = link_end;
                continue;
            }
        }

        // Markdown link: "[text](target)". A leading '!' (image) is preserved.
        if bytes[i] == b'['
            && !bytes[i..].starts_with(b"[[")
            && let Some(link) = parse_markdown_link(content, i)
        {
            if let Some(path) = link.path
                && let Some(new) = f(
                    LinkKind::Markdown,
                    &markdown_path(&content[path.clone()], link.angled),
                    code_end(i).is_some(),
                )?
            {
                let out_start = out.len();
                out.push_str(&content[i..path.start]);
                if link.angled {
                    if scan.writing && new.contains(['\r', '\n']) {
                        return Err(MuninnError::InvalidArgument {
                            message: "Choose a path without line breaks for an angle-bracketed Markdown link.".into(),
                        });
                    }
                    for ch in new.chars() {
                        if ANGLE_ESCAPES.contains(&ch) {
                            out.push('\\');
                        }
                        out.push(ch);
                    }
                } else {
                    out.push_str(&new);
                }
                out.push_str(&content[path.end..link.end]);
                spans.push(LinkSpan {
                    input: (i, link.end),
                    output: (out_start, out.len()),
                });
            } else {
                out.push_str(&content[i..link.end]);
            }
            i = link.end;
            continue;
        }

        // Default: copy one UTF-8 char.
        let ch_len = utf8_len(bytes[i]);
        out.push_str(&content[i..i + ch_len]);
        i += ch_len;
    }
    Ok((out, spans))
}

/// Replace the unique occurrence of `search` in the clean (stripped) view of the
/// stored `raw` content, the same text a reader sees. The matched range widens
/// to whole links where it cuts through one; only that range is re-expanded by
/// `expand`, which gets the whole edited note and that range, so every other stored byte is kept.
pub(crate) fn edit_clean_view<E>(
    raw: &str,
    rendered_scope: &str,
    resolver: &PathResolver,
    search: &str,
    replace: &str,
    expand: E,
) -> Result<String, MuninnError>
where
    E: FnOnce(&str, Range<usize>) -> Result<String, MuninnError>,
{
    let (clean, spans) = strip_with_spans(raw, rendered_scope, resolver, |_| ())?;
    if search.is_empty() {
        return Err(MuninnError::EditSearchNotFound);
    }
    let mut found = clean.match_indices(search);
    let Some((start, _)) = found.next() else {
        return Err(MuninnError::EditSearchNotFound);
    };
    let extra = found.count();
    if extra > 0 {
        return Err(MuninnError::EditSearchAmbiguous { count: extra + 1 });
    }
    let end = start + search.len();

    // Widen [start, end) to whole links, then map both ends to raw offsets.
    let mut lo = start;
    let mut hi = end;
    for span in &spans {
        let (s, e) = span.output;
        if s < lo && lo < e {
            lo = s;
        }
        if s < hi && hi < e {
            hi = e;
        }
    }
    // `pos` never falls strictly inside a span, so only spans ending at or before it shift it.
    let to_raw = |pos: usize| -> usize {
        spans
            .iter()
            .filter(|span| span.output.1 <= pos)
            .fold(pos, |acc, span| {
                acc + (span.input.1 - span.input.0) - (span.output.1 - span.output.0)
            })
    };
    let (raw_lo, raw_hi) = (to_raw(lo), to_raw(hi));

    let region = format!("{}{}{}", &clean[lo..start], replace, &clean[end..hi]);
    let (before, after) = (&raw[..raw_lo], &raw[raw_hi..]);
    let edited = raw_lo..raw_lo + region.len();
    let expanded = expand(&format!("{before}{region}{after}"), edited)?;
    Ok(format!("{before}{expanded}{after}"))
}

/// The end of the range that contains `at`; `ranges` are sorted and do not overlap.
fn range_end(ranges: &[Range<usize>], at: usize) -> Option<usize> {
    let next = ranges.partition_point(|range| range.end <= at);
    ranges.get(next).filter(|r| r.start <= at).map(|r| r.end)
}

/// The byte ranges of code blocks and inline code.
fn code_ranges(content: &str) -> Vec<Range<usize>> {
    use pulldown_cmark::{Event, Options, Parser, Tag};
    // Without the last two, front matter and a footnote's paragraphs could look like code.
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
        | Options::ENABLE_FOOTNOTES;
    let mut ranges = Vec::new();
    let mut row_end = 0;
    for (event, range) in Parser::new_ext(content, options).into_offset_iter() {
        match event {
            // The parser ends code at a `|`, but there it may belong to a link: read the row whole.
            Event::Start(Tag::TableHead | Tag::TableRow) => {
                row_end = range.end;
                let row = Parser::new(&content[range.clone()]).into_offset_iter();
                ranges.extend(
                    row.filter(|(event, _)| matches!(event, Event::Code(_)))
                        .map(|(_, code)| range.start + code.start..range.start + code.end),
                );
            }
            Event::Code(_) if range.start >= row_end => ranges.push(range),
            Event::Start(Tag::CodeBlock(_)) => ranges.push(range),
            _ => {}
        }
    }
    ranges
}

/// The byte ranges of table rows. A Markdown parser cannot tell: an unescaped `|` in a header
/// link gives the header more cells than the line below it, and then there is no table.
fn table_rows(content: &str) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let mut header: Option<Range<usize>> = None;
    let mut in_table = false;
    let mut start = 0;
    for line in content.split_inclusive('\n') {
        let range = start..start + line.len();
        start = range.end;
        let line = line.trim_start_matches([' ', '\t', '>']).trim_end();
        if !line.contains('|') {
            (header, in_table) = (None, false);
        } else if in_table {
            rows.push(range);
        } else if is_delimiter_row(line) && header.is_some() {
            rows.extend(header.take());
            in_table = true;
        } else {
            header = Some(range);
        }
    }
    rows
}

/// Whether `line` is the `|---|:-:|` line below a table's header.
fn is_delimiter_row(line: &str) -> bool {
    let line = line.strip_prefix('|').unwrap_or(line);
    let line = line.strip_suffix('|').unwrap_or(line);
    line.split('|').all(|cell| {
        let cell = cell.trim();
        let cell = cell.strip_prefix(':').unwrap_or(cell);
        let cell = cell.strip_suffix(':').unwrap_or(cell);
        !cell.is_empty() && cell.bytes().all(|b| b == b'-')
    })
}

/// Put a backslash before every `|` that has none.
fn escape_pipes(rest: &str) -> std::borrow::Cow<'_, str> {
    let mut out = String::with_capacity(rest.len() + 1);
    for c in rest.chars() {
        if c == '|' && !out.ends_with('\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.into()
}

/// Whether the line up to `at` starts like a table row, possibly inside a quote or callout.
fn in_table_row(content: &str, at: usize) -> bool {
    let line = content[..at].rsplit('\n').next().unwrap_or_default();
    line.trim_start_matches([' ', '\t', '>']).starts_with('|')
}

/// Split a wikilink body into its target and the preserved remainder
/// (`#heading`, `|alias`, or both). `rust#h|a` → (`rust`, `#h|a`). In a table the
/// separator is written `\|`, so `rust\|a` → (`rust`, `\|a`).
fn split_wikilink_inner(inner: &str) -> (&str, &str) {
    let mut cut = inner.find(['#', '|']).unwrap_or(inner.len());
    if inner[cut..].starts_with('|') && inner[..cut].ends_with('\\') {
        cut -= 1;
    }
    (&inner[..cut], &inner[cut..])
}

struct MarkdownLink {
    angled: bool,
    // Skip the whole link even when its destination is remote or escaped.
    path: Option<Range<usize>>,
    end: usize,
}

const ANGLE_ESCAPES: [char; 4] = ['#', '<', '>', '\\'];

fn markdown_path(path: &str, angled: bool) -> std::borrow::Cow<'_, str> {
    if !angled || !path.contains('\\') {
        return path.into();
    }
    let mut decoded = String::with_capacity(path.len());
    let mut chars = path.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && chars
                .peek()
                .is_some_and(|next| ANGLE_ESCAPES.contains(next))
        {
            decoded.push(chars.next().unwrap());
        } else {
            decoded.push(ch);
        }
    }
    decoded.into()
}

fn escaped_at(text: &str, at: usize) -> bool {
    let before = &text[..at];
    (at - before.trim_end_matches('\\').len()) % 2 == 1
}

/// Parentheses are ordinary path characters inside angle brackets.
fn angle_destination(inner: &str) -> Option<(&str, &str)> {
    let mut fragment = None;
    for (at, delimiter) in inner.match_indices(['<', '>', '#', '\r', '\n']) {
        match delimiter {
            "\r" | "\n" => return None,
            _ if escaped_at(inner, at) => continue,
            "<" => return None,
            "#" => {
                fragment.get_or_insert(at);
            }
            _ => {
                let tail = inner[at + 1..].trim_start_matches([' ', '\t']);
                return Some((&inner[..fragment.unwrap_or(at)], tail.strip_prefix(')')?));
            }
        }
    }
    None
}

fn parse_markdown_link(content: &str, start: usize) -> Option<MarkdownLink> {
    let bytes = content.as_bytes();
    // Find the closing ']' of the link text (no nesting handling — markdown text
    // rarely contains unescaped brackets).
    let close_text = start + 1 + find(&bytes[start + 1..], b"]")?;
    if bytes.get(close_text + 1) != Some(&b'(') {
        return None;
    }
    let target_start = close_text + 2;
    let destination = content[target_start..].trim_start_matches([' ', '\t']);
    if let Some(inner) = destination.strip_prefix('<') {
        let path_start = content.len() - inner.len();
        let (target, rest) = angle_destination(inner)?;
        let scheme =
            target.split('/').next()?.contains(':') && crate::notes::masked_id(target).is_none();
        let local = !escaped_at(content, start)
            && !scheme
            && !target.starts_with("//")
            && is_rewritable_markdown_target(target);
        return Some(MarkdownLink {
            angled: true,
            path: local.then_some(path_start..path_start + target.len()),
            end: content.len() - rest.len(),
        });
    }
    let close_paren = target_start + find(&bytes[target_start..], b")")?;
    let path = target_start..close_paren;
    Some(MarkdownLink {
        angled: false,
        path: is_rewritable_markdown_target(&content[path.clone()]).then_some(path),
        end: close_paren + 1,
    })
}

/// Whether a markdown target should be rewritten: a relative `.md` path, not an
/// external URL (`scheme://`, `mailto:`) and not an anchor-only (`#...`) link.
fn is_rewritable_markdown_target(target: &str) -> bool {
    if target.is_empty() || target.starts_with('#') {
        return false;
    }
    if target.contains("://") || target.starts_with("mailto:") {
        return false;
    }
    Utf8Path::new(target).extension() == Some("md")
}

/// Find the first occurrence of `needle` in `haystack`, returning its byte offset.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// The byte length of the UTF-8 character whose leading byte is `b`.
fn utf8_len(b: u8) -> usize {
    match b {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheme::Scheme;
    use camino::Utf8PathBuf;

    fn resolver(root: &std::path::Path) -> PathResolver {
        PathResolver::new(
            root.canonicalize().unwrap(),
            Utf8PathBuf::from("Agents"),
            Scheme::parse("<agent>.<user>").unwrap(),
        )
    }

    fn index(entries: &[(&str, Region)]) -> LinkIndex {
        let mut idx = LinkIndex::default();
        for (path, region) in entries {
            idx.insert(path, *region);
        }
        idx
    }

    // --- parser ---

    #[test]
    fn parser_collects_targets_and_preserves_decorations() {
        let seen = std::cell::RefCell::new(Vec::new());
        let out = rewrite_links(
            "see [[rust]], [[topics/rust#install|the note]], embed ![[guide]] and \
             [link](topics/rust.md) plus [web](https://x.com) and [a](#top)",
            |kind, target| {
                seen.borrow_mut().push((kind, target.to_string()));
                Ok::<_, MuninnError>(None)
            },
        )
        .unwrap();
        // Content is untouched when the callback returns None.
        assert!(out.contains("[web](https://x.com)"));
        assert!(out.contains("[a](#top)"));
        let seen = seen.into_inner();
        // External and anchor-only markdown links are not offered to the callback.
        assert_eq!(
            seen,
            vec![
                (LinkKind::Wikilink, "rust".to_string()),
                (LinkKind::Wikilink, "topics/rust".to_string()),
                (LinkKind::Wikilink, "guide".to_string()),
                (LinkKind::Markdown, "topics/rust.md".to_string()),
            ]
        );
    }

    #[test]
    fn angle_markdown_rewrites_only_local_paths() {
        let input = r"![label](  <a ) b.md#one\>two>  ) [x](<a ) b.md>)";
        let output = rewrite_links(input, |kind, path| {
            assert_eq!(kind, LinkKind::Markdown);
            assert_eq!(path, "a ) b.md");
            Ok(Some("new name.md".into()))
        })
        .unwrap();
        assert_eq!(output, input.replace("a ) b.md", "new name.md"));
    }

    #[test]
    fn angle_markdown_escapes_the_path_separately_from_the_fragment() {
        let input = r"[plan](<June\#draft.md#Budget>)";
        let renamed = rewrite_links(input, |_, path| {
            assert_eq!(path, "June#draft.md");
            Ok(Some(r"June\#<draft>.md".into()))
        })
        .unwrap();
        assert_eq!(renamed, r"[plan](<June\\\#\<draft\>.md#Budget>)");
        let restored = rewrite_links(&renamed, |_, path| {
            assert_eq!(path, r"June\#<draft>.md");
            Ok(Some("June#draft.md".into()))
        })
        .unwrap();
        assert_eq!(restored, input);
    }

    #[test]
    fn angle_markdown_skips_literals_and_remote_targets() {
        let input = r"\[escaped](<a.md>) [escaped](\<a.md\>) [broken](<a.md\>)
[web](<https://host/a.md>) [network](<//host/a.md>) [mail](<MAILTO:a.md>)
[anchor](<#a.md>) [plain](a.md#heading) [other](<a.pdf>) `[code](<a.md>)`
```
[example](<a.md>)
```";
        assert_eq!(
            rewrite_links(input, |_, path| panic!("{path}")).unwrap(),
            input
        );
    }

    #[test]
    fn parser_replaces_target_only() {
        let out = rewrite_links("x [[rust#h|alias]] y ![[g]] z [t](a.md)", |kind, _t| {
            Ok::<_, MuninnError>(Some(match kind {
                LinkKind::Wikilink => "NEW".to_string(),
                LinkKind::Markdown => "NEW.md".to_string(),
            }))
        })
        .unwrap();
        assert_eq!(out, "x [[NEW#h|alias]] y ![[NEW]] z [t](NEW.md)");
    }

    #[test]
    fn personal_links_never_select_a_managed_namesake() {
        let idx = index(&[
            ("Agents/@/topics/rust.md", Region::InsideAgentsFolder),
            ("rust.md", Region::OutsideAgentsFolder),
            ("Lang/rust.md", Region::OutsideAgentsFolder),
        ]);
        let resolve = |target| {
            resolve_target_from(&idx, LinkKind::Wikilink, target, Region::InsideAgentsFolder)
        };
        assert_eq!(resolve("/rust").unwrap().clean_path, "rust");
        assert_eq!(resolve("/Lang/rust.md").unwrap().clean_path, "Lang/rust");
        assert_eq!(
            resolve("Agents/@/topics/rust").unwrap().region,
            Region::InsideAgentsFolder
        );
        assert!(resolve("/topics/rust").is_none());
    }

    // --- expand / strip round-trip ---

    #[test]
    fn scoped_links_use_ids_and_preserve_decorations() {
        let tmp = tempfile::tempdir().unwrap();
        let mut r = resolver(tmp.path());
        r.snapshot().unwrap();
        let private = Region::InsideAgentsFolder;
        let i = index(&[
            ("Agents/@/docs/a.md", private),
            ("a.md", Region::OutsideAgentsFolder),
        ]);
        let raw = expand_links("![[a#h|alias]] [a](docs/a.md)", "a.b", private, &r, &i).unwrap();
        assert!(raw.starts_with("![[a."));
        assert_eq!(
            strip_links(&raw, "a.b", &r),
            "![[Agents/@/docs/a#h|alias]] [a](Agents/@/docs/a.md)"
        );
        assert!(
            expand_links(
                "[[Agents/@/docs/a]]",
                "a.b",
                Region::OutsideAgentsFolder,
                &r,
                &i
            )
            .is_err()
        );
    }

    fn entry(clean_path: &str, region: Region) -> LinkEntry {
        LinkEntry {
            clean_path: clean_path.to_string(),
            region,
        }
    }

    #[test]
    fn seeded_entries_resolve_and_participate_in_disambiguation() {
        let idx = index(&[("Agents/@/topics/rust.md", Region::InsideAgentsFolder)]);
        let pending = [
            entry("Agents/@/lang/rust", Region::InsideAgentsFolder),
            entry("Agents/@/topics/go", Region::InsideAgentsFolder),
        ];
        let seeded = seed_index(&idx, &pending);
        assert_eq!(seeded.entries_for_basename("go").len(), 1);
        assert_eq!(seeded.entries_for_basename("rust").len(), 2);
    }

    #[test]
    fn seeding_an_already_visible_path_does_not_duplicate_it() {
        let idx = index(&[("Agents/@/topics/rust.md", Region::InsideAgentsFolder)]);
        let seeded = seed_index(
            &idx,
            &[entry("Agents/@/topics/rust", Region::InsideAgentsFolder)],
        );
        // Still a single entry: the bare basename stays unambiguous.
        assert_eq!(seeded.entries_for_basename("rust").len(), 1);
    }

    #[test]
    fn nested_properties_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut r = resolver(tmp.path());
        r.snapshot().unwrap();
        let region = Region::InsideAgentsFolder;
        let i = index(&[("Agents/@/docs/a.md", region)]);
        let value = serde_json::json!({"[[a]]":[{"text":"[[Agents/@/docs/a|a]]"},1]});
        let raw = expand_value_links(&value, "a.b", region, &r, &i).unwrap();
        assert_eq!(strip_value_links(&raw, "a.b", &r), value);
    }
}
