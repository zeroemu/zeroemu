Developer preview. zeroemu runs on Apple Silicon Macs, and one system image is
tested there, in its 4 KB and 16 KB page-size builds:
`system-images;android-36.1;google_apis_playstore;arm64-v8a` and
`system-images;android-36.1;google_apis_playstore_ps16k;arm64-v8a` (Android 16 QPR2
with Google Play), with Android Emulator 37.1.11 and 37.2.13. Android 17's
(`system-images;android-37.2;google_apis_playstore_ps16k;arm64-v8a`) boots too, with less
testing. The README says what works and what doesn't.

**Windows, an early preview:** [the zip](https://github.com/@REPO@/releases/download/@TAG@/zeroemu-@VERSION@-x86_64-pc-windows.zip)
holds `zeroemu.exe`, for 64-bit Intel and AMD PCs. It has been tried on one PC (AMD,
Windows 11) and isn't signed. [The Windows guide](https://github.com/@REPO@/blob/@TAG@/docs/WINDOWS.md)
says what to turn on and install first, and what to do when Windows blocks it. Please say
how it goes on yours.

For a fresh install, run the [installer](https://github.com/@REPO@/blob/@TAG@/scripts/install.sh)
in Terminal on Mac or Git Bash on Windows. It installs the newest published app
for your platform, including previews, and adds the bundled command to your PATH.

```sh
curl -fsSL https://raw.githubusercontent.com/@REPO@/@TAG@/scripts/install.sh | bash
```

On Mac, open `zeroemu.app` from Applications. If you have an older installation,
see [how to switch](https://github.com/@REPO@/blob/@TAG@/README.md#switching-to-the-installer).

You can also download the [Mac app ZIP](https://github.com/@REPO@/releases/download/@TAG@/zeroemu-@VERSION@-aarch64-apple-darwin.app.zip).
It contains `zeroemu.app`, signed ad hoc but not notarized. Check it against the
`.app.zip.sha256` file and verify its provenance with `gh attestation verify` as
shown for the command-line archive below. If macOS blocks the first open, see
[Apple's guidance](https://support.apple.com/en-us/102445).

To install the command-line program in an empty folder, this short form checks nothing:

```sh
curl -L https://github.com/@REPO@/releases/download/@TAG@/zeroemu-@VERSION@-aarch64-apple-darwin.tar.gz | tar xz
./zeroemu doctor
```

To check the download before you unpack it:

```sh
curl -LO https://github.com/@REPO@/releases/download/@TAG@/zeroemu-@VERSION@-aarch64-apple-darwin.tar.gz
curl -LO https://github.com/@REPO@/releases/download/@TAG@/SHA256SUMS
shasum -a 256 -c SHA256SUMS
gh attestation verify zeroemu-@VERSION@-aarch64-apple-darwin.tar.gz --repo @REPO@
tar xzf zeroemu-@VERSION@-aarch64-apple-darwin.tar.gz
./zeroemu doctor
```

`shasum` checks that the archive is the one listed here, and `gh attestation verify`
checks that GitHub Actions built it from this repository. The archive holds `zeroemu`,
`LICENSE`, `NOTICE`, `README.md` and `entitlements.plist`.

macOS refuses to run a copy downloaded in a browser, because the binary is signed ad
hoc. Remove the quarantine flag with `xattr -d com.apple.quarantine ./zeroemu`.
