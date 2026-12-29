#!/bin/sh
# Publishes the version named in Cargo.toml: tests and builds the image here, pushes it to ghcr.io, tags the commit and
# creates the GitHub release from its CHANGELOG.md section. Needs `docker login ghcr.io` (write:packages) and `gh`.
set -eu
cd "$(dirname "$0")"

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
tag="v$version"
image="ghcr.io/julaw-energy/update-exporter"

[ -z "$(git status --porcelain)" ] || { echo "Commit your changes first." >&2; exit 1; }
[ "$(git branch --show-current)" = main ] || { echo "Release from main." >&2; exit 1; }
if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then echo "$tag already exists: raise the version." >&2; exit 1; fi

notes=$(mktemp); trap 'rm -f "$notes"' EXIT
awk -v h="## $tag" '$0 == h {on=1; next} /^## / {on=0} on' CHANGELOG.md > "$notes"
grep -q . "$notes" || { echo "CHANGELOG.md has no '## $tag' section." >&2; exit 1; }
printf '\n```bash\ndocker pull %s:%s\n```\n' "$image" "$version" >> "$notes"
grep -q "$image:$version" compose.yaml README.md || { echo "compose.yaml and README.md do not name $version." >&2; exit 1; }

# the tests run inside the build
BUILDX_BUILDER=default docker build --pull -t "$image:$version" -t "$image:${version%.*}" -t "$image:latest" .
for t in "$version" "${version%.*}" latest; do docker push "$image:$t"; done

git tag -a "$tag" -m "update-exporter $tag"
git push origin main "$tag"
gh release create "$tag" --title "update-exporter $tag" --notes-file "$notes"
