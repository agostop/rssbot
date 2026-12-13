# Cloud Run + Cloud Storage + Cloud Scheduler

The bot runs as a request-driven Cloud Run service. Telegram commands arrive
through a webhook at a secret URL path, while Cloud Scheduler triggers
`POST /cron/tick`. The process does not start polling or background fetch loops.
With Cloud Run minimum instances set to zero, idle instances can scale to zero;
Cloud Run does not promise to terminate an instance immediately after each
request.

The service loads state from GCS at startup and commits changes after commands
and feed processing. A shared operation lock serializes command mutations and
scheduled ticks; GCS generation preconditions prevent stale writes. Configure
one Cloud Run instance and concurrency one to avoid cross-instance races.
Webhook commands include `/start`, `/rss`, `/sub`, `/unsub`, and `/export`.

Feed intervals are derived from RSS TTL and the configured minimum/maximum.
Stable hash-based time slots avoid storing a `last_fetch` timestamp on every
tick. Set `RSSBOT_CRON_INTERVAL_SECONDS` to the same cadence as the Scheduler
job (300 for five minutes or 60 for one minute). For a five-minute job, feeds
with no TTL are due every job; feeds with a longer TTL are distributed among
the corresponding time slots.

The feed hashes are committed to GCS **before** Telegram notifications are
sent. This prevents a Scheduler retry from pushing the same discovered items
again, but a Telegram delivery failure after the commit can lose a notification.
Telegram's send API has no general idempotency key, so this is at-most-once
behavior, not exactly-once delivery.

## Prepare resources

Run these commands in Cloud Shell or another shell with `gcloud` configured.
Replace the project ID, globally unique bucket name, and bot token:

```bash
PROJECT_ID="your-project-id"
REGION="us-central1"
BUCKET="globally-unique-rssbot-bucket"

gcloud config set project "$PROJECT_ID"
gcloud services enable run.googleapis.com cloudscheduler.googleapis.com \
  storage.googleapis.com artifactregistry.googleapis.com secretmanager.googleapis.com

gcloud artifacts repositories create rssbot \
  --repository-format=docker --location="$REGION"
gcloud storage buckets create "gs://$BUCKET" \
  --location="$REGION" --uniform-bucket-level-access

gcloud iam service-accounts create rssbot-run

gcloud storage buckets add-iam-policy-binding "gs://$BUCKET" \
  --member="serviceAccount:rssbot-run@$PROJECT_ID.iam.gserviceaccount.com" \
  --role="roles/storage.objectUser"

gcloud secrets create rssbot-token
printf '%s' 'YOUR_TELEGRAM_BOT_TOKEN' | \
  gcloud secrets versions add rssbot-token --data-file=-
gcloud secrets add-iam-policy-binding rssbot-token \
  --member="serviceAccount:rssbot-run@$PROJECT_ID.iam.gserviceaccount.com" \
  --role="roles/secretmanager.secretAccessor"

CRON_TOKEN="$(openssl rand -hex 32)"
printf '%s' "$CRON_TOKEN" | \
  gcloud secrets create rssbot-cron-token --data-file=-
gcloud secrets add-iam-policy-binding rssbot-cron-token \
  --member="serviceAccount:rssbot-run@$PROJECT_ID.iam.gserviceaccount.com" \
  --role="roles/secretmanager.secretAccessor"
```

Use an eligible US location and Standard storage for the Cloud Storage free
tier. Confirm current free-tier eligibility and pricing in the billing account.
Set budget alerts: free-tier usage is shared with any other project resources
and does not prevent charges after the allowance is exceeded.

## Build and deploy

The project uses a nightly-only Rust feature, so the builder image uses
`rust:nightly-slim`.

## Build and test locally

Clone with the `tbot` git submodule, then install the nightly toolchain. These
commands work in PowerShell, Command Prompt, or a Unix shell:

```text
git clone --recurse-submodules https://github.com/iovxw/rssbot.git
cd rssbot
rustup toolchain install nightly
rustup component add rustfmt --toolchain nightly
cargo +nightly fmt --all -- --check
cargo +nightly test --locked
cargo +nightly build --locked --release
```

The test suite includes local JSON round-trip and subscription checks,
unseen-item de-duplication, title/TTL persistence, stable due-feed scheduling,
GCS URL/generation-precondition construction, webhook URL and command routing,
cron-token authentication, and webhook command completion. These tests do not
need GCP credentials or make network requests. To run just the added tests:

```text
cargo +nightly test --locked in_memory_database
cargo +nightly test --locked update_only_emits_items_that_have_not_been_seen
cargo +nightly test --locked update_persists_title_and_ttl_changes
cargo +nightly test --locked due_feed_slots_are_stable
cargo +nightly test --locked feeds_without_ttl
cargo +nightly test --locked cloud_run::tests::
cargo +nightly test --locked commands::tests::
```

`cargo test` and `cargo build` verify compilation but do not validate live GCS
IAM, Cloud Run deployment, Scheduler header authentication, webhook
registration, or Telegram delivery. Verify those only after deployment in a
test project; do not expose the cron token or webhook path.

### Run the checks in Docker

With Docker Desktop (or another Docker-compatible runtime) installed and
running, execute these commands from the repository root in PowerShell:

```powershell
git submodule update --init --recursive
docker build --target test -t rssbot-test .
docker build --target builder -t rssbot-builder .
```

The `test` target checks formatting and runs the full Rust test suite, including
the parser fixtures under `tests/data`. The `builder` target compiles the
optimized executable. Both use `rust:nightly-slim`; the first build downloads
the Rust and Cargo dependencies. These commands do not start a container or
deploy anything. A successful `test` build exits with code 0; a failed test
causes Docker to return a non-zero exit code and print the failing test output.

```bash
IMAGE="$REGION-docker.pkg.dev/$PROJECT_ID/rssbot/rssbot:latest"
gcloud builds submit --tag "$IMAGE"

gcloud run deploy rssbot-cron \
  --image="$IMAGE" \
  --region="$REGION" \
  --service-account="rssbot-run@$PROJECT_ID.iam.gserviceaccount.com" \
  --min=0 --max=1 --concurrency=1 \
  --cpu=1 --memory=512Mi --timeout=240s --cpu-throttling \
  --allow-unauthenticated \
  --set-env-vars="GCS_BUCKET=$BUCKET,GCS_OBJECT=rssbot.json,RSSBOT_CRON_INTERVAL_SECONDS=300" \
  --set-secrets="RSSBOT_TOKEN=rssbot-token:latest,RSSBOT_CRON_TOKEN=rssbot-cron-token:latest"
```

Telegram cannot authenticate to Cloud Run IAM, so the service must accept
unauthenticated HTTP requests. Protect Telegram updates with a long random
webhook URL path and protect `/cron/tick` with `RSSBOT_CRON_TOKEN`. Keep both
values private; `/health` is intentionally public. Cloud Run request logs may
include URL paths, so limit access to service logs.

The initial revision starts without Telegram command handling so that its
public URL can be retrieved first. Generate a long random webhook path,
construct the final URL, then store and attach it as a secret:

```bash
SERVICE_URL="$(gcloud run services describe rssbot-cron \
  --region="$REGION" --format='value(status.url)')"
WEBHOOK_PATH="$(openssl rand -hex 32)"
WEBHOOK_URL="$SERVICE_URL/telegram/$WEBHOOK_PATH"

printf '%s' "$WEBHOOK_URL" | \
  gcloud secrets create rssbot-webhook-url --data-file=-
gcloud secrets add-iam-policy-binding rssbot-webhook-url \
  --member="serviceAccount:rssbot-run@$PROJECT_ID.iam.gserviceaccount.com" \
  --role="roles/secretmanager.secretAccessor"
gcloud run services update rssbot-cron \
  --region="$REGION" \
  --update-env-vars="RSSBOT_PUBLIC_URL=$SERVICE_URL" \
  --update-secrets="RSSBOT_WEBHOOK_URL=rssbot-webhook-url:latest"
```

The update creates a new revision; on startup, the bot registers the Telegram
webhook at that URL. Do not publish the webhook URL or its path.

## Schedule the tick

```bash
SERVICE_URL="$(gcloud run services describe rssbot-cron \
  --region="$REGION" --format='value(status.url)')"
CRON_TOKEN="$(gcloud secrets versions access latest --secret=rssbot-cron-token)"

gcloud scheduler jobs create http rssbot-tick \
  --location="$REGION" \
  --schedule="*/5 * * * *" --time-zone="Etc/UTC" \
  --uri="$SERVICE_URL/cron/tick" --http-method=POST \
  --headers="X-RSSBot-Cron-Token=$CRON_TOKEN" \
  --attempt-deadline=240s \
  --max-retry-attempts=2 --max-retry-duration=300s
```

To run every minute, set the container's
`RSSBOT_CRON_INTERVAL_SECONDS=60` and change the schedule to `* * * * *`.
Start with five minutes and monitor request duration, GCS operation counts,
generation conflicts, and Telegram delivery failures before increasing cadence.

To import an existing local state file before the first tick:

```bash
gcloud storage cp ./rssbot.json "gs://$BUCKET/rssbot.json"
```

The object is read once per cold start and normally written only when feed or
subscription state changes. Instance restarts add reads; command mutations
that change subscriptions and exceptional subscriber cleanup add writes.
Actual operation counts depend on scale-to-zero frequency and state changes.

Check current Cloud Storage free-tier allowances and billing rates for your
region. Usage depends on cold starts and how often subscriptions or feed
metadata change; set budget alerts and monitor actual operation counts.
