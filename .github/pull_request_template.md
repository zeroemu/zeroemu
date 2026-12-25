<!-- Title: one plain sentence that says what is different now, such as
     "A new file is its maker's from the start". CONTRIBUTING.md has the rules. -->

Fixes #

## What changes, and why

<!-- What was wrong or missing, and what zeroemu does now. For guest-visible
     behaviour, say what Linux or Android does and where you checked it (a kernel
     source file, or a run on a real device). -->

## Tests

<!-- CI can't create a VM, so nobody runs these unless you do. Keep the ones you ran,
     delete the rest, and say what failed or what you couldn't run. -->

- [ ] `cargo test --release`
- [ ] `scripts/test-guests.sh`
- [ ] `scripts/test-android.sh`
- [ ] `scripts/test-adb.sh`
- [ ] Others:

## Before review

- [ ] A change the guest can see has a check in `guest/*.c` or in a script
- [ ] The docs say what is true now, `docs/KNOWN-GAPS.md` included
- [ ] Every commit has a `Signed-off-by` line (`git commit -s`)
