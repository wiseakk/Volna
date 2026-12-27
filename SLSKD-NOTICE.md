# Bundled slskd notice

The `volna-slskd/` folder in this archive contains the **official, unmodified
slskd 0.26.2 release binary** for this platform, downloaded from the upstream
project and verified against the published SHA-256 digests before bundling.

- slskd is licensed under the **GNU Affero General Public License v3.0**.
  The full license text ships next to the binary at `volna-slskd/LICENSE`.
- Complete corresponding source code for the exact bundled version:
  <https://github.com/slskd/slskd/tree/0.26.2> (tag `0.26.2`). The unmodified
  release archives are published at
  <https://github.com/slskd/slskd/releases/tag/0.26.2>.
- Official archive SHA-256 digests (verified before bundling):
  - `slskd-0.26.2-win-x64.zip`:
    `ffe186ecbedce15bf19b6a690c6213c669f34acc793ef53aa92390a5cd9c48f0`
  - `slskd-0.26.2-osx-x64.zip`:
    `1df5c0cbe3b44dd6fae78f2461b5dd3353930a3c5b4128a8309d63b6bd435d95`

Volna starts slskd only as a local child process bound to 127.0.0.1, with a
temporary API key, no folder sharing configured by default, and the user's
Soulseek credentials stored in the operating system's credential storage. The
child process is stopped when Volna exits.

Bundling the unmodified binary together with this notice, the AGPL license
text, and the link to the exact source revision satisfies the AGPL-3.0
corresponding-source requirements for the slskd portion of these archives.