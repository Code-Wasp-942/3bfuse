use crate::blackboard::BlackboardClient;
use crate::cache::{CacheStats, CacheStore};
use crate::config::Config;
use crate::i18n::I18n;
use crate::markdown::{
    format_local_date, render_announcement, render_assignment_info, render_attempt_feedback,
    render_content_readme, render_grades,
};
use crate::models::{
    Announcement, AssignmentAttempt, ContentFile, ContentKind, Course, CourseContent, CourseGrade,
    GradeItem, deduplicate_name, format_ordered_name, sanitize_filename,
};
use futures_util::future::join_all;
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const ROOT_INO: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsFileType {
    Directory,
    RegularFile,
    Symlink,
}

#[derive(Debug, Clone, Copy)]
pub struct FsAttr {
    pub ino: u64,
    pub size: u64,
    pub mtime: SystemTime,
    pub kind: FsFileType,
    pub perm: u16,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
}

impl FsAttr {
    pub fn to_fuser_attr(self) -> fuser::FileAttr {
        let kind = match self.kind {
            FsFileType::Directory => fuser::FileType::Directory,
            FsFileType::RegularFile => fuser::FileType::RegularFile,
            FsFileType::Symlink => fuser::FileType::Symlink,
        };
        fuser::FileAttr {
            ino: fuser::INodeNo(self.ino),
            size: self.size,
            blocks: self.size.div_ceil(512),
            atime: self.mtime,
            mtime: self.mtime,
            ctime: self.mtime,
            crtime: self.mtime,
            kind,
            perm: self.perm,
            nlink: self.nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }
}

impl FsFileType {
    pub fn to_fuser(self) -> fuser::FileType {
        match self {
            Self::Directory => fuser::FileType::Directory,
            Self::RegularFile => fuser::FileType::RegularFile,
            Self::Symlink => fuser::FileType::Symlink,
        }
    }
}

#[derive(Debug, Clone)]
pub enum NodeKind {
    Root,
    TermsDir,
    CurrentSymlink {
        target: String,
    },
    TermDir {
        term_key: String,
        is_current: bool,
    },
    CourseDir {
        course_id: String,
        is_current: bool,
    },
    ContentsRoot {
        course_id: String,
        is_current: bool,
    },
    ContentFolder {
        course_id: String,
        content_id: String,
        depth: usize,
        is_current: bool,
        readme: Option<Vec<u8>>,
    },
    ContentItemDir {
        course_id: String,
        content_id: String,
        is_current: bool,
        item: CourseContent,
    },
    AssignmentsDir {
        course_id: String,
        is_current: bool,
    },
    AssignmentDir {
        course_id: String,
        content_id: String,
        is_current: bool,
        item: CourseContent,
    },
    AssignmentAttachmentsDir {
        course_id: String,
        content_id: String,
        is_current: bool,
        item: CourseContent,
    },
    AssignmentSubmissionsDir {
        course_id: String,
        content_id: String,
        column_id: Option<String>,
        is_current: bool,
    },
    AssignmentAttemptDir {
        course_id: String,
        attempt: AssignmentAttempt,
        is_current: bool,
    },
    AnnouncementsDir {
        course_id: String,
        is_current: bool,
    },
    Symlink {
        target: String,
    },
    VirtualFile {
        content: Arc<Vec<u8>>,
    },
    LazyGradesFile {
        course_id: String,
        is_current: bool,
        cached: Option<Arc<Vec<u8>>>,
        fetched_at: Option<Instant>,
    },
    RemoteFile {
        url: String,
        size: Option<u64>,
        size_known: bool,
    },
}

#[derive(Debug, Clone)]
pub struct DirChild {
    pub name: String,
    pub ino: u64,
    #[allow(dead_code)]
    pub file_type: FsFileType,
}

#[derive(Debug, Clone)]
pub struct Node {
    pub ino: u64,
    pub parent: u64,
    pub kind: NodeKind,
    pub mtime: SystemTime,
    pub children: Vec<DirChild>,
    pub loaded_at: Option<Instant>,
}

impl Node {
    pub fn file_type(&self) -> FsFileType {
        match &self.kind {
            NodeKind::CurrentSymlink { .. } | NodeKind::Symlink { .. } => FsFileType::Symlink,
            NodeKind::VirtualFile { .. }
            | NodeKind::LazyGradesFile { .. }
            | NodeKind::RemoteFile { .. } => FsFileType::RegularFile,
            _ => FsFileType::Directory,
        }
    }

    pub fn size(&self) -> u64 {
        match &self.kind {
            NodeKind::CurrentSymlink { target } | NodeKind::Symlink { target } => target.len() as u64,
            NodeKind::VirtualFile { content } => content.len() as u64,
            NodeKind::LazyGradesFile { cached, .. } => {
                cached.as_ref().map(|c| c.len() as u64).unwrap_or(0)
            }
            NodeKind::RemoteFile { size, .. } => size.unwrap_or(0),
            _ => 0,
        }
    }

    pub fn to_attr(&self, uid: u32, gid: u32) -> FsAttr {
        let kind = self.file_type();
        let size = self.size();
        let (perm, nlink) = match kind {
            FsFileType::Directory => (0o555, 2),
            FsFileType::Symlink => (0o777, 1),
            FsFileType::RegularFile => (0o444, 1),
        };
        FsAttr {
            ino: self.ino,
            size,
            mtime: self.mtime,
            kind,
            perm,
            nlink,
            uid,
            gid,
        }
    }
}

pub fn is_ignored_macos_name(name: &str) -> bool {
    name.starts_with("._")
        || matches!(
            name,
            ".DS_Store"
                | "Icon\r"
                | ".Spotlight-V100"
                | ".fseventsd"
                | ".Trashes"
                | ".TemporaryItems"
                | ".ql_disablethumbnails"
                | ".ql_disablecache"
                | ".metadata_never_index"
                | ".hidden"
                | ".VolumeIcon.icns"
        )
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct IndexedAssignment {
    canonical_name: String,
    content: CourseContent,
}

pub struct Vfs {
    bb: Arc<BlackboardClient>,
    cache: Arc<CacheStore>,
    config: Config,
    pub i18n: I18n,
    uid: u32,
    gid: u32,
    next_ino: AtomicU64,
    nodes: RwLock<HashMap<u64, Node>>,
    key_to_ino: RwLock<HashMap<String, u64>>,
    courses_index: RwLock<HashMap<String, Course>>,
    dir_locks: RwLock<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>,
    assignment_index_locks: RwLock<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    mount_time: SystemTime,
}

impl Vfs {
    pub fn new(
        bb: Arc<BlackboardClient>,
        cache: Arc<CacheStore>,
        config: Config,
        i18n: I18n,
    ) -> Self {
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        let now = SystemTime::now();

        let root = Node {
            ino: ROOT_INO,
            parent: ROOT_INO,
            kind: NodeKind::Root,
            mtime: now,
            children: Vec::new(),
            loaded_at: None,
        };

        let mut nodes = HashMap::new();
        nodes.insert(ROOT_INO, root);
        let mut key_to_ino = HashMap::new();
        key_to_ino.insert("root".to_string(), ROOT_INO);

        Self {
            bb,
            cache,
            config,
            i18n,
            uid,
            gid,
            next_ino: AtomicU64::new(ROOT_INO + 1),
            nodes: RwLock::new(nodes),
            key_to_ino: RwLock::new(key_to_ino),
            courses_index: RwLock::new(HashMap::new()),
            dir_locks: RwLock::new(HashMap::new()),
            assignment_index_locks: RwLock::new(HashMap::new()),
            mount_time: now,
        }
    }

    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }

    pub fn inode_count(&self) -> usize {
        self.nodes.read().len()
    }

    fn ttl_for(&self, is_current: bool) -> Duration {
        if is_current {
            Duration::from_secs(self.config.current_term_ttl_secs)
        } else {
            Duration::from_secs(self.config.past_term_ttl_secs)
        }
    }

    fn dir_lock(&self, ino: u64) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.dir_locks.write();
        locks
            .entry(ino)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn assignment_index_lock(&self, course_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.assignment_index_locks.write();
        locks
            .entry(course_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn upsert_node(
        &self,
        key: String,
        parent: u64,
        kind: NodeKind,
        mtime: SystemTime,
    ) -> (u64, FsFileType) {
        let existing_ino = self.key_to_ino.read().get(&key).copied();
        if let Some(ino) = existing_ino {
            let mut nodes = self.nodes.write();
            if let Some(node) = nodes.get_mut(&ino) {
                node.parent = parent;
                // Preserve cached RemoteFile size if new size is None.
                match (&node.kind, &kind) {
                    (
                        NodeKind::RemoteFile {
                            size: old_size,
                            size_known: old_known,
                            ..
                        },
                        NodeKind::RemoteFile {
                            url,
                            size: None,
                            ..
                        },
                    ) if *old_known => {
                        node.kind = NodeKind::RemoteFile {
                            url: url.clone(),
                            size: *old_size,
                            size_known: true,
                        };
                    }
                    (
                        NodeKind::LazyGradesFile {
                            cached: old_cached,
                            fetched_at: old_fetched,
                            ..
                        },
                        NodeKind::LazyGradesFile {
                            course_id,
                            is_current,
                            cached: None,
                            ..
                        },
                    ) => {
                        node.kind = NodeKind::LazyGradesFile {
                            course_id: course_id.clone(),
                            is_current: *is_current,
                            cached: old_cached.clone(),
                            fetched_at: *old_fetched,
                        };
                    }
                    _ => {
                        node.kind = kind;
                    }
                }
                if mtime != SystemTime::UNIX_EPOCH {
                    node.mtime = mtime;
                }
                return (ino, node.file_type());
            }
        }

        let ino = self.next_ino.fetch_add(1, Ordering::Relaxed);
        let node = Node {
            ino,
            parent,
            kind,
            mtime,
            children: Vec::new(),
            loaded_at: None,
        };
        let ft = node.file_type();
        self.key_to_ino.write().insert(key, ino);
        self.nodes.write().insert(ino, node);
        (ino, ft)
    }

    pub fn get_node(&self, ino: u64) -> Option<Node> {
        self.nodes.read().get(&ino).cloned()
    }

    pub async fn getattr(&self, ino: u64) -> Option<FsAttr> {
        let node = self.get_node(ino)?;
        match node.kind {
            NodeKind::LazyGradesFile {
                ref course_id,
                is_current,
                ref cached,
                fetched_at,
            } => {
                let stale = fetched_at
                    .map(|t| t.elapsed() >= self.ttl_for(is_current))
                    .unwrap_or(true);
                if cached.is_none() || stale {
                    let _ = self.populate_grades_file(ino, course_id, is_current).await;
                }
            }
            NodeKind::RemoteFile {
                ref url,
                size_known: false,
                ..
            } => {
                let head = self
                    .cache
                    .resolve_head(&self.bb, url, self.config.past_term_ttl_secs)
                    .await;
                let mut nodes = self.nodes.write();
                if let Some(n) = nodes.get_mut(&ino) {
                    if let NodeKind::RemoteFile {
                        size, size_known, ..
                    } = &mut n.kind
                    {
                        if let Some(sz) = head.size {
                            *size = Some(sz);
                            *size_known = true;
                        }
                    }
                    if let Some(ts) = head.mtime {
                        if ts > 0 {
                            n.mtime = UNIX_EPOCH + Duration::from_secs(ts as u64);
                        }
                    }
                }
            }
            _ => {}
        }
        self.get_node(ino).map(|n| n.to_attr(self.uid, self.gid))
    }

    pub async fn lookup(&self, parent: u64, name: &str) -> anyhow::Result<Option<FsAttr>> {
        if is_ignored_macos_name(name) {
            return Ok(None);
        }
        let children = self.list_dir(parent).await?;
        let Some(child) = children.into_iter().find(|c| c.name == name) else {
            return Ok(None);
        };
        Ok(self.getattr(child.ino).await)
    }

    /// Resolve a FUSE path (e.g. `/Terms/2026-2027-1/Course/Grades.md`) to its inode.
    pub async fn resolve_path(&self, path: &str) -> anyhow::Result<Option<u64>> {
        let trimmed = path.trim_matches('/');
        if trimmed.is_empty() {
            return Ok(Some(ROOT_INO));
        }
        let mut cur = ROOT_INO;
        for seg in trimmed.split('/').filter(|s| !s.is_empty()) {
            if is_ignored_macos_name(seg) {
                return Ok(None);
            }
            let children = self.list_dir(cur).await?;
            let Some(child) = children.into_iter().find(|c| c.name == seg) else {
                return Ok(None);
            };
            cur = child.ino;
        }
        Ok(Some(cur))
    }

    pub async fn readlink(&self, ino: u64) -> Option<String> {
        match self.get_node(ino)?.kind {
            NodeKind::CurrentSymlink { target } | NodeKind::Symlink { target } => Some(target),
            _ => None,
        }
    }

    pub async fn list_dir(&self, ino: u64) -> anyhow::Result<Vec<DirChild>> {
        let Some(snapshot) = self.get_node(ino) else {
            anyhow::bail!("inode {ino} not found");
        };
        let ttl = self.node_ttl(&snapshot.kind);
        if let Some(loaded) = snapshot.loaded_at {
            if loaded.elapsed() < ttl {
                return Ok(snapshot.children);
            }
        }

        let lock = self.dir_lock(ino);
        let _guard = lock.lock().await;

        let Some(snapshot) = self.get_node(ino) else {
            anyhow::bail!("inode {ino} not found");
        };
        if let Some(loaded) = snapshot.loaded_at {
            if loaded.elapsed() < ttl {
                return Ok(snapshot.children);
            }
        }

        let children = match &snapshot.kind {
            NodeKind::Root => self.load_root_children().await?,
            NodeKind::TermsDir => self.load_terms_children().await?,
            NodeKind::TermDir {
                term_key,
                is_current,
            } => self.load_term_courses(ino, term_key, *is_current).await?,
            NodeKind::CourseDir {
                course_id,
                is_current,
            } => self.load_course_sections(ino, course_id, *is_current),
            NodeKind::ContentsRoot {
                course_id,
                is_current,
            } => {
                self.load_content_folder(ino, course_id, None, 1, *is_current, None)
                    .await?
            }
            NodeKind::ContentFolder {
                course_id,
                content_id,
                depth,
                is_current,
                readme,
            } => {
                self.load_content_folder(
                    ino,
                    course_id,
                    Some(content_id.as_str()),
                    *depth,
                    *is_current,
                    readme.clone(),
                )
                .await?
            }
            NodeKind::ContentItemDir {
                course_id,
                content_id,
                is_current,
                item,
            } => {
                self.load_content_item_dir(ino, course_id, content_id, item, *is_current)
                    .await
            }
            NodeKind::AssignmentsDir {
                course_id,
                is_current,
            } => self.load_assignments_dir(ino, course_id, *is_current).await?,
            NodeKind::AssignmentDir {
                course_id,
                content_id,
                is_current,
                item,
            } => {
                self.load_assignment_dir(ino, course_id, content_id, item, *is_current)
                    .await
            }
            NodeKind::AssignmentAttachmentsDir {
                course_id,
                content_id,
                is_current,
                item,
            } => {
                self.load_assignment_attachments(ino, course_id, content_id, item, *is_current)
                    .await
            }
            NodeKind::AssignmentSubmissionsDir {
                course_id,
                content_id,
                column_id,
                is_current,
            } => {
                self.load_assignment_submissions(
                    ino,
                    course_id,
                    content_id,
                    column_id.as_deref(),
                    *is_current,
                )
                .await?
            }
            NodeKind::AssignmentAttemptDir {
                course_id,
                attempt,
                is_current,
            } => {
                self.load_assignment_attempt_dir(ino, course_id, attempt, *is_current)
                    .await
            }
            NodeKind::AnnouncementsDir {
                course_id,
                is_current,
            } => {
                self.load_announcements_dir(ino, course_id, *is_current)
                    .await?
            }
            _ => Vec::new(),
        };

        let mut nodes = self.nodes.write();
        if let Some(node) = nodes.get_mut(&ino) {
            node.children = children.clone();
            node.loaded_at = Some(Instant::now());
        }
        Ok(children)
    }

    fn node_ttl(&self, kind: &NodeKind) -> Duration {
        match kind {
            NodeKind::Root | NodeKind::TermsDir => self.ttl_for(true),
            NodeKind::TermDir { is_current, .. }
            | NodeKind::CourseDir { is_current, .. }
            | NodeKind::ContentsRoot { is_current, .. }
            | NodeKind::ContentFolder { is_current, .. }
            | NodeKind::ContentItemDir { is_current, .. }
            | NodeKind::AssignmentsDir { is_current, .. }
            | NodeKind::AssignmentDir { is_current, .. }
            | NodeKind::AssignmentAttachmentsDir { is_current, .. }
            | NodeKind::AssignmentSubmissionsDir { is_current, .. }
            | NodeKind::AssignmentAttemptDir { is_current, .. }
            | NodeKind::AnnouncementsDir { is_current, .. } => self.ttl_for(*is_current),
            _ => self.ttl_for(true),
        }
    }

    /// Open a regular file: ensures remote blobs are downloaded to disk cache and virtual files are materialized.
    /// Returns `(is_virtual, cached_bytes_or_path, exact_size, size_was_unknown)`.
    pub async fn open_file(&self, ino: u64) -> anyhow::Result<OpenFileBacking> {
        let Some(node) = self.get_node(ino) else {
            anyhow::bail!("inode {ino} not found");
        };
        match node.kind {
            NodeKind::VirtualFile { content } => Ok(OpenFileBacking::Memory(content)),
            NodeKind::LazyGradesFile {
                course_id,
                is_current,
                cached,
                fetched_at,
            } => {
                let stale = fetched_at
                    .map(|t| t.elapsed() >= self.ttl_for(is_current))
                    .unwrap_or(true);
                let data = if let Some(c) = cached.filter(|_| !stale) {
                    c
                } else {
                    self.populate_grades_file(ino, &course_id, is_current).await?
                };
                Ok(OpenFileBacking::Memory(data))
            }
            NodeKind::RemoteFile {
                url, size_known, ..
            } => {
                let (path, exact_size) = self.cache.ensure_blob(&self.bb, &url).await?;
                {
                    let mut nodes = self.nodes.write();
                    if let Some(n) = nodes.get_mut(&ino) {
                        if let NodeKind::RemoteFile {
                            size,
                            size_known: known,
                            ..
                        } = &mut n.kind
                        {
                            *size = Some(exact_size);
                            *known = true;
                        }
                    }
                }
                Ok(OpenFileBacking::DiskFile {
                    path,
                    size: exact_size,
                    direct_io: !size_known,
                })
            }
            _ => anyhow::bail!("inode {ino} is not a regular file"),
        }
    }

    /// Invalidate cached directory listings and SQLite metadata (all or matching a relative path).
    pub fn refresh(&self, target_path: Option<&str>) -> anyhow::Result<usize> {
        if let Some(raw) = target_path.map(str::trim).filter(|s| !s.is_empty() && *s != "/") {
            let trimmed = raw.trim_start_matches('/');
            let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
            if let Some(ino) = self.resolve_cached_path(&segments) {
                let mut invalidated = 0usize;
                let mut course_id_to_clear = None;
                let mut nodes = self.nodes.write();
                let mut queue = VecDeque::new();
                queue.push_back(ino);
                while let Some(cur) = queue.pop_front() {
                    if let Some(node) = nodes.get_mut(&cur) {
                        node.loaded_at = None;
                        if let NodeKind::LazyGradesFile { fetched_at, .. } = &mut node.kind {
                            *fetched_at = None;
                        }
                        if course_id_to_clear.is_none() {
                            course_id_to_clear = node_course_id(&node.kind).map(ToOwned::to_owned);
                        }
                        invalidated += 1;
                        for ch in &node.children {
                            queue.push_back(ch.ino);
                        }
                    }
                }
                drop(nodes);
                if let Some(cid) = course_id_to_clear {
                    self.cache.invalidate_course_metadata(&cid)?;
                } else {
                    self.cache.invalidate_all_metadata()?;
                }
                return Ok(invalidated);
            }
        }

        // Full refresh.
        let mut nodes = self.nodes.write();
        let count = nodes.len();
        for node in nodes.values_mut() {
            node.loaded_at = None;
            if let NodeKind::LazyGradesFile { fetched_at, .. } = &mut node.kind {
                *fetched_at = None;
            }
        }
        drop(nodes);
        self.cache.invalidate_all_metadata()?;
        Ok(count)
    }

    fn resolve_cached_path(&self, segments: &[&str]) -> Option<u64> {
        let nodes = self.nodes.read();
        let mut cur = ROOT_INO;
        for seg in segments {
            let node = nodes.get(&cur)?;
            let next = node.children.iter().find(|c| c.name == *seg)?;
            cur = next.ino;
        }
        Some(cur)
    }

    // ---- Loaders ----

    async fn fetch_enrollments(&self) -> anyhow::Result<Vec<Course>> {
        let key = "enrollments";
        let ttl = self.config.current_term_ttl_secs;
        let courses = if let Some(cached) = self.cache.get_json::<Vec<Course>>(key, ttl) {
            cached
        } else {
            match self.bb.enrollments().await {
                Ok(fresh) => {
                    self.cache.put_json(key, &fresh);
                    fresh
                }
                Err(e) => {
                    if let Some(stale) = self.cache.get_json_stale::<Vec<Course>>(key) {
                        log::warn!("enrollments fetch failed ({e}); serving stale cache");
                        stale
                    } else {
                        return Err(e);
                    }
                }
            }
        };

        let mut idx = self.courses_index.write();
        idx.clear();
        for c in &courses {
            idx.insert(c.id.clone(), c.clone());
        }
        Ok(courses)
    }

    fn latest_term_dir(courses: &[Course]) -> Option<String> {
        courses
            .iter()
            .filter(|c| c.term_sort_key > 0 && c.term_dir_name.is_some())
            .max_by_key(|c| c.term_sort_key)
            .and_then(|c| c.term_dir_name.clone())
    }

    async fn load_root_children(&self) -> anyhow::Result<Vec<DirChild>> {
        let courses = self.fetch_enrollments().await?;
        let mut children = Vec::new();

        if let Some(latest) = Self::latest_term_dir(&courses) {
            let target = format!("{}/{}", self.i18n.dir_terms(), latest);
            let (ino, ft) = self.upsert_node(
                "current".to_string(),
                ROOT_INO,
                NodeKind::CurrentSymlink { target },
                self.mount_time,
            );
            children.push(DirChild {
                name: self.i18n.dir_current().to_string(),
                ino,
                file_type: ft,
            });
        }

        let (terms_ino, terms_ft) = self.upsert_node(
            "terms".to_string(),
            ROOT_INO,
            NodeKind::TermsDir,
            self.mount_time,
        );
        children.push(DirChild {
            name: self.i18n.dir_terms().to_string(),
            ino: terms_ino,
            file_type: terms_ft,
        });

        Ok(children)
    }

    async fn load_terms_children(&self) -> anyhow::Result<Vec<DirChild>> {
        let courses = self.fetch_enrollments().await?;
        let latest = Self::latest_term_dir(&courses);
        let terms_ino = *self.key_to_ino.read().get("terms").unwrap_or(&ROOT_INO);

        let mut term_dirs: Vec<(String, i32)> = Vec::new();
        let mut seen = HashSet::new();
        let mut has_uncategorized = false;

        for c in &courses {
            if let Some(ref td) = c.term_dir_name {
                if seen.insert(td.clone()) {
                    term_dirs.push((td.clone(), c.term_sort_key));
                }
            } else {
                has_uncategorized = true;
            }
        }

        term_dirs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let mut children = Vec::new();
        for (td, _) in term_dirs {
            let is_current = latest.as_deref() == Some(td.as_str());
            let (ino, ft) = self.upsert_node(
                format!("term:{td}"),
                terms_ino,
                NodeKind::TermDir {
                    term_key: td.clone(),
                    is_current,
                },
                self.mount_time,
            );
            children.push(DirChild {
                name: td,
                ino,
                file_type: ft,
            });
        }

        if has_uncategorized {
            let (ino, ft) = self.upsert_node(
                "term:__uncategorized__".to_string(),
                terms_ino,
                NodeKind::TermDir {
                    term_key: "__uncategorized__".to_string(),
                    is_current: false,
                },
                self.mount_time,
            );
            children.push(DirChild {
                name: self.i18n.dir_uncategorized().to_string(),
                ino,
                file_type: ft,
            });
        }

        Ok(children)
    }

    async fn load_term_courses(
        &self,
        parent_ino: u64,
        term_key: &str,
        is_current: bool,
    ) -> anyhow::Result<Vec<DirChild>> {
        let courses = self.fetch_enrollments().await?;
        let mut matching: Vec<&Course> = courses
            .iter()
            .filter(|c| match &c.term_dir_name {
                Some(td) => td == term_key,
                None => term_key == "__uncategorized__",
            })
            .collect();
        matching.sort_by(|a, b| a.title.cmp(&b.title).then_with(|| a.id.cmp(&b.id)));

        let mut used = HashMap::new();
        let mut children = Vec::new();
        for c in matching {
            let name = deduplicate_name(sanitize_filename(&c.title), false, &mut used);
            let (ino, ft) = self.upsert_node(
                format!("course:{}", c.id),
                parent_ino,
                NodeKind::CourseDir {
                    course_id: c.id.clone(),
                    is_current,
                },
                self.mount_time,
            );
            children.push(DirChild {
                name,
                ino,
                file_type: ft,
            });
        }
        Ok(children)
    }

    fn load_course_sections(
        &self,
        parent_ino: u64,
        course_id: &str,
        is_current: bool,
    ) -> Vec<DirChild> {
        let mut children = Vec::new();

        let (c_ino, c_ft) = self.upsert_node(
            format!("course:{course_id}:contents"),
            parent_ino,
            NodeKind::ContentsRoot {
                course_id: course_id.to_string(),
                is_current,
            },
            self.mount_time,
        );
        children.push(DirChild {
            name: self.i18n.dir_contents().to_string(),
            ino: c_ino,
            file_type: c_ft,
        });

        let (a_ino, a_ft) = self.upsert_node(
            format!("course:{course_id}:assignments"),
            parent_ino,
            NodeKind::AssignmentsDir {
                course_id: course_id.to_string(),
                is_current,
            },
            self.mount_time,
        );
        children.push(DirChild {
            name: self.i18n.dir_assignments().to_string(),
            ino: a_ino,
            file_type: a_ft,
        });

        let (n_ino, n_ft) = self.upsert_node(
            format!("course:{course_id}:announcements"),
            parent_ino,
            NodeKind::AnnouncementsDir {
                course_id: course_id.to_string(),
                is_current,
            },
            self.mount_time,
        );
        children.push(DirChild {
            name: self.i18n.dir_announcements().to_string(),
            ino: n_ino,
            file_type: n_ft,
        });

        let (g_ino, g_ft) = self.upsert_node(
            format!("course:{course_id}:grades"),
            parent_ino,
            NodeKind::LazyGradesFile {
                course_id: course_id.to_string(),
                is_current,
                cached: None,
                fetched_at: None,
            },
            self.mount_time,
        );
        children.push(DirChild {
            name: self.i18n.file_grades().to_string(),
            ino: g_ino,
            file_type: g_ft,
        });

        children
    }

    async fn fetch_contents_cached(
        &self,
        course_id: &str,
        parent_id: Option<&str>,
        is_current: bool,
    ) -> anyhow::Result<Vec<CourseContent>> {
        let key = format!(
            "contents:{course_id}:{}",
            parent_id.unwrap_or("root")
        );
        let ttl = self.ttl_for(is_current).as_secs();
        if let Some(cached) = self.cache.get_json::<Vec<CourseContent>>(&key, ttl) {
            return Ok(cached);
        }
        match self.bb.contents(course_id, parent_id).await {
            Ok(fresh) => {
                self.cache.put_json(&key, &fresh);
                Ok(fresh)
            }
            Err(e) => {
                if let Some(stale) = self.cache.get_json_stale::<Vec<CourseContent>>(&key) {
                    log::warn!("contents fetch failed for {course_id}: {e}; serving stale cache");
                    Ok(stale)
                } else {
                    Err(e)
                }
            }
        }
    }

    async fn load_content_folder(
        &self,
        parent_ino: u64,
        course_id: &str,
        parent_id: Option<&str>,
        depth: usize,
        is_current: bool,
        folder_readme: Option<Vec<u8>>,
    ) -> anyhow::Result<Vec<DirChild>> {
        let items = self
            .fetch_contents_cached(course_id, parent_id, is_current)
            .await?;

        let has_assignment = items.iter().any(|i| i.kind == ContentKind::Assignment);
        let assignment_names: HashMap<String, String> = if has_assignment {
            self.fetch_course_assignments(course_id, is_current)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|a| (a.content.id, a.canonical_name))
                .collect()
        } else {
            HashMap::new()
        };

        let mut children = Vec::new();
        let mut used = HashMap::new();

        if let Some(readme) = folder_readme {
            let rname = self.i18n.file_readme().to_string();
            let _ = deduplicate_name(rname.clone(), true, &mut used);
            let (ino, ft) = self.upsert_node(
                format!(
                    "course:{course_id}:folder_readme:{}",
                    parent_id.unwrap_or("root")
                ),
                parent_ino,
                NodeKind::VirtualFile {
                    content: Arc::new(readme),
                },
                self.mount_time,
            );
            children.push(DirChild {
                name: rname,
                ino,
                file_type: ft,
            });
        }

        let total = items.len();
        for (idx, item) in items.into_iter().enumerate() {
            let ordered = format_ordered_name(idx + 1, total, &item.title);
            let name = deduplicate_name(ordered, false, &mut used);
            let mtime = item
                .modified
                .map(|dt| UNIX_EPOCH + Duration::from_secs(dt.timestamp().max(0) as u64))
                .unwrap_or(self.mount_time);

            if item.kind == ContentKind::Assignment {
                if let Some(canonical) = assignment_names.get(&item.id) {
                    let prefix = "../".repeat(depth);
                    let target = format!("{prefix}{}/{canonical}", self.i18n.dir_assignments());
                    let (ino, ft) = self.upsert_node(
                        format!("course:{course_id}:content_assign_link:{}", item.id),
                        parent_ino,
                        NodeKind::Symlink { target },
                        mtime,
                    );
                    children.push(DirChild {
                        name,
                        ino,
                        file_type: ft,
                    });
                    continue;
                }
            }

            if item.kind.is_container() {
                let readme = if item.has_readme_info() {
                    Some(render_content_readme(&item, self.i18n).into_bytes())
                } else {
                    None
                };
                let (ino, ft) = self.upsert_node(
                    format!("course:{course_id}:folder:{}", item.id),
                    parent_ino,
                    NodeKind::ContentFolder {
                        course_id: course_id.to_string(),
                        content_id: item.id,
                        depth: depth + 1,
                        is_current,
                        readme,
                    },
                    mtime,
                );
                children.push(DirChild {
                    name,
                    ino,
                    file_type: ft,
                });
            } else {
                // Non-flattening: every item keeps its own ordered directory (`01-Title/`).
                let (ino, ft) = self.upsert_node(
                    format!("course:{course_id}:item:{}", item.id),
                    parent_ino,
                    NodeKind::ContentItemDir {
                        course_id: course_id.to_string(),
                        content_id: item.id.clone(),
                        is_current,
                        item,
                    },
                    mtime,
                );
                children.push(DirChild {
                    name,
                    ino,
                    file_type: ft,
                });
            }
        }

        Ok(children)
    }

    async fn load_content_item_dir(
        &self,
        parent_ino: u64,
        course_id: &str,
        content_id: &str,
        item: &CourseContent,
        is_current: bool,
    ) -> Vec<DirChild> {
        let files = item.all_files();
        let mut children = Vec::new();
        let mut used = HashMap::new();
        let mtime = item
            .modified
            .map(|dt| UNIX_EPOCH + Duration::from_secs(dt.timestamp().max(0) as u64))
            .unwrap_or(self.mount_time);

        if item.has_readme_info() || files.is_empty() {
            let md = render_content_readme(item, self.i18n).into_bytes();
            let rname = deduplicate_name(self.i18n.file_readme().to_string(), true, &mut used);
            let (ino, ft) = self.upsert_node(
                format!("course:{course_id}:item_readme:{content_id}"),
                parent_ino,
                NodeKind::VirtualFile {
                    content: Arc::new(md),
                },
                mtime,
            );
            children.push(DirChild {
                name: rname,
                ino,
                file_type: ft,
            });
        }

        let head_ttl = self.ttl_for(is_current).as_secs();
        let resolved = self.resolve_files_metadata(&files, head_ttl).await;

        for (idx, (file, size_opt, head_mtime)) in resolved.into_iter().enumerate() {
            let fname = deduplicate_name(sanitize_filename(&file.name), true, &mut used);
            let f_mtime = head_mtime
                .filter(|&ts| ts > 0)
                .map(|ts| UNIX_EPOCH + Duration::from_secs(ts as u64))
                .unwrap_or(mtime);
            let (ino, ft) = self.upsert_node(
                format!("course:{course_id}:item_file:{content_id}:{idx}"),
                parent_ino,
                NodeKind::RemoteFile {
                    url: file.url,
                    size: size_opt,
                    size_known: size_opt.is_some(),
                },
                f_mtime,
            );
            children.push(DirChild {
                name: fname,
                ino,
                file_type: ft,
            });
        }

        children
    }

    async fn resolve_files_metadata(
        &self,
        files: &[ContentFile],
        ttl_secs: u64,
    ) -> Vec<(ContentFile, Option<u64>, Option<i64>)> {
        let futs = files.iter().map(|f| {
            let f = f.clone();
            async move {
                if let Some(sz) = f.size {
                    return (f, Some(sz), None);
                }
                let head = self.cache.resolve_head(&self.bb, &f.url, ttl_secs).await;
                (f, head.size, head.mtime)
            }
        });
        join_all(futs).await
    }

    async fn fetch_course_assignments(
        &self,
        course_id: &str,
        is_current: bool,
    ) -> anyhow::Result<Vec<IndexedAssignment>> {
        let cache_key = format!("assignments:{course_id}");
        let ttl = self.ttl_for(is_current).as_secs();
        if let Some(cached) = self.cache.get_json::<Vec<IndexedAssignment>>(&cache_key, ttl) {
            return Ok(cached);
        }

        let lock = self.assignment_index_lock(course_id);
        let _guard = lock.lock().await;

        if let Some(cached) = self.cache.get_json::<Vec<IndexedAssignment>>(&cache_key, ttl) {
            return Ok(cached);
        }

        // BFS through the course content tree (using cached folders where available).
        let mut assignments = Vec::new();
        let mut visited_folders = HashSet::new();
        let mut queue: VecDeque<Option<String>> = VecDeque::new();
        queue.push_back(None);

        while let Some(folder_id) = queue.pop_front() {
            let items = match self
                .fetch_contents_cached(course_id, folder_id.as_deref(), is_current)
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    log::debug!(
                        "assignment crawl skipped folder {:?} in {course_id}: {e}",
                        folder_id
                    );
                    continue;
                }
            };
            for item in items {
                if item.kind == ContentKind::Assignment {
                    assignments.push(item);
                } else if item.kind.is_container() && visited_folders.insert(item.id.clone()) {
                    queue.push_back(Some(item.id));
                }
            }
        }

        assignments.sort_by(|a, b| match (a.due_date, b.due_date) {
            (Some(la), Some(lb)) if la != lb => la.cmp(&lb),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            _ => a.position.cmp(&b.position).then_with(|| a.title.cmp(&b.title)),
        });

        let total = assignments.len();
        let mut used = HashMap::new();
        let indexed: Vec<IndexedAssignment> = assignments
            .into_iter()
            .enumerate()
            .map(|(idx, content)| {
                let ordered = format_ordered_name(idx + 1, total, &content.title);
                let canonical_name = deduplicate_name(ordered, false, &mut used);
                IndexedAssignment {
                    canonical_name,
                    content,
                }
            })
            .collect();

        self.cache.put_json(&cache_key, &indexed);
        Ok(indexed)
    }

    async fn load_assignments_dir(
        &self,
        parent_ino: u64,
        course_id: &str,
        is_current: bool,
    ) -> anyhow::Result<Vec<DirChild>> {
        let indexed = self.fetch_course_assignments(course_id, is_current).await?;
        let mut children = Vec::new();
        for entry in indexed {
            let mtime = entry
                .content
                .modified
                .map(|dt| UNIX_EPOCH + Duration::from_secs(dt.timestamp().max(0) as u64))
                .unwrap_or(self.mount_time);
            let (ino, ft) = self.upsert_node(
                format!("course:{course_id}:assignment:{}", entry.content.id),
                parent_ino,
                NodeKind::AssignmentDir {
                    course_id: course_id.to_string(),
                    content_id: entry.content.id.clone(),
                    is_current,
                    item: entry.content,
                },
                mtime,
            );
            children.push(DirChild {
                name: entry.canonical_name,
                ino,
                file_type: ft,
            });
        }
        Ok(children)
    }

    async fn fetch_grades_cached(
        &self,
        course_id: &str,
        is_current: bool,
    ) -> anyhow::Result<CourseGrade> {
        let key = format!("grades:{course_id}");
        let ttl = self.ttl_for(is_current).as_secs();
        if let Some(cached) = self.cache.get_json::<CourseGrade>(&key, ttl) {
            return Ok(cached);
        }
        match self.bb.course_grade(course_id).await {
            Ok(fresh) => {
                self.cache.put_json(&key, &fresh);
                Ok(fresh)
            }
            Err(e) => {
                if let Some(stale) = self.cache.get_json_stale::<CourseGrade>(&key) {
                    Ok(stale)
                } else {
                    Err(e)
                }
            }
        }
    }

    async fn populate_grades_file(
        &self,
        ino: u64,
        course_id: &str,
        is_current: bool,
    ) -> anyhow::Result<Arc<Vec<u8>>> {
        let grades = self.fetch_grades_cached(course_id, is_current).await?;
        let course = self
            .courses_index
            .read()
            .get(course_id)
            .cloned()
            .unwrap_or_else(|| Course {
                id: course_id.to_string(),
                external_id: course_id.to_string(),
                name: course_id.to_string(),
                title: course_id.to_string(),
                description: String::new(),
                term_id: None,
                term_name: None,
                term_dir_name: None,
                term_sort_key: 0,
                role: crate::models::CourseRole::Student,
                is_available: true,
            });
        let md = Arc::new(render_grades(&course, &grades, self.i18n).into_bytes());
        let mut nodes = self.nodes.write();
        if let Some(n) = nodes.get_mut(&ino) {
            if let NodeKind::LazyGradesFile {
                cached, fetched_at, ..
            } = &mut n.kind
            {
                *cached = Some(md.clone());
                *fetched_at = Some(Instant::now());
            }
        }
        Ok(md)
    }

    async fn load_assignment_dir(
        &self,
        parent_ino: u64,
        course_id: &str,
        content_id: &str,
        item: &CourseContent,
        is_current: bool,
    ) -> Vec<DirChild> {
        let grade_match: Option<GradeItem> = self
            .fetch_grades_cached(course_id, is_current)
            .await
            .ok()
            .and_then(|cg| {
                cg.items.into_iter().find(|g| {
                    g.column.content_id.as_deref() == Some(content_id)
                        || item
                            .grade_column_id
                            .as_deref()
                            .is_some_and(|cid| g.column.id == cid)
                })
            });

        let column_id = item
            .grade_column_id
            .clone()
            .or_else(|| grade_match.as_ref().map(|g| g.column.id.clone()));

        let info_md = render_assignment_info(item, grade_match.as_ref(), self.i18n).into_bytes();
        let mtime = item
            .modified
            .map(|dt| UNIX_EPOCH + Duration::from_secs(dt.timestamp().max(0) as u64))
            .unwrap_or(self.mount_time);

        let mut children = Vec::new();

        let (info_ino, info_ft) = self.upsert_node(
            format!("course:{course_id}:assignment_info:{content_id}"),
            parent_ino,
            NodeKind::VirtualFile {
                content: Arc::new(info_md),
            },
            mtime,
        );
        children.push(DirChild {
            name: self.i18n.file_info().to_string(),
            ino: info_ino,
            file_type: info_ft,
        });

        let (att_ino, att_ft) = self.upsert_node(
            format!("course:{course_id}:assignment_atts:{content_id}"),
            parent_ino,
            NodeKind::AssignmentAttachmentsDir {
                course_id: course_id.to_string(),
                content_id: content_id.to_string(),
                is_current,
                item: item.clone(),
            },
            mtime,
        );
        children.push(DirChild {
            name: self.i18n.dir_attachments().to_string(),
            ino: att_ino,
            file_type: att_ft,
        });

        let (sub_ino, sub_ft) = self.upsert_node(
            format!("course:{course_id}:assignment_subs:{content_id}"),
            parent_ino,
            NodeKind::AssignmentSubmissionsDir {
                course_id: course_id.to_string(),
                content_id: content_id.to_string(),
                column_id,
                is_current,
            },
            mtime,
        );
        children.push(DirChild {
            name: self.i18n.dir_submissions().to_string(),
            ino: sub_ino,
            file_type: sub_ft,
        });

        children
    }

    async fn load_assignment_attachments(
        &self,
        parent_ino: u64,
        course_id: &str,
        content_id: &str,
        item: &CourseContent,
        is_current: bool,
    ) -> Vec<DirChild> {
        let mut files = item.all_files();
        let mut seen: HashSet<String> = files.iter().map(|f| f.url.clone()).collect();

        // Also check the legacy uploadAssignment page for any teacher attachments not in listContent.
        let cache_key = format!("upload_atts:{course_id}:{content_id}");
        let ttl = self.ttl_for(is_current).as_secs();
        let extra = if let Some(cached) = self.cache.get_json::<Vec<ContentFile>>(&cache_key, ttl) {
            cached
        } else {
            match self.bb.assignment_upload_attachments(course_id, content_id).await {
                Ok(v) => {
                    self.cache.put_json(&cache_key, &v);
                    v
                }
                Err(_) => self.cache.get_json_stale(&cache_key).unwrap_or_default(),
            }
        };

        for att in extra {
            if seen.insert(att.url.clone()) {
                files.push(att);
            }
        }

        let resolved = self.resolve_files_metadata(&files, ttl).await;
        let mut used = HashMap::new();
        let mut children = Vec::new();
        for (idx, (file, size_opt, head_mtime)) in resolved.into_iter().enumerate() {
            let fname = deduplicate_name(sanitize_filename(&file.name), true, &mut used);
            let f_mtime = head_mtime
                .filter(|&ts| ts > 0)
                .map(|ts| UNIX_EPOCH + Duration::from_secs(ts as u64))
                .unwrap_or(self.mount_time);
            let (ino, ft) = self.upsert_node(
                format!("course:{course_id}:assignment_att_file:{content_id}:{idx}"),
                parent_ino,
                NodeKind::RemoteFile {
                    url: file.url,
                    size: size_opt,
                    size_known: size_opt.is_some(),
                },
                f_mtime,
            );
            children.push(DirChild {
                name: fname,
                ino,
                file_type: ft,
            });
        }
        children
    }

    async fn load_assignment_submissions(
        &self,
        parent_ino: u64,
        course_id: &str,
        content_id: &str,
        column_id: Option<&str>,
        is_current: bool,
    ) -> anyhow::Result<Vec<DirChild>> {
        let Some(col_id) = column_id else {
            return Ok(Vec::new());
        };
        let cache_key = format!("attempts:{course_id}:{content_id}:{col_id}");
        let ttl = self.ttl_for(is_current).as_secs();
        let attempts = if let Some(cached) =
            self.cache.get_json::<Vec<AssignmentAttempt>>(&cache_key, ttl)
        {
            cached
        } else {
            match self
                .bb
                .assignment_attempts(course_id, content_id, col_id)
                .await
            {
                Ok(fresh) => {
                    self.cache.put_json(&cache_key, &fresh);
                    fresh
                }
                Err(e) => {
                    if let Some(stale) = self.cache.get_json_stale(&cache_key) {
                        stale
                    } else {
                        log::debug!("attempts load failed: {e}");
                        Vec::new()
                    }
                }
            }
        };

        let mut used = HashMap::new();
        let mut children = Vec::new();
        for (idx, attempt) in attempts.into_iter().enumerate() {
            let date_prefix = attempt.submitted_at.map(format_local_date);
            let dir_name = deduplicate_name(
                self.i18n.format_attempt_dir(idx + 1, date_prefix.as_deref()),
                false,
                &mut used,
            );
            let mtime = attempt
                .submitted_at
                .map(|dt| UNIX_EPOCH + Duration::from_secs(dt.timestamp().max(0) as u64))
                .unwrap_or(self.mount_time);
            let (ino, ft) = self.upsert_node(
                format!("course:{course_id}:attempt:{content_id}:{}", attempt.id),
                parent_ino,
                NodeKind::AssignmentAttemptDir {
                    course_id: course_id.to_string(),
                    attempt,
                    is_current,
                },
                mtime,
            );
            children.push(DirChild {
                name: dir_name,
                ino,
                file_type: ft,
            });
        }
        Ok(children)
    }

    async fn load_assignment_attempt_dir(
        &self,
        parent_ino: u64,
        course_id: &str,
        attempt: &AssignmentAttempt,
        is_current: bool,
    ) -> Vec<DirChild> {
        let mut children = Vec::new();
        let mut used = HashMap::new();
        let mtime = attempt
            .submitted_at
            .map(|dt| UNIX_EPOCH + Duration::from_secs(dt.timestamp().max(0) as u64))
            .unwrap_or(self.mount_time);

        let fb_md = render_attempt_feedback(attempt, self.i18n).into_bytes();
        let fb_name = deduplicate_name(self.i18n.file_feedback().to_string(), true, &mut used);
        let (fb_ino, fb_ft) = self.upsert_node(
            format!("course:{course_id}:attempt_fb:{}", attempt.id),
            parent_ino,
            NodeKind::VirtualFile {
                content: Arc::new(fb_md),
            },
            mtime,
        );
        children.push(DirChild {
            name: fb_name,
            ino: fb_ino,
            file_type: fb_ft,
        });

        let single_file_size = if attempt.files.len() == 1 {
            attempt.submission_size
        } else {
            None
        };
        let files: Vec<ContentFile> = attempt
            .files
            .iter()
            .map(|f| ContentFile {
                name: f.name.clone(),
                mime_type: None,
                url: f.url.clone(),
                size: single_file_size,
            })
            .collect();
        let ttl = self.ttl_for(is_current).as_secs();
        let resolved = self.resolve_files_metadata(&files, ttl).await;

        for (idx, (file, size_opt, head_mtime)) in resolved.into_iter().enumerate() {
            let fname = deduplicate_name(sanitize_filename(&file.name), true, &mut used);
            let f_mtime = head_mtime
                .filter(|&ts| ts > 0)
                .map(|ts| UNIX_EPOCH + Duration::from_secs(ts as u64))
                .unwrap_or(mtime);
            let (ino, ft) = self.upsert_node(
                format!("course:{course_id}:attempt_file:{}:{idx}", attempt.id),
                parent_ino,
                NodeKind::RemoteFile {
                    url: file.url,
                    size: size_opt,
                    size_known: size_opt.is_some(),
                },
                f_mtime,
            );
            children.push(DirChild {
                name: fname,
                ino,
                file_type: ft,
            });
        }
        children
    }

    async fn load_announcements_dir(
        &self,
        parent_ino: u64,
        course_id: &str,
        is_current: bool,
    ) -> anyhow::Result<Vec<DirChild>> {
        let key = format!("announcements:{course_id}");
        let ttl = self.ttl_for(is_current).as_secs();
        let anns = if let Some(cached) = self.cache.get_json::<Vec<Announcement>>(&key, ttl) {
            cached
        } else {
            match self.bb.announcements(course_id).await {
                Ok(fresh) => {
                    self.cache.put_json(&key, &fresh);
                    fresh
                }
                Err(e) => {
                    if let Some(stale) = self.cache.get_json_stale::<Vec<Announcement>>(&key) {
                        stale
                    } else {
                        return Err(e);
                    }
                }
            }
        };

        let mut used = HashMap::new();
        let mut children = Vec::new();
        for ann in anns {
            let date_str = format_local_date(ann.created);
            let clean_title = sanitize_filename(&ann.title);
            let base = format!("{date_str}_{clean_title}.md");
            let fname = deduplicate_name(base, true, &mut used);
            let md = render_announcement(&ann, self.i18n).into_bytes();
            let mtime = UNIX_EPOCH + Duration::from_secs(ann.created.timestamp().max(0) as u64);
            let (ino, ft) = self.upsert_node(
                format!("course:{course_id}:ann:{}", ann.id),
                parent_ino,
                NodeKind::VirtualFile {
                    content: Arc::new(md),
                },
                mtime,
            );
            children.push(DirChild {
                name: fname,
                ino,
                file_type: ft,
            });
        }
        Ok(children)
    }
}

pub enum OpenFileBacking {
    Memory(Arc<Vec<u8>>),
    DiskFile {
        path: PathBuf,
        size: u64,
        direct_io: bool,
    },
}

fn node_course_id(kind: &NodeKind) -> Option<&str> {
    match kind {
        NodeKind::CourseDir { course_id, .. }
        | NodeKind::ContentsRoot { course_id, .. }
        | NodeKind::ContentFolder { course_id, .. }
        | NodeKind::ContentItemDir { course_id, .. }
        | NodeKind::AssignmentsDir { course_id, .. }
        | NodeKind::AssignmentDir { course_id, .. }
        | NodeKind::AssignmentAttachmentsDir { course_id, .. }
        | NodeKind::AssignmentSubmissionsDir { course_id, .. }
        | NodeKind::AssignmentAttemptDir { course_id, .. }
        | NodeKind::AnnouncementsDir { course_id, .. }
        | NodeKind::LazyGradesFile { course_id, .. } => Some(course_id.as_str()),
        _ => None,
    }
}
