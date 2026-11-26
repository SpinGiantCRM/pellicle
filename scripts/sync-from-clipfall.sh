#!/usr/bin/env bash
# Bring Clipfall recorder changes made after the last sync into pellicle.
#
#   scripts/sync-from-clipfall.sh /path/to/clipfall [NEW_COMMIT]
#
# Reads the last synced Clipfall commit from scripts/clipfall-sync.txt, makes a
# patch of the recorder paths between it and NEW_COMMIT (default: the
# checkout's origin/master), rewrites the paths and crate names to pellicle's,
# and applies it with a three-way merge. Review, build and test, then commit;
# the script updates clipfall-sync.txt for you.
set -euo pipefail

cf=${1:?usage: $0 /path/to/clipfall [NEW_COMMIT]}
root=$(git -C "$(dirname "$0")/.." rev-parse --show-toplevel)
state="$root/scripts/clipfall-sync.txt"
old=$(grep -v '^#' "$state" | head -1)
new=$(git -C "$cf" rev-parse "${2:-origin/master}")

if [ "$old" = "$new" ]; then
  echo "already at $new"
  exit 0
fi

echo "Clipfall commits to bring across:"
git -C "$cf" log --oneline "$old..$new" -- crates/recorder crates/gamecap crates/vklayer crates/glcap

git -C "$cf" diff --binary "$old" "$new" -- \
    crates/recorder crates/gamecap crates/vklayer crates/glcap \
    packaging/linux/clipfall_capture.json.in packaging/ffmpeg packaging/notices \
    scripts/update_anticheat_list.py |
  sed -E \
    -e 's#(a|b)/crates/(recorder|gamecap|vklayer|glcap)/#\1/crates/pellicle-\2/#g' \
    -e 's#(a|b)/packaging/linux/clipfall_capture\.json\.in#\1/packaging/clipfall_capture.json.in#g' \
    -e 's/clipfall_gamecap/pellicle_gamecap/g' \
    -e 's/clipfall-gamecap\.workspace/pellicle-gamecap.workspace/g' \
    -e 's/-p clipfall-(recorder|vklayer|glcap|gamecap)/-p pellicle-\1/g' \
    -e 's/clipfall_core::config::/crate::config::/g' \
    -e 's/\bCaptureConfig\b/RecorderConfig/g' \
    -e 's/\bCaptureEvent\b/RecorderEvent/g' |
  git -C "$root" apply --3way --whitespace=nowarn

printf '# Last Clipfall master commit whose recorder changes are in pellicle.\n%s\n' "$new" > "$state"
echo "Applied. Check new uses of clipfall_core/clipfall_capture (grep), then build and test."
