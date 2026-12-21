#!/bin/bash
# tags: meta policy
# Spec references in commit messages, pull request descriptions and commit ranges,
# their resolution against stand-ins for netfyr/specs, the spec board and GitHub,
# and the trailers derived from the board.

set -uo pipefail
unset NETFYR_SPECS_RAW NETFYR_GITHUB_API NETFYR_BOARD_API GITHUB_TOKEN
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE XDG_CONFIG_HOME

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
checker="$repo_root/scripts/spec-refs.py"
fake_http="$repo_root/tests/lib/fake-http.py"
[ -x "$checker" ] || { echo "FAIL: $checker not found or not executable" >&2; exit 1; }
[ -r "$fake_http" ] || { echo "FAIL: $fake_http not found" >&2; exit 1; }
command -v python3 >/dev/null || { echo "FAIL: python3 not found" >&2; exit 1; }
command -v git >/dev/null || { echo "FAIL: git not found" >&2; exit 1; }

tmp="$(mktemp -d)" || { echo "FAIL: mktemp -d failed" >&2; exit 1; }
server=""
trap '[ -z "$server" ] || kill "$server" 2>/dev/null; rm -rf "$tmp"' EXIT

# Keep the user's git configuration and any enclosing repository out of the checks.
export HOME="$tmp/home" GIT_CONFIG_NOSYSTEM=1 GIT_CEILING_DIRECTORIES="$tmp"
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.com GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.com
mkdir -p "$HOME" "$tmp/plain"
cd "$tmp/plain" || { echo "FAIL: cannot enter $tmp/plain" >&2; exit 1; }

status=0
fail() { echo "FAIL: $*" >&2; status=1; }

lines() { printf '%s\n' "$@"; }

# Runs from $checker_dir, so range checks can see their repository.
run() { (cd "${checker_dir:-$tmp/plain}" && "$checker" "$@") >"$tmp/out" 2>"$tmp/err"; }

# passes DESC EXPECTED_STDOUT ARGS...
passes() {
    local desc="$1" want="$2"
    shift 2
    if ! run "$@"; then
        fail "$desc: rejected: $(head -c 600 "$tmp/err")"
        return
    fi
    [ "$(cat "$tmp/out")" = "$want" ] || fail "$desc: printed '$(cat "$tmp/out")', expected '$want'"
}

# rejects DESC PATTERN ARGS...: exit 1, nothing on stdout, PATTERN on stderr.
rejects() {
    local desc="$1" pattern="$2" code
    shift 2
    run "$@"
    code=$?
    if [ "$code" -eq 0 ]; then
        fail "$desc: accepted"
        return
    fi
    [ "$code" -eq 1 ] || fail "$desc: exited $code, expected 1"
    if grep -q Traceback "$tmp/err"; then fail "$desc: crashed: $(cat "$tmp/err")"; fi
    if [ -s "$tmp/out" ]; then fail "$desc: printed '$(cat "$tmp/out")' despite rejecting"; fi
    grep -qF -- "$pattern" "$tmp/err" || fail "$desc: stderr lacks '$pattern': $(head -c 600 "$tmp/err")"
}

# accept_msg DESC EXPECTED_STDOUT LINE...
accept_msg() {
    local desc="$1" want="$2"
    shift 2
    lines "$@" >"$tmp/msg"
    passes "$desc" "$want" check-msg "$tmp/msg"
}

# reject_msg DESC PATTERN LINE...
reject_msg() {
    local desc="$1" pattern="$2"
    shift 2
    lines "$@" >"$tmp/msg"
    rejects "$desc" "$pattern" check-msg "$tmp/msg"
}

accept_desc() {
    local desc="$1" want="$2"
    shift 2
    lines "$@" >"$tmp/desc"
    passes "$desc" "$want" check-description "$tmp/desc"
}

reject_desc() {
    local desc="$1" pattern="$2"
    shift 2
    lines "$@" >"$tmp/desc"
    rejects "$desc" "$pattern" check-description "$tmp/desc"
}

## Declarations on a single commit

accept_msg "an area-qualified spec path" core/002-schema-validation \
    "Do a thing" "" "Because of a reason." "" "Spec: core/002-schema-validation"
accept_msg "a feature spec at the repository root" 000-project-setup \
    "Do a thing" "" "Spec: 000-project-setup"
accept_msg "a top-level slug, whose publication CI verifies" netfyr-philosophy \
    "Clarify a principle" "" "Spec: netfyr-philosophy"
accept_msg "other trailers, one continued, alongside the declaration" core/003-policies \
    "Do a thing" "" 'Fixes: 3b317b499905' ' ("Expose one-shot static policy operations")' \
    "Spec: core/003-policies" "Signed-off-by: A <a@example.com>"

reject_msg "neither declaration names both forms" "'Spec: <path>'" \
    "Do a thing" "" "Because of a reason."
grep -qF "'No-Spec: <reason>'" "$tmp/err" || fail "the missing-declaration failure omits No-Spec: <reason>"
reject_msg "an empty message" "empty" ""
reject_msg "a declaration as the only paragraph, which is the subject" "sits above the final paragraph" \
    "Spec: core/003-policies"
reject_msg "two specs in one commit" "2 Spec: declarations" \
    "Do a thing" "" "Spec: core/003-policies" "Spec: core/002-schema-validation"
reject_msg "a repeated key whose first value is empty" "2 Spec: declarations" \
    "Do a thing" "" "Spec:" "Spec: core/003-policies"
reject_msg "a trailer stranded above a later paragraph" "sits above the final paragraph" \
    "Do a thing" "" "Spec: core/003-policies" "" "One more thought."
reject_msg "a second declaration quoted mid-message" "sits above the final paragraph" \
    "Do a thing" "" "Spec: core/002-schema-validation" "" "Spec: core/003-policies"
reject_msg "prose sharing the trailer paragraph" "mixes trailers with other text" \
    "Do a thing" "" "Because of a reason." "Spec: core/003-policies"
reject_msg "a path continued onto an indented line" "continues onto an indented line" \
    "Do a thing" "" "Spec: core/003-policies" "  and more"
reject_msg "the legacy Story: trailer" "no declaration" "Do a thing" "" "Story: 003-policies"
reject_msg "a lowercase key" "as 'Spec:'" "Do a thing" "" "spec: core/003-policies"
reject_msg "space before the colon" "as 'Spec:'" "Do a thing" "" "Spec : core/003-policies"
reject_msg "no space after the colon" "single space" "Do a thing" "" "Spec:core/003-policies"
reject_msg "two spaces after the colon" "single space" "Do a thing" "" "Spec:  core/003-policies"
reject_msg "an empty Spec:" "names no spec" "Do a thing" "" "Spec:"

reject_msg "a URL" "is a URL" \
    "Do a thing" "" "Spec: https://github.com/netfyr/specs/blob/main/core/003-policies.md"
reject_msg "the .md extension" "write 'core/003-policies'" "Do a thing" "" "Spec: core/003-policies.md"
reject_msg "a bare number" "bare number" "Do a thing" "" "Spec: 003"
reject_msg "a bare issue-style number" "bare number" "Do a thing" "" "Spec: #12"
reject_msg "a title number" "title number" "Do a thing" "" "Spec: SPEC-009"
reject_msg "an uppercase path" "lowercase" "Do a thing" "" "Spec: Core/003-Policies"
reject_msg "a two-digit number" "neither a feature spec path" "Do a thing" "" "Spec: core/03-policies"
reject_msg "a nested directory" "neither a feature spec path" "Do a thing" "" "Spec: core/sub/003-policies"
reject_msg "a path with a space" "neither a feature spec path" "Do a thing" "" "Spec: core/003 policies"
reject_msg "Spec: none is not maintenance" "No-Spec: <reason>" "Tidy docs" "" "Spec: none"
reject_msg "Spec: No-Spec is not maintenance" "No-Spec: <reason>" "Tidy docs" "" "Spec: No-Spec"

## Maintenance declarations

accept_msg "maintenance with a reason" No-Spec \
    "Correct README spelling" "" "No-Spec: Correct a README spelling error; behavior is unchanged"
accept_msg "maintenance beside other trailers" No-Spec \
    "Correct README spelling" "" "No-Spec: Spelling only" "Signed-off-by: A <a@example.com>"
accept_msg "a reason continued onto an indented line" No-Spec \
    "Reformat" "" "No-Spec: Formatting only," "  produced by cargo fmt"
reject_msg "a docs: subject is no declaration" "no declaration" "docs: Correct spelling"
reject_msg "a chore: subject is no declaration" "no declaration" \
    "chore: Refresh lock file" "" "Routine refresh."
reject_msg "an empty reason" "gives no reason" "Tidy docs" "" "No-Spec:"
reject_msg "a whitespace reason" "gives no reason" "Tidy docs" "" "No-Spec:  	 "
reject_msg "a blank reason with an indented explanation" "indented continuation does not supply it" \
    "Tidy docs" "" "No-Spec:" "  Spelling only"
reject_msg "no space before the reason" "with a space after the colon" "Tidy docs" "" "No-Spec:Spelling"
reject_msg "two maintenance declarations" "2 No-Spec: declarations" \
    "Tidy docs" "" "No-Spec: Spelling only" "No-Spec: Formatting only"
reject_msg "an empty maintenance declaration beside a reason" "2 No-Spec: declarations" \
    "Tidy docs" "" "No-Spec:" "No-Spec: Spelling only"
reject_msg "both kinds of declaration" "both Spec: and No-Spec:" \
    "Tidy docs" "" "Spec: core/003-policies" "No-Spec: Spelling only"
reject_msg "maintenance beside an empty Spec:" "both Spec: and No-Spec:" \
    "Tidy docs" "" "No-Spec: Spelling only" "Spec:"
reject_msg "a stranded maintenance declaration" "sits above the final paragraph" \
    "Tidy docs" "" "No-Spec: Spelling only" "" "A later paragraph."
reject_msg "a lowercase maintenance key" "as 'No-Spec:'" "Tidy docs" "" "no-spec: Spelling only"
reject_msg "maintenance claiming completion" "cannot contain a completion reference" \
    "Tidy docs" "" "No-Spec: Spelling only" "Implements: netfyr/specs#12"
reject_msg "maintenance quoting completion in prose" "cannot contain a completion reference" \
    "Tidy docs" "" "This Implements netfyr/specs#12." "" "No-Spec: Spelling only"
reject_msg "maintenance quoting a bare completion reference" "cannot contain a completion reference" \
    "Tidy docs" "" "This implements #12." "" "No-Spec: Spelling only"
reject_msg "maintenance with completion in a comment-looking line" "cannot contain a completion reference" \
    "Tidy docs" "" "No-Spec: Spelling only" "# implements netfyr/specs#12"
reject_msg "maintenance with a malformed completion line" "malformed completion line" \
    "Tidy docs" "" "No-Spec: Spelling only" "implements no-number"

## Completion trailers

accept_msg "a completion trailer with its spec" core/003-policies \
    "Finish policies" "" "Spec: core/003-policies" "Implements: netfyr/specs#12"
accept_msg "completion beside provenance trailers" core/003-policies \
    "Finish policies" "" "Spec: core/003-policies" "Implements: netfyr/specs#12" \
    "Signed-off-by: A <a@example.com>"
accept_msg "a word that merely contains implements" core/003-policies \
    "Do a thing" "" "Reimplements #3 parsing; implements a parser." "" "Spec: core/003-policies"
reject_msg "a colonless completion line" "lacks the colon" \
    "Finish" "" "Spec: core/003-policies" "implements netfyr/specs#12"
reject_msg "no space after the completion colon" "malformed completion line" \
    "Finish" "" "Spec: core/003-policies" "Implements:netfyr/specs#12"
reject_msg "a completion line naming no repository" "does not say which repository #12 is in" \
    "Finish" "" "Spec: core/003-policies" "Implements: #12"
reject_msg "a completion line naming the implementation repository" "names netfyr/netfyr" \
    "Finish" "" "Spec: core/003-policies" "Implements: netfyr/netfyr#12"
reject_msg "a completion line with no number" "malformed completion line" \
    "Finish" "" "Spec: core/003-policies" "Implements: netfyr/specs"
reject_msg "an uppercase completion key" "with the key 'Implements:'" \
    "Finish" "" "Spec: core/003-policies" "IMPLEMENTS: netfyr/specs#12"
reject_msg "text after the reference" "text after the reference" \
    "Finish" "" "Spec: core/003-policies" "Implements: netfyr/specs#12suffix"
reject_msg "a leading zero" "is not 'Implements: netfyr/specs#N'" \
    "Finish" "" "Spec: core/003-policies" "Implements: netfyr/specs#012"
reject_msg "a final-paragraph line the board would not see" "malformed completion line" \
    "Finish" "" "Spec: core/003-policies" "Implements: the parser"
reject_msg "a completion trailer continued onto an indented line" "continues onto an indented line" \
    "Finish" "" "Spec: core/003-policies" "Implements: netfyr/specs#12" "  for real"
reject_msg "two completion lines naming the same spec" "2 completion references" \
    "Finish" "" "Spec: core/003-policies" "Implements: netfyr/specs#12" "Implements: netfyr/specs#12"
reject_msg "completion without a spec declaration" "needs exactly one valid 'Spec: <path>'" \
    "Finish" "" "Implements: netfyr/specs#12"
reject_msg "completion with a malformed spec declaration" "needs exactly one valid 'Spec: <path>'" \
    "Finish" "" "Spec: core/003-policies.md" "Implements: netfyr/specs#12"
reject_msg "completion of a top-level spec" "top-level specs end at approved" \
    "Clarify" "" "Spec: netfyr-philosophy" "Implements: netfyr/specs#23"
reject_msg "a completion reference in the subject" "outside the final-paragraph trailer" \
    "Implements netfyr/specs#12 at last" "" "Spec: core/003-policies"
reject_msg "a completion reference in prose" "outside the final-paragraph trailer" \
    "Do a thing" "" "This does not mean it implements netfyr/specs#999." "" "Spec: core/003-policies"
reject_msg "a mixed-case completion reference in prose" "outside the final-paragraph trailer" \
    "Do a thing" "" "It iMpLeMeNtS: netfyr/specs#12 eventually." "" "Spec: core/003-policies"
reject_msg "a quoted completion example" "outside the final-paragraph trailer" \
    "Do a thing" "" "For example:" "" "    Implements: netfyr/specs#12" "" "Spec: core/003-policies"
reject_msg "a completion reference in a comment-looking line" "2 completion references" \
    "Do a thing" "" "Spec: core/003-policies" "Implements: netfyr/specs#12" "# Implements: netfyr/specs#12"
reject_msg "a second reference to the same spec above the trailer" "2 completion references" \
    "Do a thing" "" "This implements netfyr/specs#12." "" "Spec: core/003-policies" "Implements: netfyr/specs#12"
reject_msg "a completion trailer stranded above a later paragraph" "outside the final-paragraph trailer" \
    "Do a thing" "" "Implements: netfyr/specs#12" "" "Spec: core/003-policies"

## Exempt commits

accept_msg "a fixup awaiting autosquash" "" "fixup! Do a thing"
accept_msg "a squash awaiting autosquash" "" "squash! Do a thing" "" "More words."
accept_msg "an amend awaiting autosquash" "" "amend! Do a thing" "" "Do a better thing"
accept_msg "a revert made by git revert" "" \
    'Revert "Do a thing"' "" "This reverts commit 0123456789abcdef0123456789abcdef01234567."
accept_msg "a revert with a reference and its own subject" "" \
    "Restore the earlier parser" "" "This reverts commit 0123456789ab (Do a thing, 2026-12-01)."
reject_msg "an ordinary subject that only mentions reverting" "no declaration" "Revert to the old parser"
reject_msg "a Merge subject outside a merge" "no declaration" "Merge two parsers"

for subject in "fixup! A topic" "squash! A topic" "amend! A topic" 'Revert "A topic"'; do
    accept_msg "explicit maintenance after $subject" No-Spec "$subject" "" "No-Spec: Spelling only"
    reject_msg "a blank reason after $subject" "gives no reason" "$subject" "" "No-Spec:"
    reject_msg "conflicting declarations after $subject" "both Spec: and No-Spec:" \
        "$subject" "" "Spec: core/003-policies" "No-Spec: Spelling only"
    reject_msg "completion hidden behind maintenance after $subject" "cannot contain a completion reference" \
        "$subject" "" "This implements netfyr/specs#12." "" "No-Spec: Spelling only"
    reject_msg "completion prose after $subject" "outside the final-paragraph trailer" \
        "$subject" "" "This implements netfyr/specs#12." "" "Spec: core/003-policies"
    reject_msg "completion prose and no declaration after $subject" "need a declaration too" \
        "$subject" "" "This implements netfyr/specs#12."
    reject_msg "completion without a spec after $subject" "needs exactly one valid 'Spec: <path>'" \
        "$subject" "" "Implements: netfyr/specs#12"
    reject_msg "a malformed completion line after $subject" "lacks the colon" \
        "$subject" "" "implements netfyr/specs#12"
    accept_msg "a checked completion after $subject" core/003-policies \
        "$subject" "" "Spec: core/003-policies" "Implements: netfyr/specs#12"
done

## What the commit-msg hook is handed

accept_msg "the comment block git appends" core/003-policies \
    "Do a thing" "" "Spec: core/003-policies" "# Please enter the commit message for your changes." \
    "# On branch main"
accept_msg "a verbose diff below the scissors line" core/003-policies \
    "Do a thing" "" "Spec: core/003-policies" "# ------------------------ >8 ------------------------" \
    "# Do not modify or remove the line above." "diff --git a/x b/x" "+This implements netfyr/specs#999." \
    "+No-Spec:" "+Spec: core/002-schema-validation"
printf 'Do a thing\r\n\r\nSpec: core/003-policies\r\n' >"$tmp/msg"
passes "a message with CRLF line endings" core/003-policies check-msg "$tmp/msg"

work="$tmp/hookrepo"
git init -q -b main "$work" || { echo "FAIL: git init failed" >&2; exit 1; }
git -C "$work" config core.commentChar ';'
lines "Do a thing" "" "Spec: core/003-policies" "; Please enter the commit message" \
    "; ------------------------ >8 ------------------------" "+Spec: core/002-schema-validation" >"$tmp/msg"
(cd "$work" && "$checker" check-msg "$tmp/msg") >"$tmp/out" 2>"$tmp/err" \
    || fail "a configured comment character was not honored: $(cat "$tmp/err")"
git -C "$work" config --unset core.commentChar

git -C "$work" commit -q --allow-empty -m "Base" -m "No-Spec: Fixture"
git -C "$work" switch -q -c topic
git -C "$work" commit -q --allow-empty -m "Topic" -m "No-Spec: Fixture"
git -C "$work" switch -q main
git -C "$work" commit -q --allow-empty -m "Main" -m "No-Spec: Fixture"
git -C "$work" merge -q --no-ff --no-commit topic >/dev/null 2>&1
git -C "$work" rev-parse -q --verify MERGE_HEAD >/dev/null || fail "the fixture merge left no MERGE_HEAD"
lines "Merge branch 'topic'" >"$tmp/msg"
(cd "$work" && "$checker" check-msg "$tmp/msg") >"$tmp/out" 2>"$tmp/err" \
    || fail "a merge in progress was not exempt: $(cat "$tmp/err")"
lines "Merge branch 'topic'" "" "It implements netfyr/specs#12." >"$tmp/msg"
if (cd "$work" && "$checker" check-msg "$tmp/msg") >/dev/null 2>&1; then
    fail "a merge in progress hid a completion reference"
fi
git -C "$work" commit -q --no-verify -m "Merge branch 'topic'"
lines "Merge branch 'topic'" "" "Resolve conflicts differently." >"$tmp/msg"
(cd "$work" && "$checker" check-msg "$tmp/msg") >"$tmp/out" 2>"$tmp/err" \
    || fail "amending a merge lost its exemption: $(cat "$tmp/err")"
git -C "$work" commit -q --allow-empty -m "After" -m "No-Spec: Fixture"
lines "Merge two parsers" >"$tmp/msg"
if (cd "$work" && "$checker" check-msg "$tmp/msg") >/dev/null 2>&1; then
    fail "a Merge subject on top of an ordinary commit was exempt"
fi

## Pull request descriptions

accept_desc "a description ending in the spec trailer" core/003-policies \
    "Teach the loader about tiers." "" "Spec: core/003-policies"
accept_desc "a description that is only the trailer block" core/003-policies "Spec: core/003-policies"
accept_desc "a maintenance description" No-Spec "Maintenance only." "" "No-Spec: Correct README spelling"
accept_desc "a Markdown heading, which reads as a comment" core/003-policies \
    "# Summary" "" "Teach the loader about tiers." "" "Spec: core/003-policies"
accept_desc "a completion trailer in the description" core/003-policies \
    "Finish policies." "" "Spec: core/003-policies" "Implements: netfyr/specs#12"
reject_desc "an exempt-looking description without a declaration" "no declaration" "Merge a maintenance change"
reject_desc "an autosquash-looking description" "no declaration" "fixup! Something"
reject_desc "an empty description" "empty" ""
reject_desc "a description whose trailer sits above a later paragraph" "sits above the final paragraph" \
    "Spec: core/003-policies" "" "Thanks for reviewing."
reject_desc "a maintenance description claiming completion" "cannot contain a completion reference" \
    "Maintenance." "" "No-Spec: Correct README spelling" "Implements: netfyr/specs#12"
reject_desc "a description quoting completion in prose" "outside the final-paragraph trailer" \
    "This implements netfyr/specs#12." "" "Spec: core/003-policies"
reject_desc "a description with two specs" "a pull request names exactly one spec" \
    "Work." "" "Spec: core/003-policies" "Spec: core/002-schema-validation"
printf 'Teach the loader about tiers.\r\n\r\nSpec: core/003-policies\r\n' >"$tmp/desc"
passes "a description with CRLF line endings, as GitHub sends it" core/003-policies \
    check-description "$tmp/desc"

## Commit ranges and pull requests

work="$tmp/work"
git init -q -b main "$work" || { echo "FAIL: git init failed" >&2; exit 1; }
commit() { lines "$@" | git -C "$work" commit -q --allow-empty --no-verify --cleanup=verbatim -F -; }
tip() { git -C "$work" rev-parse HEAD; }
reset_to() { git -C "$work" reset -q --hard "$1"; }

range_passes() { checker_dir="$work" passes "$@"; }
range_rejects() { checker_dir="$work" rejects "$@"; }

# pr_passes DESC EXPECTED RANGE DESCRIPTION_LINE...
pr_passes() {
    local desc="$1" want="$2" range="$3"
    shift 3
    lines "$@" >"$tmp/desc"
    range_passes "$desc" "$want" check-pr --description "$tmp/desc" "$range"
}

# pr_rejects DESC PATTERN RANGE DESCRIPTION_LINE...
pr_rejects() {
    local desc="$1" pattern="$2" range="$3"
    shift 3
    lines "$@" >"$tmp/desc"
    range_rejects "$desc" "$pattern" check-pr --description "$tmp/desc" "$range"
}

commit "Base" "" "No-Spec: Fixture"
base="$(tip)"

range_rejects "an empty range" "no commits in" check-range "$base..$base"
pr_rejects "a pull request with no commits" "no commits in" "$base..$base" "Spec: core/003-policies"
range_rejects "a bogus range" "is not a revision range" check-range "no-such-ref..HEAD"
range_rejects "an option in place of a range" "is not a revision range" check-range -- --all

commit "First" "" "Spec: core/003-policies"
commit "Second" "" "Spec: core/003-policies"
range_passes "every commit naming one spec" core/003-policies check-range "$base..HEAD"
pr_passes "a description naming the commits' spec" core/003-policies "$base..HEAD" \
    "Work on policies." "" "Spec: core/003-policies"
pr_rejects "a description naming another spec" \
    "the description declares 'Spec: core/002-schema-validation', but the commits declare 'Spec: core/003-policies'" \
    "$base..HEAD" "Work on policies." "" "Spec: core/002-schema-validation"
pr_rejects "a feature branch described as maintenance" "the description declares No-Spec" \
    "$base..HEAD" "Work on policies." "" "No-Spec: Only maintenance"
pr_rejects "a declaration only in the title" "no declaration" "$base..HEAD" "Work on policies."

feature="$(tip)"
commit "Tidy" "" "No-Spec: Correct spelling without changing behavior"
range_passes "maintenance beside one spec" core/003-policies check-range "$base..HEAD"
pr_passes "a mixed branch described by its spec" core/003-policies "$base..HEAD" "Spec: core/003-policies"

commit "Third" "" "Spec: core/002-schema-validation"
range_rejects "commits naming two specs" "core/003-policies in" check-range "$base..HEAD"
grep -qF "core/002-schema-validation in" "$tmp/err" || fail "the mixed-spec failure omits the second spec"
commit "Unreferenced" "" "no trailer here"
range_rejects "a range containing an undeclared commit" "no declaration" check-range "$base..HEAD"
reset_to "$feature"

maintenance_base="$(tip)"
commit "Tidy docs" "" "No-Spec: Correct README spelling"
commit "Normalize whitespace" "" "No-Spec: Formatting only"
range_passes "a maintenance-only range" No-Spec check-range "$maintenance_base..HEAD"
pr_passes "a maintenance-only pull request" No-Spec "$maintenance_base..HEAD" "No-Spec: Spelling and formatting"
pr_rejects "a maintenance-only pull request described with a spec" "the description declares 'Spec: core/003-policies'" \
    "$maintenance_base..HEAD" "Spec: core/003-policies"

exempt_base="$(tip)"
commit "fixup! Tidy docs"
range_passes "a range of exempt commits only" "" check-range "$exempt_base..HEAD"
pr_rejects "an exempt-only pull request without a declaration" "no declaration" "$exempt_base..HEAD" "Squash later."
pr_passes "an exempt-only pull request described as maintenance" No-Spec "$exempt_base..HEAD" "No-Spec: Fold a fix"
pr_passes "an exempt-only pull request described with a spec" core/003-policies "$exempt_base..HEAD" \
    "Spec: core/003-policies"
pr_rejects "a description claiming completion no commit carries" "the description alone cannot declare completion" \
    "$exempt_base..HEAD" "Spec: core/003-policies" "Implements: netfyr/specs#12"

# Completion: one closer at most, and it is the last spec-bearing commit.
reset_to "$feature"
closer_base="$(tip)"
commit "Close it" "" "Spec: core/003-policies" "Implements: netfyr/specs#12"
range_passes "a range whose last commit completes the spec" core/003-policies check-range "$closer_base..HEAD"
pr_passes "a description repeating the completion trailer" core/003-policies "$closer_base..HEAD" \
    "Spec: core/003-policies" "Implements: netfyr/specs#12"
pr_passes "a completing pull request whose description omits completion" core/003-policies \
    "$closer_base..HEAD" "Spec: core/003-policies"
pr_rejects "a description naming another completion" "does not match 'Implements: netfyr/specs#12'" \
    "$closer_base..HEAD" "Spec: core/003-policies" "Implements: netfyr/specs#13"
closed="$(tip)"

commit "Tidy" "" "No-Spec: Correct spelling without changing behavior"
commit "fixup! Close it"
commit "amend! First" "" "First, reworded" "" "Spec: core/003-policies"
range_passes "maintenance and exemptions after the closer" core/003-policies check-range "$closer_base..HEAD"
reset_to "$closed"

commit "Close it again" "" "Spec: core/003-policies" "Implements: netfyr/specs#12"
range_rejects "two completing commits" "at most one commit can carry an Implements: trailer" check-range "$closer_base..HEAD"
grep -qF "Close it again" "$tmp/err" && grep -qF '("Close it")' "$tmp/err" \
    || fail "the duplicate-closer failure does not name both commits: $(cat "$tmp/err")"
reset_to "$closed"

commit "amend! Close it" "" "Close it" "" "Spec: core/003-policies" "Implements: netfyr/specs#12"
range_rejects "an autosquash commit carrying a second closer" "at most one commit can carry an Implements: trailer" \
    check-range "$closer_base..HEAD"
reset_to "$closed"

commit "More work" "" "Spec: core/003-policies"
range_rejects "spec-bearing work after the closer" "completes the spec, but" check-range "$closer_base..HEAD"
grep -qF '("More work") references a spec after it' "$tmp/err" \
    || fail "the closer-order failure does not name the later commit: $(cat "$tmp/err")"
reset_to "$closed"

# An otherwise exempt commit with an accepted completion trailer counts as spec-bearing.
reset_to "$feature"
commit "amend! Second" "" "Second, finished" "" "Spec: core/003-policies" "Implements: netfyr/specs#12"
range_passes "an exempt commit closing the spec" core/003-policies check-range "$closer_base..HEAD"
commit "Later" "" "Spec: core/003-policies"
range_rejects "spec work after an exempt closer" "completes the spec, but" check-range "$closer_base..HEAD"
reset_to "$feature"
commit "amend! Second" "" "Second, retargeted" "" "Spec: core/002-schema-validation"
range_rejects "an exempt commit naming another spec" "instead they reference 2 specs" check-range "$base..HEAD"
reset_to "$feature"

# Genuine merges, built directly so their messages are exactly what is checked.
merge_parent="$(tip)"
merge_tree="$(git -C "$work" rev-parse 'HEAD^{tree}')"
merge_commit() {
    lines "$@" | git -C "$work" commit-tree "$merge_tree" -p "$merge_parent" -p "$base"
}
merged="$(merge_commit "Combine the histories")"
range_passes "a merge with a custom subject" "" check-range "$merge_parent..$merged"
merged="$(merge_commit "Combine the histories" "" "No-Spec: Reconcile maintenance branches")"
range_passes "a merge declaring maintenance" No-Spec check-range "$merge_parent..$merged"
merged="$(merge_commit "Combine the histories" "" "No-Spec:")"
range_rejects "a merge with a blank maintenance reason" "gives no reason" check-range "$merge_parent..$merged"
merged="$(merge_commit "Combine the histories" "" "This implements netfyr/specs#12.")"
range_rejects "a merge hiding a completion reference" "outside the final-paragraph trailer" \
    check-range "$merge_parent..$merged"
merged="$(merge_commit "Combine the histories" "" "It IMPLEMENTS #12." "" "No-Spec: Reconcile branches")"
range_rejects "a merge hiding completion behind maintenance" "cannot contain a completion reference" \
    check-range "$merge_parent..$merged"
merged="$(merge_commit "Combine the histories" "" "Spec: core/003-policies" "Implements: netfyr/specs#12")"
range_passes "a merge carrying a checked completion" core/003-policies check-range "$merge_parent..$merged"
git -C "$work" reset -q --hard "$merged"
commit "Afterwards" "" "Spec: core/003-policies"
range_rejects "spec work after a closing merge" "completes the spec, but" check-range "$merge_parent..HEAD"
reset_to "$feature"

printf 'x\n' >"$work/file"
git -C "$work" add file
commit "Add a file" "" "Spec: core/003-policies"
git -C "$work" revert --no-edit HEAD >/dev/null 2>&1 || fail "git revert failed in the fixture"
range_passes "a commit made by git revert" "" check-range "HEAD~1..HEAD"
reset_to "$feature"

## Resolution against netfyr/specs, the board and GitHub

www="$tmp/www"
pulls="$www/api/repos/netfyr/specs/pulls"
mkdir -p "$www/raw" "$pulls"

for spec in core/003-policies core/002-schema-validation core/201-lease core/202-draft \
    core/204-modified core/205-unmerged core/206-incomplete core/207-flaky core/208-paged \
    core/209-elsewhere core/210-nopr netfyr-philosophy notes; do
    mkdir -p "$(dirname "$www/raw/$spec.md")"
    printf '# %s\n' "$spec" >"$www/raw/$spec.md"
done

# github_pr NUMBER MERGED BASE_BRANCH CHANGED_FILES FILENAME:STATUS...
github_pr() {
    local number="$1" merged="$2" branch="$3" changed="$4" entry files="" sep="" merged_at=null
    shift 4
    if [ "$merged" = true ]; then merged_at='"2026-10-08T14:08:32Z"'; fi
    printf '{"number": %s, "state": "closed", "merged": %s, "merged_at": %s, "changed_files": %s,
 "base": {"ref": "%s", "repo": {"full_name": "netfyr/specs", "default_branch": "main"}}}\n' \
        "$number" "$merged" "$merged_at" "$changed" "$branch" >"$pulls/$number.json"
    mkdir -p "$pulls/$number"
    for entry in "$@"; do
        files+="$sep{\"filename\": \"${entry%:*}\", \"status\": \"${entry##*:}\"}"
        sep=", "
    done
    printf '[%s]\n' "$files" >"$pulls/$number/files"
}
github_pr 12 true main 1 core/003-policies.md:added
github_pr 83 true main 1 core/201-lease.md:added
github_pr 90 true main 1 core/201-lease.md:modified
github_pr 95 false main 1 core/202-draft.md:added
github_pr 96 true main 1 core/204-modified.md:modified
github_pr 97 false main 1 core/205-unmerged.md:added
github_pr 98 true main 2 core/206-incomplete.md:added
printf '502\n' >"$pulls/99.status"
github_pr 100 true main 2 notes.md:added
printf '<{base}/api/repos/netfyr/specs/pulls/100/files?page=2>; rel="next"\n' >"$pulls/100/files.link"
printf '[{"filename": "core/208-paged.md", "status": "added"}]\n' >"$pulls/100/files@2"
github_pr 101 true draft 1 core/209-elsewhere.md:added

feature_entry() {
    printf '{"id": "%s", "namespace": "netfyr/specs", "kind": "feature", "specPath": "%s.md", "pr": %s, "prState": "%s"}' \
        "$1" "$2" "$3" "$4"
}
{
    printf '{"at": "2026-12-16T08:00:00Z", "stale": false, "next": null, "specs": [\n'
    feature_entry lease core/201-lease 83 merged; printf ',\n'
    feature_entry policies core/003-policies 12 merged; printf ',\n'
    printf '{"id": "schema", "namespace": "netfyr/specs", "kind": "feature", "specPath": "core/002-schema-validation.md", "pr": 11, "prState": "merged", "superseded": true},\n'
    printf '{"id": "philosophy", "namespace": "netfyr/specs", "kind": "top-level", "specPath": "netfyr-philosophy.md", "pr": 23, "prState": "merged"},\n'
    feature_entry draft core/202-draft 95 open; printf ',\n'
    feature_entry modified core/204-modified 96 merged; printf ',\n'
    feature_entry unmerged core/205-unmerged 97 merged; printf ',\n'
    feature_entry incomplete core/206-incomplete 98 merged; printf ',\n'
    feature_entry flaky core/207-flaky 99 merged; printf ',\n'
    feature_entry paged core/208-paged 100 merged; printf ',\n'
    feature_entry elsewhere core/209-elsewhere 101 merged; printf ',\n'
    printf '{"id": "nopr", "namespace": "netfyr/specs", "kind": "feature", "specPath": "core/210-nopr.md", "pr": null, "prState": null},\n'
    printf '{"id": "foreign", "namespace": "other/specs", "kind": "feature", "specPath": "core/201-lease.md", "pr": 5, "prState": "merged"},\n'
    printf '{"id": "unpublished", "namespace": "netfyr/specs", "kind": "feature", "specPath": null, "pr": null, "prState": null}\n'
    printf ']}\n'
} >"$www/board.json"
sed 's/"stale": false/"stale": true/' "$www/board.json" >"$www/board-stale.json"
sed 's/"stale": false, //' "$www/board.json" >"$www/board-unknown.json"
sed 's/"specs": \[/&\n{"id": "twin", "namespace": "netfyr\/specs", "kind": "feature", "specPath": "core\/201-lease.md", "pr": 84, "prState": "merged"},/' \
    "$www/board.json" >"$www/board-ambiguous.json"
# The same board split over two pages, with the lease spec on the second.
python3 - "$www" <<'EOF' || fail "could not prepare the paged board"
import json, sys
www = sys.argv[1]
board = json.load(open(f"{www}/board.json"))
first = [s for s in board["specs"] if s["id"] == "policies"]
rest = [s for s in board["specs"] if s["id"] != "policies"]
json.dump(dict(board, specs=first, next="/board-page2.json"), open(f"{www}/board-page1.json", "w"))
json.dump(dict(board, specs=rest), open(f"{www}/board-page2.json", "w"))
EOF

python3 "$fake_http" "$www" "$tmp/port" "$tmp/requests" 2>"$tmp/http.err" &
server=$!
for _ in $(seq 100); do
    if [ -s "$tmp/port" ]; then break; fi
    sleep 0.05
done
[ -s "$tmp/port" ] || { echo "FAIL: the fake HTTP server did not start: $(cat "$tmp/http.err")" >&2; exit 1; }
base_url="http://127.0.0.1:$(cat "$tmp/port")"
export NETFYR_SPECS_RAW="$base_url/raw" NETFYR_GITHUB_API="$base_url/api" NETFYR_BOARD_API="$base_url/board.json"

verified_accept() { local desc="$1" want="$2"; shift 2; lines "$@" >"$tmp/msg"
    passes "$desc" "$want" check-msg --verify "$tmp/msg"; }
verified_reject() { local desc="$1" pattern="$2"; shift 2; lines "$@" >"$tmp/msg"
    rejects "$desc" "$pattern" check-msg --verify "$tmp/msg"; }

verified_accept "a spec that exists" core/003-policies "Do a thing" "" "Spec: core/003-policies"
verified_reject "a dangling reference" "core/404-ghost.md does not exist in the specs repository" \
    "Do a thing" "" "Spec: core/404-ghost"
verified_accept "a published top-level spec" netfyr-philosophy "Clarify" "" "Spec: netfyr-philosophy"
verified_reject "a root file the board does not list as top-level" "is not a published top-level spec" \
    "Clarify" "" "Spec: notes"
verified_reject "an unverified feature slug" "policies.md does not exist" "Do a thing" "" "Spec: policies"

: >"$tmp/requests"
verified_accept "maintenance, which resolves nothing" No-Spec "Tidy" "" "No-Spec: Spelling only"
[ ! -s "$tmp/requests" ] || fail "maintenance looked something up: $(cat "$tmp/requests")"

verified_accept "a completion trailer naming the original publication" core/201-lease \
    "Finish" "" "Spec: core/201-lease" "Implements: netfyr/specs#83"
verified_reject "a revision PR in place of the original" "to its original publication netfyr/specs#83, not #90" \
    "Finish" "" "Spec: core/201-lease" "Implements: netfyr/specs#90"
grep -qF "modified core/201-lease.md rather than adding it" "$tmp/err" \
    || fail "GitHub was not asked independently about the revision PR: $(cat "$tmp/err")"
verified_reject "a completion trailer for another spec" "maps core/003-policies to its original publication netfyr/specs#12" \
    "Finish" "" "Spec: core/003-policies" "Implements: netfyr/specs#83"
verified_reject "an unmerged publication" "was not merged" "Finish" "" "Spec: core/202-draft" "Implements: netfyr/specs#95"
verified_reject "a PR that only modified the spec" "modified core/204-modified.md rather than adding it" \
    "Finish" "" "Spec: core/204-modified" "Implements: netfyr/specs#96"
verified_reject "a PR the board calls merged but GitHub does not" "netfyr/specs#97 was not merged" \
    "Finish" "" "Spec: core/205-unmerged" "Implements: netfyr/specs#97"
verified_reject "an incomplete file listing" "listed 1 of the 2 files" \
    "Finish" "" "Spec: core/206-incomplete" "Implements: netfyr/specs#98"
verified_reject "an unverifiable response" "returned HTTP 502" \
    "Finish" "" "Spec: core/207-flaky" "Implements: netfyr/specs#99"
verified_accept "a file listing spread over two pages" core/208-paged \
    "Finish" "" "Spec: core/208-paged" "Implements: netfyr/specs#100"
verified_reject "a PR merged outside the default branch" "merged into netfyr/specs draft" \
    "Finish" "" "Spec: core/209-elsewhere" "Implements: netfyr/specs#101"
verified_reject "a spec the board records no publication for" "records no publication PR" \
    "Finish" "" "Spec: core/210-nopr" "Implements: netfyr/specs#102"
verified_reject "a completion trailer for a spec that does not exist" "core/404-ghost.md does not exist" \
    "Finish" "" "Spec: core/404-ghost" "Implements: netfyr/specs#83"
NETFYR_BOARD_API="$base_url/board-stale.json" verified_reject "stale board metadata" "stale" \
    "Finish" "" "Spec: core/201-lease" "Implements: netfyr/specs#83"
NETFYR_BOARD_API="$base_url/board-ambiguous.json" verified_reject "an ambiguous board mapping" "ambiguous" \
    "Finish" "" "Spec: core/201-lease" "Implements: netfyr/specs#83"
NETFYR_BOARD_API="$base_url/no-board.json" verified_reject "an unreachable board" "cannot verify" \
    "Finish" "" "Spec: core/201-lease" "Implements: netfyr/specs#83"

: >"$tmp/requests"
GITHUB_TOKEN=secret verified_accept "a token-authenticated completion check" core/201-lease \
    "Finish" "" "Spec: core/201-lease" "Implements: netfyr/specs#83"
grep -q '^/api/.* auth$' "$tmp/requests" || fail "GITHUB_TOKEN was not sent to the GitHub API"
if grep -v '^/api/' "$tmp/requests" | grep -q ' auth$'; then fail "GITHUB_TOKEN was sent outside the GitHub API"; fi

reset_to "$feature"
ghost_base="$(tip)"
commit "Haunt" "" "Spec: core/404-ghost"
range_rejects "a pull request referencing a missing spec" "core/404-ghost.md does not exist in the specs repository" \
    check-range --verify "$ghost_base..HEAD"
reset_to "$feature"
commit "Close it" "" "Spec: core/003-policies" "Implements: netfyr/specs#12"
pr_passes "a verified completing pull request" core/003-policies "$closer_base..HEAD" \
    "Spec: core/003-policies" "Implements: netfyr/specs#12"
lines "Spec: core/003-policies" "Implements: netfyr/specs#12" >"$tmp/desc"
range_passes "CI's own invocation" core/003-policies check-pr --verify --description "$tmp/desc" "$closer_base..HEAD"
reset_to "$feature"
commit "Close it" "" "Spec: core/003-policies" "Implements: netfyr/specs#83"
lines "Spec: core/003-policies" "Implements: netfyr/specs#83" >"$tmp/desc"
range_rejects "a verified pull request completing with the wrong PR" "maps core/003-policies to its original publication" \
    check-pr --verify --description "$tmp/desc" "$closer_base..HEAD"
reset_to "$feature"

## Trailers derived from the board

passes "trailers for partial work" "Spec: core/201-lease" trailers --repo netfyr/specs core/201-lease
passes "trailers for the completing commit" "$(lines "Spec: core/201-lease" "Implements: netfyr/specs#83")" \
    trailers --repo netfyr/specs --complete core/201-lease
passes "a supplied original publication" "$(lines "Spec: core/201-lease" "Implements: netfyr/specs#83")" \
    trailers --repo netfyr/specs --implements netfyr/specs#83 core/201-lease
passes "the namespace selected by --repo" "$(lines "Spec: core/201-lease" "Implements: other/specs#5")" \
    trailers --repo other/specs --complete core/201-lease
passes "a top-level spec" "Spec: netfyr-philosophy" trailers --repo netfyr/specs netfyr-philosophy
NETFYR_BOARD_API="$base_url/board-page1.json" passes "a board page after the first" \
    "$(lines "Spec: core/201-lease" "Implements: netfyr/specs#83")" trailers --repo netfyr/specs --complete core/201-lease
passes "partial work on an unmerged publication" "Spec: core/202-draft" trailers --repo netfyr/specs core/202-draft
grep -qF "no merged publication" "$tmp/err" || fail "partial work on an unmerged publication gave no warning"
passes "a superseded spec" "Spec: core/002-schema-validation" trailers --repo netfyr/specs core/002-schema-validation
grep -qF "superseded" "$tmp/err" || fail "a superseded spec gave no warning"

rejects "a revision PR supplied as the completion" "the board maps it to netfyr/specs#83" \
    trailers --repo netfyr/specs --implements netfyr/specs#90 core/201-lease
rejects "a completion naming the implementation repository" "the board maps it to netfyr/specs#83" \
    trailers --repo netfyr/specs --implements netfyr/netfyr#83 core/201-lease
rejects "a completion for another spec" "the board maps it to netfyr/specs#12" \
    trailers --repo netfyr/specs --implements netfyr/specs#83 core/003-policies
rejects "a bare completion number" "takes OWNER/REPO#N" trailers --repo netfyr/specs --implements '#83' core/201-lease
rejects "a spec the board does not list" "lists no netfyr/specs spec at core/404-ghost.md" \
    trailers --repo netfyr/specs core/404-ghost
rejects "the implementation repository as the spec repository" "lists no netfyr/netfyr spec" \
    trailers --repo netfyr/netfyr --complete core/201-lease
rejects "completing an unmerged publication" "has not merged" trailers --repo netfyr/specs --complete core/202-draft
rejects "completing a top-level spec" "top-level specs end at approved" \
    trailers --repo netfyr/specs --complete netfyr-philosophy
rejects "completing a spec with no recorded publication" "records no publication PR" \
    trailers --repo netfyr/specs --complete core/210-nopr
rejects "a non-canonical path" "write 'core/201-lease'" trailers --repo netfyr/specs core/201-lease.md
rejects "a malformed repository" "takes OWNER/REPO" trailers --repo specs core/201-lease
NETFYR_BOARD_API="$base_url/board-stale.json" rejects "stale board metadata" "stale" \
    trailers --repo netfyr/specs --complete core/201-lease
NETFYR_BOARD_API="$base_url/board-unknown.json" rejects "board metadata of unknown freshness" "whether its metadata is current" \
    trailers --repo netfyr/specs core/201-lease
NETFYR_BOARD_API="$base_url/board-ambiguous.json" rejects "an ambiguous board mapping" "ambiguous" \
    trailers --repo netfyr/specs core/201-lease
NETFYR_BOARD_API="$base_url/no-board.json" rejects "an unreachable board" "404" \
    trailers --repo netfyr/specs core/201-lease
run trailers core/201-lease
[ $? -eq 2 ] || fail "trailers without --repo did not fail as a usage error"

trailer_block="$("$checker" trailers --repo netfyr/specs --complete core/201-lease)"
lines "Lease addresses" "" "Explain the change." "" 'Fixes: 0123456789ab ("Add leases")' \
    "$trailer_block" "Signed-off-by: A <a@example.com>" >"$tmp/msg"
parsed="$(git interpret-trailers --parse <"$tmp/msg")"
grep -qxF "Spec: core/201-lease" <<<"$parsed" && grep -qxF "Implements: netfyr/specs#83" <<<"$parsed" \
    || fail "git interpret-trailers did not parse the derived trailers: $parsed"
passes "a message built from the derived trailers" core/201-lease check-msg --verify "$tmp/msg"

## Tracing a spec through history

trace="$tmp/trace"
git init -q -b main "$trace" || { echo "FAIL: git init failed" >&2; exit 1; }
trace_commit() { lines "$@" | git -C "$trace" commit -q --allow-empty --no-verify --cleanup=verbatim -F -; }
trace_commit "Start" "" "No-Spec: Fixture"
trace_base="$(git -C "$trace" rev-parse HEAD)"
trace_commit "Partial policies" "" "Spec: core/003-policies"
trace_commit "A longer slug" "" "Spec: core/003-policies-v2"
trace_commit "Reformat policy code" "" "No-Spec: Reformat code added for Spec: core/003-policies"
trace_commit "Other work" "" "Spec: core/002-schema-validation" "Signed-off-by: A <a@example.com>"
trace_commit "Finish policies" "" "Spec: core/003-policies" "Implements: netfyr/specs#12" \
    "Signed-off-by: A <a@example.com>"
found="$(git -C "$trace" log --format=%s --grep='^Spec: core/003-policies$' | paste -sd'|')"
[ "$found" = "Finish policies|Partial policies" ] \
    || fail "git log --grep for the Spec: trailer found '$found'"

exit "$status"
