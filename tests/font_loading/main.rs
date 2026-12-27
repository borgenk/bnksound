//! Loading the desktop's font when what fontconfig answers with is unusual.
//!
//! fontconfig reads its configuration once per process, so each case runs the
//! ignored test at the bottom in a child process that sees only the fonts the
//! case installed for it.

mod files;

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::ops::{Range, RangeInclusive};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::files::{
    E_GLYPH, FIXTURE, FIXTURE_FAMILY, Outlines, SPACE_GLYPH, install_fixture, write_bitmap_font,
};
use bnksound::platform::fontconfig::{WEIGHT_REGULAR, resolve};
use bnksound::render::buffer::{Color, PixelBuffer};
use bnksound::render::text::{Font, TextStyle};

const ASCII: Range<u32> = 32..127;

/// A character the fixture font does not have.
const MISSING: char = '\u{E123}';

/// Characters to give a font each, well past the number kept open.
const SCATTERED: RangeInclusive<char> = '\u{E200}'..='\u{E24F}';

/// A desktop of its own: a font folder, a fontconfig setup that lists nothing
/// else, and the GTK settings naming the interface font.
struct Desktop {
    root: PathBuf,
}

impl Desktop {
    fn new(name: &str, font_name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("bnksound-{name}-{}", std::process::id()));
        for dir in ["fonts", "cache", "config/gtk-4.0"] {
            fs::create_dir_all(root.join(dir)).expect("create the desktop");
        }
        fs::write(
            root.join("config/gtk-4.0/settings.ini"),
            format!("[Settings]\ngtk-font-name={font_name} 10\n"),
        )
        .expect("write settings.ini");
        let desktop = Desktop { root };
        desktop.set_rules("");
        desktop
    }

    /// Write the fontconfig setup, with rules a user could add to theirs.
    fn set_rules(&self, rules: &str) {
        let shown = self.root.display();
        fs::write(
            self.root.join("fonts.conf"),
            format!(
                "<?xml version=\"1.0\"?><!DOCTYPE fontconfig SYSTEM \"fonts.dtd\">\
                 <fontconfig><dir>{shown}/fonts</dir><cachedir>{shown}/cache</cachedir>\
                 {rules}</fontconfig>"
            ),
        )
        .expect("write fonts.conf");
    }

    fn set_hinting(&self, style: &str) {
        self.set_rules(&format!(
            "<match target=\"pattern\"><edit name=\"hintstyle\" mode=\"assign\">\
             <const>{style}</const></edit></match>"
        ));
    }

    fn fonts(&self) -> PathBuf {
        self.root.join("fonts")
    }

    /// Whether the app's font loads here and leaves ink on a frame.
    fn draws_text(&self) -> bool {
        self.passes("child_loads_the_font_and_draws")
    }

    /// Run one of the ignored tests in a process that sees only this desktop.
    fn passes(&self, child: &str) -> bool {
        let out = Command::new(std::env::current_exe().expect("this test binary"))
            .args(["--exact", child, "--ignored"])
            .env("FONTCONFIG_FILE", self.root.join("fonts.conf"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            // No portal, so the font name comes from settings.ini.
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .output()
            .expect("run the child");
        if !out.status.success() {
            eprintln!("{}", String::from_utf8_lossy(&out.stdout));
        }
        out.status.success()
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A desktop holding the fixture and the system's emoji font, or `None` on a
/// machine without one.
fn desktop_with_emoji(name: &str) -> Option<Desktop> {
    let emoji = resolve("Noto Color Emoji", WEIGHT_REGULAR)
        .filter(|found| found.family == "Noto Color Emoji")?;
    let desktop = Desktop::new(name, FIXTURE_FAMILY);
    install_fixture(&desktop.fonts());
    symlink(&emoji.path, desktop.fonts().join("emoji.ttf")).expect("install the emoji font");
    Some(desktop)
}

/// Whether white text drawn on black leaves a pixel that is not gray, which
/// only a color strike does.
fn draws_in_color(text: &str) -> bool {
    let font = Font::load().expect("a font loads");
    drawn(&font, text).pixels().iter().any(|&p| {
        let [_, r, g, b] = p.to_be_bytes();
        r != g || g != b
    })
}

/// A desktop can be set to a bitmap font, which has nothing to draw at the
/// sizes the interface asks for.
#[test]
fn a_font_without_outlines_gives_way_to_one_that_has_them() {
    let desktop = Desktop::new("bitmap-font", "Tinybit");
    install_fixture(&desktop.fonts());
    write_bitmap_font(&desktop.fonts().join("tinybit.bdf"), "Tinybit", ASCII);
    assert!(desktop.draws_text());
}

/// fontconfig answers from its cache, which still lists a font whose file has
/// changed underneath it while the folder has not.
#[test]
fn a_font_that_does_not_open_gives_way_to_one_that_does() {
    let desktop = Desktop::new("stale-font", "Tinybit");
    let stale = desktop.fonts().join("tinybit.bdf");
    install_fixture(&desktop.fonts());
    write_bitmap_font(&stale, "Tinybit", ASCII);
    assert!(desktop.draws_text(), "the first run builds the cache");
    fs::write(&stale, b"not a font").expect("damage the font in place");
    assert!(desktop.draws_text());
}

#[test]
fn a_font_under_a_folder_name_that_is_not_utf8_draws() {
    let desktop = Desktop::new("latin1-folder", FIXTURE_FAMILY);
    let dir = desktop.fonts().join(OsStr::from_bytes(b"caf\xe9"));
    fs::create_dir(&dir).expect("create the folder");
    install_fixture(&dir);
    assert!(desktop.draws_text());
}

/// A bitmap font can be the only one listing a character, and it has nothing to
/// draw it with. The missing-glyph box shows the gap where a blank would hide
/// it.
#[test]
fn a_character_only_a_bitmap_font_has_shows_as_missing() {
    let desktop = Desktop::new("bitmap-fallback", FIXTURE_FAMILY);
    install_fixture(&desktop.fonts());
    let only = MISSING as u32..MISSING as u32 + 1;
    write_bitmap_font(&desktop.fonts().join("tinybit.bdf"), "Tinybit", only);
    assert!(desktop.passes("child_draws_the_missing_character"));
}

/// A font with its color in layers lists characters whose own outline is empty,
/// so drawing one from it as text leaves a blank.
#[test]
fn a_character_only_a_layered_color_font_has_shows_as_missing() {
    let desktop = Desktop::new("layered-fallback", FIXTURE_FAMILY);
    install_fixture(&desktop.fonts());
    Outlines::from_fixture()
        .covering_only(MISSING, SPACE_GLYPH)
        .with_color_layers()
        .write(&desktop.fonts().join("layered.ttf"));
    assert!(desktop.passes("child_draws_the_missing_character"));
}

#[test]
#[ignore = "runs in the child process the other tests start"]
fn child_draws_the_missing_character() {
    let font = Font::load().expect("a font loads");
    let buf = drawn(&font, &MISSING.to_string());
    let background = buf.pixels()[0];
    assert!(buf.pixels().iter().any(|&p| p != background));
}

/// Draw `text` in a buffer of its own, at the size every case here uses.
fn drawn(font: &Font, text: &str) -> PixelBuffer {
    let mut buf = PixelBuffer::new(64, 32);
    let style = TextStyle::new(13.0, Color::rgb(255, 255, 255));
    font.draw_text(&mut buf.painter(), 2, 2, text, style, 60);
    buf
}

/// A desktop that asks for slight hinting and whose interface font has no
/// letters, so the fixture draws them as the fallback.
fn desktop_with_fixture_as_fallback(name: &str) -> Desktop {
    let desktop = Desktop::new(name, "interface");
    Outlines::from_fixture()
        .covering_only(MISSING, SPACE_GLYPH)
        .write(&desktop.fonts().join("interface.ttf"));
    install_fixture(&desktop.fonts());
    desktop.set_hinting("hintslight");
    desktop
}

/// A font that lists characters without being able to draw them does not hide
/// one further down the ranking that can.
#[test]
fn a_bitmap_font_does_not_hide_an_outline_font_ranked_below_it() {
    let desktop = desktop_with_fixture_as_fallback("hidden-fallback");
    // Named like the interface font, so it ranks above the fixture, and with
    // every character the fixture has.
    write_bitmap_font(&desktop.fonts().join("bitmap.bdf"), "interface", ASCII);
    assert!(desktop.passes("child_draws_an_e_as_the_slightly_fitted_fixture"));
}

/// Text from a fallback font sits beside text from the interface font, so both
/// are fitted to the pixels the way the desktop asks.
#[test]
fn a_fallback_font_is_hinted_the_way_the_desktop_asks() {
    let desktop = desktop_with_fixture_as_fallback("fallback-hinting");
    assert!(desktop.passes("child_draws_an_e_as_the_slightly_fitted_fixture"));
    desktop.set_hinting("hintnone");
    assert!(!desktop.passes("child_draws_an_e_as_the_slightly_fitted_fixture"));
}

/// A font loaded from a file is fitted slightly, whatever the desktop asks.
#[test]
#[ignore = "runs in the child process the other tests start"]
fn child_draws_an_e_as_the_slightly_fitted_fixture() {
    let font = Font::load().expect("a font loads");
    let fitted = Font::from_path(Path::new(FIXTURE)).expect("the fixture loads");
    assert!(drawn(&font, "e").pixels() == drawn(&fitted, "e").pixels());
}

/// A narrow cut can list the family it belongs to before its own name. Bold text
/// beside it is still narrow.
#[test]
fn bold_comes_from_the_family_the_desktop_names() {
    let desktop = Desktop::new("narrow-family", "Fixture Narrow");
    let install = |font: Outlines, name: &str| font.write(&desktop.fonts().join(name));
    let wide = || Outlines::from_fixture().named("Fixture", "Fixture");
    let narrow = || {
        Outlines::from_fixture()
            .named("Fixture", "Fixture Narrow")
            .condensed()
            .half_size()
    };
    install(wide(), "wide.ttf");
    install(wide().bold(), "wide-bold.ttf");
    install(narrow(), "narrow.ttf");
    install(narrow().bold(), "narrow-bold.ttf");
    assert!(desktop.passes("child_bold_text_is_as_wide_as_regular"));
}

/// The desktop can name a family that is not installed. The regular face is then
/// a substitute, and another family's bold does not belong beside it.
#[test]
fn a_substitute_without_a_bold_draws_bold_text_in_its_regular_face() {
    let desktop = Desktop::new("substitute", "Nowhere");
    install_fixture(&desktop.fonts());
    Outlines::from_fixture()
        .bold()
        .half_size()
        .write(&desktop.fonts().join("other.ttf"));
    assert!(desktop.passes("child_bold_text_is_as_wide_as_regular"));
}

#[test]
#[ignore = "runs in the child process the other tests start"]
fn child_bold_text_is_as_wide_as_regular() {
    let font = Font::load().expect("a font loads");
    let style = TextStyle::new(13.0, Color::rgb(255, 255, 255));
    let regular = font.text_width("Master", style);
    assert_eq!(font.text_width("Master", style.bold()), regular);
}

/// Text from outside can hold characters from any number of fonts, and an open
/// font keeps its file mapped.
#[test]
fn fonts_opened_for_single_characters_do_not_all_stay_open() {
    let desktop = Desktop::new("many-fonts", FIXTURE_FAMILY);
    install_fixture(&desktop.fonts());
    for (i, ch) in SCATTERED.enumerate() {
        Outlines::from_fixture()
            .covering_only(ch, E_GLYPH)
            .write(&desktop.fonts().join(format!("only-{i}.ttf")));
    }
    assert!(desktop.passes("child_draws_from_many_fonts"));
}

#[test]
#[ignore = "runs in the child process the other tests start"]
fn child_draws_from_many_fonts() {
    let font = Font::load().expect("a font loads");
    let open_fonts = || {
        let maps = fs::read_to_string("/proc/self/maps").expect("read the mappings");
        let paths = maps.lines().filter_map(|line| line.split('/').next_back());
        paths
            .filter(|name| name.starts_with("only-"))
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
            .len()
    };
    let mut most = 0;
    for ch in SCATTERED {
        drawn(&font, &ch.to_string());
        most = most.max(open_fonts());
    }
    assert!(most > 1, "fallback fonts are kept open for the next use");
    assert!(most < SCATTERED.count() / 2, "{most} fonts were open");
}

/// A user can prefer an emoji font this cannot draw from. An installed one that
/// works is found all the same.
#[test]
fn a_preferred_emoji_font_without_bitmaps_gives_way_to_one_that_has_them() {
    let Some(desktop) = desktop_with_emoji("emoji-preference") else {
        return; // not installed here
    };
    let prefer = |family: &str| {
        format!(
            "<match target=\"pattern\"><test name=\"family\"><string>{family}</string></test>\
             <edit name=\"family\" mode=\"prepend\" binding=\"strong\">\
             <string>{FIXTURE_FAMILY}</string></edit></match>"
        )
    };
    desktop.set_rules(&(prefer("emoji") + &prefer("Noto Color Emoji")));
    assert!(desktop.passes("child_draws_an_emoji_in_color"));
}

/// A studio microphone is text by default in Unicode, and few text fonts have
/// it. With only the emoji font left to draw it, the picture beats a
/// missing-glyph box.
#[test]
fn a_symbol_only_the_emoji_font_has_draws_in_color() {
    let Some(desktop) = desktop_with_emoji("symbol-in-emoji-font") else {
        return; // not installed here
    };
    assert!(desktop.passes("child_draws_a_lone_symbol_in_color"));
}

#[test]
#[ignore = "runs in the child process the other tests start"]
fn child_draws_a_lone_symbol_in_color() {
    assert!(draws_in_color("\u{1F399}"));
}

/// Distributions and the Flatpak runtime each keep the emoji font in a folder
/// of their own, so it is found by name wherever it is.
#[test]
fn an_emoji_font_in_any_folder_draws_in_color() {
    let Some(desktop) = desktop_with_emoji("emoji-folder") else {
        return; // not installed here
    };
    assert!(desktop.passes("child_draws_an_emoji_in_color"));
}

#[test]
#[ignore = "runs in the child process the other tests start"]
fn child_draws_an_emoji_in_color() {
    assert!(draws_in_color("\u{1F389}"));
}

#[test]
#[ignore = "runs in the child process the other tests start"]
fn child_loads_the_font_and_draws() {
    let font = Font::load().expect("a font loads");
    let mut buf = PixelBuffer::new(120, 32);
    let background = buf.pixels()[0];
    let style = TextStyle::new(13.0, Color::rgb(255, 255, 255));
    let width = font.draw_text(&mut buf.painter(), 2, 2, "Master", style, 110);
    assert!(width > 0, "the text has a width");
    assert!(
        buf.pixels().iter().any(|&p| p != background),
        "the text leaves ink"
    );
}
