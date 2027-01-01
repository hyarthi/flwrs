# Installing and running

Three ways to get a server: a download, a container, or a build from source. Which hardware it takes is in [System requirements](system-requirements.md).

- [Download](#download)
- [Container](#container)
- [Kubernetes](#kubernetes)
- [From source](#from-source)
- [Configuration](#configuration)
- [Access: keys and tokens](#access-keys-and-tokens)
- [As a service](#as-a-service)
- [Installing plugins](#installing-plugins)

## Download

The [releases page](https://github.com/hyarthi/flwrs/releases) has builds for Linux (x86-64 and ARM64), Windows (x86-64 and ARM64) and macOS (Apple silicon):

| File | What's in it |
|---|---|
| `flwrs-<server>-with-plugins-…` | The server and its plugins, installed at the first start |
| `flwrs-<server>-…` | The server alone |
| `flwrs-plugins-…` | The plugin packages alone |
| `flwrs-cv-source-…` | The vision source, a plugin package of its own |

`<server>` is the flavour:

| Flavour | For |
|---|---|
| `single` | One server. **Start here.** |
| `edge` | One server on a small device: SQLite only, no Swagger UI |
| `cluster` | Several servers sharing a database |

On Linux, `linux` builds need glibc 2.28 or newer (Debian 10, Ubuntu 20.04, RHEL 8); `nix-musl` ones run on any Linux, Alpine included. Unpack, start `./flwrs-app` in the folder, and open <http://127.0.0.1:8080/>. Everything the server writes goes into `data/` next to it.

**Checking a download:** `gh attestation verify <file> --repo hyarthi/flwrs` proves that this repository's release workflow built it. Its SHA-256 is in the release's `SHA256SUMS`.

## Container

Images for amd64 and arm64 are on Docker Hub, [`hyarthi/flwrs`](https://hub.docker.com/r/hyarthi/flwrs). They come **without plugins**, which you add from the release. How to start one, add plugins and mount a config: [flwrs in a container](../release/image/README.md).

## Kubernetes

- **[Helm chart](../deploy/helm/flwrs/README.md)**: one server or a cluster.
- **[Operator](../operator/README.md)**: clusters, scenes and plugins as Kubernetes resources.
- **[Plain manifests](../deploy/README.md)**: a three-instance cluster with `kubectl apply -k`.

## From source

See [Building](building.md). For systems without a download (the BSDs, and illumos as best effort), this is the way.

## Configuration

The server reads one TOML file: `config.toml` in the working directory, or the one named by `--config`. Every section is optional. Without any, the server listens on port 80, logs to the console, keeps its data in SQLite files in the working directory, and lets only this machine use the API and the web UI.

A small config to start from:

```toml
[http]
port = 8080

[http.auth]
secret_key_file = "/etc/flwrs/secret-key"   # at least 16 bytes: openssl rand -hex 32

[hub]
port = 7400            # a fixed port for plugins (0 = a free one, fine for local plugins)

[plugins]
allow_upload = true    # install plugins from the web UI (uploads are code this server runs)
```

- **[Configuration reference](configuration.md):** every section and key, with its default and what it does.
- **[Sample configs](configuration.md#sample-files):** behind a reverse proxy, on an edge device, Postgres and MySQL, remote plugins over TLS, telemetry, a cluster.

## Access: keys and tokens

The API and the web UI are behind one **secret key** (`[http.auth]`). flwrs has a single administrator for now: there are no user accounts or roles.

- **With a secret key** (`secret_key`, `secret_key_file` or the `FLWRS_SECRET_KEY` environment variable; checked at start, at least 16 bytes): the web UI asks for it once and keeps a session cookie (`flwrs_session`: HttpOnly, `SameSite=Strict`, `session_ttl` long). The cookie holds signed and encrypted claims, never the key, and the server keeps no sessions, so changing the key logs everyone out. Scripts send the key on each request instead: `Authorization: Bearer <key>`. `POST /api/auth/login` (`{"key": "…"}`), `POST /api/auth/logout`, `GET /api/auth/session` (who's calling), `GET /api/auth/providers`. Failed logins are limited per client address (429). The key travels with every login or bearer request, so put TLS in front of the server (a reverse proxy) when it's reached over a network.
- **Without a key:** only loopback clients get in, and only when they name the server by a loopback address (`localhost`, `127.0.0.1`, `[::1]`), so a web page can't reach it through DNS rebinding. Note that behind a reverse proxy on the same machine every client looks like loopback: set a key there.
- Browsers' state-changing requests from another origin are refused (`Origin` must be the server itself or in `allowed_origins`), unless they carry the key as a bearer token.
- Unknown `/api/…` paths are JSON 404s (after auth). The OpenAPI document and Swagger UI are public, but their calls need auth too.

A second secret, the **admin token** (`[plugins] admin_token`, `admin_token_file` or the `FLWRS_ADMIN_TOKEN` environment variable), guards installing plugins, because a plugin is code the server runs. See [Installing plugins](#installing-plugins).

Before exposing a server beyond your machine:

1. Set a secret key.
2. Put TLS in front of the web port, with a reverse proxy.
3. Use the TLS listener ([`[hub.tls]`](configuration.md#hubtls)) for plugins on other machines, or keep the hub on loopback, its default.

## As a service

[`deploy/systemd/`](../deploy/systemd) has a unit file and a config for Linux. Probes and metrics for monitoring are in [Operations](operations.md).

## Installing plugins

The `with-plugins` downloads install theirs at the first start. Otherwise, a plugin's package (a ZIP) goes in one of these ways:

- **The web UI:** the Plugins page, by button or by dropping the file.
- **The API:** `curl -F file=@ticker-0.1.0-linux-x86_64.zip http://127.0.0.1:8080/api/plugins`
- **A folder:** packages in the folder that `[plugins] install_dir` names are installed at start-up, and upgraded when it has a newer version.

> **Security:** an uploaded plugin is code the server will run. Upload, upgrade and delete are **off by default** (`[plugins] allow_upload = true` turns them on). When they're on, callers need, on top of the API's own auth, the admin token in `X-Flwrs-Admin-Token: <[plugins] admin_token>`, or, if no token is configured, must connect from loopback. `config.dev.toml` enables uploads from loopback for development.

Upgrading checks every node that uses the plugin, and is refused if one's settings would become invalid. A plugin that's in use can't be deleted.
