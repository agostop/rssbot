# Cloud Run + Cloud Storage + Cloud Scheduler

This deployment mode runs one protected HTTP service and lets Cloud Scheduler
trigger `POST /cron/tick`. The existing Telegram long-polling mode remains the
default when `RSSBOT_RUN_MODE` is unset. Cloud Run mode does not expose Telegram
commands; command handling needs a separate webhook implementation before it
can be enabled in this deployment.

The tick loads the GCS object once, fetches due feeds with up to eight
concurrent requests, and uses the object's generation as a conditional-write
precondition. It uploads only when the serialized feed state changes. A
generation conflict fails the request rather than overwriting another update.
An exceptional second upload can occur if Telegram reports that a subscriber
is unavailable or has migrated chats and that subscriber state must be saved.
The deployment uses one Cloud Run instance and one request at a time; the
in-process lock skips overlapping ticks.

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
gcloud iam service-accounts create rssbot-scheduler

gcloud storage buckets add-iam-policy-binding "gs://$BUCKET" \
  --member="serviceAccount:rssbot-run@$PROJECT_ID.iam.gserviceaccount.com" \
  --role="roles/storage.objectUser"

gcloud secrets create rssbot-token
printf '%s' 'YOUR_TELEGRAM_BOT_TOKEN' | \
  gcloud secrets versions add rssbot-token --data-file=-
gcloud secrets add-iam-policy-binding rssbot-token \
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
and GCS URL/generation-precondition construction. These tests do not need GCP
credentials or make network requests. To run just the added tests:

```text
cargo +nightly test --locked in_memory_database
cargo +nightly test --locked update_only_emits_items_that_have_not_been_seen
cargo +nightly test --locked update_persists_title_and_ttl_changes
cargo +nightly test --locked due_feed_slots_are_stable
cargo +nightly test --locked feeds_without_ttl
cargo +nightly test --locked cloud_run::tests::
```

`cargo test` and `cargo build` verify compilation but do not validate live GCS
IAM, Cloud Run IAM authentication, Scheduler OIDC, or Telegram delivery. Run
those only after deployment in a test project; do not make `/cron/tick`
public to test it.

### Run the checks in Docker

With Docker Desktop (or another Docker-compatible runtime) installed and
running, execute these commands from the repository root in PowerShell:

```powershell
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
  --no-allow-unauthenticated \
  --set-env-vars="RSSBOT_RUN_MODE=cloud-run,GCS_BUCKET=$BUCKET,GCS_OBJECT=rssbot.json,RSSBOT_CRON_INTERVAL_SECONDS=300" \
  --set-secrets="RSSBOT_TOKEN=rssbot-token:latest"

gcloud run services add-iam-policy-binding rssbot-cron \
  --region="$REGION" \
  --member="serviceAccount:rssbot-scheduler@$PROJECT_ID.iam.gserviceaccount.com" \
  --role="roles/run.invoker"
```

`--no-allow-unauthenticated` is required. Cloud Run IAM verifies Scheduler's
OIDC identity before the request reaches the service. Do not grant
`allUsers` the `roles/run.invoker` role.

## Schedule the tick

```bash
SERVICE_URL="$(gcloud run services describe rssbot-cron \
  --region="$REGION" --format='value(status.url)')"

gcloud scheduler jobs create http rssbot-tick \
  --location="$REGION" \
  --schedule="*/5 * * * *" --time-zone="Etc/UTC" \
  --uri="$SERVICE_URL/cron/tick" --http-method=POST \
  --oidc-service-account="rssbot-scheduler@$PROJECT_ID.iam.gserviceaccount.com" \
  --oidc-token-audience="$SERVICE_URL" \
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

The object is read once per tick (one Class B operation) and normally written
only when feed state changes (one Class A operation per changed tick). At
five-minute cadence this is 8,640 reads/month and at most 8,640 routine writes
if every tick changes state; at one-minute cadence it is 43,200 reads/month
and at most 43,200 routine writes. Exceptional subscriber cleanup can add
another write. Actual write use should be lower when ticks find no new items or
metadata changes. Telegram command mutations are not included because command
webhooks are not part of this deployment mode yet.

With the stated 5,000 Class A / 50,000 Class B monthly allowances, the tick
alone leaves 41,360 Class B operations at five-minute cadence, but only 6,800
at one-minute cadence. To stay within 5,000 Class A writes, no more than about
57.9% of five-minute ticks or 11.6% of one-minute ticks can change state,
before counting any other GCS users or exceptional retries.
