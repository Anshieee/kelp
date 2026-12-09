# Kelp tester preview

This is a **Local developer preview**, not a release. It is an unsigned debug
`.deb` for Linux x86-64. Treat it as untrusted software from a teammate, not as
a finished product.

## What you get

- `Kelp_0.1.0_amd64.deb`, 70,376,004 bytes, SHA-256
  `a8f0a695df6c1f4c570910e20ac187937708f0d35d4f140e4346e89e12cbec16`.
- The Kelp desktop shell built from the integrated `feat/linux-preview-product`
  branch at commit `59dfeb5`, with the `local-dev` feature.
- The guarded Local chat path. Hosted services are not part of this preview.
- The private setup/recovery shell is present only in bundled-runtime builds.
  This preview uses the `local-dev` fixture, so first launch goes to the app
  instead of the setup window.

## Test evidence

- Rust: 210 passed default, 210 with `local-dev`, 739 with
  `local-qualification,bundled-runtime` (ignored fixture tests excluded).
- Desktop: 283 Node tests passed and TypeScript checked clean.
- Python: the full suite had one failure, the documented preexisting SQLite
  migration fixture; no new failure.
- Installed-wheel Local health/stop passed against a disposable runtime copy.
- Installed-wheel Local lifecycle passed five consecutive times. Its first run
  failed once and did not reproduce; treat that as an open, low-confidence
  flake until someone captures a failing log.

## Prerequisites

- Linux x86-64 with a working graphical session.
- A Python 3.12 environment with Kelp's sidecar package and its dependencies
  installed. The handoff in `docs/LOCAL_LINUX_DEVELOPER_HANDOFF.md` shows how
  to build and install the wheel.
- A text model endpoint reachable from your machine. Use a disposable or
  synthetic key. Do not use production credentials.
- No real desktop automation, cloud account, or live customer data.

## Install

```bash
# Inspect first; the package is unsigned.
dpkg-deb --info Kelp_0.1.0_amd64.deb
sudo apt install ./Kelp_0.1.0_amd64.deb
```

`apt` resolves the Tauri/GTK/WebKit dependencies. If your distribution cannot
install it, stop and report the error instead of forcing it.

## Run

Use a fresh state directory and the interpreter from your Kelp wheel
environment:

```bash
export KELP_DESKTOP_BACKEND=local
export KELP_LOCAL_PYTHON=/absolute/path/to/venv/bin/python
export KELP_LOCAL_STATE_DIR=$HOME/.local/share/kelp-tester-preview
export KELP_LOCAL_PROVIDER_BASE_URL=http://127.0.0.1:9/v1
export KELP_LOCAL_PROVIDER_API_KEY=synthetic-tester-key
kelp-desktop
```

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
- This `.deb` is unsigned, debug, and not a production installer.
- Local admission in packaged bundled-runtime builds is unconfigured; this
  preview uses the explicit `local-dev` fixture.
- The setup screen is not part of this preview build.
- Update, rollback, and remembered setup are not implemented.
- The model provider is whatever endpoint you configure. Kelp does not ship one
  for this preview.
- No live pilot, hosted deployment, or real credentials are authorized.
- Approval status and its transcript block are two database commits; a snapshot
  reader can briefly see the new status with the old block. Streaming
  converges.

## Report back

Open an issue in `Anshieee/kelp` with:

- the Kelp version and the `.deb` SHA-256;
- your distribution and desktop (`uname -a`, `echo $XDG_CURRENT_DESKTOP`);
- what you did, what you expected, and what happened;
- the fixed error message, if any.

Do **not** paste API keys, bearer tokens, the issuer profile, raw environment
dumps, or private chat content. If you need to share state, describe the fixed
error code instead. KEL-36 tracks repeatability; general tester feedback can be
a separate issue.
