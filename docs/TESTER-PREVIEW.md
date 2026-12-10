# Kelp tester preview

This is a **Local developer preview**, not a release. It is an unsigned debug
AppImage for Linux x86-64. Treat it as untrusted software from a teammate, not
as a finished product.

## What you get

- `Kelp-x86_64.AppImage`, 173,398,520 bytes, SHA-256
  `cfaf28e16470f9b4188d2a36d30c12ab8a53e54ac3781ba564f3f91b2b13180e`.
- The Kelp desktop shell built from the integrated `feat/linux-preview-product`
  branch at commit `dd31f50`, with the `local-dev` feature.
- The guarded Local chat path. Hosted services are not part of this preview.
- The private setup/recovery shell is present only in bundled-runtime builds.
  This preview uses the `local-dev` fixture, so first launch goes to the app
  instead of the setup window.

## Test evidence

- Rust: 213 passed default, 213 with `local-dev`, 742 with
  `local-qualification,bundled-runtime` (ignored fixture tests excluded).
- Desktop: 283 Node tests passed and TypeScript checked clean.
- Python: the full suite had one failure, the documented preexisting SQLite
  migration fixture; no new failure.
- Installed-wheel Local health/stop passed against a disposable runtime copy.
- Installed-wheel Local lifecycle passed five consecutive times, then ten more.
  Its first run failed once and did not reproduce; treat that as an open,
  low-confidence flake until someone captures a failing log.
- Pet-window transparency: the old binary painted a 200x200 cream square
  (35,136 cream pixels). The fixed build leaves zero cream pixels over Sway's
  black background while preserving the 4,028 orb pixels.
- Private Sway GUI smoke: the same-source packaged binary streamed main and
  overlay and accepted a pet click; a second main-only run of the extracted
  AppImage inner binary with its bundled library environment streamed, clicked
  Stop, reopened history, and exited normally with the Python child reaped and
  its port closed.
- AppImage structural extraction and inner-binary preflight passed. On the
  pet-fix build, the `AppRun` wrapper was driven end to end: the harness discovered its Kelp
  child, verified the child descends from the wrapper, streamed, clicked Stop,
  reopened history, and observed wrapper exit 0 with the Python child reaped
  and its port closed.

- Final AppImage wrapper journey on `1d274359…c6fa`: four consecutive private
  Sway runs passed. The final run recorded wrapper PID 55, Kelp main PID 86,
  Python child 161, sidecar port 33959, wrapper exit 0, child reaped, port
  closed, and Stop plus history reopen in `main.json` (`journey-VrteSq`).

- Latest AppImage wrapper journey on `cfaf28e1…180e` passed: `main.json` ok, Stop and history recorded, wrapper exit 0, child reaped, port closed (`journey-JagpEp`).

## Prerequisites

- Linux x86-64 with a working graphical session.
- A Python 3.12 environment with Kelp's sidecar package and its dependencies
  installed. The handoff in `docs/LOCAL_LINUX_DEVELOPER_HANDOFF.md` shows how
  to build and install the wheel.
- A text model endpoint reachable from your machine. Use a disposable or
  synthetic key. Do not use production credentials.
- No real desktop automation, cloud account, or live customer data.

## Get the AppImage ready

There is nothing to install. Verify and make it executable:

```bash
sha256sum -c SHA256SUMS
chmod +x Kelp-x86_64.AppImage
```

If your system has no FUSE, run it with `APPIMAGE_EXTRACT_AND_RUN=1`.

## Run

Use a fresh state directory and the interpreter from your Kelp wheel
environment:

```bash
export KELP_DESKTOP_BACKEND=local
export KELP_LOCAL_PYTHON=/absolute/path/to/venv/bin/python
export KELP_LOCAL_STATE_DIR=$HOME/.local/share/kelp-tester-preview
export KELP_LOCAL_PROVIDER_BASE_URL=http://127.0.0.1:9/v1
export KELP_LOCAL_PROVIDER_API_KEY=synthetic-tester-key
./Kelp-x86_64.AppImage
```

`./kelp-tester-run.sh` does the same setup and launches the AppImage beside it.

The provider URL above is a deliberate dead endpoint. Replace it only with an
endpoint you control. The app must refuse rather than fall back to Hosted when
the Local configuration is wrong.

## What to try

1. Launch with a valid Local configuration.
2. Send one short message and watch the reply stream.
3. Press Stop while it is streaming.
4. Reopen the conversation from history.
5. Close the window normally and confirm the app exits.
6. Repeat once with a missing or wrong `KELP_LOCAL_PYTHON`; it must refuse with
   a fixed message and must not open a Hosted sign-in.

## Known issues

- Qualification passed for **one** artifact once. Repeatability is not
  established; KEL-36 is open.
- This AppImage is unsigned, debug, and not a production release.
- This preview uses the explicit `local-dev` fixture. The bundled setup path's
  user-key admission and provider-key controls are present in the branch but
  are not exercised by this preview.
- The setup screen is not part of this preview build.
- Update, rollback, and remembered setup are not implemented.
- The model provider is whatever endpoint you configure. Kelp does not ship one
  for this preview.
- No live pilot, hosted deployment, or real credentials are authorized.
- Approval status and its transcript block are two database commits; a snapshot
  reader can briefly see the new status with the old block. Streaming
  converges.
- One installed-wheel Local lifecycle test failed once without a retained log,
  then passed five consecutive times.

## Report back

Open an issue in `Anshieee/kelp` with:

- the Kelp version and the AppImage SHA-256;
- your distribution and desktop (`uname -a`, `echo $XDG_CURRENT_DESKTOP`);
- what you did, what you expected, and what happened;
- the fixed error message, if any.

Do **not** paste API keys, bearer tokens, the issuer profile, raw environment
dumps, or private chat content. If you need to share state, describe the fixed
error code instead. KEL-36 tracks repeatability; general tester feedback can be
a separate issue.
