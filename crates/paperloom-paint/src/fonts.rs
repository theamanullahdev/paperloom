//! The fonts installed on this computer. A program that brings its own fonts
//! rarely needs them, and looking through them all takes longer than the rest
//! of its start, so it is put off until something does: a letter the
//! program's fonts don't have, or a font asked for by name.

use std::borrow::Cow;
use std::future::{poll_fn, Future};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

use cosmic_text::fontdb::{Database, Family, Source, Weight, ID};

use crate::graphics::text::{font_system, FontSystem};

const NOT_YET: u8 = 0;
const LOOKING: u8 = 1;
const HERE: u8 = 2;

/// Without `put_off` they are read at the start, as iced does by itself.
static STATE: AtomicU8 = AtomicU8::new(HERE);
static WAITING: Mutex<Vec<Waker>> = Mutex::new(Vec::new());

/// Leaves the computer's fonts for later. Called first thing in `main`.
///
/// # Safety
///
/// No other thread may be running yet: this sets an environment variable for
/// a moment, the only way to tell the font library where (not) to look.
#[cfg(all(unix, not(target_os = "macos")))]
pub unsafe fn put_off() {
    const VARIABLE: &str = "FONTCONFIG_FILE";
    let folder = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, Into::into);
    let nowhere = folder.join(format!("paperloom-fonts-{}.conf", std::process::id()));
    if std::fs::write(&nowhere, "<fontconfig><dir>/nonexistent</dir></fontconfig>").is_err() {
        return;
    }
    let before = std::env::var_os(VARIABLE);
    // SAFETY: no other thread is running, says the caller.
    unsafe { std::env::set_var(VARIABLE, &nowhere) };
    let _ = font_system();
    // SAFETY: as above; the font library starts no threads.
    match before {
        Some(before) => unsafe { std::env::set_var(VARIABLE, before) },
        None => unsafe { std::env::remove_var(VARIABLE) },
    }
    let _ = std::fs::remove_file(nowhere);
    STATE.store(NOT_YET, Ordering::Release);
}

/// Whether the computer's fonts can be used, as opposed to not having been read.
pub fn are_here() -> bool {
    STATE.load(Ordering::Acquire) == HERE
}

/// Has the computer's fonts read on a thread of their own, the first time this is called.
pub fn need() {
    if STATE.load(Ordering::Relaxed) != NOT_YET || STATE.swap(LOOKING, Ordering::AcqRel) != NOT_YET {
        return;
    }
    // Not here and now if that fails: the caller may be in the middle of drawing.
    if std::thread::Builder::new().name("fonts".into()).spawn(read).is_err() {
        STATE.store(NOT_YET, Ordering::Release);
    }
}

fn read() {
    // The slow part, with nobody waiting for it.
    let mut found = Database::new();
    found.load_system_fonts();
    if let Ok(mut fonts) = font_system().write() {
        let all = fonts.raw().db_mut();
        all.set_monospace_family(found.family_name(&Family::Monospace));
        all.set_sans_serif_family(found.family_name(&Family::SansSerif));
        all.set_serif_family(found.family_name(&Family::Serif));
        for face in found.faces() {
            all.push_face_info(face.clone());
        }
        lay_out_again(&mut fonts);
    }
    STATE.store(HERE, Ordering::Release);
    for waker in WAITING.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).drain(..) {
        waker.wake();
    }
}

/// No font at all, but iced lays its text out again after one was loaded.
fn lay_out_again(fonts: &mut FontSystem) {
    fonts.load_font(Cow::Owned(Vec::new()));
}

/// Loads a font that comes with the program or with a theme.
///
/// The text library only takes a font for its name if it says to have ordinary
/// weight; otherwise the text is drawn in some other font. A file with every
/// weight in it says just one of them, ExtraBold for example, so a family
/// without an ordinary face gets its first one listed as that too.
pub(crate) fn load(bytes: Cow<'static, [u8]>) {
    static OWN: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    static STAND_INS: Mutex<Vec<(String, ID)>> = Mutex::new(Vec::new());
    let source = match bytes {
        // Part of the program: used where it is, and only once.
        Cow::Borrowed(bytes) => {
            let mut own = OWN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if own.contains(&(bytes.as_ptr() as usize)) {
                return;
            }
            own.push(bytes.as_ptr() as usize);
            Source::Binary(Arc::new(bytes))
        }
        Cow::Owned(bytes) => Source::Binary(Arc::new(bytes)),
    };
    let Ok(mut fonts) = font_system().write() else { return };
    let mut stand_ins = STAND_INS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let all = fonts.raw().db_mut();
    for id in all.load_font_source(source) {
        let Some(mut face) = all.face(id).cloned() else { continue };
        let Some((family, _)) = face.families.first().cloned() else { continue };
        let ordinary = |other: &cosmic_text::fontdb::FaceInfo| other.weight == Weight::NORMAL && other.families.iter().any(|(name, _)| *name == family);
        if face.weight == Weight::NORMAL {
            // The real one is here.
            stand_ins.retain(|(name, stand_in)| *name != family || { all.remove_face(*stand_in); false });
        } else if !all.faces().any(ordinary) {
            face.weight = Weight::NORMAL;
            stand_ins.push((family, all.push_face_info(face)));
        }
    }
    lay_out_again(&mut fonts);
}

/// Ends once they have been read: what is on the screen should be laid out again.
pub fn arrived() -> impl Future<Output = ()> + Send {
    poll_fn(|context| {
        let mut waiting = WAITING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if are_here() {
            return Poll::Ready(());
        }
        waiting.push(context.waker().clone());
        Poll::Pending
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_is_drawn_in_the_font_it_asks_for() {
        // This file calls itself ExtraBold; every computer has fonts of ordinary weight.
        static TITLES: &[u8] = include_bytes!("../../paperloom-gui/assets/fonts/BricolageGrotesque.ttf");
        load(Cow::Borrowed(TITLES));
        let count = font_system().write().unwrap().raw().db().len();
        load(Cow::Borrowed(TITLES));
        let mut fonts = font_system().write().unwrap();
        assert_eq!(fonts.raw().db().len(), count);
        let mut buffer = cosmic_text::Buffer::new(fonts.raw(), cosmic_text::Metrics::new(20.0, 26.0));
        buffer.set_text(fonts.raw(), "Paperloom", &cosmic_text::Attrs::new().family(Family::Name("Bricolage Grotesque")), cosmic_text::Shaping::Advanced, None);
        buffer.shape_until_scroll(fonts.raw(), false);
        let used: Vec<ID> = buffer.layout_runs().flat_map(|run| run.glyphs.iter().map(|glyph| glyph.font_id)).collect();
        assert_eq!(used.len(), 9);
        for id in used {
            let face = fonts.raw().db().face(id).unwrap();
            assert_eq!((face.families[0].0.as_str(), face.weight), ("Bricolage Grotesque", Weight::NORMAL));
        }
    }

    #[test]
    fn the_computers_fonts_come_when_needed() {
        // The other tests don't touch fonts of this computer, and `need` is all that reads `STATE`.
        assert!(are_here());
        need();
        STATE.store(NOT_YET, Ordering::Release);
        let before = {
            let mut fonts = font_system().write().unwrap();
            (fonts.version(), fonts.raw().db().len())
        };
        need();
        need();
        let mut arrived = std::pin::pin!(arrived());
        let started = std::time::Instant::now();
        while arrived.as_mut().poll(&mut std::task::Context::from_waker(Waker::noop())).is_pending() {
            assert!(started.elapsed().as_secs() < 60);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut fonts = font_system().write().unwrap();
        assert!(fonts.version() > before.0);
        // Read twice in this test, once each way.
        assert!(fonts.raw().db().len() >= before.1);
    }
}
