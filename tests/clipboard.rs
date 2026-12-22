use penguins::clipboard::{
    Clipboard, CopyOutcome, LocalClipboard, SystemLocalClipboard, format_osc52,
};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct RecordingFallback {
    copied: Mutex<Vec<String>>,
    fail_with: Option<String>,
}

impl LocalClipboard for RecordingFallback {
    fn copy(&self, text: &str) -> Result<(), String> {
        if let Some(err) = &self.fail_with {
            return Err(err.clone());
        }
        self.copied.lock().unwrap().push(text.to_owned());
        Ok(())
    }
}

#[test]
fn format_osc52_encodes_utf8_and_wraps_tmux_dcs_passthrough() {
    let direct = format_osc52("hello — café", false);
    assert_eq!(direct, "\x1b]52;c;aGVsbG8g4oCUIGNhZsOp\x07");

    let tmux = format_osc52("hello — café", true);
    assert_eq!(
        tmux,
        "\x1bPtmux;\x1b\x1b]52;c;aGVsbG8g4oCUIGNhZsOp\x07\x1b\\"
    );
}

#[test]
fn copy_text_emits_osc52_and_dispatches_optional_local_fallback() {
    let mut out = Vec::new();
    let outcome = Clipboard::copy_text("abc", &mut out, false, None).unwrap();
    assert_eq!(
        outcome,
        CopyOutcome {
            osc52_written: true,
            local_copied: false,
            local_error: None,
        }
    );
    assert_eq!(String::from_utf8(out).unwrap(), "\x1b]52;c;YWJj\x07");

    let fallback = RecordingFallback::default();
    let mut out_tmux = Vec::new();
    let outcome = Clipboard::copy_text("xyz", &mut out_tmux, true, Some(&fallback)).unwrap();
    assert_eq!(
        outcome,
        CopyOutcome {
            osc52_written: true,
            local_copied: true,
            local_error: None,
        }
    );
    assert_eq!(
        String::from_utf8(out_tmux).unwrap(),
        "\x1bPtmux;\x1b\x1b]52;c;eHl6\x07\x1b\\"
    );
    assert_eq!(*fallback.copied.lock().unwrap(), vec!["xyz".to_owned()]);
}

#[test]
fn copy_text_keeps_osc52_success_when_local_fallback_errors() {
    let fallback = RecordingFallback {
        copied: Mutex::new(Vec::new()),
        fail_with: Some("pbcopy missing".into()),
    };
    let mut out = Vec::new();
    let outcome = Clipboard::copy_text("code", &mut out, false, Some(&fallback)).unwrap();
    assert!(outcome.osc52_written);
    assert!(!outcome.local_copied);
    assert_eq!(outcome.local_error.as_deref(), Some("pbcopy missing"));
    assert_eq!(String::from_utf8(out).unwrap(), "\x1b]52;c;Y29kZQ==\x07");
}

#[test]
fn system_local_clipboard_tries_candidates_in_order() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let calls_ref = Arc::clone(&calls);
    let backend = SystemLocalClipboard::with_runner(
        vec![
            ("pbcopy", &[]),
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("clip.exe", &[]),
        ],
        move |prog, args, text| {
            calls_ref
                .lock()
                .unwrap()
                .push((prog.to_owned(), args.join(" "), text.to_owned()));
            if prog == "xclip" {
                Ok(())
            } else {
                Err("not found".into())
            }
        },
    );

    let clipboard = Clipboard::with_fallback(Box::new(backend));
    let mut out = Vec::new();
    let outcome = clipboard
        .copy_with_fallback("hello", &mut out, false, true)
        .unwrap();
    assert!(outcome.local_copied);
    assert!(outcome.local_error.is_none());

    let recorded = calls.lock().unwrap();
    assert_eq!(
        *recorded,
        vec![
            ("pbcopy".into(), "".into(), "hello".into()),
            ("wl-copy".into(), "".into(), "hello".into()),
            (
                "xclip".into(),
                "-selection clipboard".into(),
                "hello".into()
            ),
        ]
    );
}
