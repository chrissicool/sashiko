+++
title = "Terminals (tty, termios, pty)"
paths = ["sys/kern/tty*", "sys/sys/tty.h", "sys/sys/termios.h", "sys/sys/ttycom.h", "sys/sys/ttydefaults.h", "share/man/man4/tty.4", "share/man/man4/termios.4", "share/man/man4/pty.4"]
symbols = ["tty", "linesw", "ttyinput", "ttyopen", "ttyclose", "ttylclose", "ttymodem", "nullmodem", "ttysleep*", "ttywait*", "ttywflush", "ttyflush", "ttymalloc", "ttyfree", "ttioctl", "ttread", "ttwrite", "ttstart", "ttwakeup*", "ttsetwater", "ttspeedtab", "t_oproc", "t_param", "t_hwiflow", "t_rawq", "t_canq", "t_outq", "t_session", "t_pgrp", "clalloc", "clfree", "b_to_q", "q_to_b", "ndflush", "catq", "constty", "TIOC*", "PTMGET", "pt_softc", "ptcwakeup", "ptsstart", "ptsstop", "ptyioctl", "ptytty"]
+++
# OpenBSD Terminals (tty, termios, pty)

Review guidance for the tty layer, termios, line disciplines, clists,
`/dev/tty`, ptys and `/dev/ptm` (`sys/kern/tty*.c`), and the tty glue in serial
drivers. The tree at the target revision is authoritative: check every rule
against it, and where a cited man page and the code disagree, reason from the
code and report the mismatch: the page needs fixing too.

## Context and locking

Source: sys/sys/tty.h; sys/kern/tty.c; sys/kern/vfs_vnops.c;
sys/kern/spec_vnops.c; sys/kern/kern_softintr.c; sys/arch/amd64/amd64/intr.c;
sys/dev/ic/com.c; share/man/man9/spl.9.

- `struct tty` has no lock of its own; the kernel lock plus `spltty()` protect
  it. `vn_read()`/`vn_write()`/`vn_ioctl()` take `KERNEL_LOCK()`, as do
  handlers established without `IPL_MPSAFE`. A path into tty code without the
  kernel lock (an `IPL_MPSAFE` handler, an unlocked syscall) is a race.
- Drivers call `l_rint`, `l_modem` and `l_start` at `IPL_TTY` (`com.c`:
  `comintr()` and its soft interrupt `comsoft()`), so `t_oproc` and
  `t_hwiflow`, reached from `ttyinput()`, must not sleep. Code above `IPL_TTY`
  (`splserial()`) must not touch the tty subsystem (spl.9).
- Process-context test-then-change of `t_state`, queues or termios fields runs
  under `spltty()`, as in `ttioctl()`; callers of `splassert(IPL_TTY)`
  functions (`ttypend()`, `ttyunblock()`, `ttnread()`) must be at `spltty()`.
  Clist primitives raise `spltty()` per call, not across a sequence.
- Sleep for a tty with `ttysleep()`/`ttysleep_nsec()`, not a bare `tsleep()`:
  they return `ERESTART` when `ttyclose()` bumped `t_gen` meanwhile. specfs
  drops the vnode lock around `d_open`/`d_read`/`d_write`, so after any sleep
  (`uiomove()`, `M_WAITOK`) re-check `TS_ISOPEN` and carrier, as `ptcwrite()`
  does.

## Line disciplines and the driver contract

Source: sys/sys/conf.h; sys/kern/tty_conf.c; sys/kern/tty.c;
sys/kern/tty_nmea.c; sys/kern/tty_msts.c; sys/kern/tty_endrun.c;
sys/net/ppp_tty.c; sys/dev/ic/com.c.

- Drivers reach the discipline only through `linesw[tp->t_line].l_*`; calling
  `ttyinput()`, `ttread()` or `ttwrite()` directly bypasses a PPP or NMEA
  discipline on the line. `l_modem` returning 0 means drop DTR.
- Ioctl order is `l_ioctl`, `ttioctl()`, then driver requests. The first two
  return -1 for "not mine"; the driver maps a final -1 to `ENOTTY`. Port
  reconfiguration such as `TIOCSFLAGS` checks `suser()`. `d_stop` is
  mandatory: `ttyflush()`, `ttymodem()` and `TIOCSTOP` call it unconditionally.
- `TIOCSETD` checks only the index (`ENXIO`), so each non-termios discipline
  checks `suser()` in `l_open` (`pppopen()`, `nmeaopen()`, `mstsopen()`,
  `endrunopen()`), and its `l_close` frees `t_sc`, resets `t_line` to
  `TTYDISC` and chains to `linesw[TTYDISC].l_close`.

## termios requests and t_param

Source: sys/kern/tty.c; share/man/man4/termios.4; sys/dev/ic/com.c.

- `TIOCSETA`/`TIOCSETAW`/`TIOCSETAF` reject only negative speeds; the rest is
  `t_param`'s job. It runs at `spltty()` before `tp->t_cflag` and the speeds
  change, so it reads its argument, not `tp`, and returns `EINVAL` for an
  unsupported speed (`ttspeedtab()` returns -1) or `c_cflag` before touching
  hardware: `ttioctl()` commits only on 0. Call `ttsetwater()` after changing
  `t_ospeed`.
- Modifying requests are listed at the top of `ttioctl()` so a background
  process gets `SIGTTOU` or `EIO` (termios.4 "Terminal Access Control"); a new
  modifying request belongs there.

## Queues and flow control

Source: sys/sys/tty.h; sys/kern/tty_subr.c; sys/kern/tty.c;
sys/kern/tty_pty.c; sys/dev/ic/com.c.

- Only `tty_subr.c` touches clist internals (tty.h). `putc()` returns -1 when
  full and `b_to_q()` the count **not** queued; an unchecked result drops data.
- `ttwrite()` sleeps on `&tp->t_outq` while `t_outq.c_cc > t_hiwat`;
  `t_oproc` sets `TS_BUSY`, honours `TS_TTSTOP`, and calls `ttwakeupwr()` as
  the queue drains (`comstart()`), or writers sleep forever. Input is capped at
  `TTYHOG(tp)` by `ttyinput()`; a path that queues input around it (pty
  `TIOCREMOTE`) bounds itself the same way.
- tty data includes passwords: consumed clist bytes are zeroed and `clfree()`,
  `ttwrite()`, `ptcread()` and `ptcwrite()` `explicit_bzero()` their buffers.
  A new buffer of tty data must be cleared too.

## Sessions and the controlling terminal

Source: sys/kern/tty.c; sys/kern/tty_tty.c; sys/kern/kern_proc.c;
sys/kern/vfs_vnops.c; share/man/man4/termios.4.

- `TIOCSCTTY` is for a session leader without a controlling tty, on a tty no
  other session holds, or on its session's own tty; otherwise `EPERM`. It
  takes the `SESSHOLD` behind `t_session` that `ttyclose()` drops; other
  assignments must balance likewise.
- `TIOCSPGRP` and `FIOSETOWN` need the caller's controlling tty (`ENOTTY`) and
  a process group (`EINVAL`) in the caller's session (`EPERM`). `TIOCNOTTY`
  exists only in `cttyioctl()` and refuses session leaders.
- `t_pgrp` holds no reference (`pgdelete()` clears it) and `s_leader` is
  NULLed on leader exit: after a sleep either may be NULL. `pgsignal()`
  accepts NULL; other uses check, as `ttymodem()` and `TIOCGSID` do.
- On leader exit `killjobc()` signals the foreground group, drains, and
  revokes the tty, giving the termios.4 "Modem Disconnect" behaviour.

## Open, close, and teardown

Source: sys/kern/tty.c; sys/kern/spec_vnops.c; sys/dev/ic/com.c;
sys/dev/usb/ucom.c; sys/dev/wscons/wsdisplay.c; share/man/man4/tty.4.

- A blocking open sleeps with `TS_WOPEN` until `CLOCAL` or `TS_CARR_ON`;
  without either, an open tty reads EOF and writes `EIO`. `TIOCEXCL` only sets
  `TS_XCLUDE`; the driver's open enforces it (`EBUSY` unless `suser()`).
- Close (last close or revoke) is `l_close`, hardware shutdown, `ttyclose()`.
  `ttyclose()` clears `constty`, the session and `t_pgrp`, zeroes `t_state`
  and bumps `t_gen`; skipping it leaks the session and can leave `constty`
  dangling.
- Detach `vdevgone()`s every minor (dial-in and cua), stops soft interrupts
  and timeouts, then calls `ttyfree()`, which does not delete `t_rstrt_to`: a
  driver arming it calls `timeout_del()` first (`wsdisplay.c`).

## Pseudo-terminals

Source: sys/kern/tty_pty.c; sys/sys/conf.h; share/man/man4/pty.4.

- Master and slave are one `struct tty` and one `pt_softc`, found by minor
  number alone, and share code: `ptcioctl`/`ptsioctl` and `ptctty`/`ptstty`
  are conf.h aliases of `ptyioctl()` and `ptytty()`, and only
  `cdevsw[major(dev)].d_open == ptcopen` tells the sides apart. For a change
  to shared code or state, establish which side reaches it and whether the
  other side must not.
- The master sees the queues reversed: it reads the slave's `t_outq` and
  feeds its input, so master `FIONREAD` reports `t_outq`, `ptsstop()` swaps
  `FREAD` and `FWRITE` before `ptcwakeup()`, and `pt_selr`/`pt_selw` serve
  the master. The slave polls through `ttkqfilter()`, the master through
  `ptckqfilter()`; `ptcwrite()` and `filt_ptcwrite()` must apply the same
  space test.
- A non-NULL `t_oproc` marks the master open (`ptcopen()`, `ptcclose()`,
  `pty_isfree()`, slave read/write). `pt_softc` entries are never freed, but
  the array is reallocated under `pt_softc_lock`: no pointer into it survives
  a sleep.
- `PTMGET` uses a root credential only for the VOPs in `ptm_vn_open()`, gives
  the slave to the caller's real uid with mode 0620, and revokes earlier users
  before opening it (pty.4). Keep both properties.

## Userland boundary, pledge, and the console

Source: sys/kern/sys_generic.c; sys/sys/ttycom.h; sys/kern/kern_pledge.c;
sys/kern/tty.c.

- `sys_ioctl()` copies in `IOC_IN` and zero-fills `IOC_OUT` buffers; handlers
  use `data` directly, never `copyin()`/`copyout()` it. Sizes are encoded in
  the request numbers, so resizing `termios`, `winsize` or `ptmget` is an ABI
  change. Data leaving another way (`ptcread()`, `ttystats_init()`) must be
  fully initialised.
- Pledged processes get only the tty ioctls `pledge_ioctl()` lists under
  "tty", gated on `VISTTY`; a new one is refused until listed, and listing it
  widens what pledged programs can do.
- There is no `TIOCSTI`: only the pty master feeds a tty's input from
  userland. A new ioctl path to `ttyinput()` or `l_rint` is a security change.
- `TIOCCONS` needs read access to `/dev/console` (`VOP_ACCESS(VREAD)` after a
  pledge- and unveil-checked `namei()`), returns `EBUSY` while another open tty
  with carrier holds `constty`, and is absent from the pledge list.
