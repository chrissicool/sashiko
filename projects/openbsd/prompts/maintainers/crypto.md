+++
title = "Crypto Framework"
paths = ["sys/crypto/", "sys/dev/ic/*crypto*"]
symbols = ["crypto_*", "swcr_*", "CRYPTO_*", "aes*", "chacha*", "poly1305*", "hmac*"]
+++
# OpenBSD Crypto Framework

Review guidance for sys/crypto and the in-kernel crypto framework (the software
crypto driver swcr, used by IPsec and others) and primitive implementations. The
tree at the target revision is authoritative: where a cited man page and the
code disagree, reason from the code and report the mismatch: the page needs
fixing too.

## Correctness

Source: sys/lib/libkern/libkern.h; sys/crypto/cryptosoft.c.

- Constant-time behaviour matters for secret-dependent code: flag branches or
  table lookups indexed by secret data, and early-outs (e.g. a non-constant-time
  memcmp) on MACs/tags. Tag comparison must be constant time.
- Verify key, IV/nonce, and tag lengths against the algorithm; never reuse a
  nonce with the same key for stream ciphers / AEAD.
- Check buffer lengths and alignment before processing blocks; partial-block and
  zero-length handling are common bug sources.

## Integration

Source: share/man/man9/crypto.9; sys/crypto/cryptodev.h; sys/crypto/crypto.c;
sys/crypto/cryptosoft.c.

- crypto sessions and operations (`crypto_newsession`/`crypto_freesession`,
  crypto descriptors) must be balanced; a leaked session is a resource leak.
- Data may arrive in mbufs or uio; ensure the code handles non-contiguous
  buffers correctly and does not read past the supplied length.
- Clear key material and sensitive buffers (explicit_bzero) before freeing.
- Watch for integer overflow in length arithmetic before allocation or copy.
