//! Struct field offsets from the running kernel's BTF. `aya::Btf` does not expose members.

use anyhow::{Context as _, Result, bail};
use obsagent_common::record::Offsets;

const STRUCT: u32 = 4;
const UNION: u32 = 5;

struct Type<'a> {
    name: u32,
    kind: u32,
    /// Bitfield members pack a size into the top byte of their offset.
    packed: bool,
    /// Target type of a modifier (typedef, const, volatile, ...).
    target: u32,
    members: &'a [u8],
}

pub struct Btf<'a> {
    types: Vec<Type<'a>>,
    strings: &'a [u8],
}

fn u32_at(b: &[u8], at: usize) -> Result<u32> {
    let s = b.get(at..at + 4).context("truncated BTF")?;
    Ok(u32::from_ne_bytes(s.try_into()?))
}

impl<'a> Btf<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        if data.get(..2) != Some(&0xeb9fu16.to_ne_bytes()) {
            bail!("not BTF");
        }
        let head = u32_at(data, 4)? as usize;
        let section = |at| -> Result<&'a [u8]> {
            let start = head + u32_at(data, at)? as usize;
            data.get(start..start + u32_at(data, at + 4)? as usize)
                .context("truncated BTF")
        };
        let (body, strings) = (section(8)?, section(16)?);
        // Type 0 is void.
        let mut types = vec![Type {
            name: 0,
            kind: 0,
            packed: false,
            target: 0,
            members: &[],
        }];
        let mut at = 0;
        while at < body.len() {
            let info = u32_at(body, at + 4)?;
            let (vlen, kind) = ((info & 0xffff) as usize, info >> 24 & 0x1f);
            let extra = match kind {
                1 | 14 | 17 => 4,
                3 => 12,
                STRUCT | UNION | 15 | 19 => vlen * 12,
                6 | 13 => vlen * 8,
                2 | 7..=12 | 16 | 18 => 0,
                _ => bail!("unknown BTF kind {kind}"),
            };
            types.push(Type {
                name: u32_at(body, at)?,
                kind,
                packed: info >> 31 != 0,
                target: u32_at(body, at + 8)?,
                members: body
                    .get(at + 12..at + 12 + extra)
                    .context("truncated BTF")?,
            });
            at += 12 + extra;
        }
        Ok(Self { types, strings })
    }

    fn is_named(&self, at: u32, name: &str) -> bool {
        self.strings
            .get(at as usize..)
            .and_then(|s| s.strip_prefix(name.as_bytes()))
            .is_some_and(|rest| rest.first() == Some(&0))
    }

    /// Byte offset of `field` in this struct or union, looking through anonymous members.
    fn member(&self, ty: &Type, field: &str) -> Option<u32> {
        ty.members.chunks_exact(12).find_map(|m| {
            let word = |i: usize| u32::from_ne_bytes(m[i..i + 4].try_into().unwrap());
            let bits = if ty.packed {
                word(8) & 0xff_ffff
            } else {
                word(8)
            };
            if self.is_named(word(0), field) {
                return Some(bits / 8);
            }
            if !self.is_named(word(0), "") {
                return None;
            }
            let mut inner = self.types.get(word(4) as usize)?;
            while matches!(inner.kind, 8..=11 | 18) {
                inner = self.types.get(inner.target as usize)?;
            }
            if !matches!(inner.kind, STRUCT | UNION) {
                return None;
            }
            Some(bits / 8 + self.member(inner, field)?)
        })
    }

    pub fn offset(&self, name: &str, field: &str) -> Result<u32> {
        let mut found = self
            .types
            .iter()
            .filter(|t| t.kind == STRUCT && self.is_named(t.name, name))
            .filter_map(|t| self.member(t, field));
        let first = found
            .next()
            .with_context(|| format!("this kernel has no {name}.{field}"))?;
        if found.any(|other| other != first) {
            bail!("{name}.{field} has more than one offset in this kernel's BTF");
        }
        Ok(first)
    }
}

pub fn kernel_offsets() -> Result<Offsets> {
    let data = std::fs::read("/sys/kernel/btf/vmlinux").context("read kernel BTF")?;
    let btf = Btf::parse(&data)?;
    let o = |name, field| btf.offset(name, field);
    Ok(Offsets {
        file_path: o("file", "f_path")?,
        file_inode: o("file", "f_inode")?,
        path_mnt: o("path", "mnt")?,
        path_dentry: o("path", "dentry")?,
        inode_mode: o("inode", "i_mode")?,
        inode_sb: o("inode", "i_sb")?,
        inode_ino: o("inode", "i_ino")?,
        sb_dev: o("super_block", "s_dev")?,
        dentry_inode: o("dentry", "d_inode")?,
        dentry_parent: o("dentry", "d_parent")?,
        dentry_name: o("dentry", "d_name")? + o("qstr", "name")?,
        vfsmount_root: o("vfsmount", "mnt_root")?,
        mount_vfsmount: o("mount", "mnt")?,
        mount_parent: o("mount", "mnt_parent")?,
        mount_mountpoint: o("mount", "mnt_mountpoint")?,
        mount_ns: o("mount", "mnt_ns")?,
        nameidata_name: o("nameidata", "name")?,
        nameidata_dfd: o("nameidata", "dfd")?,
        filename_name: o("filename", "name")?,
        task_fs: o("task_struct", "fs")?,
        task_files: o("task_struct", "files")?,
        task_cgroups: o("task_struct", "cgroups")?,
        fs_pwd: o("fs_struct", "pwd")?,
        fs_root: o("fs_struct", "root")?,
        files_fdt: o("files_struct", "fdt")?,
        fdt_max_fds: o("fdtable", "max_fds")?,
        fdt_fd: o("fdtable", "fd")?,
        css_set_cgroup: o("css_set", "dfl_cgrp")?,
        cgroup_css: o("cgroup", "self")?,
        cgroup_kn: o("cgroup", "kn")?,
        css_parent: o("cgroup_subsys_state", "parent")?,
        css_cgroup: o("cgroup_subsys_state", "cgroup")?,
        kn_id: o("kernfs_node", "id")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// struct s { int a; union { int b; const struct { int pad; int c; }; }; }
    #[test]
    fn finds_fields_inside_anonymous_members() {
        let strings = b"\0int\0s\0a\0b\0pad\0c\0";
        let (int, s, a, b, pad, c) = (1u32, 5, 7, 9, 11, 15);
        let mut types: Vec<u32> = vec![int, 1 << 24, 4, 32]; // 1
        types.extend([0, STRUCT << 24 | 2, 8, pad, 1, 0, c, 1, 32]); // 2
        types.extend([0, 10 << 24, 2]); // 3: const 2
        types.extend([0, UNION << 24 | 2, 8, b, 1, 0, 0, 3, 0]); // 4
        types.extend([s, STRUCT << 24 | 2, 12, a, 1, 0, 0, 4, 32]); // 5
        let len = types.len() as u32 * 4;
        let mut data = vec![];
        data.extend(0xeb9fu16.to_ne_bytes());
        data.extend([1, 0]);
        for w in [24, 0, len, len, strings.len() as u32]
            .into_iter()
            .chain(types)
        {
            data.extend(w.to_ne_bytes());
        }
        data.extend(strings);
        let btf = Btf::parse(&data).unwrap();
        assert_eq!(btf.offset("s", "a").unwrap(), 0);
        assert_eq!(btf.offset("s", "b").unwrap(), 4);
        assert_eq!(btf.offset("s", "c").unwrap(), 8);
        assert!(btf.offset("s", "in").is_err());
        assert!(btf.offset("t", "a").is_err());
        assert!(Btf::parse(&data[..60]).is_err());
    }
}
