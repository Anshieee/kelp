# Remembered Local setup on Linux

This applies to the opt-in Linux x86-64 `bundled-runtime` build, using the
[Debian resource layout and manifest pin](./LINUX_BUNDLED_RUNTIME_DISCOVERY.md).
It does not change the default Hosted build or the `local-dev` fixture.

## Startup and recovery

1. Kelp verifies its packaged Python runtime before starting a desktop
   backend. With no saved choice, the setup window offers **Set up Local**,
   **Continue with Hosted**, and **Quit**.
2. For Local, Rust uses the verified interpreter and the application data
   directory. The existing private-channel readiness handshake must succeed,
   and Rust then checks the loopback HTTP guard. It remembers the Local
   choice only after both checks succeed. Verification alone does not prove
   that Python started or that a model is available.
3. At the next launch, Kelp verifies the package again and checks that the
   saved manifest pin matches the compiled pin before opening the Local
   database. A mismatch, unreadable marker, or unsupported schema does not
   reset the data. This version has no automatic migration or rollback.
4. **Retry** runs the checks again. A failed Local attempt keeps the choice
   in memory for a retry, not in the saved marker. **Use Hosted for this
   launch** is a separate action when the package verifies and the Local
   setup state permits it. It does not write or clear a remembered choice.
   If the package cannot be verified, recovery offers Retry and Quit only;
   it does not open chat or start Hosted.

The nonsecret versioned marker, `local-setup.json`, contains only the
selected backend, the state format and data schema versions, and the pinned
manifest digest. It does not store a Python path, account credentials, a
provider URL, or per-launch tokens. The setup lock prevents cooperating
instances from launching or writing the Local state concurrently. The
lock file can exist before the preference has been saved; its presence does
not mean Local was started. If the config directory cannot be opened for a
reason other than lock contention, explicitly choosing Hosted can proceed
without the Local lock because it does not use or change Local state. A
private directory, atomic file replacement and `fsync` protect against
partial writes, not a process running as the same user.

## Current limits

The packaged build has no approved model-access configuration yet. Selecting
Local reports that model access is unavailable and saves nothing. Guarded
startup with a synthetic loopback provider is an internal test path, not a
setting users can enable. The setup screen does not ask for an API key.
Full account sign-in and Kelp-managed model access remain separate
requirements before sharing a private preview.

`--check-bundled-runtime` is still a headless diagnostic. A broken or missing
runtime returns exit `2` with the fixed verification message and no window.
Ordinary startup instead opens the dedicated recovery screen; neither path
silently changes backend.

The established package scope is an unsigned `.deb` extracted to a
disposable location. This does not establish successful installation,
update, publishing, signing, AppImage support, or a Linux distribution
baseline.
