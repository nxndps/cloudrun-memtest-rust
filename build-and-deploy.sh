#!/usr/bin/env bash
set -euo pipefail

# Build and deploy the pure Rust memprobe to Cloud Run (Gen1, Gen2, Gen1+VPC, Gen2+VPC).
# Every service receives HTTP/2 cleartext (h2c) from Cloud Run via --use-http2.
#
# Usage:
#   ./build-and-deploy.sh
#   PROJECT_ID=my-project REGION=us-central1 ./build-and-deploy.sh
#
# Optional env vars:
#   PROJECT_ID   (default: current gcloud project)
#   REGION       (default: us-central1)
#   REPO         (default: cloud-run-source-deploy)
#   IMAGE_NAME   (default: memprobe-rust)
#   MEMORY       (default: 1Gi)
#   CPU          (default: 1)
#   SERVICE_PREFIX (default: memprobe-rust)
#   VPC_NETWORK      (default: dual-stack)         Gen2 VPC service only
#   VPC_SUBNET       (default: dual-stack-usc1)    Gen2 VPC service only, us-central1
#   GEN1_VPC_NETWORK (default: ipv4-no-nat)        Gen1 VPC service only
#   GEN1_VPC_SUBNET  (default: ipv4-no-nat-usc1)   Gen1 VPC service only, us-central1

# PROJECT_ID="${PROJECT_ID:-$(gcloud config get-value project 2>/dev/null)}"
PROJECT_ID="${PROJECT_ID:-dp-pse}"
REGION="${REGION:-us-central1}"
REPO="${REPO:-cloud-run-source-deploy}"
IMAGE_NAME="${IMAGE_NAME:-memprobe-rust}"
MEMORY="${MEMORY:-1Gi}"
CPU="${CPU:-1}"
SERVICE_PREFIX="${SERVICE_PREFIX:-memprobe-rust}"
VPC_NETWORK="${VPC_NETWORK:-dual-stack}"
VPC_SUBNET="${VPC_SUBNET:-dual-stack-usc1}"
GEN1_VPC_NETWORK="${GEN1_VPC_NETWORK:-ipv4-no-nat}"
GEN1_VPC_SUBNET="${GEN1_VPC_SUBNET:-ipv4-no-nat-usc1}"

if [[ -z "${PROJECT_ID}" || "${PROJECT_ID}" == "(unset)" ]]; then
  echo "ERROR: PROJECT_ID is not set and no gcloud project is configured."
  echo "Set it with: export PROJECT_ID=your-project-id"
  exit 1
fi

IMAGE="${REGION}-docker.pkg.dev/${PROJECT_ID}/${REPO}/${IMAGE_NAME}:latest"
DEPS_IMAGE="${REGION}-docker.pkg.dev/${PROJECT_ID}/${REPO}/${IMAGE_NAME}:deps"

echo "=== Config ==="
echo "PROJECT_ID: ${PROJECT_ID}"
echo "REGION:     ${REGION}"
echo "IMAGE:      ${IMAGE}"
echo "DEPS_IMAGE: ${DEPS_IMAGE}"
echo "MEMORY:     ${MEMORY}"
echo "CPU:        ${CPU}"
echo "PROTOCOL:   HTTP/2 cleartext (h2c) on every service"
echo "GEN2 VPC:   ${VPC_NETWORK} / ${VPC_SUBNET} (all-traffic)"
echo "GEN1 VPC:   ${GEN1_VPC_NETWORK} / ${GEN1_VPC_SUBNET} (private-ranges-only)"
echo

echo "=== Ensuring Artifact Registry repo exists ==="
gcloud artifacts repositories describe "${REPO}" \
  --location="${REGION}" \
  --project="${PROJECT_ID}" >/dev/null 2>&1 || \
gcloud artifacts repositories create "${REPO}" \
  --repository-format=docker \
  --location="${REGION}" \
  --project="${PROJECT_ID}"

echo "=== Building and pushing image (dependency layer cached in :deps) ==="
gcloud builds submit \
  --config=cloudbuild.yaml \
  --substitutions="_IMAGE=${IMAGE},_DEPS_IMAGE=${DEPS_IMAGE}" \
  --project="${PROJECT_ID}" \
  --timeout=20m \
  .

echo "=== Image size ==="
gcloud artifacts docker images describe "${IMAGE}" \
  --project="${PROJECT_ID}" \
  --format='value(image_summary.fully_qualified_digest)' >/dev/null 2>&1 || true
# Show size if available
gcloud artifacts docker images list "${REGION}-docker.pkg.dev/${PROJECT_ID}/${REPO}" \
  --include-tags \
  --filter="package=${IMAGE_NAME}" \
  --format="table(package,version,createTime,IMAGE_SIZE)" 2>/dev/null || echo "(size check skipped)"

echo "=== Deploying Gen1 ==="
gcloud run deploy "${SERVICE_PREFIX}-gen1" \
  --image="${IMAGE}" \
  --execution-environment=gen1 \
  --use-http2 \
  --memory="${MEMORY}" \
  --cpu="${CPU}" \
  --region="${REGION}" \
  --project="${PROJECT_ID}" \
  --allow-unauthenticated \
  --max-instances=1 \
  --quiet

echo "=== Deploying Gen2 ==="
gcloud run deploy "${SERVICE_PREFIX}-gen2" \
  --image="${IMAGE}" \
  --execution-environment=gen2 \
  --use-http2 \
  --memory="${MEMORY}" \
  --cpu="${CPU}" \
  --region="${REGION}" \
  --project="${PROJECT_ID}" \
  --allow-unauthenticated \
  --max-instances=1 \
  --quiet

echo "=== Deploying Gen1 VPC (private egress via ${GEN1_VPC_NETWORK}/${GEN1_VPC_SUBNET}) ==="
gcloud run deploy "${SERVICE_PREFIX}-gen1-vpc" \
  --image="${IMAGE}" \
  --execution-environment=gen1 \
  --use-http2 \
  --network="${GEN1_VPC_NETWORK}" \
  --subnet="${GEN1_VPC_SUBNET}" \
  --vpc-egress=private-ranges-only \
  --memory="${MEMORY}" \
  --cpu="${CPU}" \
  --region="${REGION}" \
  --project="${PROJECT_ID}" \
  --allow-unauthenticated \
  --max-instances=1 \
  --quiet

echo "=== Deploying Gen2 VPC (all egress via ${VPC_NETWORK}/${VPC_SUBNET}) ==="
gcloud run deploy "${SERVICE_PREFIX}-gen2-vpc" \
  --image="${IMAGE}" \
  --execution-environment=gen2 \
  --use-http2 \
  --network="${VPC_NETWORK}" \
  --subnet="${VPC_SUBNET}" \
  --vpc-egress=all-traffic \
  --memory="${MEMORY}" \
  --cpu="${CPU}" \
  --region="${REGION}" \
  --project="${PROJECT_ID}" \
  --allow-unauthenticated \
  --max-instances=1 \
  --quiet

echo
echo "=== Done ==="
echo "Gen1 URL:"
gcloud run services describe "${SERVICE_PREFIX}-gen1" \
  --region="${REGION}" --project="${PROJECT_ID}" \
  --format='value(status.url)'

echo "Gen2 URL:"
gcloud run services describe "${SERVICE_PREFIX}-gen2" \
  --region="${REGION}" --project="${PROJECT_ID}" \
  --format='value(status.url)'

echo "Gen1 VPC URL:"
gcloud run services describe "${SERVICE_PREFIX}-gen1-vpc" \
  --region="${REGION}" --project="${PROJECT_ID}" \
  --format='value(status.url)'

echo "Gen2 VPC URL:"
gcloud run services describe "${SERVICE_PREFIX}-gen2-vpc" \
  --region="${REGION}" --project="${PROJECT_ID}" \
  --format='value(status.url)'

echo
echo "Test:"
echo "  curl \$(gcloud run services describe ${SERVICE_PREFIX}-gen1 --region=${REGION} --format='value(status.url)')/mem"
echo "  curl \$(gcloud run services describe ${SERVICE_PREFIX}-gen2 --region=${REGION} --format='value(status.url)')/mem"
echo "  curl -N \$(gcloud run services describe ${SERVICE_PREFIX}-gen1 --region=${REGION} --format='value(status.url)')/consume?mb=100&rate=1"
echo "  curl \$(gcloud run services describe ${SERVICE_PREFIX}-gen1-vpc --region=${REGION} --format='value(status.url)')/mem"
echo "  curl \$(gcloud run services describe ${SERVICE_PREFIX}-gen2-vpc --region=${REGION} --format='value(status.url)')/mem"
