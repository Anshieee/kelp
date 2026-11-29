# CI repair: validated patch artifact, manual promotion

The `repair bot` workflow in `.github/workflows/repair-bot.yml` validates a
human-prepared candidate commit and uploads a patch artifact. It is manual-only
and read-only. There is no model call, no provider key, and no automatic GitHub
write.

## Why this shape

The previous design ran Aider on a pull request checkout and then committed
and pushed the result with a `contents: write` token. A prompt asked the model
not to touch CI or secrets, but a prompt is not an enforcement point. The
workflow also had to trust a mutable worktree, index, `git status`, and
`.git/info/exclude` written by the same process that produced the changes.

This design removes the model and the write path entirely. A maintainer
prepares the candidate by hand:

1. Start from the exact head commit of the open pull request.
2. Make one commit on a branch in this repository.
3. Keep that commit's only parent as the pull request head.
4. Dispatch the workflow with the pull request number, that exact head SHA,
   and the candidate branch name.

The workflow validates immutable Git trees, not a worktree. The candidate is
never checked out, imported, or executed.

## Trigger, permissions, and credentials

* Trigger: `workflow_dispatch` only. No `workflow_run`, schedule, or automatic
  retry. Dispatch from the default branch; the run refuses any other ref so the
  validator always comes from the reviewed default-branch revision.
* Inputs: `pr_number`, `expected_head_sha` (required, full 40 characters), and
  `candidate_ref` (required branch in the same repository).
* Permissions: `contents: read` and `pull-requests: read`. Nothing is `write`.
* Runs on `ubuntu-24.04`. `actions/checkout` is pinned to the verified `v7`
  commit `3d3c42e5aac5ba805825da76410c181273ba90b1` and
  `actions/upload-artifact` to the verified `v4` commit
  `ea165f8d65b6e75b540449e92b4886f43607fa02`. Bump pins deliberately.
* The single checkout uses `ref: github.workflow_sha` with
  `persist-credentials: false`. It provides the trusted validator from the
  reviewed workflow revision, not from the candidate. A following step requires
  a valid 40-hex `github.workflow_sha` and `git rev-parse HEAD` equality before
  anything is fetched or validated.
* Only the resolution step receives the read-only `GITHUB_TOKEN`. The fetch
  step uses an unauthenticated HTTPS fetch, and the validation step sets
  `GITHUB_TOKEN` and `GH_TOKEN` to empty strings.
* The repository must be public. Fork pull requests are rejected because
  `head.repo.full_name` must equal this repository.

## Flow

1. **Resolve the pull request.** `gh api` reads the pull request and requires
   it to be open, in this repository, with a full 40-character head SHA equal
   to `expected_head_sha`. A moved head fails before anything is fetched.
2. **Resolve the candidate branch.** `gh api` reads the single exact
   `git/ref/heads/<candidate_ref>` endpoint (no paginated `matching-refs`) and
   requires the exact `refs/heads/<candidate_ref>` name with object type
   `commit`. The resolved SHA is pinned.
3. **Check out the trusted workflow revision.** The workspace contains only
   the reviewed commit, with no persisted credentials. The job then requires
   `git rev-parse HEAD` to equal a valid 40-hex `github.workflow_sha` before
   fetching or validating anything.
4. **Fetch into a fresh bare store.** `git init --bare` creates
   `$RUNNER_TEMP/repair-store.git`. The candidate branch is fetched at
   `--depth=2` and the pull request head at `--depth=1` over unauthenticated
   HTTPS. Both resolved SHAs must match the API values. No worktree, index,
   status call, or repository-controlled exclude file is involved.
5. **Validate immutable trees.** The workflow calls
   `python3 -I tools/validate_repair_candidate.py` with the bare store, both
   SHAs, the repository, PR number, refs, and workflow SHA. Python's isolated
   mode keeps the script directory off `sys.path`.
6. **Upload only the artifact.** A green validation uploads the patch and JSON
   metadata for seven days. A rejection fails the step, so nothing is uploaded.

The validator independently re-checks that the candidate commit has exactly one
parent and that it is the base commit. A candidate that is not a direct child
is rejected.

## Static policy enforced by the validator

The validator runs only `rev-parse`, `rev-list`, `diff-tree`, and `cat-file`
against the bare store. It does not run `git diff`, so `ext-diff`, `textconv`,
clean/smudge filters, and `.gitattributes` are not in the path between the
validated blobs and the generated artifact. Git runs with a minimal environment
built from scratch: `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`,
`GIT_ATTR_NOSYSTEM=1`, `GIT_TERMINAL_PROMPT=0`, `GIT_ASKPASS=/bin/false`,
`credential.helper=`, `protocol.allow=never`, and
`core.hooksPath=/dev/null`. Each command has one absolute deadline, and stdout
and stderr are consumed through non-blocking pipes under a selector; the
process is killed and rejected as soon as their combined output exceeds
512 KiB, and a silent command is killed when the deadline expires. Both streams are read in memory;
there is no stderr spool file.

The change set is read from `diff-tree -r -z --raw --no-commit-id --no-renames`
between the two tree ids. Rename detection is off, so a rename appears as an
addition plus a deletion and is rejected.

| Area | Rule |
| --- | --- |
| Parent | Candidate has exactly one parent, equal to the pinned base. |
| Changes | Only status `M`. `A`, `D`, `T`, renames, copies, and other statuses are rejected. |
| Paths | Repository-relative, under `chat/ kernel/ openshell/ skills/ payments/ evals/ tools/ tests/`, suffix `.py`, no `..`, no absolute path, no backslash, no control characters, no leading `-`, normalized, each segment `[A-Za-z0-9_][A-Za-z0-9_.-]*`, at most 200 characters. |
| Reserved | `tools/validate_repair_candidate.py` and `tests/test_repair_candidate.py` cannot be edited. |
| Case | Two changed paths that differ only by case are rejected. |
| Modes | Old and new mode must both be `100644`. `100755`, `120000` (symlink), and `160000` (submodule) are rejected. |
| Content | Both blob versions are strict UTF-8, without NUL, C0 controls other than tab/newline, DEL, or bidirectional controls, and must end with a newline when non-empty. Carriage returns and form feeds are rejected explicitly. |
| Lines | Patch lines are split only on LF. Unicode line/paragraph separators such as U+2028, U+2029, and U+0085 are ordinary characters inside one Git line. Empty blobs are valid and are reproduced by the patch. |
| Size | At most 12 files, 300 changed lines in total, 64 KiB per blob, 2000 lines per file, 4000 characters per line, 128 KiB of patch, 512 KiB of Git output per command, 60 seconds per Git command. |
| Atomicity | Every blob is validated before anything is written. Patch and metadata are written with `mkstemp` + `os.replace`; a failed write removes both. |
| Output | The artifact directory must exist, must not be a symlink, and must be outside the bare store. |

Exit codes: `0` validated and written, `2` rejected. A rejection prints one
line on stderr, `rejected: <reason>`, plus a `unicode_escape`-rendered detail
truncated to 300 characters when one is available. No file content is printed.

## Artifact binding

The patch is generated by `difflib` from the exact blobs that were checked, so
it is deterministic and does not depend on repository diff configuration. It
includes the full old and new blob ids in the `index` line and applies to the
pinned base.

The JSON metadata records:

* repository, pull request number, base ref/SHA/tree, candidate ref/SHA/tree,
  and the workflow SHA;
* the validator path and its own SHA-256;
* the patch filename, byte length, and SHA-256;
* per-file old/new mode, base/candidate blob id, base/candidate content
  SHA-256, line counts, and byte length;
* totals and the effective limits.

Because the base and candidate trees are recorded and every blob is hashed, the
artifact is bound to both commits. A regenerated candidate produces different
metadata.

## Promoting a candidate

A green run is not an approval. It means the diff matched the static policy.

```bash
gh run download <run-id> -n repair-candidate-pr<N>-<base-sha>-<candidate-sha>
# The run summary prints this literal line from the JSON metadata.
echo '<patch.sha256>  <patch.filename>' | sha256sum -c -
git fetch origin refs/pull/<N>/head
test "$(git rev-parse FETCH_HEAD)" = "<base-sha>"
git switch --detach <base-sha>
git apply --check <patch.filename>
git apply <patch.filename>
# Review, run the checks, then commit and push through the normal process.
```

The promotion steps fetch the pull request ref, require `FETCH_HEAD` to equal
the exact pinned base SHA, and compare the patch against the literal
`patch.sha256` recorded in the JSON metadata. Apply to that exact base. If the
pull request has moved since dispatch, the candidate is no longer a direct
child of its head and must be regenerated.

## Trust limits

* This is a static filter, not a sandbox. It constrains parentage, paths,
  modes, encoding, size, and diff shape. It does not prove the patch is
  correct or safe to run.
* **It does not scan for secrets.** A candidate could contain a credential in
  an otherwise valid `.py` change. The reviewer is responsible for that.
* The validator is read from the trusted workflow revision and never imports
  candidate code. The candidate is present only as Git objects in a bare store.
* There is no provider key, no model call, and no write token in the validation
  path. A run cannot commit, push, or comment.
* The uploaded artifact is the only output. The runner is discarded afterwards.

## Tests

`tests/test_repair_candidate.py` is stdlib-only: it does not import PyYAML and
does not parse YAML. It builds throwaway trusted Git repositories and pins: an
accepted tiny patch and its `git apply --check` applicability; exact patch
reproduction for empty blobs and for Unicode line/paragraph separators;
whole-diff rejection for unexpected paths, additions, deletions, renames, mode
changes, symlinks, size/count/patch limits, bad parentage, stale/equal commits,
carriage returns, and form feeds; binary, non-UTF-8, control, bidi, and
missing-final-newline content; the path policy and reserved files; CLI exit
codes and the absence of an artifact after rejection; deterministic injected
subprocess tests for a silent absolute timeout and independent stdout/stderr
caps; and static workflow properties read as text (manual-only, read-only
permissions, verified action pins, fixed `ubuntu-24.04`, single trusted
workflow-SHA checkout, checkout-HEAD equality check, exact `git/ref/heads`
resolution, artifact-only upload, literal promotion hash/SHA checks, and
`bash -n` syntax for every `run` block).

```bash
/home/ansh/Projects/.kelp-local-tools/venv/bin/python -m pytest -o addopts= -q tests/test_repair_candidate.py
```

The local suite does not exercise live GitHub API calls, the unauthenticated
fetch, or artifact upload; those require a dispatched run on the real
repository.
