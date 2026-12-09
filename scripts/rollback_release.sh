#!/usr/bin/env bash
# K6 fix, extended under Doc 30 TASK-OPS-005: reverts a botched release --
# deletes the bad GitHub release + tag so `release.yml`'s tag-push trigger
# can be re-run cleanly after a fix, AND re-designates the most recent
# remaining published release as GitHub's "latest" release. This second
# step is the part that actually satisfies "restore the previous successful
# build artifact" -- the Tauri updater endpoint
# (`.../releases/latest/download/latest.json`, tauri.conf.json) resolves
# strictly against whichever release GitHub currently considers latest, so
# simply deleting the bad release is not enough on its own: without an
# explicit `--latest` re-designation, "latest" could otherwise resolve to
# neither release during the gap, or to an unintended older one depending on
# publish-date ordering. Requires `gh` to be authenticated against this repo.
set -euo pipefail

if [ $# -ne 1 ]; then
  echo "usage: $0 <tag, e.g. v1.2.3>" >&2
  exit 1
fi

TAG="$1"

if ! command -v gh >/dev/null 2>&1; then
  echo "error: GitHub CLI (gh) is required" >&2
  exit 1
fi

echo "This will delete the GitHub release and tag '$TAG' (local and remote)."
read -r -p "Continue? [y/N] " CONFIRM
if [[ "$CONFIRM" != "y" && "$CONFIRM" != "Y" ]]; then
  echo "Aborted."
  exit 1
fi

if gh release view "$TAG" >/dev/null 2>&1; then
  gh release delete "$TAG" --yes
  echo "Deleted GitHub release $TAG"
else
  echo "No GitHub release found for $TAG — skipping release deletion"
fi

git push --delete origin "$TAG" 2>/dev/null || echo "No remote tag $TAG to delete"
git tag -d "$TAG" 2>/dev/null || echo "No local tag $TAG to delete"

# Doc 30 TASK-OPS-005 point 4: "restore the previous successful build
# artifact" -- the artifact itself needs no rebuild (it's already published
# under its own tag); what needs restoring is which release the updater
# endpoint resolves "latest" to. `--exclude-drafts`/`--exclude-pre-releases`
# matters here: release.yml publishes every release as `releaseDraft: true`
# until a human promotes it, so an unpromoted draft must never be
# mistakenly restored as "latest."
PREV_TAG=$(gh release list --exclude-drafts --exclude-pre-releases --limit 1 \
  --json tagName --jq '.[0].tagName' 2>/dev/null || true)

if [ -n "$PREV_TAG" ]; then
  gh release edit "$PREV_TAG" --latest
  echo "Restored $PREV_TAG as the latest release -- the updater endpoint now resolves to it again."
else
  echo "No previous published release found to restore as latest."
fi

echo "Rollback complete. Fix the issue, re-tag, and push to trigger release.yml again."
