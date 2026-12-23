//! Kernel ↔ userspace ABI of the test recorder (`obs`, `obs-ebpf`).
//!
//! Each ring record is a [`RecordHdr`], then `a_len` bytes, then the rest of the record.

/// Longest path or name the recorder carries, NUL included.
pub const PATH_MAX: usize = 4096;
pub const RECORD_RING_BYTES: u32 = 16 * 1024 * 1024;

/// First lookup of the recorded command. Nothing before it is reported, so the sandbox's own
/// set-up stays out of the record. The kernel side compares the first eight bytes.
pub const START_MARK: &str = "/.obs-start";

/// Regular file or directory opened. Data: full path (empty if the kernel could not give it).
pub const REC_OPEN: u32 = 1;
/// Attributes read (`stat` family). Data as for [`REC_OPEN`].
pub const REC_STAT: u32 = 2;
/// Directory entries read. No data.
pub const REC_NAMES: u32 = 3;
/// Path walk started. Data: the name (`a_len`), then for a relative name the components of its
/// start directory, NUL-terminated, deepest first.
pub const REC_LOOKUP: u32 = 4;
/// Symlink being created at the path this thread looked up last. Data: the target.
pub const REC_SYMLINK: u32 = 5;
/// Inode being renamed. No data.
pub const REC_MOVED: u32 = 6;

/// `COUNTS` slots.
pub const COUNT_LOST: u32 = 0;
pub const COUNT_BAD_PATH: u32 = 1;
pub const COUNT_LEFT: u32 = 2;
pub const COUNTS: u32 = 3;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RecordHdr {
    pub kind: u32,
    pub tid: u32,
    /// Kernel `s_dev`: major << 20 | minor.
    pub dev: u32,
    pub mode: u32,
    pub ino: u64,
    pub a_len: u32,
    pub _pad: u32,
}

/// Field offsets in kernel structs. Userspace fills this from the running kernel's BTF.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Offsets {
    pub file_path: u32,
    pub file_inode: u32,
    pub path_mnt: u32,
    pub path_dentry: u32,
    pub inode_mode: u32,
    pub inode_sb: u32,
    pub inode_ino: u32,
    pub sb_dev: u32,
    pub dentry_inode: u32,
    pub dentry_parent: u32,
    pub dentry_name: u32,
    pub vfsmount_root: u32,
    pub mount_vfsmount: u32,
    pub mount_parent: u32,
    pub mount_mountpoint: u32,
    pub mount_ns: u32,
    pub nameidata_name: u32,
    pub nameidata_dfd: u32,
    pub filename_name: u32,
    pub task_fs: u32,
    pub task_files: u32,
    pub task_cgroups: u32,
    pub fs_pwd: u32,
    pub fs_root: u32,
    pub files_fdt: u32,
    pub fdt_max_fds: u32,
    pub fdt_fd: u32,
    pub css_set_cgroup: u32,
    pub cgroup_css: u32,
    pub cgroup_kn: u32,
    pub css_parent: u32,
    pub css_cgroup: u32,
    pub kn_id: u32,
}

#[cfg(feature = "user")]
unsafe impl aya::Pod for Offsets {}
