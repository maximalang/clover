#!/usr/bin/env bash
# Refresh a vendored snapshot from upstream, at one pinned commit.
#
# Vendored code is the only place upstream source lives in this repository, and
# this script is the only way it changes. It never guesses: the caller names the
# commit, and the file list comes from the snapshot's own SOURCE file.
#
#   scripts/sync-vendor.sh --init   utksh1/conduit <sha> conduit src/auth/mod.rs ...
#   scripts/sync-vendor.sh --check  conduit
#   scripts/sync-vendor.sh --apply  conduit [<new-sha>]
#
# --check exits non-zero when upstream differs from the snapshot, which is what a
#         periodic job should watch; it never writes.
# --apply fetches the named commit (default: the SOURCE commit) into the tree and
#         shows the diff for review. A human commits it.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
vendor="$root/vendor"

die() { printf 'sync-vendor: %s\n' "$*" >&2; exit 1; }
usage() { sed -n '3,17p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit "${1:-1}"; }

fetch() { # repo rev path -> stdout
    curl -fsSL "https://raw.githubusercontent.com/$1/$2/$3"
}

write_source() { # name repo rev
    local dir="$1" repo="$2" rev="$3"
    {
        printf 'repo = %s\n' "$repo"
        printf 'rev = %s\n' "$rev"
        printf 'updated = %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        printf 'files =\n'
        shift 3
        for path in "$@"; do printf '  %s\n' "$path"; done
    } >"$dir/SOURCE"
}

read_field() { # file key
    sed -n "s/^$2 *= *//p" "$1" | head -1
}

read_files() { # file
    sed -n '/^files *= *$/,$p' "$1" | sed '1d' | sed 's/^ *//' | grep -v '^$'
}

mode="${1:-}"; shift || usage
case "$mode" in
  --init)
    repo="${1:?repo required, owner/name}"; rev="${2:?commit sha required}"; name="${3:?name required}"
    shift 3; [ "$#" -gt 0 ] || die "at least one path is required"
    dir="$vendor/$name"; mkdir -p "$dir"
    write_source "$dir" "$repo" "$rev" "$@"
    for path in "$@"; do
        mkdir -p "$dir/$(dirname "$path")"
        fetch "$repo" "$rev" "$path" >"$dir/$path"
        printf 'vendored %-42s %5s lines\n' "$path" "$(wc -l <"$dir/$path")"
    done
    printf 'wrote %s/SOURCE at %s\n' "$dir" "$rev"
    ;;
  --check)
    name="${1:?name required}"; dir="$vendor/$name"
    [ -f "$dir/SOURCE" ] || die "$dir has no SOURCE; refusing to touch un-pinned code"
    repo="$(read_field "$dir/SOURCE" repo)"; rev="$(read_field "$dir/SOURCE" rev)"
    drift=0
    while read -r path; do
        current="$dir/$path"
        [ -f "$current" ] || { printf 'missing locally: %s\n' "$path"; drift=1; continue; }
        if ! diff -q <(fetch "$repo" "$rev" "$path") "$current" >/dev/null; then
            printf 'differs from %s@%s: %s\n' "$repo" "$rev" "$path"; drift=1
        fi
    done < <(read_files "$dir/SOURCE")
    [ "$drift" -eq 0 ] && printf '%s matches %s@%s\n' "$name" "$repo" "$rev"
    exit "$drift"
    ;;
  --apply)
    name="${1:?name required}"; dir="$vendor/$name"
    [ -f "$dir/SOURCE" ] || die "$dir has no SOURCE; refusing to touch un-pinned code"
    repo="$(read_field "$dir/SOURCE" repo)"
    rev="${2:-$(read_field "$dir/SOURCE" rev)}"
    mapfile -t paths < <(read_files "$dir/SOURCE")
    [ "${#paths[@]}" -gt 0 ] || die "$dir/SOURCE lists no files"
    tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
    for path in "${paths[@]}"; do
        mkdir -p "$tmp/$(dirname "$path")"
        fetch "$repo" "$rev" "$path" >"$tmp/$path"
    done
    if diff -ru "$dir" "$tmp" >"$tmp/diff.txt" 2>&1; then
        printf '%s already matches %s@%s\n' "$name" "$repo" "$rev"
    else
        sed -n '1,200p' "$tmp/diff.txt"
        for path in "${paths[@]}"; do
            mkdir -p "$dir/$(dirname "$path")"
            cp "$tmp/$path" "$dir/$path"
        done
        write_source "$dir" "$repo" "$rev" "${paths[@]}"
        printf '\nupdated to %s@%s -- read the diff above, then commit\n' "$repo" "$rev"
    fi
    ;;
  *) usage ;;
esac
