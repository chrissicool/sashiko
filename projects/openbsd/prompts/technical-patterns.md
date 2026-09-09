# OpenBSD Technical Patterns and Anti-Patterns

Use these as concrete things to check for. They are common sources of real bugs
in OpenBSD kernel changes. None of them is automatically a bug; verify against
the actual code path before reporting.

## Allocation
- `pool_get(9)` / `malloc(9)` with `PR_WAITOK`/`M_WAITOK` can sleep. They must
  not be called while holding a `mutex(9)`, at raised `spl`, or in an interrupt
  context. Use `PR_NOWAIT`/`M_NOWAIT` there and check for a NULL return.
- Every `pool_get`/`malloc` needs a matching `pool_put`/`free` on every path,
  including error paths. `free(9)` requires the same size argument that was
  allocated (or 0).
- A `PR_NOWAIT`/`M_NOWAIT` allocation can fail; dereferencing the result without
  a NULL check is a bug.

## Locking and interrupts
- `splnet()`/`splbio()`/etc. must be balanced by `splx()` on every path,
  including early returns and error gotos. Saving the old IPL and restoring it
  is mandatory.
- Do not sleep (tsleep/msleep, pool_get with PR_WAITOK, rw_enter on a contended
  lock) while holding a `mutex(9)` or at raised spl.
- Network stack code generally runs under `NET_LOCK()`. Check whether a function
  asserts or requires it (`NET_ASSERT_LOCKED()`), and whether new call paths
  honour it.
- Watch for lock-order inversions between subsystem locks (e.g. `NET_LOCK` vs a
  driver mutex) that can deadlock.

## mbufs and the network stack
- After `m_freem(9)`/`m_free(9)` the mbuf must not be touched again; returning a
  freed mbuf to a caller that frees it again is a double free.
- `m_pullup(9)` may free and reallocate; the old pointer is invalid afterwards
  and the return value must be re-checked for NULL.
- Validate lengths before reading packet data; do not trust on-wire lengths.

## Deferred work and teardown
- A `timeout_add(9)` must be cancelled with `timeout_del(9)` (and barrier where
  needed) before the memory it references is freed; likewise `task_add(9)` work.
- On detach, ensure interrupts are disabled and pending callbacks are drained
  before freeing softc state.
- A `task_add(9)` callback runs on a shared taskq thread and must not yield the
  CPU with `sched_pause(yield)` (or otherwise block for long) to spread out
  long-running work: doing so stalls every other task queued on the same taskq.
  A callback with more work to do should return and re-enqueue itself with
  `task_add(9)` so other tasks on the queue can make progress between runs.
- The kernel does not preempt kernel code. A kernel thread whose loop runs
  unbounded work, such as a taskq runner or a thread draining a queue, calls
  `sched_pause(yield)` on each iteration so other threads get the CPU; without
  it they wait until the loop ends. A task callback is the exception above: it
  returns and re-enqueues itself instead.
- Tasks on `systq` run on CPU 0 only, so they never run in parallel with
  each other or with other work bound to CPU 0. Tasks on `systqmp` run on
  any CPU, in parallel with everything else.

## SMR (safe memory reclamation)
- An object unlinked from an SMR-protected list/pointer is still reachable by
  readers until a grace period passes. Freeing it directly is a use-after-free;
  the free must be deferred with `smr_call(9)` or gated behind `smr_barrier(9)`.
- SMR read-side critical sections (`smr_read_enter`/`smr_read_leave`) must not
  sleep or block; flag a sleeping call (tsleep/msleep, `rw_enter`, `PR_WAITOK`)
  inside one.
- The `smr_barrier()`/`smr_flush()` caller must not hold a lock that a pending
  SMR callback needs, or it deadlocks. Reads of an SMR-protected pointer must go
  through `SMR_PTR_GET()` (or a write-side lock + `SMR_PTR_GET_LOCKED()`), not a
  bare dereference.

## Claims and review feedback
- When a commit message or comment says "all paths", "only once", "exclusively",
  "never" or "always", verify it by enumerating every hit (`git_grep` the
  symbol and account for each one), not by sampling the sites the diff touches.
  Every hit it fails to account for is either a bug or a correction the message
  needs.
- Code changed in response to review feedback gets the same scrutiny as new
  code. When the message or the thread shows that a reviewer suggested the exact
  change, verify the suggestion's semantics independently. Suggestions are often
  made by name ("there is a simpler helper for that") and silently change
  locking, sleeping or error behaviour. A reviewer's endorsement is not proof
  that the change is correct.

## Assertions
- `KASSERT(9)` is compiled into shipped kernels: GENERIC carries
  `option DIAGNOSTIC`. An assertion that untrusted, remote, or unprivileged
  input can reach is a live panic, not a debugging aid.
- An assertion that states an invariant every in-tree caller already satisfies
  is documentation of that contract. Check whether a caller can break it before
  treating the assertion itself as the bug.

## Kernel configurations
- The installation media boot RAMDISK kernels, built with `SMALL_KERNEL`.
  They carry only what installation needs, such as disks and network, and
  leave out the rest: power management, sensors, debugging aids and similar.
  Code the patch adds that installation does not need belongs under
  `#ifndef SMALL_KERNEL`; without the guard it grows every RAMDISK kernel.
- A guard must not cut out what installation needs, and both configurations
  must still build: code under the guard that is still referenced outside it
  breaks the RAMDISK build.

## Userland boundary
- `copyin(9)`/`copyout(9)`/`copyinstr(9)` return errors that must be checked.
- Zero-fill structures copied out to userspace so padding does not leak kernel
  memory.
- Integer overflow in size/length math before an allocation or copy is a
  classic vulnerability; check for it.

## Byte order and device access
- Use the byte-order helpers (`letoh32`, `htole16`, `betoh32`, ...) for
  on-device and on-wire data; a missing conversion is a bug on the other endian.
- `bus_dmamap_sync(9)` must be called with the correct direction before/after
  DMA; missing syncs cause stale data on non-coherent platforms.
