# Releases of the fork

How a release has to be produced for **this fork's** in-app updater to accept it, and what that means
for Flatpak users, who are updated by a different mechanism entirely
(`docs/fork-flatpak-remote.md`).

This is a contract, not a description of the current workflow: `build-all-os.yml` is what publishes
today, and the points below are what it (and the half of the change that touches `src/`) must keep
true. Documentation only — the workflow is edited separately.

## Why the shape matters

The updater is a GitHub poller (`src/service/update/check.rs`) with three hardcoded anchors to the
upstream repository:

| Constant | Upstream value | A fork needs |
| --- | --- | --- |
| `RELEASE_LIST_URL` | `https://api.github.com/repos/degenview/degenview/releases` | the fork's releases list |
| `DOWNLOAD_PREFIX` | `https://github.com/degenview/degenview/releases/download/` | the fork's asset downloads |
| `tag_signature::API` | `https://api.github.com/repos/degenview/degenview/git` | the fork's tag objects |

Until those point at `c-surfer/degenview`, no fork release can be offered: the tag is looked up in
the wrong repository and its signature is not found. Publishing correctly is necessary, not
sufficient.

A release that fails any check below is not an error the user sees — it is shown as **manual
download only**, or silently skipped. That is why each rule is stated as a hard requirement.

## 1. Tag shape: `v<semver>+ru`

```
v0.6.0-rc.51+ru
```

* `v` + SemVer 2.0 core (`0.6.0`) + an optional `-rc.N` prerelease + the build metadata `+ru`.
* `Version::parse` (`src/model/changelog/version.rs`) accepts `+ru` and **ignores** build metadata
  for ordering and for `stability()`. So `v0.6.0-rc.51+ru` is a Release Candidate, exactly like
  `v0.6.0-rc.51`, and the two compare **equal**.
* Consequence, and the one way this tag shape can bite: a re-cut of the same version compares equal
  to what users already run and is never offered (`>` is the test). Never reuse a core version —
  bump `rc.N`. Build metadata identifies *our* build of a version, it does not make a new version.
* `v0.6.0-rc.50-ru` (the older style) also parses, so the transition is safe; new tags use `+ru`.

## 2. Who publishes and how it is locked

* The release must be authored by **`github-actions[bot]`**. `RELEASE_AUTHORS` in
  `src/service/update/check.rs` accepts that login and nothing else — not the maintainer.
* **Immutable releases must stay enabled** (Settings ▸ General ▸ Releases ▸ Enable release
  immutability). The updater checks `immutable` and treats a mutable release as manual-only. Assets
  are uploaded **before** the release is published; an immutable release cannot be changed
  afterwards, and `gh release upload --clobber` on one fails.
* The tag must be **annotated and signed**, and GitHub must report `verification: verified, valid`
  (`src/service/update/tag_signature.rs`). GitHub accepts GPG, SSH or S/MIME; this fork signs tags
  with SSH (`git tag -s`), and the signing key must be registered on the maintainer's GitHub account,
  because the **tagger email** must be one of `MAINTAINER_EMAILS`. A lightweight tag carries no
  signature and is refused (`Unsigned`); a signed tag by another identity is refused
  (`NotTrusted`).
* The tag signature vouches for “this tag names this commit”, not for the files attached to the
  release. The bytes are bound to the workflow run by build provenance attestations and to the
  release by GitHub's digest and the immutable flag, which is why all of them are required and why a
  release is never left published-but-tagless in the other direction: a signed tag without its
  release lets a token that can create releases publish its own assets for it.

Since `+ru` is build metadata, the release's `tag_name` is the whole string as written, including the
`+`. Everything that names an asset must interpolate the tag verbatim.

## 3. Asset names

Exactly `DegenView-<tag><suffix>`, with the tag spelled out in full:

| Platform | Suffix | Produced by |
| --- | --- | --- |
| macOS arm64 | `-macos-arm64.zip` | `build-all-os.yml`, `macos` |
| macOS x64 | `-macos-x64.zip` | `build-all-os.yml`, `macos-x64` (kept by the fork) |
| Windows x64 | `-windows-x64.zip` | `build-all-os.yml`, `windows` |
| Windows arm64 | `-windows-arm64.zip` | native ARM64 Windows runner |
| Linux x64 | `-linux-x64.tar.gz` | `build-all-os.yml`, `linux` |
| Linux arm64 | `-linux-arm64.tar.gz` | native ARM64 Linux runner |

So a full release for `v0.6.0-rc.51+ru` carries
`DegenView-v0.6.0-rc.51+ru-windows-x64.zip` and so on. Shape requirements for the ones the updater
unpacks in place:

* the macOS zip holds `DegenView.app`; the Windows zip holds `degenview.exe` at its root; the Linux
  tarball holds `./degenview` at its root;
* `-linux-*.flatpak` is published next to them and is **never** selected: `platform_suffix()` returns
  `-linux-x64.tar.gz` for Linux x86_64, and a Flatpak install refuses to self-replace anyway
  (`install_target` returns `sandbox::FLATPAK_UPDATE_NOTE`).

The updater matches the name **exactly** (`select_asset`: `format!("DegenView-{tag}{suffix}")`), takes
the `sha256:` digest GitHub computes for the upload, and rejects an asset whose download URL is not
under `DOWNLOAD_PREFIX` or whose size is above 256 MiB. A file that merely ends in the right suffix is
not offered.

## 4. Checksums and provenance

* `SHA256SUMS` is generated from the release assets and lists the SHA-256 checksum of every
  `DegenView-*` file (`.dmg`, `.zip`, `.exe`, `.tar.gz`, `.flatpak`). It does not list itself or
  `DegenView-<tag>-notes.json`. Users check a downloaded file in the folder holding it with:

      sha256sum -c --ignore-missing SHA256SUMS          # present files only
      shasum -a 256 -c --ignore-missing SHA256SUMS      # macOS

  `--ignore-missing` checks only the files in the folder and ignores the rest of the list.

* In releases built by the updated workflow, every file in `release-assets/` — platform assets,
  `SHA256SUMS` and `-notes.json` — is attested by GitHub Actions build provenance
  (`actions/attest-build-provenance`, with `id-token` and `attestations` write permissions on the
  publish job) **before** the release is published. Check a download with:

      gh attestation verify <file> --repo c-surfer/degenview

* These attestations and `SHA256SUMS` are not code signatures. Fork Windows builds and Linux
  binaries are unsigned, the Linux Flatpak bundle is published as built, and macOS builds are ad-hoc
  signed only. The updater's own checks (signed tag, immutable release, GitHub asset digest) are
  still what it enforces.

Windows users see the SmartScreen warning on first launch because of that: `More info → Run anyway`
(«Подробнее → Выполнить в любом случае»). If Microsoft Defender reports a false positive, the user
can submit the file to Microsoft at <https://www.microsoft.com/en-us/wdsi/filesubmission>.

## 5. The notes file

`DegenView-<tag>-notes.json`, produced by `tools/changelog.sh` into `release-notes.json` and uploaded
under that name. Requirements:

* at most 2 MiB (`MAX_NOTES_BYTES`); a bigger file is not fetched. `tools/changelog.sh` writes at
  most half of that (1 MiB), dropping the oldest versions and setting `"older_omitted": true`;
* a list of versions, newest first, each with `version`, `date` and `changes`, each change carrying
  `kind` (`new`, `fixed`, `fixed-rc`), `rank` (0–10) and `text` per language;
* only fetched from an **immutable** release by an accepted author — a mutable or hand-made release
  never gets its notes read, and the note “see the release page” is shown instead.

The file is a convenience, not a gate: a release without it is still offered, with the notes sheet
empty.

## 6. Order of operations

1. Tag is created (annotated, signed, pushed) — `tools/release.sh` does it.
2. The release workflow builds every platform and the Flatpak bundle, from the commit the signed tag
   names.
3. `SHA256SUMS` is generated from the assets, the notes file is written, and build provenance
   attestations are recorded for `release-assets/*`.
4. All assets, `SHA256SUMS` and the notes file are uploaded and the release is published, immutable,
   by `github-actions[bot]`.
5. **Then** the Flatpak repository is published: `flatpak-repo.yml` runs on the `workflow_run`
   completion, refuses a release that is not the bot's or not immutable, and imports the bundle.

Step 5 can be re-run at any time for any published tag; it is idempotent and is how a repository that
missed a release is repaired.

## 7. Flatpak users are separate

> [!IMPORTANT]
> The in-app updater **only self-replaces non-Flatpak builds**. Under Flatpak it shows a note and
> installs nothing (`src/service/system/sandbox.rs`). A Flatpak user is updated by
> `flatpak update` against `docs/fork-flatpak-remote.md`, and by nothing else.

That has two consequences for a release:

* the release must still carry `-linux-*.flatpak`, because the bundle is what the repository imports,
  and it is also the only manual option for a user whose remote is broken;
* the version a Flatpak user sees comes from the bundle's `--default-branch`, i.e. from
  `branch: beta|stable` handed to `flatpak.yml`, not from the tag's channel. Get the branch wrong and
  the release is in the repository on a branch nobody follows.

A Flatpak install also never migrates between channels by itself: `flatpak update` follows the branch
an app was installed on, so an `-rc.N` bundle published to `beta` keeps those users on `beta`, and a
final released to `stable` does not reach them (see “Graduating to a final release” in the runbook).

## Checklist

- [ ] Tag is `v<core>+ru`, bumped, annotated and SSH-signed by the maintainer's identity.
- [ ] `Cargo.toml`'s version matches the tag's core version.
- [ ] Assets are named `DegenView-<tag><suffix>` for every platform shipped, plus `-notes.json`.
- [ ] `SHA256SUMS` covers every shipped `DegenView-*` asset (not itself or `-notes.json`).
- [ ] Every release asset, including `SHA256SUMS` and `-notes.json`, has a build provenance
      attestation recorded before publication; `gh attestation verify <file> --repo c-surfer/degenview`
      passes.
- [ ] The release is published (`not draft`), **immutable**, authored by `github-actions[bot]`.
- [ ] The Flatpak bundle exists before publication and carries the branch users are on.
- [ ] `flatpak-repo.yml` succeeded; `flatpak remote-info --log csurfer es.nico.degenview` shows the
      new commit.
