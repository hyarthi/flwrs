# flwrs in a container

[flwrs](https://github.com/hyarthi/flwrs) runs pluggable workflows (data flows), from a small device to a cluster. These images hold the server, for `amd64` and `arm64`; Docker picks the one that fits the machine.

| Tag | Server | Base |
|---|---|---|
| `<version>`, `<version>-single`, `latest` | One server: start here. SQLite, Postgres, MySQL / MariaDB, NATS and Kafka stores. | Debian |
| `<version>-cluster` | Several servers sharing a database: [clusters](https://github.com/hyarthi/flwrs/blob/main/docs/cluster.md). | Debian |
| `<version>-edge` | One server on a small device: SQLite only. | Alpine |

## Start

```sh
docker run -d --name flwrs --init -p 8080:8080 -v flwrs:/data \
  -e FLWRS_SECRET_KEY="$(openssl rand -hex 32 | tee flwrs.key)" \
  -e FLWRS_ADMIN_TOKEN="$(openssl rand -hex 32 | tee flwrs-admin.token)" \
  hyarthi/flwrs
```

The web UI is at http://localhost:8080/; log in with the key in `flwrs.key`.

## Plugins

The images come without plugins. Get them from the [release](https://github.com/hyarthi/flwrs/releases): `flwrs-plugins-<version>-<platform>`, a package (ZIP) per plugin, and the vision source, `flwrs-cv-source-…`. `<platform>` is `linux-x86_64` or `linux-aarch64` for the Debian images, and `nix-musl-…` for `edge` (its packages run on Debian too). Then either

- upload the ones you need on the web UI's Plugins page, which asks for the admin token, or
- mount a folder with them at `/opt/flwrs/plugins` (`-v ./plugins:/opt/flwrs/plugins:ro`): they're installed at each start, or upgraded when the folder has a newer version. An image of your own can copy them there:

  ```dockerfile
  FROM hyarthi/flwrs:<version>
  COPY *.zip /opt/flwrs/plugins/
  ```

## What's where

| | |
|---|---|
| `/data` | A volume: everything the server writes. |
| `/etc/flwrs/config.toml` | The config: a single server on SQLite. Mount your own over it ([every key](https://github.com/hyarthi/flwrs/blob/main/docs/configuration.md)). |
| `8080` | The API and web UI. From outside the container they need `FLWRS_SECRET_KEY` (16 bytes or more). |
| `7400` | The hub, for plugins on other machines. |
| `7402` (TCP and UDP) | A cluster's internal channel. |
| `/opt/flwrs/` | The server, `plugins/`, `probes/`, the licences. |

The server runs as user 10001, and works with a read-only root file system (give it a `/tmp`) and without capabilities. The health check asks `/api/health/ready`. Plugins are the server's child processes; `--init` cleans up after ones that die leaving processes of their own. In a container, a plugin sees only the devices and folders you pass in (`--device`, `-v`).

For Kubernetes: [deploying](https://github.com/hyarthi/flwrs/blob/main/docs/cluster.md#deploying).

## Verify

Each image is attested: signed proof of the workflow that made it, from release files that were checked the same way.

```sh
gh attestation verify oci://docker.io/hyarthi/flwrs:<version> --repo hyarthi/flwrs
```
