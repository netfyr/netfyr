# Contributing to netfyr

## How work is organized

Choose work and coordinate with the assigned implementers on the
[core planning page](https://specs.netfyr.io/roadmap?ns=netfyr%2Fspecs).
Read the governing spec, its dependencies and the applicable top-level rules at
the merged revision in [netfyr/specs](https://github.com/netfyr/specs). Check
which dependencies have landed in code and raise missing ones with their owners.
Each feature PR advances one spec. A spec can take several PRs to complete.

Propose new behavior or revise requirements in SpecDoc. A board draft can be
ahead of the published requirements. Use the merged text to assess the
implementation. See [Contributing specifications](https://github.com/netfyr/specs/blob/main/CONTRIBUTING.md)
and the [development guide](https://netfyr.io/development/).

## Licensing contributions

Contributions intentionally submitted for inclusion in this repository are
licensed under the Apache License, Version 2.0, unless you explicitly state
otherwise. You must have the right to submit the contribution under those terms.
Identify separately licensed material and retain its license and attribution
notices.

Sign off each authored commit under the
[Developer Certificate of Origin 1.1](https://developercertificate.org/) using
`git commit -s`.

## Development workflow

Use Linux, Git, Make and a Rust toolchain that supports the workspace's
[edition and minimum Rust version](Cargo.toml). Work in the library that owns
the behavior. Add a new crate to the workspace members when the feature needs one.

```sh
cargo build                    # compile the workspace
cargo test                     # Rust unit, integration and documentation tests
make test                      # build and run the host shell checks
make test TAGS=build,meta       # shell checks tagged build OR meta
make test TAGS=meta+policy      # shell checks tagged meta AND policy
make fmt                       # format
make clippy                    # lint
make hooks                     # install the git hooks (do this once)
```

`make hooks` needs [pre-commit](https://pre-commit.com) and Python 3 on your
`PATH`. The [hook configuration](.pre-commit-config.yaml) runs
`cargo fmt --check` on commits that touch Rust, checks the spec declaration of
every commit message, and runs Clippy before pushes that touch Rust. If you
installed the hooks before the message check existed, run `make hooks` again.
An existing hook of any of these types still runs as `<hook>.legacy`.

## Code conventions

Rust 2024 edition. Code is formatted with `cargo fmt` and must be clippy-clean.

Crates inherit shared metadata from the workspace rather than restating it:

```toml
[package]
name = "netfyr-example"
edition.workspace = true
version.workspace = true
license.workspace = true
rust-version.workspace = true
repository.workspace = true
```

### Dependency policy

Only add an external dependency when implementing the functionality yourself would be
unreasonable. `rtnetlink` for netlink, `clap` for CLI parsing, and `tokio` for async are
the kind of thing that qualifies. A date formatter or an argument splitter is not.

Prefer the standard library. When two crates do the same job, take the one with fewer
transitive dependencies. Every dependency costs build time, binary size, audit surface,
and a supply chain you now depend on.

For low-level networking, check the [rust-netlink crates](https://github.com/rust-netlink)
and [Nispor](https://github.com/nispor/nispor) before writing a local adapter.
Document the API gap if you need one. Justify each dependency in a manifest
comment explaining what the standard library lacks.

```toml
# socket2: sets SO_BINDTODEVICE, which tokio's UdpSocket does not expose.
socket2 = "0.5"
```

## Tests

Unit tests are `#[cfg(test)]` modules inside the source file they cover. They test
parsing, validation, data structure invariants, and pure functions. They must not depend
on external tools, network namespaces, or built binaries.

Use Rust integration tests in a crate's `tests/` directory to exercise its public
API. Host shell tests in `tests/*.sh` cover the build, repository conventions,
the shell runner and the spec-reference checks. The spec-reference tests need
Python 3, and the hook test needs pre-commit.

For backend changes that affect Linux networking, build the backend probe and
run the pytest acceptance suite in a disposable VM. The suite checks kernel
state independently with `ip`. Keep the results outside the guest before
rollback. The [backend acceptance guide](tests/integration/coverage.md) lists
the prerequisites, commands and covered requirements.

### Writing a shell test

Name the script for the behavior it checks, as in `workspace-builds.sh`.
The runner reads tags from a comment within the first ten lines.

```bash
#!/bin/bash
# tags: build meta
```

Choose tags that describe what the test exercises. An unfiltered run includes
untagged scripts. If a filter matches nothing, the runner prints
`no tests matched` and exits successfully. Check the selection before
reporting a focused run.

The runner executes every `tests/*.sh`, so shared helper files must not live directly in
`tests/` or they will be run as tests. Put them in `tests/lib/` and source them.

Locate built binaries through `NETFYR_TARGET_DIR`. The
[shell runner](scripts/run-tests.sh) exports Cargo's resolved target directory,
including any `CARGO_TARGET_DIR` or `build.target-dir` override. For a direct
run against a default build, a test can fall back to the repository's `target/`.

### No skipping

If a prerequisite is missing, fail. Print `FAIL: ...` to stderr and exit 1:

```bash
command -v unshare >/dev/null || { echo "FAIL: unshare not available" >&2; exit 1; }
```

Never `exit 0` on a missing prerequisite. A skipped test looks identical to a passing one
in CI, so a missing dependency stays invisible until something breaks in production.

### Bug fixes

Reproduce first. Write a test that exercises the buggy code path and fails on the wrong
behavior; a compilation error is never a valid reproduction. Confirm it fails for the
right reason, then fix it, then confirm it passes.

Use an integration test for bugs spanning several components or reported as a sequence of
steps. Reserve unit tests for verifying a single function.

## Submitting changes

Use imperative subjects. Split work into commits that a reviewer can assess
individually. Explain the problem, what changes and any compatibility limits
in the commit messages and PR description.

For a regression with a known introducing commit, add
`Fixes: HASH12 ("COMMIT SUBJECT")` to the fix commit, using the 12-character
hash and subject of the commit that introduced the bug.

Before opening a PR, run `cargo fmt --check`, `cargo test`, `make test` and
`make clippy`. Keep verification checklists, commands, results and gaps in
chat or separate review evidence. Update the affected documentation.

Add a `CHANGELOG.md` entry under `## [Unreleased]` for behavior or
compatibility changes that users or packagers would notice, including those
from dependency updates. Leave out routine dependency refreshes and
contributor-only maintenance. Name the governing spec's path, if any, in
parentheses so readers can find the requirements behind the entry.

### Declaring the spec

End each commit message with exactly one declaration in its final paragraph,
alongside any other trailers:

- `Spec: <path>` for work that implements or changes a requirement. Use the
  published path without `.md`, such as `core/005-reconciliation`. A
  root-level top-level spec uses its slug, such as `netfyr-philosophy`.
- `No-Spec: <reason>` for maintenance that preserves behavior and implements
  no requirement, such as a spelling fix, formatting or a refactor. Give the
  reason on the same line. Reviewers check that it matches the diff, and the
  top-level rules still apply.

```
Accept CIDR strings in reconciliation

Library callers can supply an IPv4 address as a CIDR string. Match it
to the equivalent typed address when planning changes.

Spec: core/005-reconciliation
Signed-off-by: A U Thor <author@example.com>
```

```
Correct a README spelling error

No-Spec: Spelling only; behavior is unchanged
Signed-off-by: A U Thor <author@example.com>
```

A `docs:` or `chore:` subject, `Spec: none` or the paths a change touches do
not replace the declaration. Merge commits, commits made by `git revert`, and
`fixup!`, `squash!` and `amend!` commits may omit it unless they contain a
completion reference. A declaration they do carry is still checked.

A PR advances at most one spec. Its commits referencing a spec all name that
spec, and maintenance commits may accompany them. End the PR description with
the same declaration: the governing spec, or `No-Spec: <reason>` when every
declared commit is maintenance. A PR of exempt commits still needs one. The
PR title does not count.

### Completing a spec

The commit that completes a feature spec also carries
`Implements: netfyr/specs#N`. N is the PR that originally published the spec,
not the number in its filename and not a later revision PR. When the commit
reaches `main`, the board marks the spec implemented. Take both lines from the
board's metadata rather than looking the number up by hand:

```sh
# Spec: core/004-network-backend
scripts/spec-refs.py trailers --repo netfyr/specs core/004-network-backend
# Spec: core/004-network-backend, then Implements: netfyr/specs#17
scripts/spec-refs.py trailers --repo netfyr/specs --complete core/004-network-backend
```

Only one commit in a PR completes the spec, and it is the last commit that
names it. Maintenance and exempt commits may follow it. Partial work carries
`Spec:` alone. Top-level specs remain approved and never take `Implements:`.
Put the same completion line in the completing PR description so SpecDoc can
find it for [implementation feedback](https://specdoc.josie.cloud/spec-lifecycle/#learning-from-implementation-review).
A description cannot claim a completion that no commit in the PR carries.

The board scans the whole message for `implements #N` or
`implements owner/repo#N`, in any letter case and with or without a colon.
That includes the subject, prose, quoted examples and lines starting with `#`,
and any of them can close a spec. Write a completion reference only as the
trailer. A `No-Spec:` message cannot contain one. Keep both trailers when
squashing or merging.

### Checking and tracing references

The `commit-msg` hook checks each message's format offline. CI checks every
PR when it is opened, reopened, pushed to or edited. It resolves each spec
path against netfyr/specs, confirms completion lines with the board and the
publication PR, and compares the description with the commits. To run the
same checks before pushing:

```sh
scripts/spec-refs.py check-msg MESSAGE_FILE
scripts/spec-refs.py check-pr --verify --description DESCRIPTION_FILE origin/main..HEAD
```

To list every commit that contributed to a spec, partial and completing work
alike, search for its exact trailer:

```sh
git log --grep='^Spec: core/004-network-backend$'
```

See the [merged spec-reference rules](https://github.com/netfyr/specs/blob/main/workspace/009-spec-references-in-commits-and-pull-requests.md).
