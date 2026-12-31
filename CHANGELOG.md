# Changelog

## v0.2.0
- Rule files, as an alternative to container labels: `*.toml` files in `/etc/update-exporter` (`RULES_DIR`) can leave
  images or containers out, set an upstream or a release-notes address. Changes apply within a minute, no restart.
- Labels work as before and win over the files, except that a rule's `source` wins over the label.

## v0.1.1
- Log lines start with their level (`INFO`, `WARN`, `ERROR`), so that log viewers such as Loki can filter by it.

## v0.1.0
First release: tells Prometheus which running containers have a newer image tag.

- Reads the running containers from the Docker socket and asks each image's registry for its tags, daily by default.
  It never pulls, restarts or changes anything. No labels or configuration needed.
- Compares tags by their words and numbers: `-alpine` stays `-alpine`, a newer OS or build number counts
  (`-alpine3.23` -> `-alpine3.24`), release candidates, dates, other runtimes and architectures are not offered.
- Also reports the newest version without a major upgrade (`same_major`).
- Custom builds (`-custom.1`, `-patched`) follow their upstream's releases.
- Says which images it cannot check (`image_check_success 0`).
- Image: about 3 MB, `linux/amd64` and `linux/arm64`; a few MiB of memory.

Known limits: no registry logins, Docker's API over a Unix socket only, and a project that renames its tag style looks
up to date.
