+++
title = "Networking"
paths = ["sys/net/", "sys/netinet/", "sys/netinet6/", "sys/net80211/"]
symbols = ["NET_*LOCK*", "if_*", "ifq_*", "ifiq_*", "ether_*", "ip_*", "ip6_*", "m_*", "*mbuf*", "pf_*"]
+++
# OpenBSD Networking

Review guidance for the OpenBSD network stack (sys/net, sys/netinet,
sys/netinet6, sys/net80211). pf has its own locking; the pf note covers it.

## Locking

- Most of the stack runs under `NET_LOCK()` (a rwlock). Route and PCB changes
  need it (`NET_ASSERT_LOCKED()`); new call paths must hold it where the data
  they touch expects it. Data touched from both the packet path and
  ioctl/sysctl paths needs care.
- Where a subsystem relies on `splnet()` instead of the net lock, remember
  that spl only raises the IPL and is not an MP lock.

## Input path context

- `ether_input` and `ip_input`/`ip6_input` run from `if_input_process()` in
  softnet taskq threads with the net lock held shared, concurrently, so state
  they share needs its own lock. A protocol's input runs there only if its
  `pr_flags` include `PR_MPINPUT`; otherwise it is queued and runs later in
  `ipintr`/`ip6intr` under the exclusive `NET_LOCK()`. Check the flag rather
  than assuming; set it only on input that is MP-safe.

## Queues

- Use the `ifq`/`ifiq`/`mq` primitives, never the queue internals. Enqueueing
  passes mbuf ownership to the queue on success and failure alike:
  `ifq_enqueue`/`mq_enqueue`/`mq_enlist` free what they drop (possibly another
  mbuf), so the caller must not free it again.

## mbufs

- After `m_freem()`/`m_free()` the mbuf must not be used again. A function that
  consumes an mbuf must not let the caller free it too; this double free is
  common in error paths.
- `m_pullup()` may free the original mbuf and return a new one (or NULL). Always
  use the return value and re-check for NULL.
- Validate on-wire lengths before reading; do not trust header length fields.
  Ensure contiguous data with `m_pullup()` before dereferencing headers.
- Account for mbuf vs. cluster storage, and for `M_PKTHDR` being set on the
  leading mbuf only.
