#!/usr/bin/env bash
# Exchange exact amd64 images only within the same unprivileged CI run attempt.
set -euo pipefail
catalog_names=$(python3 scripts/quality/service_catalog.py names)
: "${GITHUB_SHA:?Expected exact workflow checkout SHA}"
: "${GITHUB_RUN_ATTEMPT:?Expected workflow run attempt}"
[[ "$GITHUB_SHA" =~ ^[0-9a-f]{40}$ ]]
[[ "$GITHUB_RUN_ATTEMPT" =~ ^[1-9][0-9]*$ ]]
check_image() {
    local service=$1 image
    image="nabs-ci-$service:latest"
    if [[ $(docker image inspect --format '{{.Os}}/{{.Architecture}}' "$image") != linux/amd64 ]]; then
        echo "Unexpected platform for $image" >&2
        return 1
    fi
    if [[ $(docker image inspect --format '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$image") != "$GITHUB_SHA" ]]; then
        echo "Unexpected source revision for $image" >&2
        return 1
    fi
}
case "$#:${1:-}" in
    3:save)
        dir=$2
        service=$3
        if ! grep -Fxq -- "$service" <<< "$catalog_names"; then
            echo "Unexpected service: $service" >&2
            exit 2
        fi
        check_image "$service"
        mkdir -p -- "$dir"
        docker image inspect --format '{{json .Config}}' "nabs-ci-$service:latest" > "$dir/config.json"
        docker image inspect --format '{{json .RootFS.Layers}}' "nabs-ci-$service:latest" > "$dir/layers.json"
        printf '%s\n' "$GITHUB_SHA" > "$dir/source-commit.txt"
        printf '%s\n' "$GITHUB_RUN_ATTEMPT" > "$dir/run-attempt.txt"
        docker image save --platform linux/amd64 "nabs-ci-$service:latest" | gzip -1 > "$dir/image.tar.gz"
        (cd -- "$dir" && sha256sum image.tar.gz > SHA256SUMS)
        ;;
    3:load)
        root=$2
        case "$3" in
            core) services=(master-data article-delivery); prefix=compose-image ;;
            runtime) mapfile -t services <<< "$catalog_names"; prefix=compose-image ;;
            *) echo "Unexpected image group: $3" >&2; exit 2 ;;
        esac
        for service in "${services[@]}"; do
            dir="$root/$prefix-$service-$GITHUB_SHA-$GITHUB_RUN_ATTEMPT"
            image="nabs-ci-$service:latest"
            if [[ "$prefix" == compose-image && "$service" == diagnostics ]]; then
                python3 scripts/quality/runtime-candidate.py verify-compose "$dir" "$service"
                docker image load --input "$dir/image.oci.tar"
                test "$(docker image inspect --platform linux/amd64 --format '{{.Id}}' "$image")" \
                    = "$(cat "$dir/image-digest.txt")"
                docker tag "$image" "${COMPOSE_PROJECT_NAME:?Expected isolated project}-$service:latest"
                printf 'Verified OCI platform manifest for %s\n' "$service"
                continue
            fi
            if [[ $(cat "$dir/source-commit.txt") != "$GITHUB_SHA" ||
                  $(cat "$dir/run-attempt.txt") != "$GITHUB_RUN_ATTEMPT" ]]; then
                echo "Missing or mismatched run evidence for $service; re-run all jobs" >&2
                exit 1
            fi
            if ! (cd -- "$dir" && test "$(sha256sum image.tar.gz)" = "$(cat SHA256SUMS)"); then
                echo "Image archive checksum mismatch for $service" >&2
                exit 1
            fi
            docker image load --input "$dir/image.tar.gz"
            check_image "$service"
            # The containerd image/index ID can change when saving a single platform.
            # Compare the runtime configuration and uncompressed layer identities instead.
            docker image inspect --format '{{json .Config}}' "$image" > "$dir/loaded-config.json"
            docker image inspect --format '{{json .RootFS.Layers}}' "$image" > "$dir/loaded-layers.json"
            python3 - "$dir" <<'PY'
import json
import sys
from pathlib import Path

root = Path(sys.argv[1])
for field in ("config", "layers"):
    original = json.loads((root / f"{field}.json").read_text())
    loaded = json.loads((root / f"loaded-{field}.json").read_text())
    if original != loaded:
        raise SystemExit(f"Runtime {field} mismatch: {root.name}")
PY
            docker tag "$image" "${COMPOSE_PROJECT_NAME:?Expected isolated project}-$service:latest"
            printf 'Verified runtime config and layers for %s\n' "$service"
        done
        ;;
    *) printf 'Usage: %s save DIRECTORY IMAGE | load DIRECTORY {core|runtime}\n' "$0" >&2; exit 2 ;;
esac
