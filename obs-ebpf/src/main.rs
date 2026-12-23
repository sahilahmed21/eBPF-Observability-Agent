#![no_std]
#![no_main]
//! Kernel side of the test recorder: everything one cgroup looks up, stats, opens or lists.
//! Unlike `obsagent`, a lost record is an error here: every loss is counted and voids the receipt.

use aya_ebpf::{
    bindings::{BPF_RB_NO_WAKEUP, path},
    helpers::{
        bpf_d_path, bpf_get_current_ancestor_cgroup_id, bpf_get_current_pid_tgid,
        bpf_probe_read_kernel,
        generated::{bpf_get_current_task, bpf_loop, bpf_probe_read_kernel_str},
    },
    macros::{fentry, fexit, map},
    maps::{Array, LruHashMap, PerCpuArray, RingBuf},
    programs::{FEntryContext, FExitContext},
};
use obsagent_common::record::*;

/// Path walks go up at most this many components or mounts; deeper counts as a bad path.
const MAX_DEPTH: u32 = 4096;
/// A cgroup deeper than this below the root is not matched. The recorder's own is at most a few
/// levels down, and the sandbox has no cgroup filesystem to nest further.
const MAX_CGROUP_DEPTH: i32 = 16;
const NAME_LEN: usize = 256;
const AT_FDCWD: i32 = -100;
/// `mount.mnt_ns` of mounts no process can reach by name: `ERR_PTR(-EINVAL)`.
const MNT_NS_INTERNAL: i64 = -22;
const S_IFMT: u32 = 0o170000;
const S_IFREG: u32 = 0o100000;
const S_IFDIR: u32 = 0o040000;

#[unsafe(no_mangle)]
static OFFSETS: Offsets = unsafe { core::mem::zeroed() };

macro_rules! off {
    ($field:ident) => {
        unsafe { core::ptr::read_volatile(&raw const OFFSETS.$field) as usize }
    };
}

#[repr(C)]
struct Scratch {
    hdr: RecordHdr,
    data: [u8; 2 * PATH_MAX + NAME_LEN],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Seen {
    ino: u64,
    dev: u32,
    kind: u32,
}

/// Id of the recorded cgroup; 0 = off.
#[map]
static WATCH: Array<u64> = Array::with_max_entries(1, 0);
/// Set once `START_MARK` was looked up.
#[map]
static STARTED: Array<u32> = Array::with_max_entries(1, 0);
#[map]
static EVENTS: RingBuf = RingBuf::with_byte_size(RECORD_RING_BYTES, 0);
#[map]
static COUNTS_MAP: Array<u64> = Array::with_max_entries(COUNTS, 0);
/// Repeats of the same inode and kind. The key is exact, and a file that existed before the run
/// keeps its inode number, so a first access cannot be mistaken for a repeat.
#[map]
static SEEN: LruHashMap<Seen, u8> = LruHashMap::with_max_entries(65536, 0);
/// One slot per program: a program can be preempted by another one on the same CPU.
#[map]
static SCRATCH: PerCpuArray<Scratch> = PerCpuArray::with_max_entries(4, 0);

#[inline(always)]
fn count(slot: u32) {
    if let Some(p) = COUNTS_MAP.get_ptr_mut(slot) {
        unsafe { *p += 1 }
    }
}

#[inline(always)]
fn rd<T>(base: *const u8, off: usize) -> Result<T, i32> {
    unsafe { bpf_probe_read_kernel(base.wrapping_add(off) as *const T) }
}

#[inline(always)]
fn watched() -> u64 {
    WATCH.get(0).copied().unwrap_or(0)
}

#[inline(always)]
fn started() -> bool {
    STARTED.get(0).copied().unwrap_or(0) != 0
}

/// Any ancestor level: with nested cgroup namespaces the recorder cannot know its own depth.
#[inline(always)]
fn in_tree() -> bool {
    let want = watched();
    if want == 0 {
        return false;
    }
    let mut level = 0;
    while level < MAX_CGROUP_DEPTH {
        let id = unsafe { bpf_get_current_ancestor_cgroup_id(level) };
        if id == want {
            return true;
        }
        if id == 0 {
            return false;
        }
        level += 1;
    }
    false
}

#[inline(always)]
fn scratch(slot: u32) -> Result<&'static mut Scratch, i32> {
    let s = SCRATCH.get_ptr_mut(slot).ok_or(-1)?;
    Ok(unsafe { &mut *s })
}

#[inline(always)]
fn emit(s: &Scratch, data_len: usize) -> bool {
    let len = size_of::<RecordHdr>() + data_len;
    if len > size_of::<Scratch>() {
        count(COUNT_LOST);
        return false;
    }
    let bytes = unsafe { core::slice::from_raw_parts(s as *const Scratch as *const u8, len) };
    // Userspace polls; a wakeup per record would be charged to the recorded test.
    let ok = EVENTS
        .output::<[u8]>(bytes, BPF_RB_NO_WAKEUP as u64)
        .is_ok();
    if !ok {
        count(COUNT_LOST);
    }
    ok
}

#[inline(always)]
fn header(kind: u32, inode: *const u8) -> Result<RecordHdr, i32> {
    let mode: u16 = rd(inode, off!(inode_mode))?;
    let sb: *const u8 = rd(inode, off!(inode_sb))?;
    Ok(RecordHdr {
        kind,
        tid: bpf_get_current_pid_tgid() as u32,
        dev: rd(sb, off!(sb_dev))?,
        mode: mode as u32,
        ino: rd(inode, off!(inode_ino))?,
        a_len: 0,
        _pad: 0,
    })
}

/// Open or stat of `inode`, reached through `path` (a trusted kernel pointer, for `d_path`).
#[inline(always)]
fn access(slot: u32, kind: u32, inode: *const u8, at: *const u8) -> Result<(), i32> {
    let hdr = header(kind, inode)?;
    let fmt = hdr.mode & S_IFMT;
    if fmt != S_IFREG && fmt != S_IFDIR {
        return Ok(());
    }
    // overlayfs opening the file behind the one just reported, or a memfd.
    let mnt: *const u8 = rd(at, off!(path_mnt))?;
    let mount = mnt.wrapping_sub(off!(mount_vfsmount));
    if rd::<i64>(mount, off!(mount_ns))? == MNT_NS_INTERNAL {
        return Ok(());
    }
    let key = Seen {
        ino: hdr.ino,
        dev: hdr.dev,
        kind,
    };
    if unsafe { SEEN.get(&key) }.is_some() {
        return Ok(());
    }
    let s = scratch(slot)?;
    s.hdr = hdr;
    let n = unsafe {
        bpf_d_path(
            at as *mut path,
            s.data.as_mut_ptr() as *mut _,
            PATH_MAX as u32,
        )
    };
    // No path (too long): still reported, because the inode alone identifies a repo file.
    let n = if n > 0 && n as usize <= PATH_MAX {
        n as usize
    } else {
        0
    };
    s.hdr.a_len = n as u32;
    if emit(s, n) {
        let _ = SEEN.insert(&key, &1, 0);
    }
    Ok(())
}

/// A failed kernel read means something was not recorded.
#[inline(always)]
fn finish(r: Result<(), i32>) -> i32 {
    if r.is_err() {
        count(COUNT_LOST);
    }
    0
}

#[fexit(function = "security_file_open")]
pub fn on_open(ctx: FExitContext) -> i32 {
    if !in_tree() || !started() || !matches!(ctx.ret::<i32>(), Ok(0)) {
        return 0;
    }
    let file: *const u8 = ctx.arg(0);
    finish(
        rd(file, off!(file_inode))
            .and_then(|inode| access(0, REC_OPEN, inode, file.wrapping_add(off!(file_path)))),
    )
}

#[fexit(function = "security_inode_getattr")]
pub fn on_stat(ctx: FExitContext) -> i32 {
    if !in_tree() || !started() || !matches!(ctx.ret::<i32>(), Ok(0)) {
        return 0;
    }
    let path: *const u8 = ctx.arg(0);
    finish(
        rd(path, off!(path_dentry))
            .and_then(|dentry: *const u8| rd(dentry, off!(dentry_inode)))
            .and_then(|inode| access(1, REC_STAT, inode, path)),
    )
}

#[inline(always)]
fn inode_only(kind: u32, inode: *const u8) -> Result<(), i32> {
    let hdr = header(kind, inode)?;
    let bytes: &[u8; size_of::<RecordHdr>()] = unsafe { core::mem::transmute(&hdr) };
    if EVENTS
        .output::<[u8]>(&bytes[..], BPF_RB_NO_WAKEUP as u64)
        .is_err()
    {
        count(COUNT_LOST);
    }
    Ok(())
}

#[fentry(function = "iterate_dir")]
pub fn on_names(ctx: FEntryContext) -> i32 {
    if !in_tree() || !started() {
        return 0;
    }
    let file: *const u8 = ctx.arg(0);
    finish(rd(file, off!(file_inode)).and_then(|inode| inode_only(REC_NAMES, inode)))
}

#[fentry(function = "security_inode_rename")]
pub fn on_rename(ctx: FEntryContext) -> i32 {
    if !in_tree() || !started() {
        return 0;
    }
    let old: *const u8 = ctx.arg(1);
    finish(rd(old, off!(dentry_inode)).and_then(|inode| inode_only(REC_MOVED, inode)))
}

#[fentry(function = "security_inode_symlink")]
pub fn on_symlink(ctx: FEntryContext) -> i32 {
    if !in_tree() || !started() {
        return 0;
    }
    finish(symlink(ctx.arg(2)))
}

#[inline(always)]
fn symlink(target: *const u8) -> Result<(), i32> {
    let s = scratch(2)?;
    let n = read_str(s, 0, PATH_MAX, target)?;
    s.hdr = plain_header(REC_SYMLINK, n);
    emit(s, n);
    Ok(())
}

#[inline(always)]
fn plain_header(kind: u32, a_len: usize) -> RecordHdr {
    RecordHdr {
        kind,
        tid: bpf_get_current_pid_tgid() as u32,
        dev: 0,
        mode: 0,
        ino: 0,
        a_len: a_len as u32,
        _pad: 0,
    }
}

/// Copy a kernel string to `data[at..]`; returns its length with the NUL.
#[inline(always)]
fn read_str(s: &mut Scratch, at: usize, max: usize, src: *const u8) -> Result<usize, i32> {
    if at > 2 * PATH_MAX {
        return Err(-1);
    }
    let n = unsafe {
        bpf_probe_read_kernel_str(
            s.data.as_mut_ptr().add(at) as *mut _,
            max as u32,
            src as *const _,
        )
    };
    if n > 0 && n as usize <= max {
        Ok(n as usize)
    } else {
        Err(-1)
    }
}

/// Every path walk (open, stat, access, exec, rename, unlink, ...) starts here, found or not.
#[fentry(function = "path_init")]
pub fn on_lookup(ctx: FEntryContext) -> i32 {
    if !in_tree() {
        return 0;
    }
    finish(lookup(ctx.arg(0)))
}

#[inline(always)]
fn lookup(nd: *const u8) -> Result<(), i32> {
    let filename: *const u8 = rd(nd, off!(nameidata_name))?;
    let name: *const u8 = rd(filename, off!(filename_name))?;
    let s = scratch(3)?;
    let n = read_str(s, 0, PATH_MAX, name)?;
    if !started() {
        let mark = START_MARK.as_bytes();
        let mut i = 0;
        while i < 8 {
            if s.data[i] != mark[i] {
                return Ok(());
            }
            i += 1;
        }
        STARTED.set(0, &1, 0)?;
    }
    if n <= 1 {
        return Ok(()); // AT_EMPTY_PATH: no walk
    }
    s.hdr = plain_header(REC_LOOKUP, n);
    let mut end = n;
    if s.data[0] != b'/' {
        match start_dir(n, rd(nd, off!(nameidata_dfd))?) {
            Ok(e) => end = e,
            Err(_) => {
                count(COUNT_BAD_PATH);
                return Ok(());
            }
        }
    }
    emit(s, end);
    Ok(())
}

/// Append to scratch slot 3 the components of the directory a relative walk starts in, deepest
/// first. Returns the new end.
/// `bpf_d_path` is not allowed at this attach point.
#[inline(always)]
fn start_dir(end: usize, dfd: i32) -> Result<usize, i32> {
    let task = unsafe { bpf_get_current_task() } as *const u8;
    let fs: *const u8 = rd(task, off!(task_fs))?;
    let at = if dfd == AT_FDCWD {
        fs.wrapping_add(off!(fs_pwd))
    } else {
        let files: *const u8 = rd(task, off!(task_files))?;
        let fdt: *const u8 = rd(files, off!(files_fdt))?;
        let max: u32 = rd(fdt, off!(fdt_max_fds))?;
        if dfd < 0 || dfd as u32 >= max {
            return Ok(end); // EBADF: the walk fails whatever the tree holds
        }
        let fds: *const u8 = rd(fdt, off!(fdt_fd))?;
        let file: *const u8 = rd(fds, dfd as usize * 8)?;
        if file.is_null() {
            return Ok(end);
        }
        file.wrapping_add(off!(file_path))
    };
    let root = fs.wrapping_add(off!(fs_root));
    let mut walk = Walk {
        mnt: rd(at, off!(path_mnt))?,
        dentry: rd(at, off!(path_dentry))?,
        root_mnt: rd(root, off!(path_mnt))?,
        root_dentry: rd(root, off!(path_dentry))?,
        end: end as u64,
        done: 0,
    };
    // A plain loop here makes the verifier try every mix of steps and gives up (E2BIG).
    unsafe { bpf_loop(MAX_DEPTH, step as *mut _, &raw mut walk as *mut _, 0) };
    let end = walk.end as usize;
    if walk.done == 0 || end > 2 * PATH_MAX + NAME_LEN {
        return Err(-1);
    }
    Ok(end)
}

#[repr(C)]
struct Walk {
    mnt: *const u8,
    dentry: *const u8,
    root_mnt: *const u8,
    root_dentry: *const u8,
    /// End of the data written to the scratch slot.
    end: u64,
    done: u64,
}

/// One step up. Returns 1 to stop.
extern "C" fn step(_index: u64, walk: *mut Walk) -> u64 {
    let w = unsafe { &mut *walk };
    if w.dentry == w.root_dentry && w.mnt == w.root_mnt {
        w.done = 1;
        return 1;
    }
    up(w).is_err() as u64
}

#[inline(always)]
fn up(w: &mut Walk) -> Result<(), i32> {
    let mnt_root: *const u8 = rd(w.mnt, off!(vfsmount_root))?;
    if w.dentry == mnt_root {
        let mount = w.mnt.wrapping_sub(off!(mount_vfsmount));
        let parent: *const u8 = rd(mount, off!(mount_parent))?;
        if parent == mount {
            return Err(-1); // not below this process's root
        }
        w.dentry = rd(mount, off!(mount_mountpoint))?;
        w.mnt = parent.wrapping_add(off!(mount_vfsmount));
        return Ok(());
    }
    let name: *const u8 = rd(w.dentry, off!(dentry_name))?;
    w.end += read_str(scratch(3)?, w.end as usize, NAME_LEN, name)? as u64;
    w.dentry = rd(w.dentry, off!(dentry_parent))?;
    Ok(())
}

/// A process moved out of the recorded cgroup would go unrecorded from then on. The mover is
/// usually someone else (systemd, for a login shell), so look at the task being moved.
#[fentry(function = "cgroup_attach_task")]
pub fn on_move(ctx: FEntryContext) -> i32 {
    let want = watched();
    if want == 0 {
        return 0;
    }
    let to: *const u8 = ctx.arg(0);
    let task: *const u8 = ctx.arg(1);
    let from = rd(task, off!(task_cgroups))
        .and_then(|set: *const u8| rd::<*const u8>(set, off!(css_set_cgroup)))
        .and_then(|cg| below(cg, want));
    match (from, below(to, want)) {
        (Ok(false), _) | (Ok(true), Ok(true)) => {}
        _ => count(COUNT_LEFT),
    }
    0
}

#[inline(always)]
fn below(mut cgroup: *const u8, want: u64) -> Result<bool, i32> {
    let mut i = 0;
    while i < MAX_CGROUP_DEPTH {
        i += 1;
        let kn: *const u8 = rd(cgroup, off!(cgroup_kn))?;
        if rd::<u64>(kn, off!(kn_id))? == want {
            return Ok(true);
        }
        let parent: *const u8 = rd(cgroup, off!(cgroup_css) + off!(css_parent))?;
        if parent.is_null() {
            return Ok(false);
        }
        cgroup = rd(parent, off!(css_cgroup))?;
    }
    Ok(false)
}

#[cfg(not(test))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[unsafe(link_section = "license")]
#[unsafe(no_mangle)]
static LICENSE: [u8; 13] = *b"Dual MIT/GPL\0";
