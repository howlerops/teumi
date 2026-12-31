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
   until the release is out. "The ten-minute check" below comes before this step.
3. Put the new version and the two `teumi-*` digests of `SHA256SUMS` into
   `packaging/teumi.rb`, and copy it to `howlerops/homebrew-tap`.
4. On Linux, run `crates/teumi-cli/tests/old_chats/record.py` on the released
   `teumi` when the session log has changed since the last chat there, and add
   what it writes. Every later build then opens it.

The site needs no step: the release starts its update ("The site" below).

A practice run (`practice`) does all of it on any branch, but signs, tags and
publishes nothing. Its archives are on the run's page for two weeks.

## The ten-minute check

The tests use a scripted model. This is the one look at a release with a real
one, on a Mac, by hand: a short chat that does what a day of work does. It costs
about $1 to $2 of model use, on the account that Teumi is signed in to there.

Take the programs of the release's practice run, and leave the installed Teumi
as it is. Close its windows first, so that the app starts its own server:

```sh
gh run download <run> --repo howlerops/teumi --name archives-aarch64-apple-darwin --dir ~/teumi-next
cd ~/teumi-next && tar -xzf teumi-aarch64-apple-darwin.tar.gz && ./teumi --version
git clone --depth 1 https://github.com/howlerops/teumi ~/teumi-check && cd ~/teumi-check
~/teumi-next/teumi
```

One chat, in this order. Each step says what to see:

1. **Edit.** "Add a line about this folder to README.md." The change shows, and
   the file has it.
2. **By hand.** Change another line of README.md in your editor and save it. Then
   ask for a second change to the file. Both of yours and its own are in it.
3. **Stop.** "Run `sleep 60`, then tell me the time." Press Esc while it sleeps.
   It stops at once, and "What did I just stop?" gets the right answer.
4. **Correct it.** "Read five files in docs/ and sum each up in a line." While it
   works, type "only the first two" and press Enter. It does two.
5. **A picture.** Paste a screenshot with Ctrl+V and ask what it shows.
6. **Sum up.** `/compact`, then "Which file did we change first?" It still knows.
7. **Pull the plug.** "Run `sleep 45 && date >> stamp.txt`." Turn Wi-Fi off for ten
   seconds during the answer before or after the command: the job goes on by
   itself. Ask for it once more and close the terminal window while it sleeps.
8. **Come back.** `~/teumi-next/teumi --resume` in the same folder. The whole chat
   is there, it says that the command was cut off, and "Go on" works.
9. **The cost.** `/usage` is at about what a chat of this size cost last time.

A step that goes wrong stops the release. Note which step it was and keep the
session (`teumi sessions list` shows it): its log is what a fix starts from.

Afterwards remove `~/teumi-next` and `~/teumi-check`.

Laelaps takes a release only once it is out, by version and digest
(`images/workspace/Dockerfile` there). When it has the new one, do steps 1, 3, 4,
5, 6 and 8 in one Teumi thread of a workspace, with a reload of the page during
step 8 in place of the closed window. Look for steps that stand twice, an answer
that begins in the middle, and a thread that still shows as working at the end.

## The site

`site.yml` puts the docs of a release on teumi.howlerops.com. The last job of
`release.yml` starts it, as a run of its own: when it fails, the release is out
all the same, and only the site stays as it was. Start it again under Actions >
Site, on main.

A change to `site/` starts it too when it reaches main, so a fix to the docs
does not wait for a release. `site/launch.mjs` decides what goes up:

- The pages of main, when they describe nothing that the latest release lacks.
- Otherwise the pages of the latest release's tag, or nothing when those (or
  newer ones) are live already. The run says which change is waiting. This is
  so when, since that release, a pull request changed `site/` and the program
  together, the slash commands changed, a "Next version" label is up, or
  `NEEDS` in `site/launch.mjs` is above the latest release.

So once docs for something new are on main, later fixes wait with them. Docs for
something new that come in a pull request without the program need `NEEDS`
raised to the next version: nothing else gives them away.

A pull request that touches the site is built and checked, without the token.
`https://teumi.howlerops.com/version.json` says which commit is live. To go
back by hand, run `npx wrangler rollback` in `site/`; the next update replaces it.

### The Cloudflare token

It can change the Worker `teumi-site` and nothing else, and only runs on main
can read it. In Cloudflare, under Manage account > Account API tokens, create a
token with one policy: scope Specified Workers, `teumi-site`, role Editor. Its
custom domain is there already, so the token needs no access to the domain;
another address does (Workers Routes, Write, for that zone).

In GitHub, under Settings > Environments, the environment `site` allows only the
branch `main` ("Selected branches and tags") and holds two secrets:

- `CLOUDFLARE_API_TOKEN`: the token;
- `CLOUDFLARE_ACCOUNT_ID`: the ID of the account that has the Worker.

Keep them out of the repository secrets, which a workflow on any branch can read.
Without them the run stops and says so. A token that expired or leaked: make a
new one, replace the secret, delete the old one in Cloudflare.

## When a run fails

- **CI failed on the commit.** Fix it, or run the failed CI job again when the
  test failed by chance, then start the release again.
- **The macOS tests got no machine.** GitHub cancels a job that waits 15 minutes
  for one. Run that CI job again. If that does not help, run `cargo test
  --workspace` and then `cargo test -- --include-ignored` in `app/` on a Mac at
  that commit, and start the release with `mac_tests_by_hand`. A macOS test that
  failed still stops the release.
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
