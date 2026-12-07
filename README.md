# Pure Rust Cloud Run memory probe (no busybox)

Reads `/proc` and `/sys` directly. No external commands.

Endpoints:
- GET / — `ok`. JSON `{"status":"ok"}` when the request asks for it.
- GET /mem — includes instance id, region, zone, and IP from the metadata server (`169.254.169.254`)
- GET /consume?mb=N&hold=SECONDS&block=M&rate=SECONDS&proc=1
- GET /exitnow — answers `exiting`, then terminates the process so Cloud Run starts a new instance. JSON `{"status":"exiting"}` when the request asks for it.

`/`, `/mem`, and `/exitnow` stay `text/plain` unless the request contains `Accept: application/json`, `?format=json`, or `?json`. `/mem` JSON has the same sections as fields. `*/*` stays text, so a plain curl still gets `ok`.

`block` = allocation size per segment in MiB (default: mb/10 so you still get ~10 segments).
`rate` = seconds to wait between segments (default: 0.05). `rate=0` allocates the next segment immediately.
`proc=1` allocates in a child process. The server stays up if that child is killed.

Example:
```bash
curl -N "$URL/consume?mb=500&hold=30&block=50&rate=1"
```
Allocates 500 MiB in 50 MiB chunks, one chunk per second, holds for 30s, then releases.


## Config

Local project settings go in `config.yaml` at the repo root. Git ignores that file. `.dockerignore` and `.gcloudignore` ignore it too. Copy the block below into `config.yaml`, or run `cp config.yaml.example config.yaml` and edit it. Environment variables override the keys the scripts read. The copyright line stays in `LICENSE`.

`build-and-deploy.sh`, `build-and-push-podman.sh`, `deploy-gen2-h2c.sh`, and `exit-and-check.py` look for `config.yaml`. When it is missing, they print the path of this README.

```yaml
git:
  author_name: your-name
  author_email: you@example.com
gcp:
  project_id: my-gcp-project
  project_number: "123456789012"
  region: us-central1
  artifact_registry_repository: my-docker-repo
  gen2_vpc_network: my-gen2-network
  gen2_vpc_subnet: my-gen2-subnet
  gen1_vpc_network: my-gen1-network
  gen1_vpc_subnet: my-gen1-subnet
  service_gen1_url: https://memprobe-rust-gen1.example.run.app
  service_gen2_vpc_url: https://memprobe-rust-gen2-vpc.example.run.app
```

| Key | Env override | Used by |
| --- | --- | --- |
| `git.author_name` | | Local record. Scripts do not read it. |
| `git.author_email` | | Local record. Scripts do not read it. |
| `gcp.project_id` | `PROJECT_ID` | `build-and-deploy.sh`, `build-and-push-podman.sh`, `deploy-gen2-h2c.sh` |
| `gcp.project_number` | | Local record. Scripts do not read it. |
| `gcp.region` | `REGION` | The three shell scripts above |
| `gcp.artifact_registry_repository` | `REPO` | The three shell scripts above |
| `gcp.gen2_vpc_network` | `VPC_NETWORK` | `build-and-deploy.sh` Gen2 VPC service |
| `gcp.gen2_vpc_subnet` | `VPC_SUBNET` | `build-and-deploy.sh` Gen2 VPC service |
| `gcp.gen1_vpc_network` | `GEN1_VPC_NETWORK` | `build-and-deploy.sh` Gen1 VPC service |
| `gcp.gen1_vpc_subnet` | `GEN1_VPC_SUBNET` | `build-and-deploy.sh` Gen1 VPC service |
| `gcp.service_gen1_url` | | Pass this URL to `exit-and-check.py` when you want that service |
| `gcp.service_gen2_vpc_url` | URL argument | Default base URL for `exit-and-check.py` |

`CONFIG_YAML` overrides the path to the file. Quote `project_number` so YAML keeps it as text.

## Build & push

```bash
./build-and-deploy.sh
```

The script builds with `cloudbuild.yaml`. The `deps` stage is pushed as `memprobe-rust:deps` and reused with `--cache-from`, so a source change does not rebuild crates. The Cloud Run image is still the scratch binary.

## Deploy

```bash
gcloud run deploy memprobe-rust-gen1 \
  --image=$IMAGE --execution-environment=gen1 --use-http2 \
  --memory=1Gi --cpu=1 --region=$REGION --allow-unauthenticated

gcloud run deploy memprobe-rust-gen2 \
  --image=$IMAGE --execution-environment=gen2 --use-http2 \
  --memory=1Gi --cpu=1 --region=$REGION --allow-unauthenticated

gcloud run deploy memprobe-rust-gen1-vpc \
  --image=$IMAGE --execution-environment=gen1 --use-http2 \
  --network=$GEN1_VPC_NETWORK --subnet=$GEN1_VPC_SUBNET --vpc-egress=private-ranges-only \
  --memory=1Gi --cpu=1 --region=$REGION --project=$PROJECT_ID --allow-unauthenticated

gcloud run deploy memprobe-rust-gen2-vpc \
  --image=$IMAGE --execution-environment=gen2 --use-http2 \
  --network=$VPC_NETWORK --subnet=$VPC_SUBNET --vpc-egress=all-traffic \
  --memory=1Gi --cpu=1 --region=$REGION --project=$PROJECT_ID --allow-unauthenticated

gcloud run deploy memprobe-rust-gen2-h2c \
  --image=$IMAGE --execution-environment=gen2 --use-http2 \
  --memory=1Gi --cpu=1 --region=$REGION --project=$PROJECT_ID --allow-unauthenticated
```

Every service receives HTTP/2 cleartext (h2c) from Cloud Run. `memprobe-rust-gen1-vpc` is Gen1 and sends only private-range egress through `$GEN1_VPC_NETWORK` / `$GEN1_VPC_SUBNET`. `memprobe-rust-gen2-vpc` sends all egress through `$VPC_NETWORK` / `$VPC_SUBNET`. `memprobe-rust-gen2-h2c` has no VPC. The binary accepts h2c prior knowledge and HTTP/1.

## License

MIT. See [LICENSE](LICENSE).
