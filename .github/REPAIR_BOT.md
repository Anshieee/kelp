# Repair bot moved

The Aider-based, write-capable repair bot has been removed. There is no
`OPENROUTER_API_KEY`, no model call, and no automatic commit or push.

The `repair bot` workflow is now manual, read-only, and credential-free. A
maintainer prepares a candidate branch whose head is one direct child of an
open pull request's exact head commit; the workflow validates the two immutable
Git trees and uploads a patch artifact plus JSON metadata. A human reviews the
patch, verifies its hashes, and applies it to the pinned base by hand.

See [`docs/CI_REPAIR.md`](../docs/CI_REPAIR.md) for the current trigger,
permissions, validator policy, promotion steps, and trust limits.
