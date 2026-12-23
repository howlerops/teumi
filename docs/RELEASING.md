# Releasing

`release.yml` publishes a release: push a `v*` tag, or start the workflow on
main with the version. It runs the offline tests, builds both platforms, writes
`SHA256SUMS` over the archives and signs it. `teumi upgrade`, the update that
downloads itself and `install.sh` take an archive only when its digest is in
`SHA256SUMS` and `SHA256SUMS.sig` is a signature over that file by a key they
know. Whoever can change the files of a release but does not have the key
cannot get anything installed.

## The key

An Ed25519 key as `ssh-keygen` makes it. Its two halves are in two places:

- the private half in the repository secret `RELEASE_SIGNING_KEY`, which only
  the release workflow reads. GitHub never shows it again;
- the public half in `packaging/release-key.pub`, which is compiled into
  `teumi`, and as `RELEASE_KEY` in `install.sh`. A test compares the two.

Without a public key in the repository nothing is checked, as before the key
existed, and the release workflow refuses to run.

To make one, on a machine with `gh` signed in as an owner of the repository:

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
