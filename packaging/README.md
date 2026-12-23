# Packages

Package definitions for Scoop, the AUR and Nix. They install the releases
published on [latch-remote/latch-releases](https://github.com/latch-remote/latch-releases)
and are checked by `.github/workflows/packaging.yml`. Nothing here is
published automatically. User instructions are in the
[README](../README.md#package-managers).

| Path | What it is |
|---|---|
| `scoop/latch.json` | Scoop manifest for `latch-windows-x64.zip` |
| `aur/latch-remote-bin/` | AUR package of the Linux release binaries, x86_64 and aarch64 |
| `nix/package.nix` | Nix package built from this tree (`packages.latch` in `flake.nix`) |
| `nix/bin.nix` | Nix package of the Linux release binaries (`packages.latch-bin`) |

The AUR name is `latch-remote-bin` because `latch` and `latch-bin` already
belong to an unrelated terminal multiplexer. All
packages install the program as `latch-host`, the release's name for it.

## After a release

```sh
python3 scripts/bump-packaging.py X.Y.Z
```

This reads the release's `SHA256SUMS`, then rewrites the Scoop manifest, the
PKGBUILD and its `.SRCINFO`, and `nix/bin.nix`.
Commit the result. CI checks that each `.SRCINFO` matches
`makepkg --printsrcinfo`, builds and installs the AUR package in an Arch
container, runs `nix flake check` on x86_64 and aarch64, and installs the
Scoop manifest on Windows. `python3 scripts/bump-packaging.py --check`
verifies the committed hashes against the published release. The Nix source
package needs no hashes: it builds the tree with `Cargo.lock`.

Scoop's `checkver` and `autoupdate` let a bucket's own automation follow
releases without this script.

## Publishing

**Scoop.** Published in [latch-remote/scoop-bucket](https://github.com/latch-remote/scoop-bucket)
as `bucket/latch.json`, copied from `scoop/latch.json` here. Users run
`scoop bucket add latch https://github.com/latch-remote/scoop-bucket` and
`scoop install latch/latch`. The bucket's Excavator workflow runs
`checkver` every four hours and commits new versions itself, so a release
needs no change there. Copy the manifest across only when something other
than the version and hash changes.

The AUR and nixpkgs packages are not published yet. Each needs an account
owned by a maintainer.

**AUR.** With an AUR account and an SSH key registered on it:

```sh
git clone ssh://aur@aur.archlinux.org/latch-remote-bin.git
cp packaging/aur/latch-remote-bin/{PKGBUILD,.SRCINFO,latch-host.desktop,latch-host.png} latch-remote-bin/
cd latch-remote-bin && git add -A && git commit -m 'Update to X.Y.Z' && git push
```

The first push creates the package. Later releases repeat the copy after
the bump script.

**Nix.** The flake works directly from this repository
(`nix run github:latch-remote/latch`) for people with access to it. A nixpkgs
package can use only the release binary (`nix/bin.nix`), because the source is
not public.

Once a package is live, link it from the README and from
[issue #81](https://github.com/latch-remote/latch/issues/81).
