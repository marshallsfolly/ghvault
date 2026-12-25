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
- Spreads a vault over several private repositories, each with a limit you set.
  Every one keeps a copy of the encrypted index, so any of them can take over if
  the main one is lost.
- Compacts the vault to free space left by deleted files.
- Shows which assets hold each file.

GitHub can still see how many assets there are, their rounded sizes and when they
were uploaded. The [vault format](docs/vault-format.md) has the details. The
design has not been independently audited.

## Download

The [releases](https://github.com/marshallsfolly/ghvault/releases) have the app and
the command line for Linux, Windows and macOS. Nothing has to be installed first.

## Running it with Nix

```sh
nix run github:marshallsfolly/ghvault         # the app
nix run github:marshallsfolly/ghvault#cli     # the command line
```

## Command line

`ghvault-cli` uses the same vaults and login as the app, and needs no screen.

```sh
ghvault-cli login you/my-vault        # or `create`, for a new vault
ghvault-cli add ~/Photos --to backup
ghvault-cli ls backup/Photos
ghvault-cli get backup/Photos --to /tmp
ghvault-cli status
ghvault-cli repo add you/my-vault-2 --limit 1TiB
```

It asks for the passphrase. Scripts can get it from a secret manager, by naming a
command that prints it:

```sh
export GHVAULT_PASSPHRASE_COMMAND='pass show ghvault'
# or
export GHVAULT_PASSPHRASE_COMMAND='sops decrypt --extract "[\"ghvault\"]" secrets.yaml'
ghvault-cli --wait add ~/Documents --to backup
```

`--passphrase-file` reads it from a file, or from standard input as `-`. Whoever
can read that file or run that command can open the vault.

`add` leaves out files that are in the vault already, so it can run every night.
It never replaces anything: a file that changed is added as `name (2)`, and the
old version stays until you delete it. `--json` prints results for other
programs, and `ghvault-cli help` lists the exit codes and everything else.

## Building

Everything needed comes from the Nix flake:

```sh
nix develop
cargo run -p vault-app           # run it
cargo test --workspace           # tests, against a simulated GitHub
packaging/appimage.sh            # dist/GHVault-<version>-<arch>.AppImage
packaging/windows.sh             # dist/GHVault-<version>-x86_64.exe
packaging/cli.sh                 # dist/ghvault-cli-<version>-…, for Linux and Windows
```

The "Release" workflow builds all of them, and `packaging/macos.sh` for macOS, on
GitHub's machines. Pushing a tag such as `v0.1.0` publishes them. Builds are not
signed by a registered developer, so Windows and macOS warn before opening them.

## Code

- `crates/vault-core`: encryption, the vault format, and GitHub.
- `crates/vault-session`: what the app and the command line share.
- `crates/vault-cli`: the command line.
- `crates/vault-app`: the app's window, made with [Slint](https://slint.dev).
- `site`: the website, https://ghvault.marshall.nexus, which `packaging/site.sh`
  puts online.

## Licence

GHVault is free software under the [GNU General Public License, version 3](LICENSE).
The bundled Inter font has its own [licence](crates/vault-app/ui/fonts/Inter-LICENSE.txt).
