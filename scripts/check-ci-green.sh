#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# RFP-021 Reliability 12 / RFP-022: "CI must be green on the default branch". Reads, with the GitHub CLI, the latest
# completed run of each workflow below on the repository's default branch, and fails unless every one concluded
# success and ran on the branch's current head. Read only; run before each milestone delivery.
#
#   scripts/check-ci-green.sh                     # the repository of this checkout's `origin`
#   scripts/check-ci-green.sh OWNER/REPO          # another copy
#   WORKFLOWS="ci.yml e2e.yml" scripts/check-ci-green.sh
#
# Needs `gh` signed in with read access to the repository (it may be private) and python3.
set -uo pipefail
command -v gh > /dev/null || { echo "check-ci-green.sh needs the GitHub CLI (gh)" >&2; exit 2; }
repo=${1:-}
if [ -z "$repo" ]; then
  url=$(git -C "$(dirname "$0")/.." remote get-url origin 2>/dev/null) || { echo "no origin remote; give OWNER/REPO" >&2; exit 2; }
  repo=$(printf '%s\n' "$url" | sed -E 's#^(git@github\.com:|https://github\.com/)##; s#\.git$##')
fi
workflows=${WORKFLOWS:-ci.yml e2e.yml}
branch=$(gh api "repos/$repo" --jq .default_branch) || { echo "cannot read $repo" >&2; exit 2; }
head=$(gh api "repos/$repo/commits/$branch" --jq .sha) || { echo "cannot read $repo $branch" >&2; exit 2; }
echo "$repo $branch at ${head:0:12}"
bad=0
for w in $workflows; do
  run=$(gh run list -R "$repo" --branch "$branch" --workflow "$w" --status completed -L 1 \
        --json conclusion,headSha,databaseId,createdAt 2>/dev/null) || { echo "FAIL $w: cannot list its runs"; bad=1; continue; }
  line=$(printf '%s' "$run" | python3 -I -c '
import json, sys
runs = json.load(sys.stdin)
if not runs:
    print("none")
else:
    r = runs[0]
    print(r["conclusion"], r["headSha"], r["databaseId"], r["createdAt"])
')
  set -- $line
  if [ "$1" = none ]; then echo "FAIL $w: no completed run on $branch"; bad=1; continue; fi
  if [ "$1" != success ]; then echo "FAIL $w: run $3 ($4) on ${2:0:12} concluded $1"; bad=1; continue; fi
  if [ "$2" != "$head" ]; then echo "FAIL $w: the last completed run $3 is on ${2:0:12}, not the head ${head:0:12}"; bad=1; continue; fi
  echo "PASS $w: run $3 ($4) on the head"
done
[ $bad = 0 ] && echo "CI GREEN" || echo "CI NOT GREEN"
exit $bad
