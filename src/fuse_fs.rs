use crate::vfs::{FsFileType, OpenFileBacking, ROOT_INO, Vfs};
use anyhow::Context as _;
use fuser::asynchronous::{
    AsyncAdapter, AsyncFilesystem, AttrResponse, DirEntList, DirEntListBuilder, EntryResponse,
    OpenResponse, ReadResponse, RequestContext, Result as FuseResult, StatfsResponse,
};
use fuser::{
    BackgroundSession, Config as FuseConfig, Errno, FileHandle, FileType, FopenFlags, Generation,
    INodeNo, LockOwner, MountOption, OpenAccMode, OpenFlags,
};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::runtime::Handle;

const KERNEL_ATTR_TTL: Duration = Duration::from_secs(5);
const KERNEL_ENTRY_TTL: Duration = Duration::from_secs(5);

enum OpenHandle {
    Memory(Arc<Vec<u8>>),
    Disk { file: Arc<File>, size: u64 },
}

struct BlackboardFs {
    vfs: Arc<Vfs>,
    next_fh: AtomicU64,
    handles: RwLock<HashMap<u64, OpenHandle>>,
}

impl BlackboardFs {
    fn new(vfs: Arc<Vfs>) -> Self {
        Self {
            vfs,
            next_fh: AtomicU64::new(1),
            handles: RwLock::new(HashMap::new()),
        }
    }
}

impl AsyncFilesystem for BlackboardFs {
    async fn lookup(
        &self,
        context: &RequestContext,
        parent: INodeNo,
        name: &OsStr,
    ) -> FuseResult<EntryResponse> {
        let Some(name_str) = name.to_str() else {
            return Err(Errno::ENOENT);
        };
        let res = context
            .interruptible(self.vfs.lookup(parent.0, name_str))
            .await?;
        match res {
            Ok(Some(attr)) => Ok(EntryResponse::new(
                KERNEL_ATTR_TTL,
                KERNEL_ENTRY_TTL,
                attr.to_fuser_attr(),
                Generation(0),
            )),
            Ok(None) => Err(Errno::ENOENT),
            Err(e) => {
                log::warn!("lookup({}, {:?}) error: {e:#}", parent.0, name_str);
                Err(Errno::EIO)
            }
        }
    }

    async fn getattr(
        &self,
        context: &RequestContext,
        ino: INodeNo,
        _file_handle: Option<FileHandle>,
    ) -> FuseResult<AttrResponse> {
        let attr = context.interruptible(self.vfs.getattr(ino.0)).await?;
        match attr {
            Some(attr) => Ok(AttrResponse::new(KERNEL_ATTR_TTL, attr.to_fuser_attr())),
            None => Err(Errno::ENOENT),
        }
    }

    async fn readlink(&self, _context: &RequestContext, ino: INodeNo) -> FuseResult<PathBuf> {
        match self.vfs.readlink(ino.0).await {
            Some(target) => Ok(PathBuf::from(target)),
            None => Err(Errno::EINVAL),
        }
    }

    async fn readdir(
        &self,
        context: &RequestContext,
        ino: INodeNo,
        _file_handle: FileHandle,
        offset: u64,
        mut builder: DirEntListBuilder,
    ) -> FuseResult<DirEntList> {
        let Some(node) = self.vfs.get_node(ino.0) else {
            return Err(Errno::ENOENT);
        };
        if node.file_type() != FsFileType::Directory {
            return Err(Errno::ENOTDIR);
        }

        let children = match context.interruptible(self.vfs.list_dir(ino.0)).await? {
            Ok(list) => list,
            Err(e) => {
                log::warn!("readdir({}) error: {e:#}", ino.0);
                return Err(Errno::EIO);
            }
        };

        let mut all: Vec<(u64, String, FileType)> = Vec::with_capacity(children.len() + 2);
        all.push((ino.0, ".".to_string(), FileType::Directory));
        all.push((
            node.parent.max(ROOT_INO),
            "..".to_string(),
            FileType::Directory,
        ));
        for ch in children {
            all.push((ch.ino, ch.name, ch.file_type.to_fuser()));
        }

        for (i, (entry_ino, name, ft)) in all.into_iter().enumerate().skip(offset as usize) {
            let next_offset = (i + 1) as u64;
            if builder
                .add(next_offset, &name, INodeNo(entry_ino), ft)
                .is_err()
            {
                break;
            }
        }

        Ok(builder.build())
    }

    async fn open(
        &self,
        context: &RequestContext,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
    ) -> FuseResult<OpenResponse> {
        if flags.acc_mode() != OpenAccMode::O_RDONLY {
            return Err(Errno::EROFS);
        }

        let backing = match context.interruptible(self.vfs.open_file(ino.0)).await? {
            Ok(b) => b,
            Err(e) => {
                log::warn!("open({}) error: {e:#}", ino.0);
                return Err(Errno::EIO);
            }
        };

        let (handle, fopen_flags) = match backing {
            OpenFileBacking::Memory(bytes) => {
                (OpenHandle::Memory(bytes), FopenFlags::FOPEN_KEEP_CACHE)
            }
            OpenFileBacking::DiskFile {
                path,
                size,
                direct_io,
            } => {
                let open_path = path.clone();
                let file = tokio::task::spawn_blocking(move || File::open(&open_path))
                    .await
                    .map_err(|_| Errno::EIO)?
                    .map_err(|e| {
                        log::warn!("open cached blob {} failed: {e}", path.display());
                        Errno::EIO
                    })?;
                let ff = if direct_io {
                    FopenFlags::FOPEN_DIRECT_IO
                } else {
                    FopenFlags::FOPEN_KEEP_CACHE
                };
                (
                    OpenHandle::Disk {
                        file: Arc::new(file),
                        size,
                    },
                    ff,
                )
            }
        };

        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        self.handles.write().insert(fh, handle);
        Ok(OpenResponse::new(FileHandle(fh), fopen_flags))
    }

    async fn read(
        &self,
        context: &RequestContext,
        _ino: INodeNo,
        file_handle: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
    ) -> FuseResult<ReadResponse> {
        let handle_ref = {
            let handles = self.handles.read();
            match handles.get(&file_handle.0) {
                Some(OpenHandle::Memory(bytes)) => OpenHandle::Memory(bytes.clone()),
                Some(OpenHandle::Disk { file, size }) => OpenHandle::Disk {
                    file: file.clone(),
                    size: *size,
                },
                None => return Err(Errno::EBADF),
            }
        };

        match handle_ref {
            OpenHandle::Memory(bytes) => {
                let start = (offset as usize).min(bytes.len());
                let end = start.saturating_add(size as usize).min(bytes.len());
                Ok(ReadResponse::new(bytes[start..end].to_vec()))
            }
            OpenHandle::Disk { file, size: total } => {
                if offset >= total {
                    return Ok(ReadResponse::new(Vec::<u8>::new()));
                }
                let to_read = (size as u64).min(total - offset) as usize;
                let data = context
                    .interruptible(tokio::task::spawn_blocking(
                        move || -> std::io::Result<Vec<u8>> {
                            let mut buf = vec![0u8; to_read];
                            let mut filled = 0usize;
                            while filled < to_read {
                                let n = file.read_at(&mut buf[filled..], offset + filled as u64)?;
                                if n == 0 {
                                    break;
                                }
                                filled += n;
                            }
                            buf.truncate(filled);
                            Ok(buf)
                        },
                    ))
                    .await?
                    .map_err(|_| Errno::EIO)?
                    .map_err(|e| {
                        log::warn!("read_at error: {e}");
                        Errno::EIO
                    })?;
                Ok(ReadResponse::new(data))
            }
        }
    }

    async fn release(
        &self,
        _ino: INodeNo,
        file_handle: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
    ) -> FuseResult<()> {
        self.handles.write().remove(&file_handle.0);
        Ok(())
    }

    async fn statfs(&self, _context: &RequestContext, _ino: INodeNo) -> FuseResult<StatfsResponse> {
        let mut resp = StatfsResponse::default();
        resp.bsize = 4096;
        resp.frsize = 4096;
        resp.namelen = 255;
        resp.blocks = 1_048_576;
        resp.bfree = 0;
        resp.bavail = 0;
        resp.files = self.vfs.inode_count() as u64;
        resp.ffree = 0;
        Ok(resp)
    }

    async fn getxattr(
        &self,
        _context: &RequestContext,
        _ino: INodeNo,
        _name: &OsStr,
    ) -> FuseResult<Vec<u8>> {
        Err(Errno::NO_XATTR)
    }

    async fn listxattr(
        &self,
        _context: &RequestContext,
        _ino: INodeNo,
    ) -> FuseResult<Vec<OsString>> {
        Ok(Vec::new())
    }
}

pub struct FuseMount {
    session: Option<BackgroundSession>,
}

impl FuseMount {
    pub fn mount(
        vfs: Arc<Vfs>,
        rt: Handle,
        mount_point: &Path,
        volume_name: &str,
    ) -> anyhow::Result<Self> {
        let mut fuse_cfg = FuseConfig::default();
        let mut opts = vec![
            MountOption::RO,
            MountOption::NoDev,
            MountOption::NoSuid,
            MountOption::FSName("3bfuse".to_string()),
        ];

        #[cfg(target_os = "macos")]
        {
            // fuser 0.23 mounts via macFUSE's FSKit backend (MFMount.framework, macFUSE 5.5.0+).
            opts.push(MountOption::CUSTOM(format!("volname={volume_name}")));
            opts.push(MountOption::CUSTOM("noappledouble".to_string()));
            opts.push(MountOption::CUSTOM("noapplexattr".to_string()));
        }

        #[cfg(target_os = "linux")]
        {
            let _ = volume_name;
            opts.push(MountOption::Subtype("3bfuse".to_string()));
            opts.push(MountOption::AutoUnmount);
        }

        fuse_cfg.mount_options = opts;
        fuse_cfg.n_threads = Some(4);

        let fs = BlackboardFs::new(vfs.clone());
        let adapter = AsyncAdapter::with_runtime(fs, rt);
        let session = fuser::spawn_mount(adapter, mount_point, &fuse_cfg)
            .with_context(|| format!("mount FUSE at {}", mount_point.display()))?;

        // Attach kernel notifier so background SWR refreshes & `3bfuse refresh` invalidate caches.
        vfs.set_notifier(session.notifier());

        Ok(Self {
            session: Some(session),
        })
    }

    pub fn unmount(mut self) {
        if let Some(session) = self.session.take() {
            drop(session);
        }
    }
}

impl Drop for FuseMount {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            drop(session);
        }
    }
}
