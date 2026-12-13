# The fork's own Flatpak remote

This is the runbook for the Flatpak channel this fork publishes itself:
`https://c-surfer.github.io/degenview/degenview-fork.flatpakrepo`.

It exists because a Flatpak user has no other way to update. The app cannot replace itself inside
the sandbox and does not try, it shows a note instead (`src/service/system/sandbox.rs`), and the
in-app updater only installs a tarball or a zip over a non-Flatpak build
(`docs/agent-guides/releases-updates.md`, "Trust and packaging"). **No remote, no updates.**

| Piece | Where |
| --- | --- |
| App id | `es.nico.degenview` — unchanged, so an existing installation migrates in place |
| Workflow | `.github/workflows/flatpak-repo.yml` |
| Published page | `https://c-surfer.github.io/degenview/` (branch `gh-pages`) |
| OSTree repository | `https://c-surfer.github.io/degenview/repo/` |
| Remote file | `https://c-surfer.github.io/degenview/degenview-fork.flatpakrepo` |
| Ref served | `app/es.nico.degenview/x86_64/beta` (and `aarch64` once that bundle is built) |
| Release contract it consumes | `docs/fork-releases.md` |

The branch is `beta` because that is what this fork cuts: an `-rc.N` tag, the branch
`build-all-os.yml` passes to `flatpak.yml`. A final release would be published to `stable`, and an
installation already on `//beta` would not follow it — `flatpak update` never moves an app to another
branch. If that ever happens, publish the final on both branches (see "Graduating to a final" below).

## One-time setup

### 1. Create the signing key

The repository summary and every commit in it are signed; a client refuses a repository whose
signature it cannot check with the key in the `.flatpakrepo` file. Keep the key off this machine's
disk once it is uploaded: the workflow is the only thing that signs.

```bash
export GNUPGHOME="$(mktemp -d)"
chmod 700 "$GNUPGHOME"

# ed25519, signing only, no expiry: this key must outlive the channel. No passphrase, because CI
# cannot type one; the secret is protected by GitHub's storage and by who can read it, nothing else.
gpg --batch --pinentry-mode loopback --passphrase '' \
  --quick-generate-key "DegenView fork Flatpak signing <flatpak@c-surfer.invalid>" ed25519 sign never

gpg --list-secret-keys --keyid-format=long
```

Copy the **fingerprint** of the new key (the `fpr` line, no spaces). Then export both halves:

```bash
KEY_ID=<the fingerprint>

gpg --armor --export-secret-keys "$KEY_ID" > "$GNUPGHOME/private.asc"
gpg --armor --export "$KEY_ID" > "$GNUPGHOME/public.asc"
```

Back up `private.asc` **and** `public.asc` somewhere durable (a password manager, not the
repository). Losing the private key means losing the channel: every user has to re-add the remote
before their next update (see "Rotating the key"). Losing the public key is harmless — the workflow
writes it into the `.flatpakrepo` file from the private key on every run.

> [!IMPORTANT]
> Neither file is committed, and neither goes into `.github/`, `docs/`, an issue or a log. The only
> stored copy is the repository secret below.

### 2. Store the two secrets

```bash
gh secret set FLATPAK_GPG_KEY_ID      --repo c-surfer/degenview --body "$KEY_ID"
gh secret set FLATPAK_GPG_PRIVATE_KEY --repo c-surfer/degenview < "$GNUPGHOME/private.asc"
gh secret list --repo c-surfer/degenview
```

Now remove the working copies:

```bash
gpgconf --homedir "$GNUPGHOME" --kill all
shred -u "$GNUPGHOME/private.asc" 2>/dev/null || rm -f "$GNUPGHOME/private.asc"
rm -rf "$GNUPGHOME"
unset GNUPGHOME
```

The workflow reads them as `${{ secrets.FLATPAK_GPG_KEY_ID }}` and
`${{ secrets.FLATPAK_GPG_PRIVATE_KEY }}`. It declares `environment: flatpak-repo`, so the same two
names also work as **environment** secrets on an environment of that name, should you later want
required reviewers on a publication. GitHub creates the environment on the first run if it does not
exist.

### 3. Let Pages serve the branch

Settings ▸ Pages ▸ Build and deployment ▸ Source: **Deploy from a branch**, branch **`gh-pages`**,
folder **`/ (root)`**. Do this once, after the first publication has created the branch; the default
URL is `https://c-surfer.github.io/degenview/`, which is what the workflow writes into the
`.flatpakrepo` file.

The workflow does not use the Pages artifact flow: a branch gives `flatpak` one stable URL that
never changes with a deployment id.

### 4. Publish once

Actions ▸ **Flatpak repository** ▸ Run workflow, with `tag` set to a published fork release
(`v0.6.0-rc.51+ru`) or empty for the newest one. Expect:

1. `resolve` finds the release, checks it was published by `github-actions[bot]`, is immutable and
   carries `DegenView-<tag>-linux-x64.flatpak`.
2. `publish` imports the bundle, signs the commits and the summary, writes the page and pushes
   `gh-pages`.

Afterwards these must be true:

```bash
curl -fsSL https://c-surfer.github.io/degenview/degenview-fork.flatpakrepo | head -5
curl -fsSI https://c-surfer.github.io/degenview/repo/summary.sig   # HTTP 200
curl -fsSL https://c-surfer.github.io/degenview/repo/summary | head -c 100
```

The deploy itself shows up as a separate run named “pages build and deployment”; it takes a minute
or two after the push.

## Automatic publication

`flatpak-repo.yml` also runs by itself:

* after `Build All OS Installers` (the fork's release workflow) finishes on a tag push — that is the
  normal path, because only then do the bundles exist;
* on a tag push to `v*`, which waits up to an hour for the release to appear. The tag gate inside the
  job accepts only `…-ru` or `…+ru` tags, so tags mirrored from upstream do nothing.

`+` is a wildcard character in a GitHub Actions tag filter and escaping it is a trap, which is why the
filter is broad and the gate is a shell check.

A run for a tag that is already published is harmless: the import finds the same commits, the
repository summary is rewritten, and the push becomes a no-op if nothing changed.

## What users run

Add the remote once. Their distribution's Flatpak already has Flathub, which supplies the
`org.freedesktop.Platform//26.08` runtime; the `.flatpakrepo` file names it as `RuntimeRepo` anyway.

```bash
flatpak remote-add --if-not-exists csurfer https://c-surfer.github.io/degenview/degenview-fork.flatpakrepo
flatpak install csurfer es.nico.degenview//beta
```

If the app is installed **system-wide** (`/var/lib/flatpak`, the usual case for a distribution
install), everything has to be system-wide too, or `flatpak update` for that installation will not
see the new remote:

```bash
sudo flatpak remote-add --if-not-exists csurfer https://c-surfer.github.io/degenview/degenview-fork.flatpakrepo
sudo flatpak install csurfer es.nico.degenview//beta
```

Use `--system` instead of `sudo` if they prefer; what matters is that the remote and the app live in
the same installation. `flatpak list --app --columns=installation,application,branch,origin` says
which one that is.

### The one-time migration from a bundle or a dead remote

Most existing installs came from a `.flatpak` bundle or from a remote that is no longer
configured — `degenview-origin` for the upstream repository, or no origin at all for a bundle
installed by hand. For those, `flatpak update` says **nothing at all**: an installed app is updated
from the remote recorded as its *origin*, and that remote does not exist here, so there is nothing to
ask. It is not "up to date", it is "no source".

```bash
# 1. What is installed, and where it came from
flatpak list --app --columns=installation,application,branch,origin,commit
flatpak info es.nico.degenview | grep -i origin      # e.g. degenview-origin
flatpak remotes                                       # degenview-origin is not in this list

# 2. Add the fork's remote, then reinstall onto it. --reinstall replaces the commit and records
#    `csurfer` as the origin; without it flatpak only says the app is already installed.
flatpak remote-add --if-not-exists csurfer https://c-surfer.github.io/degenview/degenview-fork.flatpakrepo
flatpak install --reinstall csurfer es.nico.degenview//beta

# 3. From here on it is an ordinary remote install
flatpak update
```

`--reinstall` keeps the app's data: settings, charts, watchlists and API keys live in
`~/.var/app/es.nico.degenview`, and the app id does not change. If a user starts from an uninstall
instead, the answer to “delete the app's data?” is **no**.

The branch after `//` must be the one already installed (`flatpak list` says `beta`), because
`flatpak update` follows the branch an app was installed on and never switches it. Installing a
second branch of the same app id leaves two copies of the same app installed and `flatpak run`
confused about which is current.

## Verifying an installation

```bash
flatpak remotes --columns=name,url,options          # csurfer → the degenview-fork.flatpakrepo URL
flatpak remote-info csurfer es.nico.degenview       # Latest commit, and the version it carries
flatpak remote-info --log csurfer es.nico.degenview # commit history: one entry per publication
flatpak update --appstream                          # refresh what the app store shows
flatpak update                                      # what the user actually gets
flatpak info --show-origin es.nico.degenview        # origin: csurfer
flatpak history | head -20                           # install and update transactions
flatpak run es.nico.degenview
```

Inside the app, the build id and version are in About; the version must match the tag the release
was cut from. `flatpak remote-info --log` is the one command that shows whether the repository moved:
its top entry is the commit the last publication imported.

A signature problem reads `GPG signatures found, but none are in trusted keyring` (or
`Can't check signature: public key not found`). That is a key mismatch, not a broken download: the
remote's stored key differs from the one the repository is signed with. Fix it as described under
"Rotating the key".

## Rotating the key

A client pins the key it got when the remote was added. A new signing key therefore breaks every
existing installation until each one re-adds the remote:

1. Create the new key as in step 1 and update both secrets.
2. Publish once. From now on the repository is signed by the new key.
3. Every user runs:

   ```bash
   flatpak remote-delete csurfer
   flatpak remote-add csurfer https://c-surfer.github.io/degenview/degenview-fork.flatpakrepo
   flatpak update
   ```

   The installed app stays where it is; only the remote's stored key changes. Without the re-add,
   `flatpak update` fails with the signature error above.

**Not verified:** signing with both the old and the new key during a transition (`flatpak build-sign
--gpg-sign` takes the option more than once, and `GPGKey=` may take one base64 key per line) would
let users keep updating without the re-add. Nobody has tried it here, and a mistake in that window
leaves users unable to update at all, so the re-add above is the documented path.

## Graduating to a final release

`build-all-os.yml` currently builds every bundle on `beta`. If the fork ever ships a final version
(no `-rc.` in the tag), the release workflow must pass `branch: stable` for it. Then publish it to
`beta` as well, or users who installed `//beta` stop receiving updates — upstream's repository does
exactly this (`docs/flatpak.md`, "Hosted repo"):

```bash
# in the publish job, after signing; the commit is copied, not rebuilt, so it stays signed
flatpak build-commit-from --src-ref="app/es.nico.degenview/x86_64/stable" \
  --dst-ref="app/es.nico.degenview/x86_64/beta" --timestamp=NOW \
  --gpg-homedir="$GNUPGHOME" --gpg-sign="$KEY_ID" "$REPO"
```

That command is documented here and deliberately not in the workflow: it has never been run in this
repository, and a copy that lands unsigned or on the wrong ref is worse than a branch that lags.

## What must not happen

> [!WARNING]
> `es.nico.degenview` is **upstream's app id**, not one this fork owns. Two remotes serving
> `app/es.nico.degenview/x86_64/beta` must never both be configured — the fork's `csurfer` and
> upstream's `degenview`, or `flathub`, if the app is published there. `flatpak install` then asks
> which remote is meant, or silently installs one while the other holds a newer commit, and
> `flatpak update` follows whichever origin the installed copy recorded.

Concretely:

* Never add `csurfer` to a system-wide `/etc/flatpak/remotes.d/` or to a distribution's default
  remote list: that would push a fork build to people who asked for upstream, and the id collision
  would apply to every user of the machine.
* Never point the fork's remote at a bundle built from upstream's source, and never upload a bundle
  here that was not built by the release workflow: a Flatpak install has no self-check beyond the
  repository signature, so what is imported is what users run.
* Never install upstream's app and this fork side by side. They share the app id and therefore the
  data directory: the second install takes over the first one's settings and API keys, and the older
  copy's origin is gone.
* Do not set a `CollectionId`/`DeploySideloadCollectionID` on the repository. It binds every
  installed copy to this repository's collection for peer-to-peer transfers, and it outlives the
  decision: a bundle could then only update from a repository with that id.
* Do not enable `--no-gpg-verify` anywhere in the workflow. An unsigned repository would make the
  whole channel equivalent to a downloaded bundle, with no way to tell a replaced app from an
  updated one.

## Limits and what is unverified

* **1 GB per published site.** `flatpak build-update-repo --prune --prune-depth=2` keeps the current
  commit, its parent and the delta between them, so the page holds roughly one copy of the app per
  architecture plus one delta. That fits; a few dozen releases of an app this size would not. Upstream
  serves its repository from Pages the same way (`docs/flatpak.md`).
* **100 MB per file.** A static delta is split into parts, and an OSTree object is one file of the
  app, so a push that hits the limit is a surprise rather than the norm. If it happens, git fails on
  that path and the publication stops; nothing is published half-written.
* GitHub Pages is a CDN for files, not a package index: it caches. Right after a publication
  `flatpak update` can take a few minutes to see the new summary; that is expected, and the note the
  app shows says “if”.
* **Not verified:** the whole workflow has not run. Nobody has pushed a signed repository to Pages
  from this repository, and nobody has installed from
  `https://c-surfer.github.io/degenview/degenview-fork.flatpakrepo` on a real machine. What *was*
  verified: every `flatpak` flag used here against flatpak 1.14.6 (`build-import-bundle`,
  `build-sign PATH [ID [BRANCH]]`, `build-update-repo --prune --prune-depth --generate-static-deltas
  --gpg-sign --gpg-homedir`), that `build-import-bundle` refuses to create a repository (hence
  `ostree init --mode=archive`), that the `flatpakrepo` keys `Url`, `GPGKey`, `DefaultBranch`,
  `RuntimeRepo`, `Homepage` and `SuggestRemoteName` exist, and that the shallow-fetch/force-push
  sequence works against a bare repository.
* The pinned Flathub image is the one `flatpak.yml` builds in. It may or may not carry `gpg`, `git`
  and `ostree`; the publish job installs the missing ones with `apt-get` and says so in the log
  rather than guessing at another image's digest.
