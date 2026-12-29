#!/usr/bin/env bash
# Check, sign and publish the draft that .github/workflows/release.yml made.
#   scripts/sign-release.sh vX.Y.Z CI_RUN_ID
# The key stays on this computer (ATOM_RELEASE_KEY, default ~/.config/atom-release/key.pem):
# neither GitHub nor a workflow can sign a release.
set -euo pipefail
tag=${1:?usage: sign-release.sh vX.Y.Z CI_RUN_ID} run=${2:?usage: sign-release.sh vX.Y.Z CI_RUN_ID}
key=${ATOM_RELEASE_KEY:-$HOME/.config/atom-release/key.pem}
cd "$(dirname "$0")/.."
root=$PWD
cmp <(openssl rsa -in "$key" -RSAPublicKey_out -outform DER 2>/dev/null) release/key.der

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
[ "$(gh release view "$tag" --json isDraft --jq .isDraft)" = true ]
source=$(gh release view "$tag" --json targetCommitish --jq .targetCommitish)
[ "$(gh run view "$run" --json headSha,conclusion --jq '.headSha + " " + .conclusion')" = "$source success" ]
git merge-base --is-ancestor "$source" HEAD
gh release download "$tag" --dir "$tmp/draft"
gh run download "$run" --dir "$tmp/ci"

cd "$tmp/draft"
sha256sum --check --strict SHA256SUMS
# What is signed is what CI built from that commit, and nothing else is in the draft.
while read -r _ file; do
    built=$(find "$tmp/ci" -name "$file" -type f)
    cmp "$file" "$built"
done < SHA256SUMS
for script in install.sh install.ps1; do
    git -C "$root" show "$source:$script" | cmp - "$script"
done
[ "$(ls | wc -l)" = "$(($(wc -l < SHA256SUMS) + 3))" ]

openssl dgst -sha256 -sign "$key" -out SHA256SUMS.sig SHA256SUMS
gh release upload "$tag" SHA256SUMS.sig --repo "$(git -C "$root" remote get-url origin)"
cd "$root"
gh release edit "$tag" --draft=false --latest
