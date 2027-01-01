#!/usr/bin/env bash
# GitHub can publish the immutable release before its tag attestation is readable.
set -euo pipefail
tag="${1:?expected release tag}"
object="$(git rev-parse --verify "refs/tags/$tag^{tag}")"
for delay in 5 10 15 30 30 30 0; do
  if output="$(gh release verify "$tag" 2>&1)"; then
    printf '%s\n' "$output"
    exit 0
  fi
  printf '%s\n' "$output" >&2
  if [[ "$delay" == 0 || "$output" != "no attestations for tag $tag (sha1:$object)" ]]; then
    exit 1
  fi
  sleep "$delay"
done
