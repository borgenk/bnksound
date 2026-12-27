//! Font files made to order, from the fixture or as bitmaps.

use std::collections::BTreeMap;
use std::fs;
use std::ops::Range;
use std::path::Path;

pub const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/test-font.ttf");

/// The fixture has no name table, so fontconfig calls it what its file is
/// called.
pub const FIXTURE_FAMILY: &str = "test-font";

/// The fixture's glyph for the space, which has no outline.
pub const SPACE_GLYPH: u32 = 1;

pub fn install_fixture(dir: &Path) {
    fs::copy(FIXTURE, dir.join("test-font.ttf")).expect("install the fixture");
}

/// The fixture's glyph for a lowercase e.
pub const E_GLYPH: u32 = 31;

fn be32(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

/// The fixture's tables, to change before writing them out as another font. Its
/// family is the name of the file it is written to.
pub struct Outlines {
    version: Vec<u8>,
    tables: BTreeMap<[u8; 4], Vec<u8>>,
}

impl Outlines {
    pub fn from_fixture() -> Self {
        let file = fs::read(FIXTURE).expect("read the fixture");
        let word = |at: usize| u32::from_be_bytes(file[at..at + 4].try_into().expect("four bytes"));
        let count = usize::from(u16::from_be_bytes([file[4], file[5]]));
        let tables = (0..count)
            .map(|i| 12 + 16 * i)
            .map(|at| {
                let (start, len) = (word(at + 8) as usize, word(at + 12) as usize);
                (word(at).to_be_bytes(), file[start..start + len].to_vec())
            })
            .collect();
        Self {
            version: file[..4].to_vec(),
            tables,
        }
    }

    /// Cover `ch` and nothing else, with one of the fixture's glyphs.
    pub fn covering_only(mut self, ch: char, glyph: u32) -> Self {
        let code = ch as u32;
        // One format 12 subtable for full Unicode, holding one group.
        let mut cmap = be32(&[1, 0x0003_000A, 12]);
        cmap.extend(be32(&[0x000C_0000, 28, 0, 1, code, code, glyph]));
        self.tables.insert(*b"cmap", cmap);
        self
    }

    /// Be listed under `parent` and then under `family`, the way a narrow or a
    /// display cut names the family it belongs to before its own.
    pub fn named(mut self, parent: &str, family: &str) -> Self {
        let mut records = Vec::new();
        let mut strings = Vec::new();
        for (id, text) in [(1u16, family), (16, parent)] {
            let text: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
            let (len, start) = (text.len() as u16, strings.len() as u16);
            // Windows, Unicode, US English.
            for value in [3, 1, 0x0409, id, len, start] {
                records.extend(value.to_be_bytes());
            }
            strings.extend(text);
        }
        let mut name = Vec::new();
        for value in [0u16, 2, 6 + records.len() as u16] {
            name.extend(value.to_be_bytes());
        }
        name.extend(records);
        name.extend(strings);
        self.tables.insert(*b"name", name);
        self
    }

    pub fn bold(self) -> Self {
        self.with_u16(b"OS/2", 4, 700)
    }

    /// Be a condensed cut.
    pub fn condensed(self) -> Self {
        self.with_u16(b"OS/2", 6, 3)
    }

    /// Draw everything at half the size, which tells one font from another.
    pub fn half_size(self) -> Self {
        let head = &self.tables[b"head"];
        let units_per_em = u16::from_be_bytes([head[18], head[19]]);
        self.with_u16(b"head", 18, units_per_em * 2)
    }

    fn with_u16(mut self, tag: &[u8; 4], at: usize, value: u16) -> Self {
        let table = self.tables.get_mut(tag).expect("the fixture has the table");
        table[at..at + 2].copy_from_slice(&value.to_be_bytes());
        self
    }

    /// Carry the two tables that put color in layers over the outlines, as some
    /// emoji fonts are built. No glyph has a layer.
    pub fn with_color_layers(mut self) -> Self {
        self.tables.insert(*b"COLR", vec![0; 14]);
        // One palette of one color.
        let cpal = be32(&[1, 0x0001_0001, 14, 0x0000_0000, 0xFFFF_0000]);
        self.tables.insert(*b"CPAL", cpal);
        self
    }

    pub fn write(self, path: &Path) {
        let mut header = self.version;
        header.extend((self.tables.len() as u16).to_be_bytes());
        header.extend([0; 6]);
        let data_start = 12 + 16 * self.tables.len();
        let mut data = Vec::new();
        for (tag, table) in self.tables {
            header.extend(tag);
            let start = data_start + data.len();
            header.extend(be32(&[0, start as u32, table.len() as u32]));
            data.extend(table);
            data.resize(data.len().next_multiple_of(4), 0);
        }
        header.extend(data);
        fs::write(path, header).expect("write the font");
    }
}

/// A bitmap font covering `codes`, with no outlines.
pub fn write_bitmap_font(path: &Path, family: &str, codes: Range<u32>) {
    let mut bdf = format!(
        "STARTFONT 2.1\nFONT -test-{family}-Medium-R-Normal--13-130-75-75-C-80-ISO10646-1\n\
         SIZE 13 75 75\nFONTBOUNDINGBOX 8 8 0 0\nSTARTPROPERTIES 6\nFAMILY_NAME \"{family}\"\n\
         WEIGHT_NAME \"Medium\"\nFONT_ASCENT 10\nFONT_DESCENT 3\n\
         CHARSET_REGISTRY \"ISO10646\"\nCHARSET_ENCODING \"1\"\nENDPROPERTIES\nCHARS {}\n",
        codes.len()
    );
    for code in codes {
        bdf.push_str(&format!(
            "STARTCHAR u{code}\nENCODING {code}\nSWIDTH 500 0\nDWIDTH 8 0\nBBX 8 8 0 0\nBITMAP\n{}ENDCHAR\n",
            "FF\n".repeat(8)
        ));
    }
    bdf.push_str("ENDFONT\n");
    fs::write(path, bdf).expect("write the bitmap font");
}
