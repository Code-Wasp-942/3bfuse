use crate::vfs::{FsAttr, FsFileType, OpenFileBacking, ROOT_INO, Vfs};
use anyhow::Context as _;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs::File;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use tokio::runtime::Handle;

#[repr(C)]
pub struct BbStat {
    pub ino: u64,
    pub size: u64,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime_sec: i64,
}

impl From<FsAttr> for BbStat {
    fn from(a: FsAttr) -> Self {
        Self {
            ino: a.ino,
            size: a.size,
            mode: a.unix_mode(),
            nlink: a.nlink,
            uid: a.uid,
            gid: a.gid,
            mtime_sec: a.mtime_secs(),
        }
    }
}

#[repr(C)]
pub struct BbDirCtx {
    _private: [u8; 0],
}

#[repr(C)]
struct BbFuseHandle {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn bb_dir_add(dir_ctx: *mut BbDirCtx, name: *const c_char, st: *const BbStat) -> c_int;
    fn bb_fuse_mount(
        argc: c_int,
        argv: *mut *mut c_char,
        mountpoint: *const c_char,
        ctx: *mut c_void,
    ) -> *mut BbFuseHandle;
    fn bb_fuse_loop(h: *mut BbFuseHandle) -> c_int;
    fn bb_fuse_exit(h: *mut BbFuseHandle);
    fn bb_fuse_cleanup(h: *mut BbFuseHandle);
}

enum OpenHandle {
    Memory(Arc<Vec<u8>>),
    Disk { file: Arc<File>, size: u64 },
}

struct FsContext {
    vfs: Arc<Vfs>,
    rt: Handle,
    next_fh: AtomicU64,
    handles: RwLock<HashMap<u64, OpenHandle>>,
}

impl FsContext {
    fn from_ptr<'a>(ptr: *mut c_void) -> &'a Self {
        unsafe { &*(ptr as *const Self) }
    }
}

fn cstr_to_str<'a>(p: *const c_char) -> Option<&'a str> {
    if p.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(p) }.to_str().ok()
}

#[unsafe(no_mangle)]
pub extern "C" fn bb_getattr(ctx: *mut c_void, path: *const c_char, out: *mut BbStat) -> c_int {
    let Some(path_str) = cstr_to_str(path) else {
        return -libc::ENOENT;
    };
    let fs = FsContext::from_ptr(ctx);
    let res = fs.rt.block_on(async {
        let Some(ino) = fs.vfs.resolve_path(path_str).await? else {
            return Ok(None);
        };
        Ok::<_, anyhow::Error>(fs.vfs.getattr(ino).await)
    });
    match res {
        Ok(Some(attr)) => {
            unsafe {
                *out = BbStat::from(attr);
            }
            0
        }
        Ok(None) => -libc::ENOENT,
        Err(e) => {
            log::warn!("getattr({path_str:?}) error: {e:#}");
            -libc::EIO
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn bb_readlink(
    ctx: *mut c_void,
    path: *const c_char,
    buf: *mut c_char,
    size: usize,
) -> c_int {
    if size == 0 || buf.is_null() {
        return -libc::EINVAL;
    }
    let Some(path_str) = cstr_to_str(path) else {
        return -libc::ENOENT;
    };
    let fs = FsContext::from_ptr(ctx);
    let res = fs.rt.block_on(async {
        let Some(ino) = fs.vfs.resolve_path(path_str).await? else {
            return Ok(None);
        };
        Ok::<_, anyhow::Error>(fs.vfs.readlink(ino).await)
    });
    match res {
        Ok(Some(target)) => {
            let bytes = target.as_bytes();
            let copy_len = bytes.len().min(size - 1);
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf as *mut u8, copy_len);
                *buf.add(copy_len) = 0;
            }
            0
        }
        Ok(None) => -libc::EINVAL,
        Err(e) => {
            log::warn!("readlink({path_str:?}) error: {e:#}");
            -libc::EIO
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn bb_readdir(
    ctx: *mut c_void,
    path: *const c_char,
    dir_ctx: *mut BbDirCtx,
) -> c_int {
    let Some(path_str) = cstr_to_str(path) else {
        return -libc::ENOENT;
    };
    let fs = FsContext::from_ptr(ctx);
    let res = fs.rt.block_on(async {
        let Some(ino) = fs.vfs.resolve_path(path_str).await? else {
            return Ok(None);
        };
        let Some(node) = fs.vfs.get_node(ino) else {
            return Ok(None);
        };
        if node.file_type() != FsFileType::Directory {
            return Err(anyhow::anyhow!("ENOTDIR"));
        }
        let children = fs.vfs.list_dir(ino).await?;
        let mut entries: Vec<(String, BbStat)> = Vec::with_capacity(children.len() + 2);
        let self_attr = fs
            .vfs
            .getattr(ino)
            .await
            .unwrap_or_else(|| node.to_attr(unsafe { libc::geteuid() }, unsafe { libc::getegid() }));
        entries.push((".".to_string(), BbStat::from(self_attr)));
        let parent_ino = node.parent.max(ROOT_INO);
        let parent_attr = fs.vfs.getattr(parent_ino).await.unwrap_or(self_attr);
        entries.push(("..".to_string(), BbStat::from(parent_attr)));
        for ch in children {
            if let Some(child_node) = fs.vfs.get_node(ch.ino) {
                let st = child_node.to_attr(self_attr.uid, self_attr.gid);
                entries.push((ch.name, BbStat::from(st)));
            }
        }
        Ok(Some(entries))
    });

    match res {
        Ok(Some(entries)) => {
            for (name, st) in entries {
                if let Ok(cname) = CString::new(name) {
                    if unsafe { bb_dir_add(dir_ctx, cname.as_ptr(), &st) } != 0 {
                        break;
                    }
                }
            }
            0
        }
        Ok(None) => -libc::ENOENT,
        Err(e) if e.to_string() == "ENOTDIR" => -libc::ENOTDIR,
        Err(e) => {
            log::warn!("readdir({path_str:?}) error: {e:#}");
            -libc::EIO
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn bb_open(
    ctx: *mut c_void,
    path: *const c_char,
    flags: c_int,
    out_fh: *mut u64,
    out_direct_io: *mut c_int,
) -> c_int {
    let acc = flags & libc::O_ACCMODE;
    if acc != libc::O_RDONLY {
        return -libc::EROFS;
    }
    let Some(path_str) = cstr_to_str(path) else {
        return -libc::ENOENT;
    };
    let fs = FsContext::from_ptr(ctx);
    let res = fs.rt.block_on(async {
        let Some(ino) = fs.vfs.resolve_path(path_str).await? else {
            return Ok(None);
        };
        Ok::<_, anyhow::Error>(Some(fs.vfs.open_file(ino).await?))
    });

    match res {
        Ok(Some(backing)) => {
            let (handle, direct_io) = match backing {
                OpenFileBacking::Memory(bytes) => (OpenHandle::Memory(bytes), 0),
                OpenFileBacking::DiskFile {
                    path,
                    size,
                    direct_io,
                } => {
                    let file = match File::open(&path) {
                        Ok(f) => f,
                        Err(e) => {
                            log::warn!("open cached blob {} failed: {e}", path.display());
                            return -libc::EIO;
                        }
                    };
                    (
                        OpenHandle::Disk {
                            file: Arc::new(file),
                            size,
                        },
                        if direct_io { 1 } else { 0 },
                    )
                }
            };
            let fh = fs.next_fh.fetch_add(1, Ordering::Relaxed);
            fs.handles.write().insert(fh, handle);
            unsafe {
                *out_fh = fh;
                *out_direct_io = direct_io;
            }
            0
        }
        Ok(None) => -libc::ENOENT,
        Err(e) => {
            log::warn!("open({path_str:?}) error: {e:#}");
            -libc::EIO
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn bb_read(
    ctx: *mut c_void,
    fh: u64,
    buf: *mut c_char,
    size: usize,
    offset: i64,
) -> c_int {
    if offset < 0 || buf.is_null() {
        return -libc::EINVAL;
    }
    let offset = offset as u64;
    let fs = FsContext::from_ptr(ctx);
    let handle_ref = {
        let handles = fs.handles.read();
        match handles.get(&fh) {
            Some(OpenHandle::Memory(bytes)) => OpenHandle::Memory(bytes.clone()),
            Some(OpenHandle::Disk { file, size }) => OpenHandle::Disk {
                file: file.clone(),
                size: *size,
            },
            None => return -libc::EBADF,
        }
    };

    match handle_ref {
        OpenHandle::Memory(bytes) => {
            let start = (offset as usize).min(bytes.len());
            let end = start.saturating_add(size).min(bytes.len());
            let n = end - start;
            if n > 0 {
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes[start..end].as_ptr(), buf as *mut u8, n);
                }
            }
            n as c_int
        }
        OpenHandle::Disk { file, size: total } => {
            if offset >= total {
                return 0;
            }
            let to_read = (size as u64).min(total - offset) as usize;
            let out_slice = unsafe { std::slice::from_raw_parts_mut(buf as *mut u8, to_read) };
            let mut filled = 0usize;
            while filled < to_read {
                match file.read_at(&mut out_slice[filled..], offset + filled as u64) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) => {
                        log::warn!("read_at error: {e}");
                        return -libc::EIO;
                    }
                }
            }
            filled as c_int
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn bb_release(ctx: *mut c_void, fh: u64) -> c_int {
    let fs = FsContext::from_ptr(ctx);
    fs.handles.write().remove(&fh);
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn bb_inode_count(ctx: *mut c_void) -> u64 {
    let fs = FsContext::from_ptr(ctx);
    fs.vfs.inode_count() as u64
}

struct RawHandlePtr(*mut BbFuseHandle);
unsafe impl Send for RawHandlePtr {}
unsafe impl Sync for RawHandlePtr {}

pub struct FuseMount {
    handle: Arc<RawHandlePtr>,
    mount_point: PathBuf,
    loop_thread: Option<JoinHandle<c_int>>,
    ctx_ptr: *mut FsContext,
}

unsafe impl Send for FuseMount {}

impl FuseMount {
    pub fn mount(
        vfs: Arc<Vfs>,
        rt: Handle,
        mount_point: &Path,
        volume_name: &str,
    ) -> anyhow::Result<Self> {
        let canonical = std::fs::canonicalize(mount_point)
            .with_context(|| format!("canonicalize mount point {}", mount_point.display()))?;

        let ctx = Box::new(FsContext {
            vfs,
            rt,
            next_fh: AtomicU64::new(1),
            handles: RwLock::new(HashMap::new()),
        });
        let ctx_ptr = Box::into_raw(ctx);

        let mut opts = vec![
            "ro".to_string(),
            "nodev".to_string(),
            "nosuid".to_string(),
            "fsname=3bfuse".to_string(),
            format!("volname={volume_name}"),
            "noappledouble".to_string(),
            "noapplexattr".to_string(),
        ];
        if !Path::new("/dev/macfuse0").exists() {
            opts.push("backend=fskit".to_string());
        } else {
            opts.push("local".to_string());
        }
        if std::env::var_os("BB3FUSE_FUSE_DEBUG").is_some() {
            opts.push("debug".to_string());
        }
        let opt_str = opts.join(",");
        let c_args = vec![
            CString::new("3bfuse")?,
            CString::new("-o")?,
            CString::new(opt_str)?,
        ];
        let mut argv: Vec<*mut c_char> = c_args.iter().map(|s| s.as_ptr() as *mut c_char).collect();
        let c_mp = CString::new(canonical.as_os_str().as_bytes())?;

        let raw = unsafe {
            bb_fuse_mount(
                argv.len() as c_int,
                argv.as_mut_ptr(),
                c_mp.as_ptr(),
                ctx_ptr as *mut c_void,
            )
        };
        if raw.is_null() {
            unsafe {
                drop(Box::from_raw(ctx_ptr));
            }
            anyhow::bail!(
                "libfuse3 fuse_mount failed at {} (is macFUSE enabled in System Settings?)",
                canonical.display()
            );
        }

        let handle = Arc::new(RawHandlePtr(raw));
        let loop_handle = handle.clone();
        let loop_thread = std::thread::Builder::new()
            .name("3bfuse-loop".to_string())
            .spawn(move || unsafe { bb_fuse_loop(loop_handle.0) })
            .context("spawn FUSE event loop thread")?;

        Ok(Self {
            handle,
            mount_point: canonical,
            loop_thread: Some(loop_thread),
            ctx_ptr,
        })
    }

    pub fn unmount(mut self) {
        self.teardown();
    }

    fn teardown(&mut self) {
        if self.loop_thread.is_none() {
            return;
        }
        unsafe {
            bb_fuse_exit(self.handle.0);
        }
        let _ = std::process::Command::new("/sbin/umount")
            .arg(&self.mount_point)
            .status();
        if let Some(th) = self.loop_thread.take() {
            let _ = th.join();
        }
        unsafe {
            bb_fuse_cleanup(self.handle.0);
            if !self.ctx_ptr.is_null() {
                drop(Box::from_raw(self.ctx_ptr));
                self.ctx_ptr = std::ptr::null_mut();
            }
        }
    }
}

impl Drop for FuseMount {
    fn drop(&mut self) {
        self.teardown();
    }
}
