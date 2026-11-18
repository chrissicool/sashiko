+++
title = "Libraries"
paths = ["lib/"]
+++
# OpenBSD Libraries

General review guidance for the libraries under `lib/`. Libraries with their
own notes follow these notes as well.

## ABI

- A shared library exports a fixed interface, listed in its `Symbols.map`
  or `Symbols.list`. Adding, removing or changing an exported symbol, a
  public structure or documented behaviour is an ABI change and needs the
  matching bump in the library's `shlib_version`; bumps are often committed
  separately, so a missing bump is a question for the author, not a bug.
- Internal symbols stay out of the public headers and the user's
  namespace.

## Libraries are not programs

- A library cannot know how long its caller runs, so it must not leak, on
  any path, including error paths.
- A library must not exit, print to stdout or stderr, or install signal
  handlers on behalf of its caller; it reports errors through return
  values and `errno`.
- A library must be safe to use from a threaded program, or its man page
  says that it is not.

## Kernel internals

- Userland sees the kernel through its public headers. Only libkvm and the
  programs that read kernel memory through it may `#define _KERNEL` to
  reach kernel-only definitions; anywhere else it is a finding.
