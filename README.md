# Tung

Desktop app for browsing and managing Google Cloud Storage buckets, written in Rust with
[Rune](https://github.com/anomalyco/rune). People sign in with their Google account through the gcloud CLI. Each
bucket can have a CDN address.

## Give someone access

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

Setup files hold bucket names and CDN addresses only, no credentials.

## Build

```sh
cargo run --release                  # Rust 1.99+; on macOS also: xcode-select --install
scripts/bundle-macos.sh              # dist/Tung.zip, and replaces /Applications/Tung.app
INSTALL=0 scripts/bundle-macos.sh    # build only
UNIVERSAL=1 scripts/bundle-macos.sh  # include Intel Macs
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
- **Listing** loads 500 rows at a time. Sorting and the filter box cover loaded rows only; Enter
  searches by name prefix on the server (case-sensitive).
- **Folders only** hides files at the current level and scans it to the end, so folders beyond the first
  500 rows show up. Each 1,000 entries is one request. It is remembered per folder until you quit.
- **Selecting an image** up to 10 MiB downloads it for the preview (PNG, JPEG, WebP, GIF).

## Develop

```sh
cargo test
cargo clippy --all-targets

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
| `src/gcs.rs` | JSON API client |
| `src/transfer.rs` | Upload and download jobs, path mapping |
| `src/app.rs` | State and update logic |
| `src/task.rs` | What the logic asks for: background work, dialogs, clipboard |
| `src/ui.rs` | The Rune window, and running those tasks |
| `src/view.rs`, `src/icon.rs` | Rendering |
| `tests/support/fake_gcs.rs` | In-memory GCS used by the tests and the example |

The app icon is `assets/app/icon.svg`; `icon.icns` is rendered from it.

Icons: [Lucide](https://lucide.dev) (ISC). Font: IBM Plex Sans Thai (OFL). Licences are in `assets/`.
