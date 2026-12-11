# Idea: post-quantum key exchange on TLS links

Status: idea, shelved. Nothing breaks today; it guards against recorded traffic being decrypted later. Pick it up when the provider question below has a good answer, or when a deployment asks for it.

## Problem

Every TLS link flwrs has agrees its keys with classical elliptic curves (X25519 / P-256): the hub's `[hub.tls]` listener and remote plugins' TLS clients (`FLWRS_TLS_*`), the plugins' servers (the kit's HTTP / WebSocket core) and clients (MQTT, WebSocket and HTTP sinks, the codec's schema registry, remote configurators). A future quantum computer breaks that key agreement (Shor), so traffic recorded today could be decrypted then ("harvest now, decrypt later"). The ciphers and hashes behind it (AES-256-GCM, ChaCha20-Poly1305, SHA-2) aren't the weak part: 256-bit keys keep about 128-bit security against Grover.

Events from edge devices (camera detections, sensor readings, webhooks) can stay sensitive for years, and remote plugins are exactly the links that cross networks.

## Sketch

- **Hybrid key exchange** `X25519MLKEM768` (X25519 + ML-KEM-768, FIPS 203), the TLS 1.3 group browsers and large CDNs use by default. Hybrid, so the link is never weaker than today's if ML-KEM turns out to have a flaw. Offered first, with the classical groups kept as a fallback for peers that don't speak it; certificates and signatures stay as they are (post-quantum signatures are a later, separate step: authentication can't be broken retroactively).
- **Where:** one shared rustls config builder for the server and the plugins, so every link gets the same groups: the hub listener, `flwrs_plugin::tls` (the SDK's client), the kit's server TLS, and the plugins' own client configs.
- **Settings:** on by default once available; a `[hub.tls] key_exchange` (and a plugin setting) to require it (`pq_only`: refuse classical-only peers) or turn it off.
- **Visibility:** the negotiated group in the hub's link report (`LinkReport`) and the kit's access log, so it's checkable which links are protected.
- **Tests:** a hub ↔ SDK handshake asserting the hybrid group; the trellis audit over TLS with it; a classical-only client still accepted unless `pq_only`.

## The open question: the crypto provider

The workspace builds its rustls configs with the `ring` provider. `aws-lc-rs` is nonetheless linked into default builds already: reqwest 0.13's `default-tls` turns on rustls's `aws-lc-rs` feature (barebones builds don't have it), and the release cross builds handle it. As far as we know, `ring` has no ML-KEM, and rustls ships the hybrid group with its `aws-lc-rs` provider. Options to weigh, checking each crate's state at the time:

1. Switch the configs to the `aws-lc-rs` provider (ML-KEM and FIPS validation; little new build cost where reqwest already links it, but barebones builds and the plugins without reqwest would gain the C library).
2. Keep `ring` and add only the key-exchange group from a pure-Rust ML-KEM (RustCrypto `ml-kem`, or the formally verified `libcrux-ml-kem`) through rustls's `SupportedKxGroup` trait, or a crate that already does this.
3. Wait until `ring` or a ring-based provider ships it.

Also check the handshake cost on the small targets (Raspberry Pi 3: the benchmark suite's connection-churn numbers), and the larger ClientHello (~1.2 KB more), which some middleboxes have mishandled.

## Not in scope

Post-quantum options in the crypto plugin: its operations are symmetric with shared keys, which are already fine. If it ever gains public-key sealing (HPKE) or signatures, they'd be hybrid from the start (X25519 + ML-KEM-768, Ed25519 + ML-DSA-65).
