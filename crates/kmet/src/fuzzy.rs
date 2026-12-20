//! Shared fuzzy matching and ranking for interactive widget filters.

use std::ops::Range;

/// Maximum number of characters accepted from an interactive query.
pub(crate) const MAX_QUERY_CHARS: usize = 128;

/// Field weights for semantic ranking.
pub(crate) const WEIGHT_TITLE: i32 = 1000;
pub(crate) const WEIGHT_VALUE: i32 = 850;
pub(crate) const WEIGHT_METADATA: i32 = 500;
pub(crate) const WEIGHT_SEARCH: i32 = 250;

/// A normalized searchable field with a mapping back to original char indices.
#[derive(Clone, Debug, Default)]
pub(crate) struct NormalizedField {
    chars: Vec<char>,
    char_map: Vec<usize>,
    original_len: usize,
}

impl NormalizedField {
    pub(crate) fn new(raw: &str) -> Self {
        let mut chars = Vec::new();
        let mut char_map = Vec::new();
        for (original_index, ch) in raw.chars().enumerate() {
            if ch.is_alphanumeric() {
                for lower in ch.to_lowercase() {
                    chars.push(lower);
                    char_map.push(original_index);
                }
            } else if !chars.is_empty() && chars.last() != Some(&' ') {
                chars.push(' ');
                char_map.push(original_index);
            }
        }
        while chars.last() == Some(&' ') {
            chars.pop();
            char_map.pop();
        }
        Self {
            chars,
            char_map,
            original_len: raw.chars().count(),
        }
    }

    fn original_span(&self, start: usize, end: usize) -> Range<usize> {
        if start >= end || start >= self.char_map.len() {
            return 0..0;
        }
        let end_index = end.min(self.char_map.len()).saturating_sub(1);
        let start_original = self.char_map[start];
        let end_original = self
            .char_map
            .get(end_index)
            .map_or(self.original_len, |index| index.saturating_add(1));
        start_original..end_original.min(self.original_len)
    }

    fn match_term(&self, term: &QueryTerm) -> Option<(i32, Vec<Range<usize>>)> {
        let target = &term.chars;
        if target.is_empty() || self.chars.is_empty() {
            return None;
        }
        if self.chars == *target {
            return Some((1000, vec![self.original_span(0, self.chars.len())]));
        }
        if self.chars.starts_with(target) {
            let extra = self.chars.len().saturating_sub(target.len());
            let penalty = i32::try_from(extra / 4).unwrap_or(100).min(100);
            return Some((900 - penalty, vec![self.original_span(0, target.len())]));
        }
        if let Some((score, start)) = self.find_substring(target) {
            return Some((score, vec![self.original_span(start, start + target.len())]));
        }
        if let Some(positions) = subsequence_positions(&self.chars, target) {
            let first = positions.first().copied().unwrap_or(0);
            let last = positions.last().copied().unwrap_or(first);
            let span = last.saturating_sub(first).saturating_add(1);
            let density = i32::try_from(target.len().saturating_mul(160) / span.max(1))
                .unwrap_or(0)
                .min(160);
            let score = 220 + density;
            return Some((score, self.spans_for_positions(&positions)));
        }
        if let Some((distance, span)) = self.best_typo(target) {
            let length_bonus = i32::try_from(target.len().min(8)).unwrap_or(0) * 5;
            let score = (160 + length_bonus - i32::try_from(distance).unwrap_or(0) * 30).max(50);
            return Some((score, vec![self.original_span(span.start, span.end)]));
        }
        None
    }

    fn find_substring(&self, target: &[char]) -> Option<(i32, usize)> {
        if target.len() > self.chars.len() {
            return None;
        }
        let mut boundary = None;
        let mut plain = None;
        for start in 0..=self.chars.len() - target.len() {
            if self.chars[start..start + target.len()] != *target {
                continue;
            }
            if start > 0 && self.chars[start - 1] == ' ' {
                if boundary.is_none() {
                    boundary = Some(start);
                }
            } else if plain.is_none() {
                plain = Some(start);
            }
        }
        boundary
            .map(|start| (740, start))
            .or_else(|| plain.map(|start| (600, start)))
    }

    fn spans_for_positions(&self, positions: &[usize]) -> Vec<Range<usize>> {
        let mut spans: Vec<Range<usize>> = Vec::new();
        for &position in positions {
            let range = self.original_span(position, position + 1);
            if range.is_empty() {
                continue;
            }
            if let Some(last) = spans.last_mut()
                && range.start <= last.end
            {
                last.end = last.end.max(range.end);
            } else {
                spans.push(range);
            }
        }
        spans
    }

    fn best_typo(&self, target: &[char]) -> Option<(usize, Range<usize>)> {
        if target.len() < 3 {
            return None;
        }
        let max_distance = if target.len() >= 6 { 2 } else { 1 };
        let mut best: Option<(usize, Range<usize>)> = None;
        let mut start = 0;
        while start < self.chars.len() {
            if self.chars[start] == ' ' {
                start += 1;
                continue;
            }
            let end = self.chars[start..]
                .iter()
                .position(|ch| *ch == ' ')
                .map_or(self.chars.len(), |offset| start + offset);
            let word = &self.chars[start..end];
            if let Some(distance) = bounded_levenshtein(target, word, max_distance)
                && distance > 0
                && best
                    .as_ref()
                    .is_none_or(|(best_distance, _)| distance < *best_distance)
            {
                best = Some((distance, start..end));
            }
            start = end.saturating_add(1);
        }
        best
    }
}

fn subsequence_positions(field: &[char], target: &[char]) -> Option<Vec<usize>> {
    let mut positions = Vec::with_capacity(target.len());
    let mut target_index = 0;
    for (index, ch) in field.iter().enumerate() {
        if *ch == target[target_index] {
            positions.push(index);
            target_index += 1;
            if target_index == target.len() {
                return Some(positions);
            }
        }
    }
    None
}

fn bounded_levenshtein(left: &[char], right: &[char], max: usize) -> Option<usize> {
    if left.len().abs_diff(right.len()) > max {
        return None;
    }
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0usize; right.len() + 1];
    for (left_index, left_char) in left.iter().enumerate() {
        current[0] = left_index + 1;
        let mut row_min = current[0];
        for (right_index, right_char) in right.iter().enumerate() {
            let cost = usize::from(left_char != right_char);
            let value = (previous[right_index] + cost)
                .min(current[right_index] + 1)
                .min(previous[right_index + 1] + 1);
            current[right_index + 1] = value;
            row_min = row_min.min(value);
        }
        if row_min > max {
            return None;
        }
        std::mem::swap(&mut previous, &mut current);
    }
    let distance = *previous.last()?;
    (distance <= max).then_some(distance)
}

/// One normalized query token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QueryTerm {
    chars: Vec<char>,
}

/// Parsed fuzzy query with bounded size.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Query {
    pub(crate) terms: Vec<QueryTerm>,
}

impl Query {
    pub(crate) fn parse(raw: &str) -> Self {
        let bounded: String = raw.chars().take(MAX_QUERY_CHARS).collect();
        let normalized = NormalizedField::new(&bounded);
        let mut terms = Vec::new();
        let mut current = Vec::new();
        for ch in normalized.chars {
            if ch == ' ' {
                if !current.is_empty() {
                    terms.push(QueryTerm {
                        chars: std::mem::take(&mut current),
                    });
                }
            } else {
                current.push(ch);
            }
        }
        if !current.is_empty() {
            terms.push(QueryTerm { chars: current });
        }
        Self { terms }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// Score a set of weighted fields. Every query term must match at least one field.
    pub(crate) fn score_fields(&self, fields: &[(i32, &NormalizedField)]) -> Option<i64> {
        if self.terms.is_empty() {
            return Some(0);
        }
        let mut total = 0i64;
        for term in &self.terms {
            let best = fields
                .iter()
                .filter_map(|(weight, field)| {
                    field
                        .match_term(term)
                        .map(|(quality, _)| i64::from(quality) * i64::from(*weight) / 100)
                })
                .max()?;
            total = total.saturating_add(best);
        }
        Some(total)
    }

    /// Return matched character ranges in `raw` for UI highlighting.
    #[allow(dead_code)]
    pub(crate) fn highlight_spans(&self, raw: &str) -> Vec<Range<usize>> {
        if self.terms.is_empty() {
            return Vec::new();
        }
        let field = NormalizedField::new(raw);
        let mut spans = Vec::new();
        for term in &self.terms {
            if let Some((_, term_spans)) = field.match_term(term) {
                for span in term_spans {
                    push_merged_span(&mut spans, span);
                }
            }
        }
        spans.sort_by_key(|span| span.start);
        let mut merged: Vec<Range<usize>> = Vec::new();
        for span in spans {
            if let Some(last) = merged.last_mut()
                && span.start <= last.end
            {
                last.end = last.end.max(span.end);
            } else if !span.is_empty() {
                merged.push(span);
            }
        }
        merged
    }
}

#[allow(dead_code)]
fn push_merged_span(spans: &mut Vec<Range<usize>>, span: Range<usize>) {
    if span.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && span.start <= last.end
    {
        last.end = last.end.max(span.end);
    } else {
        spans.push(span);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(text: &str) -> NormalizedField {
        NormalizedField::new(text)
    }

    fn score(query: &str, fields: &[(i32, &NormalizedField)]) -> Option<i64> {
        Query::parse(query).score_fields(fields)
    }

    #[test]
    fn exact_prefix_boundary_substring_and_subsequence_rank_in_order() {
        let exact = field("sonnet");
        let prefix = field("sonnet-four");
        let boundary = field("claude sonnet");
        let substring = field("xsonnetx");
        let subsequence = field("s-o-n-n-e-t");
        let query = Query::parse("sonnet");
        let scores: Vec<i64> = [&exact, &prefix, &boundary, &substring, &subsequence]
            .into_iter()
            .map(|candidate| query.score_fields(&[(1000, candidate)]).unwrap_or_default())
            .collect();
        assert!(
            scores.windows(2).all(|pair| pair[0] >= pair[1]),
            "{scores:?}"
        );
        assert!(scores[0] > scores[4]);
    }

    #[test]
    fn finds_subsequence_across_punctuation_and_multi_terms_are_and() {
        let label = field("Claude-Sonnet-4");
        assert!(score("clsn", &[(1000, &label)]).is_some());
        assert!(
            Query::parse("claude-4")
                .score_fields(&[(1000, &label)])
                .is_some()
        );
        assert!(
            Query::parse("claude-5")
                .score_fields(&[(1000, &label)])
                .is_none()
        );
        assert!(
            Query::parse("claude sonnet")
                .score_fields(&[(1000, &label)])
                .is_some()
        );
    }

    #[test]
    fn typo_fallback_matches_small_edit_distance() {
        let label = field("claude-sonnet-4");
        let exact = score("claude", &[(1000, &label)]).unwrap_or_default();
        let typo = score("cluade", &[(1000, &label)]).unwrap_or_default();
        assert!(typo > 0);
        assert!(typo < exact);
        assert!(score("zzzzzz", &[(1000, &label)]).is_none());
    }

    #[test]
    fn field_weights_keep_semantic_fields_ahead_of_metadata() {
        let title = field("gpt");
        let metadata = field("model gpt with very long metadata that should not win");
        let title_score = score("gpt", &[(WEIGHT_TITLE, &title)]).unwrap_or_default();
        let metadata_score = score("gpt", &[(WEIGHT_METADATA, &metadata)]).unwrap_or_default();
        assert!(title_score > metadata_score);
        let value_score = score("gpt", &[(WEIGHT_VALUE, &title)]).unwrap_or_default();
        assert!(title_score > value_score);
        let search_score = score("gpt", &[(WEIGHT_SEARCH, &title)]).unwrap_or_default();
        assert!(metadata_score > search_score);
    }

    #[test]
    fn empty_and_punctuation_only_queries_are_empty_and_safe() {
        assert!(Query::parse("").is_empty());
        assert!(Query::parse("   -_/.,:;  ").is_empty());
        assert!(
            Query::parse("--")
                .score_fields(&[(1000, &field("anything"))])
                .is_some()
        );
        let long = format!("a{}", "b".repeat(500));
        let parsed = Query::parse(&long);
        assert_eq!(parsed.terms.len(), 1);
        assert!(parsed.terms[0].chars.len() <= MAX_QUERY_CHARS);
    }

    #[test]
    fn unicode_normalization_is_case_folded_and_preserves_spans() {
        let raw = "Café-Über";
        let field = field(raw);
        assert!(
            Query::parse("CAFÉ")
                .score_fields(&[(1000, &field)])
                .is_some()
        );
        let spans = Query::parse("ÜBER").highlight_spans(raw);
        assert_eq!(spans, vec![5..9]);
        let chars: Vec<char> = raw.chars().collect();
        let highlighted: String = spans
            .iter()
            .flat_map(|span| chars[span.clone()].iter().copied())
            .collect();
        assert_eq!(highlighted, "Über");
    }

    #[test]
    fn highlight_spans_map_back_to_original_char_ranges() {
        let raw = "claude-sonnet-4";
        let spans = Query::parse("sonnet").highlight_spans(raw);
        assert_eq!(spans, vec![7..13]);
        let raw_chars: Vec<char> = raw.chars().collect();
        let text: String = spans
            .iter()
            .flat_map(|span| raw_chars[span.clone()].iter().copied())
            .collect();
        assert_eq!(text, "sonnet");
    }
}
