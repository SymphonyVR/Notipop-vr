//! Single canonical font subsystem for NexaEngine.
//!
//! Exactly one process-global [`cosmic_text::FontSystem`] exists, initialized
//! here with the embedded Noto Sans JP variable font and shared by every text
//! path (engine legacy CPU renderer, neutral CPU kernels, GPU slug pipelines,
//! app-side measurement). The static is private on purpose: every consumer goes
//! through [`get_global_font_system`], so "one canonical owner" is an API
//! property rather than a convention. Backend-neutral by design: no renderer,
//! device, or host-crate references.

use cosmic_text::fontdb::{Database, ID, Source};
use cosmic_text::{FontSystem, Weight};
use std::sync::{OnceLock, RwLock};

static GLOBAL_FONT_SYSTEM: OnceLock<RwLock<FontSystem>> = OnceLock::new();
static NOTO_SANS_JP: &[u8] =
    include_bytes!("../../../assets/fonts/NotoSansJP-VariableFont_wght.ttf");

/// The single process-global font system, preloaded with the embedded
/// Noto Sans JP variable font (`assets/fonts/NotoSansJP-VariableFont_wght.ttf`).
///
/// A bare `FontSystem::new()` scans only OS font directories; without the
/// embedded face, `Family::Name("Noto Sans JP")` requests silently fall back
/// to an arbitrary system font (the R3 `nexa-render-cpu::text_raster` drift).
pub fn get_global_font_system() -> &'static RwLock<FontSystem> {
    GLOBAL_FONT_SYSTEM.get_or_init(|| RwLock::new(new_layout_font_system()))
}

/// Cold constructor for the standalone `TextLayout` compatibility API,
/// which exposes an unguarded `&FontSystem`. Never use its IDs with another
/// database. Renderer paths must use the global owner instead.
pub fn new_layout_font_system() -> FontSystem {
    let mut system = FontSystem::new();
    if install_embedded(system.db_mut()) {
        // A competing face changed slots. Rebuild cosmic-text's derived ID
        // lists before exposing this database (no shaping has happened yet).
        let (locale, db) = system.into_locale_and_db();
        return FontSystem::new_with_locale_and_db(locale, db);
    }
    system
}

fn install_embedded(db: &mut Database) -> bool {
    // The owner required by fontdb contains only a static slice, not a
    // second 9 MiB allocation. Every cached shaper borrows the same image.
    let ids = db.load_font_source(Source::Binary(std::sync::Arc::new(NOTO_SANS_JP)));
    let [id] = ids.as_slice() else {
        panic!("expected one embedded face")
    };
    let mut face = db.face(*id).expect("newly loaded Noto Sans JP").clone();
    db.remove_face(*id);
    face.id = ID::dummy();
    // The file's default is Thin. Medium needs an exact match in fontdb;
    // shaping still instances the original variable font.
    face.weight = Weight::MEDIUM;

    // fontdb breaks exact ties by database order. If an installed Medium
    // would win, give its slot to the embedded face, keeping both accessible.
    let rival = db
        .faces()
        .find(|other| {
            other.weight == face.weight
                && other.stretch == face.stretch
                && other.style == face.style
                && other
                    .families
                    .iter()
                    .any(|(name, _)| name == "Noto Sans JP")
        })
        .cloned();
    if let Some(mut other) = rival {
        db.remove_face(other.id);
        db.push_face_info(face);
        other.id = ID::dummy();
        db.push_face_info(other);
        true
    } else {
        db.push_face_info(face);
        false
    }
}

/// Acquire read access to the global font system, recovering from poison if a previous holder panicked.
pub fn read_global_font_system() -> std::sync::RwLockReadGuard<'static, FontSystem> {
    get_global_font_system()
        .read()
        .unwrap_or_else(|p| p.into_inner())
}

/// Acquire write access to the global font system, recovering from poison if a previous holder panicked.
pub fn write_global_font_system() -> std::sync::RwLockWriteGuard<'static, FontSystem> {
    get_global_font_system()
        .write()
        .unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
mod tests {
    use super::get_global_font_system;
    use cosmic_text::fontdb::{ID, Query, Source};
    use cosmic_text::{Family, Stretch, Style, Weight};

    /// Regression guard for the R3 fork drift: the canonical font database
    /// must contain the embedded Noto Sans JP face, and a `Weight::MEDIUM`
    /// family query (the selection every layout site performs) must resolve
    /// to that embedded face BY ID. Family+weight agreement alone is weaker
    /// than it sounds: on a machine with Noto Sans JP installed system-wide,
    /// the query could legally select the system face and every name check
    /// would still pass, resurrecting the drift this crate exists to kill.
    /// Binary-source faces can only come from the embedded load in
    /// [`get_global_font_system`], so "query result ∈ recorded embedded IDs"
    /// pins the exact face the production selection must land on.
    #[test]
    fn noto_sans_jp_is_embedded_and_medium_selectable() {
        let font_system = get_global_font_system().read().unwrap();
        let db = font_system.db();

        let embedded_binary_noto_ids: Vec<ID> = db
            .faces()
            .filter(|face| {
                matches!(face.source, Source::Binary(_))
                    && face.families.iter().any(|(name, _)| name == "Noto Sans JP")
            })
            .map(|face| face.id)
            .collect();
        assert!(
            !embedded_binary_noto_ids.is_empty(),
            "embedded Noto Sans JP face missing from the canonical font database"
        );

        let selected = db
            .query(&Query {
                families: &[Family::Name("Noto Sans JP")],
                weight: Weight::MEDIUM,
                stretch: Stretch::Normal,
                style: Style::Normal,
            })
            .expect("\"Noto Sans JP\" family query must resolve to some face");
        assert!(
            embedded_binary_noto_ids.contains(&selected),
            "\"Noto Sans JP\" Weight::MEDIUM query resolved to a non-embedded \
             (system) substitute face"
        );
        let selected_face = db
            .face(selected)
            .expect("query result must exist in the database");
        assert_eq!(selected_face.weight, Weight::MEDIUM);
        db.with_face_data(selected, |bytes, index| {
            assert_eq!(index, 0);
            assert!(std::ptr::eq(bytes, super::NOTO_SANS_JP));
        })
        .unwrap();
    }

    #[test]
    fn embedded_medium_wins_exact_tie_without_removing_the_other_face() {
        let mut db = cosmic_text::fontdb::Database::new();
        assert!(!super::install_embedded(&mut db));
        let mut other = db.faces().next().unwrap().clone();
        db.remove_face(other.id);
        other.id = ID::dummy();
        other.post_script_name = "PreviouslyInstalled".into();
        db.push_face_info(other);
        assert!(super::install_embedded(&mut db));
        let id = db
            .query(&Query {
                families: &[Family::Name("Noto Sans JP")],
                weight: Weight::MEDIUM,
                stretch: Stretch::Normal,
                style: Style::Normal,
            })
            .unwrap();
        assert_ne!(db.face(id).unwrap().post_script_name, "PreviouslyInstalled");
        assert_eq!(db.faces().count(), 2);
        assert!(
            db.faces()
                .any(|f| f.post_script_name == "PreviouslyInstalled")
        );
    }
}
