+++
title = "VFS and Filesystems"
paths = ["sys/kern/vfs_*", "sys/*fs/"]
symbols = ["VOP_*", "vref", "vrele", "vput", "vget", "vn_*", "namei*", "vops", "*_*vops", "vnode", "*_vnode", "uvn_*"]
+++
# OpenBSD VFS and Filesystems

Review guidance for the virtual filesystem layer (sys/kern/vfs_*.c) and
individual filesystems (sys/ufs, sys/nfs, sys/isofs, sys/miscfs, ...).

The VFS relies on `KERNEL_LOCK` unless the code shows otherwise: check for
`KERNEL_ASSERT_LOCKED()` (`vref()` has one) and whether the syscall is
`NOLOCK`, so the `vn_*` layer takes it. Calling `VOP_*` or `vref()` without it
is a bug.

## Vnode references

- A vnode reference is taken with `vref()` and released with `vrele()`; a held,
  locked vnode is released with `vput()` (`VOP_UNLOCK` + `vrele()`, so never
  call both). `vget()` may fail. Every reference taken on a path must be
  released on every exit, including error paths.
- A reference (`v_usecount`) keeps the vnode alive; the vnode lock is separate.

## Vnode locking

- Lock a vnode with `vn_lock(vp, LK_EXCLUSIVE | LK_RETRY)` and unlock with
  `VOP_UNLOCK()`. Most `VOP_*` operations require the vnode locked on entry;
  check each op's contract. Watch lock order between two vnodes (parent before
  child in directory operations) to avoid deadlock.
- A `VOP_*` call is an indirect call through the filesystem's `struct vops`
  vector (installed via `getnewvnode()`). When adding a vop, verify the vector
  is complete. A NULL op makes the `VOP_*` wrapper return `EOPNOTSUPP`; check
  that this, or an explicit `nullop` or `spec_*` entry, is right for each op
  the filesystem does not implement.

## Lifecycle and teardown

- `VOP_INACTIVE` runs when the last reference is dropped; `VOP_RECLAIM` runs when
  the vnode is recycled and must release all filesystem-private data hung off
  `v_data`. After reclaim the vnode no longer belongs to the filesystem; using a
  stale vnode pointer past reclaim is a use-after-free.
- Buffers (`bread`/`bwrite`/`brelse`/`bdwrite`) must balance, and a `bp` is not
  used after `brelse()`. `bread()` sets `*bpp` even when it fails, so the
  buffer must still be released.

## Paths and userland input

- `namei()` lookup: mind `VOP_LOOKUP` locking, `.`/`..` and mount crossing.
- Validate lengths and offsets from userland (read/write/ioctl) before use, and
  zero-fill any structure copied back out (stat, dirent) so padding does not
  leak kernel memory.
