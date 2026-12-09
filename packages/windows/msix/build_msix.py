"""Builds the Microsoft Store package (MSIX) of a Breadslicer release (#923).

The package carries the release folder that package.py wrote, the same
program as the zip and the installer. The Store signs the package: this tool
never signs, uploads or installs anything.

    python packages/windows/msix/build_msix.py --release-dir <Breadslicer-V-windows-x64> --out <new folder>

The package's identity comes from Partner Center > the app > Product
management > Product identity, kept in store-identity.json beside this file.
`--trial` packs with a stand-in identity, to check that the package builds; a
trial package cannot go to the Store.

Needs the Windows SDK (makeappx.exe and makepri.exe) and Pillow.
"""

import argparse
import json
import re
import shutil
import subprocess
import sys
from pathlib import Path
from xml.sax.saxutils import escape, quoteattr

from PIL import Image

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
LOGO = REPO / "apps" / "slicer-gui" / "assets" / "images" / "breadslicer.png"

# What the release folder holds that the package leaves out: the Explorer
# thumbnail provider needs registering, which a package does not do this way.
LEFT_OUT = {"bread_thumbnails.dll"}

# The models Breadslicer opens from Explorer, as the installer offers them.
FILE_TYPES = {
    "bread": (".bread",),
    "stl": (".stl",),
    "threemf": (".3mf",),
    "obj": (".obj",),
}

# Each tile: its size in pixels and the share of it the loaf takes, leaving
# the margin Windows draws tiles with. The 44 px icon at target sizes is the
# taskbar's and the Start list's; the unplated ones are drawn without a
# coloured plate behind them.
TILES = {
    "Square150x150Logo.png": (150, 0.66),
    "Square44x44Logo.png": (44, 0.82),
    "StoreLogo.png": (50, 0.82),
}
for size in (16, 24, 32, 48, 256):
    TILES[f"Square44x44Logo.targetsize-{size}.png"] = (size, 0.88)
    TILES[f"Square44x44Logo.targetsize-{size}_altform-unplated.png"] = (size, 0.88)

TRIAL_IDENTITY = {
    "name": "Breadslicer.Trial",
    "publisher": "CN=00000000-0000-0000-0000-000000000000",
    "publisher_display_name": "Trial",
    "display_name": "Breadslicer",
}


def store_version(version):
    """The Store's four numbers for `version`, the last one 0.

    The Store only ever takes a version above the last one it took, so the
    third number orders every release of a minor version: patch × 1000, plus
    1–99 for alpha.N, 100 + N for beta.N, 500 + N for rc.N and 999 for the
    release itself. 0.5.0-beta.5 is 0.5.105.0 and 0.5.0 is 0.5.999.0.
    Development builds (-dev.N) never go to the Store.
    """
    found = re.fullmatch(r"(\d+)\.(\d+)\.(\d+)(?:-(alpha|beta|rc)\.(\d+))?", version)
    if not found:
        raise SystemExit(f"{version}: only a release or an alpha, beta or rc goes to the Store")
    major, minor, patch, stage, n = found.groups()
    offset = {"alpha": 0, "beta": 100, "rc": 500}
    if stage is None:
        step = 999
    else:
        if not 1 <= int(n) <= 99:
            raise SystemExit(f"{version}: the number after {stage} must be 1 to 99")
        step = offset[stage] + int(n)
    build = int(patch) * 1000 + step
    if int(major) > 65535 or int(minor) > 65535 or build > 65535:
        raise SystemExit(f"{version}: too large for the Store's version")
    return f"{major}.{minor}.{build}.0"


def identity(trial):
    if trial:
        return TRIAL_IDENTITY
    path = HERE / "store-identity.json"
    if not path.is_file():
        raise SystemExit(
            f"{path} is missing: copy Name, Publisher and Publisher display name from "
            "Partner Center > Product identity (or pass --trial to only try the build)"
        )
    found = json.loads(path.read_text(encoding="utf-8"))
    if not re.fullmatch(r"[A-Za-z0-9.-]{3,50}", found.get("name", "")):
        raise SystemExit(f"{path}: name is not a package name")
    if not re.fullmatch(r"CN=[0-9A-F]{8}(-[0-9A-F]{4}){3}-[0-9A-F]{12}", found.get("publisher", "")):
        raise SystemExit(f"{path}: publisher is not Partner Center's CN=…")
    for key in ("publisher_display_name", "display_name"):
        if not found.get(key):
            raise SystemExit(f"{path}: {key} is missing")
    return found


def manifest(ident, version):
    types = "".join(
        f"""
        <uap:Extension Category="windows.fileTypeAssociation">
          <uap:FileTypeAssociation Name="{name}">
            <uap:SupportedFileTypes>{"".join(f"<uap:FileType>{e}</uap:FileType>" for e in extensions)}</uap:SupportedFileTypes>
          </uap:FileTypeAssociation>
        </uap:Extension>"""
        for name, extensions in FILE_TYPES.items()
    )
    name = escape(ident["display_name"])
    return f"""<?xml version="1.0" encoding="utf-8"?>
<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
  xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
  xmlns:uap3="http://schemas.microsoft.com/appx/manifest/uap/windows10/3"
  xmlns:uap5="http://schemas.microsoft.com/appx/manifest/uap/windows10/5"
  xmlns:desktop4="http://schemas.microsoft.com/appx/manifest/desktop/windows10/4"
  xmlns:rescap="http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities"
  IgnorableNamespaces="uap uap3 uap5 desktop4 rescap">
  <Identity Name={quoteattr(ident["name"])} Publisher={quoteattr(ident["publisher"])} Version="{store_version(version)}" ProcessorArchitecture="x64"/>
  <Properties>
    <DisplayName>{name}</DisplayName>
    <PublisherDisplayName>{escape(ident["publisher_display_name"])}</PublisherDisplayName>
    <Logo>Assets\\StoreLogo.png</Logo>
  </Properties>
  <Dependencies>
    <TargetDeviceFamily Name="Windows.Desktop" MinVersion="10.0.17763.0" MaxVersionTested="10.0.26100.0"/>
  </Dependencies>
  <Resources>
    <Resource Language="en-us"/>
  </Resources>
  <Applications>
    <Application Id="Breadslicer" Executable="breadslicer.exe" EntryPoint="Windows.FullTrustApplication" desktop4:SupportsMultipleInstances="true">
      <uap:VisualElements DisplayName="{name}" Description="Slicer for resin (MSLA) 3D printers"
        BackgroundColor="transparent" Square150x150Logo="Assets\\Square150x150Logo.png" Square44x44Logo="Assets\\Square44x44Logo.png"/>
      <Extensions>{types}
        <uap3:Extension Category="windows.protocol">
          <uap3:Protocol Name="breadslicer" Parameters="&quot;%1&quot;"/>
        </uap3:Extension>
        <uap5:Extension Category="windows.appExecutionAlias" Executable="sc-slicer-cli.exe" EntryPoint="Windows.FullTrustApplication">
          <uap5:AppExecutionAlias desktop4:Subsystem="console">
            <uap5:ExecutionAlias Alias="sc-slicer-cli.exe"/>
          </uap5:AppExecutionAlias>
        </uap5:Extension>
      </Extensions>
    </Application>
  </Applications>
  <Capabilities>
    <rescap:Capability Name="runFullTrust"/>
  </Capabilities>
</Package>
"""


def tile(logo, size, share):
    canvas = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    box = logo.getbbox()
    mark = logo.crop(box)
    scale = size * share / max(mark.size)
    drawn = mark.resize(
        (max(1, round(mark.width * scale)), max(1, round(mark.height * scale))),
        Image.Resampling.LANCZOS,
    )
    canvas.alpha_composite(drawn, ((size - drawn.width) // 2, (size - drawn.height) // 2))
    return canvas


def sdk_tool(name):
    kits = Path("C:/Program Files (x86)/Windows Kits/10/bin")
    found = sorted(
        kits.glob(f"10.*/x64/{name}"),
        key=lambda p: tuple(int(v) for v in p.parent.parent.name.split(".")),
    )
    if not found:
        raise SystemExit(f"{name} not found: install the Windows SDK")
    return str(found[-1])


def release_version(release_dir):
    found = re.fullmatch(r"Breadslicer-(.+)-windows-x64", release_dir.name)
    if not found:
        raise SystemExit(f"{release_dir}: not a release folder from package.py")
    return found.group(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--release-dir", type=Path, required=True, help="Breadslicer-V-windows-x64 from package.py")
    parser.add_argument("--out", type=Path, required=True, help="a new folder for the package")
    parser.add_argument("--trial", action="store_true", help="a stand-in identity: builds, never goes to the Store")
    args = parser.parse_args()

    release = args.release_dir.resolve()
    version = release_version(release)
    ident = identity(args.trial)
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)

    stage = out / "package"
    shutil.copytree(release, stage, ignore=lambda _d, names: [n for n in names if n in LEFT_OUT])
    assets = stage / "Assets"
    assets.mkdir()
    logo = Image.open(LOGO).convert("RGBA")
    for name, (size, share) in TILES.items():
        tile(logo, size, share).save(assets / name)
    (stage / "AppxManifest.xml").write_text(manifest(ident, version), encoding="utf-8")

    log_path = out / "build.log"
    with log_path.open("x", encoding="utf-8") as log:
        def run(command):
            log.write("> " + " ".join(command) + "\n")
            log.flush()
            subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, check=True, timeout=600)

        makepri = sdk_tool("makepri.exe")
        config = out / "priconfig.xml"
        run([makepri, "createconfig", "/cf", str(config), "/dq", "en-US", "/pv", "10.0.0", "/o"])
        run([makepri, "new", "/pr", str(stage), "/cf", str(config), "/mn", str(stage / "AppxManifest.xml"),
             "/of", str(stage / "resources.pri"), "/o"])
        suffix = "-trial" if args.trial else ""
        msix = out / f"Breadslicer-{version}{suffix}.msix"
        run([sdk_tool("makeappx.exe"), "pack", "/d", str(stage), "/p", str(msix), "/h", "SHA256", "/o"])

    shutil.rmtree(stage)
    config.unlink()
    print(f"MSIX {msix}")
    print(f"VERSION {store_version(version)}")
    print(f"BYTES {msix.stat().st_size}")
    print("Not signed, uploaded or installed: the Store signs it.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
