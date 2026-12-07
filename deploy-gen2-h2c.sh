#!/usr/bin/env bash
set -euo pipefail

# Deploy memprobe-rust-gen2-h2c with no VPC.
# Ingress is internal-and-cloud-load-balancing: VPC and internal
# Application Load Balancer traffic, plus external Application Load
# Balancers. Direct requests to the run.app URL are rejected.
#
# Usage:
#   ./deploy-gen2-h2c.sh
#   PROJECT_ID=my-project REGION=my-region ./deploy-gen2-h2c.sh
#
# Optional env vars override config.yaml. See README.md.
#   PROJECT_ID
#   REGION
#   REPO         Artifact Registry repository
#   IMAGE_NAME   (default: memprobe-rust)
#   SERVICE      (default: memprobe-rust-gen2-h2c)
#   MEMORY       (default: 1Gi)
#   CPU          (default: 1)

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck disable=SC1091
source "${ROOT}/scripts/internal.sh"

PROJECT_ID="${PROJECT_ID:-$(internal_get gcp.project_id)}"
REGION="${REGION:-$(internal_get gcp.region)}"
REPO="${REPO:-$(internal_get gcp.artifact_registry_repository)}"
IMAGE_NAME="${IMAGE_NAME:-memprobe-rust}"
SERVICE="${SERVICE:-memprobe-rust-gen2-h2c}"
MEMORY="${MEMORY:-1Gi}"
CPU="${CPU:-1}"

IMAGE="${REGION}-docker.pkg.dev/${PROJECT_ID}/${REPO}/${IMAGE_NAME}:latest"

echo "=== Deploying ${SERVICE} ==="
echo "IMAGE:   ${IMAGE}"
echo "REGION:  ${REGION}"
echo "INGRESS: internal-and-cloud-load-balancing"
echo

gcloud run deploy "${SERVICE}" \
  --image="${IMAGE}" \
  --execution-environment=gen2 \
  --use-http2 \
  --ingress=internal-and-cloud-load-balancing \
  --memory="${MEMORY}" \
  --cpu="${CPU}" \
  --region="${REGION}" \
  --project="${PROJECT_ID}" \
  --allow-unauthenticated \
  --quiet

echo
echo "URL:"
gcloud run services describe "${SERVICE}" \
  --region="${REGION}" --project="${PROJECT_ID}" \
  --format='value(status.url)'
