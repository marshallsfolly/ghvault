# GHVault

Encrypted cold storage in your own private GitHub repository.

GHVault is a desktop app that encrypts files on your computer and stores them as
release assets in a private repository you own. Files of any size are packed into
assets of up to 2 GiB and shown as one vault. There is no server in between: the
app talks only to GitHub.

> **Early software.** Keep another copy of anything you can't replace. GitHub can
> limit or suspend accounts for excessive use, and it does not offer this as a
> backup service.

## What it does

- Encrypts file contents, names and folders before anything leaves your computer
  (XChaCha20-Poly1305, with keys protected by Argon2id).
- Unlocks with a passphrase, or a recovery key that is shown once.
- Adds, downloads, searches, renames, moves and deletes files and folders.
- Carries on with large uploads that were interrupted.
- Compacts the vault to free space left by deleted files.
- Shows which assets hold each file.

GitHub can still see how many assets there are, their rounded sizes and when they
were uploaded. The [vault format](docs/vault-format.md) has the details. The
design has not been independently audited.

## Building

Everything needed comes from the Nix flake:

```sh
nix develop
cargo run -p vault-app           # run it
cargo test --workspace           # tests, against a simulated GitHub
packaging/appimage.sh            # dist/GHVault-<version>-<arch>.AppImage
packaging/windows.sh             # dist/GHVault-<version>-x86_64.exe
```

The macOS app is built by the "macOS app" workflow, or with `packaging/macos.sh`
on a Mac. Builds are not signed by a registered developer, so Windows and macOS
warn before opening them.

## Code

- `crates/vault-core`: encryption, the vault format, and GitHub.
- `crates/vault-app`: the app, made with [Slint](https://slint.dev).

The bundled Inter font has its own [licence](crates/vault-app/ui/fonts/Inter-LICENSE.txt).
