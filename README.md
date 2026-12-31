# update-exporter

Tells Prometheus which of your running containers have a newer image tag. It lists the containers through the Docker
socket and asks each image's registry for its tags. It only reads: it never pulls, restarts or changes anything.

## Run
```bash
docker run -d --name update-exporter --restart unless-stopped -p 127.0.0.1:9100:9100 \
  -v /var/run/docker.sock:/var/run/docker.sock:ro --read-only --cap-drop ALL \
  ghcr.io/julaw-energy/update-exporter:0.2.0
curl http://127.0.0.1:9100/metrics     # the first answers take up to a minute
```
Or see [`compose.yaml`](compose.yaml). Images are tagged `X.Y.Z`, `X.Y` and `latest` (pin `X.Y.Z`), for `linux/amd64` (Intel and AMD) and
`linux/arm64`.

**The Docker socket gives full control of Docker**, and `:ro` does not change that. Do not expose this container to a
network you do not trust: `/metrics` has no login and lists what you run.

## Settings (environment variables, all optional)
| Name | Default | |
|---|---|---|
| `CHECK_EVERY_HOURS` | `24` | how often each registry is asked; a failed request is retried after an hour |
| `LISTEN_ADDRESS` | `0.0.0.0:9100` | where `/metrics` and `/healthz` are served |
| `DOCKER_SOCKET` | `/var/run/docker.sock` | the Docker API socket |
| `RULES_DIR` | `/etc/update-exporter` | folder of rule files |

A new or upgraded container shows within a minute.

## Container labels (all optional)
| Label | |
|---|---|
| `org.opencontainers.image.source` | project URL, passed on as `source` (most images already carry it) |
| `update-exporter.upstream` | for your own build of another image: follow that image's releases |
| `update-exporter.watch=false` | leave this container out |

## Rule files (optional)
Instead of labels, put `*.toml` files in a folder and mount it at `/etc/update-exporter`. See
[`rules/example.toml.sample`](rules/example.toml.sample).

```toml
[[rule]]
image = "minio/minio"          # without a tag; `*` stands for anything: "ghcr.io/my-org/*"
watch = false

[[rule]]
container = "rauthy*"
upstream = "ghcr.io/sebadob/rauthy"
source = "https://github.com/sebadob/rauthy"
```

- A rule names containers by `image`, `container` or both (both must then match). `watch`, `upstream` and `source` mean
  what the labels of the same name mean.
- Any number of rules per file and files per folder. Files are taken in name order, and a later rule wins.
- A label on the container wins over the files, except for `source`: many images carry that label themselves, so a
  rule can correct it.
- Changes apply within a minute, without a restart. A file with a mistake is reported in the log, and the rules it had
  before stay until it is fixed.

## Metrics
```
image_update_available{name, image_name, image_tag_value, result_tag, same_major, source} 0 or 1
image_check_success{name, image_name, image_tag_value}                                    0 or 1
update_exporter_build_info{version}                                                       1
```
`result_tag` is the newest version. `same_major` is the newest without a major upgrade (16.x for 16.1), present only
when it differs from both the running tag and `result_tag`. `source` is present only when the image has one.

## Prometheus
```yaml
scrape_configs:
  - job_name: updates
    static_configs:
      - targets: [ "update-exporter:9100" ]
```
Alert rules (in Grafana, use the same expressions):
```yaml
groups:
  - name: updates
    rules:
      - alert: UpdateAvailable
        expr: image_update_available == 1
        for: 10m
        annotations:
          summary: "{{ $labels.name }}: {{ $labels.result_tag }} is out, running {{ $labels.image_tag_value }}"
      - alert: ImageCannotBeChecked
        expr: image_check_success == 0
        for: 24h
        annotations:
          summary: "{{ $labels.name }} cannot be checked for updates"
```

## What counts as newer
The words of the tag must be the same, and the numbers higher.

- `v3.6.0` -> `v3.8.3`, `-alpine3.23` -> `-alpine3.24`, `-ls391` -> `-ls392`
- `-alpine` never becomes `-trixie`, `jdk17` never `jdk21`, `arm64` never `amd64`
- a release is never offered a release candidate, and `18` is never offered a date such as `20250101`
- tags containing `custom`, `patched`, `patch` or `fork` follow the original's releases, found through the
  `upstream` label, the same repository, or `ghcr.io/<owner>/<repo>` of the source label

## Limits
- Cannot check: `latest` and other tags without a version, commit hashes, tags the registry no longer has, and
  registries that need a login. These show as `image_check_success 0`.
- A project that renames its tag style looks up to date.
- It cannot tell release channels apart (stable, mainline), and does not look at publish dates.
- Docker's API over a Unix socket only, not over TCP.

## Develop
```bash
cargo test
cargo fmt --check && cargo clippy --all-targets -- -D warnings -W clippy::pedantic -W clippy::nursery
docker build -t update-exporter .
```

## Release
Built and published from a developer's machine, there is no CI.

Raise the version only when the program changes.

1. Set the version in `Cargo.toml` (and run `cargo check` to update `Cargo.lock`), in `compose.yaml` and in the run
   command above.
2. Add a `## vX.Y.Z` section to `CHANGELOG.md`: it becomes the release notes.
3. Commit, then `./release.sh`: it tests and builds the image, pushes it, tags the commit and creates the release.

## Licence
Apache-2.0, see [LICENSE](LICENSE). The image carries the licences of the libraries compiled into it, in `/licenses`.
