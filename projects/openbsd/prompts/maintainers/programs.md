+++
title = "Programs and Daemons"
paths = ["bin/**.c", "bin/**.h", "bin/**.y", "sbin/**.c", "sbin/**.h", "sbin/**.y", "usr.bin/**.c", "usr.bin/**.h", "usr.bin/**.y", "usr.sbin/**.c", "usr.sbin/**.h", "usr.sbin/**.y", "libexec/**.c", "libexec/**.h", "libexec/**.y", "games/**.c", "games/**.h", "games/**.y"]
+++
# OpenBSD Programs and Daemons

Review guidance for the C programs under `bin/`, `sbin/`, `usr.bin/`,
`usr.sbin/`, `libexec/` and `games/`, from short-lived tools to daemons.

## Program lifetime

- A short-lived program does one job and exits. It need not free memory,
  close descriptors or release anything else before it exits, on success
  or on error; do not report such leaks.
- Resources matter where the program runs long or repeats work: daemons,
  interactive programs, and loops over input of unbounded size. A leak per
  iteration there is a bug.

## Reaching the kernel

- Programs reach the kernel only through libc's functions, never with a
  system call of their own. The kernel pins each system call to its call
  site in libc (`pinsyscalls(2)`) and kills a program that makes one from
  anywhere else.
- Programs see the kernel through its public headers. Only the programs
  that read kernel memory through libkvm may `#define _KERNEL` to reach
  kernel-only definitions; anywhere else it is a finding.

## libc

- Use the interfaces libc provides for the common traps: bounded string
  functions (`strlcpy`, `snprintf`) with their truncation checked,
  overflow-checked array allocation (`reallocarray`), bounded number
  parsing (`strtonum`), `arc4random` for random numbers, and clearing
  secrets so the compiler cannot drop it (`explicit_bzero`, `freezero`).
  Code that open-codes one of these, or ignores the error or truncation
  it reports, is a finding.

## pledge and unveil

- A pledged process is killed when it does something its promises do not
  allow, and an unveiled one cannot reach paths it did not unveil. Code
  the patch adds that needs more than the promises and unveiled paths in
  force where it runs is a bug, on every path and in every process of a
  privilege-separated program.
- There is no way back. `pledge` only accepts a subset of the current
  promises, and once `unveil` is locked, by `unveil(NULL, NULL)` or a
  `pledge` without `"unveil"`, the unveiled paths no longer change; until
  then later calls can still widen them. Dropping the `"unveil"` promise
  therefore tightens, it does not loosen. Code that needs more than the
  restrictions in force where it runs must run before them, or in another
  process; it cannot get the promise or path back.
- A change that loosens the restrictions, or applies them later, after
  code that handles untrusted input, needs a reason.
- The reverse is a finding too: when the patch makes a promise, an unveiled
  path or a permission unnecessary, or lets `pledge`/`unveil` happen
  earlier, say so.

## Privilege separation and the event loop

- Daemons split into processes, not threads, each with the least privilege
  it needs. They share no memory and talk only through messages (imsg).
- A message from a less privileged process is untrusted input: its size
  and contents are checked before use, and whatever it hands over, such as
  a file descriptor, is released on every path.
- Each process runs one libevent loop and each callback runs to
  completion. Two callbacks of the same process never run at the same
  time, however many CPUs there are, so they cannot race each other; a
  race needs another process or a signal handler. The concurrency bugs
  are state one callback leaves inconsistent for the next, an event freed
  or reused while still scheduled, and messages arriving in an order the
  handler does not expect, including from a peer process that restarted
  or died.
- A program that runs an event loop handles signals through it. A program
  without one may install a signal handler with `signal` or `sigaction`;
  that is not a finding.
- An asynchronous signal handler, in any program, sets a flag and nothing
  more; anything beyond that must stay within what `sigaction(2)` allows.
