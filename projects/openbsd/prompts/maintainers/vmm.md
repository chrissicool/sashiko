+++
title = "VMM / VMD"
paths = ["sys/arch/amd64/amd64/vmm*", "sys/arch/amd64/include/vmm*", "sys/dev/vmm/", "usr.sbin/vmd/"]
symbols = ["vmx_*", "svm_*", "vcpu*", "vm_run*", "vmread", "vmwrite"]
+++
# OpenBSD VMM / VMD

Review guidance for the OpenBSD hypervisor: the in-kernel `vmm(4)` driver and
its userland counterpart vmd. The driver is split into a
machine-independent layer (`sys/dev/vmm/vmm.c`, `vmm.h`: VM/vcpu objects, the
ioctl interface, and `vm_run`) and a machine-dependent backend
(`sys/arch/amd64/amd64/vmm_machdep.c`, with the Intel VMX and AMD SVM logic).
vmm is amd64-only (`sys/arch/amd64/conf/files.amd64`).

The tree at the target revision is authoritative: where a cited man page and the
code disagree, reason from the code and report the mismatch: the page needs
fixing too.

## Architecture and trust boundary

Source: share/man/man4/man4.amd64/vmm.4; usr.sbin/vmd/vmd.8;
sys/dev/vmm/vmm.h; sys/arch/amd64/conf/files.amd64.

- vmm provides the virtualisation primitives in the kernel; vmd (userland) owns
  device emulation and VM lifecycle and talks to vmm through ioctls and
  `vm_run`. Guest input is untrusted.
- Copying structures across the vmm/vmd ioctl boundary without zeroing padding
  leaks host kernel memory to userland.

## VM exits and guest input

Source: sys/arch/amd64/include/vmmvar.h; sys/arch/amd64/amd64/vmm_machdep.c.

- A vcpu runs in a tight enter/exit loop. Review the VM-exit handling: every
  exit reason must be handled or safely rejected; an unhandled or mis-decoded
  exit can leak host state or hang the cpu.
- Guest-controlled values (exit qualification, GPRs, MSRs, port I/O) are fully
  untrusted input; using them without validation is a bug.
- Missing checks on guest physical addresses / EPT or nested page-table walks
  lead to out-of-bounds host access.

## VMCS/VMCB and vcpu state

Source: sys/arch/amd64/amd64/vmm_machdep.c.

- Watch for incorrect VMCS/VMCB field access (`vmread`/`vmwrite`), and for
  per-vcpu state accessed on the wrong cpu; vcpu state is tied to the cpu it is
  loaded on.

## VM and vcpu lifetime

Source: sys/dev/vmm/vmm.h; sys/dev/vmm/vmm.c.

- Check reference counting and teardown of vm and vcpu objects: a vcpu must not
  be running when its VM is torn down.
