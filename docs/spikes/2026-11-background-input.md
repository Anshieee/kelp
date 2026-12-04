# Linux background-input findings: what the Phase 0 spikes support

**Date:** 2026-11-28. **Type:** documentation note, no code changes. Nothing
here is a shipped product capability.

## Scope

This note records what the saved Phase 0 background-input spike observations
and their follow-ups actually support. It separates three evidence strands:

1. saved synthetic-widget trials on the user's MangoWC desktop (tier 1);
2. a later disposable synthetic MangoWC visibility witness across map/unmap;
3. a nested headless sway virtual-device isolation run (tier 2).

It then states what remains unproven: real-app background input, per-window
capture of hidden, occluded and real-app windows, GNOME/KDE and broader
wlroots coverage, and macOS/Windows.
This is Phase 0 evidence for the [Product Brief §12][brief-12] validation and
[ADR 0004][adr4]; it does not satisfy the full Phase 0 exit criteria and makes
no Phase 1/2 product claim.

## The property being checked

Kelp must drive an unfocused window without changing the user's pointer,
keyboard focus, active window, z-order, workspace or clipboard, and read the
result back through the same API ([brief §12][brief-12], [ADR 0004][adr4]).
Tier 1 acts on the target window through the accessibility API; tier 2 is a
separate workspace with its own input seat. The design rule is that Kelp must
not inject into the user's seat or raise or focus a window on that desktop.

A target window may be unfocused and still be **visible** (for example tiled
over the rest of the workspace); hidden and occluded are different states. The
spike must therefore check visibility and layout as well as focus, from before
map through unmap, not only at sample points.

## Evidence 1: saved synthetic-widget trials (tier 1)

The final saved runs used MangoWC 0.18.6 (wlroots), GTK 3.24.52 and GTK
4.24.1, and at-spi2-core 2.62.1. In these runs, a runtime window rule
opened each synthetic test window (button, entry, check box) silently on hidden
tag 9. User state was read with `mmsg` (cursor, focused
client, client list, active tags) and `wl-paste` (clipboard and primary
selection, as hashes only); an input watch ran for every trial. No
`grab_focus` and no virtual input on the user's seat were used.

The table covers the 15 final ruled trials per toolkit, not the earlier
unruled launch. Results are from the owner's saved observations; the
harness and per-trial records are not included in this repository.

| Check | GTK 3 | GTK 4 |
| --- | --- | --- |
| Sampled host snapshots differed before vs after a trial | 0 of 15 | 0 of 15 |
| Test window activation recorded | none | none |
| Button click landed (ground truth) | 15/15 | 15/15 |
| Entry text set, ground truth + AT-SPI read-back | 15/15 | 15/15 |
| Check box toggled | 15/15 | 0/15: GTK 4 check box exposes no AT-SPI action |
| Click call time, median | 0.2 ms | 0.4 ms |
| Sampled final user state vs start | identical | identical |

Limits. The counts cover hidden (inactive-tag) synthetic trials only. They do
not test a visible or unfocused-but-visible target, and they do not establish
layout, z-order, clipboard or window-state preservation for one. The saved
observations contain no positive control showing that the clipboard read, the
input watch or the activation record (and its classifier) would have registered
a change, so the zero deltas do not establish clipboard, focus, activation or
window-state integrity. They are point-in-time boundary samples, not a
whole-lifecycle record.

The first launch without the window rule opened the window focused on the active
tag and briefly took focus from the previously focused app for about half a
second. The owner saw a tiled spike widget on the live desktop. The saved
evidence cannot identify which launch that was: the saved setup and sample
records place the window on tag 9, unfocused and not visible at those points,
which does not prove the window never appeared between them. The final runs
showed no sampled host-state delta at the boundaries and no recorded activation,
but that is point-in-time evidence, not whole-lifecycle invisibility.

Real apps. Only the accessibility-bus agents were present at the time; the
real third-party apps on the machine exposed no accessibility tree unless
accessibility is enabled, and enabling it would alter the user's apps, so it
was not tested. Real-app background input is therefore not demonstrated.

## Evidence 2: disposable synthetic MangoWC witness across map/unmap

A follow-up ran in a disposable, headless MangoWC 0.18.6 session: one
1280×720 output, a fresh mode-0700 runtime directory, private home/config paths,
and no inherited display, IPC or D-Bus addresses. Synthetic GTK 3 and GTK 4
targets plus a focused witness were used. No AT-SPI actions, input injection,
screenshots or host sockets were involved. Details are in the separate
[visibility follow-up][mango-vis].

Observed (each toolkit, three launch cases):

| Launch case | Tag | Visible | Took focus | Witness width |
| --- | --- | --- | --- | --- |
| Normal, no special rule | 1 (active) | Yes | Yes | 576 px |
| `is_open_silent:1` | 1 (active) | Yes | No | 576 px |
| `is_open_silent:1` | 9 (inactive) | No | No | 1280 px |

In the two tiled cases the target occupied 704×720 and the witness shrank to
576×720. In both silent cases, the witness kept focus. The compositor's
client list showed the targets gone after teardown. This reproduces
the mechanism — a window can stay unfocused and still tile on a visible tag —
consistent with MangoWC's separation of placement and focus (`isopensilent`
suppresses initial focus and automatic tag switching but does not hide a client
on an already-visible tag; IPC `is_visible` follows the compositor flag, not
keyboard focus).

Limits. This is a reproduction of the mechanism, not identification of the
launch the owner saw. IPC notifications can coalesce and are not rendered
frames; `is_visible` is a compositor flag, not pixel or z-order evidence. The
test did not use real apps, the two-monitor live configuration, GNOME/KDE or
macOS/Windows. The follow-up's procedure calls for checking private clients
and sockets after shutdown; it does not report cleanup under `SIGKILL`
or other interruptions.

This note does not verify per-window capture of a hidden, occluded or real-app
window; the window-scoped capture path remains untested.

## Evidence 3: nested sway virtual-device isolation (tier 2)

sway ran nested and headless (`WLR_BACKENDS=headless`,
`WLR_LIBINPUT_NO_DEVICES=1`, Xwayland off) on its own socket. Input came from
a small persistent client that created one virtual pointer and one virtual
keyboard on the nested socket only and refused the user's socket.

The table summarizes the owner's saved observations over 10 rounds per
tested configuration. The harness and per-round records are not included in
this repository.

| Check | GTK 3 | GTK 4 (cairo on pixman) | GTK 4 (default Vulkan on gles2) |
| --- | --- | --- | --- |
| Click / type / toggle landed | 10/10/10 | 10/10/10 | 10/10/10 |
| Entry length exactly what was typed (no stray keys) | 10/10 | 10/10 | 10/10 |
| Approx. per round (3 clicks, 13 keys) | 338 ms | 342 ms | 342 ms |
| Nested screen capture | 11.8 ms | 13.8 ms | 14.3 ms |
| Host user input during run | 4 key events | none | 3036 pointer, 10 key |
| Host state diff, sampled boundaries | focus + tag switch | none | cursor, focus, tags, clipboard |

Host diffs appeared only in runs where the owner was actively using the machine
(a tag switch, moving to another app, a copy); the run with no owner activity
showed no diff. The nested devices exist only on the nested socket, so they have
no path to the user's seat, but the busy runs alone cannot prove that. In the
GTK 3 run with four owner key events, the nested entry held exactly the
characters typed by the harness, so none of the owner's keys reached the
harness's seat.

Failures found: a transient one-command virtual device (`wlrctl`) delivered
nothing in three rounds, so the seat needs a persistent device that stays
alive. GTK 4 with its default Vulkan renderer segfaulted when nested sway used
the software (`pixman`) renderer; it worked with `GSK_RENDERER=cairo` on
pixman, and with the default Vulkan renderer when nested sway used the
GPU-backed `WLR_RENDERER=gles2`. The nested-seat results cover only the three
configurations shown, not GTK 4 with its default renderer on a pixman nested
compositor.

## What the saved observations support and what they leave open

Observed (for the synthetic setups described, on this hardware):

- Tier 1 AT-SPI button presses and entry set/read-back on synthetic GTK 3 and
  GTK 4 controls, and check-box toggles on GTK 3 only; the GTK 4 check box
  exposed no AT-SPI action. All trials ran on hidden tag 9. The saved trials
  show no sampled host-state delta at trial boundaries, but they have no
  positive control and do not establish clipboard, focus, activation or
  window-state integrity.
- A window can be unfocused yet visible (tiled), so a focus-only check is
  insufficient. Hidden-tag placement kept the tested target out of the visible
  layout at the sampled boundaries; the compositor flag is not pixel or z-order
  evidence.
- Tier 2 nested isolation with a persistent virtual seat worked in the three
  tested configurations, at roughly 0.3 s per small round.
- Nested virtual devices were isolated to the nested socket in the tested runs.

Not proven / open (Phase 0 exit criteria still open, [brief §17][brief-17]):

- Real-app background input through tier 1 (only synthetic GTK windows were
  driven).
- GNOME and KDE paths, and wlroots coverage beyond the tested MangoWC/sway
  setup; the permission flow on each compositor is unrecorded.
- Per-window capture of a hidden, occluded or real-app window; window-scoped
  capture is untested by this note.
- Layout, z-order, clipboard and window-state preservation for a visible
  unfocused target; the tier-1 trials covered hidden tag 9 only.
- Positive controls for the tier-1 clipboard reader, input watch and
  activation record. Their absence limits the hidden-target zero-delta claims.
- Whole-lifecycle invisibility of a live launch; the saved samples cannot
  identify the launch the owner saw.
- macOS (all Macs) and Windows: deferred to a future platform milestone, not
  proven or waived here ([brief §12][brief-12], [ADR 0004][adr4]).

No change to the rule against raising or focusing a user's window, and no
product behavior, follows from this note.

## References

- [Product Brief §12, platform permissions risk][brief-12]
- [Product Brief §17, Phase 0 exit criteria][brief-17]
- [ADR 0004, desktop companion][adr4]
- [MangoWC visibility follow-up][mango-vis]

[brief-12]: ../PRODUCT_BRIEF.md#12-platform-permissions-risk
[brief-17]: ../PRODUCT_BRIEF.md#17-phase-0-exit-criteria-and-open-questions
[adr4]: ../adr/0004-desktop-companion.md
[mango-vis]: ./2026-11-mango-window-visibility.md
