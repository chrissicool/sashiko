+++
title = "Crypto Framework"
paths = ["sys/crypto/", "sys/dev/ic/*crypto*", "sys/net80211/ieee80211_crypto*", "sys/net/pipex.c", "sys/net/if_spppsubr.c"]
symbols = ["crypto_*", "swcr_*", "CRYPTO_*", "aes*", "chacha*", "poly1305*", "hmac*"]
+++
# OpenBSD Crypto Framework

Review guidance for sys/crypto, the in-kernel crypto framework (swcr, used by
IPsec and others), and code handling keys and MACs elsewhere (802.11, MPPE,
PPP authentication).

## Correctness

- Constant-time behaviour matters for secret-dependent code: flag branches or
  table lookups indexed by secret data, and early-outs on MACs/tags. Tag
  comparison must be constant time (`timingsafe_bcmp`).
- Verify key, IV/nonce, and tag lengths against the algorithm; never reuse a
  nonce with the same key for stream ciphers / AEAD.
- Check buffer lengths and alignment before processing blocks; partial-block and
  zero-length handling are common bug sources.

## Integration

- crypto sessions and operations (`crypto_newsession`/`crypto_freesession`,
  crypto descriptors) must be balanced; a leaked session is a resource leak.
- Data may arrive in mbufs or uio; handle non-contiguous buffers and do not
  read past the supplied length.
- Clear key material and sensitive buffers (explicit_bzero) before freeing.
- Watch for integer overflow in length arithmetic before allocation or copy.
