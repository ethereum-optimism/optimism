#!/usr/bin/env bash
set -euo pipefail

root="${PRIVATE_SOURCES_ROOT:-.}"
work="${PRIVATE_SOURCES_DIR:-${RUNNER_TEMP:-/tmp}/private-sources}"
base_url="${PRIVATE_SOURCES_BASE_URL:-https://github.com/ethereum-optimism}"
fetch_overrides="${PRIVATE_SOURCES_FETCH_OVERRIDE:-}"
skip_token="${PRIVATE_SOURCES_SKIP_TOKEN:-0}"
nove_url="https://nove-bfmb7fdndq-uc.a.run.app"
locks=(rust/Cargo.lock rust/kona/sp1/programs/Cargo.lock)
allowed_repos=(reth-private)
selected="$work/selected.txt"
pairs="$work/pairs.txt"
manifest="$work/manifest.tsv"
tar_file="$work/private-sources.tar"

rm -rf "$work"
mkdir -p "$work/check"
: > "$pairs"
: > "$selected"
: > "$manifest"

is_allowed() {
  local repo="$1" allowed
  for allowed in "${allowed_repos[@]}"; do
    if [ "$allowed" = "$repo" ]; then
      return 0
    fi
  done
  return 1
}

fetch_source() {
  local repo="$1" pair
  for pair in $fetch_overrides; do
    if [ "${pair%%=*}" = "$repo" ]; then
      printf '%s\n' "${pair#*=}"
      return 0
    fi
  done
  printf '%s/%s\n' "$base_url" "$repo"
}

for lock in "${locks[@]}"; do
  if [ -f "$root/$lock" ]; then
    sed -n 's|^source = "git+https://github\.com/ethereum-optimism/\([^?#"/]*\)[^#"]*#\([^"]*\)"$|\1 \2|p' "$root/$lock" >> "$pairs"
  fi
done

while read -r repo sha; do
  if ! is_allowed "$repo"; then
    continue
  fi
  if [[ ! "$sha" =~ ^[0-9a-f]{40}$ ]]; then
    echo "malformed commit for $repo: $sha" >&2
    exit 1
  fi
  printf '%s %s\n' "$repo" "$sha" >> "$selected"
done < <(sort -u "$pairs")
sort -u -o "$selected" "$selected"

use_mirrors=0
token=""
if [ -s "$selected" ]; then
  if [ "$skip_token" = "1" ]; then
    use_mirrors=1
  elif [ -z "${ACTIONS_ID_TOKEN_REQUEST_URL:-}" ]; then
    echo "::warning::no OIDC token available, archive contains an empty manifest and no mirrors"
  else
    oidc="$(curl --fail --silent --show-error --retry 3 -H "Authorization: Bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN" "$ACTIONS_ID_TOKEN_REQUEST_URL&audience=nove" | jq -r .value)"
    echo "::add-mask::$oidc"
    token="$(curl --fail --silent --show-error --retry 3 -H "Authorization: Bearer $oidc" "$nove_url/sts/exchange?scope=ethereum-optimism&identity=optimism-private-build-sources" | jq -r .token)"
    if [ -z "$token" ] || [ "$token" = "null" ]; then
      echo "nove exchange returned no token" >&2
      exit 1
    fi
    echo "::add-mask::$token"
    if [ -n "${GITHUB_OUTPUT:-}" ]; then
      printf 'revoke_token=%s\n' "$token" >> "$GITHUB_OUTPUT"
    fi
    use_mirrors=1
  fi
fi

if [ "$use_mirrors" = "1" ]; then
  cut -d' ' -f1 "$selected" | uniq | while read -r repo; do
    printf 'https://github.com/ethereum-optimism/%s\t%s.git\n' "$repo" "$repo" >> "$manifest"
  done

  while read -r repo sha; do
    mirror="$work/$repo.git"
    if [ ! -d "$mirror" ]; then
      git init --quiet --bare --template= "$mirror"
    fi
    url="$(fetch_source "$repo")"
    if [ -n "$token" ]; then
      auth="$(printf 'x-access-token:%s' "$token" | base64 | tr -d '\n')"
      GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=http.https://github.com/.extraheader GIT_CONFIG_VALUE_0="AUTHORIZATION: basic $auth" git -C "$mirror" fetch --quiet --depth 1 -- "$url" "$sha"
    else
      git -C "$mirror" fetch --quiet --depth 1 -- "$url" "$sha"
    fi
    git -C "$mirror" update-ref "refs/heads/locked/$sha" "$sha"

    check_dir="$work/check/$repo-$sha.git"
    git init --quiet --bare --template= "$check_dir"
    if ! out="$(git -C "$check_dir" fetch --quiet --no-tags --force --update-head-ok "file://$mirror" "+$sha:refs/commit/$sha" 2>&1)"; then
      case "$out" in
        *"shallow roots are not allowed to be updated"*) ;;
        *)
          printf '%s\n' "$out" >&2
          exit 1
          ;;
      esac
    fi
    git -C "$check_dir" cat-file -e "$sha^{tree}"
  done < "$selected"
fi

members=(manifest.tsv)
if [ "$use_mirrors" = "1" ]; then
  while read -r repo; do
    members+=("$repo.git")
  done < <(cut -d' ' -f1 "$selected" | uniq)
fi
rm -rf "$work/check"

tar --owner=0 --group=0 --numeric-owner -C "$work" -cf "$tar_file" "${members[@]}"

if command -v sha256sum > /dev/null 2>&1; then
  digest="$(sha256sum "$tar_file" | cut -d' ' -f1)"
else
  digest="$(shasum -a 256 "$tar_file" | cut -d' ' -f1)"
fi

output="${GITHUB_OUTPUT:-/dev/stdout}"
printf 'artifact=private-sources\n' >> "$output"
printf 'sha256=%s\n' "$digest" >> "$output"
