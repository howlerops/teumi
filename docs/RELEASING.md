# Releasing

`release.yml` publishes a release: start the workflow on main with the version.
It checks that CI passed on that exact commit, builds both platforms on Linux,
writes `SHA256SUMS` over the archives and signs it. `teumi upgrade`, the update
that downloads itself and `install.sh` take an archive only when its digest is
in `SHA256SUMS` and `SHA256SUMS.sig` is a signature over that file by a key they
know. Whoever can change the files of a release but does not have the key
cannot get anything installed.

The last job signs, tags and publishes, in one go. Until then nothing is public,
the version is not used up and everybody stays on the one before.

1. Set the version in `Cargo.toml`, `app/Cargo.toml`, `crates/teumi-cli/Cargo.toml`
   and `app/nsh.json`, and write `docs/releases/v<version>.md`, the release's notes.
   Without that file GitHub's list of pull requests stands there.
2. Merge, then start the workflow on main. It waits for CI on that commit, so
   there is no need to. A newer push to main cancels that CI: merge nothing else
   until the release is out.
3. Put the new version and the two `teumi-*` digests of `SHA256SUMS` into
   `packaging/teumi.rb`, and copy it to `howlerops/homebrew-tap`.

A practice run (`practice`) does all of it on any branch, but signs, tags and
publishes nothing. Its archives are on the run's page for two weeks.

## When a run fails

- **CI failed on the commit.** Fix it, or run the failed CI job again when the
  test failed by chance, then start the release again.
- **The macOS tests got no machine.** GitHub cancels a job that waits 15 minutes
  for one. Run that CI job again. If that does not help, run `cargo test
  --workspace` on a Mac at that commit and start the release with
  `mac_tests_by_hand`. A macOS test that failed still stops the release.
- **A build or the last job failed.** Run the failed jobs of that run again: the
  finished archives are kept, and the last job starts over from them.

## The Linux build

`scripts/linux-build.sh` links the Linux programs with zig too, against glibc
2.28, so that they start on Debian 10, RHEL 8, Ubuntu 20.04 and anything newer.
It fails when a program asks for more. A practice run also starts the packaged
programs on Debian 10.

## The macOS build

The macOS programs are built on Linux by `scripts/mac-on-linux/build.sh`, with
zig as the linker, so a release needs no Mac. There is no Apple SDK in it:
`stubs/` lists the names of the system functions that the Rust crates declare.
When a new or updated crate uses another one, the build stops with `undefined
symbol: _Name`: add that name to the library's `.tbd` file, or a file for a new
library. `check.py` then compares every page of the programs with their ad-hoc
signature, without which Apple silicon does not start them.

`scripts/start-release.sh <version> <folder>` starts the finished programs
on an Apple silicon Mac without installing them. No release does this, because
GitHub rarely has such a Mac free. Do it by hand after a change to the build:
`gh run download <run> --repo howlerops/teumi --name
archives-aarch64-apple-darwin --dir <folder>` takes the files of a practice run.

Should the Linux build ever be the problem, build on a Mac from the release's
commit and put the files on a release by hand:

```sh
T=aarch64-apple-darwin V=v0.1.14
cargo build --release --locked --target $T -p teumi-cli
cargo build --release --locked --target $T --manifest-path app/Cargo.toml --bin teumi-app-tui
scripts/package-release.sh $T target/$T/release/teumi app/target/$T/release/teumi-app-tui dist
gh run download <practice run> --repo howlerops/teumi --name archives-x86_64-unknown-linux-gnu --dir dist
gh release create $V dist/* --repo howlerops/teumi --target "$(git rev-parse HEAD)" --latest=false --notes ""
```

Then start the workflow on main with `sign_only`: it builds nothing, signs what
is on the release and publishes it.

## The key

An Ed25519 key as `ssh-keygen` makes it. Its two halves are in two places:

- the private half in the repository secret `RELEASE_SIGNING_KEY`, which only
  the release workflow reads. GitHub never shows it again;
- the public half in `packaging/release-key.pub`, which is compiled into
  `teumi`, and as `RELEASE_KEY` in `install.sh`. A test compares the two.

The first release after v0.1.8 is the first signed one. The workflow checks
that the two halves belong together before it builds anything.

To make a key, on a machine with `gh` signed in as an owner of the repository:

```sh
(d=$(mktemp -d) && ssh-keygen -q -t ed25519 -N '' -C teumi-release -f "$d/key" \
  && gh secret set RELEASE_SIGNING_KEY --repo howlerops/teumi < "$d/key" \
  && cat "$d/key.pub"; rm -rf "$d")
```

It prints the public half: put that line into `packaging/release-key.pub` and
into `RELEASE_KEY` in `install.sh`, and commit.

## A new key

An installed copy trusts only the keys it was built with. To change the key,
add the new public half as a second line of `packaging/release-key.pub`, publish
one more release with the old key, and only then set the secret to the new one,
change `RELEASE_KEY` and take the old line out. A key that leaked is replaced at
once, without that last release: installed copies then refuse to update, and
people run `install.sh` again.

## Checking a release by hand

```sh
printf 'teumi %s\n' "$(grep ^ssh- packaging/release-key.pub)" > signers
ssh-keygen -Y verify -f signers -I teumi -n teumi-release -s SHA256SUMS.sig < SHA256SUMS
```
