#!/usr/bin/env python3
"""Makes the static Archivo files in crates/nurvoice-ui/fonts from the
variable Archivo of Google Fonts (OFL):

    curl -LO 'https://github.com/google/fonts/raw/main/ofl/archivo/Archivo%5Bwdth%2Cwght%5D.ttf'
    python3 -I scripts/make-fonts.py 'Archivo[wdth,wght].ttf'

Slint picks a font by family name and weight, so every instance keeps the
name table of the file it replaces. The subset keeps Latin up to Latin
Extended-B, punctuation, currency, arrows and math operators; Vietnamese and
the rest of the variable font stay out (about 90 KB per file instead of 160).
Needs fontTools.
"""

import sys
from pathlib import Path

from fontTools import subset
from fontTools.ttLib import TTFont
from fontTools.varLib import instancer

FONTS = Path(__file__).resolve().parent.parent / "crates/nurvoice-ui/fonts"
# file name, weight, width (100 normal, 125 expanded)
INSTANCES = [
    ("Archivo-200", 200, 100),
    ("Archivo-250", 250, 100),
    ("Archivo-300", 300, 100),
    ("Archivo-350", 350, 100),
    ("Archivo-450", 450, 100),
    ("ArchivoWide-560", 560, 125),
]
UNICODES = (
    [0x0D, 0xFEFF, 0x1E9E]
    + list(range(0x20, 0x7F))
    + list(range(0xA0, 0x250))  # Latin-1, Extended-A, Extended-B
    + list(range(0x2B0, 0x370))  # spacing modifiers, combining marks
    + list(range(0x2000, 0x2070))  # general punctuation
    + list(range(0x20A0, 0x20C1))  # currency
    + list(range(0x2100, 0x2150))  # letterlike
    + list(range(0x2190, 0x2300))  # arrows, math operators
)


def main(source: str) -> None:
    for name, weight, width in INSTANCES:
        target = FONTS / f"{name}.ttf"
        old = TTFont(target)
        font = instancer.instantiateVariableFont(TTFont(source), {"wght": weight, "wdth": width})
        font["name"] = old["name"]
        for attr in ("usWeightClass", "usWidthClass", "fsSelection"):
            setattr(font["OS/2"], attr, getattr(old["OS/2"], attr))
        font["head"].macStyle = old["head"].macStyle
        opts = subset.Options()
        opts.layout_features = ["*"]
        opts.name_IDs = ["*"]
        opts.name_languages = ["*"]
        opts.notdef_outline = True
        opts.hinting = False
        sub = subset.Subsetter(opts)
        sub.populate(unicodes=UNICODES)
        sub.subset(font)
        font.save(target)
        print(f"{target.name}: {len(font.getBestCmap())} characters, {target.stat().st_size} bytes")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(sys.argv[1])
