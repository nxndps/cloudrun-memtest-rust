# Pure Rust Cloud Run memory probe (no busybox)

Reads `/proc` and `/sys` directly. No external commands.

Endpoints:
- GET / — `ok`. JSON includes status, egress, probes, and the probe timestamps when the request asks for it.
- GET /mem — includes instance id, region, zone, and IP from the metadata server (`169.254.169.254`), and redacted JWT, IAM, and IAP headers from the request
- GET /consume?mb=N&hold=SECONDS&block=M&rate=SECONDS&proc=1
- GET /exitnow — answers `exiting`, then terminates the process so Cloud Run starts a new instance. JSON `{"status":"exiting"}` when the request asks for it.
- GET /healthz/ready — `200` when the egress probes meet `egress.ready`. `any` returns `200` immediately. Otherwise `500` with the probe JSON.
- GET /healthz/alive — `200` as soon as the process can answer. It does not check egress.
- GET /help — instructions and parameters. JSON lists the same endpoints and parameters when the request asks for it.

`/`, `/mem`, and `/exitnow` stay `text/plain` unless the request contains `Accept: application/json`, `?format=json`, or `?json`. `/mem` JSON has the same sections as fields. `*/*` stays text, so a plain curl still gets `ok`.

`?nocache=egress`, `?nocache=ipinfo`, or `?nocache=egress,ipinfo` refreshes that cache before the response. Brackets are optional, as in `?nocache=[egress,ipinfo]`. A bare `?nocache` refreshes both. `/` and `/healthz/ready` refresh egress. `/mem` refreshes egress, ipinfo, or both. Text `/` stays `ok`.

`/mem` is assembled from the crates under `crates/`. `crates/memprobe` is the service binary. Each other crate returns the text and the JSON for its section.

| Crate | What it reads |
| --- | --- |
| `metadata` | Metadata server: instance id, region, zone, IP, and the metadata tree |
| `uptime` | Container, pid 1, and kernel uptime |
| `memory` | `/proc/meminfo` |
| `processes` | Per-process memory from `/proc/*/status` |
| `cgroup` | Memory and CPU cgroup files |
| `environment` | DMI, kernel, CPU, and init, to tell Gen1 from Gen2 |
| `network` | Interfaces from getifaddrs, sysfs, and `/proc/net/dev` |
| `ipinfo` | `https://ipinfo.io/json`, cached for one hour |
| `egress` | Outbound probes, cached for one minute |
| `authinfo` | Request JWT, IAM, and IAP headers. Tokens are redacted. Identity claims are shown. |

`authinfo` reads the request that hit `/mem`. It lists the watched headers when they are absent. Token values and auth cookies are redacted. Identity headers, such as the IAP email, are shown. JWT payloads contribute `iss`, `sub`, `aud`, `email`, `hd`, `azp`, `exp`, `iat`, and `email_verified` only. API userinfo contributes `email`, `id`, `sub`, `user_id`, `issuer`, `hd`, and `aud`.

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
egress:
  targets: "udp://1.1.1.1:53;tcp://9.9.9.9:443;udp://208.67.222.222:53;http://104.16.132.229:80/generate_204?host=cp.cloudflare.com&expect=204"
  ready: all
```

`egress.targets` is a semicolon-separated list. Each item is `udp://HOST:PORT`, `tcp://HOST:PORT`, or `http://HOST:PORT/PATH`. An HTTP item can add `?host=NAME` for the Host header and `expect=204` for an allowed status. Repeat `expect` for more than one status. The address is dialed directly, so use an IP on the scratch image. Leave the key out to keep the built-in probes above. Set it to `""` to probe nothing.

`egress.ready` is `all`, `partial`, or `any`. `GET /healthz/ready` returns `200` when the cached probes meet that bar. `all` requires every probe to succeed. `partial` also accepts a partial result. `any` returns `200` immediately and does not wait for the probes. A failed or unfinished check still returns `200`. The body includes the latest probe JSON when a result is already cached, or `egress` set to `unchecked` when it is not. Anything short of the `all` or `partial` bar, including a failed result, returns `500` and the probe JSON. Leave the key out to require `all`. `deploy-gen2-h2c.sh` configures that path as the Cloud Run readiness probe, with a 1s timeout, a 1s period, and one success so the first `200` can take traffic. A cold `all` or `partial` check can take 2s and time out that probe. `any` answers inside the timeout. A `200` keeps the instance in service. A `500` takes it out until the next success. The liveness probe for `/healthz/alive` is commented out in that script.

The process starts the first probe at startup, before the ipinfo fetch and before it listens. JSON on `/`, `/mem`, and `/healthz/ready` includes `last_probe_age_ms` (milliseconds since the last probe finished), `first_probe_startup_ms` (milliseconds from process start until the first probe started), and `last_probe_epoch_s` (Unix seconds when the last probe finished). `last_probe_age_ms` is computed when the response is built. The text `/mem` report prints the same three values. Each probe object includes `last_state_transition_epoch_ms`, the Unix time in milliseconds when that probe last changed between success and failure. The first result counts as a change. A later check that stays in the same state keeps the earlier time.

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
| `egress.targets` | `EGRESS_TARGETS` | `build-and-deploy.sh` and `deploy-gen2-h2c.sh` pass it to Cloud Run. The process reads `EGRESS_TARGETS` on each refresh. |
| `egress.ready` | `EGRESS_READY` | Same deploy scripts. `/healthz/ready` reads `EGRESS_READY`. `all`, `partial`, or `any`. |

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
  --readiness-probe=httpGet.path=/healthz/ready,timeoutSeconds=1,periodSeconds=1,failureThreshold=1,successThreshold=1 \
  --memory=1Gi --cpu=1 --region=$REGION --project=$PROJECT_ID --allow-unauthenticated
```

Every service receives HTTP/2 cleartext (h2c) from Cloud Run. `memprobe-rust-gen1-vpc` is Gen1 and sends only private-range egress through `$GEN1_VPC_NETWORK` / `$GEN1_VPC_SUBNET`. `memprobe-rust-gen2-vpc` sends all egress through `$VPC_NETWORK` / `$VPC_SUBNET`. `memprobe-rust-gen2-h2c` has no VPC. The binary accepts h2c prior knowledge and HTTP/1.

`memprobe-rust-gen2-h2c` accepts ID tokens whose `aud` is a `run.app` URL for the service, and also the custom audiences below. A custom audience does not grant invoker permission. The caller still needs `roles/run.invoker`. `deploy-gen2-h2c.sh` does not set or clear these values.

`gcloud auth print-identity-token` with no `--audiences` puts a gcloud OAuth client ID in `aud`. Two client IDs are configured so those tokens are accepted:

- `32555940559.apps.googleusercontent.com`, the Cloud SDK client ID in `CLOUDSDK_CLIENT_ID`
- `681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j.apps.googleusercontent.com`, the client ID used by other gcloud builds for the same command

The service also accepts `http://35.244.138.72`, the load balancer address, so a token minted for that URL is valid.

Add one audience without removing the others:

```bash
gcloud run services update memprobe-rust-gen2-h2c \
  --project="$PROJECT_ID" --region="$REGION" \
  --add-custom-audiences=32555940559.apps.googleusercontent.com

gcloud run services update memprobe-rust-gen2-h2c \
  --project="$PROJECT_ID" --region="$REGION" \
  --add-custom-audiences=681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j.apps.googleusercontent.com

gcloud run services update memprobe-rust-gen2-h2c \
  --project="$PROJECT_ID" --region="$REGION" \
  --add-custom-audiences=http://35.244.138.72
```

`--add-custom-audiences` appends. `--set-custom-audiences` replaces the whole list. `--clear-custom-audiences` removes every custom audience. Check the current list:

```bash
gcloud run services describe memprobe-rust-gen2-h2c \
  --project="$PROJECT_ID" --region="$REGION" \
  --format='yaml(metadata.annotations["run.googleapis.com/custom-audiences"])'
```

## License

MIT. See [LICENSE](LICENSE).

## Appendix: Faster Podman builds

`./build-and-push-podman.sh` saves a new image layer after each Dockerfile step. The slow save is the one after `cargo build`, because `target/` holds tens of thousands of files. Podman can ask the kernel for that changeset (native overlay diff) or walk the tree itself. The walk is what makes a cold deps build feel stuck after the compile finishes. The Rust compile takes the same time either way.

A Podman machine often ships with metacopy turned on. Metacopy and native overlay diff cannot be on together. Check the machine:

```bash
podman info --format 'diff={{index .Store.GraphStatus "Native Overlay Diff"}} metacopy={{index .Store.GraphStatus "Using metacopy"}} mountopt={{index .Store.GraphOptions "overlay.mountopt"}}'
```

`diff=true metacopy=false` means the fast path is already on. `diff=false` with `mountopt` containing `metacopy=on` means the machine is using the slow walk. On Podman 6 the vendor file is `/usr/share/containers/storage.rootful.conf.d/00-vendor-rootful.conf` inside the machine, and it sets `mountopt = "nodev,metacopy=on"`.

Turn metacopy off with a drop-in, then restart the machine. Leave the vendor file in place so the additional image store stays configured.

```bash
podman machine ssh <<'EOF'
sudo mkdir -p /etc/containers/storage.rootful.conf.d
sudo tee /etc/containers/storage.rootful.conf.d/10-native-overlay-diff.conf >/dev/null <<'CONF'
[storage.options.overlay]
mountopt = "nodev,metacopy=off"
CONF
EOF
podman machine stop
podman machine start
```

Run the `podman info` check again. It should print `diff=true metacopy=false mountopt=nodev,metacopy=off`. The storage driver reads this only when the machine starts. Do not replace `/etc/containers/storage.conf` with a full file. That file overrides the other storage config and drops the additional image store.
