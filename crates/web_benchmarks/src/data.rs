//! The data of the benchmarks, built from a checkout of buck2: its paths, the worktree updates
//! that would replicate its tree, and the edit that a keystroke makes in a large file.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use fuzzy::CharBag;
use path::rel_path::RelPath;

/// The number of entries in each `UpdateWorktree` that the server sends, as on desktop.
pub const UPDATE_WORKTREE_BATCH: usize = proto::MAX_WORKTREE_UPDATE_MAX_CHUNK_SIZE;

/// A file or directory of the tree, as the file finder sees it.
pub struct TreeEntry {
    pub path: Arc<RelPath>,
    pub is_dir: bool,
    /// The lowercase characters of the path, which the fuzzy matcher checks first.
    pub char_bag: CharBag,
}

/// Reads the list of paths that `script/build-web-benchmarks` writes: one entry per line, `d` or
/// `f`, a tab, then the path relative to the root, with `/` separators.
pub fn parse_tree(text: &str) -> Result<Vec<TreeEntry>> {
    text.lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (kind, path) = line
                .split_once('\t')
                .with_context(|| format!("no tab in the tree line {line:?}"))?;
            let is_dir = match kind {
                "d" => true,
                "f" => false,
                _ => anyhow::bail!("unknown entry kind {kind:?} in {line:?}"),
            };
            let path = RelPath::from_unix_str(path)
                .with_context(|| format!("invalid path {path:?}"))?
                .into_arc();
            let char_bag = path
                .as_unix_str()
                .chars()
                .map(|character| character.to_ascii_lowercase())
                .collect();
            Ok(TreeEntry {
                path,
                is_dir,
                char_bag,
            })
        })
        .collect()
}

/// The worktree updates that replicate `entries` in a client, in batches of
/// `UPDATE_WORKTREE_BATCH` entries, encoded as they travel.
pub fn encoded_worktree_updates(entries: &[TreeEntry]) -> Vec<Vec<u8>> {
    use proto::Message as _;

    let batch_count = entries.len().div_ceil(UPDATE_WORKTREE_BATCH);
    entries
        .chunks(UPDATE_WORKTREE_BATCH)
        .enumerate()
        .map(|(batch_index, batch)| {
            let first_id = batch_index * UPDATE_WORKTREE_BATCH;
            let update = proto::UpdateWorktree {
                project_id: 1,
                worktree_id: 1,
                root_name: "buck2".to_string(),
                abs_path: "/workspace/buck2".to_string(),
                updated_entries: batch
                    .iter()
                    .enumerate()
                    .map(|(index, entry)| worktree_entry(first_id + index, entry))
                    .collect(),
                scan_id: 1,
                is_last_update: batch_index + 1 == batch_count,
                ..proto::UpdateWorktree::default()
            };
            update.encode_to_vec()
        })
        .collect()
}

fn worktree_entry(index: usize, entry: &TreeEntry) -> proto::Entry {
    // Plausible values, so that every field costs what it costs on the wire.
    let id = index as u64 + 1;
    proto::Entry {
        id,
        is_dir: entry.is_dir,
        path: entry.path.as_unix_str().to_string(),
        inode: 1_000_000 + id,
        mtime: Some(proto::Timestamp {
            seconds: 1_765_000_000 + id,
            nanos: (id as u32).wrapping_mul(7919) % 1_000_000_000,
        }),
        size: (!entry.is_dir).then_some(id * 37 % 65_536),
        ..proto::Entry::default()
    }
}

/// Decodes worktree updates, as the client does with each one the server sends. Returns the
/// number of entries, so that the work can't be optimized away.
pub fn decode_worktree_updates<'a>(updates: impl IntoIterator<Item = &'a [u8]>) -> Result<usize> {
    use proto::Message as _;

    updates.into_iter().try_fold(0, |entries, update| {
        let update = proto::UpdateWorktree::decode(update)?;
        Ok(entries + update.updated_entries.len())
    })
}

/// Where a keystroke lands in the benchmarks' edits: at the start of the line in the middle of
/// `text`, so that the edit sits between two items and the next parse reuses most of the tree.
pub fn edit_offset(text: &str) -> usize {
    let middle = text.len() / 2;
    text[..middle]
        .rfind('\n')
        .map_or(0, |newline_offset| newline_offset + 1)
}

/// `text` with `inserted` at `offset`.
pub fn insert_at(text: &str, offset: usize, inserted: &str) -> String {
    let mut edited = String::with_capacity(text.len() + inserted.len());
    edited.push_str(&text[..offset]);
    edited.push_str(inserted);
    edited.push_str(&text[offset..]);
    edited
}

#[cfg(test)]
mod tests {
    use super::*;

    const TREE: &str = "d\tapp\nd\tapp/src\nf\tapp/src/lib.rs\nf\tREADME.md\n";

    #[test]
    fn parses_the_tree() {
        let entries = parse_tree(TREE).expect("valid tree");
        let paths = entries
            .iter()
            .map(|entry| (entry.path.as_unix_str(), entry.is_dir))
            .collect::<Vec<_>>();
        assert_eq!(
            paths,
            [
                ("app", true),
                ("app/src", true),
                ("app/src/lib.rs", false),
                ("README.md", false),
            ]
        );
        let readme = &entries[3];
        assert!(readme.char_bag.is_superset(CharBag::from("readme")));
    }

    #[test]
    fn refuses_a_malformed_tree() {
        assert!(parse_tree("app/src\n").is_err());
        assert!(parse_tree("x\tapp\n").is_err());
        assert!(parse_tree("f\t/absolute\n").is_err());
    }

    #[test]
    fn batches_and_decodes_the_whole_tree() {
        let line_count = 2 * UPDATE_WORKTREE_BATCH + 3;
        let tree = (0..line_count)
            .map(|index| format!("f\tsrc/file_{index}.rs\n"))
            .collect::<String>();
        let entries = parse_tree(&tree).expect("valid tree");
        let updates = encoded_worktree_updates(&entries);
        assert_eq!(updates.len(), 3);
        let decoded =
            decode_worktree_updates(updates.iter().map(Vec::as_slice)).expect("valid updates");
        assert_eq!(decoded, line_count);

        use proto::Message as _;
        let last = proto::UpdateWorktree::decode(updates[2].as_slice()).expect("valid update");
        assert!(last.is_last_update);
        assert_eq!(last.updated_entries.len(), 3);
        assert_eq!(last.updated_entries[0].path, "src/file_512.rs");
    }

    #[test]
    fn edits_at_the_start_of_a_middle_line() {
        let text = "fn a() {}\nfn b() {}\nfn c() {}\n";
        let offset = edit_offset(text);
        assert_eq!(&text[offset..], "fn b() {}\nfn c() {}\n");
        assert_eq!(
            insert_at(text, offset, "x"),
            "fn a() {}\nxfn b() {}\nfn c() {}\n"
        );
        assert_eq!(edit_offset("no newline"), 0);
    }
}
