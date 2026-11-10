+++
title = "Audio"
paths = ["sys/dev/audio*", "sys/dev/midi*"]
symbols = ["audio_*", "midi_*", "mixer_*", "*_trigger_output", "*_trigger_input"]
+++
# OpenBSD Audio

Review guidance for the OpenBSD audio subsystem: the MI audio layer
(sys/dev/audio.c) and hardware drivers implementing the `audio_hw_if` interface,
plus midi. The tree at the target revision is authoritative: check every rule
against it, and where a cited man page and the code disagree, reason from the
code and report the mismatch: the page needs fixing too.

## Interface contract

Source: share/man/man9/audio.9; sys/dev/audio_if.h; sys/dev/midi_if.h.

- Hardware drivers implement the `struct audio_hw_if` callbacks. When adding or
  changing a driver, verify every required callback is present and that optional
  ones are handled as optional by the MI layer.
- `*_trigger_output`/`*_trigger_input` start DMA and must not block. Interrupt
  callbacks run at a raised IPL: no sleeping or `PR_WAITOK` there.

## MI layer locking

Source: sys/dev/audio.c; sys/dev/audio_if.h.

- The MI layer serialises access with its own lock (`audio_lock`) and runs the
  trigger callbacks.

## Common pitfalls

Source: share/man/man9/audio.9; share/man/man9/bus_dma.9.

- Ring-buffer/block accounting between the MI layer and the driver: off-by-one
  or wrong block-size math causes over/underruns or out-of-bounds DMA. Verify
  the buffer is sized and synced (`bus_dmamap_sync`) correctly.
- Parameter negotiation (`set_params`): validate encoding, precision, channels,
  and sample rate against what the hardware supports; do not trust requested
  values blindly.
- Start/stop/close ordering: ensure DMA is stopped and interrupts quiesced
  before buffers are freed, and that open/close reference counting is balanced.
- Mixer ioctls (`set_port`, `get_port`, `query_devinfo`): bound-check indices
  and values from userland.
