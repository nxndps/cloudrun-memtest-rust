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
#   EGRESS_TARGETS  semicolon-separated probe URLs. See README.md.
#   EGRESS_READY    all, partial, or any. See README.md.
#
# Cloud Run readiness probes GET /healthz/ready. A 200 keeps the instance in
# service. A 500 takes it out until the next success. The probe uses the
# minimums so the first 200 can take traffic: timeout 1s, period 1s, one
# success, one failure. A cold all or partial check can take 2s and time out.
# any returns 200 inside that timeout.
#
# Liveness is off. Copy the commented flag below into run_deploy to restart
# the instance when GET /healthz/alive stops returning 200. A comment inside
# the continued command would end the command, so the flag stays above it.
#
# IAM is left unchanged. --allow-unauthenticated would grant allUsers.
# --no-allow-unauthenticated would remove that binding. With neither flag,
# gcloud leaves the current invokers in place.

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
load_egress_settings

IMAGE="${REGION}-docker.pkg.dev/${PROJECT_ID}/${REPO}/${IMAGE_NAME}:latest"

echo "=== Deploying ${SERVICE} ==="
echo "IMAGE:   ${IMAGE}"
echo "REGION:  ${REGION}"
echo "INGRESS: internal-and-cloud-load-balancing"
if [[ "${EGRESS_TARGETS_SET}" -eq 1 ]]; then
  echo "EGRESS:  ${EGRESS_TARGETS:-<none>}"
else
  echo "EGRESS:  built-in defaults"
fi
if [[ "${EGRESS_READY_SET}" -eq 1 ]]; then
  echo "READY:   ${EGRESS_READY:-<empty>}"
else
  echo "READY:   all"
fi
echo "PROBE:   GET /healthz/ready (timeout 1s, period 1s, one success)"
echo "ALIVE:   off"
echo "IAM:     current invokers left unchanged"
echo

# --liveness-probe="httpGet.path=/healthz/alive,initialDelaySeconds=30,timeoutSeconds=2,periodSeconds=30,failureThreshold=3"
run_deploy "${SERVICE}" \
  --image="${IMAGE}" \
  --execution-environment=gen2 \
  --use-http2 \
  --ingress=internal-and-cloud-load-balancing \
  --readiness-probe="httpGet.path=/healthz/ready,timeoutSeconds=1,periodSeconds=1,failureThreshold=1,successThreshold=1" \
  --memory="${MEMORY}" \
  --cpu="${CPU}" \
  --region="${REGION}" \
  --project="${PROJECT_ID}" \
  --quiet

echo
echo "URL:"
gcloud run services describe "${SERVICE}" \
  --region="${REGION}" --project="${PROJECT_ID}" \
  --format='value(status.url)'
