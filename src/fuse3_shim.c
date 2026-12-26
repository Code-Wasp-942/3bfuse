#define FUSE_USE_VERSION 35

#include <errno.h>
#include <fuse3/fuse.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>

typedef struct {
    uint64_t ino;
    uint64_t size;
    uint32_t mode;
    uint32_t nlink;
    uint32_t uid;
    uint32_t gid;
    int64_t mtime_sec;
} bb_stat_t;

typedef struct {
    void *filler_buf;
    fuse_darwin_fill_dir_t filler;
} bb_dir_ctx_t;

/* Implemented in Rust (src/fuse_fs.rs) */
extern int bb_getattr(void *ctx, const char *path, bb_stat_t *out);
extern int bb_readlink(void *ctx, const char *path, char *buf, size_t size);
extern int bb_readdir(void *ctx, const char *path, bb_dir_ctx_t *dir_ctx);
extern int bb_open(void *ctx, const char *path, int flags, uint64_t *out_fh, int *out_direct_io);
extern int bb_read(void *ctx, uint64_t fh, char *buf, size_t size, int64_t offset);
extern int bb_release(void *ctx, uint64_t fh);
extern uint64_t bb_inode_count(void *ctx);

static void fill_darwin_attr(struct fuse_darwin_attr *dst, const bb_stat_t *src) {
    memset(dst, 0, sizeof(*dst));
    dst->ino = (ino_t)src->ino;
    dst->mode = (mode_t)src->mode;
    dst->nlink = (nlink_t)src->nlink;
    dst->uid = (uid_t)src->uid;
    dst->gid = (gid_t)src->gid;
    dst->size = (off_t)src->size;
    dst->blksize = 4096;
    dst->blocks = (blkcnt_t)((src->size + 511) / 512);
    dst->atimespec.tv_sec = (time_t)src->mtime_sec;
    dst->mtimespec.tv_sec = (time_t)src->mtime_sec;
    dst->ctimespec.tv_sec = (time_t)src->mtime_sec;
    dst->btimespec.tv_sec = (time_t)src->mtime_sec;
}

/* Called from Rust inside bb_readdir to push each entry into libfuse3 */
int bb_dir_add(bb_dir_ctx_t *dir_ctx, const char *name, const bb_stat_t *st) {
    struct fuse_darwin_attr attr;
    fill_darwin_attr(&attr, st);
    return dir_ctx->filler(dir_ctx->filler_buf, name, &attr, 0, FUSE_FILL_DIR_DEFAULTS);
}

static void *shim_init(struct fuse_conn_info *conn, struct fuse_config *cfg) {
    (void)conn;
    cfg->use_ino = 1;
    cfg->entry_timeout = 5.0;
    cfg->attr_timeout = 5.0;
    cfg->negative_timeout = 1.0;
    cfg->kernel_cache = 0;
    return fuse_get_context()->private_data;
}

static int shim_getattr(
    const char *path,
    struct fuse_darwin_attr *attr,
    struct fuse_file_info *fi
) {
    (void)fi;
    void *ctx = fuse_get_context()->private_data;
    bb_stat_t st;
    memset(&st, 0, sizeof(st));
    int rc = bb_getattr(ctx, path, &st);
    if (rc != 0) {
        return rc;
    }
    fill_darwin_attr(attr, &st);
    return 0;
}

static int shim_readlink(const char *path, char *buf, size_t size) {
    void *ctx = fuse_get_context()->private_data;
    return bb_readlink(ctx, path, buf, size);
}

static int shim_readdir(
    const char *path,
    void *buf,
    fuse_darwin_fill_dir_t filler,
    off_t offset,
    struct fuse_file_info *fi,
    enum fuse_readdir_flags flags
) {
    (void)offset;
    (void)fi;
    (void)flags;
    void *ctx = fuse_get_context()->private_data;
    bb_dir_ctx_t dir_ctx;
    dir_ctx.filler_buf = buf;
    dir_ctx.filler = filler;
    return bb_readdir(ctx, path, &dir_ctx);
}

static int shim_open(const char *path, struct fuse_file_info *fi) {
    void *ctx = fuse_get_context()->private_data;
    uint64_t fh = 0;
    int direct_io = 0;
    int rc = bb_open(ctx, path, fi->flags, &fh, &direct_io);
    if (rc != 0) {
        return rc;
    }
    fi->fh = fh;
    fi->direct_io = direct_io ? 1 : 0;
    fi->keep_cache = direct_io ? 0 : 1;
    return 0;
}

static int shim_read(
    const char *path,
    char *buf,
    size_t size,
    off_t offset,
    struct fuse_file_info *fi
) {
    (void)path;
    void *ctx = fuse_get_context()->private_data;
    return bb_read(ctx, fi->fh, buf, size, (int64_t)offset);
}

static int shim_release(const char *path, struct fuse_file_info *fi) {
    (void)path;
    void *ctx = fuse_get_context()->private_data;
    return bb_release(ctx, fi->fh);
}

static int shim_statfs(const char *path, struct statfs *stbuf) {
    (void)path;
    void *ctx = fuse_get_context()->private_data;
    memset(stbuf, 0, sizeof(*stbuf));
    stbuf->f_bsize = 4096;
    stbuf->f_iosize = 4096;
    stbuf->f_blocks = 1048576;
    stbuf->f_bfree = 0;
    stbuf->f_bavail = 0;
    stbuf->f_files = bb_inode_count(ctx);
    stbuf->f_ffree = 0;
    return 0;
}

static int shim_getxattr(
    const char *path,
    const char *name,
    char *value,
    size_t size,
    uint32_t position
) {
    (void)path;
    (void)name;
    (void)value;
    (void)size;
    (void)position;
#ifdef ENOATTR
    return -ENOATTR;
#else
    return -ENODATA;
#endif
}

static int shim_listxattr(const char *path, char *list, size_t size) {
    (void)path;
    (void)list;
    (void)size;
    return 0;
}

typedef struct {
    struct fuse *fuse;
    struct fuse_args args;
} bb_fuse_handle_t;

bb_fuse_handle_t *bb_fuse_mount(int argc, char **argv, const char *mountpoint, void *ctx) {
    struct fuse_operations ops;
    memset(&ops, 0, sizeof(ops));
    ops.init = shim_init;
    ops.getattr = shim_getattr;
    ops.readlink = shim_readlink;
    ops.readdir = shim_readdir;
    ops.open = shim_open;
    ops.read = shim_read;
    ops.release = shim_release;
    ops.statfs = shim_statfs;
    ops.getxattr = shim_getxattr;
    ops.listxattr = shim_listxattr;

    bb_fuse_handle_t *h = (bb_fuse_handle_t *)calloc(1, sizeof(bb_fuse_handle_t));
    if (!h) {
        return NULL;
    }

    h->args.argc = argc;
    h->args.argv = argv;
    h->args.allocated = 0;

    h->fuse = fuse_new(&h->args, &ops, sizeof(ops), ctx);
    if (!h->fuse) {
        free(h);
        return NULL;
    }

    if (fuse_mount(h->fuse, mountpoint) != 0) {
        fuse_destroy(h->fuse);
        free(h);
        return NULL;
    }

    return h;
}

int bb_fuse_loop(bb_fuse_handle_t *h) {
    if (!h || !h->fuse) {
        return -1;
    }
    struct fuse_loop_config cfg;
    memset(&cfg, 0, sizeof(cfg));
    cfg.clone_fd = 0;
    cfg.max_idle_threads = 8;
    return fuse_loop_mt(h->fuse, &cfg);
}

void bb_fuse_exit(bb_fuse_handle_t *h) {
    if (h && h->fuse) {
        fuse_exit(h->fuse);
    }
}

void bb_fuse_cleanup(bb_fuse_handle_t *h) {
    if (!h) {
        return;
    }
    if (h->fuse) {
        fuse_unmount(h->fuse);
        fuse_destroy(h->fuse);
        h->fuse = NULL;
    }
    free(h);
}
