#!/usr/bin/env bash
set -euo pipefail

# Build the scratch memprobe image with local Podman and push it.
# The deps stage (toolchain + compiled crates) is reused from :deps when
# Cargo.toml, Cargo.lock, the Dockerfile, and the musl cc wrapper are unchanged.
# A source-only change compiles memprobe on top of that image.
#
# Usage:
#   ./build-and-push-podman.sh
#   PROJECT_ID=my-project REGION=us-central1 ./build-and-push-podman.sh
#
# Optional env vars override config.yaml. See README.md.
#   PROJECT_ID
#   REGION
#   REPO          Artifact Registry repository
#   IMAGE_NAME    (default: memprobe-rust)
#   PLATFORM      (default: linux/amd64)  Cloud Run runs amd64
#   TAG           (default: git short SHA or timestamp)
#   REMOTE_CACHE  set to 1 to read and write the tagless -cache repo.
#                 Left unset because Podman uploads every cached layer.

cd "$(dirname "$0")"
# shellcheck disable=SC1091
source scripts/internal.sh

PROJECT_ID="${PROJECT_ID:-$(internal_get gcp.project_id)}"
REGION="${REGION:-$(internal_get gcp.region)}"
REPO="${REPO:-$(internal_get gcp.artifact_registry_repository)}"
IMAGE_NAME="${IMAGE_NAME:-memprobe-rust}"
PLATFORM="${PLATFORM:-linux/amd64}"

DEFAULT_TAG="$(git rev-parse --short HEAD 2>/dev/null || date +%Y%m%d-%H%M%S)"
TAG="${TAG:-${DEFAULT_TAG}}"

REGISTRY="${REGION}-docker.pkg.dev"
BASE_IMAGE="${REGISTRY}/${PROJECT_ID}/${REPO}/${IMAGE_NAME}"
IMAGE_LATEST="${BASE_IMAGE}:latest"
IMAGE_TAGGED="${BASE_IMAGE}:${TAG}"
DEPS_IMAGE="${BASE_IMAGE}:deps"
# Podman/Buildah --cache-from and --cache-to require a repository URL with NO tag or digest
CACHE_REPO="${BASE_IMAGE}-cache"

echo "=== Config ==="
echo "PROJECT_ID:   ${PROJECT_ID}"
echo "REGION:       ${REGION}"
echo "PLATFORM:     ${PLATFORM}"
echo "IMAGE_TAGGED: ${IMAGE_TAGGED}"
echo "IMAGE_LATEST: ${IMAGE_LATEST}"
echo "DEPS_IMAGE:   ${DEPS_IMAGE}"
echo "CACHE_REPO:   ${CACHE_REPO}"
echo

if ! podman info >/dev/null 2>&1; then
  echo "ERROR: Podman is not running. Start it with: podman machine start" >&2
  exit 1
fi

echo "=== Logging in to ${REGISTRY} ==="
gcloud auth print-access-token \
  | podman login -u oauth2accesstoken --password-stdin "https://${REGISTRY}"

# Local tag so the final build does not pull :deps from the registry again.
LOCAL_DEPS="localhost/memprobe-deps:local"
STAMP_FILE=".podman-deps-stamp"
# Cargo files, the musl wrapper, and the deps stage of the Dockerfile.
# The builder and scratch stages are hashed separately by the final image build.
DEPS_FILES=(
  Cargo.toml
  Cargo.lock
  crates/memprobe/Cargo.toml
  crates/egress/Cargo.toml
  crates/cgroup/Cargo.toml
  crates/environment/Cargo.toml
  crates/ipinfo/Cargo.toml
  crates/memory/Cargo.toml
  crates/metadata/Cargo.toml
  crates/network/Cargo.toml
  crates/processes/Cargo.toml
  crates/uptime/Cargo.toml
  crates/authinfo/Cargo.toml
  docker/x86_64-linux-musl-cc
)
deps_hash="$(
  {
    awk '/^# -- end of deps stage --$/{exit} {print}' Dockerfile
    shasum -a 256 "${DEPS_FILES[@]}"
  } | shasum -a 256 | awk '{print $1}'
)"

echo "=== Pulling dependency image ==="
# Ignore errors on first run or if old :deps had a different arch.
podman pull "${DEPS_IMAGE}" 2>/dev/null || echo "(no matching dependency image yet)"

image_created_epoch() {
  podman image inspect --format '{{.Created}}' "$1" | python3 -c '
import sys
from datetime import datetime, timezone
raw = sys.stdin.read().strip().replace(" UTC", "")
date_part = raw.split(" +", 1)[0].split(".", 1)[0]
dt = datetime.strptime(date_part, "%Y-%m-%d %H:%M:%S").replace(tzinfo=timezone.utc)
print(int(dt.timestamp()))
'
}

file_mtime() {
  stat -f %m "$1" 2>/dev/null || stat -c %Y "$1"
}

deps_inputs_newer_than() {
  local created_epoch="$1" f
  for f in Dockerfile "${DEPS_FILES[@]}"; do
    if [[ "$(file_mtime "$f")" -gt "${created_epoch}" ]]; then
      return 0
    fi
  done
  return 1
}

deps_label() {
  podman image inspect --format '{{if .Labels}}{{index .Labels "memprobe.deps_hash"}}{{end}}' "$1"
}

need_deps_build=1
if podman image exists "${DEPS_IMAGE}"; then
  deps_id="$(podman image inspect --format '{{.Id}}' "${DEPS_IMAGE}")"
  label="$(deps_label "${DEPS_IMAGE}")"
  if [[ "${label}" == "${deps_hash}" ]]; then
    need_deps_build=0
    echo "Dependency image matches the toolchain and Cargo.lock."
  elif [[ -f "${STAMP_FILE}" ]] && grep -qx "${deps_id} ${deps_hash}" "${STAMP_FILE}"; then
    need_deps_build=0
    echo "Dependency image matches the local stamp."
  elif ! deps_inputs_newer_than "$(image_created_epoch "${DEPS_IMAGE}")"; then
    need_deps_build=0
    printf '%s %s\n' "${deps_id}" "${deps_hash}" > "${STAMP_FILE}"
    echo "Dependency image is current; skipping the crate build."
  fi
fi

if [[ "${need_deps_build}" -eq 1 ]]; then
  echo "=== Building dependency stage ==="
  build_cmd=(
    podman build
    --platform "${PLATFORM}"
    --layers
    --label "memprobe.deps_hash=${deps_hash}"
    --target deps
    -t "${DEPS_IMAGE}"
    -f Dockerfile
    .
  )
  if [[ "${REMOTE_CACHE:-}" == "1" ]]; then
    # Opt in only. --cache-to uploads every layer, including ones taken from cache.
    build_cmd=(
      podman build
      --platform "${PLATFORM}"
      --layers
      --cache-from "${CACHE_REPO}"
      --cache-to "${CACHE_REPO}"
      --label "memprobe.deps_hash=${deps_hash}"
      --target deps
      -t "${DEPS_IMAGE}"
      -f Dockerfile
      .
    )
  fi
  "${build_cmd[@]}"
  deps_id="$(podman image inspect --format '{{.Id}}' "${DEPS_IMAGE}")"
  printf '%s %s\n' "${deps_id}" "${deps_hash}" > "${STAMP_FILE}"
  echo "=== Pushing dependency image ==="
  podman push "${DEPS_IMAGE}"
else
  echo "=== Dependency stage unchanged ==="
fi

podman tag "${DEPS_IMAGE}" "${LOCAL_DEPS}"

# The deps image is stored as linux/amd64/v8. Requesting linux/amd64 makes
# Podman miss the local tag and try to pull it. --pull=never keeps the build
# on the image already on this machine.
FINAL_PLATFORM="${PLATFORM}"
if [[ "${FINAL_PLATFORM}" == "linux/amd64" ]]; then
  FINAL_PLATFORM="linux/amd64/v8"
fi

echo "=== Building scratch image ==="
podman build \
  --platform "${FINAL_PLATFORM}" \
  --pull=never \
  --layers \
  --build-arg "DEPS_IMAGE=${LOCAL_DEPS}" \
  -t "${IMAGE_TAGGED}" \
  -t "${IMAGE_LATEST}" \
  -f Dockerfile \
  .

echo "=== Pushing ==="
podman push "${IMAGE_TAGGED}"
podman push "${IMAGE_LATEST}"

echo
echo "=== Done ==="
echo "Pushed ${IMAGE_TAGGED}"
echo "Pushed ${IMAGE_LATEST}"