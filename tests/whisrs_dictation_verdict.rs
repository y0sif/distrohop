//! The whisrs-dictation scenario's verdict: which typed text passes, and the reason
//! it gives from whisrsd's journal.

use std::path::Path;
use std::process::Command;

const START: &str = "Dec 10 13:22:46.100000 g whisrsd[3118]: 2026-12-10T13:22:46.100000Z  INFO whisrsd: whisrsd v0.2.4 starting\n";
const WAYLAND: &str = "Dec 10 13:22:46.200000 g whisrsd[3118]: 2026-12-10T13:22:46.200000Z  INFO whisrsd::injection: using wayland virtual-keyboard injection backend\n\
Dec 10 13:22:46.200100 g whisrsd[3118]: 2026-12-10T13:22:46.200100Z  INFO whisrsd::injection: virtual keyboard initialized\n";
const UINPUT_OK: &str = "Dec 10 13:22:46.200000 g whisrsd[3118]: 2026-12-10T13:22:46.200000Z  WARN whisrsd::injection: wayland virtual-keyboard unavailable, falling back to uinput: compositor does not support zwp_virtual_keyboard_v1\n\
Dec 10 13:22:46.300000 g whisrsd[3118]: 2026-12-10T13:22:46.300000Z  INFO whisrsd::injection: virtual keyboard initialized\n";
const DENIED: &str = "Dec 10 13:25:59.591082 g whisrsd[3150]: 2026-12-10T13:25:59.590931Z  WARN whisrsd::pipeline: failed to type text: Cannot open /dev/uinput — permission denied.\n\
Dec 10 13:25:59.591082 g whisrsd[3150]: Fix: sudo usermod -aG input $USER\n\
Dec 10 13:26:00.054126 g whisrsd[3150]: 2026-12-10T13:26:00.054126Z  INFO whisrsd::dictation: transcription complete: 48 chars\n";
const XKB_UNSET: &str = "Dec 10 09:08:44.000000 g whisrsd[700]: xkbcommon: ERROR: [XKB-822] Failed to generate parsed XKB file from components\n\
Dec 10 09:08:44.082717 g whisrsd[700]: 2026-12-10T09:08:44.082717Z  WARN whisrsd::injection: failed to initialize virtual keyboard: failed to create virtual keyboard: failed to create XKB keymap for layout '(unset)' variant ''\n";
const HEARD_NOTHING: &str = "Dec 10 09:08:01.791208 g whisrsd[700]: 2026-12-10T09:08:01.791208Z  INFO whisrsd::dictation: transcription complete: 0 chars\n";

/// Each row: the typed text, the journal, PASS or not, and a fragment of the reason.
#[test]
fn verdict_judges_the_typed_text() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scenarios/whisrs-dictation/verdict");
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("whisrs-dictation-verdict");
    std::fs::create_dir_all(&dir).unwrap();
    let journal = |parts: &[&str]| parts.concat();
    let rows: Vec<(&str, &str, String, bool, &str)> = vec![
        (
            "tiny.en's usual mishearing, Wayland",
            "The quick roundfark stump so we're the lazy dog.",
            journal(&[START, WAYLAND]),
            true,
            "typed \"The quick roundfark stump so we're the lazy dog.\" via the Wayland virtual keyboard",
        ),
        (
            "line break and capitals, uinput",
            "The Quick round-foc-stump, so the LAZY\ndog.",
            journal(&[START, UINPUT_OK]),
            true,
            "via uinput",
        ),
        (
            "the middle misheard another way (less silence before the speech)",
            "The Wic Round Foc Stump Sover Lazy Dog.",
            journal(&[START, WAYLAND]),
            true,
            "via the Wayland virtual keyboard",
        ),
        (
            "the start lost",
            "k round-foc-stump, so the lazy dog.",
            journal(&[START, WAYLAND]),
            false,
            "typed \"k round-foc-stump, so the lazy dog.\", not the sentence",
        ),
        (
            "all but its last words lost",
            "the lazy dog.",
            journal(&[START, WAYLAND]),
            false,
            "typed \"the lazy dog.\", not the sentence",
        ),
        (
            "nothing typed, uinput denied",
            "",
            journal(&[START, UINPUT_OK, DENIED]),
            false,
            "nothing typed; whisrsd: failed to type text: Cannot open /dev/uinput — permission denied.",
        ),
        (
            "nothing typed, no XKB layout",
            "",
            journal(&[START, XKB_UNSET]),
            false,
            "whisrsd: failed to initialize virtual keyboard: failed to create virtual keyboard: failed to create XKB keymap for layout '(unset)'",
        ),
        (
            "nothing heard",
            "",
            journal(&[START, WAYLAND, HEARD_NOTHING]),
            false,
            "whisrsd: transcription complete: 0 chars",
        ),
        (
            "no journal",
            "",
            String::new(),
            false,
            "nothing typed; no whisrsd error",
        ),
        (
            "typed, but no journal",
            "The quick roundfark stump so the lazy dog.",
            String::new(),
            true,
            "via an injector whisrsd's journal does not name",
        ),
        (
            "an error of an earlier start does not count",
            "",
            journal(&[START, DENIED, START, WAYLAND, HEARD_NOTHING]),
            false,
            "transcription complete: 0 chars",
        ),
        (
            "the injector of the last start",
            "the quick brown fox jumps over the lazy dog",
            journal(&[START, UINPUT_OK, START, WAYLAND]),
            true,
            "via the Wayland virtual keyboard",
        ),
    ];
    for (i, (row, typed, journal, want_pass, want)) in rows.into_iter().enumerate() {
        let typed_file = dir.join(format!("{i}-typed.txt"));
        let journal_file = dir.join(format!("{i}-journal.txt"));
        std::fs::write(&typed_file, typed).unwrap();
        std::fs::write(&journal_file, journal).unwrap();
        let out = Command::new("bash")
            .arg(&script)
            .arg(&typed_file)
            .arg(&journal_file)
            .output()
            .unwrap_or_else(|e| panic!("{row}: running bash: {e}"));
        let reason = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert_eq!(out.status.success(), want_pass, "{row}: {reason}");
        assert_eq!(reason.lines().count(), 1, "{row}: one line, got {reason:?}");
        assert!(
            reason.contains(want),
            "{row}: reason {reason:?} lacks {want:?}"
        );
    }
}
