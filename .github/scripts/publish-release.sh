#!/usr/bin/env bash
set -euo pipefail

[[ "$GITHUB_REF_NAME" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]
: "${RELEASE_PUBLIC_KEY:?} ${RELEASE_ORIGIN:?} ${DOWNLOAD_ORIGIN:?} ${ANNOUNCEMENT_ORIGIN:?}"
: "${R2_ENDPOINT:?} ${R2_BUCKET:?} ${R2_RECOVERY_BUCKET:?} ${AWS_ACCESS_KEY_ID:?} ${AWS_SECRET_ACCESS_KEY:?}"
[[ "$R2_ENDPOINT" =~ ^https://[a-z0-9.]+\.r2\.cloudflarestorage\.com$ ]]
[[ "$R2_RECOVERY_BUCKET" != "$R2_BUCKET" ]]
tag="$GITHUB_REF_NAME"
version="${tag#v}"
commit="$(git rev-parse HEAD)"
exe="$(python scripts/release-feed.py installer-name "$version")"
sums="Lanori-$version-SHA256SUMS.txt"
source_zip="Lanori-$version-source.zip"
licenses_zip="Lanori-$version-licenses.zip"
release_files=("$exe" "$sums" "$source_zip" "$licenses_zip" update.json update.sig)
scratch="$(mktemp -d "$RUNNER_TEMP/lanori-verify.XXXXXXXX")"
trap 'rm -rf -- "$scratch"' EXIT
fail() { printf '%s\n' "$1" >&2; exit 1; }
state() { printf 'Release state: %s\n' "$1"; }

[[ "$version" != 0.4.8 ]] || fail 'The original 0.4.8 release is immutable.'

fetch_public() {
    curl --fail --silent --show-error --proto '=https' --retry 3 --max-time 180 \
        --output "$2" "$1"
}

require_distribution() {
    local legacy="${DOWNLOAD_ORIGIN%/}/0.4.8/TerraLink-0.4.8-win-x64.exe"
    curl --fail --silent --show-error --proto '=https' --head --max-time 30 --output "$scratch/distribution" "$legacy"
    grep -Eiq '^x-lanori-distribution:[[:blank:]]*3[[:space:]]*$' "$scratch/distribution" \
        || fail 'The download Worker must support Lanori filenames and staged version files before release.'
}

r2() {
    local operation="$1"
    local bucket="$2"
    shift 2
    aws --no-cli-pager --endpoint-url "$R2_ENDPOINT" s3api "$operation" --bucket "$bucket" "$@"
}

r2_get() {
    if r2 get-object "$1" --key "$2" "$3" > "$scratch/r2-meta" 2> "$scratch/r2-error"; then
        return 0
    fi
    grep -Eq 'NoSuchKey|Not Found|\(404\)' "$scratch/r2-error" || fail 'Could not read the R2 object.'
    return 1
}

put_immutable() {
    local bucket="$1" key="$2" file="$3" type="$4" cache="$5"
    if ! r2 put-object "$bucket" --key "$key" --body "$file" --if-none-match '*' \
        --content-type "$type" --cache-control "$cache" > /dev/null 2> "$scratch/r2-error"; then
        grep -Eq 'PreconditionFailed|\(412\)' "$scratch/r2-error" || fail 'Could not store an immutable R2 object.'
    fi
}

github_not_found() {
    grep -Eiq '^gh: .*\(HTTP 404\)$|^gh: HTTP 404([: ]|$)' "$scratch/github-error"
}

release_view() {
    if gh release view "$tag" --repo "$GITHUB_REPOSITORY" \
        --json databaseId,isDraft,isPrerelease,body,url > "$scratch/release.json" 2> "$scratch/github-error"; then
        return 0
    fi
    github_not_found || grep -Eiq '^(gh: )?release not found$' "$scratch/github-error" \
        || fail 'Could not determine the GitHub release state.'
    return 1
}

recovery_key="recovery/$tag/signed-release.zip"
version_prefix="releases/$version"
ready_key="release-ready/$version"
feed_key='update/update.json'
download="https://github.com/$GITHUB_REPOSITORY/releases/download/$tag/$exe"
public_root="${DOWNLOAD_ORIGIN%/}/$version"
mirror_origin="$(python scripts/release-feed.py mirror-origin "$version" "$DOWNLOAD_ORIGIN")"
mirror="${mirror_origin%/}/$version/$exe"
github_files=("$exe")
if [[ "$version" == 0.4.9 || "${mirror_origin%/}" != "${DOWNLOAD_ORIGIN%/}" ]]; then
    github_files+=(update.json)
fi

verify_bundle() {
    python scripts/release-feed.py check-bundle "$RELEASE_PUBLIC_KEY" \
        "$version" "$commit" "$download" "$mirror" "$1"
}

require_distribution

if [[ "${1:-publish}" == plan ]]; then
    if r2_get "$R2_RECOVERY_BUCKET" "$recovery_key" "$scratch/canonical.zip"; then
        python scripts/release-feed.py unpack-recovery "$version" "$scratch/canonical" "$scratch/canonical.zip"
        verify_bundle "$scratch/canonical"
        echo 'recovery=r2' >> "$GITHUB_OUTPUT"
        state 'recoverable from R2'
        exit 0
    fi
    gh api --paginate "repos/$GITHUB_REPOSITORY/actions/artifacts?name=signed-release&per_page=100" \
        > "$scratch/artifacts.json"
    run="$(jq -sr --arg commit "$commit" '
        map(.artifacts[]) | map(select(.name == "signed-release" and .expired == false and
            .workflow_run.head_sha == $commit)) | sort_by(.id) |
        first | .workflow_run.id // empty
    ' "$scratch/artifacts.json")"
    if [[ "$run" =~ ^[0-9]+$ ]]; then
        printf 'recovery=actions\nrun_id=%s\n' "$run" >> "$GITHUB_OUTPUT"
        state 'recoverable from Actions'
        exit 0
    fi
    if release_view || r2_get "$R2_BUCKET" "$ready_key" "$scratch/existing"; then
        fail 'Release data already exists but the signed build could not be recovered. Restore the original audited bundle before retrying.'
    fi
    for file in "${release_files[@]}"; do
        if r2_get "$R2_BUCKET" "$version_prefix/$file" "$scratch/existing"; then
            fail 'R2 already contains version files. Restore the original audited bundle before retrying.'
        fi
    done
    # A missing version object does not make an existing same-version feed safe to replace.
    if r2_get "$R2_BUCKET" "$feed_key" "$scratch/plan-feed.json"; then
        python scripts/release-feed.py verify "$RELEASE_PUBLIC_KEY" "$scratch/plan-feed.json" > "$scratch/plan-payload.json"
        published="$(jq -er 'select(.schema == 1 and .kind == "update") | .update.version // ""' "$scratch/plan-payload.json")"
        if [[ -n "$published" ]]; then
            [[ "$published" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail 'Unsupported R2 version.'
            [[ "$(printf '%s\n' "$published" "$version" | sort -V | tail -1)" == "$version" && "$published" != "$version" ]] \
                || fail 'The same or a newer version is already advertised. Recover the original signed build.'
        fi
    fi
    echo 'recovery=build' >> "$GITHUB_OUTPUT"
    state 'ready for first build'
    exit 0
fi

if [[ "${1:-publish}" == r2 ]]; then
    r2_get "$R2_RECOVERY_BUCKET" "$recovery_key" "$scratch/canonical.zip" || fail 'The recovery object is no longer available.'
    python scripts/release-feed.py unpack-recovery "$version" signed-release "$scratch/canonical.zip"
fi
verify_bundle signed-release

# Persist the signed build before creating any version object or release.
if [[ "${1:-publish}" != r2 ]]; then
    python scripts/release-feed.py pack-recovery "$version" signed-release "$scratch/recovery.zip"
    put_immutable "$R2_RECOVERY_BUCKET" "$recovery_key" "$scratch/recovery.zip" application/zip no-store
    r2_get "$R2_RECOVERY_BUCKET" "$recovery_key" "$scratch/recovery-readback.zip" || fail 'The signed recovery bundle is missing.'
    python scripts/release-feed.py unpack-recovery "$version" "$scratch/canonical" "$scratch/recovery-readback.zip"
    verify_bundle "$scratch/canonical"
    for file in "${release_files[@]}"; do
        cmp "signed-release/$file" "$scratch/canonical/$file" \
            || fail 'A different signed build already owns this version. Resume using the R2 copy.'
    done
fi
state 'signed build recoverable'

guard=()
if r2_get "$R2_BUCKET" "$feed_key" "$scratch/previous.json"; then
    etag="$(jq -er '.ETag' "$scratch/r2-meta")"
    guard=(--if-match "$etag")
    python scripts/release-feed.py verify "$RELEASE_PUBLIC_KEY" "$scratch/previous.json" > "$scratch/previous-payload"
    previous="$(jq -er 'select(.schema == 1 and .kind == "update") | .update.version // ""' "$scratch/previous-payload")"
    if [[ -n "$previous" ]]; then
        [[ "$previous" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail 'R2 contains an unsupported release version.'
        [[ "$(printf '%s\n' "$version" "$previous" | sort -V | tail -1)" == "$version" ]] \
            || fail 'R2 already advertises a newer release.'
        if [[ "$previous" == "$version" ]]; then
            cmp "$scratch/previous.json" signed-release/update.json || fail 'R2 already has a different manifest for this version.'
            guard=()
        fi
    fi
else
    guard=(--if-none-match '*')
fi

latest_url="repos/$GITHUB_REPOSITORY/releases/latest"
read_latest() {
    if gh api "$latest_url" > "$scratch/latest.json" 2> "$scratch/github-error"; then
        latest="$(jq -er '.tag_name' "$scratch/latest.json")"
        [[ "$latest" =~ ^v?[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail 'The current GitHub version is unsupported.'
        [[ "$(printf '%s\n' "${latest#v}" "$version" | sort -V | tail -1)" == "$version" ]] \
            || fail 'GitHub already advertises a newer release.'
        [[ "${latest#v}" != "$version" || "$latest" == "$tag" ]] || fail 'Another GitHub tag already owns this version.'
    else
        github_not_found || fail 'Could not read the current GitHub release.'
        latest=''
    fi
}
read_latest

python scripts/release-feed.py github-notes "$RELEASE_PUBLIC_KEY" signed-release/update.json "$scratch/release-notes.txt" --download-origin "$DOWNLOAD_ORIGIN"

fetch_public "${ANNOUNCEMENT_ORIGIN%/}/announcements.json" "$scratch/announcement.json"
notice=("$RELEASE_PUBLIC_KEY" "$scratch/announcement.json" "$version")
if [[ -n "${TERRALINK_ANNOUNCEMENT_FILE:-}" ]]; then
    notice+=("$TERRALINK_ANNOUNCEMENT_FILE")
fi
python scripts/release-feed.py check-announcement "${notice[@]}"

# The Worker serves staged version files only after the release marker exists.
for file in "${release_files[@]}"; do
    case "$file" in
        *.zip) type=application/zip ;;
        *.json) type=application/json ;;
        *.txt) type='text/plain; charset=utf-8' ;;
        *) type=application/octet-stream ;;
    esac
    put_immutable "$R2_BUCKET" "$version_prefix/$file" "signed-release/$file" "$type" 'public, max-age=31536000, immutable'
    r2_get "$R2_BUCKET" "$version_prefix/$file" "$scratch/version-file" || fail "R2 version file is missing: $file"
    cmp "signed-release/$file" "$scratch/version-file" || fail "R2 version file conflicts with the signed build: $file"
done
state 'R2 version files staged and verified'

if ! release_view; then
    gh release create "$tag" --repo "$GITHUB_REPOSITORY" --verify-tag --draft \
        --title "Lanori $tag" --notes-file "$scratch/release-notes.txt"
    release_view || fail 'GitHub draft could not be read.'
fi
draft="$(jq -er '(.isDraft | tostring)' "$scratch/release.json")"
jq -e '.isPrerelease == false' "$scratch/release.json" > /dev/null
release_id="$(jq -er '.databaseId' "$scratch/release.json")"
jq -jer '.body' "$scratch/release.json" > "$scratch/github-notes.txt"
cmp "$scratch/release-notes.txt" "$scratch/github-notes.txt" || fail 'The GitHub release body differs from the verified notes and manifest.'
gh api --paginate "repos/$GITHUB_REPOSITORY/releases/$release_id/assets?per_page=100" \
    | jq -s 'add' > "$scratch/assets.json"
printf '%s\n' "${github_files[@]}" | jq -R . | jq -s . > "$scratch/expected-assets.json"
jq -e --slurpfile expected "$scratch/expected-assets.json" '
    (map(.name) | length == (unique | length))
    and all(.[]; .name as $name | $expected[0] | index($name) != null)
' "$scratch/assets.json" > /dev/null || fail 'The release contains an unexpected asset.'
for file in "${github_files[@]}"; do
    status="$(jq -r --arg file "$file" '.[] | select(.name == $file) | .state' "$scratch/assets.json")"
    case "$status" in
        uploaded) ;;
        starter|'')
            [[ "$draft" == true ]] || fail 'A public release is missing an asset.'
            if [[ "$status" == starter ]]; then
                id="$(jq -er --arg file "$file" '.[] | select(.name == $file and .size == 0) | .id' "$scratch/assets.json")"
                gh api --method DELETE "repos/$GITHUB_REPOSITORY/releases/assets/$id"
            fi
            gh release upload "$tag" "signed-release/$file" --repo "$GITHUB_REPOSITORY"
            ;;
        *) fail 'GitHub returned an unexpected asset state.' ;;
    esac
    gh release download "$tag" --repo "$GITHUB_REPOSITORY" --pattern "$file" --dir "$scratch/github"
    cmp "signed-release/$file" "$scratch/github/$file" || fail "GitHub file differs from the signed build: $file"
done
state 'GitHub attachments verified'

if [[ "$draft" == true ]]; then
    gh release edit "$tag" --repo "$GITHUB_REPOSITORY" --draft=false --latest=false
fi
release_view || fail 'Could not confirm the GitHub release.'
jq -er 'select(.isDraft == false and .isPrerelease == false) | .url' "$scratch/release.json" > "$scratch/released"
for file in "${github_files[@]}"; do
    curl --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
        --retry 3 --retry-all-errors --max-time 180 --output "$scratch/public-asset" "${download%/*}/$file"
    cmp "signed-release/$file" "$scratch/public-asset" || fail "Public GitHub file differs from the signed build: $file"
done
state 'GitHub public and verified'

put_immutable "$R2_BUCKET" "$ready_key" signed-release/update.json application/json no-store
r2_get "$R2_BUCKET" "$ready_key" "$scratch/ready" || fail 'The R2 release marker is missing.'
cmp signed-release/update.json "$scratch/ready" || fail 'The R2 release marker belongs to a different signed build.'
mkdir "$scratch/public-r2"
for file in "${release_files[@]}"; do
    fetch_public "$public_root/$file" "$scratch/public-r2/$file"
    cmp "signed-release/$file" "$scratch/public-r2/$file" || fail "Public R2 file differs from the signed build: $file"
done
verify_bundle "$scratch/public-r2"
state 'R2 public bundle verified'

read_latest
if [[ "$latest" != "$tag" ]]; then
    gh release edit "$tag" --repo "$GITHUB_REPOSITORY" --latest
fi
gh api "$latest_url" | jq -e --arg tag "$tag" '.tag_name == $tag and .draft == false and .prerelease == false' > /dev/null

if (( ${#guard[@]} )); then
    r2 put-object "$R2_BUCKET" --key "$feed_key" --body signed-release/update.json "${guard[@]}" \
        --content-type application/json --cache-control 'no-store' \
        > /dev/null 2> "$scratch/r2-error" \
        || fail 'GitHub is already public. Rerun to reconcile the R2 manifest without rebuilding.'
fi
fetch_public "${RELEASE_ORIGIN%/}/update.json" "$scratch/public-update.json"
cmp "$scratch/public-update.json" signed-release/update.json || fail 'GitHub is public. Wait for R2 readback or rerun to reconcile.'
state 'GitHub and R2 manifests verified'
cat "$scratch/released"
