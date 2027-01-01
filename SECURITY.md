# Security policy

## Reporting a vulnerability

Please report security problems **privately**, not in an issue or a discussion:

**[Report a vulnerability](https://github.com/hyarthi/flwrs/security/advisories/new)** (GitHub's private reporting; only the maintainer sees it)

Useful to include: the version, how the server is set up, what an attacker needs, what they gain, and steps to reproduce it.

You'll get an answer within a week. flwrs is maintained by one person, so a fix may take longer than that, but you'll be told what's planned, and credited in the advisory unless you'd rather not be. Please give us a reasonable time to release a fix before publishing details.

## Supported versions

Fixes go into the latest release. There are no long-term support versions yet.

| Version | Supported |
|---|---|
| Latest release | Yes |
| Older releases | No, please upgrade |

## What counts

In scope: the server, its web UI, the plugins in this repository, the `flwrs-plugin` and `flwrs-trellis` crates, the container images, the Helm charts and the operator.

Known by design, so not vulnerabilities on their own:

- **An installed plugin is trusted code.** It runs with the server's rights. That's why installing plugins is off by default and has a token of its own.
- **Whoever has the secret key is the administrator.** There are no lesser roles.
- **Without a secret key, everyone on the same machine can use the API.** Other machines can't.
- **The hub's plain TCP listener isn't encrypted.** It's on loopback by default. For plugins on other machines there's a TLS listener.

How to set up a server safely: [Access: keys and tokens](docs/running.md#access-keys-and-tokens).

## Checking what you downloaded

Release files and container images are attested by the workflow that built them:

```sh
gh attestation verify <file> --repo hyarthi/flwrs
```
