# Windows packaging

A release ships two files: an installer and a portable zip. Both are built
from the same release folder, on the development machine (or by
`.github/workflows/release.yml`, run by hand):

1. `portable/package.py` writes the release folder and its zip: the two
   executables, the Visual C++ runtime they load (`vcruntime140.dll`,
   `vcruntime140_1.dll`, `msvcp140.dll`, so they run on a computer without
   it), the Explorer thumbnail provider of .bread files
   (`bread_thumbnails.dll`, built from bread-format's `bread-thumbnails`
   crate with `-C target-feature=+crt-static`), the bundled profiles, the
   licence, the notices, and the read-me files.
2. `installer.py` compiles `breadslicer.iss` with Inno Setup 6 into
   `Breadslicer-<version>-windows-x64-setup.exe`.

The installer installs for the person running it, with no administrator
rights, unless they pick everyone. It makes .bread open with Breadslicer and
registers the thumbnail provider (on the .bread key, whichever program opens
.bread), puts Breadslicer in "Open with" for STL, 3MF and OBJ without taking
them from the program that opens them now, and can add the command-line tool
to the PATH. Uninstalling takes all of it off; the person's settings and
profiles stay in their data folder.

A dev build (version `X.Y.Z-dev.N`, built with `BREADSLICER_VERSION` set to it)
gets an installer of its own, Breadslicer Dev: its own app id, folder, Start
menu entry and uninstaller, so it installs beside the release and each one
updates on its own. It takes .bread only when asked, and leaves the thumbnail
provider to the release when that one registered it.

Neither file is signed.

## Microsoft Store

`msix/build_msix.py` packs a release folder from `package.py` into an MSIX for
the Microsoft Store, with only the Windows SDK's `makepri.exe` and
`makeappx.exe`:

    python packages/windows/msix/build_msix.py --release-dir <Breadslicer-V-windows-x64> --out <new folder>

The package holds the same program as the zip and the installer, without the
thumbnail provider. Its identity (name, publisher, publisher display name,
display name) comes from Partner Center > Product identity and is kept in
`msix/store-identity.json`; `--trial` packs with a stand-in identity only to
check that the package builds. The Store signs the package; the script never
signs, uploads or installs anything.

The Store wants four numbers, the last one 0, and always a higher version than
the last one it took. The third number orders every release of a minor
version: patch × 1000, plus 1–99 for alpha.N, 100 + N for beta.N, 500 + N for
rc.N and 999 for the release itself (0.5.0-beta.5 is 0.5.105.0). Development
builds never go to the Store.

The package puts Breadslicer in "Open with" for .bread, STL, 3MF and OBJ,
declares the `breadslicer:` link scheme and puts `sc-slicer-cli.exe` on the
PATH. Run from the package, Breadslicer leaves its updates to the Store: it
never checks GitHub, and Help > Check for Updates opens the Store's downloads
page.
