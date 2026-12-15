use gpui::BackgroundExecutor;
#[cfg(not(target_family = "wasm"))]
use std::cmp;
use path::{PathStyle, rel_path::RelPath};
use std::{
    cmp::Ordering,
    sync::{
        Arc,
        atomic::{self, AtomicBool},
    },
};

#[cfg(any(test, target_family = "wasm"))]
use crate::batches::{BATCH_SIZE, run_batches};
use crate::{
    CharBag,
    char_bag::simple_lowercase,
    matcher::{MatchCandidate, Matcher},
};

#[derive(Clone, Debug)]
pub struct PathMatchCandidate<'a> {
    pub is_dir: bool,
    pub path: &'a RelPath,
    pub char_bag: CharBag,
}

#[derive(Clone, Debug)]
pub struct PathMatch {
    pub score: f64,
    pub positions: Vec<usize>,
    pub worktree_id: usize,
    pub path: Arc<RelPath>,
    pub path_prefix: Arc<RelPath>,
    pub is_dir: bool,
    /// Number of steps removed from a shared parent with the relative path
    /// Used to order closer paths first in the search list
    pub distance_to_relative_ancestor: usize,
}

pub trait PathMatchCandidateSet<'a>: Send + Sync {
    type Candidates: Iterator<Item = PathMatchCandidate<'a>>;
    fn id(&self) -> usize;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn root_is_file(&self) -> bool;
    fn prefix(&self) -> Arc<RelPath>;
    fn candidates(&'a self, start: usize) -> Self::Candidates;
    fn path_style(&self) -> PathStyle;
}

impl<'a> MatchCandidate for PathMatchCandidate<'a> {
    fn has_chars(&self, bag: CharBag) -> bool {
        self.char_bag.is_superset(bag)
    }

    fn candidate_chars(&self) -> impl Iterator<Item = char> {
        self.path.as_unix_str().chars()
    }
}

impl PartialEq for PathMatch {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for PathMatch {}

impl PartialOrd for PathMatch {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PathMatch {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .partial_cmp(&other.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| self.worktree_id.cmp(&other.worktree_id))
            .then_with(|| {
                other
                    .distance_to_relative_ancestor
                    .cmp(&self.distance_to_relative_ancestor)
            })
            .then_with(|| self.path.cmp(&other.path))
    }
}

pub fn match_fixed_path_set(
    candidates: Vec<PathMatchCandidate>,
    worktree_id: usize,
    worktree_root_name: Option<Arc<RelPath>>,
    query: &str,
    smart_case: bool,
    max_results: usize,
    path_style: PathStyle,
) -> Vec<PathMatch> {
    let lowercase_query = query.chars().map(simple_lowercase).collect::<Vec<_>>();
    let query = query.chars().collect::<Vec<_>>();
    let query_char_bag = CharBag::from(&lowercase_query[..]);

    let mut matcher = Matcher::new(&query, &lowercase_query, query_char_bag, smart_case, true);

    let mut results = Vec::with_capacity(candidates.len());
    let (path_prefix, path_prefix_chars, lowercase_prefix) = match worktree_root_name {
        Some(worktree_root_name) => {
            let mut path_prefix_chars = worktree_root_name
                .display(path_style)
                .chars()
                .collect::<Vec<_>>();
            path_prefix_chars.extend(path_style.primary_separator().chars());
            let lowercase_pfx = path_prefix_chars
                .iter()
                .map(|c| simple_lowercase(*c))
                .collect::<Vec<_>>();

            (worktree_root_name, path_prefix_chars, lowercase_pfx)
        }
        None => (RelPath::empty_arc(), Default::default(), Default::default()),
    };

    matcher.match_candidates(
        &path_prefix_chars,
        &lowercase_prefix,
        candidates.into_iter(),
        &mut results,
        &AtomicBool::new(false),
        |candidate, score, positions| PathMatch {
            score,
            worktree_id,
            positions: positions.clone(),
            is_dir: candidate.is_dir,
            path: candidate.path.into(),
            path_prefix: path_prefix.clone(),
            distance_to_relative_ancestor: usize::MAX,
        },
    );
    gpui_util::truncate_to_bottom_n_sorted_by(&mut results, max_results, &|a, b| b.cmp(a));
    results
}

/// Matches the candidates of every set, in parallel on the background executor. A set must be
/// cheap to clone, as a worktree's snapshot is: in a browser, each batch clones its set.
pub async fn match_path_sets<Set>(
    candidate_sets: &[Set],
    query: &str,
    relative_to: &Option<Arc<RelPath>>,
    smart_case: bool,
    max_results: usize,
    cancel_flag: &AtomicBool,
    executor: BackgroundExecutor,
) -> Vec<PathMatch>
where
    Set: for<'a> PathMatchCandidateSet<'a> + Clone + 'static,
{
    // A browser has no `scoped`, and runs background tasks either on web workers or, between
    // frames, on its main thread: batches that own what they match, short enough for a frame (see
    // [`crate::batches`]). Natively, segments borrow the candidates, which batches would copy.
    #[cfg(not(target_family = "wasm"))]
    return match_path_sets_in_segments(
        candidate_sets,
        query,
        relative_to,
        smart_case,
        max_results,
        cancel_flag,
        executor,
    )
    .await;
    #[cfg(target_family = "wasm")]
    return match_path_sets_in_batches(
        candidate_sets,
        query,
        relative_to,
        smart_case,
        max_results,
        cancel_flag,
        executor,
    )
    .await;
}

/// Natively, one segment of the candidates per thread, under `scoped`: the segments borrow the
/// candidates, where batches would copy them.
#[cfg(not(target_family = "wasm"))]
async fn match_path_sets_in_segments<'a, Set: PathMatchCandidateSet<'a>>(
    candidate_sets: &'a [Set],
    query: &str,
    relative_to: &Option<Arc<RelPath>>,
    smart_case: bool,
    max_results: usize,
    cancel_flag: &AtomicBool,
    executor: BackgroundExecutor,
) -> Vec<PathMatch> {
    let path_count: usize = candidate_sets.iter().map(|s| s.len()).sum();
    if path_count == 0 {
        return Vec::new();
    }

    let path_style = candidate_sets[0].path_style();

    let query = query
        .chars()
        .map(|char| {
            if path_style.is_windows() && char == '\\' {
                '/'
            } else {
                char
            }
        })
        .collect::<Vec<_>>();

    let lowercase_query = query
        .iter()
        .map(|query| simple_lowercase(*query))
        .collect::<Vec<_>>();

    let query = &query;
    let lowercase_query = &lowercase_query;
    let query_char_bag = CharBag::from_iter(lowercase_query.iter().copied());

    let num_cpus = executor.num_cpus().min(path_count);
    let segment_size = path_count.div_ceil(num_cpus);
    let mut segment_results = (0..num_cpus)
        .map(|_| Vec::with_capacity(max_results))
        .collect::<Vec<_>>();

    executor
        .scoped(|scope| {
            for (segment_idx, results) in segment_results.iter_mut().enumerate() {
                scope.spawn(async move {
                    let segment_start = segment_idx * segment_size;
                    let segment_end = segment_start + segment_size;
                    let mut matcher =
                        Matcher::new(query, lowercase_query, query_char_bag, smart_case, true);

                    let mut tree_start = 0;
                    for candidate_set in candidate_sets {
                        if cancel_flag.load(atomic::Ordering::Acquire) {
                            break;
                        }

                        let tree_end = tree_start + candidate_set.len();

                        if tree_start < segment_end && segment_start < tree_end {
                            let start = cmp::max(tree_start, segment_start) - tree_start;
                            let end = cmp::min(tree_end, segment_end) - tree_start;
                            let candidates = candidate_set.candidates(start).take(end - start);

                            let worktree_id = candidate_set.id();
                            let mut prefix = candidate_set
                                .prefix()
                                .as_unix_str()
                                .chars()
                                .collect::<Vec<_>>();
                            if !candidate_set.root_is_file() && !prefix.is_empty() {
                                prefix.push('/');
                            }
                            let lowercase_prefix = prefix
                                .iter()
                                .map(|c| simple_lowercase(*c))
                                .collect::<Vec<_>>();
                            matcher.match_candidates(
                                &prefix,
                                &lowercase_prefix,
                                candidates,
                                results,
                                cancel_flag,
                                |candidate, score, positions| PathMatch {
                                    score,
                                    worktree_id,
                                    positions: positions.clone(),
                                    path: Arc::from(candidate.path),
                                    is_dir: candidate.is_dir,
                                    path_prefix: candidate_set.prefix(),
                                    distance_to_relative_ancestor: relative_to.as_ref().map_or(
                                        usize::MAX,
                                        |relative_to| {
                                            distance_between_paths(
                                                candidate.path,
                                                relative_to.as_ref(),
                                            )
                                        },
                                    ),
                                },
                            );
                        }
                        if tree_end >= segment_end {
                            break;
                        }
                        tree_start = tree_end;
                    }
                })
            }
        })
        .await;

    if cancel_flag.load(atomic::Ordering::Acquire) {
        return Vec::new();
    }

    let mut results = segment_results.into_iter().flatten().collect::<Vec<_>>();
    gpui_util::truncate_to_bottom_n_sorted_by(&mut results, max_results, &|a, b| b.cmp(a));
    results
}

/// Matches the candidates of every set, in batches that run on the background executor (see
/// [`crate::batches`]). A batch gets its own clone of its set: a set must be cheap to clone, as
/// a worktree's snapshot is.
#[cfg(any(test, target_family = "wasm"))]
async fn match_path_sets_in_batches<Set>(
    candidate_sets: &[Set],
    query: &str,
    relative_to: &Option<Arc<RelPath>>,
    smart_case: bool,
    max_results: usize,
    cancel_flag: &AtomicBool,
    executor: BackgroundExecutor,
) -> Vec<PathMatch>
where
    Set: for<'a> PathMatchCandidateSet<'a> + Clone + 'static,
{
    let path_count: usize = candidate_sets.iter().map(|s| s.len()).sum();
    if path_count == 0 {
        return Vec::new();
    }

    let path_style = candidate_sets[0].path_style();

    let query = query
        .chars()
        .map(|char| {
            if path_style.is_windows() && char == '\\' {
                '/'
            } else {
                char
            }
        })
        .collect::<Arc<[char]>>();

    let lowercase_query = query
        .iter()
        .map(|query| simple_lowercase(*query))
        .collect::<Arc<[char]>>();

    let query = PathQuery {
        query_char_bag: CharBag::from_iter(lowercase_query.iter().copied()),
        query,
        lowercase_query,
        smart_case,
        max_results,
        relative_to: relative_to.clone(),
    };
    let batches = candidate_sets
        .iter()
        .flat_map(|set| {
            (0..set.len())
                .step_by(BATCH_SIZE)
                .map(move |start| (set.clone(), start))
        })
        .map(|(set, start)| path_batch(set, start, query.clone()))
        .collect::<Vec<_>>();
    let Some(batch_results) = run_batches(batches, Some(cancel_flag), &executor).await else {
        return Vec::new();
    };

    if cancel_flag.load(atomic::Ordering::Acquire) {
        return Vec::new();
    }

    let mut results = batch_results.into_iter().flatten().collect::<Vec<_>>();
    gpui_util::truncate_to_bottom_n_sorted_by(&mut results, max_results, &|a, b| b.cmp(a));
    results
}

#[cfg(any(test, target_family = "wasm"))]
/// What each batch of `match_path_sets` matches against.
#[derive(Clone)]
struct PathQuery {
    query: Arc<[char]>,
    lowercase_query: Arc<[char]>,
    query_char_bag: CharBag,
    smart_case: bool,
    max_results: usize,
    relative_to: Option<Arc<RelPath>>,
}

#[cfg(any(test, target_family = "wasm"))]
/// The task of a batch of `match_path_sets`: the `BATCH_SIZE` candidates of `set` from `start`.
fn path_batch<Set>(
    set: Set,
    start: usize,
    query: PathQuery,
) -> impl FnOnce(&AtomicBool) -> Vec<PathMatch> + Send + 'static
where
    Set: for<'a> PathMatchCandidateSet<'a> + 'static,
{
    move |stop| {
        let mut matcher = Matcher::new(
            &query.query,
            &query.lowercase_query,
            query.query_char_bag,
            query.smart_case,
            true,
        );
        let worktree_id = set.id();
        let path_prefix = set.prefix();
        let mut prefix = path_prefix.as_unix_str().chars().collect::<Vec<_>>();
        if !set.root_is_file() && !prefix.is_empty() {
            prefix.push('/');
        }
        let lowercase_prefix = prefix
            .iter()
            .map(|c| simple_lowercase(*c))
            .collect::<Vec<_>>();
        let count = (set.len() - start).min(BATCH_SIZE);
        let mut results = Vec::new();
        matcher.match_candidates(
            &prefix,
            &lowercase_prefix,
            set.candidates(start).take(count),
            &mut results,
            stop,
            |candidate, score, positions| PathMatch {
                score,
                worktree_id,
                positions: positions.clone(),
                path: Arc::from(candidate.path),
                is_dir: candidate.is_dir,
                path_prefix: path_prefix.clone(),
                distance_to_relative_ancestor: query.relative_to.as_ref().map_or(
                    usize::MAX,
                    |relative_to| distance_between_paths(candidate.path, relative_to.as_ref()),
                ),
            },
        );
        // The best matches of the search are among the best of each batch.
        gpui_util::truncate_to_bottom_n_sorted_by(&mut results, query.max_results, &|a, b| {
            b.cmp(a)
        });
        results
    }
}

/// Compute the distance from a given path to some other path
/// If there is no shared path, returns usize::MAX
fn distance_between_paths(path: &RelPath, relative_to: &RelPath) -> usize {
    let mut path_components = path.components();
    let mut relative_components = relative_to.components();

    while path_components
        .next()
        .zip(relative_components.next())
        .map(|(path_component, relative_component)| path_component == relative_component)
        .unwrap_or_default()
    {}
    path_components.count() + relative_components.count() + 1
}

#[cfg(test)]
mod tests {
    use path::rel_path::RelPath;

    use super::*;

    #[test]
    fn test_distance_between_paths_empty() {
        distance_between_paths(RelPath::empty(), RelPath::empty());
    }

    #[derive(Clone)]
    struct TestCandidateSet {
        id: usize,
        prefix: Arc<RelPath>,
        candidates: Vec<PathMatchCandidate<'static>>,
    }

    impl<'a> PathMatchCandidateSet<'a> for TestCandidateSet {
        type Candidates = std::iter::Cloned<std::slice::Iter<'a, PathMatchCandidate<'a>>>;

        fn id(&self) -> usize {
            self.id
        }

        fn len(&self) -> usize {
            self.candidates.len()
        }

        fn root_is_file(&self) -> bool {
            false
        }

        fn prefix(&self) -> Arc<RelPath> {
            self.prefix.clone()
        }

        fn candidates(&'a self, start: usize) -> Self::Candidates {
            self.candidates
                .get(start..)
                .unwrap_or_default()
                .iter()
                .cloned()
        }

        fn path_style(&self) -> PathStyle {
            PathStyle::Unix
        }
    }

    #[gpui::test]
    async fn test_batches_match_like_segments(executor: BackgroundExecutor) {
        const DIRS: &[&str] = &["src", "crates/editor/src", "docs/café", "日本/テスト"];
        const FILES: &[&str] = &["main.rs", "lib.rs", "Cargo.toml", "Straße.txt", "editor.rs"];
        let candidate_sets = (0..3)
            .map(|id| TestCandidateSet {
                id,
                prefix: RelPath::from_unix_str(&format!("tree{id}")).unwrap().into(),
                candidates: (0..2_500 + 700 * id)
                    .map(|index| {
                        let dir = DIRS[(index + id) % DIRS.len()];
                        let file = FILES[(index / DIRS.len()) % FILES.len()];
                        let path: &'static str =
                            Box::leak(format!("{dir}/{index:05}_{file}").into_boxed_str());
                        PathMatchCandidate {
                            is_dir: index % 7 == 0,
                            path: RelPath::from_unix_str(path).unwrap(),
                            char_bag: CharBag::from(path),
                        }
                    })
                    .collect(),
            })
            .collect::<Vec<_>>();
        let relative_to = Some(RelPath::from_unix_str("crates/editor/src").unwrap().into());
        let cancel_flag = AtomicBool::new(false);
        for query in ["main", "src lib", "a", "Editor", "café", "traße", "日本", "zzzz", ""] {
            for max_results in [100, 100_000] {
                for smart_case in [false, true] {
                    let summary = |matches: Vec<PathMatch>| {
                        matches
                            .into_iter()
                            .map(|path_match| {
                                (
                                    path_match.score.to_bits(),
                                    path_match.positions,
                                    path_match.worktree_id,
                                    path_match.path,
                                    path_match.path_prefix,
                                    path_match.is_dir,
                                    path_match.distance_to_relative_ancestor,
                                )
                            })
                            .collect::<Vec<_>>()
                    };
                    let expected = summary(
                        match_path_sets_in_segments(
                            &candidate_sets,
                            query,
                            &relative_to,
                            smart_case,
                            max_results,
                            &cancel_flag,
                            executor.clone(),
                        )
                        .await,
                    );
                    let actual = summary(
                        match_path_sets_in_batches(
                            &candidate_sets,
                            query,
                            &relative_to,
                            smart_case,
                            max_results,
                            &cancel_flag,
                            executor.clone(),
                        )
                        .await,
                    );
                    assert_eq!(
                        actual, expected,
                        "query {query:?}, {max_results} results, smart case {smart_case}"
                    );
                }
            }
        }
    }
}
