+++
title = "libc, libpthread and ld.so"
paths = ["lib/libc/", "lib/librthread/", "libexec/ld.so/"]
+++
# OpenBSD libc, libpthread and ld.so

Review guidance for the C library `lib/libc/`, the thread library
`lib/librthread/` (installed as libpthread) and the run-time linker
`libexec/ld.so/`. Every program depends on libc and ld.so, so a change here is
an ABI and a security change for the whole system.

## System calls

- Only libc and ld.so make system calls, and the kernel pins each system
  call to its call site there (`pinsyscalls(2)`); a call from anywhere else
  kills the process.
- A new or renamed system call therefore needs its stub in libc
  (`lib/libc/sys/`), and in ld.so's own stubs if ld.so uses it, because
  ld.so does not link against libc. A missing stub shows up only at run
  time.

## Symbols

- libc calls its own functions through hidden aliases, so a program that
  defines a function of the same name does not replace it inside libc.
  `lib/libc/include/README` says how a new function is marked; a missing or
  wrong marking lets a program interpose on libc's internal calls.
- ld.so's exports (`libexec/ld.so/Symbols.map`) are an ABI like any
  library's.

## libc and libpthread

- The pthread interface is split: libc's part lives in `lib/libc/thread/`,
  libpthread's in `lib/librthread/`, and the two are joined through the
  callbacks in `lib/libc/include/thread_private.h`. A change on one side
  has to fit the other.
- That callback interface is an ABI between two shared libraries; changing
  it needs both libraries bumped together.
- libc's internal locks do nothing until the program creates its first
  thread, so code that can create a thread while it holds one later
  releases a lock it never took.
- Shared state in libc is locked or kept per thread, or the interface is
  documented as not thread-safe.

## Signals

- `sigaction(2)` lists the functions a signal handler may call, including
  the ones that are signal-safe only on OpenBSD. A function on that list
  must stay signal-safe: a change that makes it take a lock, allocate, or
  touch shared state is a bug, and so is a change that makes its documented
  behaviour and the list disagree.

## ld.so

- ld.so runs first in every process, set-user-ID ones included, and parses
  objects and environment before the program has any say. Its parsing must
  hold against malformed objects, and anything the environment can change
  about what it loads must be ignored for set-user-ID programs.
- Code that runs before ld.so has relocated itself must not use data that
  needs relocation.
