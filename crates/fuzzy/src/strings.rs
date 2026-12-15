#[cfg(any(test, target_family = "wasm"))]
use crate::batches::{BATCH_SIZE, run_batches};
use crate::{
    CharBag,
    char_bag::simple_lowercase,
    matcher::{MatchCandidate, Matcher},
};
use gpui::BackgroundExecutor;
#[cfg(not(target_family = "wasm"))]
use std::cmp;
use std::{
    borrow::Borrow,
    cmp::Ordering,
    iter,
    ops::Range,
    sync::atomic::{self, AtomicBool},
};
#[cfg(any(test, target_family = "wasm"))]
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct StringMatchCandidate {
    pub id: usize,
    pub string: String,
    pub char_bag: CharBag,
}

impl StringMatchCandidate {
    pub fn new(id: usize, string: &str) -> Self {
        Self {
            id,
            string: string.into(),
            char_bag: string.into(),
        }
    }
}

impl MatchCandidate for &StringMatchCandidate {
    fn has_chars(&self, bag: CharBag) -> bool {
        self.char_bag.is_superset(bag)
    }

    fn candidate_chars(&self) -> impl Iterator<Item = char> {
        self.string.chars()
    }
}

#[derive(Clone, Debug)]
pub struct StringMatch {
    pub candidate_id: usize,
    pub score: f64,
    pub positions: Vec<usize>,
    pub string: String,
}

impl StringMatch {
    pub fn ranges(&self) -> impl '_ + Iterator<Item = Range<usize>> {
        let mut positions = self.positions.iter().peekable();
        iter::from_fn(move || {
            if let Some(start) = positions.next().copied() {
                let Some(char_len) = self.char_len_at_index(start) else {
                    log::error!(
                        "Invariant violation: Index {start} out of range or not on a utf-8 boundary in string {:?}",
                        self.string
                    );
                    return None;
                };
                let mut end = start + char_len;
                while let Some(next_start) = positions.peek() {
                    if end == **next_start {
                        let Some(char_len) = self.char_len_at_index(end) else {
                            log::error!(
                                "Invariant violation: Index {end} out of range or not on a utf-8 boundary in string {:?}",
                                self.string
                            );
                            return None;
                        };
                        end += char_len;
                        positions.next();
                    } else {
                        break;
                    }
                }

                return Some(start..end);
            }
            None
        })
    }

    /// Gets the byte length of the utf-8 character at a byte offset. If the index is out of range
    /// or not on a utf-8 boundary then None is returned.
    fn char_len_at_index(&self, ix: usize) -> Option<usize> {
        self.string
            .get(ix..)
            .and_then(|slice| slice.chars().next().map(|char| char.len_utf8()))
    }
}

impl PartialEq for StringMatch {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for StringMatch {}

impl PartialOrd for StringMatch {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StringMatch {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .partial_cmp(&other.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| self.candidate_id.cmp(&other.candidate_id))
    }
}

/// Matches the candidates in parallel on the background executor.
pub async fn match_strings<T>(
    candidates: &[T],
    query: &str,
    smart_case: bool,
    penalize_length: bool,
    max_results: usize,
    cancel_flag: &AtomicBool,
    executor: BackgroundExecutor,
) -> Vec<StringMatch>
where
    T: Borrow<StringMatchCandidate> + Sync,
{
    // A browser has no `scoped`, and runs background tasks either on web workers or, between
    // frames, on its main thread: batches that own what they match, short enough for a frame (see
    // [`crate::batches`]). Natively, segments borrow the candidates, which batches would copy.
    #[cfg(not(target_family = "wasm"))]
    return match_strings_in_segments(
        candidates,
        query,
        smart_case,
        penalize_length,
        max_results,
        cancel_flag,
        executor,
    )
    .await;
    #[cfg(target_family = "wasm")]
    return match_strings_in_batches(
        candidates,
        query,
        smart_case,
        penalize_length,
        max_results,
        cancel_flag,
        executor,
    )
    .await;
}

/// Natively, one segment of the candidates per thread, under `scoped`: the segments borrow the
/// candidates, where batches would copy them.
#[cfg(not(target_family = "wasm"))]
async fn match_strings_in_segments<T>(
    candidates: &[T],
    query: &str,
    smart_case: bool,
    penalize_length: bool,
    max_results: usize,
    cancel_flag: &AtomicBool,
    executor: BackgroundExecutor,
) -> Vec<StringMatch>
where
    T: Borrow<StringMatchCandidate> + Sync,
{
    if candidates.is_empty() || max_results == 0 {
        return Default::default();
    }

    if query.is_empty() {
        return candidates
            .iter()
            .map(|candidate| StringMatch {
                candidate_id: candidate.borrow().id,
                score: 0.,
                positions: Default::default(),
                string: candidate.borrow().string.clone(),
            })
            .collect();
    }

    let lowercase_query = query.chars().map(simple_lowercase).collect::<Vec<_>>();
    let query = query.chars().collect::<Vec<_>>();

    let lowercase_query = &lowercase_query;
    let query = &query;
    let query_char_bag = CharBag::from(&lowercase_query[..]);

    let num_cpus = executor.num_cpus().min(candidates.len());
    let segment_size = candidates.len().div_ceil(num_cpus);
    let mut segment_results = (0..num_cpus)
        .map(|_| Vec::with_capacity(max_results.min(candidates.len())))
        .collect::<Vec<_>>();

    executor
        .scoped(|scope| {
            for (segment_idx, results) in segment_results.iter_mut().enumerate() {
                let cancel_flag = &cancel_flag;
                scope.spawn(async move {
                    let segment_start = cmp::min(segment_idx * segment_size, candidates.len());
                    let segment_end = cmp::min(segment_start + segment_size, candidates.len());
                    let mut matcher = Matcher::new(
                        query,
                        lowercase_query,
                        query_char_bag,
                        smart_case,
                        penalize_length,
                    );

                    matcher.match_candidates(
                        &[],
                        &[],
                        candidates[segment_start..segment_end]
                            .iter()
                            .map(|c| c.borrow()),
                        results,
                        cancel_flag,
                        |candidate: &&StringMatchCandidate, score, positions| StringMatch {
                            candidate_id: candidate.id,
                            score,
                            positions: positions.clone(),
                            string: candidate.string.to_string(),
                        },
                    );
                });
            }
        })
        .await;

    if cancel_flag.load(atomic::Ordering::Acquire) {
        return Vec::new();
    }

    let mut results = segment_results.into_iter().flatten().collect::<Vec<_>>();
    rank_matches(&mut results, max_results);
    results
}

/// Matches the candidates in batches that run on the background executor (see
/// [`crate::batches`]). A batch owns copies of the candidates it matches.
#[cfg(any(test, target_family = "wasm"))]
async fn match_strings_in_batches<T>(
    candidates: &[T],
    query: &str,
    smart_case: bool,
    penalize_length: bool,
    max_results: usize,
    cancel_flag: &AtomicBool,
    executor: BackgroundExecutor,
) -> Vec<StringMatch>
where
    T: Borrow<StringMatchCandidate> + Sync,
{
    if candidates.is_empty() || max_results == 0 {
        return Default::default();
    }

    if query.is_empty() {
        return candidates
            .iter()
            .map(|candidate| StringMatch {
                candidate_id: candidate.borrow().id,
                score: 0.,
                positions: Default::default(),
                string: candidate.borrow().string.clone(),
            })
            .collect();
    }

    let lowercase_query = query.chars().map(simple_lowercase).collect::<Arc<[char]>>();
    let query = StringQuery {
        query: query.chars().collect(),
        query_char_bag: CharBag::from(&lowercase_query[..]),
        lowercase_query,
        smart_case,
        penalize_length,
        max_results,
    };
    // A batch only copies the candidates that have every character of the query, as the matcher
    // only matches those: a precise query skips most of a long list, which would take longer to
    // copy than to match.
    let batches = candidates
        .chunks(BATCH_SIZE)
        .map(|batch| {
            batch
                .iter()
                .map(Borrow::borrow)
                .filter(|candidate| candidate.char_bag.is_superset(query.query_char_bag))
                .cloned()
                .collect::<Vec<_>>()
        })
        .filter(|batch| !batch.is_empty())
        .map(|batch| string_batch(batch, query.clone()))
        .collect::<Vec<_>>();
    let Some(batch_results) = run_batches(batches, Some(cancel_flag), &executor).await else {
        return Vec::new();
    };

    if cancel_flag.load(atomic::Ordering::Acquire) {
        return Vec::new();
    }

    let mut results = batch_results.into_iter().flatten().collect::<Vec<_>>();
    rank_matches(&mut results, max_results);
    results
}

#[cfg(any(test, target_family = "wasm"))]
/// What each batch of `match_strings` matches against.
#[derive(Clone)]
struct StringQuery {
    query: Arc<[char]>,
    lowercase_query: Arc<[char]>,
    query_char_bag: CharBag,
    smart_case: bool,
    penalize_length: bool,
    max_results: usize,
}

#[cfg(any(test, target_family = "wasm"))]
/// The task of a batch of `match_strings`: a function rather than a closure in its `map`, so
/// that the task's type doesn't depend on the lifetime of the borrowed candidates.
fn string_batch(
    batch: Vec<StringMatchCandidate>,
    query: StringQuery,
) -> impl FnOnce(&AtomicBool) -> Vec<StringMatch> + Send + 'static {
    move |stop| {
        let mut matcher = Matcher::new(
            &query.query,
            &query.lowercase_query,
            query.query_char_bag,
            query.smart_case,
            query.penalize_length,
        );
        let mut results = Vec::new();
        matcher.match_candidates(
            &[],
            &[],
            batch.iter(),
            &mut results,
            stop,
            |candidate: &&StringMatchCandidate, score, positions| StringMatch {
                candidate_id: candidate.id,
                score,
                positions: positions.clone(),
                string: candidate.string.to_string(),
            },
        );
        // The best matches of the search are among the best of each batch.
        rank_matches(&mut results, query.max_results);
        results
    }
}

#[inline(never)]
fn rank_matches(results: &mut Vec<StringMatch>, max_results: usize) {
    gpui_util::truncate_to_bottom_n_sorted_by(results, max_results, &|a, b| b.cmp(a));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn test_batches_match_like_segments(executor: BackgroundExecutor) {
        const WORDS: &[&str] = &[
            "editor", "Backspace", "project", "panel", "café", "Straße", "日本語", "toggle",
            "go", "to", "file", "workspace", "Zed",
        ];
        let candidates = (0..3_700)
            .map(|id| {
                let first = WORDS[id % WORDS.len()];
                let second = WORDS[(id / WORDS.len()) % WORDS.len()];
                StringMatchCandidate::new(id, &format!("{first}: {second} {id}"))
            })
            .collect::<Vec<_>>();
        let cancel_flag = AtomicBool::new(false);
        for query in ["ed", "editor back", "Zed", "café", "traße", "日本", "zzzz", "go to f"] {
            for max_results in [100, 100_000] {
                for smart_case in [false, true] {
                    for penalize_length in [false, true] {
                        let summary = |matches: Vec<StringMatch>| {
                            matches
                                .into_iter()
                                .map(|string_match| {
                                    (
                                        string_match.candidate_id,
                                        string_match.score.to_bits(),
                                        string_match.positions,
                                        string_match.string,
                                    )
                                })
                                .collect::<Vec<_>>()
                        };
                        let expected = summary(
                            match_strings_in_segments(
                                &candidates,
                                query,
                                smart_case,
                                penalize_length,
                                max_results,
                                &cancel_flag,
                                executor.clone(),
                            )
                            .await,
                        );
                        let actual = summary(
                            match_strings_in_batches(
                                &candidates,
                                query,
                                smart_case,
                                penalize_length,
                                max_results,
                                &cancel_flag,
                                executor.clone(),
                            )
                            .await,
                        );
                        assert_eq!(
                            actual, expected,
                            "query {query:?}, {max_results} results, smart case {smart_case}, \
                            length penalty {penalize_length}"
                        );
                    }
                }
            }
        }
    }
}
