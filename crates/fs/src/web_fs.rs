//! The web client's own file system, in memory.
//!
//! A browser gives the page no file system: the files the web client edits are its server's,
//! reached through the remote project. What the client itself reads and writes (its settings,
//! snippets, the paths that Zed's crates look up) lives here instead, empty at first, for the life
//! of the page. Its watchers only see its own writes, since nothing else writes to it. Git, the
//! trash and processes don't exist there.

use std::{
    collections::BTreeMap,
    io::Cursor,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use async_tar::Archive;
use futures::{
    AsyncRead, AsyncReadExt as _, Stream,
    channel::mpsc::{UnboundedSender, unbounded},
};
use git::repository::GitRepository;
use parking_lot::Mutex;
use rope::Rope;
use text::LineEnding;

use crate::{
    CopyOptions, CreateOptions, FileHandle, FileLock, FileLockKind, Fs, JobEventReceiver,
    Metadata, MTime, PathEvent, PathEventKind, ReadSeek, RemoveOptions, RenameOptions, TrashId,
    TrashRestoreError, Watcher,
};

/// A file system in memory: see the module's documentation.
pub struct WebFs {
    state: Arc<Mutex<WebFsState>>,
}

#[derive(Default)]
struct WebFsState {
    entries: BTreeMap<PathBuf, Entry>,
    watches: Vec<Watch>,
    /// Stands in for a clock: modification times only have to change at each write.
    next_mtime: u64,
    next_inode: u64,
}

#[derive(Clone)]
enum Entry {
    Directory { inode: u64, mtime: MTime },
    File { inode: u64, mtime: MTime, content: Arc<[u8]> },
    Symlink { target: PathBuf },
}

struct Watch {
    roots: Arc<Mutex<Vec<PathBuf>>>,
    events: UnboundedSender<Vec<PathEvent>>,
}

impl Default for WebFs {
    fn default() -> Self {
        Self::new()
    }
}

impl WebFs {
    /// An empty file system, with only its root directory.
    pub fn new() -> Self {
        let mut state = WebFsState::default();
        let root = state.new_directory();
        state.entries.insert(PathBuf::from("/"), root);
        Self {
            state: Arc::new(Mutex::new(state)),
        }
    }
}

impl WebFsState {
    fn tick(&mut self) -> MTime {
        self.next_mtime += 1;
        MTime::from_seconds_and_nanos(self.next_mtime, 0)
    }

    fn inode(&mut self) -> u64 {
        self.next_inode += 1;
        self.next_inode
    }

    fn new_directory(&mut self) -> Entry {
        Entry::Directory {
            inode: self.inode(),
            mtime: self.tick(),
        }
    }

    fn new_file(&mut self, content: Arc<[u8]>) -> Entry {
        Entry::File {
            inode: self.inode(),
            mtime: self.tick(),
            content,
        }
    }

    /// Follows symlinks, up to a depth that catches cycles.
    fn resolve(&self, path: &Path) -> Result<PathBuf> {
        let mut path = normalize(path)?;
        for _ in 0..32 {
            match self.entries.get(&path) {
                Some(Entry::Symlink { target, .. }) => {
                    let parent = path.parent().unwrap_or(Path::new("/"));
                    path = normalize(&parent.join(target))?;
                }
                _ => return Ok(path),
            }
        }
        bail!("too many levels of symbolic links: {path:?}")
    }

    fn entry(&self, path: &Path) -> Result<(PathBuf, &Entry)> {
        let path = self.resolve(path)?;
        let entry = self
            .entries
            .get(&path)
            .with_context(|| format!("no such file or directory: {path:?}"))?;
        Ok((path, entry))
    }

    fn ensure_parent(&self, path: &Path) -> Result<()> {
        let parent = path.parent().unwrap_or(Path::new("/"));
        match self.entry(parent) {
            Ok((_, Entry::Directory { .. })) => Ok(()),
            Ok(_) => bail!("not a directory: {parent:?}"),
            Err(error) => Err(error),
        }
    }

    fn create_dir_all(&mut self, path: &Path) -> Result<Vec<PathBuf>> {
        let path = normalize(path)?;
        let mut created = Vec::new();
        for ancestor in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
            match self.entries.get(ancestor) {
                Some(Entry::Directory { .. }) => {}
                Some(_) => bail!("not a directory: {ancestor:?}"),
                None => {
                    let directory = self.new_directory();
                    self.entries.insert(ancestor.to_path_buf(), directory);
                    created.push(ancestor.to_path_buf());
                }
            }
        }
        Ok(created)
    }

    fn write_file(&mut self, path: &Path, content: Arc<[u8]>) -> Result<PathEventKind> {
        let path = self.resolve(path)?;
        self.ensure_parent(&path)?;
        let kind = match self.entries.get(&path) {
            Some(Entry::Directory { .. }) => bail!("is a directory: {path:?}"),
            Some(_) => PathEventKind::Changed,
            None => PathEventKind::Created,
        };
        let file = self.new_file(content);
        self.entries.insert(path.clone(), file);
        self.notify(vec![PathEvent {
            path,
            kind: Some(kind),
        }]);
        Ok(kind)
    }

    /// Paths at `path` and below it, `path` first.
    fn subtree(&self, path: &Path) -> Vec<PathBuf> {
        self.entries
            .range(path.to_path_buf()..)
            .map(|(entry_path, _)| entry_path)
            .take_while(|entry_path| entry_path.starts_with(path))
            .cloned()
            .collect()
    }

    fn notify(&mut self, events: Vec<PathEvent>) {
        if events.is_empty() {
            return;
        }
        self.watches.retain(|watch| {
            let roots = watch.roots.lock();
            let events = events
                .iter()
                .filter(|event| roots.iter().any(|root| event.path.starts_with(root)))
                .cloned()
                .collect::<Vec<_>>();
            events.is_empty() || watch.events.unbounded_send(events).is_ok()
        });
    }
}

/// An absolute path without `.` nor `..`. Paths here are POSIX paths, as the browser's:
/// `Path::is_absolute` would want a drive prefix on wasm32-unknown-unknown.
fn normalize(path: &Path) -> Result<PathBuf> {
    if !path.has_root() {
        bail!("not an absolute path: {path:?}");
    }
    let mut normalized = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::Normal(name) => normalized.push(name),
            Component::ParentDir => {
                normalized.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    Ok(normalized)
}

fn unsupported<T>(what: &str) -> Result<T> {
    Err(anyhow!("the web client's file system has no {what}"))
}

struct WebWatcher {
    roots: Arc<Mutex<Vec<PathBuf>>>,
}

impl Watcher for WebWatcher {
    fn add(&self, path: &Path) -> Result<()> {
        self.roots.lock().push(normalize(path)?);
        Ok(())
    }

    fn remove(&self, path: &Path) -> Result<()> {
        let path = normalize(path)?;
        self.roots.lock().retain(|root| *root != path);
        Ok(())
    }
}

#[async_trait::async_trait]
impl Fs for WebFs {
    async fn create_dir(&self, path: &Path) -> Result<()> {
        let mut state = self.state.lock();
        let created = state.create_dir_all(path)?;
        let events = created
            .into_iter()
            .map(|path| PathEvent {
                path,
                kind: Some(PathEventKind::Created),
            })
            .collect();
        state.notify(events);
        Ok(())
    }

    async fn create_symlink(&self, path: &Path, target: PathBuf) -> Result<()> {
        let mut state = self.state.lock();
        let path = normalize(path)?;
        state.ensure_parent(&path)?;
        if state.entries.contains_key(&path) {
            bail!("already exists: {path:?}");
        }
        state.entries.insert(path.clone(), Entry::Symlink { target });
        state.notify(vec![PathEvent {
            path,
            kind: Some(PathEventKind::Created),
        }]);
        Ok(())
    }

    async fn create_file(&self, path: &Path, options: CreateOptions) -> Result<()> {
        let mut state = self.state.lock();
        if state.entry(path).is_ok() {
            if options.ignore_if_exists {
                return Ok(());
            }
            if !options.overwrite {
                bail!("already exists: {path:?}");
            }
        }
        state.write_file(path, Arc::from([]))?;
        Ok(())
    }

    async fn create_file_with(
        &self,
        path: &Path,
        mut content: Pin<&mut (dyn AsyncRead + Send)>,
    ) -> Result<()> {
        let mut bytes = Vec::new();
        content.read_to_end(&mut bytes).await?;
        self.write(path, &bytes).await
    }

    async fn extract_tar_file(
        &self,
        _path: &Path,
        _content: Archive<Pin<&mut (dyn AsyncRead + Send)>>,
    ) -> Result<()> {
        unsupported("archives")
    }

    async fn copy_file(&self, source: &Path, target: &Path, options: CopyOptions) -> Result<()> {
        let mut state = self.state.lock();
        let content = match state.entry(source)? {
            (_, Entry::File { content, .. }) => content.clone(),
            (path, _) => bail!("not a file: {path:?}"),
        };
        if state.entry(target).is_ok() {
            if options.ignore_if_exists {
                return Ok(());
            }
            if !options.overwrite {
                bail!("already exists: {target:?}");
            }
        }
        state.write_file(target, content)?;
        Ok(())
    }

    async fn rename(&self, source: &Path, target: &Path, options: RenameOptions) -> Result<()> {
        let mut state = self.state.lock();
        let source = normalize(source)?;
        let target = normalize(target)?;
        if !state.entries.contains_key(&source) {
            bail!("no such file or directory: {source:?}");
        }
        if state.entries.contains_key(&target) {
            if options.ignore_if_exists {
                return Ok(());
            }
            if !options.overwrite {
                bail!("already exists: {target:?}");
            }
            for path in state.subtree(&target) {
                state.entries.remove(&path);
            }
        }
        if options.create_parents
            && let Some(parent) = target.parent()
        {
            state.create_dir_all(parent)?;
        }
        state.ensure_parent(&target)?;
        let mut events = Vec::new();
        for path in state.subtree(&source) {
            if let Some(entry) = state.entries.remove(&path) {
                let moved = target.join(path.strip_prefix(&source)?);
                events.push(PathEvent {
                    path,
                    kind: Some(PathEventKind::Removed),
                });
                events.push(PathEvent {
                    path: moved.clone(),
                    kind: Some(PathEventKind::Created),
                });
                state.entries.insert(moved, entry);
            }
        }
        state.notify(events);
        Ok(())
    }

    async fn remove_dir(&self, path: &Path, options: RemoveOptions) -> Result<()> {
        let mut state = self.state.lock();
        let path = normalize(path)?;
        match state.entries.get(&path) {
            None if options.ignore_if_not_exists => return Ok(()),
            None => bail!("no such directory: {path:?}"),
            Some(Entry::Directory { .. }) => {}
            Some(_) => bail!("not a directory: {path:?}"),
        }
        let subtree = state.subtree(&path);
        if subtree.len() > 1 && !options.recursive {
            bail!("directory not empty: {path:?}");
        }
        let mut events = Vec::new();
        for path in subtree.into_iter().rev() {
            state.entries.remove(&path);
            events.push(PathEvent {
                path,
                kind: Some(PathEventKind::Removed),
            });
        }
        state.notify(events);
        Ok(())
    }

    async fn trash(&self, _path: &Path, _options: RemoveOptions) -> Result<TrashId> {
        unsupported("trash")
    }

    async fn remove_file(&self, path: &Path, options: RemoveOptions) -> Result<()> {
        let mut state = self.state.lock();
        let path = normalize(path)?;
        match state.entries.get(&path) {
            None if options.ignore_if_not_exists => return Ok(()),
            None => bail!("no such file: {path:?}"),
            Some(Entry::Directory { .. }) => bail!("is a directory: {path:?}"),
            Some(_) => {}
        }
        state.entries.remove(&path);
        state.notify(vec![PathEvent {
            path,
            kind: Some(PathEventKind::Removed),
        }]);
        Ok(())
    }

    async fn lock_file(&self, path: &Path, kind: FileLockKind) -> Result<FileLock> {
        // The page is this file system's only user: there is nobody to wait for.
        self.try_lock_file(path, kind)
            .await?
            .with_context(|| format!("cannot lock {path:?}"))
    }

    async fn try_lock_file(&self, path: &Path, _kind: FileLockKind) -> Result<Option<FileLock>> {
        self.create_file(
            path,
            CreateOptions {
                overwrite: false,
                ignore_if_exists: true,
            },
        )
        .await?;
        Ok(Some(FileLock::new(())))
    }

    async fn open_handle(&self, _path: &Path) -> Result<Arc<dyn FileHandle>> {
        unsupported("file handles")
    }

    async fn open_sync(&self, path: &Path) -> Result<Box<dyn ReadSeek + Send + Sync>> {
        let content = self.load_bytes(path).await?;
        Ok(Box::new(Cursor::new(content)))
    }

    async fn load_bytes(&self, path: &Path) -> Result<Vec<u8>> {
        let state = self.state.lock();
        match state.entry(path)? {
            (_, Entry::File { content, .. }) => Ok(content.to_vec()),
            (path, _) => bail!("not a file: {path:?}"),
        }
    }

    async fn atomic_write(&self, path: PathBuf, text: String) -> Result<()> {
        self.write(&path, text.as_bytes()).await
    }

    async fn save(&self, path: &Path, text: &Rope, line_ending: LineEnding) -> Result<()> {
        let mut content = String::with_capacity(text.len());
        for chunk in text.chunks() {
            content.push_str(&chunk.replace('\n', line_ending.as_str()));
        }
        self.write(path, content.as_bytes()).await
    }

    async fn write(&self, path: &Path, content: &[u8]) -> Result<()> {
        self.state.lock().write_file(path, Arc::from(content))?;
        Ok(())
    }

    async fn canonicalize(&self, path: &Path) -> Result<PathBuf> {
        let state = self.state.lock();
        Ok(state.entry(path)?.0)
    }

    async fn is_file(&self, path: &Path) -> bool {
        matches!(self.state.lock().entry(path), Ok((_, Entry::File { .. })))
    }

    async fn is_dir(&self, path: &Path) -> bool {
        matches!(
            self.state.lock().entry(path),
            Ok((_, Entry::Directory { .. }))
        )
    }

    async fn metadata(&self, path: &Path) -> Result<Option<Metadata>> {
        let state = self.state.lock();
        let Ok(path) = normalize(path) else {
            return Ok(None);
        };
        let is_symlink = matches!(state.entries.get(&path), Some(Entry::Symlink { .. }));
        let Ok((_, entry)) = state.entry(&path) else {
            return Ok(None);
        };
        let (inode, mtime, is_dir, len) = match entry {
            Entry::Directory { inode, mtime } => (*inode, *mtime, true, 0),
            Entry::File {
                inode,
                mtime,
                content,
            } => (*inode, *mtime, false, content.len() as u64),
            Entry::Symlink { .. } => return Ok(None),
        };
        Ok(Some(Metadata {
            inode,
            mtime,
            is_symlink,
            is_dir,
            len,
            is_fifo: false,
            is_executable: false,
            is_writable: true,
        }))
    }

    async fn is_symlink(&self, path: &Path) -> Result<bool> {
        let path = normalize(path)?;
        match self.state.lock().entries.get(&path) {
            Some(entry) => Ok(matches!(entry, Entry::Symlink { .. })),
            None => bail!("no such file or directory: {path:?}"),
        }
    }

    async fn read_link(&self, path: &Path) -> Result<PathBuf> {
        let path = normalize(path)?;
        match self.state.lock().entries.get(&path) {
            Some(Entry::Symlink { target, .. }) => Ok(target.clone()),
            Some(_) => bail!("not a symbolic link: {path:?}"),
            None => bail!("no such file or directory: {path:?}"),
        }
    }

    async fn read_dir(
        &self,
        path: &Path,
    ) -> Result<Pin<Box<dyn Send + Stream<Item = Result<PathBuf>>>>> {
        let state = self.state.lock();
        let directory = match state.entry(path)? {
            (directory, Entry::Directory { .. }) => directory,
            (path, _) => bail!("not a directory: {path:?}"),
        };
        let children = state
            .subtree(&directory)
            .into_iter()
            .filter(|child| child.parent() == Some(directory.as_path()))
            .map(Ok)
            .collect::<Vec<_>>();
        Ok(Box::pin(futures::stream::iter(children)))
    }

    fn path_exists(&self, path: &Path) -> bool {
        normalize(path).is_ok_and(|path| self.state.lock().entries.contains_key(&path))
    }

    fn is_path_case_sensitive(&self, _path: &Path) -> bool {
        true
    }

    fn requires_poll_watcher(&self, _path: &Path) -> bool {
        false
    }

    async fn watch(
        &self,
        path: &Path,
        _latency: Duration,
    ) -> (
        Pin<Box<dyn Send + Stream<Item = Vec<PathEvent>>>>,
        Arc<dyn Watcher>,
    ) {
        let (events, receiver) = unbounded();
        let roots = Arc::new(Mutex::new(Vec::new()));
        let watcher = WebWatcher {
            roots: roots.clone(),
        };
        if let Err(error) = watcher.add(path) {
            log::warn!("cannot watch {path:?}: {error:#}");
        }
        self.state.lock().watches.push(Watch { roots, events });
        (Box::pin(receiver), Arc::new(watcher))
    }

    fn open_repo(
        &self,
        _abs_dot_git: &Path,
        _system_git_binary_path: Option<&Path>,
    ) -> Result<Arc<dyn GitRepository>> {
        unsupported("git repository")
    }

    async fn git_init(
        &self,
        _abs_work_directory: &Path,
        _fallback_branch_name: String,
    ) -> Result<()> {
        unsupported("git")
    }

    async fn git_clone(&self, _abs_work_directory: &Path, _repo_url: &str) -> Result<()> {
        unsupported("git")
    }

    async fn git_config(&self, _abs_work_directory: &Path, _args: Vec<String>) -> Result<String> {
        unsupported("git")
    }

    async fn git_command(
        &self,
        _git_binary_path: &Path,
        _abs_work_directory: &Path,
        _args: Vec<String>,
    ) -> Result<String> {
        unsupported("git")
    }

    fn is_fake(&self) -> bool {
        false
    }

    async fn is_case_sensitive(&self) -> bool {
        true
    }

    fn subscribe_to_jobs(&self) -> JobEventReceiver {
        // No job ever runs here: the stream ends at once.
        unbounded().1
    }

    fn original_path_for_trash_id(&self, _trash_id: TrashId) -> Option<PathBuf> {
        None
    }

    async fn restore(&self, trash_id: TrashId) -> std::result::Result<PathBuf, TrashRestoreError> {
        Err(TrashRestoreError::Unknown {
            description: format!("the web client's file system has no trash ({trash_id:?})"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;

    #[gpui::test]
    async fn test_files_and_directories() {
        let fs = WebFs::new();
        fs.create_dir(Path::new("/home/user/.config/zed")).await.unwrap();
        assert!(fs.is_dir(Path::new("/home/user")).await);
        fs.write(Path::new("/home/user/.config/zed/settings.json"), b"{}")
            .await
            .unwrap();
        assert_eq!(
            fs.load(Path::new("/home/user/.config/zed/settings.json"))
                .await
                .unwrap(),
            "{}"
        );
        assert!(
            fs.write(Path::new("/nowhere/file"), b"").await.is_err(),
            "no parent directory"
        );

        fs.rename(
            Path::new("/home/user/.config"),
            Path::new("/home/user/config"),
            RenameOptions::default(),
        )
        .await
        .unwrap();
        assert!(fs.is_file(Path::new("/home/user/config/zed/settings.json")).await);
        assert!(!fs.path_exists(Path::new("/home/user/.config")));

        let children = fs
            .read_dir(Path::new("/home/user"))
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(children, [PathBuf::from("/home/user/config")]);

        assert!(
            fs.remove_dir(Path::new("/home/user/config"), RemoveOptions::default())
                .await
                .is_err(),
            "not empty"
        );
        fs.remove_dir(
            Path::new("/home/user/config"),
            RemoveOptions {
                recursive: true,
                ignore_if_not_exists: false,
            },
        )
        .await
        .unwrap();
        assert!(!fs.path_exists(Path::new("/home/user/config/zed/settings.json")));
    }

    #[gpui::test]
    async fn test_symlinks_and_metadata() {
        let fs = WebFs::new();
        fs.write(Path::new("/target.txt"), b"hello").await.unwrap();
        fs.create_symlink(Path::new("/link"), PathBuf::from("target.txt"))
            .await
            .unwrap();
        assert_eq!(fs.load(Path::new("/link")).await.unwrap(), "hello");
        assert!(fs.is_symlink(Path::new("/link")).await.unwrap());
        assert_eq!(
            fs.canonicalize(Path::new("/link")).await.unwrap(),
            PathBuf::from("/target.txt")
        );
        let metadata = fs.metadata(Path::new("/link")).await.unwrap().unwrap();
        assert!(metadata.is_symlink);
        assert_eq!(metadata.len, 5);

        let before = fs.metadata(Path::new("/target.txt")).await.unwrap().unwrap();
        fs.write(Path::new("/target.txt"), b"hello!").await.unwrap();
        let after = fs.metadata(Path::new("/target.txt")).await.unwrap().unwrap();
        assert_ne!(before.mtime, after.mtime, "a write changes the mtime");
        assert!(fs.metadata(Path::new("/missing")).await.unwrap().is_none());
    }

    #[gpui::test]
    async fn test_watch_sees_own_writes() {
        let fs = WebFs::new();
        fs.create_dir(Path::new("/watched")).await.unwrap();
        fs.create_dir(Path::new("/elsewhere")).await.unwrap();
        let (mut events, _watcher) = fs
            .watch(Path::new("/watched"), Duration::from_millis(100))
            .await;
        fs.write(Path::new("/elsewhere/file"), b"").await.unwrap();
        fs.write(Path::new("/watched/file"), b"").await.unwrap();
        fs.write(Path::new("/watched/file"), b"changed").await.unwrap();
        assert_eq!(
            events.next().await.unwrap(),
            [PathEvent {
                path: PathBuf::from("/watched/file"),
                kind: Some(PathEventKind::Created),
            }]
        );
        assert_eq!(
            events.next().await.unwrap(),
            [PathEvent {
                path: PathBuf::from("/watched/file"),
                kind: Some(PathEventKind::Changed),
            }]
        );
    }
}
