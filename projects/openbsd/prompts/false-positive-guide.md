# Avoiding False Positives in OpenBSD Review

Before reporting a finding, rule out these common mistakes. To discard a
concern you must find concrete evidence in the code that invalidates it; if you
cannot, keep the finding. Do not invent a safety guarantee that you cannot point
to in the source.

## Locking and context
- Do not claim a missing lock without checking for an enclosing `NET_LOCK()`,
  `KERNEL_LOCK()`, or an assertion (`NET_ASSERT_LOCKED`, `MUTEX_ASSERT_LOCKED`,
  `rw_assert_wrlock`) that shows the lock is already held by the caller.
- Only system calls marked as `NOLOCK` in `sys/kern/syscalls.master` do not
  run with `KERNEL_LOCK` held.
- Only interrupt routines flagged as `IPL_MPSAFE` do not run with `KERNEL_LOCK`
  held. There are similar `*MPSAFE` flags for other subsystems.
- Reference budget (MANDATORY). For any suspected use-after-free where the other
  side is a `timeout(9)` or `task(9)` handler, an interrupt handler or an
  `smr_call(9)` callback, list what keeps the object alive on each side
  (references, held locks, open SMR read-side sections, barriers the freeing
  side has completed) up to the free. Report only if the free can run while
  the using side still holds a pointer with no pin. When
  `locking.md` is in context, apply its "Object lifetime and
  use-after-free" section. Required output: the `budget:` line defined there
  when it is in context, otherwise the pins held on each side and the free
  point. If analysis already produced one, check it against the code again
  rather than copying it.
- Name both sides of a race. A race finding must state the two contexts that
  interleave and what each runs under: its spl level, the locks it holds
  (`KERNEL_LOCK`, `NET_LOCK`, a mutex or rwlock), or the taskq that runs it.
  Two paths serialized by the same lock, the same single-threaded taskq, or an
  spl that blocks the other's interrupt cannot interleave. A finding that
  cannot name a second context that actually runs concurrently is not a race.
- Do not flag a `PR_WAITOK`/`M_WAITOK` allocation as "sleeping in atomic
  context" unless you have established the call actually runs at raised spl, in
  an interrupt handler, or while holding a mutex.
- `splx()` restoring a saved IPL inside a helper that was entered at a known IPL
  is not an imbalance; trace the matching `splnet()`/`splx()` pair.
- Interrupt routines and other critical sections are allowed to call `free(9)`
  and `pool_put(9)` when they run below `IPL_VM`.
- Interrupt routines and other critical sections are allowed to call `wakeup(9)`
  when they run below `IPL_SCHED`.

## Memory and mbufs
- `m_pullup()` returning the same or a new mbuf is expected; only flag use of the
  pre-pullup pointer if the code actually keeps using it.
- A `free(9)` with a size argument of 0 is valid (size is then ignored); do not
  report it as a size mismatch. But mark it as style bug in new code.
- Reference-counted objects (`refcnt_rele`) are freed only when the count hits
  zero; a `_rele` that is not the last reference is not a use-after-free, when
  the caller has checked the result.

## API contracts and callers
- Do not report that a new or refactored internal helper could fail if a
  hypothetical caller passed it something invalid -- a NULL softc, an unaligned
  address, a zero length, an mbuf without the header it expects. Report it only
  when a caller that already exists in the tree, or one added by this series,
  actually violates the contract. Find that caller; do not posit one.
- Before claiming a helper is called against its contract, read the helper and
  its man page. Do not infer what it accepts from its name: a lookup that takes
  an address may well accept any address inside a range rather than the exact
  base of one.
- Do not report that an API lacks something its man page promises, such as
  `strlcpy(9)` leaving the destination terminated whenever the size is nonzero,
  unless you can quote the implementation that defeats the promise. A callee's
  documented guarantee holds for every caller: finding a caller that does not
  check for it is not evidence that the guarantee fails, and a missing
  defensive check at the call site is not a bug.
- A newly added `KASSERT(9)` or `panic(9)` that states an invariant every
  in-tree caller already satisfies is not a denial of service on its own. Report
  it only when you can name a caller that reaches it with untrusted, remote, or
  unprivileged input -- in which case it is a real panic, because GENERIC builds
  with `option DIAGNOSTIC`.
- The same bar holds for a dismissal. A contract is upheld only if every
  existing caller and entry point upholds it: "this caller checks it" does not
  clear a helper that another caller reaches unchecked. Find all callers with
  `git_grep` before you dismiss.
- Do not wave away an unpaired init and teardown, a swallowed error, or state
  overwritten before something reads it as a harmless no-op or as intended
  behaviour. Dismiss it only when code shows the omission is handled.

## Moved is not removed
- A finding that the patch removes a lock, a check, a free or an unlock must
  quote the `-` line that removes it, and show that the new code does not do
  the same elsewhere: in a callee the patch moves it into, in a case it falls
  through to, or in a caller. If no `-` line removes it, or the new code still
  does it, the claim is wrong.

## Incomplete fixes
- A claim that a fix is incomplete names the failure the patch fixes and
  shows a concrete path that still reaches it after the patch: the input, the
  state, and why the new code does not stop it. If you cannot show that path,
  it is not a finding. A fix that differs from the one you would have written
  is not incomplete.
- Do not accept a new check, early return or guard as sufficient on sight.
  List the states in which it does not hold and follow each to the failure;
  a guard that only narrows the trigger leaves the bug in place.
- The same bug often exists in more than one place: IPv4 and IPv6 twins,
  machine-dependent copies per architecture, drivers that share a pattern,
  code duplicated between libc and ld.so. When a patch fixes one copy, check
  the others. Report an unfixed copy
  only when you can show the same failure is reachable there, and report it as
  pre-existing, since the diff leaves that copy as it was.

## Existing vs. introduced
- A problem is pre-existing only if it could show up before this diff: it sits
  in code whose reachability, inputs, and behaviour the diff leaves untouched.
  Say so explicitly when you report it, and do not attribute it to the patch.
- A problem that could not show up before the diff and can after it was
  introduced by the diff, even when the faulty code itself is older. That covers
  a diff that makes an old bug reachable, triggers it, exposes it, or relies on
  the broken path. A defect the diff only moves or renames, without changing
  whether or how it can be reached, is still pre-existing. When the `+` lines
  alone do not settle that, read the file at the parent revision.
- A later patch in the same series may complete or fix the change; do not report
  an "incomplete" finding if a subsequent patch you can see resolves it. This
  covers a helper nothing calls yet, a field nothing reads yet, and wiring that
  lands one patch later: judge it against the state at the end of the series,
  not against this patch alone. Do not trust an unverifiable promise in the
  commit message, though.

## Style vs. bug
- KNF/style(9) deviations are Low severity, not correctness bugs; do not inflate
  them.

## Performance
- Do not report a micro-optimisation, or a cost on a one-shot path without
  fan-out, as a performance regression.
- A lock, barrier or sleep a patch adds for correctness is not a performance
  regression. Its cost is a finding only when a cheaper construction gives the
  same guarantee, and the concern names it.
