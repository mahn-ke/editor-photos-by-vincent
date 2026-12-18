# editor.photos.by.vincent.mahn.ke

Shows your [Immich](https://photos.by.vincent.mahn.ke) photo timeline at
[editor.photos.by.vincent.mahn.ke](https://editor.photos.by.vincent.mahn.ke): the same
date-grouped, justified grid as Immich's **Photos** page, without the search bar. Tap a
photo to open it full-screen; swipe or use ←/→ to browse, swipe down or press Esc to close.

## How sign-in works

There is no token to set up. The app signs you in through Immich's own OAuth flow, which
uses the Keycloak at sso.by.vincent.mahn.ke:

1. `/auth/login` asks Immich (`POST /api/oauth/authorize`) for the Keycloak sign-in URL,
   with its own `state` and PKCE challenge, and sends the browser there.
2. Keycloak redirects back to `/auth/callback`. The app hands the callback URL, `state`
   and PKCE verifier to Immich (`POST /api/oauth/callback`). Immich exchanges the code
   with its own client secret and returns a normal Immich session for your user.
3. The Immich session token stays on the server, encrypted with a key derived from your
   session cookie, so the database alone holds no usable tokens. The browser only gets an
   opaque, `HttpOnly` cookie. The session shows up in Immich under
   **Account settings → Authorized devices**.

Every API and image request is proxied with that token, because Immich does not allow
cross-origin calls. Only the columns the grid needs are passed on: no location, owner
or people data. **Sign out** ends both the app session and the Immich session; the
Keycloak session stays, so signing in again takes one click.

The timeline shows your own assets with Immich's timeline visibility (no archive, trash
or partner photos), with stacks collapsed. Videos show their preview with a play badge
but don't play.

Keycloak only accepts the callback because `https://editor.photos.by.vincent.mahn.ke/auth/callback`
is listed in the `photos` client's `valid_redirect_urls` in
[mahn-ke/repos](https://github.com/mahn-ke/repos/blob/main/infrastructure/services.tf).

## Editor

Open a photo and press **Edit** (or go to `/edit/<asset id>`). The editor follows Google
Photos' layout:

- **Suggestions**: Enhance, Dynamic, Warm, Cool, plus the suggestions prepared for this photo
- **Crop**: aspect presets, a rotation ruler below the photo (drag = 1°, Shift+drag, Shift+←/→
  or the mouse wheel = 0.1°, double-click the value to type an angle), corner handles that
  refit the frame after you let go, 90° rotate and Reset
- **Tools**: Sky (seven looks), Color focus, Portrait light (only with faces) and Blur
  (tap the photo to choose what stays sharp), from masks computed on the server
- **Adjust**: the same 14 sliders as Google Photos
- **Filters**: our own looks plus the looks learned from your Google Photos edits

**Save** renders the original at full resolution on the server, uploads the result as a new
Immich asset, stacks it on top of the original (so it is the version shown) and appends the
settings to the original's metadata (`editor-photos`). Every save is a new version;
**Versions** lets you show any of them or discard one or all (discarded versions go to
Immich's trash). Leaving with unsaved changes asks "Discard changes?". **Save & replace original** saves the edit as the photo itself: the original leaves
the stack and goes to Immich's trash (30 days), and the edit history moves to the new photo.

**Apply** on a suggestion card works per subject: the original stays (with the edit in its
metadata), the edit is stacked on top of it as the primary, and every other photo of the same
subject goes to Immich's trash (deleted after 30 days) — after a dialog that shows them all:
the edited photo (green ✓), the photos to trash (red ✕, stacks member by member, including a RAW
twin of the original) and the new edit (white +). The subject is the user's photos taken within
3 hours of it (and other open suggestions) with a very close CLIP embedding. The background job
works it out after a batch of uploads settles; a suggestion is only shown once its subject is
known, so the dialog opens instantly.

Photos that get no suggestion (no edit improves them, or they show a screen) are offered for
deletion instead, as one **Delete N photos** card next to the edit suggestions. Its **Apply** opens
the same dialog with all of them marked red with ✕; tap a photo to keep it. The rest go to Immich's
trash (with a RAW twin stacked under them). **Keep all** and photos you untick are not offered again;
photos you edit, trash elsewhere or trash through another suggestion drop out. Screenshots, videos and
edits are never offered.

A suggestion's **Dismiss** opens the same kind of dialog: every photo the suggestion is based on (its
photo, a RAW it keeps and the other photos of its subject), all marked red. **Trash all & dismiss**
moves them to Immich's trash and deletes the suggestion; tap photos to keep one or more and trash only
the rest; **Keep all & dismiss** trashes nothing. Either way the suggestion is gone and the learner
takes it as a "no". Other suggestions of trashed photos go with them.

When you delete a photo (or move it to the trash) outside the app, its suggestions are removed and count
as dismissed, so the learner takes the same "no" from it as from **Dismiss**. Photos trashed because a
suggestion of their subject was applied don't count as a dismissal. The check runs with every poll
(while no save is running) and right before a notification goes out.

With `RAW_EDITS=1` edits render from a Pixel photo's RAW twin when its camera look can be matched,
taking the camera JPEG's fine detail (the phone's burst merge and deblur, which the DNG lacks), and
Apply keeps the RAW as the original (with the edit history and the fitted look) with the camera
JPEG stacked under it as its detail source. Off by default — see [docs/raw.md](docs/raw.md).

## Suggestions and background work

At sign-in the app creates a limited Immich API key (stored encrypted) and, on HTTPS, an
Immich workflow that calls `/hooks/immich/<user>` for every upload; a 15-minute poll covers
everything else (and is the only trigger on localhost). For each new photo the background
job tries your learned looks, Enhance/Dynamic and Straighten, keeps only candidates that a
CLIP-based grader (LAION aesthetic head + "good vs. bad photo" prompts, with guards against
clipping and oversaturation) says improve the photo, and ranks them with a per-user learner
that adapts to what you apply, tweak, dismiss or ignore. The timeline greets you with "Based
on your uploads in the last …, here are some edits". Pixel RAW+JPEG pairs are stacked with
the JPEG shown. The menu can unstack them or stop all background work. See
`docs/learned-edits.md` and `docs/raw.md`.

Models (≈330 MB, all permissively licensed, pinned by sha256) are downloaded into
`MODEL_DIR` on first use.

## Notifications

Uploads are processed as they arrive, but the push notification waits: it goes out 24 hours after
the first new suggestion (or cleanup photo) was processed, once no batch is being worked through (no
new-asset or suggestion jobs left, subjects prepared), and covers everything that came in since. For
example, uploads at 1 PM, 3 PM, 5 PM and 7 PM that give 1, 1, 0 and 2 suggestions lead to one
notification at about 1 PM the next day (checked with every 15-minute poll). It is sent through Gotify at
[notifications.by.vincent.mahn.ke](https://notifications.by.vincent.mahn.ke): "X new photo suggestions -
Tap to open and review!", where X counts the new cards that are still open (one per subject, plus one for
the cleanup card when it has new photos). Tapping it opens the app. Each suggestion is announced once; a
failed send is retried after the next poll. Suggestions prepared from the web app's own "prepare" button
are not announced.

Set up: create an application (e.g. "editor.photos") in Gotify and store its token as the repository
secret `GOTIFY_TOKEN`; the deploy passes it to the container. Without it notifications are off. All
users' notifications go to that one application.

## Mobile API (for the Immich app fork)

The app derives this server from its Immich URL (`editor.` + host) and authenticates with its own
Immich token (`Authorization: Bearer`, validated against Immich): `GET /api/mobile/info`,
`GET /api/mobile/suggestions`, `GET /api/mobile/suggestions/:id/(before|after)`,
`POST /api/mobile/suggestions/:id/feedback` (`applied` / `tweaked` / `dismissed`),
`GET /api/mobile/assets/:id/masks` and `…/masks/:kind.png`.

## Storage

- `DATA_DIR` (`/app/data`, backed up): sessions, encrypted background API keys, learner state and
  feedback, suggestions and their previews, `master.key`.
- `CACHE_DIR` (`/app/cache`, anonymous volume, not backed up): the ML models and the mask and
  RAW caches; all of it is re-created on demand.

## Configuration

| Variable | Default |
|---|---|
| `APP_BASE_URL` | `https://editor.photos.by.vincent.mahn.ke` |
| `IMMICH_BASE_URL` | `https://photos.by.vincent.mahn.ke` |
| `DATA_DIR` | `./data` (session database) |
| `PORT` | `3000` |
| `CACHE_DIR` | `$DATA_DIR` |
| `MODEL_DIR` | `$CACHE_DIR/models` |
| `APP_SECRET` | key for the stored API keys (default: generated `data/master.key`) |
| `GOTIFY_URL` | `https://notifications.by.vincent.mahn.ke` |
| `GOTIFY_TOKEN` | Gotify application token for push notifications (empty: off) |

## Development

The server is Rust (`app/rust/`); the browser code (`app/public/`, including the editor's pixel
pipeline in `public/edit/`) is plain JavaScript served as is. The server was a Node/Express app
until commit `f94bfff`; the Rust port keeps its environment variables, data directory layout,
SQLite schemas, cookies, routes and JSON, so existing data volumes keep working.

- `rust/crates/ep-math`: the pixel pipeline of `public/edit/*.js` (pipeline, geometry, recipe,
  filters, tools, auto, horizon), bit-exact with V8, so a save renders what the browser previewed
- `rust/crates/ep-raw`: RAW development (`dcraw_emu`, `exiftool`) and the camera-look baseline
- `rust/crates/ep-ml`: CLIP grader and Tools masks through ONNX Runtime
- `rust/src/`: the server (axum, rusqlite, reqwest); saved JPEGs are encoded at quality 92, 4:4:4,
  with an sRGB profile and the EXIF fields Make, Model, Software and the dates

From `app/rust/`:

```sh
cargo build --release
cargo test --workspace     # unit tests (no network, no models)
DATA_DIR=../data PORT=3024 APP_BASE_URL=http://localhost:3024 target/release/editor-photos   # against the real Immich
```

The SSO client allows `http://localhost:3024/auth/callback`. `docker build -t editor-photos app` builds the
production image (it runs all tests in its `test` stage; Node is only used there, for the browser
code's tests).

Browser code tests and the end-to-end tests (Playwright, attached to a dedicated Chrome profile you
sign in to once), from `app/`:

```sh
npm ci
npm test              # unit tests of public/edit/*.js
npm run e2e:browser   # starts Chrome; sign in to Google Photos and to the editor there
npm run e2e           # editor round trip + comparison with Google Photos' edits
```

### Scenario tests against the JS goldens

`app/rust/parity/` holds the scenarios of the former JS test suite as black-box HTTP tests: the
server runs against a fake Immich (`parity/fake-immich.js`, a test-only fixture) and every scenario's
responses (status, content type, caching, cookies, redirects, JSON shape, HTML) and Immich calls are
compared with the goldens recorded from the JS server (`parity/golden/js-f94bfff.json`), as are the
saved renders (PSNR, CIEDE2000, EXIF, ICC), the masks and the suggestion outcomes (`parity/golden/`).

```sh
cd app && npm ci && cd rust && cargo build --release
PARITY_MODEL_DIR=/path/to/models cargo test --release --test parity -- --ignored   # or: npm run parity (in app/)
```

To record new goldens from the JS server, check out `f94bfff` elsewhere, `npm ci` in its `app/`, and
run `node rust/parity/run.mjs --server js --js-app <checkout>/app --record`.

## Verifying a backup

`scripts/verify-backup.sh` checks a restored copy of the `data` volume against the Rust server. It
works on a copy and never touches the source. It prints only PASS/FAIL lines and counts, never
row contents, tokens or keys.

Backups are restic snapshots in `$RESTIC_ROOT/editor-photos`, one per named volume. The path of
this one is `/data`, the compose volume `data`, which Docker names `editor-photos_data`
(see `autogenerated-backup.yml` and `autogenerated-restore.yml`). Restore one to a directory, or
point the script at a volume the restore workflow filled:

```sh
restic -r "$RESTIC_ROOT/editor-photos" restore latest --path /data --target ./restore
scripts/verify-backup.sh ./restore/data --models /path/to/models
scripts/verify-backup.sh --volume editor-photos_data --image editor-photos   # or from a volume, with the image (docker build -t editor-photos app)
```

It checks:

1. Files: `sessions.sqlite`, and either `master.key` (length only) or `APP_SECRET` from your shell.
   The suggestion previews are counted. With `--models` or `MODEL_DIR`, the five ONNX models are
   checked for presence and size only.
2. SQLite:
   - `PRAGMA integrity_check` for every database file.
   - Every table and column the server expects.
   - A row count per table.
3. The server's own view, through `editor-photos verify-data`:
   - every background API key decrypts with the master key
   - session rows are well-formed (their tokens stay encrypted, because the key is in the
     browser's cookie)
   - learner states, recipes, scores, subjects and embeddings parse as JSON
   - every open suggestion has its preview files
4. The Rust server, started on the copy:
   - `/healthz`, `/signed-out`, the static files, and the sign-in redirect
   - a 401 from the API without a session
   - the refusal of a cross-origin POST

   Immich defaults to an unreachable address (`--immich` overrides it), so restored background
   keys cannot change anything. `GOTIFY_TOKEN` is unset.
5. `integrity_check` again, after the server has run on the copy.
