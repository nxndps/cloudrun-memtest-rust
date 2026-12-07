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
  --network=ipv4-no-nat --subnet=ipv4-no-nat-usc1 --vpc-egress=private-ranges-only \
  --memory=1Gi --cpu=1 --region=$REGION --project=dp-pse --allow-unauthenticated

gcloud run deploy memprobe-rust-gen2-vpc \
  --image=$IMAGE --execution-environment=gen2 --use-http2 \
  --network=dual-stack --subnet=dual-stack-usc1 --vpc-egress=all-traffic \
  --memory=1Gi --cpu=1 --region=$REGION --project=dp-pse --allow-unauthenticated

gcloud run deploy memprobe-rust-gen2-h2c \
  --image=$IMAGE --execution-environment=gen2 --use-http2 \
  --memory=1Gi --cpu=1 --region=$REGION --project=dp-pse --allow-unauthenticated
```

Every service receives HTTP/2 cleartext (h2c) from Cloud Run. `memprobe-rust-gen1-vpc` is Gen1 and sends only private-range egress through `ipv4-no-nat` / `ipv4-no-nat-usc1`. `memprobe-rust-gen2-vpc` and `memprobe-rust-gen2-h2c` send all egress through the `dual-stack` VPC. The binary accepts h2c prior knowledge and HTTP/1.

## License

MIT. See [LICENSE](LICENSE).
