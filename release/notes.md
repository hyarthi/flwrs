**Which file?** `flwrs-<server>-with-plugins-…` is the server with its plugins, `flwrs-<server>-…` the server alone, for your system and processor. `<server>` is `single` (one server: start here), `edge` (one server on a small device) or `cluster` (several servers sharing a database). The vision source is a package of its own, `flwrs-cv-source-…`. What each file is and runs on: [release builds](https://github.com/hyarthi/flwrs/blob/main/release/README.md).

**Checking a download:** `gh attestation verify <file> --repo hyarthi/flwrs`, or its SHA-256 against `SHA256SUMS`.
