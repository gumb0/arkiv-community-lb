#!/usr/bin/env bash
# Builds the LB host stack's images and scans each one for known
# vulnerabilities, runnable locally: exactly what the image-scan workflow runs.
# Fails on a high or critical vulnerability that has a fixed version;
# one with no fix is left out, since there is nothing to move to.
# A finding accepted on purpose goes in .trivyignore, with its reason.
set -euo pipefail
cd "$(dirname "$0")/.."

note(){ printf '== %s\n' "$*"; }

# Pinned like the stack's own base images.
TRIVY=aquasec/trivy:0.67.2@sha256:e2b22eac59c02003d8749f5b8d9bd073b62e30fefaef5b7c8371204e0a4b0c08
cache="${TRIVY_CACHE_DIR:-$HOME/.cache/trivy}"
mkdir -p "$cache"

note "build the images"
docker compose build --quiet

failed=()
for image in $(docker compose config --images); do
  note "scan $image"
  # Trivy exits 1 on its own errors, so findings get a code of their
  # own. It reads .trivyignore from its working directory when the
  # file exists. npm, corepack and yarn ship inside the Node base image
  # as tools; the writer never loads them, so their own dependencies
  # are not scanned.
  status=0
  docker run --rm \
    -v /var/run/docker.sock:/var/run/docker.sock \
    -v "$cache:/root/.cache/trivy" \
    -v "$PWD:/src:ro" -w /src \
    "$TRIVY" image --quiet --scanners vuln \
    --severity HIGH,CRITICAL --ignore-unfixed --exit-code 2 \
    --skip-dirs /usr/local/lib/node_modules/npm \
    --skip-dirs /usr/local/lib/node_modules/corepack \
    --skip-dirs '/opt/yarn-*' \
    "$image" || status=$?
  case $status in
    0) ;;
    2) failed+=("$image") ;;
    *) echo "the scan of $image did not run (exit $status)" >&2; exit 1 ;;
  esac
done

if [ ${#failed[@]} -gt 0 ]; then
  echo "fixable high or critical vulnerabilities in: ${failed[*]}" >&2
  exit 1
fi
note "no fixable high or critical vulnerabilities"
