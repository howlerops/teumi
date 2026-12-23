# Releasing

`release.yml` publishes a release: push a `v*` tag, or start the workflow on
main with the version. It runs the offline tests, builds both platforms, writes
`SHA256SUMS` over the archives and signs it. `teumi upgrade`, the update that
downloads itself and `install.sh` take an archive only when its digest is in
`SHA256SUMS` and `SHA256SUMS.sig` is a signature over that file by a key they
know. Whoever can change the files of a release but does not have the key
cannot get anything installed.

A release becomes the latest one, the one people get, in the workflow's last
step: with the archives of both platforms on it and signed. Until then everybody
stays on the version before.

1. Set the version in `Cargo.toml`, `app/Cargo.toml`, `crates/teumi-cli/Cargo.toml`
   and `app/nsh.json`, and write `docs/releases/v<version>.md`, the release's notes.
   Without that file GitHub's list of pull requests stands there.
2. Merge, then start the workflow on main.
3. Put the new version and the two `teumi-*` digests of `SHA256SUMS` into
   `packaging/teumi.rb`, and copy it to `howlerops/homebrew-tap`.

## When the macOS build does not start

GitHub's macOS machines sometimes never start, and the job is cancelled after a
while. The release then has the Linux archives only and is not the latest.
Re-run the failed jobs of that run; the signing follows by itself. If that does
not help, build on a Mac, from the release's commit:

```sh
T=aarch64-apple-darwin V=v0.1.10
export COPYFILE_DISABLE=1 # or tar adds a ._ file for each program
git fetch --tags && git checkout "$V"
cargo build --release --locked --target $T -p teumi-cli
cargo build --release --locked --manifest-path app/Cargo.toml --bin teumi-app-tui
mkdir -p stage stage-legacy
cp target/$T/release/teumi app/target/release/teumi-app-tui stage/
cp stage/teumi stage-legacy/modron && cp stage/teumi-app-tui stage-legacy/modron-app-tui
tar -czf teumi-$T.tar.gz -C stage teumi teumi-app-tui
tar -czf modron-$T.tar.gz -C stage-legacy modron modron-app-tui
for a in teumi-$T.tar.gz modron-$T.tar.gz; do shasum -a 256 "$a" > "$a.sha256"; done
gh release upload "$V" {teumi,modron}-$T.tar.gz{,.sha256} --clobber --repo howlerops/teumi
```

Then start the workflow on main once more with `sign_only`: it builds nothing,
signs what is on the release and publishes it.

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
