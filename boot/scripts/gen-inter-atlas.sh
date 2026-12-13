#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Deterministic FreeType2 generator for proportional Inter 4-bit antialiased glyph atlases
# consumed by Layer-0 `mzd-boot-menu` and `mzd-option-a2-ffx00` PID-1 `/dev/fb0` progress.
#
# Font source: Inter Regular & Bold (SIL Open Font License 1.1 — see LICENSES/OFL-1.1.txt)
# at `sdk/crates/mzd-vm/assets/Inter-{Regular,Bold}.ttf`.
# Zero external Rust crate dependencies at compile or runtime!

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/../.." && pwd)"
FONT_REG="${ROOT_DIR}/sdk/crates/mzd-vm/assets/Inter-Regular.ttf"
FONT_BOLD="${ROOT_DIR}/sdk/crates/mzd-vm/assets/Inter-Bold.ttf"

if [[ ! -f "${FONT_REG}" || ! -f "${FONT_BOLD}" ]]; then
  echo "error: missing Inter TTF assets under sdk/crates/mzd-vm/assets/" >&2
  exit 1
fi

FT_CFLAGS=""
FT_LIBS=""
if command -v pkg-config >/dev/null 2>&1 && pkg-config --exists freetype2; then
  FT_CFLAGS="$(pkg-config --cflags freetype2)"
  FT_LIBS="$(pkg-config --libs freetype2)"
elif [[ -d /opt/homebrew/include/freetype2 ]]; then
  FT_CFLAGS="-I/opt/homebrew/include/freetype2"
  FT_LIBS="-L/opt/homebrew/lib -lfreetype"
elif [[ -d /usr/include/freetype2 ]]; then
  FT_CFLAGS="-I/usr/include/freetype2"
  FT_LIBS="-lfreetype"
else
  echo "error: libfreetype2 headers not found" >&2
  exit 1
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

cat > "${TMP_DIR}/gen.c" << 'EOF'
#include <ft2build.h>
#include FT_FREETYPE_H
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
    const char *name;
    const char *ttf_path;
    int px;
} StrikeSpec;

static const uint32_t CODEPOINTS[96] = {
    0x20,0x21,0x22,0x23,0x24,0x25,0x26,0x27,0x28,0x29,0x2a,0x2b,0x2c,0x2d,0x2e,0x2f,
    0x30,0x31,0x32,0x33,0x34,0x35,0x36,0x37,0x38,0x39,0x3a,0x3b,0x3c,0x3d,0x3e,0x3f,
    0x40,0x41,0x42,0x43,0x44,0x45,0x46,0x47,0x48,0x49,0x4a,0x4b,0x4c,0x4d,0x4e,0x4f,
    0x50,0x51,0x52,0x53,0x54,0x55,0x56,0x57,0x58,0x59,0x5a,0x5b,0x5c,0x5d,0x5e,0x5f,
    0x60,0x61,0x62,0x63,0x64,0x65,0x66,0x67,0x68,0x69,0x6a,0x6b,0x6c,0x6d,0x6e,0x6f,
    0x70,0x71,0x72,0x73,0x74,0x75,0x76,0x77,0x78,0x79,0x7a,0x7b,0x7c,0x7d,0x7e,0xb7
};

static int emit_file(FT_Library lib, const char *out_path, const StrikeSpec *specs, int n_specs) {
    FILE *out = fopen(out_path, "wb");
    if (!out) {
        perror("fopen");
        return 1;
    }

    uint8_t *blob = NULL;
    size_t blob_len = 0;
    size_t blob_cap = 0;

    fprintf(out, "// SPDX-License-Identifier: GPL-3.0-or-later\n");
    fprintf(out, "//! Generated proportional Inter 4-bit antialiased glyph atlas (SIL OFL 1.1).\n");
    fprintf(out, "//! Regenerate via `boot/scripts/gen-inter-atlas.sh`.\n\n");
    fprintf(out, "#![forbid(unsafe_code)]\n");
    fprintf(out, "#![allow(clippy::too_many_lines)]\n\n");
    fprintf(out, "#[derive(Debug, Clone, Copy)]\n");
    fprintf(out, "pub struct GlyphMetric {\n");
    fprintf(out, "    pub data_offset: u32,\n");
    fprintf(out, "    pub width: u8,\n");
    fprintf(out, "    pub height: u8,\n");
    fprintf(out, "    pub bearing_x: i8,\n");
    fprintf(out, "    pub bearing_y: i8,\n");
    fprintf(out, "    pub advance_x: u8,\n");
    fprintf(out, "}\n\n");
    fprintf(out, "#[derive(Debug, Clone, Copy)]\n");
    fprintf(out, "pub struct FontStrike {\n");
    fprintf(out, "    pub px: u8,\n");
    fprintf(out, "    pub ascender: i16,\n");
    fprintf(out, "    pub descender: i16,\n");
    fprintf(out, "    pub line_height: u16,\n");
    fprintf(out, "    pub glyphs: &'static [GlyphMetric; 96],\n");
    fprintf(out, "}\n\n");
    fprintf(out, "pub fn glyph_index(ch: char) -> usize {\n");
    fprintf(out, "    let cp = ch as u32;\n");
    fprintf(out, "    if (0x20..=0x7e).contains(&cp) {\n");
    fprintf(out, "        (cp - 0x20) as usize\n");
    fprintf(out, "    } else if cp == 0x00b7 {\n");
    fprintf(out, "        95\n");
    fprintf(out, "    } else {\n");
    fprintf(out, "        (b'?' - 0x20) as usize\n");
    fprintf(out, "    }\n");
    fprintf(out, "}\n\n");

    for (int s = 0; s < n_specs; s++) {
        FT_Face face;
        if (FT_New_Face(lib, specs[s].ttf_path, 0, &face) != 0) {
            fprintf(stderr, "FT_New_Face failed: %s\n", specs[s].ttf_path);
            fclose(out);
            free(blob);
            return 1;
        }
        if (FT_Set_Pixel_Sizes(face, 0, (FT_UInt)specs[s].px) != 0) {
            fprintf(stderr, "FT_Set_Pixel_Sizes failed: %d\n", specs[s].px);
            FT_Done_Face(face);
            fclose(out);
            free(blob);
            return 1;
        }

        int ascender = (int)((face->size->metrics.ascender + 32) >> 6);
        int descender = (int)((face->size->metrics.descender - 32) >> 6);
        int line_h = (int)((face->size->metrics.height + 32) >> 6);

        fprintf(out, "const GLYPHS_%s: [GlyphMetric; 96] = [\n", specs[s].name);
        for (int g = 0; g < 96; g++) {
            uint32_t cp = CODEPOINTS[g];
            if (FT_Load_Char(face, cp, FT_LOAD_RENDER | FT_LOAD_TARGET_NORMAL) != 0) {
                fprintf(stderr, "FT_Load_Char failed for U+%04x\n", cp);
                FT_Done_Face(face);
                fclose(out);
                free(blob);
                return 1;
            }
            FT_GlyphSlot slot = face->glyph;
            FT_Bitmap *bm = &slot->bitmap;
            int w = (int)bm->width;
            int h = (int)bm->rows;
            int bx = (int)slot->bitmap_left;
            int by = (int)slot->bitmap_top;
            int adv = (int)((slot->advance.x + 32) >> 6);
            if (adv < 0) adv = 0;
            if (adv > 255) adv = 255;

            size_t n_pix = (size_t)w * (size_t)h;
            size_t packed = (n_pix + 1) / 2;
            uint32_t off = (uint32_t)blob_len;

            if (blob_len + packed > blob_cap) {
                size_t new_cap = blob_cap ? blob_cap * 2 : 65536;
                while (new_cap < blob_len + packed) new_cap *= 2;
                uint8_t *nb = (uint8_t *)realloc(blob, new_cap);
                if (!nb) {
                    fprintf(stderr, "oom\n");
                    FT_Done_Face(face);
                    fclose(out);
                    free(blob);
                    return 1;
                }
                blob = nb;
                blob_cap = new_cap;
            }

            size_t p_idx = 0;
            uint8_t cur_byte = 0;
            for (int y = 0; y < h; y++) {
                const uint8_t *row = bm->buffer + (size_t)y * (size_t)bm->pitch;
                for (int x = 0; x < w; x++) {
                    uint8_t a4 = (uint8_t)((row[x] + 8) / 17);
                    if (a4 > 15) a4 = 15;
                    if ((p_idx & 1) == 0) {
                        cur_byte = (uint8_t)(a4 << 4);
                    } else {
                        cur_byte |= a4;
                        blob[blob_len++] = cur_byte;
                        cur_byte = 0;
                    }
                    p_idx++;
                }
            }
            if ((p_idx & 1) == 1) {
                blob[blob_len++] = cur_byte;
            }

            fprintf(out,
                    "    GlyphMetric { data_offset: %u, width: %d, height: %d, bearing_x: %d, bearing_y: %d, advance_x: %d },\n",
                    off, w, h, bx, by, adv);
        }
        fprintf(out, "];\n\n");
        fprintf(out, "pub const %s: FontStrike = FontStrike {\n", specs[s].name);
        fprintf(out, "    px: %d,\n", specs[s].px);
        fprintf(out, "    ascender: %d,\n", ascender);
        fprintf(out, "    descender: %d,\n", descender);
        fprintf(out, "    line_height: %d,\n", line_h);
        fprintf(out, "    glyphs: &GLYPHS_%s,\n", specs[s].name);
        fprintf(out, "};\n\n");

        FT_Done_Face(face);
    }

    fprintf(out, "pub const ATLAS_ALPHA4: &[u8] = &[\n");
    for (size_t i = 0; i < blob_len; i++) {
        if (i % 16 == 0) fprintf(out, "   ");
        fprintf(out, " 0x%02x,", blob[i]);
        if (i % 16 == 15 || i + 1 == blob_len) fprintf(out, "\n");
    }
    fprintf(out, "];\n");

    fclose(out);
    fprintf(stderr, "Generated %s: %d strikes, %zu bytes packed 4-bit alpha\n", out_path, n_specs, blob_len);
    free(blob);
    return 0;
}

int main(int argc, char **argv) {
    if (argc != 5) {
        fprintf(stderr, "usage: %s <Inter-Regular.ttf> <Inter-Bold.ttf> <menu_out.rs> <pid1_out.rs>\n", argv[0]);
        return 2;
    }
    FT_Library lib;
    if (FT_Init_FreeType(&lib) != 0) {
        fprintf(stderr, "FT_Init_FreeType failed\n");
        return 1;
    }

    const StrikeSpec menu_specs[] = {
        {"INTER_REG_22",  argv[1], 22},
        {"INTER_REG_24",  argv[1], 24},
        {"INTER_REG_26",  argv[1], 26},
        {"INTER_BOLD_22", argv[2], 22},
        {"INTER_BOLD_24", argv[2], 24},
        {"INTER_BOLD_26", argv[2], 26},
        {"INTER_BOLD_28", argv[2], 28},
    };
    const StrikeSpec pid1_specs[] = {
        {"INTER_REG_22",  argv[1], 22},
        {"INTER_BOLD_22", argv[2], 22},
        {"INTER_BOLD_28", argv[2], 28},
    };

    int rc = emit_file(lib, argv[3], menu_specs, (int)(sizeof(menu_specs) / sizeof(menu_specs[0])));
    if (rc == 0) {
        rc = emit_file(lib, argv[4], pid1_specs, (int)(sizeof(pid1_specs) / sizeof(pid1_specs[0])));
    }
    FT_Done_FreeType(lib);
    return rc;
}
EOF

# shellcheck disable=SC2086
cc -O2 -Wall -Wextra ${FT_CFLAGS} "${TMP_DIR}/gen.c" ${FT_LIBS} -o "${TMP_DIR}/gen"

mkdir -p "${ROOT_DIR}/boot/crates/mzd-boot-menu/src"
"${TMP_DIR}/gen" \
  "${FONT_REG}" \
  "${FONT_BOLD}" \
  "${ROOT_DIR}/boot/crates/mzd-boot-menu/src/font_inter.rs" \
  "${ROOT_DIR}/boot/crates/mzd-option-a2-ffx00/src/fb_progress_font.rs"
