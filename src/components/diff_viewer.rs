// SPDX-License-Identifier: MPL-2.0
use std::collections::HashMap;
use std::ops::Range;

use leptos::prelude::*;
use wasm_bindgen::JsCast;

const DIFF_DEFAULT_COLLAPSED_KEY: &str = "slashit_diff_default_collapsed";

fn read_default_collapsed() -> bool {
    web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .and_then(|s| s.get_item(DIFF_DEFAULT_COLLAPSED_KEY).ok().flatten())
        .map(|v| v == "true")
        .unwrap_or(false)
}

#[derive(Clone, Debug)]
struct DiffFile {
    path: String,
    additions: usize,
    deletions: usize,
    lines: Vec<DiffLine>,
}

#[derive(Clone, Debug)]
struct DiffLine {
    kind: LineKind,
    /// Line number on the old side, for deletions and context lines.
    old_no: Option<usize>,
    /// Line number on the new side, for additions and context lines.
    new_no: Option<usize>,
    /// The line without its `+`/`-`/space marker (the whole line for headers
    /// and notes).
    text: String,
    /// The disjoint byte ranges of `text` that differ from the paired line on
    /// the other side of the change, in order. Empty when the whole line
    /// changed or nothing paired.
    changed: Vec<Range<usize>>,
}

#[derive(Clone, Debug, PartialEq)]
enum LineKind {
    Addition,
    Deletion,
    Context,
    /// A hunk header, or a file's `---`/`+++` header.
    Header,
    /// Anything else git prints: `index`/mode lines before a hunk, and the
    /// `\ No newline at end of file` marker.
    Note,
}

impl LineKind {
    fn name(&self) -> &'static str {
        match self {
            LineKind::Addition => "addition",
            LineKind::Deletion => "deletion",
            LineKind::Context => "context",
            LineKind::Header => "header",
            LineKind::Note => "note",
        }
    }
}

fn parse_diff(raw: &str) -> Vec<DiffFile> {
    // Group lines into one block per `diff --git` header first, then derive
    // that file's path from the whole block rather than from the header
    // line alone. `diff --git a/X b/Y` has no delimiter between X and Y
    // that survives a path containing the literal text " b/" (or, for the
    // fallback below, " a/") — see `extract_path`'s doc for the contract
    // this is derived from, reproduced directly against a real `git` binary
    // (git 2.55.0) rather than assumed.
    let mut blocks: Vec<Vec<&str>> = Vec::new();
    for line in raw.lines() {
        if line.starts_with("diff --git") {
            blocks.push(Vec::new());
        }
        if let Some(block) = blocks.last_mut() {
            block.push(line);
        }
    }

    let mut budget = PATCH_TOKEN_BUDGET;
    blocks
        .into_iter()
        .map(|block| {
            let path = extract_path(&block);
            let mut file = DiffFile {
                path,
                additions: 0,
                deletions: 0,
                lines: Vec::new(),
            };
            parse_body(&block[1..], &mut file);
            mark_changed_pairs(&mut file.lines, &mut budget);
            file
        })
        .collect()
}

/// The old and new line numbers a hunk header (`@@ -a[,b] +c[,d] @@`) starts at.
fn parse_hunk_start(line: &str) -> Option<(usize, usize)> {
    let mut parts = line.split_whitespace().skip(1);
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let start = |range: &str| range.split(',').next()?.parse::<usize>().ok();
    Some((start(old)?, start(new)?))
}

/// Classify a file's body lines and count its additions and deletions. Inside
/// a hunk every `+`/`-` line is content, so a removed line such as `-- note`
/// (rendered `--- note`) counts as a deletion, not as a file header.
fn parse_body(body: &[&str], file: &mut DiffFile) {
    let mut in_hunk = false;
    // The next old and new line numbers, from the current hunk header.
    let mut next: Option<(usize, usize)> = None;
    for &line in body {
        let mut entry = DiffLine {
            kind: LineKind::Note,
            old_no: None,
            new_no: None,
            text: line.to_string(),
            changed: Vec::new(),
        };
        if line.starts_with("@@") {
            in_hunk = true;
            next = parse_hunk_start(line);
            entry.kind = LineKind::Header;
        } else if !in_hunk {
            if line.starts_with("+++") || line.starts_with("---") {
                entry.kind = LineKind::Header;
            }
        } else if let Some(text) = line.strip_prefix('+') {
            file.additions += 1;
            entry.kind = LineKind::Addition;
            entry.text = text.to_string();
            entry.new_no = next.map(|(_, new)| new);
            next = next.map(|(old, new)| (old, new + 1));
        } else if let Some(text) = line.strip_prefix('-') {
            file.deletions += 1;
            entry.kind = LineKind::Deletion;
            entry.text = text.to_string();
            entry.old_no = next.map(|(old, _)| old);
            next = next.map(|(old, new)| (old + 1, new));
        } else if !line.starts_with('\\') {
            entry.kind = LineKind::Context;
            entry.text = line.strip_prefix(' ').unwrap_or(line).to_string();
            entry.old_no = next.map(|(old, _)| old);
            entry.new_no = next.map(|(_, new)| new);
            next = next.map(|(old, new)| (old + 1, new + 1));
        }
        file.lines.push(entry);
    }
}

/// Pair each run of deleted lines with the run of added lines right after it,
/// line by line, and mark the text that differs within each pair. Only runs of
/// the same length are paired: with unequal runs it is unclear which added line
/// replaces which deleted one, so none of them is marked. A `\ No newline`
/// note between or inside runs is skipped, not a boundary. `budget` is what is
/// left of the patch-wide token-table work.
fn mark_changed_pairs(lines: &mut [DiffLine], budget: &mut usize) {
    let is_note = |l: &DiffLine| l.kind == LineKind::Note && l.text.starts_with('\\');
    // The indices of the consecutive `kind` lines from `at`, notes skipped.
    let run = |lines: &[DiffLine], at: &mut usize, kind: LineKind| {
        let mut found = Vec::new();
        while *at < lines.len() && (lines[*at].kind == kind || is_note(&lines[*at])) {
            if lines[*at].kind == kind {
                found.push(*at);
            }
            *at += 1;
        }
        found
    };
    let mut i = 0;
    while i < lines.len() {
        if lines[i].kind != LineKind::Deletion {
            i += 1;
            continue;
        }
        let removed = run(lines, &mut i, LineKind::Deletion);
        let added = run(lines, &mut i, LineKind::Addition);
        if removed.len() != added.len() {
            continue;
        }
        for (&r, &a) in removed.iter().zip(&added) {
            let (old_spans, new_spans) = changed_spans(&lines[r].text, &lines[a].text, budget);
            lines[r].changed = old_spans;
            lines[a].changed = new_spans;
        }
    }
}

/// The token-table cells the whole patch may spend on exact comparison. A pair
/// that would exceed what is left uses the cheap prefix/suffix span instead,
/// so first render stays bounded however many pairs a patch has.
const PATCH_TOKEN_BUDGET: usize = 2_000_000;

/// The most token pairs `changed_spans` compares exactly. Longer lines fall
/// back to one span, which keeps the table small on minified or generated
/// lines.
const MAX_TOKEN_CELLS: usize = 160_000;

/// Split a line into word tokens (runs of letters, digits and `_`) and single
/// other characters, as byte ranges.
fn tokens(text: &str) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    let mut prev_word = false;
    for (at, c) in text.char_indices() {
        let word = c.is_alphanumeric() || c == '_';
        let end = at + c.len_utf8();
        match out.last_mut() {
            Some(last) if word && prev_word => last.end = end,
            _ => out.push(at..end),
        }
        prev_word = word;
    }
    out
}

/// The byte ranges that differ between two lines, as a list of disjoint spans
/// on each side. Tokens are matched in order (longest common subsequence), so
/// text shared between two changed spans stays unmarked. A side whose changed
/// text is the whole line gets no spans: nothing is highlighted within a line
/// that changed throughout.
fn changed_spans(old: &str, new: &str, budget: &mut usize) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let (old_spans, new_spans) = token_spans(old, new, budget);
    (unless_whole(old_spans, old), unless_whole(new_spans, new))
}

/// No spans when they cover the whole text: a line that changed throughout
/// is shown as a whole, not as one highlighted block.
fn unless_whole(spans: Vec<Range<usize>>, text: &str) -> Vec<Range<usize>> {
    if spans.len() == 1 && spans[0] == (0..text.len()) {
        Vec::new()
    } else {
        spans
    }
}

/// The changed token ranges on each side, before the whole-line rule.
fn token_spans(old: &str, new: &str, budget: &mut usize) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let (a, b) = (tokens(old), tokens(new));
    let cells = a.len().saturating_mul(b.len());
    if cells > MAX_TOKEN_CELLS || cells > *budget {
        let keep = |s: Range<usize>| if s.is_empty() { Vec::new() } else { vec![s] };
        let (o, n) = prefix_suffix_span(old, new);
        return (keep(o), keep(n));
    }
    *budget -= cells;
    let same = |i: usize, j: usize| old[a[i].clone()] == new[b[j].clone()];
    // lcs[i][j]: the longest common subsequence of a[i..] and b[j..].
    let (n, m) = (a.len(), b.len());
    let width = m + 1;
    let mut lcs = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * width + j] = if same(i, j) {
                lcs[(i + 1) * width + j + 1] + 1
            } else {
                lcs[(i + 1) * width + j].max(lcs[i * width + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let (mut old_marks, mut new_marks) = (Vec::new(), Vec::new());
    while i < n || j < m {
        if i < n && j < m && same(i, j) {
            i += 1;
            j += 1;
        } else if j >= m || (i < n && lcs[(i + 1) * width + j] >= lcs[i * width + j + 1]) {
            old_marks.push(a[i].clone());
            i += 1;
        } else {
            new_marks.push(b[j].clone());
            j += 1;
        }
    }
    (merge_adjacent(old_marks), merge_adjacent(new_marks))
}

/// Join ranges that touch each other into one.
fn merge_adjacent(ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    for r in ranges {
        match out.last_mut() {
            Some(last) if last.end == r.start => last.end = r.end,
            _ => out.push(r),
        }
    }
    out
}

/// One span on each side: what the two lines share at the start and at the
/// end is left unmarked, and the middle is marked.
fn prefix_suffix_span(old: &str, new: &str) -> (Range<usize>, Range<usize>) {
    let old_chars: Vec<char> = old.chars().collect();
    let new_chars: Vec<char> = new.chars().collect();
    let shorter = old_chars.len().min(new_chars.len());
    let prefix = (0..shorter).take_while(|&i| old_chars[i] == new_chars[i]).count();
    let suffix = (0..shorter - prefix)
        .take_while(|&i| old_chars[old_chars.len() - 1 - i] == new_chars[new_chars.len() - 1 - i])
        .count();
    let span = |chars: &[char]| {
        let start: usize = chars[..prefix].iter().map(|c| c.len_utf8()).sum();
        let middle: usize = chars[prefix..chars.len() - suffix].iter().map(|c| c.len_utf8()).sum();
        start..start + middle
    };
    (span(&old_chars), span(&new_chars))
}

/// One file block's display path, derived from git's actual output contract
/// rather than the `diff --git` line's own ambiguous shape.
///
/// Confirmed directly against a real `git` binary (git 2.55.0, this
/// project's own backend invokes plain `git diff <base>..HEAD` with no
/// extra flags — see `src-tauri/src/worktree/manager.rs`), across
/// modifications, adds, deletes, renames, spaces, the literal substrings
/// " a/" and " b/", quoted (C-style-escaped) paths, binary diffs and
/// mode-only changes:
///
/// - Whenever a block is a genuine rename (the `a/` and `b/` sides differ),
///   git always also emits a `rename from `/`rename to ` line naming the old
///   and new paths in full, to end of line, with nothing after — no
///   counterexample found. Copy detection is not enabled by this backend's
///   `git diff` invocation (no `-C`/`--find-copies`), so `copy from`/
///   `copy to` cannot currently appear; the identical handling below is
///   kept anyway, at negligible cost, since it is the same real git output
///   shape and its absence would be a silent trap if that invocation ever
///   changed.
/// - `+++ b/<path>` / `--- a/<path>` also always run to end of line, with
///   nothing after but a possible single trailing tab byte, which git adds
///   whenever the path contains whitespace, and which is stripped here.
/// - Both of the above are only absent for a binary diff (`Binary files
///   ... differ`) or a mode-only change with no content diff — and in
///   every such real case tested, the `diff --git` line's two halves were
///   identical. That is the one remaining case: parsing the `diff --git`
///   line itself only ever needs to disambiguate two *equal* halves, never
///   two different ones, which is exploited directly below rather than
///   guessed at with another delimiter heuristic.
/// - `core.quotePath` (default on) C-quotes a path containing a control
///   byte (always) or a non-ASCII byte (at its default setting), wrapping
///   it in `"..."` with backslash/octal escapes — on every line kind above,
///   including `diff --git` itself. Unquoted otherwise.
fn extract_path(block: &[&str]) -> String {
    // Bounded to the header region (before the first hunk), matching where
    // git actually places every line kind checked below: an added line
    // whose own text happens to start with "+++ " or "rename to " must
    // never be mistaken for one of these headers.
    let header: Vec<&&str> = block.iter().take_while(|l| !l.starts_with("@@")).collect();

    for line in &header {
        if let Some(rest) = line.strip_prefix("rename to ") {
            return unquote_path(rest);
        }
    }
    for line in &header {
        if let Some(rest) = line.strip_prefix("copy to ") {
            return unquote_path(rest);
        }
    }
    for line in &header {
        if let Some(rest) = line.strip_prefix("+++ ") {
            if rest.trim_end() != "/dev/null" {
                return unquote_prefixed_path(rest, "b/");
            }
        }
    }
    for line in &header {
        if let Some(rest) = line.strip_prefix("--- ") {
            if rest.trim_end() != "/dev/null" {
                return unquote_prefixed_path(rest, "a/");
            }
        }
    }
    if let Some(line) = block.first() {
        if let Some(path) = extract_equal_halves(line) {
            return path;
        }
    }
    // Last resort. Not expected to be reached against any real git output
    // this analysis covered — kept only so a case it missed degrades to the
    // pre-existing behavior rather than to "unknown".
    block
        .first()
        .and_then(|line| line.split(" b/").last())
        .unwrap_or("unknown")
        .to_string()
}

/// The path after a `rename to `/`copy to ` prefix. No `a/`/`b/` prefix of
/// its own to strip — confirmed directly against real git output.
fn unquote_path(rest: &str) -> String {
    match rest.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        Some(inner) => unquote_c_style(inner),
        None => rest.trim_end_matches('\t').to_string(),
    }
}

/// The path after a `+++ `/`--- ` prefix, with the `a/`/`b/` git itself
/// always adds stripped back off (present inside the quotes too, when
/// quoted, since the whole `"a/path"` is one C-quoted unit).
fn unquote_prefixed_path(rest: &str, want_prefix: &str) -> String {
    // Trimmed first, not only in the unquoted fallback: git's
    // disambiguating trailing tab (added whenever the path itself contains
    // whitespace) is appended after the closing quote too, so `rest` can
    // be `"b/caf\303\251.txt"\t` — stripping the closing `"` before
    // trimming the tab would find `\t` where a `"` was expected and
    // silently fall through to the unquoted branch, returning the raw
    // quoted-and-escaped text unparsed. Confirmed against real git output
    // for a quoted, whitespace-containing path.
    let rest = rest.trim_end_matches('\t');
    let unprefixed = match rest.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        Some(inner) => unquote_c_style(inner),
        None => rest.to_string(),
    };
    unprefixed
        .strip_prefix(want_prefix)
        .map(str::to_string)
        .unwrap_or(unprefixed)
}

/// `diff --git a/X b/Y` itself, for the one case with no other
/// disambiguating line (a binary diff or a mode-only change) — every real
/// case reaching here has X == Y, so the line's total length alone
/// determines where one ends and the other begins, with no dependence on
/// what characters X contains.
fn extract_equal_halves(line: &str) -> Option<String> {
    let rest = line.strip_prefix("diff --git ")?;
    if let Some(after_quote) = rest.strip_prefix('"') {
        let end = find_unescaped_quote(after_quote)?;
        let first = unquote_c_style(&after_quote[..end]);
        let remainder = after_quote[end + 1..].trim_start();
        let second_raw = remainder.strip_prefix('"')?;
        let second_end = find_unescaped_quote(second_raw)?;
        let second = unquote_c_style(&second_raw[..second_end]);
        let a = first.strip_prefix("a/").unwrap_or(&first);
        let b = second.strip_prefix("b/").unwrap_or(&second);
        (a == b).then(|| b.to_string())
    } else {
        let tail = rest.strip_prefix("a/")?;
        let bytes = tail.as_bytes();
        let len = bytes.len().checked_sub(3)?;
        if len % 2 != 0 {
            return None;
        }
        let half = len / 2;
        if !tail.is_char_boundary(half) || !tail.is_char_boundary(half + 3) {
            return None;
        }
        (&tail[half..half + 3] == " b/" && tail[..half] == tail[half + 3..])
            .then(|| tail[..half].to_string())
    }
}

/// The index of the first `"` in `s` that is not the second byte of a
/// backslash escape. Git only ever escapes a literal `\` or `"` as a
/// 2-byte sequence, or another byte as a 4-byte `\NNN` octal sequence —
/// skipping exactly one extra byte after any backslash correctly steps
/// over either shape without needing to know which one it is.
fn find_unescaped_quote(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// Git's own C-style quoting, reversed: `\\`, `\"`, `\t`, `\n`, `\r` as
/// named escapes, `\NNN` (3-digit octal) as a raw byte — confirmed
/// directly against real git output (a non-ASCII filename produces exactly
/// the `\303\251`-shaped octal this decodes). Escaped bytes are assembled
/// before the final UTF-8 conversion, since an octal escape names one byte
/// of a multi-byte sequence, not one character.
fn unquote_c_style(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                d @ b'0'..=b'7'
                    if bytes.len() >= i + 4
                        && (b'0'..=b'7').contains(&bytes[i + 2])
                        && (b'0'..=b'7').contains(&bytes[i + 3]) =>
                {
                    // A byte only has 256 values, so real git never emits
                    // above `\377` — but this text does not have to be real
                    // git output by the time it reaches a parser, so the
                    // multiply stays checked rather than trusting that: an
                    // out-of-range 3-digit escape (`\777`) would otherwise
                    // overflow `u8` and panic under this project's default
                    // dev-profile overflow checks.
                    let val = (d - b'0') as u32 * 64
                        + (bytes[i + 2] - b'0') as u32 * 8
                        + (bytes[i + 3] - b'0') as u32;
                    match u8::try_from(val) {
                        Ok(byte) => {
                            out.push(byte);
                            i += 4;
                        }
                        Err(_) => {
                            out.push(bytes[i]);
                            i += 1;
                        }
                    }
                }
                _ => {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Normalize a `git diff --stat` blob to one entry per line. Some callers
/// concatenate the stat into a single line; split on the trailing summary so
/// it renders cleanly in a <pre>.
fn normalize_stat(stat: &str) -> String {
    if stat.contains('\n') {
        return stat.to_string();
    }
    let mut out = String::with_capacity(stat.len() + 16);
    let bytes = stat.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        out.push(c);
        i += 1;
        if (c == '+' || c == '-') && i < bytes.len() && bytes[i] == b' ' {
            let rest = &stat[i..];
            let trimmed = rest.trim_start();
            let starts_path_or_totals = trimmed.chars().next().map(|ch| {
                ch.is_ascii_alphanumeric() || ch == '_' || ch == '/' || ch == '.'
            }).unwrap_or(false);
            if starts_path_or_totals {
                out.push('\n');
                while i < bytes.len() && bytes[i] == b' ' { i += 1; }
            }
        }
    }
    out
}

/// Where a reader is in a diff: a file, and how far into it. Kept by file
/// rather than by pixel, so a refreshed diff whose earlier files grew or
/// shrank opens at the same place in the same file.
#[derive(Clone, Debug, PartialEq)]
pub struct DiffAnchor {
    pub path: String,
    /// Pixels scrolled past the top of that file's section.
    pub offset: f64,
}

/// The diff line at the top of the pane before a layout change, so wrapping or
/// resizing, which move every line, can put the same line back.
#[derive(Clone, Debug, PartialEq)]
struct RowAnchor {
    path: String,
    /// The line's position among its file's lines.
    row: usize,
    /// How far the line's top is below the pane's top (negative when partly
    /// scrolled past).
    below_top: f64,
}

/// What a reader set up in a diff, held by whoever outlives one rendering of
/// it. The Task drawer keeps one across reloads of the Task's changes, so a
/// refresh does not send the reader back to the first file.
#[derive(Clone, Debug, Default)]
pub struct DiffViewMemory {
    pub anchor: Option<DiffAnchor>,
    /// Files the reader collapsed (`true`) or expanded (`false`), by path.
    pub collapsed: HashMap<String, bool>,
    /// How the reader sized the viewer and whether it wraps long lines.
    pub layout: ViewLayout,
}

/// The viewer's size and wrapping, as the reader set them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ViewLayout {
    pub maximized: bool,
    /// Steps from the viewer's default height: `-1` shorter, `1` taller.
    pub height_step: i8,
    pub wrap: bool,
}

/// The height the file list and diff share at a given step from the default.
fn height_class(step: i8, default: &'static str) -> &'static str {
    match step {
        -1 => "max-h-[35vh]",
        1 => "max-h-[calc(100vh-4rem)]",
        _ => default,
    }
}

/// The text cut into pieces, each flagged when it is changed. Ranges that do
/// not fall on character boundaries of `text` leave the whole text unmarked.
fn segments(text: &str, changed: &[Range<usize>]) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut at = 0;
    for range in changed {
        let (Some(before), Some(middle)) = (text.get(at..range.start), text.get(range.clone())) else {
            return vec![(text.to_string(), false)];
        };
        if !before.is_empty() {
            out.push((before.to_string(), false));
        }
        out.push((middle.to_string(), true));
        at = range.end;
    }
    if let Some(rest) = text.get(at..).filter(|rest| !rest.is_empty()) {
        out.push((rest.to_string(), false));
    }
    out
}

/// One diff line: its gutters, its marker and its text, with the changed
/// part of the text marked.
fn render_line(line: &DiffLine) -> AnyView {
    let (row, marker, mark) = match line.kind {
        LineKind::Addition => ("bg-emerald-500/10 text-emerald-300 border-emerald-500/70", "+", "bg-emerald-400/30 rounded-sm"),
        LineKind::Deletion => ("bg-red-500/10 text-red-300 border-red-500/70", "-", "bg-red-400/30 rounded-sm"),
        LineKind::Context => ("text-white/50 border-transparent", "", ""),
        LineKind::Header => ("bg-blue-500/10 text-blue-300 border-transparent", "", ""),
        LineKind::Note => ("text-white/35 border-transparent italic", "", ""),
    };
    let number = |n: Option<usize>| n.map(|n| n.to_string()).unwrap_or_default();
    let text = segments(&line.text, &line.changed)
        .into_iter()
        .map(|(piece, changed)| {
            if changed {
                view! { <span class=mark data-changed="true">{piece}</span> }.into_any()
            } else {
                piece.into_any()
            }
        })
        .collect_view();
    view! {
        <div
            class=format!("flex min-h-[1.25rem] border-l-2 {row}")
            data-line-kind=line.kind.name()
        >
            <span data-testid="diff-line-old" class="w-12 shrink-0 select-none pr-2 text-right text-white/25">{number(line.old_no)}</span>
            <span data-testid="diff-line-new" class="w-12 shrink-0 select-none pr-2 text-right text-white/25">{number(line.new_no)}</span>
            <span class="w-4 shrink-0 select-none text-center">{marker}</span>
            <span class="flex-1 min-w-0 pr-3">{text}</span>
        </div>
    }
    .into_any()
}

/// How far short of a section's top a scroll position may be and still count
/// as having reached it. Shared by selection and restoring, so a restored
/// position never selects a file it was not saved in.
const SELECT_TOLERANCE: f64 = 1.0;

/// The file being read: the last one whose section starts at or above the
/// top of the scrolled pane. `tops` are the sections' offsets in the pane, in
/// order.
fn current_file(tops: &[f64], scroll_top: f64) -> Option<usize> {
    if tops.is_empty() {
        return None;
    }
    Some(tops.iter().rposition(|&top| top <= scroll_top + SELECT_TOLERANCE).unwrap_or(0))
}

/// The file being read in a pane. A pane scrolled to its bottom reads the last
/// file: a short last file cannot bring its header to the top, so the header
/// position alone would name the file before it. A file the reader chose
/// (`chosen`) whose header could not reach the top stays current there
/// instead. Unscrollable panes read from the top.
fn current_in_view(
    tops: &[f64],
    scroll_top: f64,
    client: f64,
    end: f64,
    chosen: Option<usize>,
) -> Option<usize> {
    let at_bottom = end > client && scroll_top + client >= end - SELECT_TOLERANCE;
    if !at_bottom {
        return current_file(tops, scroll_top);
    }
    match chosen {
        Some(idx) if tops.get(idx).is_some_and(|&top| top > scroll_top + SELECT_TOLERANCE) => Some(idx),
        _ => tops.len().checked_sub(1),
    }
}

/// The reader's place in file `idx`, as that file and an offset into it.
fn anchor_at(paths: &[String], tops: &[f64], idx: usize, scroll_top: f64) -> Option<DiffAnchor> {
    Some(DiffAnchor {
        path: paths.get(idx)?.clone(),
        offset: (scroll_top - tops.get(idx)?).max(0.0),
    })
}

/// Where to scroll a newly rendered diff so the reader is back at `anchor`.
/// The offset is kept inside the file's section when the file shrank, and
/// stops short of the next section so it is not selected instead. `None`
/// when the file is no longer in the diff. `end` is the pane's scroll height.
fn restored_scroll_top(anchor: &DiffAnchor, paths: &[String], tops: &[f64], end: f64) -> Option<f64> {
    let idx = paths.iter().position(|p| *p == anchor.path)?;
    let top = *tops.get(idx)?;
    // Inside the next section, one pixel more than the tolerance, so the position
    // rounds below `next - SELECT_TOLERANCE`. The last file has no next section to avoid.
    let room = match tops.get(idx + 1) {
        Some(next) => next - top - SELECT_TOLERANCE - 1.0,
        None => end - top - 1.0,
    }
    .max(0.0);
    Some(top + anchor.offset.min(room))
}

/// The offsets of the file sections directly inside a diff pane.
fn section_tops(pane: &web_sys::Element) -> Vec<f64> {
    let Ok(nodes) = pane.query_selector_all(":scope > [data-diff-file]") else {
        return Vec::new();
    };
    (0..nodes.length())
        .filter_map(|i| nodes.item(i))
        .filter_map(|node| node.dyn_into::<web_sys::HtmlElement>().ok())
        .map(|el| f64::from(el.offset_top()))
        .collect()
}

/// The first diff line of the file at the top of the pane that is not scrolled
/// out of view, found by bisecting the file's lines (they are in order).
fn top_row(pane: &web_sys::Element) -> Option<RowAnchor> {
    let scroll_top = f64::from(pane.scroll_top());
    let tops = section_tops(pane);
    let paths = pane_paths(pane);
    let idx = current_file(&tops, scroll_top)?;
    let section = pane.query_selector_all(":scope > [data-diff-file]").ok()?.item(idx as u32)?;
    let rows = section.dyn_into::<web_sys::Element>().ok()?.query_selector_all("[data-line-kind]").ok()?;
    let row_at = |i: u32| rows.item(i)?.dyn_into::<web_sys::HtmlElement>().ok();
    let (mut lo, mut hi) = (0, rows.length());
    while lo < hi {
        let mid = (lo + hi) / 2;
        let row = row_at(mid)?;
        if f64::from(row.offset_top() + row.offset_height()) > scroll_top {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let row = row_at(lo.min(rows.length().checked_sub(1)?))?;
    Some(RowAnchor {
        path: paths.get(idx)?.clone(),
        row: lo.min(rows.length() - 1) as usize,
        below_top: f64::from(row.offset_top()) - scroll_top,
    })
}

/// The file sections' paths, in order.
fn pane_paths(pane: &web_sys::Element) -> Vec<String> {
    let Ok(nodes) = pane.query_selector_all(":scope > [data-diff-file]") else {
        return Vec::new();
    };
    (0..nodes.length())
        .filter_map(|i| nodes.item(i))
        .filter_map(|node| node.dyn_into::<web_sys::Element>().ok())
        .map(|el| el.get_attribute("data-diff-file").unwrap_or_default())
        .collect()
}

/// The saved line's file index and its current top within the pane, `None`
/// when the file or line is no longer rendered (a collapsed file).
fn row_offset(pane: &web_sys::Element, saved: &RowAnchor) -> Option<(usize, f64)> {
    let idx = pane_paths(pane).iter().position(|p| *p == saved.path)?;
    let section = pane.query_selector_all(":scope > [data-diff-file]").ok()?.item(idx as u32)?;
    let rows = section.dyn_into::<web_sys::Element>().ok()?.query_selector_all("[data-line-kind]").ok()?;
    let row = rows.item(saved.row as u32)?.dyn_into::<web_sys::HtmlElement>().ok()?;
    Some((idx, f64::from(row.offset_top())))
}

/// A path's file name and the directory it is in, for the file list.
fn split_path(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some((dir, name)) => (name, dir),
        None => (path, ""),
    }
}

#[component]
pub fn DiffViewer(
    diff: String,
    #[prop(optional)] stat: Option<String>,
    /// Where the reader was in an earlier rendering of this diff. Without it
    /// the place is kept only while this rendering lasts.
    #[prop(optional)]
    memory: Option<StoredValue<DiffViewMemory>>,
    /// The height the file list and the diff share; each scrolls inside it.
    #[prop(default = "max-h-[70vh]")]
    height: &'static str,
) -> impl IntoView {
    let files = parse_diff(&diff);
    let total_additions: usize = files.iter().map(|f| f.additions).sum();
    let total_deletions: usize = files.iter().map(|f| f.deletions).sum();
    let file_count = files.len();

    if file_count == 0 {
        return view! {
            <div class="diff-viewer">
                <div class="flex flex-col items-center justify-center py-12 text-center">
                    <svg class="w-12 h-12 text-white/10 mb-4" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                        <path stroke-linecap="round" stroke-linejoin="round" stroke-width="1.5" d="M9 12h6m-6 4h6m2 5H7a2 2 0 01-2-2V5a2 2 0 012-2h5.586a1 1 0 01.707.293l5.414 5.414a1 1 0 01.293.707V19a2 2 0 01-2 2z" />
                    </svg>
                    <p class="text-white/40 text-sm">"No changes detected"</p>
                    <p class="text-white/20 text-xs mt-1">"The working directory matches the last commit"</p>
                </div>
            </div>
        }.into_any();
    }

    let memory = memory.unwrap_or_else(|| StoredValue::new(DiffViewMemory::default()));
    let paths = StoredValue::new(files.iter().map(|f| f.path.clone()).collect::<Vec<_>>());

    // How the reader sized the viewer and whether it wraps. The signals drive
    // this rendering; the memory keeps the choice across a refresh.
    let layout = memory.with_value(|m| m.layout);
    let maximized = RwSignal::new(layout.maximized);
    let height_step = RwSignal::new(layout.height_step.clamp(-1, 1));
    let wrap = RwSignal::new(layout.wrap);

    let default_collapsed = read_default_collapsed();
    let file_signals: Vec<RwSignal<bool>> = files
        .iter()
        .map(|f| {
            let remembered = memory.with_value(|m| m.collapsed.get(&f.path).copied());
            RwSignal::new(remembered.unwrap_or(default_collapsed))
        })
        .collect();
    // A file the reader opens or closes stays that way across a refresh.
    for (file, collapsed) in files.iter().zip(&file_signals) {
        let path = file.path.clone();
        let collapsed = *collapsed;
        Effect::new(move |previous: Option<bool>| {
            let now = collapsed.get();
            if previous.is_some() {
                memory.try_update_value(|m| m.collapsed.insert(path.clone(), now));
            }
            now
        });
    }

    let signals_for_collapse = file_signals.clone();
    let collapse_all = move |_| {
        for s in &signals_for_collapse { s.set(true); }
    };
    let signals_for_expand = file_signals.clone();
    let expand_all = move |_| {
        for s in &signals_for_expand { s.set(false); }
    };

    let show_stat = RwSignal::new(false);
    let stat_text = stat.as_ref().map(|s| normalize_stat(s));
    let has_stat = stat_text.as_ref().map(|s| !s.trim().is_empty()).unwrap_or(false);

    // The scrolled pane of file sections, and the file at its top.
    let pane = NodeRef::<leptos::html::Div>::new();
    let current = RwSignal::new(None::<usize>);
    // The file last jumped to or restored, until the reader scrolls elsewhere.
    let chosen = StoredValue::new(None::<usize>);
    // How many changes of size or wrapping are still being laid out and
    // restored; each holds the guard until its own cleanup runs.
    let relayout = StoredValue::new(0_u32);
    // The line the reader was at before the first layout change since they
    // last scrolled. Kept across further changes, so a position a larger pane
    // clamped is still the one restored.
    let row_saved = StoredValue::new(None::<RowAnchor>);
    let on_scroll = move |_| {
        // A layout change clamps the scroll position and fires a scroll; that
        // is not the reader moving, so neither the selection nor the
        // remembered place follows it.
        if relayout.try_get_value().unwrap_or(0) > 0 {
            return;
        }
        row_saved.try_set_value(None);
        let Some(el) = pane.try_get_untracked().flatten() else { return };
        let tops = section_tops(&el);
        let top = f64::from(el.scroll_top());
        let picked = chosen.try_get_value().flatten();
        let idx = current_in_view(&tops, top, f64::from(el.client_height()), f64::from(el.scroll_height()), picked);
        if idx != picked {
            chosen.try_set_value(None);
        }
        current.try_set(idx);
        let anchor = idx.and_then(|idx| paths.try_with_value(|p| anchor_at(p, &tops, idx, top)).flatten());
        memory.try_update_value(|m| m.anchor = anchor);
    };
    // Note the line at the top of the pane; called just before a layout change.
    let save_row = move || {
        if row_saved.try_get_value().flatten().is_some() {
            return;
        }
        let Some(el) = pane.try_get_untracked().flatten() else { return };
        row_saved.try_set_value(top_row(&el));
    };
    // Put the saved line back at the same place below the pane's top. The file
    // stays the selected one even when the browser clamps the scroll.
    let restore_row = move || {
        let Some(el) = pane.try_get_untracked().flatten() else { return false };
        let Some(saved) = row_saved.try_get_value().flatten() else { return false };
        let Some((idx, row_top)) = row_offset(&el, &saved) else { return false };
        el.set_scroll_top((row_top - saved.below_top).round() as i32);
        chosen.try_set_value(Some(idx));
        current.try_set(Some(idx));
        true
    };
    // Back to the remembered reading position: the file and the offset into
    // it. Wrapping and resizing move the sections, so this runs again after
    // each layout change, not only when the viewer first appears.
    let restore_reading = move || {
        let Some(el) = pane.try_get_untracked().flatten() else { return };
        let tops = section_tops(&el);
        let anchor = memory.try_with_value(|m| m.anchor.clone()).flatten();
        let end = f64::from(el.scroll_height());
        let restored = anchor.and_then(|anchor| {
            paths
                .try_with_value(|p| {
                    let idx = p.iter().position(|path| *path == anchor.path)?;
                    Some((idx, restored_scroll_top(&anchor, p, &tops, end)?))
                })
                .flatten()
        });
        if let Some((idx, top)) = restored {
            chosen.try_set_value(Some(idx));
            el.set_scroll_top(top.round() as i32);
        }
        let picked = chosen.try_get_value().flatten();
        let idx = current_in_view(&tops, f64::from(el.scroll_top()), f64::from(el.client_height()), end, picked);
        current.try_set(idx);
    };
    Effect::new(move |_| {
        if pane.get().is_none() {
            return;
        }
        request_animation_frame(restore_reading);
    });
    // Sizing and wrapping are remembered, and a change to them keeps the
    // reader on the same file and offset.
    Effect::new(move |previous: Option<ViewLayout>| {
        let now = ViewLayout {
            maximized: maximized.get(),
            height_step: height_step.get(),
            wrap: wrap.get(),
        };
        memory.try_update_value(|m| m.layout = now);
        if previous.is_some_and(|before| before != now) {
            relayout.try_update_value(|n| *n += 1);
            request_animation_frame(move || {
                if !restore_row() {
                    restore_reading();
                }
                // Two frames: the clamped scroll event is dispatched before
                // the frame's callbacks run, so the guard must outlive them.
                request_animation_frame(move || {
                    relayout.try_update_value(|n| *n = n.saturating_sub(1));
                });
            });
        }
        now
    });
    // Open a file and bring its header to the top of the pane.
    let jump = move |idx: usize, collapsed: RwSignal<bool>| {
        collapsed.set(false);
        row_saved.set_value(None);
        chosen.set_value(Some(idx));
        current.set(Some(idx));
        request_animation_frame(move || {
            let Some(el) = pane.try_get_untracked().flatten() else { return };
            let tops = section_tops(&el);
            if let Some(top) = tops.get(idx) {
                el.set_scroll_top(top.round() as i32);
                let actual_top = f64::from(el.scroll_top());
                let anchor = paths
                    .try_with_value(|p| anchor_at(p, &tops, idx, actual_top))
                    .flatten();
                memory.try_update_value(|m| m.anchor = anchor);
            }
        });
    };

    // Both file lists are keyed by path, each row carrying its own file record
    // and collapse signal.
    let rows: Vec<(usize, DiffFile, RwSignal<bool>)> = files
        .into_iter()
        .zip(file_signals)
        .enumerate()
        .map(|(idx, (file, collapsed))| (idx, file, collapsed))
        .collect();

    let nav = (file_count > 1).then(|| {
        let nav_rows = rows.clone();
        view! {
            <nav
                data-testid="diff-file-nav"
                aria-label="Changed files"
                class="w-56 shrink-0 overflow-y-auto rounded-lg border border-white/[0.06] bg-white/[0.02] p-1"
            >
                <ul class="space-y-0.5">
                    <For
                        each=move || nav_rows.clone()
                        key=|(_, file, _)| file.path.clone()
                        children=move |(idx, file, collapsed)| {
                            let (name, dir) = split_path(&file.path);
                            let (name, dir) = (name.to_string(), dir.to_string());
                            let (adds, dels) = (file.additions, file.deletions);
                            let is_current = move || current.get() == Some(idx);
                            view! {
                                <li>
                                    <button
                                        data-testid="diff-file-nav-item"
                                        data-path=file.path.clone()
                                        aria-current=move || if is_current() { "true" } else { "false" }
                                        title=file.path.clone()
                                        class=move || format!(
                                            "w-full text-left px-2 py-1 rounded transition-colors {}",
                                            if is_current() { "bg-blue-500/15 text-white/90" } else { "text-white/60 hover:bg-white/[0.05] hover:text-white/80" }
                                        )
                                        on:click=move |_| jump(idx, collapsed)
                                    >
                                        <span class="flex items-center gap-2 text-xs">
                                            <span class="font-mono truncate">{name}</span>
                                            <span class="ml-auto shrink-0 text-emerald-400">{"+"}{adds}</span>
                                            <span class="shrink-0 text-red-400">{"-"}{dels}</span>
                                        </span>
                                        {(!dir.is_empty()).then(|| view! {
                                            <span class="block text-[11px] font-mono text-white/30 truncate">{dir}</span>
                                        })}
                                    </button>
                                </li>
                            }
                        }
                    />
                </ul>
            </nav>
        }
    });

    view! {
        // Maximizing is a fixed overlay on this same element, so the file
        // list, the scroll position and the selection stay mounted.
        <div
            data-testid="diff-viewer"
            // Escape leaves the maximized view and nothing more: the Task
            // drawer around it would otherwise close, taking an open
            // confirmation with it.
            on:keydown=move |e: leptos::ev::KeyboardEvent| {
                if e.key() == "Escape" && maximized.get_untracked() {
                    e.stop_propagation();
                    save_row();
                    maximized.set(false);
                }
            }
            class=move || if maximized.get() {
                "diff-viewer fixed inset-4 z-50 flex flex-col gap-3 min-h-0 p-4 rounded-2xl bg-[#0e0e16] border border-white/[0.08] shadow-2xl"
            } else {
                "diff-viewer flex flex-col gap-3 min-h-0"
            }
        >
            // Summary header — compact, with global actions
            <div class="rounded-lg bg-white/[0.03] border border-white/[0.06]">
                <div class="flex items-center gap-3 px-3 py-2 flex-wrap">
                    <span class="text-sm text-white/70 font-medium">
                        {file_count} " file" {if file_count != 1 { "s" } else { "" }} " changed"
                    </span>
                    <span class="text-sm text-emerald-400 font-mono">{"+"}{total_additions}</span>
                    <span class="text-sm text-red-400 font-mono">{"-"}{total_deletions}</span>

                    <div class="ml-auto flex items-center gap-1 flex-wrap">
                        <button
                            class="px-2 py-1 text-xs text-white/60 hover:text-white/90 hover:bg-white/[0.06] rounded transition-colors"
                            on:click=expand_all
                            title="Expand all files"
                        >"Expand all"</button>
                        <button
                            class="px-2 py-1 text-xs text-white/60 hover:text-white/90 hover:bg-white/[0.06] rounded transition-colors"
                            on:click=collapse_all
                            title="Collapse all files"
                        >"Collapse all"</button>
                        <button
                            data-testid="diff-shorter"
                            class="px-2 py-1 text-xs text-white/60 hover:text-white/90 hover:bg-white/[0.06] rounded transition-colors disabled:opacity-30 disabled:hover:bg-transparent"
                            on:click=move |_| { save_row(); height_step.update(|s| *s = (*s - 1).max(-1)) }
                            disabled=move || maximized.get() || height_step.get() == -1
                            title="Show less of the diff at once"
                        >"Shorter"</button>
                        <button
                            data-testid="diff-taller"
                            class="px-2 py-1 text-xs text-white/60 hover:text-white/90 hover:bg-white/[0.06] rounded transition-colors disabled:opacity-30 disabled:hover:bg-transparent"
                            on:click=move |_| { save_row(); height_step.update(|s| *s = (*s + 1).min(1)) }
                            disabled=move || maximized.get() || height_step.get() == 1
                            title="Show more of the diff at once"
                        >"Taller"</button>
                        <button
                            data-testid="diff-maximize"
                            class="px-2 py-1 text-xs text-white/60 hover:text-white/90 hover:bg-white/[0.06] rounded transition-colors"
                            aria-pressed=move || if maximized.get() { "true" } else { "false" }
                            on:click=move |_| { save_row(); maximized.update(|m| *m = !*m) }
                            title="Use the whole window for the diff"
                        >
                            {move || if maximized.get() { "Restore" } else { "Maximize" }}
                        </button>
                        <button
                            data-testid="diff-wrap"
                            class="px-2 py-1 text-xs text-white/60 hover:text-white/90 hover:bg-white/[0.06] rounded transition-colors"
                            aria-pressed=move || if wrap.get() { "true" } else { "false" }
                            on:click=move |_| { save_row(); wrap.update(|w| *w = !*w) }
                            title="Wrap long lines instead of scrolling sideways"
                        >
                            {move || if wrap.get() { "No wrap" } else { "Wrap" }}
                        </button>
                        {has_stat.then(|| view! {
                            <button
                                class="px-2 py-1 text-xs text-white/60 hover:text-white/90 hover:bg-white/[0.06] rounded transition-colors"
                                on:click=move |_| show_stat.update(|v| *v = !*v)
                                title="Toggle diffstat"
                            >
                                {move || if show_stat.get() { "Hide diffstat" } else { "Show diffstat" }}
                            </button>
                        })}
                    </div>
                </div>

                {stat_text.map(|s| view! {
                    <Show when=move || show_stat.get()>
                        <div class="border-t border-white/[0.06] px-3 py-2 overflow-x-auto">
                            <pre class="text-xs font-mono leading-5 text-white/60 m-0 whitespace-pre">
                                {s.clone()}
                            </pre>
                        </div>
                    </Show>
                })}
            </div>

            <div class=move || if maximized.get() {
                "flex flex-1 gap-3 min-h-0".to_string()
            } else {
                format!("flex gap-3 min-h-0 {}", height_class(height_step.get(), height))
            }>
                {nav}

                // File sections. Each header sticks to the top of the pane
                // while its file is read, until the next file's header
                // takes its place.
                <div
                    node_ref=pane
                    on:scroll=on_scroll
                    data-testid="diff-files"
                    class="relative flex-1 min-w-0 overflow-y-auto space-y-3"
                >
                    <For
                        each=move || rows.clone()
                        key=|(_, file, _)| file.path.clone()
                        children=move |(_, file, collapsed)| {
                            let path = file.path.clone();
                            let adds = file.additions;
                            let dels = file.deletions;

                            view! {
                                <div data-testid="diff-file" data-diff-file=path.clone() class="rounded-lg border border-white/[0.06]">
                                    <button
                                        data-testid="diff-file-header"
                                        class="sticky top-0 z-10 w-full flex items-center gap-2 px-3 py-2 rounded-t-lg bg-[#15151e] hover:bg-[#1a1a24] transition-colors text-left"
                                        aria-expanded=move || if collapsed.get() { "false" } else { "true" }
                                        on:click=move |_| collapsed.update(|v| *v = !*v)
                                    >
                                        <span class="text-xs text-white/40">{move || if collapsed.get() { "▶" } else { "▼" }}</span>
                                        <span class="text-sm font-mono text-white/80 truncate">{path.clone()}</span>
                                        <span class="ml-auto flex items-center gap-2 text-xs">
                                            <span class="text-emerald-400">{"+"}{adds}</span>
                                            <span class="text-red-400">{"-"}{dels}</span>
                                        </span>
                                    </button>

                                    <Show when=move || !collapsed.get()>
                                        <div class="overflow-x-auto">
                                            // Unwrapped lines widen the block, so the wrapper scrolls sideways.
                                            <pre
                                                data-testid="diff-lines"
                                                class=move || if wrap.get() {
                                                    "text-xs font-mono leading-5 p-0 m-0 whitespace-pre-wrap break-all"
                                                } else {
                                                    "text-xs font-mono leading-5 p-0 m-0 whitespace-pre min-w-max"
                                                }
                                            >
                                                {file.lines.iter().map(render_line).collect_view()}
                                            </pre>
                                        </div>
                                    </Show>
                                </div>
                            }
                        }
                    />
                </div>
            </div>
        </div>
    }.into_any()
}

#[cfg(test)]
mod single_large_file;

#[cfg(test)]
mod tests {
    use super::{anchor_at, current_file, current_in_view, normalize_stat, parse_diff, restored_scroll_top, split_path, DiffAnchor};

    /// A deterministic patch for large-diff regression: `files` modified files
    /// of `lines` changed lines each, from a fixed-seed generator, so every run
    /// and every machine parses the same bytes. Returns the patch and its
    /// number of added lines.
    pub(super) fn synthetic_patch(files: usize, lines: usize, seed: u64) -> (String, usize) {
        let mut state = seed;
        let mut next = move || {
            // SplitMix64: a fixed, dependency-free generator.
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        let mut patch = String::new();
        let mut additions = 0;
        for file in 0..files {
            let path = format!("synthetic/dir{}/file{file:05}.txt", file % 17);
            patch.push_str(&format!(
                "diff --git a/{path} b/{path}\nindex 1111111..2222222 100644\n--- a/{path}\n+++ b/{path}\n@@ -1,{lines} +1,{lines} @@\n"
            ));
            for line in 0..lines {
                let word = next() % 1000;
                if line % 4 == 0 {
                    patch.push_str(&format!("-old line {line} value {word}\n"));
                    patch.push_str(&format!("+new line {line} value {}\n", word + 1));
                    additions += 1;
                } else {
                    patch.push_str(&format!(" context line {line} value {word}\n"));
                }
            }
        }
        (patch, additions)
    }

    #[test]
    fn a_synthetic_patch_is_the_same_bytes_every_time() {
        let (first, _) = synthetic_patch(3, 12, 7);
        let (second, _) = synthetic_patch(3, 12, 7);
        assert_eq!(first, second);
        assert_ne!(first, synthetic_patch(3, 12, 8).0);
    }

    #[test]
    fn a_synthetic_patch_parses_to_every_file_and_every_added_line() {
        let (patch, additions) = synthetic_patch(40, 60, 42);
        let files = parse_diff(&patch);
        assert_eq!(files.len(), 40);
        assert_eq!(files.iter().map(|f| f.additions).sum::<usize>(), additions);
        assert!(files.iter().all(|f| f.path.starts_with("synthetic/")));
    }

    /// Times the parse of the patch file named by `SLASHIT_MEASURE_PATCH`, for
    /// `scripts/measure-diff-loading.sh`. Without the variable it does nothing.
    #[test]
    #[ignore = "measurement only; run by scripts/measure-diff-loading.sh"]
    fn patch_file_parse_timing() {
        let Ok(path) = std::env::var("SLASHIT_MEASURE_PATCH") else {
            return;
        };
        let patch = std::fs::read_to_string(&path).expect("the measured patch file is readable");
        let started = std::time::Instant::now();
        let files = parse_diff(&patch);
        let elapsed = started.elapsed();
        println!(
            "patch-file bytes={} files={} parse_ms={:.2}",
            patch.len(),
            files.len(),
            elapsed.as_secs_f64() * 1000.0
        );
    }

    /// Times the synthetic large diff's parse on this host. It never runs in CI:
    /// run it with `cargo test -p slashit-frontend large_synthetic_parse_timing -- --ignored --nocapture`.
    #[test]
    #[ignore = "measurement only; run by scripts/measure-diff-loading.sh"]
    fn large_synthetic_parse_timing() {
        let (patch, additions) = synthetic_patch(400, 300, 2026);
        let started = std::time::Instant::now();
        let files = parse_diff(&patch);
        let elapsed = started.elapsed();
        println!(
            "synthetic-large bytes={} files={} additions={} parse_ms={:.2}",
            patch.len(),
            files.len(),
            additions,
            elapsed.as_secs_f64() * 1000.0
        );
        assert_eq!(files.len(), 400);
    }

    fn only_path(raw: &str) -> String {
        let files = parse_diff(raw);
        assert_eq!(
            files.len(),
            1,
            "expected exactly one file: {:?}",
            files.iter().map(|f| &f.path).collect::<Vec<_>>()
        );
        files[0].path.clone()
    }

    #[test]
    fn an_ordinary_modification_is_parsed() {
        // Real `git diff` output (git 2.55.0).
        let raw = "diff --git a/ordinary.txt b/ordinary.txt\nindex a29bdeb..c0d0fb4 100644\n--- a/ordinary.txt\n+++ b/ordinary.txt\n@@ -1 +1,2 @@\n line1\n+line2\n";
        assert_eq!(only_path(raw), "ordinary.txt");
    }

    #[test]
    fn an_added_file_is_parsed_from_the_b_side() {
        let raw = "diff --git a/new_file.txt b/new_file.txt\nnew file mode 100644\nindex 0000000..d5a09df\n--- /dev/null\n+++ b/new_file.txt\n@@ -0,0 +1 @@\n+brand new\n";
        assert_eq!(only_path(raw), "new_file.txt");
    }

    #[test]
    fn a_deleted_file_is_parsed_from_the_a_side() {
        let raw = "diff --git a/to_delete.txt b/to_delete.txt\ndeleted file mode 100644\nindex de98044..0000000\n--- a/to_delete.txt\n+++ /dev/null\n@@ -1,3 +0,0 @@\n-a\n-b\n-c\n";
        assert_eq!(only_path(raw), "to_delete.txt");
    }

    #[test]
    fn a_path_containing_spaces_is_parsed_whole() {
        // Real git also appends a disambiguating trailing tab to `+++`
        // whenever the path contains whitespace; the parser must strip it.
        let raw = "diff --git a/path with spaces.txt b/path with spaces.txt\nnew file mode 100644\nindex 0000000..ce01362\n--- /dev/null\n+++ b/path with spaces.txt\t\n@@ -0,0 +1 @@\n+hello\n";
        assert_eq!(only_path(raw), "path with spaces.txt");
    }

    #[test]
    fn a_path_containing_the_literal_substring_space_b_slash_is_parsed_whole() {
        // The confirmed bug: real `git diff` output for a new file inside a
        // directory literally named `weird b`. The old
        // `line.split(" b/").last()` parser returned "file.txt", silently
        // dropping the `weird b/` prefix.
        let raw = "diff --git a/weird b/file.txt b/weird b/file.txt\nnew file mode 100644\nindex 0000000..a6f054c\n--- /dev/null\n+++ b/weird b/file.txt\t\n@@ -0,0 +1 @@\n+content b\n";
        assert_eq!(only_path(raw), "weird b/file.txt");
    }

    #[test]
    fn a_path_containing_the_literal_substring_space_a_slash_is_parsed_whole() {
        let raw = "diff --git a/weird a/file.txt b/weird a/file.txt\nnew file mode 100644\nindex 0000000..e4542d7\n--- /dev/null\n+++ b/weird a/file.txt\t\n@@ -0,0 +1 @@\n+content a\n";
        assert_eq!(only_path(raw), "weird a/file.txt");
    }

    #[test]
    fn a_renamed_file_uses_the_new_path_from_rename_to() {
        let raw = "diff --git a/old name.txt b/new name.txt\nsimilarity index 100%\nrename from old name.txt\nrename to new name.txt\n";
        assert_eq!(only_path(raw), "new name.txt");
    }

    #[test]
    fn a_rename_whose_paths_contain_space_a_slash_and_space_b_slash_uses_rename_to_whole() {
        // The case that actually motivated this unit: a rename from a
        // "weird a" directory into a "weird b" directory, both containing
        // spaces. The old parser's `split(" b/").last()` on the `diff --git`
        // header truncated this to "from weird a file.txt", dropping the
        // `weird b/` destination prefix entirely.
        let raw = "diff --git a/weird a/file.txt b/weird b/from weird a file.txt\nsimilarity index 100%\nrename from weird a/file.txt\nrename to weird b/from weird a file.txt\n";
        assert_eq!(only_path(raw), "weird b/from weird a file.txt");
    }

    #[test]
    fn a_renamed_and_edited_file_still_uses_the_new_path() {
        let raw = "diff --git a/big_orig.txt b/big_renamed.txt\nsimilarity index 95%\nrename from big_orig.txt\nrename to big_renamed.txt\nindex 2cce9ac..a22d2c0 100644\n--- a/big_orig.txt\n+++ b/big_renamed.txt\n@@ -2,7 +2,7 @@ line number 1\n line 2\n-line number 5 old\n+line number 5 MODIFIED\n line 6\n";
        assert_eq!(only_path(raw), "big_renamed.txt");
    }

    #[test]
    fn a_quoted_non_ascii_path_is_unquoted() {
        // core.quotePath (default on) octal-escapes a non-ASCII byte. Real
        // byte sequence git 2.55.0 wrote for "café.txt".
        let raw = "diff --git \"a/caf\\303\\251.txt\" \"b/caf\\303\\251.txt\"\nnew file mode 100644\nindex 0000000..d95f3ad\n--- /dev/null\n+++ \"b/caf\\303\\251.txt\"\n@@ -0,0 +1 @@\n+content\n";
        assert_eq!(only_path(raw), "café.txt");
    }

    #[test]
    fn a_quoted_path_with_gits_own_disambiguating_trailing_tab_is_still_unquoted() {
        // git appends a trailing tab to `---`/`+++` whenever the path
        // contains whitespace, including when the path is also C-quoted for
        // a non-ASCII byte. Real byte-for-byte output from git 2.55.0 for a
        // modified file named "notes café final.txt".
        let raw = "diff --git \"a/notes caf\\303\\251 final.txt\" \"b/notes caf\\303\\251 final.txt\"\nindex 626799f..8c1384d 100644\n--- \"a/notes caf\\303\\251 final.txt\"\t\n+++ \"b/notes caf\\303\\251 final.txt\"\t\n@@ -1 +1 @@\n-v1\n+v2\n";
        assert_eq!(only_path(raw), "notes café final.txt");
    }

    #[test]
    fn an_out_of_range_octal_escape_does_not_panic() {
        // Deliberately crafted, not real git output (a byte only has 256
        // values, so real git never emits above `\377`): the property under
        // test is "does not crash", not a specific decode.
        let raw = "diff --git \"a/x\\777y\" \"b/x\\777y\"\nnew file mode 100644\n";
        let files = parse_diff(raw);
        assert_eq!(files.len(), 1, "must still produce one file, not panic");
    }

    #[test]
    fn a_binary_new_file_whose_path_contains_space_b_slash_has_no_plus_plus_plus_line_and_still_parses() {
        // Real `git diff` output for a new binary file: no `+++`/`---`
        // line at all, exercising the `diff --git` line's own equal-halves
        // fallback rather than the `+++` priority path above.
        let raw = "diff --git a/weird b/bin.dat b/weird b/bin.dat\nnew file mode 100644\nindex 0000000..0f49c4a\nBinary files /dev/null and b/weird b/bin.dat differ\n";
        assert_eq!(only_path(raw), "weird b/bin.dat");
    }

    #[test]
    fn a_mode_only_change_has_no_hunk_and_still_parses() {
        // Real `git diff` output for a chmod with no content change: no
        // hunk, no `+++`/`---` line either.
        let raw = "diff --git a/ordinary.txt b/ordinary.txt\nold mode 100644\nnew mode 100755\n";
        assert_eq!(only_path(raw), "ordinary.txt");
    }

    #[test]
    fn a_quoted_embedded_newline_path_is_unquoted_without_breaking_file_counting() {
        // core.quotePath always C-quotes a control byte, named-escaped
        // (`\n`), regardless of core.quotePath's own setting. A path
        // containing a raw newline byte (legal in a Linux filename) must
        // not be mistaken for a second file's header.
        let raw = "diff --git \"a/evil\\n+FAKE.txt\" \"b/evil\\n+FAKE.txt\"\nnew file mode 100644\nindex 0000000..637f034\n--- /dev/null\n+++ \"b/evil\\n+FAKE.txt\"\n@@ -0,0 +1 @@\n+content\n";
        let files = parse_diff(raw);
        assert_eq!(
            files.len(),
            1,
            "the quoted header must not be mistaken for two files"
        );
        assert_eq!(files[0].path, "evil\n+FAKE.txt");
    }

    #[test]
    fn multiple_files_in_one_patch_are_each_counted_and_pathed_correctly() {
        let raw = "diff --git a/one.txt b/one.txt\nindex 1..2 100644\n--- a/one.txt\n+++ b/one.txt\n@@ -1 +1 @@\n-a\n+b\ndiff --git a/two.txt b/two.txt\nnew file mode 100644\nindex 0..3 100644\n--- /dev/null\n+++ b/two.txt\n@@ -0,0 +1 @@\n+c\n";
        let files = parse_diff(raw);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "one.txt");
        assert_eq!(files[1].path, "two.txt");
    }

    #[test]
    fn content_lines_that_look_like_patch_headers_are_not_misclassified() {
        // An added/removed line whose own text happens to start with
        // "diff --git", "+++ " or "rename to " must stay inside its file's
        // block, counted as content, not treated as a new file or as
        // metadata that overrides the real header's path.
        let raw = "diff --git a/one.txt b/one.txt\nindex 1..2 100644\n--- a/one.txt\n+++ b/one.txt\n@@ -1,2 +1,3 @@\n line1\n+diff --git a/fake.txt b/fake.txt\n+rename to nope.txt\n";
        let files = parse_diff(raw);
        assert_eq!(files.len(), 1, "content lines must not start new blocks");
        assert_eq!(files[0].path, "one.txt");
        assert_eq!(files[0].additions, 2);
    }

    #[test]
    fn preserves_already_multiline_stat() {
        let input = "a.txt | 5 ++---\nb.txt | 2 +-\n 2 files changed, 4 insertions(+), 3 deletions(-)\n";
        assert_eq!(normalize_stat(input), input);
    }

    #[test]
    fn splits_single_line_stat_into_one_entry_per_file() {
        let input = "src-tauri/locales/de.json | 5 ++- src-tauri/locales/en.json | 5 ++- src-tauri/src/tray.rs | 73 ++++++++-- 10 files changed, 86 insertions(+), 72 deletions(-)";
        let out = normalize_stat(input);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 4, "got: {:?}", lines);
        assert_eq!(lines[0], "src-tauri/locales/de.json | 5 ++-");
        assert_eq!(lines[1], "src-tauri/locales/en.json | 5 ++-");
        assert_eq!(lines[2], "src-tauri/src/tray.rs | 73 ++++++++--");
        assert_eq!(lines[3], "10 files changed, 86 insertions(+), 72 deletions(-)");
    }

    #[test]
    fn does_not_split_inside_a_filename_with_plus_or_dash() {
        let input = "a+b.txt | 3 ++- c-d.txt | 1 +";
        let out = normalize_stat(input);
        assert_eq!(out.lines().count(), 2);
        assert!(out.contains("a+b.txt"));
        assert!(out.contains("c-d.txt"));
    }

    fn paths(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn the_current_file_is_the_last_one_whose_header_has_reached_the_top() {
        let tops = [0.0, 400.0, 900.0];
        assert_eq!(current_file(&tops, 0.0), Some(0));
        assert_eq!(current_file(&tops, 398.0), Some(0));
        // A header a rounding pixel short of the top already counts.
        assert_eq!(current_file(&tops, 399.5), Some(1));
        // Jumping to a file scrolls its header to the top: that file is current.
        assert_eq!(current_file(&tops, 400.0), Some(1));
        assert_eq!(current_file(&tops, 2000.0), Some(2));
        assert_eq!(current_file(&[], 10.0), None);
    }

    #[test]
    fn a_place_in_the_diff_is_kept_as_a_file_and_an_offset_into_it() {
        let names = paths(&["a.rs", "b.rs", "c.rs"]);
        let anchor = anchor_at(&names, &[0.0, 400.0, 900.0], 1, 650.0);
        assert_eq!(anchor, Some(DiffAnchor { path: "b.rs".into(), offset: 250.0 }));
    }

    #[test]
    fn a_refresh_that_grows_an_earlier_file_keeps_the_reader_in_the_same_file() {
        let names = paths(&["a.rs", "b.rs", "c.rs"]);
        let anchor = anchor_at(&names, &[0.0, 400.0, 900.0], 1, 650.0).unwrap();
        // After the refresh `a.rs` holds 300px more: the pixel position moved,
        // the place in `b.rs` did not.
        let top = restored_scroll_top(&anchor, &names, &[0.0, 700.0, 1200.0], 2000.0);
        assert_eq!(top, Some(950.0));
    }

    #[test]
    fn a_refresh_that_shrinks_the_file_keeps_the_offset_inside_it() {
        let names = paths(&["a.rs", "b.rs"]);
        let anchor = DiffAnchor { path: "a.rs".into(), offset: 600.0 };
        let tops = [0.0, 200.0];
        let top = restored_scroll_top(&anchor, &names, &tops, 800.0);
        // Stops short of the next section, so it is not selected instead.
        assert_eq!(top, Some(198.0));
        assert_eq!(current_file(&tops, 198.0), Some(0));
        // The last file ends where the pane does.
        let last = DiffAnchor { path: "b.rs".into(), offset: 5000.0 };
        assert_eq!(restored_scroll_top(&last, &names, &[0.0, 200.0], 800.0), Some(799.0));
    }

    #[test]
    fn a_restored_place_at_the_edge_of_a_file_keeps_that_file_current() {
        let names = paths(&["a.rs", "b.rs"]);
        let tops = [0.0, 200.0];
        for offset in [0.0, 199.0, 200.0, 600.0] {
            let anchor = DiffAnchor { path: "a.rs".into(), offset };
            let top = restored_scroll_top(&anchor, &names, &tops, 800.0).unwrap();
            assert_eq!(current_file(&tops, top), Some(0), "offset {offset} selected the next file");
        }
    }

    #[test]
    fn a_pane_at_its_bottom_reads_its_last_file_even_when_that_file_is_short() {
        // Sections at 0 and 1200 in a 600px pane scrolling to 1300px: the
        // second file cannot reach the top, so the bottom names it.
        let tops = [0.0, 1200.0];
        assert_eq!(current_in_view(&tops, 700.0, 600.0, 1300.0, None), Some(1));
        assert_eq!(current_in_view(&tops, 500.0, 600.0, 1300.0, None), Some(0));
        // A pane that does not scroll reads from the top, not the bottom.
        assert_eq!(current_in_view(&[0.0], 0.0, 600.0, 600.0, None), Some(0));
        assert_eq!(current_in_view(&[], 0.0, 600.0, 1300.0, None), None);
    }

    #[test]
    fn a_chosen_file_that_cannot_reach_the_top_stays_current_at_the_bottom() {
        // A 600px pane scrolling to 1300px: choosing b.rs asks for 1200 and
        // the browser stops at 700, the bottom.
        let tops = [0.0, 1200.0, 1250.0];
        assert_eq!(current_in_view(&tops, 700.0, 600.0, 1300.0, Some(1)), Some(1));
        // Scrolled to the bottom without a choice, the last file is read.
        assert_eq!(current_in_view(&tops, 700.0, 600.0, 1300.0, None), Some(2));
        // A chosen file whose header the reader has scrolled past is not kept.
        assert_eq!(current_in_view(&tops, 700.0, 600.0, 1300.0, Some(0)), Some(2));
        // Away from the bottom, the header position decides, whatever was chosen.
        assert_eq!(current_in_view(&tops, 500.0, 600.0, 1300.0, Some(1)), Some(0));
        // A choice beyond the files does not panic.
        assert_eq!(current_in_view(&tops, 700.0, 600.0, 1300.0, Some(9)), Some(2));
    }

    #[test]
    fn selecting_a_file_at_the_scroll_limit_saves_it_as_the_refresh_anchor() {
        let names = paths(&["a.rs", "b.rs"]);
        let anchor = anchor_at(&names, &[0.0, 1200.0], 1, 700.0).unwrap();
        assert_eq!(anchor.path, "b.rs");
        assert_eq!(anchor.offset, 0.0);
    }

    #[test]
    fn a_file_no_longer_in_the_diff_restores_nothing() {
        let anchor = DiffAnchor { path: "gone.rs".into(), offset: 10.0 };
        assert_eq!(restored_scroll_top(&anchor, &paths(&["a.rs"]), &[0.0], 100.0), None);
    }

    #[test]
    fn the_file_list_names_a_file_and_its_directory() {
        assert_eq!(split_path("src/components/diff_viewer.rs"), ("diff_viewer.rs", "src/components"));
        assert_eq!(split_path("README.md"), ("README.md", ""));
    }

    fn spans(old: &str, new: &str) -> (Vec<std::ops::Range<usize>>, Vec<std::ops::Range<usize>>) {
        super::changed_spans(old, new, &mut super::PATCH_TOKEN_BUDGET.clone())
    }

    fn body_lines(raw: &str) -> Vec<super::DiffLine> {
        let files = parse_diff(raw);
        assert_eq!(files.len(), 1);
        files.into_iter().next().unwrap().lines
    }

    #[test]
    fn each_side_of_a_hunk_is_numbered_from_its_own_start() {
        // Real `git diff` shape: `-old line` is old line 11 only, the two
        // additions are new lines 11 and 12, and context carries both.
        let raw = "diff --git a/f.rs b/f.rs\nindex 1..2 100644\n--- a/f.rs\n+++ b/f.rs\n@@ -10,3 +10,4 @@ fn x()\n keep\n-old line\n+new line\n+added\n keep two\n";
        let numbered: Vec<_> = body_lines(raw)
            .iter()
            .filter(|l| matches!(l.kind, super::LineKind::Context | super::LineKind::Addition | super::LineKind::Deletion))
            .map(|l| (l.kind.name(), l.old_no, l.new_no))
            .collect();
        assert_eq!(
            numbered,
            vec![
                ("context", Some(10), Some(10)),
                ("deletion", Some(11), None),
                ("addition", None, Some(11)),
                ("addition", None, Some(12)),
                ("context", Some(12), Some(13)),
            ]
        );
    }

    #[test]
    fn a_removed_line_that_reads_like_a_file_header_is_still_a_deletion_inside_a_hunk() {
        // Removing the line `-- note` shows as `--- note`, inside the hunk.
        let raw = "diff --git a/n.txt b/n.txt\nindex 1..2 100644\n--- a/n.txt\n+++ b/n.txt\n@@ -1,2 +1 @@\n--- note\n keep\n";
        let files = parse_diff(raw);
        assert_eq!(files[0].deletions, 1);
        assert_eq!(files[0].additions, 0);
        let deleted = files[0].lines.iter().find(|l| l.kind == super::LineKind::Deletion).unwrap();
        assert_eq!(deleted.text, "-- note");
        assert_eq!(deleted.old_no, Some(1));
    }

    #[test]
    fn the_no_newline_marker_has_no_line_numbers() {
        let raw = "diff --git a/n.txt b/n.txt\nindex 1..2 100644\n--- a/n.txt\n+++ b/n.txt\n@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+a\n";
        let lines = body_lines(raw);
        let note = lines.iter().find(|l| l.kind == super::LineKind::Note && l.text.starts_with('\\')).unwrap();
        assert_eq!((note.old_no, note.new_no), (None, None));
    }

    #[test]
    fn a_hunk_header_gives_both_starts_and_nothing_else() {
        assert_eq!(super::parse_hunk_start("@@ -0,0 +1 @@"), Some((0, 1)));
        assert_eq!(super::parse_hunk_start("@@ -120,7 +131,9 @@ fn main()"), Some((120, 131)));
        assert_eq!(super::parse_hunk_start("@@ nonsense"), None);
    }

    #[test]
    fn a_paired_deletion_and_addition_mark_only_the_text_that_differs() {
        let raw = "diff --git a/f.txt b/f.txt\nindex 1..2 100644\n--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n-alpha beta\n+alpha gamma\n";
        let lines = body_lines(raw);
        let removed = lines.iter().find(|l| l.kind == super::LineKind::Deletion).unwrap();
        let added = lines.iter().find(|l| l.kind == super::LineKind::Addition).unwrap();
        assert_eq!(marked(&removed.text, &removed.changed), vec!["beta"]);
        assert_eq!(marked(&added.text, &added.changed), vec!["gamma"]);
    }

    /// The marked pieces of `text`, in order.
    fn marked(text: &str, changed: &[std::ops::Range<usize>]) -> Vec<String> {
        super::segments(text, changed)
            .into_iter()
            .filter(|(_, changed)| *changed)
            .map(|(piece, _)| piece)
            .collect()
    }

    #[test]
    fn several_disjoint_edits_are_each_marked_and_the_text_between_them_is_not() {
        let raw = "diff --git a/f.txt b/f.txt\nindex 1..2 100644\n--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n-alpha keep beta keep gamma\n+ONE keep TWO keep three\n";
        let lines = body_lines(raw);
        let removed = lines.iter().find(|l| l.kind == super::LineKind::Deletion).unwrap();
        let added = lines.iter().find(|l| l.kind == super::LineKind::Addition).unwrap();
        assert_eq!(marked(&removed.text, &removed.changed), vec!["alpha", "beta", "gamma"]);
        assert_eq!(marked(&added.text, &added.changed), vec!["ONE", "TWO", "three"]);
        let plain: String = super::segments(&removed.text, &removed.changed)
            .into_iter()
            .filter(|(_, changed)| !*changed)
            .map(|(piece, _)| piece)
            .collect();
        assert_eq!(plain, " keep  keep ", "unchanged text stays unmarked, between and around the edits");
    }

    #[test]
    fn an_edit_inside_a_word_marks_the_word_and_a_number_change_marks_the_number() {
        let (old, new) = spans("let x = 1;", "let x = 22;");
        assert_eq!((old, new), (vec![8..9], vec![8..10]));
        // Words are whole tokens: a change inside `count` marks `count`.
        let (old, _) = spans("count = 1 + 2", "counts = 1 + 2");
        assert_eq!(old, vec![0..5]);
    }

    #[test]
    fn a_line_changed_throughout_or_only_by_insertion_is_marked_correctly() {
        let (old, new) = spans("abc", "xyz");
        assert!(old.is_empty() && new.is_empty(), "a wholly changed line is not highlighted");
        let (old, new) = spans("a", "a b");
        assert!(old.is_empty(), "nothing removed from the old side");
        assert_eq!(new, vec![1..3]);
    }

    #[test]
    fn a_very_long_pair_falls_back_to_one_span_without_building_a_large_table() {
        let old: String = (0..2000).map(|i| format!("w{i} ")).collect();
        let new = format!("{old}tail");
        let (old_spans, new_spans) = spans(&old, &new);
        assert!(old_spans.is_empty());
        assert_eq!(new_spans, vec![old.len()..new.len()]);
    }

    #[test]
    fn a_pair_that_differs_throughout_is_not_marked_and_unpaired_lines_are_not_marked() {
        let raw = "diff --git a/f.txt b/f.txt\nindex 1..2 100644\n--- a/f.txt\n+++ b/f.txt\n@@ -1,2 +1 @@\n-abc\n-second\n+xyz\n";
        let lines = body_lines(raw);
        let removed: Vec<_> = lines.iter().filter(|l| l.kind == super::LineKind::Deletion).collect();
        let added = lines.iter().find(|l| l.kind == super::LineKind::Addition).unwrap();
        assert!(removed[0].changed.is_empty(), "a wholly changed line is not highlighted");
        assert!(added.changed.is_empty());
        assert!(removed[1].changed.is_empty(), "a deletion with no addition to pair with is not highlighted");
    }

    fn pair_marks(raw: &str) -> Vec<(&'static str, Vec<String>)> {
        body_lines(raw)
            .iter()
            .filter(|l| matches!(l.kind, super::LineKind::Addition | super::LineKind::Deletion))
            .map(|l| (l.kind.name(), marked(&l.text, &l.changed)))
            .collect()
    }

    #[test]
    fn a_no_newline_note_does_not_break_replacement_pairing() {
        let raw = "diff --git a/f.txt b/f.txt\nindex 1..2 100644\n--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n-alpha beta\n\\ No newline at end of file\n+alpha gamma\n";
        assert_eq!(
            pair_marks(raw),
            vec![("deletion", vec!["beta".to_string()]), ("addition", vec!["gamma".to_string()])]
        );
        let lines = body_lines(raw);
        assert_eq!(lines.iter().filter(|l| l.kind == super::LineKind::Note && l.text.starts_with('\\')).count(), 1);
    }

    #[test]
    fn a_context_line_still_ends_a_replacement_run() {
        let raw = "diff --git a/f.txt b/f.txt\nindex 1..2 100644\n--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n-alpha beta\n keep\n+alpha gamma\n";
        assert!(pair_marks(raw).iter().all(|(_, m)| m.is_empty()));
    }

    #[test]
    fn unequal_runs_are_not_paired_by_position() {
        // `timeout` moved to the second added line; pairing by index would
        // mark the wrong line against `retries`.
        let raw = "diff --git a/f.rs b/f.rs\nindex 1..2 100644\n--- a/f.rs\n+++ b/f.rs\n@@ -1 +1,2 @@\n-let timeout = 100;\n+let retries = 3;\n+let timeout = 200;\n";
        assert!(pair_marks(raw).iter().all(|(_, m)| m.is_empty()));
    }

    #[test]
    fn equal_runs_pair_each_line_with_its_own_replacement() {
        let raw = "diff --git a/f.rs b/f.rs\nindex 1..2 100644\n--- a/f.rs\n+++ b/f.rs\n@@ -1,2 +1,2 @@\n-a = 1;\n-b = 2;\n+a = 5;\n+b = 6;\n";
        let got: Vec<_> = pair_marks(raw).into_iter().map(|(_, m)| m).collect();
        assert_eq!(got, vec![vec!["1"], vec!["2"], vec!["5"], vec!["6"]]);
    }

    #[test]
    fn exact_comparison_stops_once_the_patch_budget_is_spent() {
        // Two lines of 320 tokens each: about 100_000 cells per pair, so a
        // budget of 150_000 covers the first pair only.
        let line = |tag: &str| (0..80).map(|i| format!("x{i} {tag}{i} ")).collect::<String>();
        let (old, new) = (line("a"), line("b"));
        let mut budget = 150_000;
        let (exact, _) = super::changed_spans(&old, &new, &mut budget);
        let left = budget;
        assert!(left < 150_000, "the exact comparison spent cells");
        assert!(exact.len() > 1, "exact comparison keeps shared words unmarked");
        let (cheap, _) = super::changed_spans(&old, &new, &mut budget);
        assert!(cheap.len() <= 1, "the fallback marks one span");
        assert_eq!(budget, left, "the fallback spends no cells");
    }

    #[test]
    fn changed_text_is_found_on_character_boundaries() {
        // `é` is two bytes: the marked span must start after it, not inside it.
        let (old, new) = spans("é 1 x", "é 2 x");
        assert_eq!((old, new), (vec![3..4], vec![3..4]));
        assert_eq!(marked("é 1 x", &[3..4]), vec!["1"]);
    }

    #[test]
    fn a_changed_range_that_is_not_on_character_boundaries_renders_plainly() {
        assert_eq!(super::segments("é1x", &[1..3]), vec![("é1x".to_string(), false)]);
        assert_eq!(
            super::segments("é1x", &[2..3]),
            vec![("é".to_string(), false), ("1".to_string(), true), ("x".to_string(), false)]
        );
    }

    #[test]
    fn the_viewer_steps_between_shorter_default_and_taller() {
        assert_eq!(super::height_class(-1, "max-h-[70vh]"), "max-h-[35vh]");
        assert_eq!(super::height_class(0, "max-h-[40vh]"), "max-h-[40vh]");
        // Taller is a real change from every caller's default, including the
        // Task drawer's own `calc(100vh-10rem)`.
        for default in ["max-h-[70vh]", "max-h-[40vh]", "max-h-[calc(100vh-10rem)]"] {
            assert_ne!(super::height_class(1, default), default);
            assert_ne!(super::height_class(-1, default), default);
        }
    }

    /// Latency of parsing and pairing a large patch, the work done once per
    /// rendering of the viewer. Measurement only; run with
    /// `cargo test --release -p slashit-frontend large_patch_parse_latency -- --ignored --nocapture`.
    #[test]
    #[ignore = "measurement, not a behavior check"]
    fn large_patch_parse_latency() {
        const FILES: usize = 50;
        const CHANGED_PAIRS: usize = 250;
        const CONTEXT: usize = 250;
        let mut raw = String::new();
        for f in 0..FILES {
            raw.push_str(&format!(
                "diff --git a/src/file_{f}.rs b/src/file_{f}.rs\nindex 1..2 100644\n--- a/src/file_{f}.rs\n+++ b/src/file_{f}.rs\n@@ -1,{n} +1,{n} @@\n",
                n = CHANGED_PAIRS * 2 + CONTEXT
            ));
            for l in 0..CONTEXT {
                raw.push_str(&format!(" context line {l} of file {f}\n"));
            }
            for l in 0..CHANGED_PAIRS {
                raw.push_str(&format!("-let value_{l} = {l} * 2; // before\n+let value_{l} = {l} * 3; // after\n"));
            }
        }
        let runs = 5;
        let mut best = std::time::Duration::MAX;
        let mut lines = 0;
        for _ in 0..runs {
            let started = std::time::Instant::now();
            let files = parse_diff(&raw);
            let elapsed = started.elapsed();
            lines = files.iter().map(|f| f.lines.len()).sum();
            best = best.min(elapsed);
        }
        println!(
            "large patch: {} bytes, {FILES} files, {lines} rendered lines; best parse of {runs} runs: {best:?}",
            raw.len()
        );
    }

    /// First-render parse cost of the worst case the per-pair limit allows:
    /// many replacement pairs of about 399 punctuation tokens each, with the
    /// patch-wide budget in force. Measurement only; run as above.
    #[test]
    #[ignore = "measurement, not a behavior check"]
    fn many_long_pairs_parse_latency() {
        for pairs in [100usize, 1000] {
            let side = |c: &str| format!("{}\n", c.repeat(399));
            let mut raw = format!("diff --git a/p.txt b/p.txt\nindex 1..2 100644\n--- a/p.txt\n+++ b/p.txt\n@@ -1,{pairs} +1,{pairs} @@\n");
            for _ in 0..pairs {
                raw.push_str(&format!("-{}+{}", side(";"), side(",")));
            }
            let started = std::time::Instant::now();
            let files = parse_diff(&raw);
            println!("{pairs} pairs of 399 tokens: {} lines in {:?}", files[0].lines.len(), started.elapsed());
        }
    }
}

/// Modal wrapper for viewing diffs
#[component]
pub fn DiffModal(
    show: RwSignal<bool>,
    diff: Signal<String>,
    stat: Signal<String>,
    title: String,
) -> impl IntoView {
    view! {
        <Show when=move || show.get()>
            {
                let title = title.clone();
                let diff_val = diff.get();
                let stat_val = stat.get();
                view! {
                    <div
                        class="fixed inset-0 z-50 flex items-center justify-center bg-black/60 backdrop-blur-sm"
                        on:click=move |_| show.set(false)
                    >
                        <div
                            class="bg-[#0e0e16] border border-white/[0.08] rounded-2xl w-[90vw] max-w-4xl max-h-[85vh] flex flex-col shadow-2xl"
                            on:click=move |e| e.stop_propagation()
                        >
                            <div class="flex items-center justify-between px-5 py-3 border-b border-white/[0.06]">
                                <h2 class="text-sm font-medium text-white/80">{title.clone()}</h2>
                                <button
                                    class="text-white/40 hover:text-white/80 transition-colors text-lg"
                                    on:click=move |_| show.set(false)
                                >
                                    "×"
                                </button>
                            </div>
                            <div class="min-h-0 overflow-y-auto p-4">
                                <DiffViewer
                                    diff=diff_val
                                    stat=stat_val
                                    height="max-h-[calc(85vh-9rem)]"
                                />
                            </div>
                        </div>
                    </div>
                }
            }
        </Show>
    }
}
