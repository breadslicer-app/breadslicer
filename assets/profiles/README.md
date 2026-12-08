# Bundled profiles

The profile library an installation ships with: one printer profile per
machine, one material profile per resin, and in `images/` the product
photo each printer profile points at. Profiles a user saves themselves
live in their own library, where a matching id wins over anything here.

This page says where these numbers came from.

## Printers

The printers come from UVtools' printer catalog: the PrusaSlicer printer
profiles UVtools bundles for every resin printer it converts files for
(`PrusaSlicer/printer/*.ini`), published under the AGPL-3.0 with UVtools
(Tiago Conceição (sn4k3) and UVtools contributors,
<https://github.com/sn4k3/UVtools>). These were read from UVtools v7.1.1,
commit `8b5c91fd41b60bd6265ba1c1f2b2b64636b873e8`, whose installed copy holds
the same 154 files. The converter's `uvtools` format reads them:

```
profiles-converter --format uvtools   --input <UVtools>/PrusaSlicer/printer   --printer-library assets/profiles --out assets/profiles
```

From each profile a printer takes its panel (pixels and millimetres, hence
its pixel size), its mirror, its build height and the file UVtools converts
a slice to for it, at the revision UVtools writes when the profile names
none. The print values UVtools starts a file from (lift heights and speeds,
waits, light power) are not taken: they belong to a resin, and the resin
profiles carry them. UVtools states nothing about a 2 stage platform move,
transition layers, a camera or a photo, so a printer that comes only from
there declares none of them. Its family is the series its name opens with, as it is for every printer
here (the Photon Mono M7 Pro's is Photon).

55 of these machines take a file nothing in Breadslicer writes yet (NanoDLP,
SVGX, CWS, LGS, FDG, ZIP, ...), and so does the Jupiter 2 (GOO v5.1). Their
profiles name the format all the same, and the Slice panel says that it
cannot export it.

The Anycubic and ELEGOO printers take their panel, mirror, height and file
from UVtools' catalog like every other, and what UVtools does not state from
their makers: the 11 machines ELEGOO publishes a 2 stage platform move for
declare it. ELEGOO publishes Wi-Fi file transfer for the Mars 4 Ultra and
the Saturn 3 Ultra (<https://www.elegoo.com/blogs/3d-printer-user-guide/learn-more-about-new-products-2023>,
and the Mars 4 Ultra and Saturn 3 Ultra product sheets), and Wi-Fi with a
camera for the Mars 5 Ultra (<https://www.elegoo.com/pages/elegoo-mars-5-series>),
the Saturn 4 Ultra (<https://www.elegoo.com/pages/elegoo-saturn-4-ultra>) and
the Saturn 4 Ultra 16K
(<https://www.elegoo.com/blogs/news/elegoo-unveils-saturn-4-ultra-16k-a-major-leap-in-accuracy-and-user-experience>).
Those 5 declare SDCP, the protocol of the boards they run, published by
CBD (<https://github.com/cbd-tech/SDCP-Smart-Device-Control-Protocol-V3.0.0>);
a Mars 5 Ultra has taken files and started prints from Breadslicer over it.
Their photos are the makers' own (see `images/README.md`).

Against the first figures these profiles had, UVtools made every Anycubic machine
mirror in X, laid the Photon S, Photon Zero, Photon Mono, Mono SE and
Mono SQ panels out as UVtools lists them (1440 x 2560 for the Photon S,
not 2560 x 1440), gave the Photon M3 Premium its 7680 x 4320 panel, put
the Mars 2 Pro panel the same way round, raised the Saturn 3 to 250 mm, and
added the file UVtools writes for the Jupiter (CTB v5, encrypted), the
Mars 2 Pro (CTB v4), the Mars 4 Ultra, the Saturn 3 and the Saturn 3 Ultra
(GOO). UVtools lists the Photon M3 Plus and the Photon Mono X 6K, one
machine, as 2 printers, and the Saturn 4 Ultra as the Saturn 4 Ultra 12K;
each is the one profile we ship for it.

The Jupiter SE and Mars 3 Pro are not in UVtools' catalog. Their panel
and plate are the ones Siraya Tech's CHITUBOX exports for them state
(below).

16 machines that are not in UVtools' catalog take their panel in pixels, pixel
size, build volume and print file from what their makers publish: the Halot
Mage S, Play, R6, X1 Max and X1 Neo (Creality); the Mars Pro (ELEGOO); the
Sonic Mega 8K S and V2, Mighty 12K Upgrade, Mighty Revo 16K and 16K Max, and
Sonic XL 4K 2022 (Phrozen); the GK3, GK3 Pro, GK3 Ultra and S10
(UniFormation). Their plate is the panel's pixels times the pixel size. Makers
do not publish the mirror: each takes its family's, as the catalog has it
(Halot X1 machines none, the other Halot CXDLP v4 machines X, the Sonic XL
none, every other one X), and its file version is the one the catalog gives
the machines it shares a file with.

4 things in the ELEGOO profiles were set apart from their first figures. The Mars 5 builds
150 mm tall, which is the figure ELEGOO publishes (and UVtools states). The
11 machines ELEGOO publishes a 2 stage platform move for declare that they
can do it. The Mars 5 Ultra keeps both of the file formats it is bound to,
where one per machine was named before. The Mars 2 Pro mirrors in X, like
the other ELEGOO machines.

The Photon Mono M7 Pro is kept as it is, whatever UVtools states: its
profile is checked against files that print on it. Its panel is 16.8 x 24.8
µm, so 126.976 mm deep, as UVtools also states for the M7 and the P1, and it
mirrors in X: Lychee rasterises it at 24.8 µm in Y (its header says
126.48 mm all the same), and Photon Workshop's files match ours with no
mirror only when X is mirrored. It also runs the 2 stage move and 6
transition layers, as those Lychee files do.

The 6 machines that take Anycubic's ZIP file (the Photon Mono M7, M7 Pro,
M7 Max and 4 Ultra, and the Photon P1 and P1 Max) carry a time calibration
measured on a Photon Mono M7 Pro: each layer takes 1.14 s more than its
record adds up to (ramping the platform, loading the next image), and each
print 144 s more (homing, warming the resin). Those 2 figures were fitted
against 23 prints on that machine, each timed from when its file reached
the machine to when the machine reported it done, and put every one of
them within 6 % of that time, where the bare schedule fell short by 16 %
on average and by up to 44 % on short prints. The other 5 machines have
not been timed; they run the same firmware and take the same figures until
they are.

The Creality Halot One's plate is laid out 128 mm wide and 81 mm deep, as
the machine stands, where UVtools lists the panel as 81 x 128. Its files
still carry the panel's 1620 x 2560 pixels: the profile turns the stored
image a quarter turn (`panel_rotation = "ccw90"`), so the file's 2560
pixel axis runs along the plate's X, and that is what UVtools states.
Lychee's files for this machine are laid out the same way: its `.cxdlp` of
a scene is its `.pwsz` of that scene transposed, and Breadslicer's pair
relates the same way. The Halot One, One Pro and One Plus write CXDLP v2
first, the dialect of the Lychee files the Halot One prints from, with v3,
which UVtools writes, as the alternative. Other Halot machines take v3.

Some figures in UVtools' catalog look unlike their machines, and are kept as
it states them: the Wanhao CGR Mono's 1620 x 2560 pixels on a 192 x 120 mm
plate, and the Longer Orange 4K's 31.5 x 10.5 µm pixel. Neither format is
written yet.

`any-printer` names no printer in the library: a resin's
`any-printer` block holds the values for any printer without a block of
its own.

## Resins

Siraya Tech's print settings are converted from the CHITUBOX exports
Siraya Tech publishes for each printer, its "Chitubox - 50um Profiles"
(read on 2026-12-07):

- <https://siraya.tech/pages/print-settings-download>

```
profiles-converter --format siraya-profiles --input <unzipped .cfgx and .cfg files>   --printer-library assets/profiles --material-curation apps/profiles-converter/data/materials.toml   --out <dir>
```

An export is filed under our printer by the machine it names and its panel;
the ones for machines we do not ship are left out (EPAX, the Phenom Prime,
the Phenom L 8K kit, whose export names no machine). Siraya Tech calibrates
the Photon Mono X 6K and the Photon M3 Plus apart; we ship them as one
profile, which takes the Mono X 6K's. A profile named past its layer height
(`- 50um - 80 Light`) is a variant of the plain one and is left out; advice in
a name (`Use Extra Heavy support`) is not a resin's. The exports state no
densities. Each one was read off Siraya Tech's own data sheet for that
resin, and the converter records which page it came from and the day that
page was read.

ELEGOO's settings are converted from the resin settings ELEGOO
publishes for their own machines:

- <https://eu.elegoo.com/es-se/blogs/3d-printer-user-guide/hoja-de-configuracion-de-resina-de-impresoras-elegoo>
- <https://drive.google.com/file/d/1_jnyMfNkm4sPJhKyN46ey5CO-ks4MRyR/view>
- <https://wiki.elegoo.com/en/resin-settings>, the newer of the two: it
  covers the Mars 5 Ultra, the Saturn 4 Ultra and the Saturn 4 Ultra 16K.
  The converter reads a saved copy of the page (`--format elegoo-settings
  --input resin-settings.html`). Those three tilt their vat on the
  normal layers and the page states no travel for them; their bottom
  layers lift, so each block takes the travel ELEGOO states for the same
  resin on the Mars 5 or the Saturn 4, and says so in a note.

Most exposures there are published as a range. A profile takes the high
end of the range for the bottom exposure and the low end for the normal
one, which is what ELEGOO's own slicer writes for the same resin on the
same machine. A resin published at both layer heights becomes 2
profiles, because its exposures differ between them, and the height is
part of the name and of the id.

Those pages state no density and no bottom layer count, so the ELEGOO
profiles carry neither, and the slicer reports the value it puts in
their place.

Some exceptions:
- Rapid Standard (Grey): ELEGOO ships a bottle of it with the Mars 5
  and prints its figures in that machine's manual.

`generic-standard` and `generic-abs-like` are generic profiles, not associated
to any real resin.

`anycubic-standard-resin-grey-50um` carries the settings its owner prints
Anycubic Standard Grey with on a Photon Mono M7 Pro, the same ones the
Lychee files that print correctly on it hold (UVtools reads them back
identically from both). The 6 transition layers belong to the M7 Pro's
profile, and the resin's price is not a profile field.

The Creality Halot X1, X1 Neo and X1 Max resins come from the resin
parameter tables of Creality's wiki pages for those machines, read by
`profiles-converter --format creality-wiki` from the saved pages. The X1
Neo's and X1 Max's pages name each resin in a numbered section heading,
and the reader knows which brand and resin each heading is: a resin the
X1's page also tunes keeps that page's name, so one profile calibrates
the three machines, and the X1 Max's High Precision Resin, sold in the
High Fidelity Model Resin's colours, is filed as it. The X1 Neo's
sections show a HALOT BOX and a Chitubox table of the same settings; the
HALOT BOX one is read. The X1 Max's page states the layer height once for
all its resins (0.05 mm). The X1 Neo's page names no brand: its Standard,
Water-washable and ABS-like resins are filed under Creality's Standard
Rigid, Water Washable and ABS-Like resins, whose other machines come from
Creality's blog post, so those 3 profiles hold blocks from both sources
and regenerating either keeps the other's. The wiki's Halot Sky 2025 page
is for a machine not in the catalog: its rows are left out.

Phrozen's resins, and the BASF Forward AM and Loctite resins Phrozen
tunes for its machines, come from the service behind Phrozen's resin
profile pages (`phrozen3d.com/pages/resin-<printer>`):
`https://resin.phrozen3d.info/api/resin-variants?machine=<name>`, with
`/api/resins?machine=<name>` for each resin's brand. Its answers, saved
as `<machine>.variants.json` and `<machine>.resins.json`, are read by
`profiles-converter --format phrozen-api`. Phrozen publishes each
exposure as a value and a tolerance (`35 ± 5`); a profile takes the
value. Each colour is its own profile. The service's Sonic Mighty 12K is
our Sonic Mighty 12K Upgrade: Phrozen's page for the 12K upgrade kit of
the Mighty 8K shows that machine's answers. On the Sonic Mini 4K the
service states a word where the BASF resins' lift speed goes, so those 16
rows are left out. Phrozen publishes nothing for the Sonic Mighty Revo 16K
Max, the Sonic XL 4K 2022 or the Shuffle 16 (the 16K Max's and the Mega 8K
V2's pages are gone; the service still answers for the V2).

The older machines' pages (Shuffle, Shuffle Lite, Shuffle 4K, Shuffle XL,
Shuffle XL Lite and Transform) hold their table in the page itself, as a
CSV in the `data-rs-csv` attribute; the same reader takes those pages
saved as HTML (`resin-shuffle-4k.html`, ...). Their exposures are ranges
(`50000 - 60000` ms) and a profile takes the middle; a row naming several
colours (`ABS-like Resin - Gray / White`) calibrates each colour's
profile, and Aqua Resin's `Gray-4k` and `Ivory-4k` are Aqua 4K Resin's.
The Shuffle pages' delay, in milliseconds, is the wait before each
exposure. The Shuffle XL Lite's page gives a light-off delay instead,
which counts the platform's travel too, so it is left out. The Transform
takes its page for the standard mode; the fast mode's page is not read.

Prusa's SL1 and SL1S settings are read by `profiles-converter --format
prusa-sla` from the vendor bundle Prusa publishes for PrusaSlicer,
`PrusaResearchSLA/<version>.ini` in
<https://github.com/prusa3d/PrusaSlicer-settings-prusa-sla> (version 1.0.11:
370 resins of 24 brands). Each gives the exposures, the layer height, the
liquid density and Prusa's scale correction; the bundle's tilt, tower and
delay settings have no place in our profiles. 20 of these resins (Liqcreate
and Loctite) were already here from other sources: they gained the SL1 and
SL1S blocks and kept everything else, Prusa's scale correction included,
which they do not take.

These machines tilt the vat on every layer and never lift the platform, so
their profiles say so (`tilting_vat` and `tilts_bottom_layers`) and a resin
states no travel for them. From PrusaSlicer's own settings for them, their
profiles take the 10 faded layers it starts every print with (as the bottom
layers) and, as the time each layer costs on top of its record, the fast
tilt less the tilt every layer is already counted: 5 - 0.8 = 4.2 s on the
SL1 and 2.5 - 0.8 = 1.7 s on the SL1S.

Liqcreate's resins come from its support pages of resin settings, one per
printer (`liqcreate.com/supportarticles/<page>/`), each with a table of a
row per resin and layer thickness. The site refuses plain downloads, so the
pages are saved as Markdown, named after the page, and read by
`profiles-converter --format liqcreate`; the reader knows which of our
printers each page is for. A page whose printer we only nearly ship (another
variant or screen), a table that gives a curing time or a profile file
instead of settings, and a row without the lift and its speeds (a speed mode
named instead) are left out. Eleven pages could not be saved yet. Sunlu
publishes only ranges per resin, and eSun, Monocure 3D and Jamg He no table
of their own, so none of them are here.

`creality-halot-one-printer-profile-50um` is not a resin calibration: the
Halot One exposes with the profile stored on the printer, not the file's
values, so this profile only writes what known-good Lychee files for it
carry (6 bottom layers at 30 s, 0.3 s, 1 s wait, 7 mm lifts at 60 mm/min).

`generic-default-50um` ("Generic Default") is not a calibration of any
resin either: it gives every printer that ships no resin of its own a
starting point, so none is left with nothing to slice with (a test keeps
it so). Each block holds the default settings published for that printer
or, where there are none, for a printer with the same panel (resolution and
pixel size), else the nearest panel. A test print of the resin in use is
still the way to its exposure.

Product names are trademarks of their respective owners.
