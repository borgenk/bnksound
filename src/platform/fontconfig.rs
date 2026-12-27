//! Font lookup through fontconfig.
//!
//! Turns a family name into a file on disk, which is the step between "the
//! desktop is configured to use Segoe UI Variable" and something FreeType can
//! open. Matching goes through the user's own fontconfig setup, so aliases,
//! substitutions, and per-family tweaks apply the same way they do for every
//! other application.
//!
//! A weight is part of the query rather than something applied afterward, so
//! bold comes from a real bold face. The index that comes back may name a
//! variable font's instance rather than a whole file, which is why callers
//! carry it through to FreeType instead of assuming zero.

use std::ffi::{CStr, CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use core::ffi::{c_char, c_int, c_uchar, c_void};
use core::ptr::NonNull;

use crate::platform::freetype::Hinting;

/// FcMatchPattern, the substitution phase for a query pattern.
const MATCH_PATTERN: c_int = 0;
/// FcResultMatch, returned when a property was present.
const RESULT_MATCH: c_int = 0;

/// fontconfig weight for a normal face.
pub const WEIGHT_REGULAR: c_int = 80;
/// fontconfig weight for a bold face.
pub const WEIGHT_BOLD: c_int = 200;

#[link(name = "fontconfig")]
unsafe extern "C" {
    fn FcInit() -> c_int;
    fn FcPatternCreate() -> *mut c_void;
    fn FcPatternDestroy(pattern: *mut c_void);
    fn FcPatternAddString(pattern: *mut c_void, object: *const c_char, s: *const c_uchar) -> c_int;
    fn FcPatternAddInteger(pattern: *mut c_void, object: *const c_char, value: c_int) -> c_int;
    fn FcPatternGetString(
        pattern: *mut c_void,
        object: *const c_char,
        index: c_int,
        s: *mut *mut c_uchar,
    ) -> c_int;
    fn FcPatternGetInteger(
        pattern: *mut c_void,
        object: *const c_char,
        index: c_int,
        value: *mut c_int,
    ) -> c_int;
    fn FcConfigSubstitute(config: *mut c_void, pattern: *mut c_void, kind: c_int) -> c_int;
    fn FcDefaultSubstitute(pattern: *mut c_void);
    fn FcFontMatch(config: *mut c_void, pattern: *mut c_void, result: *mut c_int) -> *mut c_void;
    fn FcFontRenderPrepare(
        config: *mut c_void,
        pattern: *mut c_void,
        font: *mut c_void,
    ) -> *mut c_void;
    fn FcFontSort(
        config: *mut c_void,
        pattern: *mut c_void,
        trim: c_int,
        csp: *mut *mut c_void,
        result: *mut c_int,
    ) -> *mut FcFontSet;
    fn FcFontSetDestroy(set: *mut FcFontSet);
    fn FcPatternGetCharSet(
        pattern: *mut c_void,
        object: *const c_char,
        index: c_int,
        charset: *mut *mut c_void,
    ) -> c_int;
    fn FcCharSetHasChar(charset: *mut c_void, ch: u32) -> c_int;
    fn FcCharSetDestroy(charset: *mut c_void);
    fn FcPatternGetBool(
        pattern: *mut c_void,
        object: *const c_char,
        index: c_int,
        value: *mut c_int,
    ) -> c_int;
}

/// The desktop's grid-fitting preference for a matched face.
///
/// fontconfig resolves this from the user's settings and the per-font rules a
/// distribution ships, which is why it is read off the match rather than
/// assumed. Ignoring it is what makes text look unlike every other application
/// on the machine.
fn hinting_of(pattern: *mut c_void) -> Hinting {
    let mut enabled: c_int = FC_TRUE;
    // SAFETY: pattern is live; enabled is a live local. A missing property
    // leaves the default in place.
    unsafe { FcPatternGetBool(pattern, c"hinting".as_ptr(), 0, &mut enabled) };
    if enabled != FC_TRUE {
        return Hinting::None;
    }
    let mut style: c_int = -1;
    // SAFETY: pattern is live; style is a live local.
    unsafe { FcPatternGetInteger(pattern, c"hintstyle".as_ptr(), 0, &mut style) };
    match style {
        // FC_HINT_NONE, FC_HINT_SLIGHT.
        0 => Hinting::None,
        1 => Hinting::Slight,
        // FC_HINT_MEDIUM, FC_HINT_FULL, and an unset property, which the
        // toolkits treat as full.
        _ => Hinting::Full,
    }
}

/// FcFontSet: a count and an array of pattern pointers. Only those two fields
/// are read; fontconfig owns the patterns.
#[repr(C)]
struct FcFontSet {
    nfont: c_int,
    sfont: c_int,
    fonts: *mut *mut c_void,
}

/// FcTrue.
const FC_TRUE: c_int = 1;
/// FcFalse.
const FC_FALSE: c_int = 0;

/// A face fontconfig picked: the file holding it, and which face inside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFace {
    /// The family fontconfig settled on, which is not the one asked for when
    /// that one is missing.
    pub family: String,
    pub path: PathBuf,
    /// How the desktop wants this face grid-fitted.
    pub hinting: Hinting,
    /// FreeType face index. The high bits may select a named instance of a
    /// variable font, so it is passed through untouched.
    pub index: i32,
}

/// Owns a pattern for as long as the query needs it.
///
/// fontconfig hands back raw pointers that must be destroyed exactly once, and
/// the query has several early exits; tying the pointer to a value means none
/// of them can leak it.
struct Pattern(*mut c_void);

impl Drop for Pattern {
    fn drop(&mut self) {
        // SAFETY: fontconfig made the pointer for us, and it is destroyed
        // once here. Destroying null does nothing.
        unsafe { FcPatternDestroy(self.0) };
    }
}

/// Find the best face for `family` at `weight`.
///
/// None when fontconfig has nothing to offer, which callers treat as a reason
/// to fall back rather than as a failure.
pub fn resolve(family: &str, weight: c_int) -> Option<ResolvedFace> {
    // SAFETY: initializes the default configuration. Idempotent, and returns
    // false only if fontconfig itself cannot start.
    if unsafe { FcInit() } == 0 {
        return None;
    }

    let family_c = CString::new(family).ok()?;
    let obj_family = c"family";
    let obj_weight = c"weight";

    // SAFETY: allocates an empty pattern, null only when out of memory.
    let pattern = Pattern(unsafe { FcPatternCreate() });
    if pattern.0.is_null() {
        return None;
    }

    // SAFETY: pattern is live; the object names and family string are valid
    // nul-terminated C strings that fontconfig copies.
    unsafe {
        FcPatternAddString(
            pattern.0,
            obj_family.as_ptr(),
            family_c.as_ptr().cast::<c_uchar>(),
        );
        FcPatternAddInteger(pattern.0, obj_weight.as_ptr(), weight);
        // Apply the user's fontconfig rules, then fill in defaults, which is
        // the sequence a match is expected to have been through.
        FcConfigSubstitute(std::ptr::null_mut(), pattern.0, MATCH_PATTERN);
        FcDefaultSubstitute(pattern.0);
    }

    let mut result: c_int = 0;
    // SAFETY: a null config means the current one; pattern is live; result is a
    // live local. The returned pattern is owned by us.
    let matched = Pattern(unsafe { FcFontMatch(std::ptr::null_mut(), pattern.0, &mut result) });
    if matched.0.is_null() || result != RESULT_MATCH {
        return None;
    }

    face_from_pattern(matched.0)
}

/// A pattern's first value for a string property, or `None` when it has none.
///
/// # Safety
/// `pattern` must be live. The string is the pattern's own storage, so it must
/// not be used once the pattern is destroyed.
unsafe fn first_string<'p>(pattern: *mut c_void, object: &CStr) -> Option<&'p CStr> {
    let mut value: *mut c_uchar = std::ptr::null_mut();
    // SAFETY: pattern is live; value is a live local.
    let got = unsafe { FcPatternGetString(pattern, object.as_ptr(), 0, &mut value) };
    if got != RESULT_MATCH || value.is_null() {
        return None;
    }
    // SAFETY: fontconfig strings are nul-terminated.
    Some(unsafe { CStr::from_ptr(value.cast::<c_char>()) })
}

/// The file and face index a pattern names, or `None` when it has no file (a
/// font that cannot be opened).
fn face_from_pattern(pattern: *mut c_void) -> Option<ResolvedFace> {
    // SAFETY: pattern is live, and both strings are copied before it can go.
    let path = unsafe { first_string(pattern, c"file") }?;
    let path = PathBuf::from(OsStr::from_bytes(path.to_bytes()));
    // SAFETY: as above.
    let family = unsafe { first_string(pattern, c"family") }
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();

    // A missing index means the first face, which is the common case. It is
    // load-bearing for a TrueType collection, where several faces share one
    // file and face 0 is the wrong language as often as the right one.
    let mut index: c_int = 0;
    // SAFETY: pattern is live; index is a live local.
    unsafe { FcPatternGetInteger(pattern, c"index".as_ptr(), 0, &mut index) };

    Some(ResolvedFace {
        family,
        path,
        index,
        hinting: hinting_of(pattern),
    })
}

/// The system's fonts, ranked once, ready to answer "who can draw this?".
///
/// The obvious binding is a fresh `FcFontMatch` per character, carrying a
/// one-character charset. That re-runs the whole configuration every time:
/// substitutions, defaults, and a scored sort of every font installed. Sorting
/// once instead and answering from the charsets fontconfig already holds in
/// memory turns each later question into a walk over bitset tests.
///
/// Text is offered only fonts with outlines and no color. A color font can list
/// a character whose own outline is empty, with the ink in layers this does not
/// draw. They are skipped here because a query cannot exclude a font: its
/// properties decide the order, not who is in the list. For the same reason the
/// list is not trimmed. Trimming drops a font whose characters the ones above
/// it have, counting the ones skipped here.
pub struct Fontconfig {
    /// What was asked for. fontconfig needs it again to finish a font picked
    /// from the ranking, which is where the desktop's hinting comes in.
    query: Pattern,
    /// The ranked fonts. Owned: the charsets read in [`Self::faces_for_char`]
    /// point into these patterns, so the set outlives every query against it.
    set: NonNull<FcFontSet>,
    /// Every character some font in the ranking has, so that one nothing can
    /// draw is a single lookup.
    coverage: *mut c_void,
}

impl Fontconfig {
    /// Load the system's fonts and rank them by how well they go with
    /// `families`, most wanted first. `None` when fontconfig will not start or
    /// offers nothing. Never fatal: the caller keeps drawing from the font it
    /// already has.
    ///
    /// This is the expensive call, so it is made lazily, on the first character
    /// the configured font cannot draw. A session of plain Latin text never
    /// makes it at all.
    pub fn new(families: &[&str]) -> Option<Self> {
        // SAFETY: takes no arguments and is idempotent; false means the
        // configuration could not be loaded.
        if unsafe { FcInit() } != FC_TRUE {
            return None;
        }

        // SAFETY: allocates an empty pattern, null only when out of memory.
        let query = Pattern(unsafe { FcPatternCreate() });
        if query.0.is_null() {
            return None;
        }
        for family in families {
            let family = CString::new(*family).ok()?;
            // SAFETY: query is live; fontconfig copies the string.
            unsafe { FcPatternAddString(query.0, c"family".as_ptr(), family.as_ptr().cast()) };
        }
        // SAFETY: query is live and a null config means the current one.
        unsafe {
            FcConfigSubstitute(std::ptr::null_mut(), query.0, MATCH_PATTERN);
            FcDefaultSubstitute(query.0);
        }

        let mut coverage: *mut c_void = std::ptr::null_mut();
        let mut result: c_int = 0;
        // SAFETY: query is live; a null config means the current one; coverage
        // and result are live locals. The set and the coverage are owned by us
        // from here, and freed in Drop.
        let set = unsafe {
            FcFontSort(
                std::ptr::null_mut(),
                query.0,
                FC_FALSE,
                &mut coverage,
                &mut result,
            )
        };
        let ranked = Fontconfig {
            query,
            set: NonNull::new(set)?,
            coverage,
        };
        // SAFETY: set is live.
        (unsafe { ranked.set.as_ref() }.nfont > 0).then_some(ranked)
    }

    /// Every font in the ranking that text can be drawn from, best first.
    pub fn faces(&self) -> impl Iterator<Item = ResolvedFace> {
        self.patterns(is_for_text)
            .filter_map(|font| self.finish(font))
    }

    /// Every color font in the ranking, best first. What form its color takes,
    /// bitmaps or layered outlines, is only known once it is open.
    pub fn color_faces(&self) -> impl Iterator<Item = ResolvedFace> {
        self.patterns(is_color).filter_map(|font| self.finish(font))
    }

    /// The fonts that can draw `ch`, best first. The system would use the first
    /// one; the rest stand behind it in case it does not open.
    pub fn faces_for_char(&self, ch: char) -> impl Iterator<Item = ResolvedFace> {
        // SAFETY: coverage is live and owned.
        let covered = unsafe { charset_has(self.coverage, ch) };
        covered
            .then(|| self.patterns(is_for_text))
            .into_iter()
            .flatten()
            .filter(move |&font| {
                let mut charset: *mut c_void = std::ptr::null_mut();
                // SAFETY: font is live; fontconfig writes a borrowed pointer
                // valid as long as the pattern, and so the set.
                let found =
                    unsafe { FcPatternGetCharSet(font, c"charset".as_ptr(), 0, &mut charset) };
                // SAFETY: as above.
                found == RESULT_MATCH && unsafe { charset_has(charset, ch) }
            })
            .filter_map(|font| self.finish(font))
    }

    /// The ranked patterns `wanted` accepts. Borrowed from the set, and never
    /// freed by a caller.
    fn patterns(&self, wanted: fn(*mut c_void) -> bool) -> impl Iterator<Item = *mut c_void> {
        // SAFETY: set is live and owned; fonts points at nfont patterns.
        let (count, fonts) = unsafe {
            let set = self.set.as_ref();
            (set.nfont, set.fonts)
        };
        (0..count)
            // SAFETY: i is in 0..nfont, and callers hold self while iterating.
            .map(move |i| unsafe { *fonts.add(i as usize) })
            .filter(move |&font| !font.is_null() && wanted(font))
    }

    /// Complete a ranked font the way `FcFontMatch` completes its answer. A
    /// pattern in the ranking describes the file alone; the user's settings for
    /// drawing it are only merged in here.
    fn finish(&self, font: *mut c_void) -> Option<ResolvedFace> {
        // SAFETY: both patterns are live; the result is a new pattern we own.
        let finished =
            Pattern(unsafe { FcFontRenderPrepare(std::ptr::null_mut(), self.query.0, font) });
        if finished.0.is_null() {
            return None;
        }
        face_from_pattern(finished.0)
    }
}

impl Drop for Fontconfig {
    fn drop(&mut self) {
        // SAFETY: both came from FcFontSort and are destroyed exactly once.
        // Every charset borrowed from the set is gone: they are only read
        // inside faces_for_char, which never lets one escape.
        unsafe {
            FcFontSetDestroy(self.set.as_ptr());
            if !self.coverage.is_null() {
                FcCharSetDestroy(self.coverage);
            }
        }
    }
}

/// Whether a charset has a character. A null one has none.
///
/// # Safety
/// `charset` must be null or a live charset.
unsafe fn charset_has(charset: *mut c_void, ch: char) -> bool {
    // SAFETY: the caller guarantees a non-null charset is live.
    !charset.is_null() && unsafe { FcCharSetHasChar(charset, ch as u32) } == FC_TRUE
}

/// Whether a font pattern describes a face text can be drawn from.
fn is_for_text(pattern: *mut c_void) -> bool {
    has_flag(pattern, c"outline") && !is_color(pattern)
}

/// Whether a font pattern describes a face with color glyphs.
fn is_color(pattern: *mut c_void) -> bool {
    has_flag(pattern, c"color")
}

/// Whether a live pattern has a boolean property set.
fn has_flag(pattern: *mut c_void, object: &CStr) -> bool {
    let mut value: c_int = FC_FALSE;
    // SAFETY: pattern is live; value is a live local.
    let found = unsafe { FcPatternGetBool(pattern, object.as_ptr(), 0, &mut value) };
    found == RESULT_MATCH && value == FC_TRUE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generic_family_resolves_to_a_real_file() {
        // Every system with fonts installed answers sans-serif, so this also
        // proves the linkage and the pattern dance work.
        let Some(face) = resolve("sans-serif", WEIGHT_REGULAR) else {
            // A machine with no fonts at all is not a test failure.
            return;
        };
        assert!(
            face.path.exists(),
            "fontconfig named a file that is not there: {}",
            face.path.display(),
        );
        assert!(face.index >= 0);
    }

    #[test]
    fn an_unknown_family_still_falls_back_rather_than_failing() {
        // fontconfig always substitutes something, which is what keeps the app
        // drawing text when the configured font is missing.
        if let Some(face) = resolve("this-font-does-not-exist-anywhere", WEIGHT_REGULAR) {
            assert!(face.path.exists());
        }
    }

    #[test]
    fn asking_for_bold_does_not_error() {
        if let Some(face) = resolve("sans-serif", WEIGHT_BOLD) {
            assert!(face.path.exists());
        }
    }

    /// A ranking starts with the font a plain match gives, set up the same way.
    /// The interface and its fallbacks then agree on hinting, and a character
    /// missing from one family comes from a font that goes with it.
    #[test]
    fn a_ranking_starts_with_the_font_its_family_matches() {
        for family in ["sans-serif", "serif", "monospace"] {
            let Some(matched) = resolve(family, WEIGHT_REGULAR) else {
                return; // no fonts at all
            };
            let ranked = Fontconfig::new(&[family]).expect("fonts are installed");
            assert_eq!(ranked.faces().next(), Some(matched), "{family}");
        }
    }

    #[test]
    fn a_character_is_offered_only_by_fonts_that_have_it() {
        let Some(ranked) = Fontconfig::new(&["sans-serif"]) else {
            return; // no fonts at all
        };
        assert!(ranked.faces_for_char('A').next().is_some());
        // A noncharacter, which no font maps.
        assert_eq!(ranked.faces_for_char('\u{10FFFF}').next(), None);
    }

    /// The path is handed on byte for byte, since a file name need not be
    /// UTF-8 and one changed byte names a file that is not there.
    #[test]
    fn a_path_that_is_not_utf8_is_kept_byte_for_byte() {
        let file = c"/fonts/caf\xe9/a.ttf";
        // SAFETY: an empty pattern, null only when out of memory.
        let pattern = Pattern(unsafe { FcPatternCreate() });
        assert!(!pattern.0.is_null());
        // SAFETY: pattern is live and fontconfig copies both strings.
        unsafe { FcPatternAddString(pattern.0, c"file".as_ptr(), file.as_ptr().cast()) };
        let face = face_from_pattern(pattern.0).expect("a pattern with a file");
        assert_eq!(face.path.as_os_str().as_bytes(), file.to_bytes());
    }

    #[test]
    fn a_family_name_with_an_interior_nul_is_rejected_not_passed_on() {
        assert_eq!(resolve("bad\0name", WEIGHT_REGULAR), None);
    }
}
