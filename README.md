# Tung

*Tung* (ถัง) is Thai for bucket.

Desktop app for browsing and managing buckets on Google Cloud, Amazon S3 and S3 compatible servers
(MinIO, Cloudflare R2, ...), written in Rust with [Rune](https://github.com/anomalyco/rune). People sign in with
their Google account through the gcloud CLI, or use an AWS profile. Each bucket can have a CDN address.

## Install

```sh
brew install --cask inkz-vj/tap/tung
```

The app is not notarized by Apple. The cask removes the download quarantine after installing, so
macOS opens it without the "Apple could not verify" warning. A copy downloaded by hand from the
releases page is still blocked until it is allowed in System Settings > Privacy & Security.

## Give someone access: Google Cloud

They need the [Google Cloud CLI](https://cloud.google.com/sdk/docs/install) and a Google account.

1. Grant access on the bucket. The condition ends it after 90 days; leave it out for permanent access.
   Conditions need uniform bucket-level access.

   ```sh
   BUCKET=my-assets WHO=user:somchai@example.com     # or group:po-team@example.com
   END=$(date -u -v+90d +%Y-%m-%dT00:00:00Z)               # Linux: date -u -d '+90 days' +...

   # objectUser: read, upload, replace, delete. Use objectViewer for read-only.
   gcloud storage buckets add-iam-policy-binding gs://$BUCKET --member=$WHO \
     --role=roles/storage.objectUser \
     --condition="title=until-${END%%T*},expression=request.time < timestamp('$END')"
   ```

2. In the app: **Add bucket**, with its CDN address (`cdn.example.com`), then **Create setup file**.
3. Send the app and the setup file. They click **Sign in with Google** and open the setup file.

Setup files hold where the buckets are, CDN addresses and AWS profile names, but no credentials. Versions
before 0.5 refuse setup files with S3 buckets.

## Give someone access: S3

The app reads the access key from an AWS profile on each person's computer (`~/.aws`). Pick one profile
name for everyone, because the setup file refers to it.

```sh
aws configure --profile example        # an access key; also for MinIO, R2 and others
aws configure sso --profile example    # or AWS IAM Identity Center
```

Without the AWS CLI, put the key in `~/.aws/credentials`:

```ini
[example]
aws_access_key_id = ...
aws_secret_access_key = ...
```

Profiles with an access key need no AWS CLI. Those with SSO, `role_arn` or `credential_process` need
version 2; when an SSO sign-in expires, the app offers **Sign in with AWS**.

In the app: **Add bucket**, then the provider.

| Field | Amazon S3 | S3 compatible |
| --- | --- | --- |
| Endpoint | - | `https://minio.example.com:9000`, `https://<account>.r2.cloudflarestorage.com` |
| AWS profile | empty means `default` | same |
| Region | found automatically | empty means `us-east-1`; some servers need their own |

IAM permissions on Amazon: `s3:ListBucket` and `s3:GetBucketVersioning` on the bucket; `s3:GetObject`,
`s3:PutObject`, `s3:DeleteObject` and `s3:AbortMultipartUpload` on its objects.

## Build

```sh
cargo run --release                  # Rust 1.99+; on macOS also: xcode-select --install
scripts/bundle-macos.sh              # dist/Tung.zip, and replaces /Applications/Tung.app
INSTALL=0 scripts/bundle-macos.sh    # build only
UNIVERSAL=1 scripts/bundle-macos.sh  # include Intel Macs
scripts/release.sh                   # GitHub release of the Cargo.toml version, and the Homebrew cask
```

Installing closes the app if it is running, which cancels transfers. Saved buckets are kept.

Without a Developer ID certificate (`SIGN_ID`) and notarization, macOS blocks the app on other Macs
until the user allows it in System Settings > Privacy & Security.

Rune is pre-release and pinned to one commit in `Cargo.toml`. To update, change `rev` on both Rune lines
to the same newer commit, then run the tests: its API can change between commits.

## Shortcuts

| Keys | Action |
| --- | --- |
| Click, Cmd-click, Shift-click, Cmd-A | Select |
| Double click or Return | Open a folder, preview a file |
| Right click | Menu for the selection |
| Cmd-R, Cmd-F, Cmd-Backspace | Refresh, filter, delete |
| Shift-Cmd-B, Option-Cmd-I | Show or hide the sidebar, the details |

## Behaviour worth knowing

- **Sign-in** runs `gcloud auth login`, which also changes the active account of gcloud in the terminal.
  gcloud keeps the login; the app keeps access tokens in memory only.
- **AWS keys** are read when needed and kept in memory only.
- **Files holding a service account key** are refused for upload.
- **The bucket list** is saved in `~/Library/Application Support/bucket-gui/buckets.json` on macOS,
  `~/.config/bucket-gui` on Linux and `%APPDATA%\bucket-gui` on Windows. Keys saved there by version
  0.2 are removed at the first start.
- **CDN links** are the CDN address plus the object name, so the CDN must serve the bucket root at
  that address. The app does not check that a file is publicly reachable.
- **Replaced files** keep showing the old version on the CDN until its cache expires.
- **Nothing is replaced silently.** An existing object or local file is reported, with a Replace button.
- **Deleting** a folder or several files requires typing the bucket name. Files replaced after the
  dialog counted them are kept.
- **Transfers:** 4 at a time, resumable uploads in 8 MiB chunks, crc32c checked both ways (except
  downloads of `Content-Encoding: gzip` objects, which GCS decompresses).
- **S3 transfers:** files over 8 MiB go up in parts, which are removed when the upload fails or is
  cancelled. Quitting mid-upload can leave some behind; a lifecycle rule that aborts incomplete uploads
  cleans them up. Uploads are SHA-256 checked, downloads by size.
- **S3 compatible servers** are addressed as `endpoint/bucket/file`. Some don't support conditional
  requests; there the app checks for existing or changed files just before it writes or deletes.
- **On S3** the type of a file is guessed from its name, and names with a `.` or `..` folder can't be opened.
- **Listing** loads 500 rows at a time. Sorting and the filter box cover loaded rows only; Enter
  searches by name prefix on the server (case-sensitive).
- **Folders only** hides files at the current level and scans it to the end, so folders beyond the first
  500 rows show up. Each 1,000 entries is one request. It is remembered per folder until you quit.
- **Selecting an image** up to 10 MiB downloads it for the preview (PNG, JPEG, WebP, GIF).

## Develop

```sh
cargo test
cargo clippy --all-targets

# The S3 tests against a real server; they clean up after themselves:
S3_TEST_ENDPOINT=http://localhost:9000 S3_TEST_BUCKET=test S3_TEST_PROFILE=minio \
  cargo test --test s3 real_server

# Try it on sample data, without GCP; then open target/demo-setup.json in the app:
cargo run --example fake_gcs
STORAGE_EMULATOR_HOST=127.0.0.1:4443 BUCKET_GUI_CONFIG_DIR=target/demo cargo run

# Debug builds can render without a window, and replay input with --script:
target/debug/bucket-gui --realtime --at 3 --snap out.png --theme dark --size 1180x740
```

| File | Contents |
| --- | --- |
| `src/connections.rs` | Saved buckets, setup files, CDN links |
| `src/auth.rs` | Sign-in and tokens through gcloud |
| `src/storage.rs` | What the providers share |
| `src/gcs.rs` | Google Cloud Storage client |
| `src/s3.rs`, `src/aws.rs` | S3 client; AWS profiles and request signing |
| `src/transfer.rs` | Upload and download jobs, path mapping |
| `src/app.rs` | State and update logic |
| `src/task.rs` | What the logic asks for: background work, dialogs, clipboard |
| `src/ui.rs` | The Rune window, and running those tasks |
| `src/view.rs`, `src/icon.rs` | Rendering |
| `tests/support/` | In-memory GCS and S3 for the tests; the example uses the GCS one |

The app icon is `assets/app/icon.svg`; `icon.icns` is rendered from it.

Icons: [Lucide](https://lucide.dev) (ISC). Font: IBM Plex Sans Thai (OFL). Licences are in `assets/`.
