#!/bin/bash
# tags: meta policy hooks
# The commit-msg hook that scripts/setup-hooks.sh installs accepts a spec reference
# and rejects a missing or malformed declaration before the commit exists.

set -uo pipefail
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE XDG_CONFIG_HOME

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
command -v git >/dev/null || { echo "FAIL: git not found" >&2; exit 1; }
command -v python3 >/dev/null || { echo "FAIL: python3 not found" >&2; exit 1; }
command -v pre-commit >/dev/null || { echo "FAIL: pre-commit not found; install it from https://pre-commit.com" >&2; exit 1; }

tmp="$(mktemp -d)" || { echo "FAIL: mktemp -d failed" >&2; exit 1; }
trap 'rm -rf "$tmp"' EXIT

export HOME="$tmp/home" PRE_COMMIT_HOME="$tmp/pre-commit" GIT_CONFIG_NOSYSTEM=1 GIT_CEILING_DIRECTORIES="$tmp"
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.com GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.com
mkdir -p "$HOME"

status=0
fail() { echo "FAIL: $*" >&2; status=1; }

# A repository holding this one's hook configuration and the scripts it runs.
work="$tmp/repo"
git init -q -b main "$work" || { echo "FAIL: git init failed" >&2; exit 1; }
mkdir -p "$work/scripts"
cp "$repo_root/.pre-commit-config.yaml" "$work/"
cp "$repo_root/scripts/setup-hooks.sh" "$repo_root/scripts/spec-refs.py" "$work/scripts/"
git -C "$work" add -A
git -C "$work" commit -q --no-verify -m "Base" -m "No-Spec: Fixture"

"$work/scripts/setup-hooks.sh" >"$tmp/setup.log" 2>&1 || { echo "FAIL: setup-hooks.sh failed: $(cat "$tmp/setup.log")" >&2; exit 1; }
[ -x "$work/.git/hooks/commit-msg" ] || { echo "FAIL: setup-hooks.sh installed no commit-msg hook" >&2; exit 1; }

lines() { printf '%s\n' "$@"; }

# commits DESC LINE...: the hook lets the commit through.
commits() {
    local desc="$1" before
    shift
    before="$(git -C "$work" rev-parse HEAD)"
    if ! lines "$@" | git -C "$work" commit -q --allow-empty -F - >"$tmp/out" 2>&1; then
        fail "$desc: the hook rejected the commit: $(cat "$tmp/out")"
    elif [ "$(git -C "$work" rev-parse HEAD)" = "$before" ]; then
        fail "$desc: no commit was made"
    fi
}

# refuses DESC PATTERN LINE...: the commit fails, no commit is made, PATTERN is reported.
refuses() {
    local desc="$1" pattern="$2" before
    shift 2
    before="$(git -C "$work" rev-parse HEAD)"
    if lines "$@" | git -C "$work" commit -q --allow-empty -F - >"$tmp/out" 2>"$tmp/err"; then
        fail "$desc: the commit was accepted"
    fi
    [ "$(git -C "$work" rev-parse HEAD)" = "$before" ] || fail "$desc: a commit was made anyway"
    grep -qF -- "$pattern" "$tmp/out" "$tmp/err" || fail "$desc: '$pattern' was not reported: $(cat "$tmp/out" "$tmp/err")"
}

commits "a valid spec trailer" "Do a thing" "" "Spec: core/002-schema-validation"
git -C "$work" log -1 --format=%B | grep -qxF "Spec: core/002-schema-validation" \
    || fail "the accepted commit lost its trailer"
refuses "neither declaration" "'No-Spec: <reason>'" "Do a thing" "" "Because of a reason."
refuses "a malformed spec trailer" "carries the .md extension" "Do a thing" "" "Spec: core/002-schema-validation.md"
refuses "a colonless completion line" "lacks the colon" \
    "Finish" "" "Spec: core/003-policies" "implements netfyr/specs#12"
commits "a maintenance declaration" "Tidy docs" "" "No-Spec: Spelling only; behavior is unchanged"
commits "a fixup awaiting autosquash" "fixup! Do a thing"

# An editor session, with git's template and the diff of `commit -v` still in the file.
printf 'Implements: netfyr/specs#999 in a file\n' >"$work/notes.txt"
git -C "$work" add notes.txt
lines "Add notes" "" "Spec: core/003-policies" >"$tmp/message"
cat >"$tmp/editor" <<'EOF'
#!/bin/sh
{ cat "$MESSAGE"; cat "$1"; } >"$1.new" && mv "$1.new" "$1"
EOF
chmod +x "$tmp/editor"
MESSAGE="$tmp/message" GIT_EDITOR="$tmp/editor" git -C "$work" commit -q -v >"$tmp/out" 2>&1 \
    || fail "a verbose commit was rejected for its diff: $(cat "$tmp/out")"
git -C "$work" log -1 --format=%s | grep -qxF "Add notes" || fail "the verbose commit was not made"

git -C "$work" switch -q -c topic
commits "topic work" "Topic" "" "No-Spec: Fixture"
git -C "$work" switch -q main
commits "main work" "Main" "" "No-Spec: Fixture"
git -C "$work" merge -q --no-ff -m "Merge branch 'topic'" topic >"$tmp/out" 2>&1 \
    || fail "the hook rejected a merge: $(cat "$tmp/out")"
[ -n "$(git -C "$work" rev-parse -q --verify HEAD^2)" ] || fail "no merge commit was made"

exit "$status"
