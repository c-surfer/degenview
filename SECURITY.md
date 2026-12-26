# Security policy

## Reporting a vulnerability

Please report it privately through
[GitHub's private vulnerability reporting](https://github.com/c-surfer/degenview/security/advisories/new)
(Security tab, "Report a vulnerability"). Do not open a public issue or discussion for it.

Include what you found, how to reproduce it, and the version (Settings > About). You will get a
reply as soon as the maintainer can; this is a one-person project, so please allow some days.

## What counts

- Anything that lets someone run code on a user's machine or read their keys, portfolio or API
  tokens: the app, its MCP server, Pine scripts, imported files, the auto-updater.
- Anything that lets someone put a file in front of the updater, or into a release.
- Weaknesses in how releases are built and published (the workflows in `.github/`, `tools/`).

## How releases are protected

Fork releases (`v<version>+ru`) are built by the `build-all-os.yml` workflow in
[`c-surfer/degenview`](https://github.com/c-surfer/degenview) and published as an immutable GitHub
release by `github-actions[bot]`. The workflow's guard only checks that the tag exists and names the
commit being built (`GITHUB_SHA`); the tag is created annotated and signed by the release process,
and the in-app updater verifies its signature. Releases built by the updated workflow carry a
`SHA256SUMS` file and a build provenance attestation for every asset, starting with the next release
after this change; `v0.6.0-rc.61+ru` and earlier releases predate them. Check a download with:

    sha256sum -c --ignore-missing SHA256SUMS        # only files present in the folder are checked
    shasum -a 256 -c --ignore-missing SHA256SUMS    # macOS
    gh attestation verify <file> --repo c-surfer/degenview

The Windows and macOS builds of the fork are not code-signed (macOS is signed ad-hoc only), Linux
binaries are unsigned, and the Flatpak bundle is published as built. The attestation, the immutable
release and `SHA256SUMS` are what bind them to the workflow run. On Windows, SmartScreen may warn on
first launch: click **More info → Run anyway** («Подробнее → Выполнить в любом случае» in Russian).
If Microsoft Defender flags the file wrongly, report it at
<https://www.microsoft.com/en-us/wdsi/filesubmission>. Details:
[docs/agent-guides/releases-updates.md](docs/agent-guides/releases-updates.md) and
[docs/fork-releases.md](docs/fork-releases.md).

Dependencies are checked for known vulnerabilities, yanked versions and unexpected sources on every
pull request (`deny.toml`).
