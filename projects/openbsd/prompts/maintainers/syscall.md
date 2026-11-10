+++
title = "System Calls"
paths = ["sys/*/syscall*"]
symbols = ["sys_*", "copyin*", "copyout*", "SCARG"]
+++
# OpenBSD System Calls

Review guidance for system-call entry points: the table in
`sys/kern/syscalls.master` (which generates `init_sysent.c` and the
`syscallargs.h` argument structs) and the `sys_*` handlers across `sys/kern`.
Handlers read arguments with `SCARG(uap, name)`. The userland-boundary notes
in technical-patterns.md and the security stage also apply.

## ABI compatibility

- A syscall marked `NOLOCK` in `syscalls.master` runs without `KERNEL_LOCK`;
  confirm the handler is genuinely MP-safe before relying on that.
- Programs reach a system call only through its libc stub, which the
  kernel pins with `pinsyscalls(2)`. A new or renamed system call needs
  that stub in `lib/libc/sys/Makefile.inc` (and in ld.so if ld.so uses
  it); without it the call fails only at run time.

## Parameter trust boundaries

Syscall parameters come from user-controlled registers or stack slots. A
parameter that is only meaningful when a specific flag is set may contain
arbitrary garbage when that flag is absent — userspace is not required to
zero-fill unused arguments. When syscall args are copied into a kernel struct,
each field inherits the trust boundary of its source argument and stays garbage
outside the flag gate even though it looks initialised in C. When a refactor
moves a check across a flag gate, verify every variable the check uses is valid
in the broader scope.

Report as a bug any validation, arithmetic, or comparison that uses a
flag-gated syscall parameter outside the scope of its flag gate.

## copyin / copyout

- `copyin(9)`, `copyinstr(9)`, and `copyout(9)` return an error that must be
  checked; a faulting user address is a normal outcome, not success.
- Validate a user-supplied length against the actual remaining space in the
  kernel buffer before transferring. A transfer size computed as `min(len, ...)`
  where `len` is the whole buffer rather than the remaining (`total - consumed`)
  space reads or writes past the buffer end.
- Zero-fill any structure copied out so padding and unset fields do not leak
  kernel memory; prefer `sizeof(variable)` over `sizeof(type)` so the size
  tracks the object actually being transferred.
