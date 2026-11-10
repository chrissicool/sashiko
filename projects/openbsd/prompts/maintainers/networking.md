+++
title = "Networking"
paths = ["sys/net/", "sys/netinet/", "sys/netinet6/", "sys/net80211/"]
symbols = ["NET_*LOCK*", "if_*", "ifq_*", "ifiq_*", "ether_*", "ip_*", "ip6_*", "m_*", "*mbuf*", "pf_*"]
+++
# OpenBSD Networking

Review guidance for the OpenBSD network stack (sys/net, sys/netinet,
sys/netinet6, sys/net80211). pf has its own locking and state/rule lifecycle;
the pf note covers it when a change touches the packet filter.

The tree at the target revision is authoritative: where a cited man page and the
code disagree, reason from the code and report the mismatch: the page needs
fixing too.

## Locking

Source: sys/sys/systm.h; sys/net/if.c.

- Most of the network stack runs under `NET_LOCK()` (a rwlock). Check whether a
  function requires it and asserts it with `NET_ASSERT_LOCKED()`; new call paths
  must hold it where the data they touch expects it.
- Some paths run without the NET_LOCK under the per-CPU/SMR model; do not assume
  a lock is held without confirming. Watch for data touched from both the
  forwarding path and ioctl/sysctl paths.

## Interface queues

Source: share/man/man9/ifq_enqueue.9; share/man/man9/ifiq_input.9;
sys/net/if.c.

- Interface output and input queues use `ifq`/`ifiq`; use the provided
  enqueue/dequeue primitives rather than touching the queue directly.
- `if_enqueue`/`ifq_enqueue` hands the mbuf to the driver; on failure the mbuf is
  freed by the queue layer, so the caller must not free it again.

## mbufs

Source: share/man/man9/mbuf.9.

- After `m_freem()`/`m_free()` the mbuf must not be used again. A function that
  consumes an mbuf (enqueues or frees it) must not let the caller free it too;
  this double free is common in error paths.
- `m_pullup()` may free the original mbuf and return a new one (or NULL). Always
  use the return value and re-check for NULL; never keep using the old pointer.
- Validate on-wire lengths before reading; do not trust header length fields.
  Ensure enough contiguous data with `m_pullup()` before dereferencing headers.
- Account for mbuf vs. cluster storage, and for the `M_PKTHDR` flag being set on
  the leading mbuf only.

## Input path context

Source: sys/net/if.c.

- `ether_input`, `ip_input`/`ip6_input`, and protocol `*_input` routines run
  from `if_input_process()` in a softnet taskq thread with the net lock held
  shared (`NET_LOCK_SHARED()`), not in a soft interrupt. Several softnet
  threads run input concurrently under that shared lock, so state they share
  needs its own lock.
