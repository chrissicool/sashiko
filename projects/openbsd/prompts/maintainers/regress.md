+++
title = "Regression Tests"
paths = ["regress/"]
+++
# OpenBSD Regression Tests

Review guidance for the regression tests under `regress/`, driven by the
`bsd.regress.mk` framework (`REGRESS_TARGETS`, `REGRESS_SETUP`,
`REGRESS_CLEANUP` and friends).

`regress/` mirrors the source tree: the tests for `lib/libc/` live in
`regress/lib/libc/`, those for `sys/net/` in `regress/sys/net/`, and so on.
A new test goes into the directory that mirrors the code it tests, and the
code it tests is found by stripping the `regress/` prefix.

## Code quality

- Test programs and scripts are short-lived tools, and the policy is loose:
  code quality may be low, even in new code. Do not report style, memory
  or descriptor leaks, missing error handling or robustness in test code.
- Do report a test that cannot fail, or that checks something other than
  what it claims to: a missing comparison, or a result that is never
  looked at.

## Preconditions

- The base system is exactly what this source tree builds; anything else
  is a package, installed under `/usr/local`. Perl is in base, Python is
  not, so a Python script and every Python module it imports (scapy, for
  example) come from packages. When unsure whether a program or module is
  in base, search the tree for its sources.
- A test that needs something outside base, or root, a remote machine or
  special hardware, checks for it first and skips when it is missing, as
  `bsd.regress.mk(5)` describes: print `SKIPPED` and exit 0. Find the
  preconditions from what the test runs and opens; one it uses without
  checking is a finding, since the test then fails on a machine without
  it.

## Leave the system as it was

- A test that changes the system tears its change down again, whether
  the test passes or fails: files outside the object directory, processes
  it started, network interfaces, routes, routing domains, pf rules and
  anchors, sysctl values, mounts and vnd devices, users and groups.
- Nothing stale stays behind for the next test or the next run: a leftover
  daemon, socket, lock file or interface can make an unrelated test fail
  or pass.
- The framework offers steps for this: setup before each test
  (`REGRESS_SETUP`) or once before all of them (`REGRESS_SETUP_ONCE`), and
  cleanup after all of them (`REGRESS_CLEANUP`). A test may use them or
  roll its own; either way, whatever its setup creates its teardown
  removes, and generated files are removed by `make clean`.
