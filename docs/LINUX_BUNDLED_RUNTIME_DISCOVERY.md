# Linux bundled runtime discovery — developer verification

This is an opt-in packaging and verification slice, not the Linux preview.
It adds no runtime Python launch, remembered setup, account sign-in, model
access, signed installer, or public release. The default Hosted build and
the synthetic `local-dev` build keep their existing behavior. An x86-64
Linux build with `bundled-runtime` verifies its bundled files automatically,
before Tauri creates a window. It does not select Local.

## Release input versus the embedded pin

`desktop/tools/stage_linux_runtime.py` takes an already assembled, trusted,
symlink-free Linux x86-64 CPython and installed-wheel tree. The script copies
the tree to `bundle-stage/brain/linux-x86_64`, emits a deterministic
`runtime-manifest.json`, and prints the SHA-256 of its exact bytes. It does
not fetch Python, resolve wheels, or authenticate the sources of its inputs.
Production input and distribution signatures remain separate requirements.
Staging requires a Linux filesystem that supports atomic no-replace
publication. It refuses an existing destination instead of updating it
in place.

The manifest records the relative path, size, permissions, and SHA-256 for
each runtime file, including CPython and the transitive Python dependencies.
`desktop/src-tauri/build.rs` requires the expected manifest digest at build
time and embeds it in the app. The app does not read a runtime-supplied
digest or interpreter path. It checks the manifest against the embedded
pin **before** it parses the manifest; editing both a runtime file and its
manifest cannot make a modified package pass. The verifier rejects malformed
manifests, missing or extra files, changed bytes or modes, and symlinks or
special files in the runtime tree.

The package must still protect the verified tree against later writes.
Verification is not OS confinement or protection against a concurrent
writer changing a file after verification. Once actual Local launch is added,
it must keep the verified path private to Rust and account for that boundary.

## Reproduce the internal build

Run from the repository root with Linux x86-64 Tauri build dependencies and
the desktop Node and Cargo dependencies available. Use a trusted disposable
assembled runtime and a fresh staging directory. These are developer
commands; eventual testers will not run them.

```bash
set -euo pipefail
root=$PWD
stage="$root/desktop/src-tauri/bundle-stage"
pin=$(python3 desktop/tools/stage_linux_runtime.py \
  --source "$ASSEMBLED_LINUX_RUNTIME" --output "$stage")

(
  cd desktop
  npm run build
  cd src-tauri
  KELP_BUNDLED_RUNTIME_MANIFEST_SHA256="$pin" \
    cargo build --locked --offline --features bundled-runtime
)
(
  cd desktop
  CARGO_NET_OFFLINE=true ./node_modules/.bin/tauri bundle \
    --debug --bundles deb --features bundled-runtime --no-sign \
    --no-binary-patching --ci --config src-tauri/tauri.bundle.linux.json
)
```

Do not combine `bundled-runtime` and `local-dev`: the build refuses that
combination. The resource overlay applies only to packaging, not default
Cargo tests or Hosted bundles. `--no-binary-patching` lets the proof compare
the executable in the archive to the exact executable Cargo produced.

## Verify an extracted bundle

Extract the `.deb` into a disposable directory (do not install it). A valid
artifact has `usr/bin/kelp-desktop` and resources at
`usr/lib/Kelp/brain/linux-x86_64/`. Tauri resolves that installed/extracted
layout from the app’s executable location. This slice does not use `APPDIR`
to select an alternative tree; AppImage is a separate verification gate.

Within a displayless, loopback-only disposable namespace, launch the
extracted executable with `--check-bundled-runtime` as its only argument.
If combined with another argument, it exits `2` without starting the app.
This diagnostic exits
after the same verification ordinary startup runs, without creating windows,
starting Python, or selecting a backend. It prints
`kelp desktop: bundled runtime verified` on success. If the bundle cannot be
verified, both the diagnostic and ordinary startup exit `2` before any
window or Hosted fallback. A successfully verified ordinary startup then
follows the existing backend selection (Hosted by default in this slice).

Release still needs trusted reproducible inputs, a supported distro baseline,
AppImage and installed `.deb` coverage, signed distribution/update, and
real model access for invited testers. Remember the Local choice only after
a later setup flow completes a genuine guarded Local start.
