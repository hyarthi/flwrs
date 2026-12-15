# Idea: post-quantum key exchange on TLS links

Status: partly adopted. Every TLS link now prefers the hybrid group by default (rustls on aws-lc-rs with `prefer-post-quantum`; the hub's test `key_exchange_is_post_quantum_with_a_classical_fallback`). Still open: the settings to require or turn it off, showing the negotiated group, and the wider tests below; pick them up when a deployment asks.

## Problem

Every TLS link flwrs has agrees its keys with classical elliptic curves (X25519 / P-256): the hub's `[hub.tls]` listener and remote plugins' TLS clients (`FLWRS_TLS_*`), the plugins' servers (the kit's HTTP / WebSocket core) and clients (MQTT, WebSocket and HTTP sinks, the codec's schema registry, remote configurators). A future quantum computer breaks that key agreement (Shor), so traffic recorded today could be decrypted then ("harvest now, decrypt later"). The ciphers and hashes behind it (AES-256-GCM, ChaCha20-Poly1305, SHA-2) aren't the weak part: 256-bit keys keep about 128-bit security against Grover.

Events from edge devices (camera detections, sensor readings, webhooks) can stay sensitive for years, and remote plugins are exactly the links that cross networks.

## Sketch

- **Hybrid key exchange** `X25519MLKEM768` (X25519 + ML-KEM-768, FIPS 203), the TLS 1.3 group browsers and large CDNs use by default. Hybrid, so the link is never weaker than today's if ML-KEM turns out to have a flaw. Offered first, with the classical groups kept as a fallback for peers that don't speak it; certificates and signatures stay as they are (post-quantum signatures are a later, separate step: authentication can't be broken retroactively).
- **Where:** done through the provider: every config uses `rustls::crypto::aws_lc_rs::default_provider()`, whose groups put the hybrid first. A shared builder would still be the place for the settings below.
- **Settings:** on by default (done); a `[hub.tls] key_exchange` (and a plugin setting) to require it (`pq_only`: refuse classical-only peers) or turn it off.
- **Visibility:** the negotiated group in the hub's link report (`LinkReport`) and the kit's access log, so it's checkable which links are protected.
- **Tests:** a hub ↔ SDK handshake asserting the hybrid group; the trellis audit over TLS with it; a classical-only client still accepted unless `pq_only`.

## The crypto provider (settled)

The workspace moved from `ring` to `aws-lc-rs` as its one crypto library (it was already linked into most builds through reqwest, and builds on every release target with a C compiler alone). rustls ships the hybrid group with that provider, and the `prefer-post-quantum` feature offers it first.

Also check the handshake cost on the small targets (Raspberry Pi 3: the benchmark suite's connection-churn numbers), and the larger ClientHello (~1.2 KB more), which some middleboxes have mishandled.

## Not in scope

Post-quantum options in the crypto plugin: its operations are symmetric with shared keys, which are already fine. If it ever gains public-key sealing (HPKE) or signatures, they'd be hybrid from the start (X25519 + ML-KEM-768, Ed25519 + ML-DSA-65).
