# Git process limit

Reviews run git for their worktree, their patch and the model's tools, and
each of those git processes can take a large share of the host's memory and
CPU. `src/git_limit.rs` caps how many of them run at once across every review
one process drives. That covers two cases.

**Many reviews starting together.** A review spends most of its life bound by
CPU: its tools grep the whole tree again and again, and every grep of a
revision inflates each blob from the object store anew. Early on, the model
calls its tools most heavily. When many reviews start at once, as in a benchmark run, those early
bursts overlap, and the host runs short of RAM and swaps. If it gets bad
enough, slowed commands could in principle hit their tool timeouts. Later the
reviews drift apart and the load levels out. The limit queues the excess
during that startup spike.

**Unbounded parallel tool calls.** A single model turn can issue any number of
git tool calls in parallel, and nothing else caps them. Without the limit, one
review could start enough git processes to effectively DoS the host.

## Limit

`[review] max_git_processes` sets the number of slots. Unset, it is the
number of CPUs the process may use. Every git command runs with
`grep.threads=1`, so one slot running `git grep` is one CPU.

## Commands that take a slot

A command runs inside `git_limit::with_slot()`, which takes a slot before
the command starts and gives it back when it ends. `with_slot()` takes a
closure and builds the command's future only once the slot is held: tokio's
`Command::output()` and `status()` spawn the child when called, not when
first polled, so a future built before the wait would run its command
without a slot. These commands take a slot:

- every `git reset --hard`: the checkout of a review's worktree, and the
  checkout of each commit of a series given as commits;
- `git am`, applying the patch;
- prefetch's two `git grep` lookups, for definitions and for external
  callers, which run before the model's first turn;
- every command run through `src/toolbox/command.rs`: the model's tool
  commands, and the fixes check and other short git queries.

Cheap lookups such as `rev-parse` or reading a single blob with `git show` do
not take one.

## Slot owner

One process owns the slots, a tokio `Semaphore` with the limit's permits.
The daemon and the benchmark command set it up with the configured limit
when they create their `Reviewer`. Their reviews run in worker processes,
and a worker asks the owner for each slot.

A worker that talks to its parent over stdio, with an `ai.provider` that
starts with `stdio-`, asks over that link. Any other process, such as a
local review, owns a semaphore of its own with one slot per CPU and takes
its permits directly.

## Envelopes

Three envelopes, one line of JSON each on the worker's stdio link, carry a
slot. The `tx_id` comes from the same counter as the worker's `ai_request`s,
so it names one slot request among all of the worker's transactions. None of
them carries a payload.

| Envelope | Direction | Meaning |
|---|---|---|
| `git_acquire` | worker to parent | asks for a slot |
| `git_granted` | parent to worker | the slot for that `tx_id` is held |
| `git_release` | worker to parent | gives the slot back |

```json
{ "type": "git_acquire", "tx_id": 12, "payload": null }
```

The worker keeps a pending entry for each `git_acquire` and wakes the waiting
command when its `git_granted` arrives. Dropping the slot sends
`git_release`.

The parent answers each `git_acquire` in a task of its own, so a wait for a
permit never holds up the worker's other envelopes. It keeps the permits of
one worker in a table owned by that worker's read loop. `git_release` drops
the permit. When the worker exits, or its pipe breaks, the read loop ends and
every permit still held goes back with the table.

## Lost link

When the worker's stdin reader ends, the link to its parent is gone and the
worker is about to stop. Every pending request is woken without a slot, and
later requests get none either: the worker's last commands run without a
limit rather than wait forever.

## Timeouts

A command's own timeout starts once it holds its slot. A timeout that also
covered the wait would give up on a short command, such as the fixes check
with its 5 s limit, whenever every slot was busy, and the command would never
run. `capped_output_with_limit_within()` takes the slot first and then starts
the timeout.

## Nesting

Work that holds a slot must not ask for another one. Once every slot is held
by work waiting for a second slot, no git command runs again. `with_slot()`
marks the future it runs with a tokio task-local, and a request made inside
that future fails at once instead of waiting; debug builds panic, so the test
suite catches it. Work in a task spawned from inside is not marked, so it must
not ask for a slot either. Futures joined side by side in one task each run in
a scope of their own, so they may each hold a slot.

## Cancellation

A request must not be cancelled while it waits for a slot. Its `git_acquire`
has already gone out, and the parent grants it anyway. The worker finds no one
waiting and sends no `git_release`, so the slot stays held until the worker
exits. Each such leak takes one slot away from every review for that worker's
lifetime, and enough of them stop all git work.

So no `timeout()` or `select!` may wrap `with_slot()` or a call that waits
in it. A review that fails as a whole is the one exception: its worker
exits, and the parent takes back every slot the worker held.

When a slot is owned locally, a dropped wait gives up its place in the queue
and leaks nothing.
