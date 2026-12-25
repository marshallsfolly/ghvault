# GHVault format, version 1

Status: **draft**. `vault-core` implements everything here except thumbnails
and recovering the main repository from its own `index` release if only its git
branch is lost.

## Goals

- Someone holding the whole repository learns no file names or contents, and
  cannot alter anything unnoticed.
- Uploads and downloads stream in fixed memory.
- Any byte range can be read without downloading the asset around it.
- The repository plus the passphrase (or recovery key) is enough to restore
  everything on a new computer.

GitHub can still see the number and size of assets, when they were uploaded,
and which byte ranges are downloaded. Asset sizes are rounded up, so
they only hint at the size of a file that was uploaded on its own.

## Where things live

| Data | Location |
|---|---|
| Vault header | `vault.json` in the git tree |
| Encrypted index | `index/` in the git tree, an `index` release, and a local copy |
| Restore steps, nothing private | `README.md` in the git tree |
| File contents and thumbnails | Release assets, up to 1,000 per release |

Assets may also be in the releases of other private repositories, see
[Several repositories](#several-repositories).

The first commit creates `vault.json`, because a release needs a commit to
attach to.

## Keys

1. A random 256-bit **master key** is made when the vault is created.
2. **Passphrase:** Argon2id (64 MiB, 3 passes, 4 lanes, random 16-byte salt)
   produces a key that encrypts the master key. The passphrase is first
   normalised to Unicode NFC and encoded as UTF-8.
3. **Recovery key:** a random 256-bit value shown once. HKDF-SHA256 turns it
   into a second key that also encrypts the master key.
   It is written as 56 Crockford base32 characters in groups of four: the 256
   key bits, the first 20 bits of their SHA-256 as a checksum, and 4 zero bits.
4. `vault.json` holds both encrypted copies, the salt, the Argon2 settings and
   the format version.
5. Every asset and index segment has its own key:
   `HKDF-SHA256(master key, salt = object id, info = "ghvault/v1/asset")`, or
   `".../index"` for index segments.

Changing the passphrase re-encrypts only the master key. An old copy of
`vault.json` still opens with the old passphrase, so a leaked passphrase calls
for a new vault.

## Encrypted objects

Assets and index segments share one layout:

| Part | Bytes |
|---|---|
| Header: magic `GHVAULT\0` (8), version (1), kind (1: asset 1, index 2), random object id (16), zeros (38) | 64 |
| Block 0, 1, 2, ...: up to 1 MiB of data plus a 16-byte tag | up to 1,048,592 each |

- Cipher: XChaCha20-Poly1305. The nonce is the block number as 8
  little-endian bytes, then 16 zero bytes.
- The authenticated extra data is the header, the block number and a "last
  block" flag. This detects reordered, swapped and truncated blocks.
- Only the last block may be short. An empty object has one empty block.
- **An object id is never reused, including when an upload is retried.** A
  retry gets a new id and therefore a new key. Otherwise a source file that
  changed between attempts would encrypt different data with the same key and
  nonce, which breaks the cipher.

A full asset holds 2,047 blocks: 2,047 MiB of data in 2,146,467,888 bytes,
about 1 MiB under GitHub's limit. Its asset name is its object id in hex.

## Packing

Files in a batch are joined end to end with no padding. A file is recorded as a
list of extents: `(asset id, offset, length)`. A file may span assets, and an
asset may hold many files. Thumbnails sit together at the end of the batch so a
folder's thumbnails can be fetched with few requests.

To read bytes from a file, find the extent, divide the offset by 1 MiB to get
the block range, and send one HTTP range request for those blocks.

The last asset of a batch is filled up with zeros to one of a small set of sizes
(the Padmé scheme), which adds at most about 12%, less for larger assets. An
asset holds at least 4 KiB. A full asset needs no rounding.

## Index

- Each batch adds one segment containing only its changes, compressed with zstd
  and then encrypted.
- When the segments outgrow the last full snapshot, or there are 64 of them, a
  new snapshot replaces them. Index upload cost therefore stays proportional to
  what changed.
- A segment is at most 16 MiB. Larger changes use several.
- Saving is one GraphQL `createCommitOnBranch` request that names the commit it
  expects to follow. If another computer committed first, GitHub rejects it, and
  the app merges and tries again.
- The app remembers the newest segment it saw and refuses an index without it,
  which detects an old index being served.

### Segment contents

A segment is a zstd-compressed run of postcard-encoded values: a prefix, then
changes until the end.

- **Prefix:** sequence number, id of the previous segment, whether this starts a
  snapshot, and whether the next segment belongs to the same save.
- **Changes:** add asset, drop asset, put entry, remove entry, move a file or
  folder, repoint, set repository, set split, and
  drop repository. Repoint says which bytes of an asset were copied to
  another one, without naming files. Every extent copied in full follows; others
  stay where they are.
- **Entries:** a folder, a file, or an unfinished file. An unfinished file has
  the size and modification time of the whole file, and the pieces stored so
  far with their place in it.
- New kinds of entry or change are only ever added after the existing ones, so
  older vaults keep opening. Paths are UTF-8 with `/` between parts; empty, `.` and `..` parts are
  refused, so a restore cannot write outside its folder.

Loading starts at the newest snapshot and requires an unbroken chain that
includes the newest segment this computer has seen. These checks rely only on
encrypted data, so they hold even if the git history is rewritten.

### Merging

When another computer saved first, our changes are adapted to its index:

- If both used the same path for different files, ours becomes `name (2).ext`.
- A file they changed is not removed by us.
- Files they added to a folder we renamed move with it.
- If both renamed the same thing, theirs stands.
- If both compacted the same asset, one copy is used and the other is waste.

### Local copy

Each computer keeps the same encrypted segments on disk, byte for byte as in
the repository, and decrypts them into memory on unlock. File names are never
written to disk unencrypted. If the local copy is missing or damaged, it is
downloaded again. If the repository copy is lost, it can be restored from here.

### Copy in the `index` release

`vault.json` and every index segment are also uploaded to a dedicated release
named `index`, so a deleted or overwritten branch does not lose the vault. Old
segments are removed when a snapshot replaces them. User files are never stored
in the git tree, because git history would keep them after deletion.

## Several repositories

The index lists the repositories that hold assets, each with GitHub's number for
it, its name when it was added, and the most bytes to put in it. The vault's own
repository has number 0. The number still finds a repository that was renamed.
The index does not say where each asset is: the app lists the releases of every
repository and finds assets by name.

- **Limit:** 500 GiB for each repository unless changed, up to 2 TiB. With a
  limit of 0 a repository gets no new assets.
- **Split:** how many assets to put in a release before starting another (1 to
  1,000), and whether to fill repositories in order or to pick the one that holds
  least. Changes apply to later uploads only.
- Compacting may go past the limits, because it needs room before it frees some.
- A repository that cannot be reached leaves the files in it unavailable. The
  rest of the vault still works.
- Every repository has an `index` release with a copy of `vault.json` and the
  index segments, updated after each save.
- **Removing** one stores its data again in the others, drops it from the index,
  and then deletes its releases and `ghvault-storage.json`. If another computer
  was storing in it meanwhile, it is emptied again or put back on the list.
- **If the vault's own repository is lost**, any other can take its place. The
  copy in its `index` release is checked and committed to its git tree, and the
  index then lists it as number 0. The other repositories are told of the new
  one. A copy may miss the latest save if GitHub could not be reached then.

**A repository never serves two vaults**, because each would delete the other's
assets as leftovers. Adding one first commits `ghvault-storage.json` to it, with
the name and number of the vault's repository and
`HKDF-SHA256(master key, info = "ghvault/v1/storage")` in hex. A repository is
refused if it has another vault's file, a `vault.json`, or `vault-` releases
without that file.

Versions of the app from before these changes existed cannot open a vault
that uses them. A vault with only default settings does not.

## Batching and rate limits

GitHub documents these limits per user: 5,000 requests an hour, and for requests
that create content, 80 a minute and 500 an hour. Some endpoints may be lower.
Every asset upload counts as one, whatever its size, so large assets are the
main defence.

- Everything waiting in the queue is packed into one batch. Files added while a
  batch is uploading wait and join the next one.
- A batch fills each asset before starting another. Only its last asset may be
  part-filled.
- The index is committed once per batch, not per file. Larger batches also commit
  every 16 assets or every 2 GB, so a crash loses little progress.
- The app limits itself to 60 content-creating requests a minute and 400 an
  hour, leaving room for the user's other GitHub activity.
- On a rate-limit response it waits as long as GitHub asks, or at least one
  minute, then backs off further on each repeat.
- Signed download links are reused until they expire, so reading many ranges of
  one asset does not cost an API request each time.

At 400 an hour, full assets allow roughly 600 GiB an hour after index commits,
which is far beyond most connections. Many tiny batches are the real risk.

### Local login

The GitHub login is kept on each computer in a file encrypted with
XChaCha20-Poly1305 under `HKDF-SHA256(master key, info = "ghvault/v1/login")`.
A local copy of `vault.json` lets the passphrase or recovery key reach it before
anything is downloaded. No system keychain is involved. Until a vault is open,
the login is in memory only.

## Upload order

1. Upload the assets, computing SHA-256 of the encrypted bytes on the way.
2. Compare each result with the size and digest GitHub reports.
3. Commit the index segment, then copy it to the `index` release.
4. Only now show the files as stored.

Every retry of an upload uses a new object id. If the reply to a save is lost,
the app looks at the branch to see whether it worked before trying again. Files
that were uploaded but could not be added to the index are kept for the next
save while the app is running.

A failure before step 3 leaves unreferenced assets but never a broken file.
Compacting deletes unreferenced assets that are more than a day older than the
newest upload, by GitHub's clock. Before saving an upload that finished over 12
hours ago, such as after the computer slept, the app checks that its assets are
still there.

A large file whose upload stops is saved as unfinished. Adding the same file
again, with the same path, size and modification time, uploads only what is
missing.

A file's size and modification time are noted when the batch is planned and
checked again after each part is read. If they differ, or the file cannot be
read, its bytes in that asset become zeros, it is left out of the index and
reported as failed. Other files in the asset are unaffected.

## Deleting and compacting

Deleting is permanent. The files are removed from the index first, and then
assets that nothing else uses are deleted from GitHub. In a shared asset, the
bytes stay until compaction. Git history keeps old index segments in encrypted
form.

Assets cannot be edited, so compaction streams live data from part-used assets
into new ones, freshly encrypted, without writing it to disk. It commits the
index, and only then deletes the old assets, so stopping at any point loses
nothing. Data that cannot be read keeps its old asset.

An asset is rebuilt if at least a fifth of it would be saved. Assets less than
half full are also merged, if that leaves fewer.

## Decided for version 1

- Argon2id uses 64 MiB of memory during unlock.
- Duplicate files are stored twice. Detecting them would mean hashing every file
  before upload.
