+++
title = "Device Drivers"
paths = ["sys/dev/"]
symbols = ["config_*", "cfattach", "cfdriver", "bus_space_*", "*bus_dma*", "*_intr_establish", "spl*"]
+++
# OpenBSD Device Drivers

Review guidance for drivers under `sys/dev/`: core logic in `sys/dev/ic/`, bus
attachments in `sys/dev/pci/`, `usb/`, `fdt/`, `acpi/` and so on.

## autoconf lifecycle

- Drivers follow autoconf(9): `match` probes, `attach` sets up the softc and
  hardware, `detach` tears down, and `activate` carries power transitions.
- At attach, hardware and softc state is initialised before the interrupt is
  established, or the handler can run against uninitialised state.
- At detach, interrupts are disabled and pending timeouts and tasks drained
  before anything is freed, or a handler or callback touches freed memory.
  Teardown mirrors attach, including attach failing halfway.
- Only USB and similar removable buses attach and detach devices while the
  system runs. The kernel does not hotplug PCI devices, so do not review a
  PCI driver for surprise removal.
- `loadfirmware(9)` reads from the root filesystem, which is not mounted yet
  while devices attach at boot. A driver that needs firmware defers loading
  it until after the root filesystem is mounted, with `config_mountroot()`
  (see `config_defer(9)`); loading it directly from `attach` fails at boot.

## Power transitions

- `activate` brackets a suspend with two pairs: `DVACT_QUIESCE` then
  `DVACT_SUSPEND` on the way down, `DVACT_RESUME` then `DVACT_WAKEUP` on the
  way up. `DVACT_POWERDOWN` powers the device off where the platform
  suspends to idle.
- Quiesce and wakeup run with interrupts available and may sleep, take
  sleepable locks and load firmware. Suspend and resume run with interrupts
  disabled and may only touch registers and busy-wait with `delay(9)`.
  Sleeping, `M_WAITOK`, `loadfirmware` or waiting for an interrupt in suspend
  or resume is misplaced and belongs in the other half of the pair.
- The shape that follows: stop the device and drain at quiesce, save state
  at suspend, restore it at resume, bring the device back into service at
  wakeup.
- Coming back up re-establishes everything the hardware lost, not only what
  going down tore down: setup added to `attach` with no matching path at
  resume or wakeup works until the first suspend.
- Only what was running is restarted; an interface the user had brought
  down stays down.

## Parent ordering, failure and deactivation

- A parent passes power transitions to its children with
  `config_activate_children()`, children going down before the parent and
  coming up after it.
- Resume cannot fail; only a failed suspend is rolled back. A suspend path
  that gives up halfway leaves the device resumable.
- `DVACT_DEACTIVATE` marks a device gone, usually because it was unplugged,
  before detach. The hardware may already be absent, so the handler must not
  touch it: it marks the device dying, wakes sleepers and fails new work. A
  non-zero return vetoes the detach.

## bus_space and bus_dma

- Registers are accessed through `bus_space(9)` with the right handle, offset
  and width.
- DMA goes through `bus_dma(9)`: maps are created, loaded, synced in the
  right direction before and after each transfer, then unloaded. A missing
  `bus_dmamap_sync` gives stale data on non-coherent platforms.
- A descriptor is only touched while the CPU owns it, and hardware-written
  fields are read only after a sync.

## Interrupts, locking and byte order

- Interrupt handlers do not sleep or allocate with `M_WAITOK`/`PR_WAITOK`.
  State shared with a handler is protected with `spl(9)` or a `mutex(9)` at
  the right IPL, released on every path.
- An interrupt handler runs on CPU 0, unless it is established with an
  `*intr_establish*` variant that takes a CPU and is given a CPU other than
  CPU 0. A handler on CPU 0 never runs in parallel with itself or with
  other work bound to CPU 0; only a handler placed on another CPU does.
  It still interrupts whatever runs below its IPL on its CPU, so state it
  shares with that code stays under `spl` or a `mutex(9)` at its IPL.
- Device and descriptor data is converted with the byte-order helpers.
