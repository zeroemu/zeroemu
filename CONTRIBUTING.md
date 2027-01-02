# Contributing to zeroemu

Thanks for helping. Bug reports, reports about images nobody has tried, fixes and
documentation are all welcome.

## Issues

- Pick the form that fits: a bug, a system image you tried, a feature or a question.
  Look through [docs/KNOWN-GAPS.md](docs/KNOWN-GAPS.md) and the open issues first.
- One problem per issue. Say what Linux, a phone or the Android Emulator does instead.
- Report security problems [privately](SECURITY.md#reporting-a-vulnerability).
- To work on an issue, say so in a comment, so that two people don't write the same fix.
  [`good first issue`](https://github.com/zeroemu/zeroemu/labels/good%20first%20issue)
  marks the small ones.
- For anything large, or that has no issue yet, open one before you write it, so we can
  agree on the approach before you spend time on it. A typo or a small fix needs none.

## What you need

- A Mac with Apple Silicon. zeroemu doesn't build for Intel Macs. The Windows
  build is cross-compiled on the Mac ([docs/DEVELOPMENT.md](docs/DEVELOPMENT.md)).
- Rust 1.89 or newer ([rustup](https://rustup.rs)) and the Xcode Command Line Tools
  (`xcode-select --install`).
- For the Android tests, the Android SDK with `emulator`, `platform-tools` and
  `system-images;android-36.1;google_apis_playstore;arm64-v8a`. The README says how to
  install them.

## Build and sign

```sh
cargo build --release
codesign -s - -f --entitlements entitlements.plist target/release/zeroemu
```

macOS refuses to create a virtual machine for a binary without the
`com.apple.security.hypervisor` entitlement. `cargo run` and `cargo test` sign for you,
through the runner in `.cargo/config.toml` (`scripts/macos-runner.sh`). After a plain
`cargo build`, sign again as above, since the build drops the signature.
`scripts/build-app.sh` builds and signs `zeroemu.app` (README.md, "As a Mac app"), and
`scripts/make-icon.sh` redraws its icon after `packaging/macos/icon.swift` changes.

## Tests

| Command | Needs |
|---|---|
| `cargo test --release` | Nothing more. Unit tests don't create a VM. Tests that read an SDK image skip when the tested image isn't installed |
| `scripts/build-guests.sh` | The Xcode Command Line Tools. Builds the static Linux test programs in `guest/` |
| `scripts/test-guests.sh` | Apple Silicon. Runs every test program under zeroemu |
| `scripts/test-android.sh` | Apple Silicon and the SDK image. Runs Android's linker, toybox and mksh from the image |
| `scripts/test-net.py` | Apple Silicon, a signed release build and the guests |
| `scripts/test-tcp.py` | Apple Silicon, a signed release build and the guests |
| `scripts/test-controls.sh` | The same as `test-adb.sh`. Uses the window's toolbar, menu bar and shortcuts through a test FIFO, and checks what Android did |
| `scripts/test-video.sh` | The same as `test-adb.sh`, and `python3`. Plays a numbered clip in H.264, HEVC and VP9 in Google Photos and reads the frames off the display and Android's `screencap` |
| `scripts/test-devices.sh` | The same as `test-adb.sh`. Checks that named devices keep their own `/data` across boots and that a wipe clears it |
| `scripts/test-several.sh` | The same as `test-adb.sh`, and `scripts/build-app.sh` first. Checks that the app's list starts two devices that run at the same time, each on its own |
| `scripts/test-checkpoints.sh` | The same as `test-adb.sh`. Kills zeroemu after writing to `/data`, and checks that the next boot has what the last checkpoint did |
| `scripts/test-adb.sh` | Apple Silicon, a signed release build, and the SDK with `emulator`, `platform-tools` and the image. Boots Android (its window opens behind yours) and uses real adb against it |

[docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) says what each one checks, and lists the
debugging variables.

CI builds zeroemu, checks that it still builds with Rust 1.89, runs clippy and the unit
tests, builds the guests, and checks that the Windows build compiles. GitHub's macOS
runners have no nested virtualization, so CI can't run anything that creates a VM.
Before you open a pull request, run the tests your change can affect on your own Mac,
and say in the pull request which ones you ran.

## Pull requests

`main` takes changes only through pull requests, the maintainers' own included.

- **One change in each.** Leave unrelated fixes and reformatting for another one.
- **Branch from `main`,** and open the pull request against `main`.
- **The title is a plain sentence** that says what is different now, like the commit
  messages: "A new file is its maker's from the start", not "fix(vfs): ownership". The
  release notes list pull requests by title.
- **Fill in the template.** Link the issue with `Fixes #123`, and say which tests you ran.
  If you couldn't run one, for example because you have no Apple Silicon Mac, say that
  too, and a maintainer will run it.
- **Open it as a draft** while you're still working on it.
- **The checks must pass:** the macOS and Windows jobs, and the sign-off below. A
  maintainer has to approve the run of a first-time contributor's pull request, so
  yours may wait at first. One that only changes `.md` files or issue forms skips the
  macOS and Windows jobs.
- **A maintainer reviews it and merges it.** Every review conversation has to be resolved
  first. Answer with new commits rather than rewriting the ones already reviewed, except
  to sign them off.
- **It's merged with a merge commit,** or squashed when its commits don't stand on their own.

A pull request can build on another one that is still open, with that one's branch as its
base. Merge the lower one first and delete its branch: GitHub then moves the upper one to
`main`. If the branch stays, merging the upper one puts it there and not in `main`.

## How the code is written

- Comments explain why, not what. Say what Linux or Android does and why zeroemu does
  the same, or why it doesn't. When a rule comes from Linux, name the source file
  (for example `fs/namei.c`).
- Plain words and short sentences, in comments, docs, commit messages and errors. No
  marketing words.
- Follow the formatting of the file you change. The code isn't run through rustfmt.
- Keep to the design rules in [docs/INTERNALS.md](docs/INTERNALS.md#design-rules). Most
  of all: nothing under `src/kernel/` may use POSIX APIs to implement what the guest
  sees, because the same code has to run on Windows.
- When you add a debugging variable, name it `ZEROEMU_*` and add it to
  docs/DEVELOPMENT.md. When you find a gap, add it to docs/KNOWN-GAPS.md.
- A change to guest-visible behaviour should come with a check in a test guest
  (`guest/*.c`) or in one of the scripts.

## Sign your commits (DCO)

Every commit you contribute must carry a `Signed-off-by` line, which says you agree to the
[Developer Certificate of Origin](https://developercertificate.org): that you wrote the
change, or otherwise have the right to submit it under the project's licence.
`git commit -s` adds the line for you:

```
Signed-off-by: Your Name <you@example.com>
```

Use your real name, or the name you are known by, and an email address you can be
reached at. The address must be the commit author's, as it is with `git commit -s`. To
sign off commits you already made, use `git rebase --signoff origin/main`, then
`git push --force-with-lease`. CI checks for the line in pull requests from forks. The
maintainers' own commits don't carry it.

## Releases

[docs/RELEASING.md](docs/RELEASING.md) has the one-time GitHub setup and the steps for
each release: the version bump, the tag, the release workflow and the Homebrew packages.

## Licence

zeroemu is licensed under Apache-2.0. By contributing, you agree that your
contributions are licensed under it too (section 5 of the [LICENSE](LICENSE)).
