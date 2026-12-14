//! Indentation-based code folding: finds every foldable indentation block in O(N), tracks
//! which blocks are collapsed, and maps hidden interior lines back to their outermost
//! collapsed header line.

use std::collections::{BTreeMap, HashMap, HashSet};

use bakedit_text::Buffer;

use crate::paint::FoldMark;

/// Files with more lines than this are not scanned for fold ranges.
const MAX_SCAN_LINES: usize = 50_000;

pub(super) struct Folds {
    /// Cache key for `ranges`: `(buffer_version, tab_size)`.
    stamp: Option<(u64, usize)>,
    /// Every foldable indentation block: `start_line -> inclusive end_line` (`end > start`).
    ranges: BTreeMap<usize, usize>,
    /// Currently collapsed block header lines.
    folded: HashSet<usize>,
    /// Every line currently hidden by a collapsed block, mapped to its outermost collapsed
    /// header line.
    hidden: HashMap<usize, usize>,
}

impl Folds {
    pub fn new() -> Folds {
        Folds {
            stamp: None,
            ranges: BTreeMap::new(),
            folded: HashSet::new(),
            hidden: HashMap::new(),
        }
    }

    /// True if any fold is currently collapsed (so scrolling must skip hidden lines).
    pub fn any_collapsed(&self) -> bool {
        !self.hidden.is_empty()
    }

    /// Re-scan foldable indentation blocks if the buffer or tab size changed.
    pub fn refresh(&mut self, buffer: &Buffer, tab_size: usize) {
        let tab = tab_size.max(1);
        let stamp = (buffer.version(), tab);
        if self.stamp == Some(stamp) {
            return;
        }
        self.stamp = Some(stamp);
        self.ranges = scan_indent_folds(buffer, tab);
        self.folded.retain(|start| self.ranges.contains_key(start));
        self.rebuild_hidden();
    }

    /// Gutter chevron for `line`, if it starts a foldable indentation block.
    pub fn mark(&self, line: usize) -> Option<FoldMark> {
        if !self.ranges.contains_key(&line) {
            return None;
        }
        if self.folded.contains(&line) {
            Some(FoldMark::Collapsed)
        } else {
            Some(FoldMark::Expanded)
        }
    }

    /// True if `line` starts a foldable block.
    pub fn is_foldable(&self, line: usize) -> bool {
        self.ranges.contains_key(&line)
    }

    /// Number of hidden lines if `line` is currently collapsed, else `None`.
    pub fn folded_count(&self, line: usize) -> Option<usize> {
        if !self.folded.contains(&line) {
            return None;
        }
        self.ranges.get(&line).map(|&end| end.saturating_sub(line))
    }

    /// True if `line` is currently hidden inside a collapsed fold.
    pub fn is_hidden(&self, line: usize) -> bool {
        self.hidden.contains_key(&line)
    }

    /// For a hidden line, return the collapsed header line that owns it; otherwise `line`.
    pub fn anchor_for(&self, line: usize) -> usize {
        self.hidden.get(&line).copied().unwrap_or(line)
    }

    /// Toggle folding on `line` if it starts a foldable block. Returns `true` if toggled.
    pub fn toggle(&mut self, line: usize) -> bool {
        if !self.ranges.contains_key(&line) {
            return false;
        }
        if !self.folded.remove(&line) {
            self.folded.insert(line);
        }
        self.rebuild_hidden();
        true
    }

    /// Collapse the foldable block at `line`, or the innermost foldable block enclosing `line`.
    /// Returns the header line that was collapsed (so the caller can move the cursor there).
    pub fn fold_at_or_enclosing(&mut self, line: usize) -> Option<usize> {
        let target = if self.ranges.contains_key(&line) && !self.folded.contains(&line) {
            Some(line)
        } else {
            self.ranges
                .iter()
                .filter(|(&start, &end)| start <= line && line <= end && !self.folded.contains(&start))
                .map(|(&start, _)| start)
                .next_back()
        }?;
        self.folded.insert(target);
        self.rebuild_hidden();
        Some(target)
    }

    /// Unfold the collapsed block at `line`, or any collapsed block containing `line`.
    pub fn unfold_at_or_containing(&mut self, line: usize) -> bool {
        if self.folded.remove(&line) {
            self.rebuild_hidden();
            return true;
        }
        self.unfold_containing(line)
    }

    /// Toggle the block at `line` if foldable, else fold the innermost enclosing block.
    /// Returns the affected header line if state changed.
    pub fn toggle_at_or_enclosing(&mut self, line: usize) -> Option<usize> {
        if self.ranges.contains_key(&line) {
            self.toggle(line);
            return Some(line);
        }
        self.fold_at_or_enclosing(line)
    }

    /// Collapse all foldable blocks in the buffer.
    pub fn fold_all(&mut self) {
        self.folded = self.ranges.keys().copied().collect();
        self.rebuild_hidden();
    }

    /// Expand all collapsed blocks in the buffer.
    pub fn unfold_all(&mut self) {
        if self.folded.is_empty() {
            return;
        }
        self.folded.clear();
        self.hidden.clear();
    }

    /// Expand every collapsed block that hides `target_line` (e.g. when jumping to a find
    /// match or go-to-line inside a folded block). Returns `true` if any block was expanded.
    pub fn unfold_containing(&mut self, target_line: usize) -> bool {
        let to_open: Vec<usize> = self
            .folded
            .iter()
            .copied()
            .filter(|&start| self.ranges.get(&start).is_some_and(|&end| target_line > start && target_line <= end))
            .collect();
        if to_open.is_empty() {
            return false;
        }
        for start in to_open {
            self.folded.remove(&start);
        }
        self.rebuild_hidden();
        true
    }

    fn rebuild_hidden(&mut self) {
        self.hidden.clear();
        if self.folded.is_empty() {
            return;
        }
        // Iterate in ascending order so outer collapsed blocks claim nested lines first.
        let mut sorted: Vec<usize> = self.folded.iter().copied().collect();
        sorted.sort_unstable();
        for start in sorted {
            if self.hidden.contains_key(&start) {
                continue;
            }
            if let Some(&end) = self.ranges.get(&start) {
                for l in (start + 1)..=end {
                    self.hidden.insert(l, start);
                }
            }
        }
    }
}

/// Compute leading indentation in display columns, or `None` for blank/whitespace-only lines.
fn indent_cols(line: &str, tab_size: usize) -> Option<usize> {
    let mut col = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => col += 1,
            b'\t' => col += tab_size - (col % tab_size),
            _ => return Some(col),
        }
    }
    None
}

/// Single-pass O(N) indentation fold scanner. A non-blank line `start` folds through the
/// last non-blank line before the next non-blank line at indentation `<= indent(start)`.
fn scan_indent_folds(buffer: &Buffer, tab_size: usize) -> BTreeMap<usize, usize> {
    let line_count = buffer.len_lines();
    let mut ranges = BTreeMap::new();
    if line_count > MAX_SCAN_LINES {
        return ranges;
    }
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut last_non_blank: Option<usize> = None;

    for line in 0..line_count {
        let text = buffer.line_text(line);
        let Some(ind) = indent_cols(&text, tab_size) else {
            continue;
        };
        while let Some(&(start, start_ind)) = stack.last() {
            if start_ind >= ind {
                stack.pop();
                if let Some(end) = last_non_blank {
                    if end > start {
                        ranges.insert(start, end);
                    }
                }
            } else {
                break;
            }
        }
        stack.push((line, ind));
        last_non_blank = Some(line);
    }
    if let Some(end) = last_non_blank {
        for (start, _) in stack {
            if end > start {
                ranges.insert(start, end);
            }
        }
    }
    ranges
}
